//! The managed oxinfer instance (`src/local-ai.js`), which TeamRouter launches, routes requests to and stops.
//!
//! - `localAI` in the config (`resolve_local_ai_config`): which oxinfer to run, which models it may load, the image
//!   model of the MCP `generate_image` tool.
//! - `LocalAI`: started with the server or by the first request that needs it, on a loopback port the OS picks, with a
//!   random per-launch key in its environment and `--no-local-admin`. Its idle exit is normal and the next request
//!   starts it again; a crash is restarted with backoff; a reload that changes the block stops it.
//! - `serve_local_ai_passthrough`: `/v1/images/*`, `/v1/audio/*` and `/v1/embeddings` on TeamRouter's own port,
//!   behind the proxy's authentication.
//!
//! Everything that reaches oxinfer's command line is validated against strict patterns: there are no free-form
//! arguments, the process is spawned with an argument array and never through a shell, and its environment is built
//! from an allowlist.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use indexmap::IndexMap;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{oneshot, watch};

use crate::claude_resets::run_detached;
use crate::clock::{self, Timer, now_ms};
use crate::error::{Error, Result, errno_code};
use crate::js::{self, date, utf16_len};
use crate::oxinfer_install::{
    FetchSettings, install_oxinfer, list_installed, parse_version, prune_installs, verify_installed,
};
use crate::safe_text::safe_line;
use crate::transport::client::{self, Agent, ClientRequest, ClientResponse, Dialer, RequestBody};
use crate::transport::io::BoxIo;
use crate::transport::net;
use crate::transport::server::{Request, Response};
use crate::transport::{ByteSource, ByteStream, Headers};
use crate::{console, crypto, env};

/// The `name` of the error for a `localAI` block that cannot be used.
pub const LOCAL_AI_CONFIG_ERROR: &str = "LocalAIConfigError";
/// The `name` of the error for an instance that cannot serve a request right now.
pub const LOCAL_AI_UNAVAILABLE: &str = "LocalAIUnavailable";

pub const DEFAULT_IDLE_SHUTDOWN_MINUTES: f64 = 30.0;

fn refused(message: impl Into<String>) -> Error {
    Error::new(message).with_name(LOCAL_AI_CONFIG_ERROR)
}

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(message).with_name(LOCAL_AI_UNAVAILABLE)
}

// ── The config block ─────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct LocalModel {
    pub id: String,
    pub source: String,
    pub options: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocalAIConfig {
    pub enabled: bool,
    pub version: String,
    pub binary: Option<String>,
    pub models: Vec<LocalModel>,
    pub image_model: Option<String>,
    pub memory_gb: Option<f64>,
    pub parallel: Option<f64>,
    pub idle_shutdown_minutes: f64,
    pub output_dir: String,
    pub auto_start: bool,
    pub cache_dir: Option<String>,
    pub hf_token: Option<String>,
    pub download: bool,
}

const KEYS: [&str; 13] = [
    "enabled",
    "version",
    "binary",
    "models",
    "imageModel",
    "memoryGb",
    "parallel",
    "idleShutdownMinutes",
    "outputDir",
    "autoStart",
    "cacheDir",
    "hfToken",
    "download",
];

