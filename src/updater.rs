//! Looking for a newer version and installing it (`src/updater.js`).
//!
//! The sample updates a global npm install from the npm registry; this program is published on crates.io, with prebuilt
//! binaries on GitHub (docs/release.md). It replaces only a copy that cargo installed from there or that somebody put where it
//! is by hand (`kind`); a checkout, a deployment, a container image and the Nix store have ways of their own.
//!
//! The index is asked at most once a day, and the answer is kept in a small file next to the config, so that the usual
//! invocation reaches no network. `TEAMROUTER_DISABLE_AUTOUPDATE=1` or `autoUpdate: false` turns the background part off.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::safe_text::{safe_line, shell_word};
use crate::{brand, clock, config, console_error, console_log, js};

mod cargo;
mod kind;
mod replace;
mod source;

use cargo::{CargoInstall, Tools, can_compile};
use kind::{Kind, Surroundings, install_kind, is_checkout};
use replace::{Outcome, install_prebuilt, is_own};
pub use source::CRATE_NAME;
use source::{LEGACY_CRATE_NAME, RELEASES_PAGE, Release, Sources, latest, prebuilt_target, release_numbers};

/// The Node program on npm: `deploy` finds and restores it.
pub const PKG_NAME: &str = "@karpeleslab/teamclaude";
/// The version of the Node program whose behaviour this one reproduces. It is what a client of the HTTP API and of MCP is told as
/// the version, because clients decide by it what a server can do.
pub const ORIGINAL_VERSION: &str = "1.1.34";
const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const CHECK_TIMEOUT_MS: f64 = 5000.0;
/// Wide enough for `v1.2.3-rc.1+build`, narrow enough for a fixed-width header.
const LABEL_MAX: usize = 32;

/// The version this program was built as.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The `version` of the package.json in `root`, `None` when there is none to read.
pub fn package_version(root: &Path) -> Option<String> {
    let manifest = js::parse_bytes(&std::fs::read(root.join("package.json")).ok()?).ok()?;
    manifest["version"].as_str().filter(|v| !v.is_empty()).map(str::to_string)
}

/// The real path of the running program, as it was at the first call: once the file is replaced, the system names the old one.
pub fn program_path() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let program = std::env::current_exe().unwrap_or_default();
        std::fs::canonicalize(&program).unwrap_or(program)
    })
}

/// The directory above the running binary's: a release of a deployment, or a prefix such as `/usr/local`.
pub fn package_root() -> PathBuf {
    program_path().parent().and_then(Path::parent).map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
}

/// Runs `git` in a directory and returns its standard output.
pub type GitExec = Rc<dyn Fn(Vec<String>, PathBuf) -> LocalBoxFuture<'static, Result<String>>>;

