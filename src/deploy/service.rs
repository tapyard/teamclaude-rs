//! The systemd unit of a deployment (`src/deploy/service.js`).

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::git_releases::timestamp;
use super::launcher::{NODE_ENTRY, run_script_path};
use super::layout::Layout;
use super::process::{Run, RunOptions, RunResult, args, current_uid, default_runner, dirname, is_below, join};
use super::running::StartCommand;
use crate::error::{Error, Result};
use crate::{clock, js};

pub const DEPLOYMENT_OWNER: &str = "teamclaude-git-deploy-v1";
pub const SERVICE_LABEL: &str = "com.karpeleslab.teamclaude";
pub const UNIT_NAME: &str = "teamclaude.service";
/// The service's graceful stop is the configured drain plus a token barrier and final flush; this bounds
/// systemd's wait. The deploy command waits longer, so it learns the job's outcome instead of racing it.
pub const SYSTEMD_STOP_TIMEOUT_SECONDS: u32 = 75;
pub const SYSTEMD_COMMAND_TIMEOUT_MS: f64 = (SYSTEMD_STOP_TIMEOUT_SECONDS as f64 + 45.0) * 1_000.0;
const SYSTEMD_SETTLE_TIMEOUT_MS: f64 = 60_000.0;
const SYSTEMD_SETTLE_POLL_MS: f64 = 500.0;
const SYSTEMD_SETTLE_ATTEMPTS: u32 = 120;
const COMMAND_TIMEOUT_MS: f64 = 30_000.0;

/// A stop or restart whose final state could not be established. The links must not be rolled back on this: the
/// original job may still complete.
pub const SERVICE_STATE_UNKNOWN: &str = "SERVICE_STATE_UNKNOWN";

pub fn state_unknown(message: impl Into<String>) -> Error {
    Error::coded(SERVICE_STATE_UNKNOWN, message).with_name("ServiceStateUnknownError")
}

fn xml_escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn service_path(node_path: &str) -> String {
    let mut dirs: Vec<String> = Vec::new();
    let node_dir = dirname(node_path);
    for dir in [node_dir.as_str(), "/usr/local/bin", "/opt/homebrew/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        if !dirs.iter().any(|d| d == dir) {
            dirs.push(dir.to_string());
        }
    }
    dirs.join(":")
}

pub fn is_deployment_owned_definition(text: &str) -> bool {
    if text.contains(&format!("TeamClaude-Owner: {DEPLOYMENT_OWNER}")) {
        return true;
    }
    text.split("<key>TeamClaudeOwner</key>")
        .skip(1)
        .any(|rest| rest.trim_start().starts_with(&format!("<string>{DEPLOYMENT_OWNER}</string>")))
}

/// What a unit starts: the run script, with the sample's `<node> <current>/src/index.js` as its arguments.
fn command_line(layout: &Layout, node_path: &str) -> [String; 3] {
    [run_script_path(layout), node_path.to_string(), join(&layout.current, NODE_ENTRY)]
}

/// A path that is a unit value of its own, as `WorkingDirectory=` takes it: to the end of the line, blanks and quotes
/// included, with only `%` special. Quoting it would make the quotes a part of the path.
fn unit_path(value: &str) -> String {
    value.replace('%', "%%")
}

/// One word of a unit value, quoted only where systemd would otherwise split or reread it. Control characters are
/// refused before anything is rendered (`manager.rs`).
fn unit_word(value: &str) -> String {
    let value = unit_path(value);
    if value.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value
    }
}

/// An argument of `ExecStart=`, where `$` starts a variable too.
fn unit_argument(value: &str) -> String {
    unit_word(&value.replace('$', "$$"))
}

pub fn render_systemd_service(layout: &Layout, node_path: &str) -> String {
    let [script, node, entry] = command_line(layout, node_path);
    // The program itself is not looked at for variables.
    let (script, node, entry) = (unit_word(&script), unit_argument(&node), unit_argument(&entry));
    format!(
        "# TeamClaude-Owner: {DEPLOYMENT_OWNER}
[Unit]
Description=TeamClaude multi-account Claude proxy from Git
Documentation=https://github.com/KarpelesLab/teamclaude
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
WorkingDirectory={current}
ExecStart={script} {node} {entry} server --headless
Restart=always
RestartSec=5
TimeoutStopSec={SYSTEMD_STOP_TIMEOUT_SECONDS}
Environment={path}
Environment={config}
Environment=TEAMCLAUDE_DISABLE_AUTOUPDATE=1

[Install]
WantedBy=multi-user.target
",
        current = unit_path(&layout.current),
        path = unit_word(&format!("PATH={}", service_path(node_path))),
        config = unit_word(&format!("TEAMCLAUDE_CONFIG={}", layout.config_path)),
    )
}

