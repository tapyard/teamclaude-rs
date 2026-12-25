//! Installing, switching and rolling back releases (`src/deploy/manager.js`).

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::git_releases::{
    GitReleaseStore, Release, ReleaseStore, RemoteBefore, SWITCH_REMOTE_HINT, Selection, local_source,
    validate_remote_url, validate_requested_ref,
};
use super::launcher::{
    self, Bootstrap, Discover, Handoff, HandoffOutcome, LAUNCHER_OWNER, LauncherChoice, NODE_ENTRY, RUN_SCRIPT,
    Removal, ResolvedNpm, RestoreLookup, SavedLauncher, release_binary,
};
use super::layout::{self, Layout};
use super::process::{
    Run, RunOptions, args, current_uid, default_runner, dirname, is_at_or_below, is_executable, join,
};
use super::running::{Process, Running, StartCommand, Uninterrupted};
use super::service::{
    Backup, DeployService, MainPid, SERVICE_STATE_UNKNOWN, ServiceAdapter, Sleep, is_deployment_owned_definition,
    is_up, make_temp_dir, parse_show, real_sleep, render_launch_agent, render_systemd_service, state_unknown, temp_dir,
};
use crate::cli_client::full_scope_key;
use crate::error::{Error, Result};
use crate::safe_text::safe_line;
use crate::transport::fetch::{FetchFn, FetchOptions, Redirect, fetch};
use crate::{brand, clock, config, console_log, console_warn, env, js};

pub const TEST_TIMEOUT_MS: u64 = 120_000;
/// The whole candidate suite, not one test: it runs serially on what is typically the smallest host there is.
pub const SUITE_TIMEOUT_MS: f64 = 30.0 * 60_000.0;
pub const HEALTH_ATTEMPTS: u32 = 20;
pub const HEALTH_INTERVAL_MS: f64 = 1_000.0;
const HEALTH_DEADLINE_MS: f64 = 45_000.0;
const HEALTH_PROBE_TIMEOUT_MS: f64 = 5_000.0;
/// The calibrated cap for the candidate check, measured on the production-shaped host.
pub const CANDIDATE_MEMORY_MAX: &str = "300M";
pub const CANDIDATE_SWAP_MAX: &str = "512M";
pub const CANDIDATE_CPU_WEIGHT: u32 = 20;
pub const CANDIDATE_OOM_SCORE_ADJ: u32 = 500;
pub const CANDIDATE_NICE: u32 = 19;
/// `TEAMROUTER_DEPLOY_TEST_MEMORY_MAX` and `TEAMROUTER_DEPLOY_TEST_SWAP_MAX`: other caps.
const CANDIDATE_MEMORY_MAX_ENV: &str = "DEPLOY_TEST_MEMORY_MAX";
const CANDIDATE_SWAP_MAX_ENV: &str = "DEPLOY_TEST_SWAP_MAX";
/// `TEAMROUTER_DEPLOY_BINARY`: the prebuilt binary put into a release that ships none.
pub const BINARY_SOURCE: &str = "DEPLOY_BINARY";
/// `TEAMROUTER_DEPLOY_BUILD`: a shell command, run in such a release, that leaves `bin/teamclaude` there.
pub const BUILD_COMMAND: &str = "DEPLOY_BUILD";
const BUILD_TIMEOUT_MS: f64 = 2.0 * 60.0 * 60_000.0;
const COMMAND_TIMEOUT_MS: f64 = 30_000.0;

pub type Fut<T> = LocalBoxFuture<'static, Result<T>>;
type Hook<F> = Option<Rc<F>>;
/// A check of the deployment root against its metadata, before it is removed.
type RootCheck = dyn Fn(&Layout, &Value) -> Result<()>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LauncherState {
    pub exists: bool,
    pub owned: bool,
    pub symlink: bool,
}

/// What a manager may be given in place of the real thing; `None` is the real thing.
#[derive(Clone)]
#[allow(clippy::type_complexity, reason = "each field is one function the sample lets a caller inject")]
pub struct Dependencies {
    pub layout: Layout,
    pub run: Option<Run>,
    pub store: Option<Rc<dyn ReleaseStore>>,
    pub service: Option<Rc<dyn DeployService>>,
    pub load_config: Hook<dyn Fn() -> Result<Option<Value>>>,
    pub read_deployment: Hook<dyn Fn(&Layout) -> Result<Option<Value>>>,
    pub write_deployment: Hook<dyn Fn(&Layout, &Value) -> Result<()>>,
    pub discover_bootstrap: Hook<dyn Fn() -> Result<Bootstrap>>,
    pub choose_launcher_path: Hook<dyn Fn(&Layout) -> LauncherChoice>,
    pub handoff_launcher: Hook<dyn Fn(Handoff) -> Result<HandoffOutcome>>,
    pub validate_uninstall_layout: Hook<dyn Fn(&Layout, &Value) -> Result<()>>,
    pub assert_safe_root_removal: Hook<dyn Fn(&Layout, &Value) -> Result<()>>,
    pub read_service_definition: Hook<dyn Fn() -> Result<String>>,
    pub resolve_npm_restore: Hook<dyn Fn(RestoreLookup) -> Result<ResolvedNpm>>,
    pub restore_global_npm: Hook<dyn Fn(&ResolvedNpm, &Run) -> Result<()>>,
    pub remove_owned_launcher: Hook<dyn Fn(&str) -> Result<Removal>>,
    pub remove_deployment_root: Hook<dyn Fn() -> Result<()>>,
    pub verify_restored_command: Hook<dyn Fn(&ResolvedNpm) -> Result<()>>,
    pub validate_launcher: Hook<dyn Fn(&str) -> Result<LauncherState>>,
    pub stage_launcher: Hook<dyn Fn(&str) -> Result<String>>,
    pub restore_staged_launcher: Hook<dyn Fn(&str, &str) -> Result<()>>,
    pub cleanup_staged_launcher: Hook<dyn Fn(&str) -> Result<()>>,
    pub render_service: Hook<dyn Fn(&Layout, &str) -> String>,
    pub write_run_script: Hook<dyn Fn(&Layout) -> Result<()>>,
    /// Given the release and the Node to run its suite with.
    pub run_candidate_tests: Hook<dyn Fn(Release, String) -> Fut<()>>,
    pub read_health_config: Hook<dyn Fn(&Value) -> Result<Value>>,
    pub fetch: Option<FetchFn>,
    pub check_health: Hook<dyn Fn(Value) -> Fut<Option<i64>>>,
    /// What the process of this pid has to do with this release.
    pub inspect: Hook<dyn Fn(i64, &str) -> Running>,
    /// Whether signals wait while the releases are switched. Only for the command itself: the handlers are the process's.
    pub shield: bool,
    pub sleep: Option<Sleep>,
    pub now: Hook<dyn Fn() -> f64>,
    pub on_stage: Hook<dyn Fn(&str)>,
    pub uid: Option<u32>,
    pub process_env: Option<Vec<(String, String)>>,
    pub exists: Hook<dyn Fn(&str) -> bool>,
    pub candidate_base_dir: Option<String>,
    pub remove_candidate_home: Hook<dyn Fn(&str)>,
    pub warn: Hook<dyn Fn(&str)>,
    pub log: Hook<dyn Fn(&str)>,
}

impl Dependencies {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            run: None,
            store: None,
            service: None,
            load_config: None,
            read_deployment: None,
            write_deployment: None,
            discover_bootstrap: None,
            choose_launcher_path: None,
            handoff_launcher: None,
            validate_uninstall_layout: None,
            assert_safe_root_removal: None,
            read_service_definition: None,
            resolve_npm_restore: None,
            restore_global_npm: None,
            remove_owned_launcher: None,
            remove_deployment_root: None,
            verify_restored_command: None,
            validate_launcher: None,
            stage_launcher: None,
            restore_staged_launcher: None,
            cleanup_staged_launcher: None,
            render_service: None,
            write_run_script: None,
            run_candidate_tests: None,
            read_health_config: None,
            fetch: None,
            check_health: None,
            inspect: None,
            shield: false,
            sleep: None,
            now: None,
            on_stage: None,
            uid: None,
            process_env: None,
            exists: None,
            candidate_base_dir: None,
            remove_candidate_home: None,
            warn: None,
            log: None,
        }
    }
}

/// `commandFailed`, on a runner that did not throw.
fn failed(code: i32) -> bool {
    code != 0
}

/// The status payload the proxy writes for a healthy server. The exit code of the `status` command is not enough:
/// a JSON 401 renders as an empty display and still exits 0.
fn ready_pid(payload: &Value) -> Option<i64> {
    let pid = payload["server"]["pid"].as_f64().filter(|p| js::is_integer(*p))?;
    (payload["accounts"].is_array() && payload["server"].is_object()).then_some(pid as i64)
}