pub fn git_exec() -> GitExec {
    Rc::new(|argv, cwd| {
        Box::pin(async move {
            let child = tokio::process::Command::new("git")
                .args(&argv)
                .current_dir(&cwd)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            let output = clock::with_timeout(2000.0, child).await.ok_or_else(crate::error::Error::timeout)??;
            if !output.status.success() {
                return Err(crate::error::Error::new("git failed"));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        })
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct VersionLabel {
    pub label: String,
    pub git: bool,
}

/// How the running copy identifies itself, for display: the exact tag when `root` is a checkout sitting on one,
/// else the short sha, else `version`, else `local`. The git calls are pinned to `root`: the server is started from
/// the operator's own project directory, whose sha is not ours.
pub async fn resolve_version_label(root: &Path, exec: &GitExec, version: Option<String>) -> VersionLabel {
    let git = is_checkout(root, Some(&config::home_dir()));
    if git {
        for probe in [["describe", "--tags", "--exact-match", "HEAD"].as_slice(), &["rev-parse", "--short", "HEAD"]] {
            let argv = probe.iter().map(|a| (*a).to_string()).collect();
            // Not on a tag, a shallow or broken checkout, or no git binary.
            let Ok(stdout) = exec(argv, root.to_path_buf()).await else { continue };
            let label = safe_line(&stdout, LABEL_MAX);
            if !label.is_empty() {
                return VersionLabel { label, git };
            }
        }
    }
    VersionLabel { label: safe_line(&version.unwrap_or_else(|| "local".into()), LABEL_MAX), git }
}

/// Numeric compare of x.y.z, a pre-release or build suffix ignored. Positive when `a` is newer.
pub fn compare_versions(a: &str, b: &str) -> f64 {
    let numbers = |version: &str| -> Vec<f64> {
        let core = version.split('+').next().unwrap_or_default().split('-').next().unwrap_or_default();
        core.split('.').map(|n| Some(js::parse_int(n, 10)).filter(|n| n.is_finite()).unwrap_or(0.0)).collect()
    };
    let (a, b) = (numbers(a), numbers(b));
    (0..3)
        .map(|i| a.get(i).copied().unwrap_or(0.0) - b.get(i).copied().unwrap_or(0.0))
        .find(|d| *d != 0.0)
        .unwrap_or(0.0)
}

/// The latest release on crates.io, `None` before the first one.
async fn fetch_latest(sources: &Sources, timeout_ms: f64) -> Result<Option<Release>> {
    Ok(latest(sources.releases(timeout_ms).await?))
}

/// The file the last check is remembered in, next to the config.
pub fn default_cache_file() -> PathBuf {
    let config = crate::config::get_config_path();
    config.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf).join("update-check.json")
}

/// The file is shared with the Node version, which keeps `checkedAt` and `latest` of its own package at the top and drops what
/// else it finds. So ours lie under a key of their own: neither takes the other's version for its own, and all that a write of the
/// Node version costs is one more request.
fn read_cache(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| js::parse_bytes(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Set `changes` in our entry. Best effort.
fn write_cache(path: &Path, changes: &[(&str, Value)]) {
    let mut cache = read_cache(path);
    if !cache[CRATE_NAME].is_object() {
        cache[CRATE_NAME] = json!({});
    }
    for (key, value) in changes {
        cache[CRATE_NAME][*key] = value.clone();
    }
    let _ = std::fs::write(path, js::stringify(&cache));
}

fn cached_latest(cache: &Value) -> Option<String> {
    cache[CRATE_NAME]["latest"].as_str().filter(|v| !v.is_empty()).map(str::to_string)
}

/// Whether the moment kept under `key` is less than `interval_ms` before `now`.
fn is_recent(entry: &Value, key: &str, now: f64, interval_ms: f64) -> bool {
    js::truthy(&entry[key]) && now - js::number_of(&entry[key]) < interval_ms
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
}

struct Check {
    current: String,
    cache_path: PathBuf,
    sources: Sources,
    now: f64,
    interval_ms: f64,
    force: bool,
}

impl Check {
    fn new(current: impl Into<String>, cache_path: PathBuf, sources: Sources) -> Self {
        Self { current: current.into(), cache_path, sources, now: clock::now_ms(), interval_ms: DAY_MS, force: false }
    }
}

/// A throttled version check: fetches only when the cached one is older than the interval, or when forced. `None` when no version
/// is known: crates.io could not be asked, or nothing is published.
async fn check_for_update(check: Check) -> Option<UpdateInfo> {
    let Check { current, cache_path, sources, now, interval_ms, force } = check;
    let cache = read_cache(&cache_path);
    let mut latest = cached_latest(&cache);
    if force || !is_recent(&cache[CRATE_NAME], "checkedAt", now, interval_ms) {
        // A failure too is remembered for a day, and leaves the last answer.
        if let Ok(found) = fetch_latest(&sources, CHECK_TIMEOUT_MS).await {
            latest = found.map(|release| release.version);
        }
        write_cache(&cache_path, &[("checkedAt", json!(now)), ("latest", json!(latest))]);
    }
    let latest = latest?;
    let update_available = compare_versions(&latest, &current) > 0.0;
    Some(UpdateInfo { current, latest, update_available })
}

/// Whether the last recorded check saw a newer release. Cache only, never the network.
fn update_available_from_cache(current: &str, cache_path: &Path) -> bool {
    cached_latest(&read_cache(cache_path)).is_some_and(|latest| compare_versions(&latest, current) > 0.0)
}

/// The same for this program, for status and the header of the TUI. A copy that `teamrouter update` would leave alone gets no
/// mark.
pub fn update_available() -> bool {
    own_kind().advice().is_none() && update_available_from_cache(current_version(), &default_cache_file())
}

/// Whether `version` is a plain x.y.z. Nothing else is ever installed: the version is a string off the network.
fn is_release_version(version: &str) -> bool {
    release_numbers(version).is_some()
}

fn own_kind() -> Kind {
    install_kind(program_path(), &Surroundings::of(program_path()))
}

/// Who wants the update.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    /// Somebody at a terminal, who sees what cargo says.
    ByHand,
    /// Nobody; the server goes on meanwhile.
    ByServer,
    /// Nobody, and `teamrouter run` returns to the prompt only afterwards.
    AfterSession,
}

fn cargo_install(root: &Path, sources: &Sources, asked: Asked) -> CargoInstall {
    CargoInstall {
        root: root.to_path_buf(),
        program: program_path().to_path_buf(),
        tools: Tools::find(root),
        spawn: cargo::spawn(),
        sources: sources.clone(),
        quiet: asked != Asked::ByHand,
        // Nobody waits an hour for his prompt, and a server must not lose its memory to a compiler.
        may_compile: match asked {
            Asked::ByHand => true,
            Asked::ByServer => can_compile(),
            Asked::AfterSession => false,
        },
    }
}

/// What takes a copy which cargo installed under the old name of the package to the new one, in this order: the login service and the
/// alias start the old file until they are made again, and the last command of cargo deletes it.
fn change_over(program: &Path) -> [(String, &'static str); 5] {
    let program = program.to_string_lossy();
    let word: Vec<String> = program.split('/').filter(|part| !part.is_empty()).map(shell_word).collect();
    let plain = word.iter().all(|part| !part.starts_with('\''));
    let program = if plain { program.into_owned() } else { shell_word(&program) };
    [
        (format!("cargo install {CRATE_NAME} --locked"), ""),
        (format!("{} service install", brand::NAME), "only if you have the login service"),
        (format!("{} alias --install", brand::NAME), "only if you have the shell alias"),
        (format!("cargo uninstall {LEGACY_CRATE_NAME}"), "deletes this program"),
        (format!("ln -s {} {program}", brand::NAME), "only if scripts, hooks or cron call `teamclaude`"),
    ]
}

/// Where the steps are. In a log they would be a line to paste, and the first thing it did to the server that wrote it would be to
/// delete its program.
fn ask_for_steps() -> String {
    format!("{} update", brand::LEGACY_NAME)
}

/// Install `version` over this copy, by the means of its kind.
async fn install(kind: &Kind, version: &str, sources: &Sources, asked: Asked) -> Result<()> {
    match kind {
        Kind::Cargo(root) => cargo_install(root, sources, asked).update(version).await,
        Kind::File => match install_prebuilt(sources, program_path(), current_version(), version).await? {
            Outcome::Installed | Outcome::AlreadyThere => Ok(()),
        },
        Kind::LegacyCargo => Err(Error::new(format!("`{}` prints the steps", ask_for_steps()))),
        other => Err(Error::new(other.advice().unwrap_or_default())),
    }
}

thread_local! {
    /// The root warning is printed once per process.
    static ROOT_WARNED: Cell<bool> = const { Cell::new(false) };
}

/// The command to name when a version cannot be installed unasked.
type ByHand = Rc<dyn Fn(&UpdateInfo) -> Option<String>>;

/// What the automatic path does beyond this module's own rules; tests pass others.
#[derive(Clone)]
struct Steps {
    check: Rc<dyn Fn(bool) -> LocalBoxFuture<'static, Option<UpdateInfo>>>,
    by_hand: ByHand,
    install: Rc<dyn Fn(String) -> LocalBoxFuture<'static, Result<()>>>,
}

#[derive(Clone)]
pub struct AutoUpdate {
    /// `config.autoUpdate === false`.
    disabled_by_config: bool,
    force: bool,
    /// Somebody waits for the end of it at a prompt.
    at_prompt: bool,
    log: Rc<dyn Fn(&str)>,
    kind: Kind,
    uid: u32,
    steps: Steps,
}

impl AutoUpdate {
    /// What the server and `run` use; `config` is the loaded config. `somebody_waits` for the end of it, at a prompt.
    pub fn from_config(config: &Value, somebody_waits: bool) -> Self {
        let asked = if somebody_waits { Asked::AfterSession } else { Asked::ByServer };
        let kind = own_kind();
        let sources = Sources::published();
        let cache_path = default_cache_file();
        let steps = Steps {
            check: {
                let (sources, cache_path) = (sources.clone(), cache_path.clone());
                Rc::new(move |force| {
                    let check = Check::new(current_version(), cache_path.clone(), sources.clone());
                    Box::pin(check_for_update(Check { force, ..check }))
                })
            },
            by_hand: {
                let (kind, sources, cache_path) = (kind.clone(), sources.clone(), cache_path.clone());
                Rc::new(move |info| by_hand(&kind, info, &sources, &cache_path, asked))
            },
            install: {
                let kind = kind.clone();
                Rc::new(move |version| {
                    let (kind, sources, cache_path) = (kind.clone(), sources.clone(), cache_path.clone());
                    Box::pin(async move {
                        let done = install(&kind, &version, &sources, asked).await;
                        if done.is_err() {
                            write_cache(
                                &cache_path,
                                &[("failed", json!(version)), ("failedAt", json!(clock::now_ms()))],
                            );
                        }
                        done
                    })
                })
            },
        };
        Self {
            disabled_by_config: config["autoUpdate"] == json!(false),
            force: false,
            at_prompt: somebody_waits,
            log: Rc::new(|line| console_error!("{line}")),
            kind,
            uid: crate::deploy::process::current_uid(),
            steps,
        }
    }
}

/// Why this copy is not updated in the background after all: the command to do it by hand.
fn by_hand(kind: &Kind, info: &UpdateInfo, sources: &Sources, cache_path: &Path, asked: Asked) -> Option<String> {
    let update = || Some("teamrouter update".to_string());
    let entry = &read_cache(cache_path)[CRATE_NAME];
    // Not again at every start: a build that fails can take an hour to do so.
    if entry["failed"] == info.latest.as_str() && is_recent(entry, "failedAt", clock::now_ms(), DAY_MS) {
        return update();
    }
    match kind {
        Kind::File if prebuilt_target().is_none() => Some(format!("cargo install --locked {CRATE_NAME}")),
        Kind::LegacyCargo => Some(format!("{} (it prints the steps)", ask_for_steps())),
        Kind::File if !is_own(program_path()) => Some("sudo teamrouter update".into()),
        Kind::Cargo(root) if !cargo_install(root, sources, asked).can_try() => update(),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AutoUpdated {
    /// `kind`, `disabled`, `root`, `check-failed` or `bad-version`.
    Skipped(&'static str),
    UpToDate(UpdateInfo),
    Notified(UpdateInfo),
    Installed(UpdateInfo, bool),
}

/// The automatic path of startup and session end. As root it does nothing: `sudo teamrouter server` would replace programs every
/// day, off a version fetched from the network. Whoever wants that runs `teamrouter update`.
pub async fn auto_update(options: AutoUpdate) -> AutoUpdated {
    let AutoUpdate { disabled_by_config, force, at_prompt, log, kind, uid, steps } = options;
    if kind.advice().is_some() {
        return AutoUpdated::Skipped("kind");
    }
    if brand::env_var("DISABLE_AUTOUPDATE").is_some_and(|v| !v.is_empty()) || disabled_by_config {
        return AutoUpdated::Skipped("disabled");
    }
    if uid == 0 {
        if !ROOT_WARNED.replace(true) {
            log(
                "[TeamRouter] Auto-update is disabled when running as root. Update deliberately with: teamrouter update",
            );
        }
        return AutoUpdated::Skipped("root");
    }
    let Some(info) = (steps.check)(force).await else { return AutoUpdated::Skipped("check-failed") };
    if !info.update_available {
        // There will be none for the package it was installed as.
        if kind == Kind::LegacyCargo && !at_prompt {
            log(&format!(
                "[TeamRouter] {LEGACY_CRATE_NAME} is {CRATE_NAME} now and gets no more versions. Run `{}` for the steps",
                ask_for_steps()
            ));
        }
        return AutoUpdated::UpToDate(info);
    }
    if !is_release_version(&info.latest) {
        let shown: String = js::json::quote(&info.latest).chars().take(80).collect();
        log(&format!("[TeamRouter] Ignoring registry \"latest\" that is not a release version: {shown}"));
        return AutoUpdated::Skipped("bad-version");
    }
    if let Some(command) = (steps.by_hand)(&info) {
        log(&format!("[TeamRouter] Update available: {} → {}. Run: {command}", info.current, info.latest));
        return AutoUpdated::Notified(info);
    }
    log(&format!("[TeamRouter] Updating {} → {}…", info.current, info.latest));
    let done = (steps.install)(info.latest.clone()).await;
    log(&match &done {
        Ok(()) => format!("[TeamRouter] Updated to {}. Restart teamrouter to use the new version.", info.latest),
        Err(err) => {
            format!("[TeamRouter] Auto-update failed: {}. Run manually: teamrouter update", reason(err))
        }
    });
    AutoUpdated::Installed(info, done.is_ok())
}

/// `teamrouter version`: the first line is the version alone, for scripts.
pub fn version_command() {
    console_log!("{}", current_version());
    console_log!("{CRATE_NAME}, a port of TeamClaude {ORIGINAL_VERSION}");
}

/// `teamrouter update`.
pub async fn update_command() -> Result<i32> {
    console_log!("Current version: {}", current_version());
    let kind = own_kind();
    if let Some(advice) = kind.advice() {
        console_log!("{advice}");
        return Ok(0);
    }
    if kind == Kind::LegacyCargo {
        console_log!(
            "This copy was installed as {LEGACY_CRATE_NAME}, which is {CRATE_NAME} now and gets no more versions. Change over with these commands, in this order:"
        );
        let steps = change_over(program_path());
        let width = steps.iter().map(|(command, _)| command.len()).max().unwrap_or(0);
        for (command, when) in steps {
            let when = if when.is_empty() { String::new() } else { format!("  # {when}") };
            console_log!("  {}", format!("{command:width$}{when}").trim_end());
        }
        console_log!("The config and the files beside it stay as they are.");
        return Ok(0);
    }
    // For the outgoing proxy. A config that cannot be read is no reason to stay on an old version; one whose proxy is
    // wrong is, and has said so.
    if let Err(err) = config::load_config()
        && err.exit_code.is_some()
    {
        return Err(err);
    }
    let sources = Sources::published();
    // Never the remembered answer: somebody asks.
    let found = match fetch_latest(&sources, replace::INDEX_TIMEOUT_MS).await {
        Ok(found) => found.map(|release| release.version),
        Err(err) => {
            console_error!("Could not reach crates.io to check for updates: {}", reason(&err));
            return Ok(1);
        }
    };
    write_cache(&default_cache_file(), &[("checkedAt", json!(clock::now_ms())), ("latest", json!(found))]);
    let Some(latest) = found else {
        console_log!("Nothing is published on crates.io yet.");
        return Ok(0);
    };
    if compare_versions(&latest, current_version()) <= 0.0 {
        console_log!("Already up to date (latest is {latest}).");
        return Ok(0);
    }
    if let Kind::Cargo(root) = &kind {
        // root's cargo would leave files behind that the owner of the installation cannot change.
        if rustix::process::geteuid().is_root() && !is_own(program_path()) {
            console_error!("{} belongs to another user; run `teamrouter update` as that user.", root.display());
            return Ok(1);
        }
        if cargo_install(root, &sources, Asked::ByHand).compiles() {
            console_log!("cargo will compile it; with cargo-binstall installed, a ready binary is taken instead.");
        }
    }
    console_log!("Updating {} → {latest} …", current_version());
    match install(&kind, &latest, &sources, Asked::ByHand).await {
        Ok(()) => {
            console_log!("Updated to {latest}. Restart teamrouter to use the new version.");
            Ok(0)
        }
        Err(err) => {
            console_error!("Update failed: {}.", reason(&err));
            console_error!(
                "{}",
                match kind {
                    // Forced: cargo may already have it on record.
                    Kind::Cargo(_) => format!("Try manually: cargo install --locked --force {CRATE_NAME}"),
                    _ => format!("The releases are at {RELEASES_PAGE}"),
                }
            );
            Ok(1)
        }
    }
}

/// The message of an error with that of its cause, which for `fetch failed` is the one that says something.
fn reason(err: &Error) -> String {
    let cause = err.cause.as_ref().map(|cause| format!(": {}", cause.message)).unwrap_or_default();
    safe_line(&format!("{}{cause}", err.message), 400)
}

#[cfg(test)]
mod tests;