pub fn render_launch_agent(layout: &Layout, node_path: &str) -> String {
    let [script, node, entry] = command_line(layout, node_path);
    let arguments = [&script, &node, &entry, "server", "--headless"]
        .iter()
        .map(|arg| format!("    <string>{}</string>", xml_escape(arg)))
        .collect::<Vec<_>>()
        .join("\n");
    let environment = [
        ("PATH", service_path(node_path)),
        ("TEAMCLAUDE_CONFIG", layout.config_path.clone()),
        ("TEAMCLAUDE_DISABLE_AUTOUPDATE", "1".to_string()),
    ]
    .iter()
    .map(|(key, value)| format!("    <key>{key}</key>\n    <string>{}</string>", xml_escape(value)))
    .collect::<Vec<_>>()
    .join("\n");
    let log = xml_escape(layout.log_file.as_deref().unwrap_or("null"));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
  <key>Label</key>
  <string>{SERVICE_LABEL}</string>
  <key>TeamClaudeOwner</key>
  <string>{DEPLOYMENT_OWNER}</string>
  <key>ProgramArguments</key>
  <array>
{arguments}
  </array>
  <key>WorkingDirectory</key>
  <string>{current}</string>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
  <key>EnvironmentVariables</key>
  <dict>
{environment}
  </dict>
</dict>
</plist>
",
        current = xml_escape(&layout.current),
    )
}

/// The service definition a deployment replaced. `contents` is absent from the metadata's copy.
#[derive(Clone, Debug, PartialEq)]
pub struct Backup {
    pub source: String,
    pub backup_path: String,
    pub contents: Option<String>,
    pub sha256: String,
    pub was_running: bool,
    /// Whether it started at boot; `None` in metadata written by the Node version, which does not note it.
    pub was_enabled: Option<bool>,
    pub restore_on_uninstall: bool,
}

impl Backup {
    /// The metadata's form, without the contents. The Node version ignores `wasEnabled`.
    pub fn to_value(&self) -> Value {
        let mut value = json!({
            "source": self.source,
            "backupPath": self.backup_path,
            "sha256": self.sha256,
            "wasRunning": self.was_running,
            "restoreOnUninstall": self.restore_on_uninstall,
        });
        if let Some(enabled) = self.was_enabled {
            value["wasEnabled"] = json!(enabled);
        }
        value
    }

    pub fn from_value(value: &Value) -> Option<Backup> {
        js::truthy(value).then(|| Backup {
            source: value["source"].as_str().unwrap_or_default().to_string(),
            backup_path: value["backupPath"].as_str().unwrap_or_default().to_string(),
            contents: value["contents"].as_str().map(str::to_string),
            sha256: value["sha256"].as_str().unwrap_or_default().to_string(),
            was_running: js::truthy(&value["wasRunning"]),
            was_enabled: value["wasEnabled"].as_bool(),
            restore_on_uninstall: js::truthy(&value["restoreOnUninstall"]),
        })
    }
}

/// `MainPID` of the unit: unreadable, or the pid with zero meaning no process. Callers must not read zero as a
/// fresh process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MainPid {
    Unreadable,
    Pid(i64),
}

/// Whether a `status` says that the service is meant to run: it does, or systemd is between two attempts to start it.
pub(super) fn is_up(status: &Value) -> bool {
    js::truthy(&status["running"]) || matches!(status["detail"].as_str(), Some("activating" | "reloading"))
}

/// What the manager needs from the service manager of the system.
pub trait DeployService {
    fn validate_definition(&self, contents: &str) -> Result<()>;
    fn backup_existing(&self) -> Result<Option<Backup>>;
    fn validate_backup(&self, backup: &Backup) -> Result<Backup>;
    fn stop(&self) -> LocalBoxFuture<'_, Result<()>>;
    fn install(&self, contents: &str) -> Result<()>;
    fn remove_owned_definition(&self) -> Result<bool>;
    /// Put a definition back, or none, and start it if it was running. The caller has stopped what runs now: starting
    /// an active unit does nothing, and its old process would go on.
    fn restore(&self, backup: Option<&Backup>) -> Result<()>;
    fn start(&self) -> Result<()>;
    fn restart(&self) -> LocalBoxFuture<'_, Result<()>>;
    /// `{ kind, installed, enabled, running, pid?, detail }`.
    fn status(&self) -> Result<Value>;
    /// The exit code of the log reader.
    fn logs(&self, lines: f64, follow: bool) -> Result<i32>;
    fn main_pid(&self) -> Result<MainPid>;
    /// What a start would run, drop-ins included; `None` when that cannot be said.
    fn start_command(&self) -> Result<Option<StartCommand>> {
        Ok(None)
    }
    /// Forget the starts that failed: they count against the start limit of whatever is started next.
    fn forget_failures(&self) -> Result<()> {
        Ok(())
    }
}

