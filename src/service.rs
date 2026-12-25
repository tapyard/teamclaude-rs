//! `teamclaude service`: the login service of the operating system (`src/service.js`).
//!
//! macOS gets a LaunchAgent, Linux a systemd --user unit. Both are per-user: no root, no system-wide daemon. The
//! sample writes an interpreter and a script into them; this program writes its own path.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::rc::Rc;

use crate::cli::Args;
use crate::deploy::launcher::LAUNCHER_OWNER;
use crate::deploy::layout::current_platform;
use crate::deploy::process::{Run, args, current_uid, default_runner, dirname, join};
use crate::deploy::service::{Sleep, is_deployment_owned_definition, real_sleep};
use crate::error::{Error, Result};
use crate::{brand, clock, config, console_error, console_log, env, js};

pub const LABEL: &str = "com.karpeleslab.teamclaude";
pub const UNIT_NAME: &str = "teamclaude.service";

/// Which service manager to target, or `None` where we have nothing to offer.
pub fn service_kind(platform: &str) -> Option<&'static str> {
    match platform {
        "darwin" => Some("launchd"),
        "linux" => Some("systemd"),
        _ => None,
    }
}

pub fn launch_agent_path(home: &str) -> String {
    join(home, &format!("Library/LaunchAgents/{LABEL}.plist"))
}

pub fn systemd_unit_path(home: &str, xdg_config: Option<&str>) -> String {
    let base = xdg_config.filter(|x| !x.is_empty()).map_or_else(|| join(home, ".config"), str::to_string);
    join(&base, &format!("systemd/user/{UNIT_NAME}"))
}

pub fn log_path(home: &str, platform: &str) -> String {
    if platform == "darwin" {
        join(home, "Library/Logs/teamclaude.log")
    } else {
        join(home, ".local/state/teamclaude.log")
    }
}

/// What a unit starts: a program, and the script it runs where it is an interpreter.
#[derive(Clone, Debug, PartialEq)]
pub struct Exec {
    pub node: String,
    pub entry: Option<String>,
}

pub struct ResolveExec<'a> {
    pub exec_path: &'a str,
    pub argv1: Option<&'a str>,
    pub path_env: &'a str,
    pub realpath: &'a dyn Fn(&str) -> Option<String>,
    pub exists: &'a dyn Fn(&str) -> bool,
    /// Whether a file on PATH is the launcher of the deployment that `exec_path` (the second argument) belongs to.
    pub is_launcher: &'a dyn Fn(&str, &str) -> bool,
}

/// The path to bake into the unit. The running file's own path may be versioned (a Homebrew Cellar directory that
/// the next upgrade deletes, a release of `teamclaude deploy`), so prefer the entry on PATH that resolves to the same
/// file or starts it.
pub fn resolve_exec(options: ResolveExec) -> Exec {
    let ResolveExec { exec_path, argv1, path_env, realpath, exists, is_launcher } = options;
    let name = crate::deploy::process::basename(exec_path);
    let real = realpath(exec_path);
    let found = path_env.split(':').filter(|d| !d.is_empty()).map(|d| join(d, &name)).find(|candidate| {
        let same = || real.is_some() && realpath(candidate) == real;
        exists(candidate) && (same() || is_launcher(candidate, exec_path))
    });
    Exec { node: found.unwrap_or_else(|| exec_path.to_string()), entry: argv1.map(str::to_string) }
}

/// `resolve_exec` for this process.
pub fn current_exec() -> Exec {
    let exec_path = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    resolve_exec(ResolveExec {
        exec_path: &exec_path,
        argv1: None,
        path_env: &env::var("PATH").unwrap_or_default(),
        realpath: &|p| std::fs::canonicalize(p).ok().map(|p| p.to_string_lossy().into_owned()),
        exists: &|p| Path::new(p).exists(),
        is_launcher: &starts_release,
    })
}

/// Is `candidate` the owned launcher of the deployment whose release `exec_path` is?
fn starts_release(candidate: &str, exec_path: &str) -> bool {
    let Some((root, _)) = exec_path.split_once("/releases/") else { return false };
    // The launcher is a few lines; anything longer is not read whole.
    let mut text = String::new();
    let read = std::fs::File::open(candidate).and_then(|f| f.take(16 * 1024).read_to_string(&mut text));
    read.is_ok() && text.contains(LAUNCHER_OWNER) && text.contains(&format!("{root}/current/"))
}