/// The `server.pid` of a healthy answer from the proxy of `config`.
async fn probe_proxy_health(config: &Value, fetch_impl: Option<&FetchFn>) -> Option<i64> {
    let proxy = &config["proxy"];
    let port = proxy.get("port").map_or(f64::NAN, js::number_of);
    if !js::is_integer(port) || !(1.0..=65535.0).contains(&port) {
        return None;
    }
    // Dial where the unit binds. A wildcard is not an address; loopback is.
    let configured = proxy["host"].as_str().filter(|h| !h.is_empty()).unwrap_or("127.0.0.1");
    let host = if configured == "0.0.0.0" || configured == "::" { "127.0.0.1" } else { configured };
    let authority = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    let mut options = FetchOptions {
        // The answer must come from the listener we configured, not a redirect to another host.
        redirect: Redirect::Error,
        ..FetchOptions::default()
    }
    .with_timeout(HEALTH_PROBE_TIMEOUT_MS);
    // Judged as the server judges it: a value that is also the key of an inference-only client reads no status.
    if let Some(key) = full_scope_key(proxy).filter(|key| !key.is_empty()) {
        options = options.with_header("x-api-key", key);
    }
    let url = format!("http://{authority}:{}/teamclaude/status", js::to_string(port));
    let request = match fetch_impl {
        Some(stub) => stub(url, options),
        None => Box::pin(async move { fetch(&url, options).await }),
    };
    let response = request.await.ok()?;
    if !response.ok() {
        return None;
    }
    ready_pid(&response.json().await.ok()?)
}

/// An unknown systemd state must not start a rollback: the original job may still complete, and changing the links
/// under it would make it worse.
fn unknown_state_failure(error: Error) -> Error {
    Error::new(format!(
        "{}. The release links were left as they are (not rolled back automatically). \
         Check the service with `systemctl status teamclaude`, then either run `systemctl restart teamclaude` or \
         restore the previous links and restart as described in docs/deployment.md.",
        error.message
    ))
    .with_cause(error)
}

/// The same in the middle of a rollback; `links` says where they point now.
fn unknown_rollback_failure(candidate: &Error, unknown: Error, links: &str) -> Error {
    Error::new(format!(
        "Candidate deployment failed: {}. The rollback could not be finished: {}. {links} \
         Check the service with `systemctl status teamclaude`, then follow \"Recovering from an unknown systemd \
         state\" in docs/deployment.md.",
        candidate.message, unknown.message
    ))
    .with_cause(unknown)
}

const LINKS_LEFT: &str = "The release links were left as they are.";

fn is_unknown_state(error: &Error) -> bool {
    error.is(SERVICE_STATE_UNKNOWN)
}

fn aggregate(errors: Vec<Error>, message: String) -> Error {
    let mut error = Error::new(message).with_name("AggregateError");
    error.errors = errors;
    error
}

/// `^\d+[KMG]?$`.
fn is_limit(value: &str) -> bool {
    let digits = value.strip_suffix(['K', 'M', 'G']).unwrap_or(value);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_zero_limit(value: &str) -> bool {
    value.strip_suffix(['K', 'M', 'G']).unwrap_or(value).bytes().all(|b| b == b'0')
}

/// What a failed install has to put back.
struct InstallUndo<'a> {
    backup: Option<&'a Backup>,
    /// The links as they were, and whether they were moved.
    original: &'a Selection,
    links_moved: bool,
    /// The repository's remote, when it was switched.
    remote: Option<&'a RemoteBefore>,
    /// The `teamclaude` command, when it may have been replaced.
    launcher: Option<(&'a SavedLauncher, &'a str)>,
}

struct Teardown {
    verified: bool,
    detail: String,
}

pub struct DeployManager {
    deps: Dependencies,
    run: Run,
    store: Rc<dyn ReleaseStore>,
    service: Rc<dyn DeployService>,
}

pub fn create_deploy_manager(deps: Dependencies) -> DeployManager {
    let run = deps.run.clone().unwrap_or_else(|| default_runner(COMMAND_TIMEOUT_MS));
    let store = deps
        .store
        .clone()
        .unwrap_or_else(|| Rc::new(GitReleaseStore { run: run.clone(), ..GitReleaseStore::new(deps.layout.clone()) }));
    let service = deps
        .service
        .clone()
        .unwrap_or_else(|| Rc::new(ServiceAdapter { run: run.clone(), ..ServiceAdapter::new(deps.layout.clone()) }));
    DeployManager { deps, run, store, service }
}

impl DeployManager {
    fn layout(&self) -> &Layout {
        &self.deps.layout
    }

    fn uid(&self) -> u32 {
        self.deps.uid.unwrap_or_else(current_uid)
    }

    fn process_env(&self) -> Vec<(String, String)> {
        self.deps.process_env.clone().unwrap_or_else(env::all)
    }