pub type Sleep = Rc<dyn Fn(f64) -> LocalBoxFuture<'static, ()>>;

pub fn real_sleep() -> Sleep {
    Rc::new(|ms| Box::pin(clock::sleep(ms)))
}

pub struct ServiceAdapter {
    pub layout: Layout,
    pub run: Run,
    pub uid: u32,
    pub now: Rc<dyn Fn() -> f64>,
    pub sleep: Sleep,
}

/// `systemctl show` output.
pub(super) fn parse_show(output: &str) -> std::collections::HashMap<&str, &str> {
    output.split('\n').filter_map(|line| line.split_once('=')).filter(|(key, _)| !key.is_empty()).collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Healthy,
    Failed,
    Pending,
}

fn stop_state(active: &str, _sub: &str) -> Outcome {
    match active {
        "inactive" | "failed" => Outcome::Healthy,
        // A stop that finished with the unit running again is a known failure.
        "active" => Outcome::Failed,
        _ => Outcome::Pending,
    }
}

fn restart_state(active: &str, sub: &str) -> Outcome {
    match active {
        "active" if sub == "running" => Outcome::Healthy,
        "failed" | "inactive" => Outcome::Failed,
        _ => Outcome::Pending,
    }
}

fn first_text<'a>(a: &'a str, b: &'a str) -> Option<&'a str> {
    [a.trim(), b.trim()].into_iter().find(|s| !s.is_empty())
}

fn failure(command: &str, argv: &[String], result: &RunResult) -> Error {
    let detail =
        first_text(&result.stderr, &result.stdout).map_or_else(|| format!("exit {}", result.code), str::to_string);
    Error::new(format!("{command} {} failed ({}): {detail}", argv.join(" "), result.code))
}