/// A first byte of one class followed by up to `max - 1` of another.
fn word(s: &str, first: impl Fn(u8) -> bool, rest: impl Fn(u8) -> bool, max: usize) -> bool {
    s.len() <= max && s.bytes().next().is_some_and(first) && s.bytes().skip(1).all(rest)
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// What clients name: never a comma, `=`, `@` or white space, never a leading `-`.
fn is_model_id(s: &str) -> bool {
    word(s, alnum, |b| alnum(b) || b"._:/-".contains(&b), 128)
}

/// A repo id `org/name`, optionally `:QUANT`.
fn is_repo_source(s: &str) -> bool {
    let part = |s: &str, max| word(s, alnum, |b| alnum(b) || b"._-".contains(&b), max);
    let (repo, quant) = s.split_once(':').map_or((s, None), |(repo, quant)| (repo, Some(quant)));
    repo.split_once('/').is_some_and(|(org, name)| part(org, 96) && part(name, 96))
        && quant.is_none_or(|quant| part(quant, 64))
}

fn is_option_key(s: &str) -> bool {
    word(s, |b| b.is_ascii_lowercase(), |b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_', 32)
}

/// No comma or `=` (they separate options), no white space.
fn is_option_value(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| alnum(b) || b"._:/+-".contains(&b))
}

/// An absolute path fit for a command-line value: no comma or `=` (they would split a `--model` value), no control
/// character.
fn is_safe_absolute_path(path: &str) -> bool {
    path.starts_with('/')
        && utf16_len(path) <= 1024
        && !path.chars().any(|c| c <= '\x1f' || matches!(c, '\x7f' | ',' | '='))
}

/// The directory beside the config that local AI keeps its files in.
pub fn local_ai_home(config_path: &Path) -> PathBuf {
    let base = config_path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let base = base.strip_suffix(".json").unwrap_or(&base);
    config_path.parent().unwrap_or(Path::new("")).join(format!("{base}-local-ai"))
}

fn integer_in(name: &str, value: &Value, min: f64, max: f64) -> Result<f64> {
    value.as_f64().filter(|n| js::is_integer(*n) && *n >= min && *n <= max).ok_or_else(|| {
        let (min, max) = (js::to_string(min), js::to_string(max));
        refused(format!("localAI.{name} must be a whole number from {min} to {max}"))
    })
}

fn resolve_model(id: &str, spec: &Value) -> Result<LocalModel> {
    if !is_model_id(id) {
        return Err(refused(format!(
            "localAI.models: \"{}\" is not a usable model id (letters, digits, . _ - / :)",
            safe_line(id, 64)
        )));
    }
    let (source, options) = match spec.as_object() {
        Some(entry) => {
            if let Some(key) = entry.keys().find(|k| *k != "source" && *k != "options") {
                return Err(refused(format!(
                    "localAI.models.{id}: unknown key \"{}\" (source, options)",
                    safe_line(key, 32)
                )));
            }
            (entry.get("source"), entry.get("options"))
        }
        None => (Some(spec), None),
    };
    let Some(source) = source.and_then(Value::as_str).filter(|s| is_repo_source(s) || is_safe_absolute_path(s)) else {
        return Err(refused(format!(
            "localAI.models.{id}: the source must be a repo id (org/name or org/name:QUANT) or an absolute path without commas or \"=\""
        )));
    };
    let mut pairs = Vec::new();
    if let Some(options) = options {
        let Some(options) = options.as_object() else {
            return Err(refused(format!("localAI.models.{id}.options must be an object")));
        };
        for (key, raw) in options {
            if !is_option_key(key) {
                return Err(refused(format!(
                    "localAI.models.{id}.options: \"{}\" is not an option name",
                    safe_line(key, 32)
                )));
            }
            let value = match raw {
                Value::Bool(on) => Some(if *on { "1" } else { "0" }.to_string()),
                Value::Number(n) => n.as_f64().filter(|n| n.is_finite()).map(js::to_string),
                Value::String(s) => Some(s.clone()),
                _ => None,
            };
            let Some(value) = value.filter(|v| is_option_value(v) || is_safe_absolute_path(v)) else {
                return Err(refused(format!(
                    "localAI.models.{id}.options.{key}: a value is a number, a boolean, or text without commas, \"=\" or spaces"
                )));
            };
            pairs.push((key.clone(), value));
        }
    }
    Ok(LocalModel { id: id.to_string(), source: source.to_string(), options: pairs })
}

/// The `localAI` block, validated and with its defaults, `None` when the config has none. The error names the first
/// problem. `home` is `local_ai_home(config path)`.
pub fn resolve_local_ai_config(raw: &Value, home: &Path) -> Result<Option<LocalAIConfig>> {
    if raw.is_null() {
        return Ok(None);
    }
    let Some(c) = raw.as_object() else { return Err(refused("localAI must be an object")) };
    if let Some(key) = c.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(refused(format!("localAI: unknown key \"{}\"", safe_line(key, 32))));
    }
    for key in ["enabled", "autoStart", "download"] {
        if c.get(key).is_some_and(|v| !v.is_boolean()) {
            return Err(refused(format!("localAI.{key} must be true or false")));
        }
    }
    // Present, and not `null`.
    let given = |key: &str| c.get(key).filter(|v| !v.is_null());
    let mut version = "latest".to_string();
    if let Some(v) = c.get("version") {
        let parsed = v.as_str().and_then(|v| if v == "latest" { Some(v.into()) } else { parse_version(v) });
        version =
            parsed.ok_or_else(|| refused("localAI.version must be \"latest\" or a version such as \"0.0.36\""))?;
    }
    let path = |key: &str, message: &str| match given(key) {
        None => Ok(None),
        Some(v) => {
            v.as_str().filter(|p| is_safe_absolute_path(p)).map(|p| Some(p.to_string())).ok_or_else(|| refused(message))
        }
    };
    let binary = path("binary", "localAI.binary must be an absolute path to an oxinfer executable")?;
    let mut models = Vec::new();
    if let Some(list) = c.get("models") {
        let Some(list) = list.as_object() else {
            return Err(refused("localAI.models must be an object of model id to source"));
        };
        for (id, spec) in list {
            models.push(resolve_model(id, spec)?);
        }
    }
    if models.len() > 64 {
        return Err(refused("localAI.models lists more than 64 models"));
    }
    let image_model = match given("imageModel") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|name| models.iter().any(|m| m.id == *name))
                .ok_or_else(|| refused("localAI.imageModel must name one of localAI.models"))?
                .to_string(),
        ),
    };
    let memory_gb = match given("memoryGb") {
        None => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|n| n.is_finite() && *n > 0.0 && *n <= 65536.0)
                .ok_or_else(|| refused("localAI.memoryGb must be a number of gigabytes above 0"))?,
        ),
    };
    let parallel = given("parallel").map(|v| integer_in("parallel", v, 1.0, 256.0)).transpose()?;
    let idle = given("idleShutdownMinutes").map(|v| integer_in("idleShutdownMinutes", v, 1.0, 10080.0)).transpose()?;
    let output_dir = path("outputDir", "localAI.outputDir must be an absolute path")?
        .unwrap_or_else(|| home.join("images").to_string_lossy().into_owned());
    let cache_dir = path("cacheDir", "localAI.cacheDir must be an absolute path")?;
    let hf_token = match given("hfToken") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|t| (8..=256).contains(&t.len()) && t.bytes().all(|b| alnum(b) || b"_-".contains(&b)))
                .ok_or_else(|| refused("localAI.hfToken must be a Hugging Face token"))?
                .to_string(),
        ),
    };
    let flag = |key: &str| c.get(key).and_then(Value::as_bool);
    Ok(Some(LocalAIConfig {
        enabled: flag("enabled") == Some(true),
        version,
        binary,
        models,
        image_model,
        memory_gb,
        parallel,
        idle_shutdown_minutes: idle.unwrap_or(DEFAULT_IDLE_SHUTDOWN_MINUTES),
        output_dir,
        auto_start: flag("autoStart") != Some(false),
        cache_dir,
        hf_token,
        download: flag("download") == Some(true),
    }))
}

/// oxinfer's command line: `serve` on a loopback port the OS picks, plain HTTP, no admin rights for local callers, no
/// update checks, no models beyond the listed ones, out of any cluster, and its idle self-shutdown.
pub fn build_oxinfer_args(cfg: &LocalAIConfig) -> Vec<String> {
    let mut args: Vec<String> = [
        "serve",
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-tls",
        "--no-local-admin",
        "--no-update-check",
        "--no-auto-models",
        "--no-cluster",
        "--quiet",
        "--idle-shutdown",
    ]
    .map(String::from)
    .into();
    args.push(js::to_string(cfg.idle_shutdown_minutes));
    let mut option = |name: &str, value: String| args.extend([name.to_string(), value]);
    if let Some(memory) = cfg.memory_gb {
        option("--memory-gb", js::to_string(memory));
    }
    if let Some(parallel) = cfg.parallel {
        option("--parallel", js::to_string(parallel));
    }
    if cfg.download {
        args.push("--download".into());
    }
    if let Some(dir) = cfg.cache_dir.as_ref().filter(|d| !d.is_empty()) {
        args.extend(["--cache-dir".into(), dir.clone()]);
    }
    for m in &cfg.models {
        let options: String = m.options.iter().map(|(k, v)| format!(",{k}={v}")).collect();
        args.extend(["--model".into(), format!("{}={}{options}", m.id, m.source)]);
    }
    args
}

/// What oxinfer is given of TeamRouter's environment: enough to find its libraries and caches, and nothing that holds
/// a secret of TeamRouter's.
const ENV_ALLOWLIST: [&str; 18] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_CACHE_HOME",
    "HF_HOME",
    "OXINFER_CACHE",
    "CUDA_VISIBLE_DEVICES",
    "SYSTEMROOT",
    "WINDIR",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
];