    fn env_value(&self, name: &str) -> Option<String> {
        self.process_env().into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    fn exists(&self, path: &str) -> bool {
        match &self.deps.exists {
            Some(exists) => exists(path),
            None => std::path::Path::new(path).exists(),
        }
    }

    fn warn(&self, message: &str) {
        match &self.deps.warn {
            Some(warn) => warn(message),
            None => console_warn!("{message}"),
        }
    }

    fn log(&self, message: &str) {
        match &self.deps.log {
            Some(log) => log(message),
            None => console_log!("{message}"),
        }
    }

    async fn sleep(&self, ms: f64) {
        match &self.deps.sleep {
            Some(sleep) => sleep(ms).await,
            None => real_sleep()(ms).await,
        }
    }

    fn read_deployment(&self) -> Result<Option<Value>> {
        match &self.deps.read_deployment {
            Some(read) => read(self.layout()),
            None => layout::read_deployment(self.layout()),
        }
    }

    fn write_deployment(&self, value: &Value) -> Result<()> {
        match &self.deps.write_deployment {
            Some(write) => write(self.layout(), value),
            None => layout::write_deployment(self.layout(), value),
        }
    }

    fn write_run_script(&self) -> Result<()> {
        match &self.deps.write_run_script {
            Some(write) => write(self.layout()),
            None => launcher::write_run_script(self.layout()),
        }
    }

    fn render_service(&self, node_path: &str) -> String {
        match &self.deps.render_service {
            Some(render) => render(self.layout(), node_path),
            None if self.layout().kind == "systemd" => render_systemd_service(self.layout(), node_path),
            None => render_launch_agent(self.layout(), node_path),
        }
    }

    fn read_service_definition(&self) -> Result<String> {
        if let Some(read) = &self.deps.read_service_definition {
            return read();
        }
        let path = &self.layout().service_file;
        let lstat = || std::fs::symlink_metadata(path).map_err(|err| Error::fs("lstat", path, &err));
        let before = lstat()?;
        if !before.is_file() {
            return Err(Error::new(format!("Service definition must be a regular file: {path}")));
        }
        let contents = launcher::read_lossy(path).map_err(|err| Error::fs("open", path, &err))?;
        let after = lstat()?;
        use std::os::unix::fs::MetadataExt;
        if !after.is_file() || before.dev() != after.dev() || before.ino() != after.ino() {
            return Err(Error::new(format!("Service definition changed during inspection: {path}")));
        }
        Ok(contents)
    }

    // ── releases ────────────────────────────────────────────────

    fn binary_source(&self) -> Option<String> {
        let env = self.process_env();
        brand::env_var_in(BINARY_SOURCE, |name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
            .filter(|v| !v.is_empty())
    }

    /// A tree the Node version would run, as opposed to the sources of this program.
    fn is_node_release(&self, release: &str) -> bool {
        self.exists(&join(release, NODE_ENTRY)) && !self.exists(&join(release, "Cargo.toml"))
    }

    /// Give a fresh release its binary. A server too small to compile gets a prebuilt one: the file named by
    /// `TEAMROUTER_DEPLOY_BINARY`, else the one the ref ships, else the output of `TEAMROUTER_DEPLOY_BUILD`.
    fn prepare_release(&self, release: &Release) -> Result<()> {
        let source = self.binary_source();
        if self.is_node_release(&release.path) {
            if let Some(source) = source {
                self.warn(&format!(
                    "teamrouter deploy: ignoring {}={source}: {} is a Node release",
                    brand::env_name_in(BINARY_SOURCE, |name| self.env_value(name)),
                    release.path
                ));
            }
            return Ok(());
        }
        let binary = release_binary(&release.path);
        if let Some(source) = source {
            return install_binary(&source, &binary);
        }
        if self.exists(&binary) {
            return Ok(());
        }
        let environment = self.process_env();
        let build = brand::env_var_in(BUILD_COMMAND, |name| {
            environment.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
        })
        .filter(|v| !v.is_empty());
        if let Some(build) = build {
            let clean = environment
                .iter()
                .filter(|(k, _)| {
                    k != "NODE_OPTIONS" && !k.starts_with(brand::ENV_PREFIX) && !k.starts_with(brand::LEGACY_ENV_PREFIX)
                })
                .cloned()
                .collect();
            let options = RunOptions {
                cwd: Some(release.path.clone()),
                timeout_ms: Some(BUILD_TIMEOUT_MS),
                inherit: true,
                env: Some(clean),
                kill_hard: true,
            };
            self.log(&format!("teamrouter deploy: building the release with TEAMROUTER_{BUILD_COMMAND}"));
            let result = (self.run)("sh", &args(&["-c", &build]), &options)?;
            if failed(result.code) {
                return Err(Error::new(format!("the release build exited {}", result.code)));
            }
            if !self.exists(&binary) {
                return Err(Error::new(format!("the release build left no binary at {binary}")));
            }
            return Ok(());
        }
        if self.exists(&join(&release.path, "Cargo.toml")) {
            return Err(Error::new(format!(
                "this release has no binary: set TEAMROUTER_{BINARY_SOURCE}=/path/to/a/built/teamclaude, \
                 deploy a ref that ships {}, or set TEAMROUTER_{BUILD_COMMAND} (release kept at {})",
                launcher::RELEASE_BINARY,
                release.path
            )));
        }
        Ok(())
    }

    /// Whether the release already selected may stand for a new candidate: it is not to be changed in place.
    fn is_reusable(&self, release: &Release) -> bool {
        let Some(source) = self.binary_source() else { return true };
        if self.is_node_release(&release.path) {
            return true;
        }
        let digest = |path: &str| std::fs::read(path).ok().map(crate::crypto::sha256_hex);
        digest(&source).is_some_and(|wanted| digest(&release_binary(&release.path)) == Some(wanted))
    }

    /// A unit installed by the Node version starts `current/src/index.js` itself and cannot start a binary.
    fn require_starter_for(&self, release: &str) -> Result<()> {
        if !self.exists(&release_binary(release)) {
            return Ok(());
        }
        match self.read_service_definition() {
            Ok(definition) if is_deployment_owned_definition(&definition) && !definition.contains(RUN_SCRIPT) => {
                Err(Error::new(
                    "the installed service starts releases with Node and cannot start this one. \
                     Run once: teamrouter deploy install <git-url> --ref <ref>",
                ))
            }
            _ => Ok(()),
        }
    }

    // ── candidate check ─────────────────────────────────────────

    fn command_on_path(&self, name: &str) -> bool {
        let path = self.env_value("PATH").unwrap_or_default();
        path.split(':').any(|directory| !directory.is_empty() && self.exists(&join(directory, name)))
    }

    fn candidate_limit(&self, variable: &str, fallback: &str, allow_zero: bool) -> String {
        let read = |name: &str| self.env_value(name);
        let Some(value) = brand::env_var_in(variable, read).filter(|v| !v.is_empty()) else { return fallback.into() };
        // MemoryMax=0 is rejected by systemd 249; zero is meaningful only for swap.
        if !is_limit(&value) || (!allow_zero && is_zero_limit(&value)) {
            let name = brand::env_name_in(variable, read);
            self.warn(&format!("teamrouter deploy: ignoring invalid {name}={value}; using {fallback}"));
            return fallback.into();
        }
        value
    }

    /// A root Linux host with a working system manager can put the whole check in one capped cgroup; without that,
    /// the best we can do is deprioritise it.
    fn has_candidate_manager(&self) -> Result<bool> {
        if self.layout().platform != "linux" || self.uid() != 0 || !self.exists("/run/systemd/system") {
            return Ok(false);
        }
        let options = RunOptions { env: Some(self.process_env()), ..RunOptions::timeout(5_000.0) };
        let result = (self.run)("systemctl", &args(&["is-system-running"]), &options)?;
        Ok(matches!(result.stdout.trim(), "running" | "degraded"))
    }

    /// What is run in a candidate: the suite of a Node release, or the binary's own start-up check.
    fn candidate_argv(&self, release: &str, node_path: &str) -> Vec<String> {
        let binary = release_binary(release);
        if self.exists(&binary) {
            return vec![binary, "version".into()];
        }
        let mut argv = vec![
            node_path.to_string(),
            "--test".into(),
            "--test-concurrency=1".into(),
            format!("--test-timeout={TEST_TIMEOUT_MS}"),
        ];
        if self.exists(&join(release, "test-helpers/isolate-env.js")) {
            argv.extend(args(&["--import", "./test-helpers/isolate-env.js"]));
        }
        argv
    }

    /// Built, not inherited: a candidate must not see the deploy process's NODE_OPTIONS or its real HOME and
    /// config, or it can write to the live installation's state while that installation is still serving.
    fn candidate_env(&self, home: &str) -> Vec<(String, String)> {
        let or = |name: &str, fallback: &str| {
            self.env_value(name).filter(|v| !v.is_empty()).unwrap_or_else(|| fallback.into())
        };
        [
            ("PATH", or("PATH", "/usr/local/bin:/usr/bin:/bin")),
            ("LANG", or("LANG", "C")),
            ("LC_ALL", or("LC_ALL", "C")),
            ("HOME", home.to_string()),
            ("XDG_CONFIG_HOME", join(home, ".config")),
            ("XDG_DATA_HOME", join(home, ".local/share")),
            ("XDG_STATE_HOME", join(home, ".local/state")),
            ("XDG_CACHE_HOME", join(home, ".cache")),
            ("TMPDIR", home.to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
    }

    /// A scope is not a child of systemd-run, so a timeout or an early runner death has to stop it through the
    /// manager. A missing scope answers `inactive` with no job; a failed probe says nothing and is retried.
    async fn stop_candidate_scope(&self, unit: &str) -> Result<Teardown> {
        let deadline = clock::now_ms() + 15_000.0;
        let (mut active, mut sub, mut job) = (String::new(), String::new(), String::new());
        let mut last_error = String::new();
        let mut attempt = 0;
        while attempt < 15 && clock::now_ms() < deadline {
            let shown = (self.run)(
                "systemctl",
                &args(&["show", "-p", "ActiveState,SubState,Job", unit]),
                &RunOptions::timeout(2_000.0),
            )?;
            let said = |result: &super::process::RunResult| {
                [result.stderr.as_str(), result.stdout.as_str()]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .map_or_else(|| format!("exit {}", result.code), |s| s.trim().to_string())
            };
            if shown.code == 0 {
                let state = parse_show(&shown.stdout);
                let get = |key: &str| state.get(key).copied().unwrap_or("").to_string();
                (active, sub, job) = (get("ActiveState"), get("SubState"), get("Job"));
                if job.is_empty() && matches!(active.as_str(), "" | "inactive" | "failed") {
                    return Ok(Teardown { verified: true, detail: "inactive".into() });
                }
            } else {
                last_error = said(&shown);
            }
            let killed =
                (self.run)("systemctl", &args(&["kill", "--signal=KILL", unit]), &RunOptions::timeout(10_000.0))?;
            if killed.code != 0 {
                last_error = said(&killed);
            }
            if attempt < 14 && clock::now_ms() < deadline {
                self.sleep(1_000.0).await;
            }
            attempt += 1;
        }
        let detail = if !active.is_empty() {
            let sub = if sub.is_empty() { "unknown" } else { &sub };
            let pending = if job.is_empty() { "" } else { ", job pending" };
            format!("{active}/{sub}{pending}")
        } else if !last_error.is_empty() {
            last_error
        } else {
            "no successful status probe".into()
        };
        Ok(Teardown { verified: false, detail })
    }

    async fn run_in_home(&self, release: &Release, node_path: &str, home: &str, teardown: &mut Teardown) -> Result<()> {
        let argv = self.candidate_argv(&release.path, node_path);
        // systemd 249 names the scope <unit>.scope and expands a bare name passed to systemctl to .service, so
        // both the launch and the kill use the full name.
        let unit = format!("{}.scope", super::process::basename(home));
        let managed = self.has_candidate_manager()?;
        let niced: Vec<String> = args(&["-n", &CANDIDATE_NICE.to_string()]).into_iter().chain(argv).collect();
        let choomed: Vec<String> = args(&["-n", &CANDIDATE_OOM_SCORE_ADJ.to_string(), "--", "nice"])
            .into_iter()
            .chain(niced.iter().cloned())
            .collect();
        let (command, command_argv) = if managed {
            let memory = self.candidate_limit(CANDIDATE_MEMORY_MAX_ENV, CANDIDATE_MEMORY_MAX, false);
            let swap = self.candidate_limit(CANDIDATE_SWAP_MAX_ENV, CANDIDATE_SWAP_MAX, true);
            let mut all = args(&["--scope", "--quiet", "--collect", &format!("--unit={unit}")]);
            all.extend(args(&[
                "-p",
                &format!("MemoryMax={memory}"),
                "-p",
                &format!("MemorySwapMax={swap}"),
                "-p",
                &format!("CPUWeight={CANDIDATE_CPU_WEIGHT}"),
                "--",
                "choom",
            ]));
            all.extend(choomed);
            self.log(&format!(
                "teamrouter deploy: running candidate tests in a systemd scope ({unit}, MemoryMax={memory}, \
                 MemorySwapMax={swap})"
            ));
            ("systemd-run", all)
        } else if self.layout().platform == "linux" && self.command_on_path("choom") {
            self.log("teamrouter deploy: running candidate tests with choom and nice");
            ("choom", choomed)
        } else {
            self.log("teamrouter deploy: running candidate tests with nice only");
            ("nice", niced)
        };
        let options = RunOptions {
            cwd: Some(release.path.clone()),
            timeout_ms: Some(SUITE_TIMEOUT_MS),
            inherit: true,
            env: Some(self.candidate_env(home)),
            // A preload can trap SIGTERM and keep the runner alive past the deadline. A timeout is a failure even
            // when the runner afterwards reports exit code 0.
            kill_hard: true,
        };
        let result = (self.run)(command, &command_argv, &options);
        // The runner can exit while workers it started are still alive (an OOM-killed one is the common case):
        // tear the scope down on every outcome.
        if managed {
            *teardown = self.stop_candidate_scope(&unit).await?;
        }
        if !teardown.verified {
            let outcome = match &result {
                Err(error) => format!("the runner failed: {}", error.message),
                Ok(r) if r.timed_out => "the runner timed out".into(),
                Ok(r) if failed(r.code) => format!("the runner exited {}", r.code),
                Ok(_) => "the runner exited 0".into(),
            };
            return Err(Error::new(format!(
                "candidate test scope {unit} could not be verified stopped ({}); the temporary home was kept at \
                 {home} ({outcome})",
                teardown.detail
            )));
        }
        let result = result?;
        if result.timed_out {
            return Err(Error::new("candidate tests timed out"));
        }
        if failed(result.code) {
            return Err(Error::new(format!("candidate tests exited {}", result.code)));
        }
        Ok(())
    }

    async fn test_candidate(&self, release: &Release, node_path: &str) -> Result<()> {
        if let Some(run_tests) = &self.deps.run_candidate_tests {
            return run_tests(release.clone(), node_path.to_string()).await;
        }
        let base = self
            .deps
            .candidate_base_dir
            .clone()
            .unwrap_or_else(|| if self.layout().platform == "darwin" { temp_dir() } else { "/var/tmp".into() });
        // A directory of its own: a timestamp alone would let two runs, or a leftover, share one home.
        let home = make_temp_dir(&join(&base, "teamclaude-candidate-"))?;
        let mut teardown = Teardown { verified: true, detail: "not managed".into() };
        let outcome = self.run_in_home(release, node_path, &home, &mut teardown).await;
        if teardown.verified {
            match &self.deps.remove_candidate_home {
                Some(remove) => remove(&home),
                None => {
                    let _ = std::fs::remove_dir_all(&home);
                }
            }
        }
        outcome
    }

    // ── health ──────────────────────────────────────────────────

    /// Read the config the unit was installed with: this command may run with another HOME or TEAMROUTER_CONFIG
    /// than the service does.
    async fn check_health(&self, metadata: &Value) -> Result<Option<i64>> {
        if let Some(check) = &self.deps.check_health {
            return check(metadata.clone()).await;
        }
        let config = match &self.deps.read_health_config {
            Some(read) => read(metadata),
            None => {
                let path = metadata["configPath"].as_str().unwrap_or_default();
                std::fs::read(path).map_err(|err| Error::fs("open", path, &err)).and_then(|b| js::parse_bytes(&b))
            }
        };
        match config {
            Ok(config) => Ok(probe_proxy_health(&config, self.deps.fetch.as_ref()).await),
            Err(_) => Ok(None),
        }
    }

    /// The baseline read is retried; if it stays unreadable the caller refuses before touching the release links.
    async fn baseline_main_pid(&self) -> Result<i64> {
        for attempt in 1..=3 {
            if let MainPid::Pid(pid) = self.service.main_pid()? {
                return Ok(pid);
            }
            if attempt < 3 {
                self.sleep(1_000.0).await;
            }
        }
        Err(Error::new(
            "cannot read the running teamrouter service MainPID; refusing to restart and leaving the release links \
             unchanged",
        ))
    }

    fn inspect(&self, pid: i64, release: &str) -> Running {
        match &self.deps.inspect {
            Some(inspect) => inspect(pid, release),
            None => Process::read(pid).runs(self.layout(), release),
        }
    }

    /// `release` is the one that has to run; `None` when it was another program before this command, which is then put
    /// back.
    async fn wait_for_health(
        &self,
        metadata: &Value,
        previous_main_pid: Option<i64>,
        release: Option<&str>,
    ) -> Result<()> {
        let deadline = clock::now_ms() + HEALTH_DEADLINE_MS;
        let mut identity_unknown = None;
        for attempt in 1..=HEALTH_ATTEMPTS {
            if clock::now_ms() >= deadline {
                break;
            }
            let state = self.service.status()?;
            identity_unknown = None;
            if js::truthy(&state["running"])
                && let Some(http_pid) = self.check_health(metadata).await?.filter(|pid| *pid != 0)
            {
                // launchd identity is parked with macOS; the HTTP answer is enough.
                if self.layout().platform != "linux" {
                    return Ok(());
                }
                match self.service.main_pid()? {
                    MainPid::Pid(pid) if pid > 0 => {
                        if Some(pid) != previous_main_pid && pid == http_pid {
                            match release.map_or(Running::Selected, |release| self.inspect(pid, release)) {
                                Running::Selected => return Ok(()),
                                // No later answer of this process makes it another program.
                                Running::Other(program) => return Err(self.runs_another(&program, release)),
                                Running::Unreadable => identity_unknown = Some("process"),
                            }
                        }
                    }
                    // The service answers but its process cannot be identified.
                    _ => identity_unknown = Some("MainPID"),
                }
            }
            if attempt < HEALTH_ATTEMPTS && clock::now_ms() < deadline {
                self.sleep(HEALTH_INTERVAL_MS).await;
            }
        }
        if let Some(what) = identity_unknown {
            return Err(state_unknown(format!(
                "deployment is answering HTTP but its {what} cannot be read after {HEALTH_ATTEMPTS} attempts; state \
                 unknown"
            )));
        }
        Err(Error::new(format!("deployment did not become healthy after {HEALTH_ATTEMPTS} attempts")))
    }

    fn runs_another(&self, program: &str, release: Option<&str>) -> Error {
        let start = self.service.start_command().ok().flatten().unwrap_or_default();
        let overriding = start.overriding();
        let by = if overriding.is_empty() { String::new() } else { format!(" (see {})", overriding.join(", ")) };
        Error::new(format!(
            "the service answers, but what it runs is not the selected release {}: {program}{by}",
            release.unwrap_or_default()
        ))
    }

    /// What the service would start instead of the selected release.
    fn other_start(&self, launcher: Option<&str>) -> Result<Option<StartCommand>> {
        Ok(self.service.start_command()?.filter(|start| !start.starts_the_selected(self.layout(), launcher)))
    }

    /// Refuse, before anything changes, to switch releases under a service that would not start them. `rewrites` is for
    /// an install, which writes the unit anew: only a drop-in would still be in its way.
    fn require_own_start(&self, launcher: Option<&str>, rewrites: bool) -> Result<()> {
        let Some(start) = self.other_start(launcher)? else { return Ok(()) };
        if let Some(refusal) = overridden(&start) {
            let selected = self.store.read_selection().ok().and_then(|selection| selection.current);
            let selected = selected.map_or_else(String::new, |path| format!(", {path}"));
            return Err(Error::new(format!(
                "nothing was changed: {refusal}. Without the file `systemctl restart teamclaude` starts the release that \
                 is selected now{selected}. `teamrouter deploy uninstall` works as it is and leaves the file"
            )));
        }
        if rewrites {
            return Ok(());
        }
        Err(Error::new(format!(
            "nothing was changed: the installed service does not start the selected release, but: {}. Run once: \
             teamrouter deploy install <git-url> --ref <ref>",
            safe_line(&start.argv, 300)
        )))
    }

    /// From here to the end of the operation no signal ends it half-way.
    fn uninterrupted(&self) -> Option<Uninterrupted> {
        self.deps.shield.then(Uninterrupted::begin)
    }

    /// Restart the service, whatever became of the starts before.
    async fn restart_service(&self) -> Result<()> {
        self.service.forget_failures()?;
        self.service.restart().await
    }
}

/// Which drop-in makes the service start something else, and what to do about it; `None` when none does.
fn overridden(start: &StartCommand) -> Option<String> {
    let files = start.overriding().join(", ");
    (!files.is_empty()).then(|| {
        format!(
            "the service would not start the selected release, since {files} sets another ExecStart: {}. Remove that \
             file, or its ExecStart lines, then run `systemctl daemon-reload` and this command again",
            safe_line(&start.argv, 300)
        )
    })
}

/// Copy a built binary into a release, whole.
fn install_binary(source: &str, target: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if !std::path::Path::new(source).is_absolute() || !is_executable(source) {
        return Err(Error::new(format!(
            "TEAMROUTER_{BINARY_SOURCE} must be the absolute path of an executable file: {source}"
        )));
    }
    let directory = dirname(target);
    std::fs::create_dir_all(&directory).map_err(|err| Error::fs("mkdir", &directory, &err))?;
    let temporary = format!("{target}.next-{}-{}", std::process::id(), crate::crypto::random_uuid());
    let copied = std::fs::copy(source, &temporary)
        .and_then(|_| std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)))
        .and_then(|()| std::fs::rename(&temporary, target))
        .map_err(|err| Error::fs("copyfile", source, &err));
    if copied.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    copied
}

// ── operations ──────────────────────────────────────────────────

impl DeployManager {
    fn preflight(&self, remote_url: &str, git_ref: &str) -> Result<Bootstrap> {
        if let Some(on_stage) = &self.deps.on_stage {
            on_stage("preflight");
        }
        let layout = self.layout();
        if layout.platform != "linux" && layout.platform != "darwin" {
            return Err(Error::new(format!("teamrouter deploy supports Linux and macOS, not {}", layout.platform)));
        }
        layout::assert_mutation_allowed(layout, self.uid())?;
        if is_at_or_below(&layout.root, &layout.config_path) {
            return Err(Error::new(format!(
                "TeamRouter config cannot be stored inside the deployment root: {}",
                layout.config_path
            )));
        }
        // It is written into the unit, where a line break would start a directive of its own.
        if layout.config_path.chars().any(char::is_control) {
            return Err(Error::new(format!(
                "Cannot write a systemd unit with a control character in {}",
                js::json::quote(&layout.config_path)
            )));
        }
        validate_remote_url(remote_url)?;
        validate_requested_ref(git_ref)?;
        let config = match &self.deps.load_config {
            Some(load) => load()?,
            None => config::load_config()?,
        };
        let eligible = layout::validate_install_config(config.as_ref());
        if let Some(reason) = eligible.reason {
            return Err(Error::new(format!("TeamRouter config is not deployable: {reason}")));
        }
        let bootstrap = match &self.deps.discover_bootstrap {
            Some(discover) => discover()?,
            None => {
                // The Node an earlier deployment recorded: a non-interactive PATH may not have it.
                let recorded = self.read_deployment().ok().flatten();
                launcher::discover_bootstrap(Discover {
                    exec_path: recorded.and_then(|m| m["nodePath"].as_str().map(str::to_string)),
                    ..Discover::default()
                })?
            }
        };
        let git = (self.run)("git", &args(&["--version"]), &RunOptions::timeout(5_000.0))?;
        if failed(git.code) {
            return Err(Error::new("Git is required for teamrouter deploy install"));
        }
        Ok(bootstrap)
    }

    fn require_metadata(&self, mutation: bool) -> Result<Value> {
        let Some(metadata) = self.read_deployment()? else {
            return Err(Error::new("Git deployment is not installed. Run: teamrouter deploy install <git-url>"));
        };
        if mutation {
            layout::assert_mutation_allowed(self.layout(), self.uid())?;
        }
        Ok(metadata)
    }

    fn log_command(&self) -> String {
        if self.layout().kind == "systemd" {
            "teamrouter deploy logs --no-follow".into()
        } else {
            format!("tail -n 100 {}", self.layout().log_file.as_deref().unwrap_or("null"))
        }
    }

    fn rollback_aggregate(&self, candidate: Error, rollback: Error) -> Error {
        let message = format!(
            "Candidate deployment failed: {}. Rollback also failed: {}. Inspect logs with: {}",
            candidate.message,
            rollback.message,
            self.log_command()
        );
        aggregate(vec![candidate, rollback], message)
    }

    /// Whether the service is meant to run now, given its MainPID: zero also stands for one that systemd is about to
    /// start again.
    fn is_service_up(&self, main_pid: i64) -> Result<bool> {
        Ok(main_pid > 0 || is_up(&self.service.status()?))
    }

    /// Put the earlier pair of releases back, and fail with what went wrong. A service that was down before is left
    /// down: it has no health to wait for.
    async fn restore_runtime(
        &self,
        selection: &Selection,
        metadata: &Value,
        was_up: bool,
        candidate_error: Error,
    ) -> Error {
        if !was_up {
            return match self.service.stop().await.and_then(|()| self.store.restore_selection(selection)) {
                Ok(()) => candidate_error,
                Err(error) if is_unknown_state(&error) => unknown_rollback_failure(&candidate_error, error, LINKS_LEFT),
                Err(error) => self.rollback_aggregate(candidate_error, error),
            };
        }
        let restored = async {
            self.store.restore_selection(selection)?;
            // Already the recovery path: an unreadable baseline cannot prove the old process changed, so health
            // must at least match the readable MainPID to the HTTP pid (or report unknown state).
            let previous = match self.service.main_pid()? {
                MainPid::Pid(pid) => Some(pid),
                MainPid::Unreadable => None,
            };
            // Stops a candidate that hangs, which a start would not.
            self.restart_service().await?;
            self.wait_for_health(metadata, previous, selection.current.as_deref()).await
        };
        match restored.await {
            Ok(()) => candidate_error,
            Err(error) if is_unknown_state(&error) => {
                unknown_rollback_failure(&candidate_error, error, "The release links select the earlier release again.")
            }
            Err(error) => self.rollback_aggregate(candidate_error, error),
        }
    }

    /// Undo a failed install. The order matters: the candidate is stopped first, since it may be up and only unhealthy,
    /// and a start would then do nothing; the links go back before the unit, which starts what they select. Health is
    /// only asked of a service that ran before.
    async fn undo_install(&self, undo: InstallUndo<'_>, metadata: &Value, error: Error) -> Error {
        // What concerns the service, and the rest.
        let mut errors = Vec::new();
        let mut aside = Vec::new();
        // These two do not depend on the state of the service.
        if let Some(remote) = undo.remote
            && let Err(restore) = self.store.restore_remote(remote)
        {
            aside.push(restore);
        }
        if let Some((launcher, path)) = undo.launcher
            && let Err(restore) = launcher.put_back(path)
        {
            aside.push(restore);
        }
        let stopped = self.service.stop().await;
        if let Err(unknown) = &stopped
            && is_unknown_state(unknown)
        {
            let kept = undo.backup.map_or_else(String::new, |backup| {
                format!(" The service definition that was replaced is kept at {}.", backup.backup_path)
            });
            return unknown_rollback_failure(&error, unknown.clone(), &format!("{LINKS_LEFT}{kept}"));
        }
        let mut selected = true;
        if undo.links_moved
            && let Err(restore) = self.store.restore_selection(undo.original)
        {
            selected = false;
            errors.push(restore);
        }
        // With the candidate still selected the earlier unit has nothing it could start.
        let backup = undo.backup.map(|backup| Backup { was_running: backup.was_running && selected, ..backup.clone() });
        let was_running = backup.as_ref().is_some_and(|backup| backup.was_running);
        if let Err(restore) = self.service.restore(backup.as_ref()) {
            errors.push(restore);
            if was_running {
                // The unit that is there runs either kind of release.
                let _ = self.service.start();
            }
        }
        let mut candidate_pid = None;
        if let Err(stop) = stopped {
            // The candidate may still be there: only a restart gets past it.
            candidate_pid = self.service.main_pid().ok().and_then(|pid| match pid {
                MainPid::Pid(pid) => Some(pid),
                MainPid::Unreadable => None,
            });
            if !was_running || self.restart_service().await.is_err() {
                errors.push(stop);
            }
        }
        if was_running && errors.is_empty() {
            // The unit that was replaced may start something else than the selected release.
            let started_it =
                backup.as_ref().and_then(|b| b.contents.as_deref()).is_some_and(|c| c.contains(&self.layout().current));
            let release = undo.original.current.as_deref().filter(|_| started_it);
            if let Err(health) = self.wait_for_health(metadata, candidate_pid, release).await {
                errors.push(health);
            }
        }
        if errors.is_empty() && aside.is_empty() {
            return error;
        }
        let service_is_back = errors.is_empty();
        errors.splice(0..0, aside);
        let detail = errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>().join("; ");
        let outcome = match (service_is_back, was_running) {
            (true, true) => "The service runs as before and is healthy, but not everything was put back",
            (true, false) => "The service is as it was, but not everything was put back",
            (false, _) => "Rollback also failed",
        };
        let message = format!(
            "Candidate deployment failed: {}. {outcome}: {detail}. Inspect logs with: {}",
            error.message,
            self.log_command()
        );
        errors.insert(0, error);
        aggregate(errors, message)
    }

    /// Install from the repository this deployment already uses, or a first one.
    pub async fn install(&self, remote_url: &str, git_ref: &str) -> Result<Value> {
        self.install_from(remote_url, git_ref, false).await
    }

    /// `switch_remote` allows another repository than the one this deployment uses. Its refs are read beside the ones
    /// in use, and it becomes the remote only once its release is healthy: a failure before that changes nothing, one
    /// after it is undone.
    pub async fn install_from(&self, remote_url: &str, git_ref: &str, switch_remote: bool) -> Result<Value> {
        let remote_url = local_source(remote_url)?;
        let bootstrap = self.preflight(&remote_url, git_ref)?;
        // Up to 0.1.0 both had one label, and a deployment took the place of the login service.
        let agent = crate::service::launch_agent_path(&self.layout().home);
        if self.layout().kind == "launchd" && self.exists(&agent) {
            return Err(Error::new(format!(
                "the login service {agent} runs on the same config; remove it first with: teamrouter service uninstall"
            )));
        }
        let existing = self.read_deployment()?;
        self.require_own_start(existing.as_ref().and_then(|existing| existing["launcherPath"].as_str()), true)?;
        let recorded = existing.as_ref().map(|existing| js::string_of(&existing["remoteUrl"]));
        if let Some(recorded) = recorded.as_ref().filter(|recorded| **recorded != remote_url && !switch_remote) {
            return Err(Error::new(format!(
                "Deployment already uses a different remote: {recorded}. {SWITCH_REMOTE_HINT}"
            )));
        }
        let configured = if switch_remote { self.store.remote_url()? } else { None };
        let switching =
            configured.is_some() && [&configured, &recorded].into_iter().flatten().any(|in_use| **in_use != remote_url);
        let installed = self.install_release(&remote_url, git_ref, switching, bootstrap, existing).await;
        if switching {
            // Only names: what a kept release needs is held by its worktree.
            let _ = self.store.drop_staged();
        }
        installed
    }

    async fn install_release(
        &self,
        remote_url: &str,
        git_ref: &str,
        switching: bool,
        bootstrap: Bootstrap,
        existing: Option<Value>,
    ) -> Result<Value> {
        let (cloned, commit) = if switching {
            self.store.stage_remote(remote_url)?;
            (false, self.store.resolve_staged_ref(git_ref)?)
        } else {
            let repository = self.store.ensure_repository(remote_url)?;
            self.store.fetch()?;
            (repository.cloned, self.store.resolve_ref(git_ref)?)
        };
        let original = self.store.read_selection()?;
        let current = original.current.as_deref().map(|path| self.store.describe_release(path)).transpose()?;
        let candidate = match current.filter(|c| c.commit == commit && self.is_reusable(c)) {
            Some(current) => current,
            None => {
                let candidate = self.store.create_candidate(&commit)?;
                self.prepare_release(&candidate)?;
                candidate
            }
        };
        if let Some(reason) = &bootstrap.node_error
            && self.is_node_release(&candidate.path)
            && !self.exists(&release_binary(&candidate.path))
        {
            return Err(Error::new(reason.clone()));
        }
        self.test_candidate(&candidate, &bootstrap.node_path).await?;

        self.write_run_script()?;
        let definition = self.render_service(&bootstrap.node_path);
        self.service.validate_definition(&definition)?;
        let backup = self.service.backup_existing()?;
        let adopted = existing.is_none() && !cloned && original.current.is_some();
        let launcher_path = match &existing {
            Some(existing) => existing["launcherPath"].as_str().unwrap_or_default().to_string(),
            None => match &self.deps.choose_launcher_path {
                Some(choose) => choose(self.layout()).path,
                None => {
                    let choice = launcher::choose_launcher_path(
                        self.layout(),
                        &env::var("PATH").unwrap_or_default(),
                        launcher::is_writable_directory,
                    );
                    if let Some(instruction) = &choice.path_instruction {
                        self.log(instruction);
                    }
                    choice.path
                }
            },
        };
        let kept = |key: &str| existing.as_ref().map(|m| m[key].clone()).filter(|v| !v.is_null());
        let installed_at = kept("installedAt").filter(js::truthy).unwrap_or_else(|| {
            let now = self.deps.now.as_ref().map_or_else(clock::now_ms, |now| now());
            json!(js::date::iso_string(now))
        });
        let metadata = json!({
            "schemaVersion": layout::DEPLOYMENT_SCHEMA_VERSION,
            "remoteUrl": remote_url,
            "requestedRef": git_ref,
            "nodePath": bootstrap.node_path,
            "launcherPath": launcher_path,
            "configPath": self.layout().config_path,
            "serviceKind": self.layout().kind,
            "installedAt": installed_at,
            "npmCleanupPending": false,
            "npmRestore": kept("npmRestore").filter(js::truthy).unwrap_or_else(|| json!({
                "packageName": crate::updater::PKG_NAME, "version": null, "npmPath": bootstrap.npm_path,
            })),
            "serviceBackup": kept("serviceBackup")
                .unwrap_or_else(|| backup.as_ref().map_or(Value::Null, Backup::to_value)),
        });

        let mut takeover = false;
        let mut activated = false;
        let mut remote_before = None;
        let mut launcher_before = None;
        // Until the launcher is handed over, or for good where that removes the npm package: the service it belongs to
        // could not be started again.
        let mut undoable = true;
        let _whole = self.uninterrupted();
        let attempt = async {
            if backup.is_some() {
                takeover = true;
                self.service.stop().await?;
            }
            if original.current.as_deref() != Some(candidate.path.as_str()) {
                self.store.activate(&candidate.path)?;
                activated = true;
            }
            takeover = true;
            self.service.install(&definition)?;
            // A drop-in counts only from the moment there is a unit.
            if let Some(refusal) = self.other_start(Some(&launcher_path))?.as_ref().and_then(overridden) {
                return Err(Error::new(refusal));
            }
            self.service.forget_failures()?;
            self.service.start()?;
            self.wait_for_health(&metadata, None, Some(&candidate.path)).await?;
            if switching {
                remote_before = Some(self.store.switch_remote(remote_url)?);
            }
            let mut bootstrap = bootstrap.clone();
            if adopted {
                bootstrap.install_kind = "git".into();
                bootstrap.package_version = None;
            }
            if self.deps.handoff_launcher.is_none() {
                launcher_before = Some(SavedLauncher::take(&launcher_path)?);
            }
            let npm_replaced = bootstrap.install_kind == "global";
            let entry = join(&self.layout().current, NODE_ENTRY);
            let mut handoff = Handoff::new(bootstrap, launcher_path.clone(), entry);
            handoff.binary_path = Some(release_binary(&self.layout().current));
            let handoff = match &self.deps.handoff_launcher {
                Some(hand) => hand(handoff),
                None => launcher::handoff_launcher(handoff),
            }?;
            undoable = !npm_replaced;
            let mut metadata = metadata.clone();
            metadata["launcherPath"] = json!(handoff.launcher_path);
            metadata["npmCleanupPending"] = json!(handoff.npm_cleanup_pending);
            if kept("npmRestore").filter(js::truthy).is_none() {
                metadata["npmRestore"] = handoff.npm_restore.clone();
            }
            self.write_deployment(&metadata)?;
            Ok::<_, Error>((handoff, metadata))
        }
        .await;
        let (handoff, metadata) = match attempt {
            Ok(done) => done,
            Err(error) if is_unknown_state(&error) => return Err(unknown_state_failure(error)),
            Err(error) if !takeover && !activated => return Err(error),
            Err(error) if !undoable => {
                if let Some(remote) = &remote_before {
                    let _ = self.store.restore_remote(remote);
                }
                return Err(error);
            }
            Err(error) => {
                let undo = InstallUndo {
                    backup: backup.as_ref(),
                    original: &original,
                    links_moved: activated,
                    remote: remote_before.as_ref(),
                    launcher: launcher_before.as_ref().map(|saved| (saved, launcher_path.as_str())),
                };
                return Err(self.undo_install(undo, &metadata, error).await);
            }
        };

        let mut result = json!({
            "ok": !handoff.npm_cleanup_pending,
            "partial": handoff.npm_cleanup_pending,
            "requestedRef": git_ref,
            "commit": commit,
            "releasePath": candidate.path,
            "launcherPath": handoff.launcher_path,
            "npmCleanupPending": handoff.npm_cleanup_pending,
            "npmRestore": metadata["npmRestore"],
            "serviceBackup": metadata["serviceBackup"],
        });
        if let Some(warning) = handoff.warning.filter(|w| !w.is_empty()) {
            result["warning"] = json!(warning);
        }
        Ok(result)
    }

    pub async fn deploy_ref(&self, git_ref: &str) -> Result<Value> {
        let metadata = self.require_metadata(true)?;
        validate_requested_ref(git_ref)?;
        self.require_own_start(metadata["launcherPath"].as_str(), false)?;
        self.store.ensure_repository(metadata["remoteUrl"].as_str().unwrap_or_default())?;
        self.store.fetch()?;
        let commit = self.store.resolve_ref(git_ref)?;
        let candidate = self.store.create_candidate(&commit)?;
        self.prepare_release(&candidate)?;
        self.require_starter_for(&candidate.path)?;
        self.test_candidate(&candidate, metadata["nodePath"].as_str().unwrap_or_default()).await?;
        let original = self.store.read_selection()?;
        let previous_main_pid = self.baseline_main_pid().await?;
        let was_up = self.is_service_up(previous_main_pid)?;
        let _whole = self.uninterrupted();
        self.store.activate(&candidate.path)?;
        let switched = async {
            self.restart_service().await?;
            self.wait_for_health(&metadata, Some(previous_main_pid), Some(&candidate.path)).await
        };
        match switched.await {
            Ok(()) => {}
            Err(error) if is_unknown_state(&error) => return Err(unknown_state_failure(error)),
            Err(error) => return Err(self.restore_runtime(&original, &metadata, was_up, error).await),
        }
        let mut updated = metadata.clone();
        updated["requestedRef"] = json!(git_ref);
        self.write_deployment(&updated)?;
        Ok(json!({
            "ok": true,
            "requestedRef": git_ref,
            "commit": commit,
            "releasePath": candidate.path,
            "previous": original.current,
        }))
    }

    pub async fn rollback(&self) -> Result<Value> {
        let metadata = self.require_metadata(true)?;
        self.require_own_start(metadata["launcherPath"].as_str(), false)?;
        let original = self.store.read_selection()?;
        if let Some(previous) = &original.previous {
            self.require_starter_for(previous)?;
        }
        let previous_main_pid = self.baseline_main_pid().await?;
        let was_up = self.is_service_up(previous_main_pid)?;
        let _whole = self.uninterrupted();
        let selection = self.store.swap_for_rollback()?;
        let switched = async {
            self.restart_service().await?;
            self.wait_for_health(&metadata, Some(previous_main_pid), selection.current.as_deref()).await
        };
        match switched.await {
            Ok(()) => Ok(json!({ "ok": true, "current": selection.current, "previous": selection.previous })),
            Err(error) if is_unknown_state(&error) => Err(unknown_state_failure(error)),
            Err(error) => Err(self.restore_runtime(&original, &metadata, was_up, error).await),
        }
    }

    pub async fn restart(&self) -> Result<Value> {
        let metadata = self.require_metadata(true)?;
        self.require_own_start(metadata["launcherPath"].as_str(), false)?;
        let selection = self.store.read_selection()?;
        let restarted = async {
            let previous_main_pid = self.baseline_main_pid().await?;
            self.restart_service().await?;
            self.wait_for_health(&metadata, Some(previous_main_pid), selection.current.as_deref()).await
        };
        match restarted.await {
            Ok(()) => Ok(json!({ "ok": true })),
            Err(error) if is_unknown_state(&error) => Err(unknown_state_failure(error)),
            Err(error) => Err(error),
        }
    }

    pub async fn logs(&self, lines: f64, follow: bool) -> Result<Value> {
        if !js::is_integer(lines) || !(1.0..=100_000.0).contains(&lines) {
            return Err(Error::new("logs lines must be an integer from 1 to 100000"));
        }
        self.require_metadata(false)?;
        let code = self.service.logs(lines, follow)?;
        Ok(json!({ "ok": code == 0, "code": code }))
    }

    pub async fn status(&self) -> Result<Value> {
        let layout = self.layout();
        let Some(metadata) = self.read_deployment()? else {
            return Ok(json!({
                "installed": false, "platform": layout.platform, "root": layout.root, "detail": "not installed",
            }));
        };
        let selection = self.store.read_selection()?;
        let describe = |path: &Option<String>| -> Result<Value> {
            let release = path.as_deref().map(|p| self.store.describe_release(p)).transpose()?;
            Ok(release.map_or(Value::Null, |r| json!({ "path": r.path, "commit": r.commit })))
        };
        let current = describe(&selection.current)?;
        let previous = describe(&selection.previous)?;
        let mut service = self.service.status()?;
        // Only where there is something to say: otherwise the answer is the sample's.
        if let Some(release) = &selection.current {
            if layout.platform == "linux"
                && let Ok(MainPid::Pid(pid)) = self.service.main_pid()
                && pid > 0
                && let Running::Other(program) = self.inspect(pid, release)
            {
                service["otherProgram"] = json!(program);
            }
            if let Ok(Some(start)) = self.service.start_command()
                && !start.starts_the_selected(layout, metadata["launcherPath"].as_str())
            {
                service["startsOther"] = json!(safe_line(&start.argv, 300));
                service["startsOtherBy"] = json!(start.overriding());
            }
        }
        Ok(json!({
            "schemaVersion": metadata["schemaVersion"],
            "platform": layout.platform,
            "root": layout.root,
            "remoteUrl": metadata["remoteUrl"],
            "requestedRef": metadata["requestedRef"],
            "current": current,
            "previous": previous,
            "service": service,
            "nodePath": metadata["nodePath"],
            "launcherPath": metadata["launcherPath"],
            "configPath": metadata["configPath"],
            "npmCleanupPending": metadata["npmCleanupPending"],
            "npmRestore": metadata["npmRestore"],
            "serviceBackup": metadata["serviceBackup"],
        }))
    }
}

// ── uninstall ───────────────────────────────────────────────────

impl DeployManager {
    fn validate_launcher(&self, path: &str) -> Result<LauncherState> {
        if let Some(validate) = &self.deps.validate_launcher {
            return validate(path);
        }
        match std::fs::symlink_metadata(path) {
            Ok(stat) if stat.is_symlink() => Ok(LauncherState { exists: true, owned: false, symlink: true }),
            Ok(stat) if !stat.is_file() => Ok(LauncherState { exists: true, owned: false, symlink: false }),
            Ok(_) => {
                let contents = launcher::read_lossy(path).map_err(|err| Error::fs("open", path, &err))?;
                let owned = contents.contains(&format!("TeamClaude-Owner: {LAUNCHER_OWNER}"));
                Ok(LauncherState { exists: true, owned, symlink: false })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(LauncherState::default()),
            Err(err) => Err(Error::fs("lstat", path, &err)),
        }
    }

    /// Keep a copy of the launcher while npm may write over its path.
    fn stage_launcher(&self, launcher_path: &str) -> Result<String> {
        if let Some(stage) = &self.deps.stage_launcher {
            return stage(launcher_path);
        }
        let directory = make_temp_dir(&join(&temp_dir(), "teamclaude-uninstall-"))?;
        let path = join(&directory, "teamclaude");
        copy_with_mode(launcher_path, &path, 0o700)?;
        Ok(path)
    }

    fn restore_staged_launcher(&self, staged: &str, launcher_path: &str) -> Result<()> {
        if let Some(restore) = &self.deps.restore_staged_launcher {
            return restore(staged, launcher_path);
        }
        let parent = dirname(launcher_path);
        std::fs::create_dir_all(&parent).map_err(|err| Error::fs("mkdir", &parent, &err))?;
        copy_with_mode(staged, launcher_path, 0o755)
    }

    fn cleanup_staged_launcher(&self, staged: Option<&str>) -> Result<()> {
        let Some(staged) = staged else {
            return Ok(());
        };
        if let Some(cleanup) = &self.deps.cleanup_staged_launcher {
            return cleanup(staged);
        }
        let directory = dirname(staged);
        match std::fs::remove_dir_all(&directory) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(Error::fs("rm", &directory, &err)),
            _ => Ok(()),
        }
    }

    fn verify_restored_command(&self, resolved: &ResolvedNpm) -> Result<()> {
        if let Some(verify) = &self.deps.verify_restored_command {
            return verify(resolved);
        }
        let argv = args(&[&resolved.command_path, "version"]);
        let result = (self.run)(&resolved.node_path, &argv, &RunOptions::default())?;
        if failed(result.code) {
            return Err(Error::new(format!("Restored command failed verification: {} version", resolved.command_path)));
        }
        Ok(())
    }

    fn remove_owned_launcher(&self, path: &str) -> Result<Removal> {
        match &self.deps.remove_owned_launcher {
            Some(remove) => remove(path),
            None => {
                let read: launcher::ReadFile = Rc::new(launcher::read_lossy);
                launcher::remove_owned_launcher(path, &read)
            }
        }
    }

    fn remove_deployment_root(&self) -> Result<()> {
        if let Some(remove) = &self.deps.remove_deployment_root {
            return remove();
        }
        let root = &self.layout().root;
        std::fs::remove_dir_all(root).map_err(|err| Error::fs("rm", root, &err))
    }

    fn check_root_removal(&self, hook: &Hook<RootCheck>, metadata: &Value) -> Result<()> {
        match hook {
            Some(check) => check(self.layout(), metadata),
            None => layout::assert_safe_root_removal(self.layout(), metadata),
        }
    }

    /// `restore_npm` is the operator's explicit answer; `None` is refused.
    pub async fn uninstall(&self, restore_npm: Option<bool>) -> Result<Value> {
        let Some(restore_npm) = restore_npm else {
            return Err(Error::new("uninstall restoreNpm must be an explicit boolean"));
        };
        let metadata = self.require_metadata(true)?;
        self.check_root_removal(&self.deps.validate_uninstall_layout, &metadata)?;
        self.store.read_selection()?;
        let definition = self.read_service_definition()?;
        if !is_deployment_owned_definition(&definition) {
            return Err(Error::new(format!(
                "Service definition is not deployment-owned: {}",
                self.layout().service_file
            )));
        }
        let valid_backup = Backup::from_value(&metadata["serviceBackup"])
            .map(|backup| self.service.validate_backup(&backup))
            .transpose()?;
        let launcher_path = metadata["launcherPath"].as_str().unwrap_or_default().to_string();
        let state = self.validate_launcher(&launcher_path)?;
        if state.exists && !state.owned && restore_npm {
            return Err(Error::new(format!(
                "Refusing to overwrite a launcher that is not deployment-owned: {launcher_path}"
            )));
        }

        let resolved = if restore_npm {
            let lookup = RestoreLookup::new(
                metadata["npmRestore"].clone(),
                metadata["nodePath"].as_str().unwrap_or_default(),
                self.run.clone(),
            );
            let resolved = match &self.deps.resolve_npm_restore {
                Some(resolve) => resolve(lookup)?,
                None => launcher::resolve_npm_restore(lookup)?,
            };
            let command_state = if resolved.command_path == launcher_path {
                state
            } else {
                self.validate_launcher(&resolved.command_path)?
            };
            if command_state.exists && !command_state.owned {
                return Err(Error::new(format!(
                    "Refusing to overwrite a non-deployment command: {}",
                    resolved.command_path
                )));
            }
            if !state.exists || !state.owned || state.symlink {
                return Err(Error::new(format!(
                    "A regular deployment-owned launcher is required for safe npm restoration: {launcher_path}"
                )));
            }
            Some(resolved)
        } else {
            None
        };

        // An unreadable MainPID is taken for a service that runs, as this always did.
        let was_up = match self.service.main_pid()? {
            MainPid::Pid(pid) => self.is_service_up(pid)?,
            MainPid::Unreadable => true,
        };
        let staged = (state.exists && state.owned).then(|| self.stage_launcher(&launcher_path)).transpose()?;
        if let Some(resolved) = &resolved {
            let restored = match &self.deps.restore_global_npm {
                Some(restore) => restore(resolved, &self.run),
                None => launcher::restore_global_npm(resolved, &self.run),
            };
            if let Err(error) = restored {
                if let Some(staged) = &staged {
                    let _ = self.restore_staged_launcher(staged, &launcher_path);
                }
                let _ = self.cleanup_staged_launcher(staged.as_deref());
                return Err(Error::new(format!(
                    "npm restoration failed: {}. Retry manually: npm install --global {}",
                    error.message, resolved.package_spec
                ))
                .with_cause(error));
            }
        }
        let npm_restored = resolved.is_some();
        let package_spec = resolved.as_ref().map(|r| r.package_spec.clone());
        let command_path = resolved.as_ref().map(|r| r.command_path.clone());

        let prior = valid_backup.as_ref().filter(|b| restore_npm && b.restore_on_uninstall);
        let mut restored_service = false;
        let mut launcher_removed = false;
        let mut committed = false;
        // They belong to the operator and stay, whatever unit is there then.
        let start = self.service.start_command()?.unwrap_or_default();
        let overriding = start.overriding().join(", ");
        let _whole = self.uninterrupted();
        let teardown = async {
            self.service.stop().await?;
            self.service.remove_owned_definition()?;
            if let Some(prior) = prior {
                self.service.restore(Some(prior))?;
                let status = self.service.status()?;
                if !js::truthy(&status["installed"]) || (prior.was_running && !js::truthy(&status["running"])) {
                    return Err(Error::new("The prior TeamRouter service did not restore to its recorded state"));
                }
                restored_service = true;
            }
            launcher_removed = self.remove_owned_launcher(&launcher_path)?.removed;
            self.check_root_removal(&self.deps.assert_safe_root_removal, &metadata)?;
            committed = true;
            self.remove_deployment_root()
        }
        .await;

        let report =
            |ok: bool, removed_root: bool, remaining: Vec<String>, launcher_removed: bool, restored_service: bool| {
                json!({
                    "ok": ok,
                    "partial": !ok,
                    "restoredNpm": npm_restored,
                    "packageSpec": package_spec,
                    "commandPath": command_path,
                    "restoredService": restored_service,
                    "launcherRemoved": launcher_removed,
                    "removedRoot": removed_root,
                    "remainingPaths": remaining,
                })
            };

        if let Err(primary) = teardown {
            if committed {
                if let Some(resolved) = &resolved {
                    let _ = self.verify_restored_command(resolved);
                }
                let _ = self.cleanup_staged_launcher(staged.as_deref());
                let root = vec![self.layout().root.clone()];
                let mut result = report(false, false, root, launcher_removed, restored_service);
                result["warning"] = json!(format!(
                    "Deployment teardown committed, but the deployment root remains: {}",
                    primary.message
                ));
                return Ok(result);
            }
            let restore_launcher =
                || staged.as_ref().map_or(Ok(()), |staged| self.restore_staged_launcher(staged, &launcher_path));
            let compensated = async {
                if is_unknown_state(&primary) {
                    // The stop is still under way: starting the service now would only race it.
                    return restore_launcher();
                }
                let stopped = self.service.stop().await;
                if let Err(unknown) = &stopped
                    && is_unknown_state(unknown)
                {
                    restore_launcher()?;
                    return stopped;
                }
                self.service.install(&definition)?;
                restore_launcher()?;
                if !was_up {
                    return stopped;
                }
                self.service.forget_failures()?;
                self.service.start()?;
                self.wait_for_health(&metadata, None, None).await
            }
            .await;
            let _ = self.cleanup_staged_launcher(staged.as_deref());
            return Err(match compensated {
                Ok(()) if is_unknown_state(&primary) => unknown_state_failure(primary),
                Ok(()) => primary,
                Err(error) if is_unknown_state(&error) => unknown_rollback_failure(&primary, error, LINKS_LEFT),
                Err(error) => self.rollback_aggregate(primary, error),
            });
        }

        if let Some(resolved) = &resolved
            && let Err(error) = self.verify_restored_command(resolved)
        {
            let _ = self.cleanup_staged_launcher(staged.as_deref());
            let remaining = vec![resolved.command_path.clone()];
            let mut result = report(false, true, remaining, launcher_removed, restored_service);
            result["warning"] = json!(format!(
                "Deployment was removed, but the restored npm command failed verification: {}",
                error.message
            ));
            return Ok(result);
        }
        self.cleanup_staged_launcher(staged.as_deref())?;
        let mut result = report(true, true, Vec::new(), launcher_removed, restored_service);
        if !restore_npm {
            result["warning"] = json!(
                "TeamRouter was intentionally left uninstalled; the config, state, nginx, and retained logs were \
                 preserved."
            );
        }
        if !overriding.is_empty() {
            let said = result["warning"].as_str().map_or_else(String::new, |said| format!("{said} "));
            result["warning"] = json!(format!(
                "{said}{overriding} still sets the ExecStart of teamclaude.service: remove it, and run `systemctl \
                 daemon-reload`, unless that is what a service of this name should start."
            ));
        }
        Ok(result)
    }
}

fn copy_with_mode(from: &str, to: &str, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::copy(from, to)
        .and_then(|_| std::fs::set_permissions(to, std::fs::Permissions::from_mode(mode)))
        .map_err(|err| Error::fs("copyfile", from, &err))
}