impl ServiceAdapter {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            run: default_runner(COMMAND_TIMEOUT_MS),
            uid: current_uid(),
            now: Rc::new(clock::now_ms),
            sleep: real_sleep(),
        }
    }

    fn systemd(&self) -> bool {
        self.layout.kind == "systemd"
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("{}/{SERVICE_LABEL}", self.domain())
    }

    fn file_name(&self) -> String {
        if self.systemd() { UNIT_NAME.into() } else { format!("{SERVICE_LABEL}.plist") }
    }

    fn call(&self, command: &str, argv: &[&str], options: &RunOptions) -> Result<RunResult> {
        (self.run)(command, &args(argv), options)
    }

    fn checked(&self, command: &str, argv: &[&str]) -> Result<RunResult> {
        let result = self.call(command, argv, &RunOptions::default())?;
        if result.code != 0 {
            return Err(failure(command, &args(argv), &result));
        }
        Ok(result)
    }

    /// A timed-out `systemctl stop`/`restart` leaves the job running. Follow it to completion instead of reporting
    /// failure while systemd is still acting. `Restart=always` can sample `activating/auto-restart` with no queued
    /// job between attempts, which is not a final state.
    async fn settle(&self, verb: &str, classify: fn(&str, &str) -> Outcome) -> Result<()> {
        let argv = [verb, UNIT_NAME];
        let result = self.call("systemctl", &argv, &RunOptions::timeout(SYSTEMD_COMMAND_TIMEOUT_MS))?;
        if result.code == 0 {
            return Ok(());
        }
        if !result.timed_out {
            return Err(failure("systemctl", &args(&argv), &result));
        }
        let deadline = clock::now_ms() + SYSTEMD_SETTLE_TIMEOUT_MS;
        let (mut active, mut sub, mut job) = (String::new(), String::new(), String::new());
        let mut attempt = 0;
        while attempt < SYSTEMD_SETTLE_ATTEMPTS && clock::now_ms() < deadline {
            attempt += 1;
            let shown = self.call(
                "systemctl",
                &["show", "-p", "ActiveState,SubState,Job", UNIT_NAME],
                &RunOptions::timeout(5_000.0),
            )?;
            if shown.code == 0 {
                let state = parse_show(&shown.stdout);
                let get = |key: &str| state.get(key).copied().unwrap_or("").to_string();
                (active, sub, job) = (get("ActiveState"), get("SubState"), get("Job"));
                if job.is_empty() {
                    match classify(&active, &sub) {
                        Outcome::Healthy => return Ok(()),
                        Outcome::Failed => {
                            let or_unknown = |s: &str| if s.is_empty() { "unknown".into() } else { s.to_string() };
                            return Err(Error::new(format!(
                                "systemctl {verb} {UNIT_NAME} failed; final state {}/{}",
                                or_unknown(&active),
                                or_unknown(&sub)
                            )));
                        }
                        Outcome::Pending => {}
                    }
                }
            }
            (self.sleep)(SYSTEMD_SETTLE_POLL_MS).await;
        }
        let last = if active.is_empty() {
            "no successful status probe".to_string()
        } else {
            let sub = if sub.is_empty() { "unknown" } else { &sub };
            let pending = if job.is_empty() { "" } else { ", job pending" };
            format!("last {active}/{sub}{pending}")
        };
        Err(state_unknown(format!("systemctl {verb} {UNIT_NAME}: state unknown after 60s ({last})")))
    }

    fn exists(path: &str) -> Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(Error::fs("lstat", path, &err)),
        }
    }

    fn read_regular_definition(&self) -> Result<String> {
        let path = &self.layout.service_file;
        let lstat = || std::fs::symlink_metadata(path).map_err(|err| Error::fs("lstat", path, &err));
        let before = lstat()?;
        if !before.is_file() {
            return Err(Error::new(format!("Service definition must be a regular file, not a symbolic link: {path}")));
        }
        let contents = super::launcher::read_lossy(path).map_err(|err| Error::fs("open", path, &err))?;
        let after = lstat()?;
        if !after.is_file() || before.dev() != after.dev() || before.ino() != after.ino() {
            return Err(Error::new(format!("Service definition changed during inspection: {path}")));
        }
        Ok(contents)
    }

    fn atomic_write(path: &str, contents: &str) -> Result<()> {
        let parent = dirname(path);
        std::fs::create_dir_all(&parent).map_err(|err| Error::fs("mkdir", &parent, &err))?;
        let temporary = format!("{path}.next-{}-{}", std::process::id(), crate::crypto::random_uuid());
        let written = write_new(&temporary, contents, 0o644)
            .and_then(|()| std::fs::rename(&temporary, path).map_err(|err| Error::fs("rename", &temporary, &err)));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written
    }

    fn daemon_reload(&self) -> Result<()> {
        if self.systemd() {
            self.checked("systemctl", &["daemon-reload"])?;
        }
        Ok(())
    }
}

fn write_new(path: &str, contents: &str, mode: u32) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .map_err(|err| Error::fs("open", path, &err))
}

/// `mkdtemp(prefix)`: a new directory of its own, mode 0700.
pub(super) fn make_temp_dir(prefix: &str) -> Result<String> {
    let mut attempt = 0;
    loop {
        let suffix: String = crate::crypto::hex(&crate::crypto::random_bytes(3));
        let path = format!("{prefix}{suffix}");
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => attempt += 1,
            Err(err) => return Err(Error::fs("mkdtemp", &path, &err)),
        }
    }
}

/// `os.tmpdir()`.
pub(super) fn temp_dir() -> String {
    crate::env::var("TMPDIR").filter(|d| !d.is_empty()).unwrap_or_else(|| "/tmp".into())
}

impl DeployService for ServiceAdapter {
    fn validate_definition(&self, contents: &str) -> Result<()> {
        let directory = make_temp_dir(&join(&temp_dir(), "teamclaude-service-"))?;
        let file = join(&directory, &self.file_name());
        let checked = write_new(&file, contents, 0o600).and_then(|()| {
            if self.systemd() {
                self.checked("systemd-analyze", &["verify", &file]).map(drop)
            } else {
                self.checked("plutil", &["-lint", &file]).map(drop)
            }
        });
        let _ = std::fs::remove_dir_all(&directory);
        checked
    }