/// oxinfer's environment: the allowlisted variables of the parent, its API key (in the environment, not on the
/// command line that every local user can read), and `HF_TOKEN` only when `localAI.hfToken` sets it.
pub fn build_oxinfer_env(
    cfg: &LocalAIConfig,
    key: &str,
    parent: &dyn Fn(&str) -> Option<String>,
) -> IndexMap<String, String> {
    let mut vars: IndexMap<String, String> = ENV_ALLOWLIST
        .into_iter()
        .filter_map(|name| parent(name).filter(|v| !v.is_empty()).map(|v| (name.to_string(), v)))
        .collect();
    vars.insert("OXINFER_API_KEY".into(), key.to_string());
    if let Some(token) = cfg.hf_token.as_ref().filter(|t| !t.is_empty()) {
        vars.insert("HF_TOKEN".into(), token.clone());
    }
    vars
}

/// The port in oxinfer's `[API: http://127.0.0.1:PORT/v1 ...]` line, printed once its listener is bound.
pub fn parse_api_line(line: &str) -> Option<u16> {
    let rest = js::trim(line).strip_prefix("[API: http://")?;
    let rest = ["127.0.0.1:", "localhost:", "[::1]:"].into_iter().find_map(|host| rest.strip_prefix(host))?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=5).contains(&digits) {
        return None;
    }
    let after = rest[digits..].strip_prefix("/v1")?.chars().next()?;
    if !(after == ']' || js::string::is_space(after)) {
        return None;
    }
    rest[..digits].parse().ok().filter(|port| *port > 0)
}

/// The image format of `bytes` by its magic number: extension and media type.
pub fn image_kind(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() > 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("png", "image/png"));
    }
    if bytes.len() > 3 && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(("jpg", "image/jpeg"));
    }
    (bytes.len() > 12 && bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
        .then_some(("webp", "image/webp"))
}

// ── Loopback requests ────────────────────────────────────────

/// Connections to the instance: straight to loopback, never through any proxy.
fn loopback(port: u16) -> Agent {
    let dialer: Dialer = Rc::new(move || {
        async move {
            let stream = net::connect("127.0.0.1", port, None).await?;
            let io: BoxIo = Box::new(stream);
            Ok(io)
        }
        .boxed_local()
    });
    Agent::Once(dialer)
}

fn loopback_url(port: u16, path: &str) -> Result<url::Url> {
    url::Url::parse(&format!("http://127.0.0.1:{port}{path}")).map_err(|e| Error::type_error(e.to_string()))
}

struct Loopback {
    method: &'static str,
    path: &'static str,
    headers: Headers,
    body: Option<Bytes>,
    /// The most the instance may leave the connection silent.
    timeout_ms: f64,
    max_bytes: usize,
}

async fn loopback_request(port: u16, request: Loopback) -> Result<(u16, Vec<u8>)> {
    let Loopback { method, path, mut headers, body, timeout_ms, max_bytes } = request;
    let silent = || Error::new(format!("no answer within {}s", js::to_string(js::round(timeout_ms / 1000.0))));
    if let Some(body) = &body {
        headers.set("content-length", body.len().to_string());
    }
    let sent = client::request(ClientRequest {
        url: loopback_url(port, path)?,
        method: method.into(),
        headers,
        body: body.map_or(RequestBody::Empty, |body| RequestBody::Full(body.into())),
        agent: loopback(port),
        lookup: None,
    });
    let mut response: ClientResponse = clock::with_timeout(timeout_ms, sent).await.ok_or_else(silent)??;
    let mut bytes = Vec::new();
    while let Some(chunk) = clock::with_timeout(timeout_ms, response.body.next()).await.ok_or_else(silent)? {
        let chunk = chunk?;
        if bytes.len() + chunk.len() > max_bytes {
            return Err(Error::new(format!("the answer is larger than {max_bytes} bytes")));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((response.status, bytes))
}

// ── The instance ─────────────────────────────────────────────

/// Where the running instance is, and the key it wants.
#[derive(Clone, PartialEq)]
pub struct Endpoint {
    pub url: String,
    pub port: u16,
    pub key: String,
}

impl std::fmt::Debug for Endpoint {
    /// Never the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Endpoint({})", self.url)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Disabled,
    Stopped,
    Installing,
    Starting,
    Running,
    Error,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Disabled => "disabled",
            State::Stopped => "stopped",
            State::Installing => "installing",
            State::Starting => "starting",
            State::Running => "running",
            State::Error => "error",
        }
    }
}

/// The executable to launch.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub binary: PathBuf,
    pub version: Option<String>,
    pub digest: Option<String>,
    /// Installed just now: the other installs can go.
    pub fresh: bool,
}

/// Where the lines of the supervisor go.
pub type LineFn = Rc<dyn Fn(&str)>;
/// A variable of the environment oxinfer's own is built from.
pub type EnvFn = Rc<dyn Fn(&str) -> Option<String>>;

/// Arguments: the `version` setting and the install root.
pub type InstallFn = Rc<dyn Fn(String, PathBuf) -> LocalBoxFuture<'static, Result<Resolved>>>;

#[derive(Default)]
pub struct LocalAIOptions {
    pub config_path: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub log: Option<LineFn>,
    pub install: Option<InstallFn>,
    /// The environment oxinfer's variables are taken from; this process's when `None`.
    pub env: Option<EnvFn>,
    pub startup_timeout_ms: Option<f64>,
    pub download_startup_timeout_ms: Option<f64>,
    /// How long to hold starts back after so many failures in a row.
    pub backoff_ms: Option<Rc<dyn Fn(u32) -> f64>>,
}

/// One launched process.
#[derive(Clone)]
struct Process {
    launch: u64,
    pid: u32,
    /// Reaped: its pid may belong to another process from now on.
    exited: Rc<Cell<bool>>,
    done: watch::Receiver<bool>,
}

impl Process {
    fn signal(&self, signal: Signal) {
        let pid = i32::try_from(self.pid).ok().and_then(Pid::from_raw);
        if let Some(pid) = pid.filter(|_| !self.exited.get()) {
            // It is gone already when this fails.
            let _ = kill_process(pid, signal);
        }
    }
}

/// Asks the process to stop when the task that watches it is dropped: the runtime is shutting down.
struct StopOnDrop(Process);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.signal(Signal::TERM);
    }
}

type Starting = Shared<LocalBoxFuture<'static, Result<Endpoint>>>;

#[derive(Default)]
struct Inner {
    cfg: Option<Rc<LocalAIConfig>>,
    config_error: Option<String>,
    state: State,
    /// Whether the last stop was oxinfer's own idle shutdown.
    idle: bool,
    child: Option<Process>,
    endpoint: Option<Endpoint>,
    port: Option<u16>,
    pid: Option<u32>,
    starting: Option<(u64, Starting)>,
    /// Bumped by every stop: events of an older launch are ignored.
    generation: u64,
    stopping: bool,
    failures: u32,
    restart_at: Option<f64>,
    restart_timer: Option<Timer>,
    last_error: Option<String>,
    ready_at: Option<f64>,
    resolved: Option<Resolved>,
    /// The `version` setting `resolved` was found for.
    resolved_for: Option<String>,
    log_tail: VecDeque<String>,
    /// The launch that waits for its address line.
    ready_waiter: Option<(u64, oneshot::Sender<Result<u16>>)>,
    launches: u64,
}