/// PATH for the service. A service manager starts with next to nothing, and keep-warm spawns `claude` by name,
/// which the native installer puts into `~/.local/bin`.
pub fn service_path(exec: &Exec, home: &str, exists: impl Fn(&str) -> bool) -> String {
    let mut dirs = vec![dirname(&exec.node)];
    dirs.extend(exec.entry.as_deref().map(dirname));
    dirs.extend(["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(str::to_string));
    if !home.is_empty() {
        let local = join(home, ".local/bin");
        if exists(&local) {
            dirs.push(local);
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for dir in dirs {
        if !dir.is_empty() && !unique.contains(&dir) {
            unique.push(dir);
        }
    }
    unique.join(":")
}

fn xml_escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The LaunchAgent. `ProcessType` is Standard: Background carries a QoS clamp that starved the proxy, Interactive
/// is for processes with a UI.
pub fn render_launch_agent(exec: &Exec, log: &str, path: &str, config_path: Option<&str>) -> String {
    let arguments = [Some(exec.node.as_str()), exec.entry.as_deref(), Some("server"), Some("--headless")]
        .into_iter()
        .flatten()
        .map(|a| format!("    <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut environment = vec![format!("    <key>PATH</key>\n    <string>{}</string>", xml_escape(path))];
    if let Some(config) = config_path.filter(|c| !c.is_empty()) {
        environment.push(format!("    <key>TEAMCLAUDE_CONFIG</key>\n    <string>{}</string>", xml_escape(config)));
    }
    let environment = environment.join("\n");
    let log = xml_escape(log);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
{arguments}
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Standard</string>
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
"
    )
}

/// One word of a systemd unit value, double-quoted the way systemd.syntax(7) reads it. Control characters are
/// refused: a newline would start a new line of the unit, and systemd has no escape that makes them safe.
pub fn systemd_quote(value: &str) -> Result<String> {
    if value.chars().any(|c| c < ' ' || c == '\u{7f}') {
        return Err(Error::new(format!(
            "Cannot write a systemd unit with a control character in {}",
            js::json::quote(value)
        )));
    }
    Ok(format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")))
}

pub fn render_systemd_unit(exec: &Exec, path: &str, config_path: Option<&str>) -> Result<String> {
    let mut environment = vec![format!("Environment={}", systemd_quote(&format!("PATH={path}"))?)];
    if let Some(config) = config_path.filter(|c| !c.is_empty()) {
        environment.push(format!("Environment={}", systemd_quote(&format!("TEAMCLAUDE_CONFIG={config}"))?));
    }
    let mut command = systemd_quote(&exec.node)?;
    if let Some(entry) = &exec.entry {
        command.push(' ');
        command.push_str(&systemd_quote(entry)?);
    }
    let environment = environment.join("\n");
    Ok(format!(
        "[Unit]
Description=TeamClaude multi-account Claude proxy
Documentation=https://github.com/KarpelesLab/teamclaude
After=network-online.target

[Service]
ExecStart={command} server --headless
Restart=always
RestartSec=5
{environment}

[Install]
WantedBy=default.target
"
    ))
}

pub type Log = Rc<dyn Fn(&str)>;

/// What the functions of this module are given; `ServiceOptions::current` is this machine.
#[derive(Clone)]
pub struct ServiceOptions {
    pub kind: Option<&'static str>,
    pub home: String,
    pub platform: String,
    pub exec: Exec,
    pub run: Run,
    pub config_path: Option<String>,
    pub log: Log,
    pub xdg_config: Option<String>,
    pub uid: u32,
    pub sleep: Sleep,
    pub now: Rc<dyn Fn() -> f64>,
}

impl ServiceOptions {
    pub fn current() -> Self {
        let platform = current_platform();
        Self {
            kind: service_kind(platform),
            home: config::home_dir().to_string_lossy().into_owned(),
            platform: platform.into(),
            exec: current_exec(),
            run: default_runner(0.0),
            config_path: None,
            log: Rc::new(|line| console_log!("{line}")),
            xdg_config: env::var("XDG_CONFIG_HOME"),
            uid: current_uid(),
            sleep: real_sleep(),
            now: Rc::new(clock::now_ms),
        }
    }

    /// `gui/<uid>`, the launchd domain a per-user agent lives in.
    fn gui_domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn call(&self, command: &str, argv: &[&str]) -> Result<crate::deploy::process::RunResult> {
        (self.run)(command, &args(argv), &Default::default())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServiceResult {
    pub ok: bool,
    pub error: Option<String>,
    pub file: Option<String>,
    pub log_file: Option<String>,
    pub deployment_owned: bool,
}

impl ServiceResult {
    fn done(file: String, log_file: Option<String>) -> Self {
        Self { ok: true, file: Some(file), log_file, ..Self::default() }
    }

    fn failed(error: impl Into<String>, file: Option<String>) -> Self {
        Self { error: Some(error.into()), file, ..Self::default() }
    }
}

fn refuse_deployment_owned(file: &str) -> Result<Option<ServiceResult>> {
    match std::fs::read(file) {
        Ok(text) if is_deployment_owned_definition(&String::from_utf8_lossy(&text)) => Ok(Some(ServiceResult {
            error: Some("This service is managed by teamclaude deploy. Use: teamclaude deploy status".into()),
            deployment_owned: true,
            ..ServiceResult::default()
        })),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::fs("open", file, &err)),
    }
}

// launchd lets go of a booted-out agent on its own schedule: a `bootstrap` sent before it is done with the label
// fails with EIO, and by then the old agent is gone and the new one never loaded. So the install waits until
// `launchctl print` no longer finds the label, and retries a bootstrap that still answers EIO. The cap outlasts
// launchd's ExitTimeOut.
pub const LAUNCHD_UNLOAD_WAIT_MS: f64 = 30_000.0;
const LAUNCHD_UNLOAD_POLL_MS: f64 = 250.0;
/// launchctl exits with the errno it reports, so EIO is exit status 5.
const BOOTSTRAP_EIO: i32 = 5;
const BOOTSTRAP_RETRY_PAUSES_MS: [f64; 2] = [1000.0, 2000.0];

/// `mkdir -p` and `writeFile(path, text, { mode: 0o644 })`.
fn write_unit(file: &str, text: &str) -> Result<()> {
    let parent = dirname(file);
    std::fs::create_dir_all(&parent).map_err(|err| Error::fs("mkdir", &parent, &err))?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(file)
        .and_then(|mut out| out.write_all(text.as_bytes()))
        .map_err(|err| Error::fs("open", file, &err))
}

fn said(stderr: &str, fallback: String) -> String {
    let text = stderr.trim();
    if text.is_empty() { fallback } else { text.to_string() }
}

pub async fn install_service(options: &ServiceOptions) -> Result<ServiceResult> {
    let Some(kind) = options.kind else {
        return Ok(ServiceResult::failed(format!("No service integration for {}", options.platform), None));
    };
    let log_file = log_path(&options.home, &options.platform);
    let path = service_path(&options.exec, &options.home, |p| Path::new(p).exists());
    let config_path = options.config_path.as_deref();
    let log = &options.log;

    if kind == "launchd" {
        let plist = launch_agent_path(&options.home);
        if let Some(refusal) = refuse_deployment_owned(&plist)? {
            return Ok(refusal);
        }
        let log_dir = dirname(&log_file);
        std::fs::create_dir_all(&log_dir).map_err(|err| Error::fs("mkdir", &log_dir, &err))?;
        write_unit(&plist, &render_launch_agent(&options.exec, &log_file, &path, config_path))?;
        // Replace any previous registration first: bootstrap fails outright when the label is already loaded.
        let domain = options.gui_domain();
        let target = format!("{domain}/{LABEL}");
        options.call("launchctl", &["bootout", &target])?;
        let deadline = (options.now)() + LAUNCHD_UNLOAD_WAIT_MS;
        while options.call("launchctl", &["print", &target])?.code == 0 && (options.now)() < deadline {
            (options.sleep)(LAUNCHD_UNLOAD_POLL_MS).await;
        }
        let mut boot = options.call("launchctl", &["bootstrap", &domain, &plist])?;
        for pause in BOOTSTRAP_RETRY_PAUSES_MS {
            if boot.code != BOOTSTRAP_EIO {
                break;
            }
            (options.sleep)(pause).await;
            boot = options.call("launchctl", &["bootstrap", &domain, &plist])?;
        }
        if boot.code == BOOTSTRAP_EIO {
            // The first line is the error; launchctl's hint under it is not a way out. Say what is.
            let first = boot.stderr.trim().split('\n').next().filter(|s| !s.is_empty());
            let first = first.unwrap_or("launchctl bootstrap exited 5 (EIO)");
            return Ok(ServiceResult::failed(
                format!(
                    "{first} (tried {} times). launchd may still be removing the previous service; once `teamclaude \
                     service status` reads \"not loaded\", run `teamclaude service install` again",
                    BOOTSTRAP_RETRY_PAUSES_MS.len() + 1
                ),
                Some(plist),
            ));
        }
        if boot.code != 0 {
            let error = said(&boot.stderr, format!("launchctl bootstrap exited {}", boot.code));
            return Ok(ServiceResult::failed(error, Some(plist)));
        }
        log(&format!("[TeamClaude] Service installed: {plist}"));
        log(&format!("[TeamClaude] Logs: {log_file}"));
        return Ok(ServiceResult::done(plist, Some(log_file)));
    }

    let unit = systemd_unit_path(&options.home, options.xdg_config.as_deref());
    if let Some(refusal) = refuse_deployment_owned(&unit)? {
        return Ok(refusal);
    }
    let text = render_systemd_unit(&options.exec, &path, config_path)?;
    write_unit(&unit, &text)?;
    options.call("systemctl", &["--user", "daemon-reload"])?;
    let enable = options.call("systemctl", &["--user", "enable", UNIT_NAME])?;
    if enable.code != 0 {
        let error = said(&enable.stderr, format!("systemctl exited {}", enable.code));
        return Ok(ServiceResult::failed(error, Some(unit)));
    }
    // Restart, not `enable --now`: starting a unit that is already running does nothing, so a reinstall left the
    // old process on the old ExecStart while reporting success. `restart` starts a stopped unit too.
    let restart = options.call("systemctl", &["--user", "restart", UNIT_NAME])?;
    if restart.code != 0 {
        let error = said(&restart.stderr, format!("systemctl restart exited {}", restart.code));
        return Ok(ServiceResult::failed(error, Some(unit)));
    }
    log(&format!("[TeamClaude] Service installed: {unit}"));
    log("[TeamClaude] Logs: journalctl --user --unit teamclaude.service --follow");
    // Without lingering the unit dies with the last login session.
    log("[TeamClaude] To keep it running with no session open: loginctl enable-linger $USER");
    Ok(ServiceResult::done(unit, None))
}

fn remove_if_present(file: &str) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(Error::fs("unlink", file, &err)),
        _ => Ok(()),
    }
}

pub fn uninstall_service(options: &ServiceOptions) -> Result<ServiceResult> {
    let Some(kind) = options.kind else {
        return Ok(ServiceResult::failed("No service integration for this platform", None));
    };
    let launchd = kind == "launchd";
    let file = if launchd {
        launch_agent_path(&options.home)
    } else {
        systemd_unit_path(&options.home, options.xdg_config.as_deref())
    };
    if let Some(refusal) = refuse_deployment_owned(&file)? {
        return Ok(refusal);
    }
    if launchd {
        options.call("launchctl", &["bootout", &format!("{}/{LABEL}", options.gui_domain())])?;
        remove_if_present(&file)?;
    } else {
        options.call("systemctl", &["--user", "disable", "--now", UNIT_NAME])?;
        remove_if_present(&file)?;
        options.call("systemctl", &["--user", "daemon-reload"])?;
    }
    (options.log)(&format!("[TeamClaude] Service removed: {file}"));
    Ok(ServiceResult::done(file, None))
}

/// `/\bpid = (\d+)/` of `launchctl print`.
pub fn launchd_pid(output: &str) -> Option<String> {
    output.match_indices("pid = ").find_map(|(at, needle)| {
        let word = output[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let digits: String = output[at + needle.len()..].chars().take_while(char::is_ascii_digit).collect();
        (!word && !digits.is_empty()).then_some(digits)
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServiceStatus {
    pub installed: bool,
    pub running: bool,
    pub pid: Option<String>,
    pub file: Option<String>,
    pub detail: String,
}

pub fn service_status(options: &ServiceOptions) -> Result<ServiceStatus> {
    let Some(kind) = options.kind else {
        return Ok(ServiceStatus { detail: "unsupported platform".into(), ..ServiceStatus::default() });
    };
    if kind == "launchd" {
        let file = launch_agent_path(&options.home);
        let installed = Path::new(&file).exists();
        let result = options.call("launchctl", &["print", &format!("{}/{LABEL}", options.gui_domain())])?;
        let pid = launchd_pid(&result.stdout);
        let detail = if result.code == 0 { "loaded" } else { "not loaded" };
        let running = result.code == 0 && pid.is_some();
        return Ok(ServiceStatus { installed, running, pid, file: Some(file), detail: detail.into() });
    }
    let file = systemd_unit_path(&options.home, options.xdg_config.as_deref());
    let result = options.call("systemctl", &["--user", "is-active", UNIT_NAME])?;
    let active = result.stdout.trim();
    let detail = if active.is_empty() { result.stderr.trim() } else { active };
    Ok(ServiceStatus {
        installed: Path::new(&file).exists(),
        running: active == "active",
        pid: None,
        file: Some(file),
        detail: detail.to_string(),
    })
}

/// The unit file contents, for `service print`; `None` where there is no service manager.
pub fn render_service(options: &ServiceOptions) -> Result<Option<String>> {
    let Some(kind) = options.kind else { return Ok(None) };
    let path = service_path(&options.exec, &options.home, |p| Path::new(p).exists());
    let config_path = options.config_path.as_deref();
    Ok(Some(if kind == "launchd" {
        render_launch_agent(&options.exec, &log_path(&options.home, &options.platform), &path, config_path)
    } else {
        render_systemd_unit(&options.exec, &path, config_path)?
    }))
}

/// What is installed, to compare with what would be written now.
pub fn read_installed(options: &ServiceOptions) -> Option<String> {
    let kind = options.kind?;
    let file = if kind == "launchd" {
        launch_agent_path(&options.home)
    } else {
        systemd_unit_path(&options.home, options.xdg_config.as_deref())
    };
    std::fs::read(file).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// `teamclaude service <install|uninstall|status|print>`.
pub async fn service_command(command_args: &Args) -> Result<i32> {
    let sub = command_args.rest().first().map_or("status", String::as_str);
    let mut options = ServiceOptions::current();
    let Some(kind) = options.kind else {
        console_error!("teamclaude service: no service integration for {}", options.platform);
        console_error!("Run the proxy yourself with: teamclaude server --headless");
        return Ok(1);
    };
    // A service does not inherit the shell's TEAMCLAUDE_CONFIG: carry an explicit path into the unit, or the
    // service would serve a different account list than the CLI does.
    options.config_path = brand::env_var("CONFIG").filter(|c| !c.is_empty());

    match sub {
        "install" => {
            let result = install_service(&options).await?;
            if !result.ok {
                console_error!("teamclaude service install failed: {}", result.error.unwrap_or_default());
                return Ok(1);
            }
        }
        "uninstall" => {
            let result = uninstall_service(&options)?;
            if !result.ok {
                console_error!("teamclaude service uninstall failed: {}", result.error.unwrap_or_default());
                return Ok(1);
            }
        }
        "print" => {
            if let Some(text) = render_service(&options)? {
                crate::console::write_stdout(&text);
            }
        }
        "status" => {
            let status = service_status(&options)?;
            let file = status.file.clone().filter(|_| status.installed);
            console_log!("Service:   {}", file.as_deref().unwrap_or("not installed"));
            let state = match (&status.pid, status.running) {
                (Some(pid), true) => format!("running (pid {pid})"),
                (None, true) => "running".into(),
                (_, false) => status.detail.clone(),
            };
            console_log!("State:     {state}");
            if kind == "launchd" {
                console_log!("Logs:      {}", log_path(&options.home, &options.platform));
            } else {
                console_log!("Logs:      journalctl --user --unit teamclaude.service");
            }
        }
        _ => {
            console_error!("Usage: teamclaude service <install|uninstall|status|print>");
            return Ok(1);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