    fn status(&self) -> Result<Value> {
        let installed = Self::exists(&self.layout.service_file)?;
        if self.systemd() {
            let enabled = self.call("systemctl", &["is-enabled", UNIT_NAME], &RunOptions::default())?;
            let active = self.call("systemctl", &["is-active", UNIT_NAME], &RunOptions::default())?;
            let detail = first_text(&active.stdout, &active.stderr).unwrap_or("inactive");
            return Ok(json!({
                "kind": "systemd",
                "installed": installed,
                "enabled": enabled.code == 0 && enabled.stdout.trim() == "enabled",
                "running": active.code == 0 && active.stdout.trim() == "active",
                "detail": detail,
            }));
        }
        let result = self.call("launchctl", &["print", &self.target()], &RunOptions::default())?;
        let pid = crate::service::launchd_pid(&result.stdout);
        let mut status = json!({
            "kind": "launchd",
            "installed": installed,
            "enabled": installed,
            "running": result.code == 0 && pid.is_some(),
        });
        if let Some(pid) = pid {
            status["pid"] = json!(pid);
        }
        status["detail"] = json!(if result.code == 0 { "loaded" } else { "not loaded" });
        Ok(status)
    }

    fn backup_existing(&self) -> Result<Option<Backup>> {
        if !Self::exists(&self.layout.service_file)? {
            return Ok(None);
        }
        let contents = self.read_regular_definition()?;
        let state = self.status()?;
        let base = join(&self.layout.backups, &timestamp((self.now)()));
        let mut directory = base.clone();
        let mut suffix = 1;
        while Self::exists(&directory)? {
            directory = format!("{base}-{suffix}");
            suffix += 1;
        }
        let backup_path = join(&directory, &self.file_name());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .map_err(|err| Error::fs("mkdir", &directory, &err))?;
        write_new(&backup_path, &contents, 0o600)?;
        let layout = &self.layout;
        let mentions_root = [&layout.root, &layout.repo, &layout.current, &layout.releases]
            .iter()
            .any(|path| !path.is_empty() && contents.contains(path.as_str()));
        Ok(Some(Backup {
            source: layout.service_file.clone(),
            backup_path,
            sha256: crate::crypto::sha256_hex(&contents),
            was_running: is_up(&state),
            was_enabled: self.systemd().then(|| js::truthy(&state["enabled"])),
            restore_on_uninstall: looks_npm_backed(&contents) && !mentions_root,
            contents: Some(contents),
        }))
    }

    fn validate_backup(&self, backup: &Backup) -> Result<Backup> {
        if backup.source != self.layout.service_file || !is_below(&self.layout.backups, &backup.backup_path) {
            return Err(Error::new("Service backup path or source is outside the deployment layout"));
        }
        let path = &backup.backup_path;
        let stat = std::fs::symlink_metadata(path).map_err(|err| Error::fs("lstat", path, &err))?;
        if !stat.is_file() {
            return Err(Error::new("Service backup must be a regular file"));
        }
        let contents = super::launcher::read_lossy(path).map_err(|err| Error::fs("open", path, &err))?;
        if crate::crypto::sha256_hex(&contents) != backup.sha256 {
            return Err(Error::new("Service backup SHA-256 does not match metadata"));
        }
        Ok(Backup { contents: Some(contents), ..backup.clone() })
    }