impl Inner {
    fn settled_state(&self) -> State {
        if self.cfg.as_ref().is_some_and(|c| c.enabled) { State::Stopped } else { State::Disabled }
    }

    fn forget_process(&mut self) {
        self.child = None;
        self.endpoint = None;
        self.port = None;
        self.pid = None;
    }

    fn clear_restart_timer(&mut self) {
        if let Some(timer) = self.restart_timer.take() {
            timer.clear();
        }
    }
}

/// The managed oxinfer instance. One per server.
pub struct LocalAI {
    pub home: PathBuf,
    pub install_root: PathBuf,
    log: LineFn,
    install: InstallFn,
    env: EnvFn,
    startup_timeout_ms: f64,
    download_startup_timeout_ms: f64,
    backoff_ms: Rc<dyn Fn(u32) -> f64>,
    inner: RefCell<Inner>,
}

fn default_install(log: LineFn) -> InstallFn {
    Rc::new(move |version, root| {
        let settings = FetchSettings { log: log.clone(), ..FetchSettings::default() };
        async move {
            let outcome = install_oxinfer(&version, &root, &settings).await?;
            Ok(Resolved {
                binary: outcome.installed.binary,
                version: Some(outcome.installed.version),
                digest: Some(outcome.installed.digest),
                fresh: outcome.fresh,
            })
        }
        .boxed_local()
    })
}

fn signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        other => return other.to_string(),
    };
    name.into()
}

impl LocalAI {
    pub fn new(options: LocalAIOptions) -> Rc<Self> {
        let home = options.home.unwrap_or_else(|| match &options.config_path {
            Some(path) => local_ai_home(path),
            None => std::env::current_dir().unwrap_or_default().join("teamrouter-local-ai"),
        });
        let log = options.log.unwrap_or_else(|| Rc::new(|line| console::log(line)));
        Rc::new(Self {
            install_root: home.join("oxinfer"),
            home,
            install: options.install.unwrap_or_else(|| default_install(log.clone())),
            log,
            env: options.env.unwrap_or_else(|| Rc::new(env::var)),
            startup_timeout_ms: options.startup_timeout_ms.unwrap_or(120_000.0),
            download_startup_timeout_ms: options.download_startup_timeout_ms.unwrap_or(6.0 * 60.0 * 60_000.0),
            backoff_ms: options.backoff_ms.unwrap_or_else(|| {
                Rc::new(|failures: u32| (1000.0 * 2f64.powi(failures.saturating_sub(1).min(20) as i32)).min(300_000.0))
            }),
            inner: RefCell::default(),
        })
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// Whether the config turns local AI on.
    pub fn enabled(&self) -> bool {
        self.inner.borrow().cfg.as_ref().is_some_and(|c| c.enabled)
    }

    /// The validated config.
    pub fn config(&self) -> Option<Rc<LocalAIConfig>> {
        self.inner.borrow().cfg.clone()
    }

    pub fn state(&self) -> State {
        self.inner.borrow().state
    }

    /// Failed starts and crashes in a row.
    pub fn failures(&self) -> u32 {
        self.inner.borrow().failures
    }

    /// Whether a process is held (`child`).
    pub fn has_process(&self) -> bool {
        self.inner.borrow().child.is_some()
    }

    pub fn restart_pending(&self) -> bool {
        self.inner.borrow().restart_timer.is_some()
    }

    /// Apply the `localAI` block, at start and at each reload. A change stops a running instance; it is started again
    /// at once when `autoStart` is on and `launch` says that the server is up. Resolves with whether anything changed.
    pub fn configure(self: &Rc<Self>, raw: &Value, launch: bool) -> LocalBoxFuture<'static, bool> {
        let next = resolve_local_ai_config(raw, &self.home);
        let changed = {
            let mut inner = self.inner.borrow_mut();
            let changed = match &next {
                Err(err) => inner.config_error.as_deref() != Some(err.message.as_str()),
                Ok(next) => inner.config_error.is_some() || next.as_ref() != inner.cfg.as_deref(),
            };
            if next.is_ok() {
                inner.config_error = None;
            }
            changed
        };
        match &next {
            Err(err) if changed => self.log(&format!("[TeamRouter] Local AI is off: {}", err.message)),
            Ok(_) if !changed => return std::future::ready(false).boxed_local(),
            _ => {}
        }
        let stopped = self.stop();
        let this = self.clone();
        run_detached(
            async move {
                stopped.await;
                let mut inner = this.inner.borrow_mut();
                match next {
                    Err(err) => {
                        inner.cfg = None;
                        inner.config_error = Some(err.message.clone());
                        inner.state = State::Error;
                        inner.last_error = Some(err.message.clone());
                        changed
                    }
                    Ok(next) => {
                        inner.cfg = next.map(Rc::new);
                        inner.resolved = None;
                        inner.resolved_for = None;
                        inner.failures = 0;
                        inner.last_error = None;
                        inner.state = inner.settled_state();
                        let start = launch && inner.cfg.as_ref().is_some_and(|c| c.enabled && c.auto_start);
                        drop(inner);
                        if start {
                            this.start_in_background();
                        }
                        true
                    }
                }
            },
            || false,
        )
    }

    /// Start without waiting, logging a failure (autoStart, a crash restart).
    pub fn start_in_background(self: &Rc<Self>) {
        let running = self.ensure_running();
        let this = self.clone();
        tokio::task::spawn_local(async move {
            if let Err(err) = running.await {
                this.log(&format!("[TeamRouter] Local AI: {}", safe_line(&err.message, 300)));
            }
        });
    }