    fn stop(&self) -> LocalBoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.systemd() {
                return self.settle("stop", stop_state).await;
            }
            let result = self.call("launchctl", &["bootout", &self.target()], &RunOptions::default())?;
            let stderr = result.stderr.to_ascii_lowercase();
            let gone = ["could not find", "no such process", "not loaded"].iter().any(|s| stderr.contains(s));
            if result.code != 0 && !gone {
                let detail = result.stderr.trim();
                let detail = if detail.is_empty() { format!("exit {}", result.code) } else { detail.to_string() };
                return Err(Error::new(format!("launchctl bootout failed ({}): {detail}", result.code)));
            }
            Ok(())
        })
    }

    fn install(&self, contents: &str) -> Result<()> {
        if !is_deployment_owned_definition(contents) {
            return Err(Error::new("Refusing to install an unowned deployment service definition"));
        }
        Self::atomic_write(&self.layout.service_file, contents)?;
        if self.systemd() {
            self.checked("systemctl", &["daemon-reload"])?;
            self.checked("systemctl", &["enable", UNIT_NAME])?;
        }
        Ok(())
    }

    fn start(&self) -> Result<()> {
        if self.systemd() {
            self.checked("systemctl", &["start", UNIT_NAME])?;
        } else {
            self.checked("launchctl", &["bootstrap", &self.domain(), &self.layout.service_file])?;
        }
        Ok(())
    }

    fn restart(&self) -> LocalBoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.systemd() {
                return self.settle("restart", restart_state).await;
            }
            self.checked("launchctl", &["kickstart", "-k", &self.target()]).map(drop)
        })
    }

    fn main_pid(&self) -> Result<MainPid> {
        if !self.systemd() {
            return Ok(MainPid::Pid(0));
        }
        let result =
            self.call("systemctl", &["show", "-p", "MainPID", "--value", UNIT_NAME], &RunOptions::timeout(3_000.0))?;
        let pid = js::parse_number(result.stdout.trim());
        if result.code != 0 || !js::is_integer(pid) || pid < 0.0 {
            return Ok(MainPid::Unreadable);
        }
        Ok(MainPid::Pid(pid as i64))
    }

    fn start_command(&self) -> Result<Option<StartCommand>> {
        if !self.systemd() {
            return Ok(None);
        }
        let shown =
            self.call("systemctl", &["show", "-p", "ExecStart,DropInPaths", UNIT_NAME], &RunOptions::timeout(5_000.0))?;
        let shown = parse_show(&shown.stdout);
        let get = |key: &str| shown.get(key).copied().unwrap_or_default();
        Ok(StartCommand::parse(get("ExecStart"), get("DropInPaths")))
    }

    fn forget_failures(&self) -> Result<()> {
        if self.systemd() {
            // It fails for a unit that is not loaded, which has nothing to forget.
            self.call("systemctl", &["reset-failed", UNIT_NAME], &RunOptions::default())?;
        }
        Ok(())
    }

    fn remove_owned_definition(&self) -> Result<bool> {
        if !Self::exists(&self.layout.service_file)? {
            return Ok(false);
        }
        let contents = self.read_regular_definition()?;
        let path = &self.layout.service_file;
        if !is_deployment_owned_definition(&contents) {
            return Err(Error::new(format!("Service definition is not deployment-owned: {path}")));
        }
        if self.systemd() {
            self.checked("systemctl", &["disable", UNIT_NAME])?;
        }
        std::fs::remove_file(path).map_err(|err| Error::fs("unlink", path, &err))?;
        self.daemon_reload()?;
        Ok(true)
    }

    fn restore(&self, backup: Option<&Backup>) -> Result<()> {
        let Some(backup) = backup else {
            let path = &self.layout.service_file;
            if Self::exists(path)? {
                if self.systemd() {
                    // Its boot link would be left pointing at nothing.
                    self.checked("systemctl", &["disable", UNIT_NAME])?;
                }
                std::fs::remove_file(path).map_err(|err| Error::fs("unlink", path, &err))?;
            }
            return self.daemon_reload();
        };
        let trusted = backup.contents.as_ref().is_some_and(|c| crate::crypto::sha256_hex(c) == backup.sha256);
        let valid = if trusted { backup.clone() } else { self.validate_backup(backup)? };
        Self::atomic_write(&valid.source, valid.contents.as_deref().unwrap_or_default())?;
        self.daemon_reload()?;
        if valid.was_running {
            if self.systemd() {
                self.forget_failures()?;
                self.checked("systemctl", &["start", UNIT_NAME])?;
            } else {
                self.checked("launchctl", &["bootstrap", &self.domain(), &valid.source])?;
            }
        }
        if let Some(enabled) = valid.was_enabled {
            self.checked("systemctl", &[if enabled { "enable" } else { "disable" }, UNIT_NAME])?;
        }
        Ok(())
    }

    fn logs(&self, lines: f64, follow: bool) -> Result<i32> {
        let lines = js::to_string(lines);
        let (command, argv) = if self.systemd() {
            let last = if follow { "--follow" } else { "--no-pager" };
            ("journalctl", vec!["--unit", UNIT_NAME, "--lines", &lines, last])
        } else {
            let log = self.layout.log_file.as_deref().unwrap_or_default();
            let mut argv = vec!["-n", lines.as_str()];
            if follow {
                argv.push("-f");
            }
            argv.push(log);
            ("tail", argv)
        };
        Ok(self.call(command, &argv, &RunOptions::inherited())?.code)
    }
}

/// `/(?:node_modules\/@karpeleslab\/teamclaude|\/bin\/teamclaude)\b/`: a definition that starts an installed
/// package or command, which uninstall may put back.
fn looks_npm_backed(contents: &str) -> bool {
    ["node_modules/@karpeleslab/teamclaude", "/bin/teamclaude"].iter().any(|needle| {
        contents
            .match_indices(needle)
            .any(|(at, _)| !contents[at + needle.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
    })
}