    /// The running instance, started first when it is not running. The error is `LocalAIUnavailable`.
    pub fn ensure_running(self: &Rc<Self>) -> LocalBoxFuture<'static, Result<Endpoint>> {
        let fail = |message: String| std::future::ready(Err(unavailable(message))).boxed_local();
        let inner = self.inner.borrow();
        let Some(cfg) = inner.cfg.clone().filter(|c| c.enabled) else {
            return fail(inner.config_error.as_ref().map_or_else(
                || "local AI is not enabled (set localAI.enabled in the config)".into(),
                |error| format!("local AI is off: {error}"),
            ));
        };
        if let (Some(endpoint), Some(_)) = (&inner.endpoint, &inner.child) {
            return std::future::ready(Ok(endpoint.clone())).boxed_local();
        }
        if let Some((_, starting)) = &inner.starting {
            return starting.clone().boxed_local();
        }
        if let Some(restart_at) = inner.restart_at.filter(|at| now_ms() < *at) {
            let seconds = ((restart_at - now_ms()) / 1000.0).ceil().max(1.0);
            let why = inner.last_error.as_deref().filter(|e| !e.is_empty()).unwrap_or("it failed");
            return fail(format!("oxinfer is not running ({why}); retrying in {}s", js::to_string(seconds)));
        }
        let generation = inner.generation;
        drop(inner);
        let launch = {
            let mut inner = self.inner.borrow_mut();
            inner.launches += 1;
            inner.launches
        };
        let this = self.clone();
        let pending = run_detached(
            async move {
                let started = this.start(cfg, launch, generation).await;
                let mut inner = this.inner.borrow_mut();
                if inner.starting.as_ref().is_some_and(|(id, _)| *id == launch) {
                    inner.starting = None;
                }
                started
            },
            || Err(unavailable("oxinfer could not be started")),
        )
        .shared();
        self.inner.borrow_mut().starting = Some((launch, pending.clone()));
        pending.boxed_local()
    }

    async fn start(self: &Rc<Self>, cfg: Rc<LocalAIConfig>, launch: u64, generation: u64) -> Result<Endpoint> {
        let err = match self.try_start(&cfg, launch, generation).await {
            Ok(endpoint) => return Ok(endpoint),
            Err(err) => err,
        };
        let message = safe_line(if err.message.is_empty() { &err.name } else { &err.message }, 300);
        let current = self.inner.borrow().generation == generation;
        if current {
            let child = {
                let mut inner = self.inner.borrow_mut();
                let child = inner.child.clone();
                inner.forget_process();
                child
            };
            if let Some(child) = child {
                child.signal(Signal::TERM);
            }
            self.failed(&message, false);
        }
        Err(if err.name == LOCAL_AI_UNAVAILABLE {
            err
        } else {
            unavailable(format!("oxinfer could not be started: {message}"))
        })
    }

    async fn try_start(self: &Rc<Self>, cfg: &LocalAIConfig, launch: u64, generation: u64) -> Result<Endpoint> {
        let resolved = self.resolve_binary(cfg).await?;
        if generation != self.inner.borrow().generation {
            return Err(unavailable("local AI was reconfigured while starting"));
        }
        let key = crypto::base64url(crypto::random_bytes(32));
        let (ready, port) = oneshot::channel();
        {
            let mut inner = self.inner.borrow_mut();
            inner.state = State::Starting;
            inner.idle = false;
            inner.ready_waiter = Some((launch, ready));
        }
        self.spawn(&resolved.binary, cfg, &key, launch)?;
        let limit = if cfg.download { self.download_startup_timeout_ms } else { self.startup_timeout_ms };
        let port = clock::with_timeout(limit, port).await;
        self.drop_waiter(launch);
        let port = match port {
            Some(Ok(port)) => port?,
            Some(Err(_)) => return Err(Error::new("stopped")),
            None => {
                let seconds = js::to_string(js::round(limit / 1000.0));
                return Err(Error::new(format!("oxinfer did not report its address within {seconds}s")));
            }
        };
        self.wait_healthy(port).await?;
        let endpoint = Endpoint { url: format!("http://127.0.0.1:{port}"), port, key };
        let pid = {
            let mut inner = self.inner.borrow_mut();
            let same = inner.child.as_ref().is_some_and(|c| c.launch == launch);
            if generation != inner.generation || !same {
                return Err(unavailable("oxinfer stopped while starting"));
            }
            inner.port = Some(port);
            inner.endpoint = Some(endpoint.clone());
            inner.state = State::Running;
            inner.ready_at = Some(now_ms());
            inner.last_error = None;
            inner.restart_at = None;
            inner.pid.unwrap_or_default()
        };
        let version = resolved.version.filter(|v| !v.is_empty()).map_or_else(String::new, |v| format!(" {v}"));
        self.log(&format!("[TeamRouter] Local AI: oxinfer{version} running (pid {pid}, port {port})"));
        Ok(endpoint)
    }

    fn drop_waiter(&self, launch: u64) {
        let mut inner = self.inner.borrow_mut();
        if inner.ready_waiter.as_ref().is_some_and(|(id, _)| *id == launch) {
            inner.ready_waiter = None;
        }
    }

    /// Launch the process, and watch its output and its exit.
    fn spawn(self: &Rc<Self>, binary: &Path, cfg: &LocalAIConfig, key: &str, launch: u64) -> Result<()> {
        let mut command = tokio::process::Command::new(binary);
        command
            .args(build_oxinfer_args(cfg))
            .env_clear()
            .envs(build_oxinfer_env(cfg, key, &*self.env))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| Error::coded(errno_code(&e), format!("spawn {} {}", binary.display(), errno_code(&e))))?;
        let (done, watched) = watch::channel(false);
        let process = Process { launch, pid: child.id().unwrap_or_default(), exited: Rc::default(), done: watched };
        {
            let mut inner = self.inner.borrow_mut();
            inner.pid = child.id();
            inner.child = Some(process.clone());
        }
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(tokio::task::spawn_local(self.clone().read_lines(stdout, launch)));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(tokio::task::spawn_local(self.clone().read_lines(stderr, launch)));
        }
        let this = self.clone();
        tokio::task::spawn_local(async move {
            let guard = StopOnDrop(process);
            let status = child.wait().await;
            guard.0.exited.set(true);
            // What it said before it went is part of the report; a grandchild that holds a pipe must not delay it.
            let _ = clock::with_timeout(1000.0, futures_util::future::join_all(readers)).await;
            let status = status.ok();
            this.on_exit(launch, status.and_then(|s| s.code()), status.and_then(|s| s.signal()));
            let _ = done.send(true);
        });
        Ok(())
    }

    async fn read_lines(self: Rc<Self>, mut stream: impl AsyncRead + Unpin, launch: u64) {
        const KEPT: usize = 64 * 1024;
        let mut partial: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n @ 1..) = stream.read(&mut chunk).await {
            partial.extend_from_slice(&chunk[..n]);
            if partial.len() > KEPT {
                partial.drain(..partial.len() - KEPT);
            }
            let Some(end) = partial.iter().rposition(|b| *b == b'\n') else { continue };
            let whole: Vec<u8> = partial.drain(..=end).collect();
            for line in whole[..end].split(|b| *b == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                self.on_line(launch, &String::from_utf8_lossy(line));
            }
        }
    }

    fn on_line(&self, launch: u64, line: &str) {
        if js::trim(line).is_empty() {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        inner.log_tail.push_back(safe_line(line, 300));
        if inner.log_tail.len() > 20 {
            inner.log_tail.pop_front();
        }
        let current = inner.child.as_ref().is_some_and(|c| c.launch == launch)
            && inner.ready_waiter.as_ref().is_some_and(|(id, _)| *id == launch);
        if current
            && let Some(port) = parse_api_line(line)
            && let Some((_, waiter)) = inner.ready_waiter.take()
        {
            let _ = waiter.send(Ok(port));
        }
    }

    /// `GET /health` until it answers 200: a few tries, since the address line is printed once the listener is bound.
    async fn wait_healthy(&self, port: u16) -> Result<()> {
        let mut last = String::new();
        for _ in 0..10 {
            let health = Loopback {
                method: "GET",
                path: "/health",
                headers: Headers::new(),
                body: None,
                timeout_ms: 10_000.0,
                max_bytes: 64 * 1024 * 1024,
            };
            match loopback_request(port, health).await {
                Ok((200, _)) => return Ok(()),
                Ok((status, _)) => last = format!("/health answered {status}"),
                Err(err) => last = err.message.clone(),
            }
            clock::sleep(200.0).await;
        }
        let last = if last.is_empty() { "no answer" } else { &last };
        Err(Error::new(format!("oxinfer is not healthy: {last}")))
    }

    /// The operator's `binary`, or an install of the configured version, downloaded when missing.
    async fn resolve_binary(&self, cfg: &LocalAIConfig) -> Result<Resolved> {
        if let Some(binary) = cfg.binary.as_ref().filter(|b| !b.is_empty()) {
            if !std::fs::metadata(binary).is_ok_and(|m| m.is_file()) {
                return Err(unavailable(format!("localAI.binary {binary} is not a file")));
            }
            if rustix::fs::access(binary.as_str(), rustix::fs::Access::EXEC_OK).is_err() {
                return Err(unavailable(format!("localAI.binary {binary} is not executable")));
            }
            return Ok(Resolved { binary: binary.into(), version: None, digest: None, fresh: false });
        }
        let held = {
            let inner = self.inner.borrow();
            inner.resolved.clone().filter(|_| inner.resolved_for.as_deref() == Some(cfg.version.as_str()))
        };
        if let Some(resolved) = held {
            let recorded = list_installed(&self.install_root).into_iter().find(|i| i.binary == resolved.binary);
            if let Some(recorded) = recorded
                && verify_installed(&recorded).await
            {
                return Ok(resolved);
            }
            return Err(unavailable(format!(
                "the installed oxinfer at {} no longer matches its recorded SHA-256; run `teamrouter local install`",
                resolved.binary.display()
            )));
        }
        self.inner.borrow_mut().state = State::Installing;
        let resolved = match (self.install)(cfg.version.clone(), self.install_root.clone()).await {
            Ok(resolved) => resolved,
            Err(err) => {
                // Offline, or GitHub unreachable: an install already on disk still runs.
                let mut installed = list_installed(&self.install_root).into_iter();
                let pick = installed.find(|i| cfg.version == "latest" || i.version == cfg.version);
                let Some(pick) = pick else { return Err(err) };
                if !verify_installed(&pick).await {
                    return Err(unavailable(format!(
                        "the installed oxinfer {} no longer matches its recorded SHA-256; run `teamrouter local install`",
                        pick.version
                    )));
                }
                self.log(&format!(
                    "[TeamRouter] Local AI: could not check for oxinfer releases ({}); using installed {}",
                    safe_line(&err.message, 200),
                    pick.version
                ));
                Resolved { binary: pick.binary, version: Some(pick.version), digest: Some(pick.digest), fresh: false }
            }
        };
        if resolved.fresh
            && let Some(version) = &resolved.version
        {
            prune_installs(&self.install_root, version);
        }
        let mut inner = self.inner.borrow_mut();
        inner.resolved = Some(resolved.clone());
        inner.resolved_for = Some(cfg.version.clone());
        Ok(resolved)
    }

    fn on_exit(self: &Rc<Self>, launch: u64, code: Option<i32>, signal: Option<i32>) {
        let mut inner = self.inner.borrow_mut();
        if inner.child.as_ref().is_none_or(|c| c.launch != launch) {
            return;
        }
        let was_running = inner.state == State::Running;
        let ran_for = match inner.ready_at {
            Some(ready_at) if was_running => now_ms() - ready_at,
            _ => 0.0,
        };
        inner.forget_process();
        let how = match (signal, code) {
            (Some(signal), _) => format!("signal {}", signal_name(signal)),
            (None, code) => format!("code {}", code.map_or_else(|| "null".into(), |c| c.to_string())),
        };
        let tail = inner.log_tail.back().filter(|t| !t.is_empty()).map_or_else(String::new, |t| format!(": {t}"));
        if let Some((_, waiter)) = inner.ready_waiter.take() {
            let _ = waiter.send(Err(Error::new(format!("oxinfer exited ({how}) before it was ready{tail}"))));
            return;
        }
        if inner.stopping {
            inner.state = inner.settled_state();
            return;
        }
        if code == Some(0) && was_running {
            // oxinfer's own idle shutdown (--idle-shutdown): normal, not a crash.
            inner.state = State::Stopped;
            inner.idle = true;
            inner.failures = 0;
            let minutes = inner.cfg.as_ref().map_or_else(|| "?".into(), |c| js::to_string(c.idle_shutdown_minutes));
            drop(inner);
            self.log(&format!(
                "[TeamRouter] Local AI: oxinfer stopped after {minutes} idle minutes; the next local request starts it again"
            ));
            return;
        }
        if ran_for >= 60_000.0 {
            inner.failures = 0;
        }
        drop(inner);
        self.failed(&format!("oxinfer exited ({how}){tail}"), true);
    }

    /// Record a failure and hold further starts back, doubling with each failure in a row. A crash of a running
    /// instance is restarted when the hold ends; a start that failed is retried by the next request after it.
    fn failed(self: &Rc<Self>, message: &str, restart: bool) {
        let (delay, restart) = {
            let mut inner = self.inner.borrow_mut();
            inner.failures += 1;
            let delay = (self.backoff_ms)(inner.failures);
            inner.state = State::Error;
            inner.last_error = Some(message.to_string());
            inner.restart_at = Some(now_ms() + delay);
            (delay, restart && inner.cfg.as_ref().is_some_and(|c| c.enabled))
        };
        self.log(&format!(
            "[TeamRouter] Local AI: {message}; {} in {}s",
            if restart { "restarting" } else { "retrying" },
            js::to_string(js::round(delay / 1000.0))
        ));
        let mut inner = self.inner.borrow_mut();
        inner.clear_restart_timer();
        if restart {
            let this = Rc::downgrade(self);
            inner.restart_timer = Some(clock::set_timeout(delay, move || {
                let Some(this) = this.upgrade() else { return };
                {
                    let mut inner = this.inner.borrow_mut();
                    inner.restart_timer = None;
                    inner.restart_at = None;
                }
                this.start_in_background();
            }));
        }
    }

    /// Stop the instance (SIGTERM, then SIGKILL after five seconds) and cancel a pending restart. Resolves once it has
    /// exited. The stop is under way at the call.
    pub fn stop(self: &Rc<Self>) -> LocalBoxFuture<'static, ()> {
        let child = {
            let mut inner = self.inner.borrow_mut();
            inner.generation += 1;
            inner.clear_restart_timer();
            inner.restart_at = None;
            if let Some((_, waiter)) = inner.ready_waiter.take() {
                let _ = waiter.send(Err(Error::new("stopped")));
            }
            let Some(child) = inner.child.clone() else {
                inner.forget_process();
                if inner.state != State::Error || inner.cfg.is_some() {
                    inner.state = inner.settled_state();
                }
                return std::future::ready(()).boxed_local();
            };
            inner.stopping = true;
            child
        };
        let kill = (!child.exited.get()).then(|| {
            let stubborn = child.clone();
            let kill = clock::set_timeout(5000.0, move || stubborn.signal(Signal::KILL));
            child.signal(Signal::TERM);
            kill
        });
        let this = self.clone();
        run_detached(
            async move {
                let mut done = child.done.clone();
                let _ = done.wait_for(|done| *done).await;
                if let Some(kill) = kill {
                    kill.clear();
                }
                let mut inner = this.inner.borrow_mut();
                inner.stopping = false;
                if inner.child.as_ref().is_some_and(|c| c.launch == child.launch) {
                    inner.child = None;
                }
                if inner.child.is_none() {
                    inner.forget_process();
                    inner.state = inner.settled_state();
                }
            },
            || (),
        )
    }

    /// At process exit: ask the instance to stop, synchronously.
    pub fn kill_now(&self) {
        // Also from a crash, which can come while this is being changed.
        let Ok(inner) = self.inner.try_borrow() else { return };
        if let Some(child) = &inner.child {
            child.signal(Signal::TERM);
        }
    }

    /// What status reports. Never the key.
    pub fn status(&self) -> Value {
        let inner = self.inner.borrow();
        let cfg = inner.cfg.as_deref();
        let resolved = inner.resolved.as_ref();
        let time = |ms: f64| date::iso_string(ms);
        let failing = inner.state == State::Error;
        let log: Vec<&String> =
            if failing { inner.log_tail.iter().skip(inner.log_tail.len().saturating_sub(5)).collect() } else { vec![] };
        json!({
            "enabled": cfg.is_some_and(|c| c.enabled),
            "state": inner.state.as_str(),
            "idle": inner.state == State::Stopped && inner.idle,
            "pid": inner.pid,
            "port": inner.port,
            "url": inner.port.map(|port| format!("http://127.0.0.1:{port}")),
            "version": resolved.and_then(|r| r.version.clone()),
            "digest": resolved.and_then(|r| r.digest.clone()),
            "binary": cfg.and_then(|c| c.binary.clone())
                .or_else(|| resolved.map(|r| r.binary.to_string_lossy().into_owned())),
            "startedAt": inner.ready_at.filter(|_| inner.state == State::Running).map(time),
            "error": failing.then(|| inner.last_error.clone()).flatten(),
            "restartAt": inner.restart_at.map(time),
            "autoStart": cfg.map(|c| c.auto_start),
            "idleShutdownMinutes": cfg.map(|c| js::value::number(c.idle_shutdown_minutes)),
            "models": cfg.map_or_else(Vec::new, |c| c.models.iter().map(|m| m.id.clone()).collect()),
            "imageModel": cfg.and_then(|c| c.image_model.clone()),
            "outputDir": cfg.map(|c| c.output_dir.clone()),
            "log": log,
        })
    }

    /// Generate images with `localAI.imageModel`, save them under `outputDir` and hand them back. `args` are the
    /// tool's: `prompt`, `size`, `n`, `seed`, `steps`, `negative_prompt`.
    pub async fn generate_image(self: &Rc<Self>, args: &Value) -> Result<GeneratedImages> {
        let Some(cfg) = self.config().filter(|c| c.enabled) else {
            return Err(unavailable("local AI is not enabled (set localAI.enabled in the config)"));
        };
        let Some(model) = cfg.image_model.clone().filter(|m| !m.is_empty()) else {
            return Err(unavailable("no image model is configured (set localAI.imageModel to one of localAI.models)"));
        };
        let endpoint = self.ensure_running().await?;
        let mut payload = serde_json::Map::new();
        payload.insert("model".into(), model.clone().into());
        if let Some(prompt) = args.get("prompt") {
            payload.insert("prompt".into(), prompt.clone());
        }
        payload.insert("response_format".into(), "b64_json".into());
        payload.insert("n".into(), args.get("n").filter(|n| !n.is_null()).cloned().unwrap_or_else(|| 1.into()));
        let truthy = |key: &str| args.get(key).filter(|v| js::truthy(v));
        let given = |key: &str| args.get(key).filter(|v| !v.is_null());
        let optional = [
            ("size", truthy("size")),
            ("seed", given("seed")),
            ("steps", given("steps")),
            ("negative_prompt", truthy("negative_prompt")),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                payload.insert(key.into(), value.clone());
            }
        }
        let mut headers = Headers::from([("content-type", "application/json")]);
        headers.set("authorization", format!("Bearer {}", endpoint.key));
        let generation = Loopback {
            method: "POST",
            path: "/v1/images/generations",
            headers,
            body: Some(js::stringify(&Value::Object(payload)).into()),
            // A diffusion model on a CPU takes minutes, and loading it first more.
            timeout_ms: 60.0 * 60_000.0,
            max_bytes: 256 * 1024 * 1024,
        };
        let (status, body) = loopback_request(endpoint.port, generation).await?;
        let parsed = js::parse_bytes(&body).unwrap_or(Value::Null);
        if status != 200 {
            let detail = parsed["error"]["message"].as_str().map_or_else(|| format!("status {status}"), str::to_string);
            return Err(unavailable(format!("oxinfer refused the image request: {}", safe_line(&detail, 300))));
        }
        let data = parsed["data"].as_array().filter(|d| !d.is_empty());
        let data = data.ok_or_else(|| unavailable("oxinfer answered with no image"))?;
        let dir = Path::new(&cfg.output_dir);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| Error::fs("mkdir", dir, &e))?;
        let stamp = date::iso_string(now_ms()).replace([':', '.'], "-");
        let tag = crypto::hex(&crypto::random_bytes(4));
        let mut images = Vec::new();
        for (i, item) in data.iter().enumerate() {
            let encoded = item["b64_json"].as_str().filter(|s| !s.is_empty());
            let encoded = encoded.ok_or_else(|| unavailable("oxinfer answered an image without b64_json"))?;
            let bytes = js::string::base64_decode_lenient(encoded);
            let Some((extension, mime_type)) = image_kind(&bytes) else {
                return Err(unavailable("oxinfer answered with data that is not a PNG, JPEG or WebP image"));
            };
            let path = dir.join(format!("image-{stamp}-{tag}-{}.{extension}", i + 1));
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut file| file.write_all(&bytes))
                .map_err(|e| Error::fs("open", &path, &e))?;
            images.push(GeneratedImage { data: crypto::base64(&bytes), mime_type, path });
        }
        Ok(GeneratedImages { model, images })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedImage {
    /// Base64.
    pub data: String,
    pub mime_type: &'static str,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedImages {
    pub model: String,
    pub images: Vec<GeneratedImage>,
}

// ── Passthrough ──────────────────────────────────────────────

/// The paths the instance serves, as oxinfer names them.
fn is_passthrough(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v1/") else { return false };
    match rest.split_once('/') {
        Some(("images", op)) => ["generations", "edits", "variations", "depth"].contains(&op),
        Some(("audio", op)) => ["transcriptions", "translations", "speech", "voices", "isolations"].contains(&op),
        Some(_) => false,
        None => rest == "embeddings",
    }
}

/// Whether a request on `path` (the classification path) belongs to local AI rather than to Anthropic. Matched as a
/// namespace, so every spelling under it is answered here and none is forwarded upstream with a fleet credential.
pub fn is_local_ai_path(path: &str) -> bool {
    ["/v1/embeddings", "/v1/images", "/v1/audio"]
        .into_iter()
        .any(|space| path.strip_prefix(space).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
}

const REQUEST_HEADERS: [&str; 3] = ["content-type", "content-length", "accept"];
const RESPONSE_HEADERS: [&str; 4] = ["content-type", "content-length", "content-disposition", "cache-control"];
const MAX_PASSTHROUGH_BODY: u64 = 64 * 1024 * 1024;

fn answer(res: &Response, status: u16, kind: &str, message: &str) {
    if res.headers_sent() {
        res.destroy();
        return;
    }
    res.send_json(status, &json!({"error": {"type": kind, "message": message}}));
}

fn too_large(res: &Response) {
    let message = format!("the body is larger than {MAX_PASSTHROUGH_BODY} bytes");
    answer(res, 413, "request_too_large", &message);
}

/// A request body that fails once it passes the cap.
struct Capped {
    body: ByteStream,
    received: u64,
    over: Rc<Cell<bool>>,
}

impl ByteSource for Capped {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        if self.over.get() {
            return Poll::Ready(None);
        }
        let next = self.body.poll_next(cx);
        if let Poll::Ready(Some(Ok(chunk))) = &next {
            self.received += chunk.len() as u64;
            if self.received > MAX_PASSTHROUGH_BODY {
                self.over.set(true);
                return Poll::Ready(Some(Err(Error::new("request body too large"))));
            }
        }
        next
    }
}

/// Forward one request on a local-AI path to the instance. The caller has authenticated it as it does any request.
/// Only the body and the headers that describe it go: the client's credentials and every other header stay here, and
/// the instance's key is added.
pub async fn serve_local_ai_passthrough(mut req: Request, res: Response, local_ai: Option<Rc<LocalAI>>) {
    let (path, query) = req.url.find('?').map_or((req.url.as_str(), ""), |at| req.url.split_at(at));
    let (path, query) = (path.to_string(), query.to_string());
    if !is_passthrough(&path) || query.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        let message = format!("{} is not a local AI endpoint", safe_line(&path, 80));
        return answer(&res, 404, "not_found_error", &message);
    }
    let method = if req.method.is_empty() { "GET".to_string() } else { req.method.to_ascii_uppercase() };
    let wanted = if path == "/v1/audio/voices" { "GET" } else { "POST" };
    if method != wanted {
        return answer(&res, 405, "invalid_request_error", &format!("{path} takes {wanted}"));
    }
    let Some(local_ai) = local_ai.filter(|l| l.enabled()) else {
        let message = "local AI is not enabled on this proxy (set localAI.enabled in its config)";
        return answer(&res, 503, "api_error", message);
    };
    let declared = req.headers.get("content-length").map_or(f64::NAN, js::parse_number);
    if declared.is_finite() && declared > MAX_PASSTHROUGH_BODY as f64 {
        return too_large(&res);
    }
    let endpoint = match local_ai.ensure_running().await {
        Ok(endpoint) => endpoint,
        Err(err) => {
            let message = format!("local AI is not available: {}", safe_line(&err.message, 300));
            return answer(&res, 503, "api_error", &message);
        }
    };
    let mut headers = Headers::new();
    headers.set("authorization", format!("Bearer {}", endpoint.key));
    let has_body = method != "GET";
    for name in REQUEST_HEADERS {
        if let Some(value) = req.headers.get(name).filter(|_| has_body || name != "content-length") {
            headers.set(name, value);
        }
    }
    let over = Rc::new(Cell::new(false));
    let body = if has_body {
        let body = std::mem::replace(&mut req.body, ByteStream::empty());
        RequestBody::Stream(ByteStream::new(Capped { body, received: 0, over: over.clone() }))
    } else {
        RequestBody::Empty
    };
    let sent = loopback_url(endpoint.port, &format!("{path}{query}")).map(|url| {
        client::request(ClientRequest { url, method, headers, body, agent: loopback(endpoint.port), lookup: None })
    });
    let response = match sent {
        Ok(sent) => tokio::select! {
            biased;
            response = sent => response,
            // The client left: dropping the request cuts the connection to the instance.
            () = res.closed() => return,
        },
        Err(err) => Err(err),
    };
    if over.get() {
        too_large(&res);
        return req.destroy();
    }
    let mut response = match response {
        Ok(response) => response,
        Err(err) => {
            let message = format!("local AI did not answer: {}", safe_line(&err.message, 200));
            return answer(&res, 502, "api_error", &message);
        }
    };
    let mut head = Headers::new();
    for name in RESPONSE_HEADERS {
        if let Some(value) = response.headers.get(name) {
            head.set(name, value);
        }
    }
    res.write_head(if response.status == 0 { 502 } else { response.status }, head);
    loop {
        let chunk = tokio::select! {
            chunk = response.body.next() => chunk,
            () = res.closed() => return,
        };
        match chunk {
            Some(Ok(chunk)) => {
                if !res.write(chunk).await {
                    return;
                }
            }
            Some(Err(_)) => return res.destroy(),
            None => return res.end(),
        }
    }
}

#[cfg(test)]
mod tests;
