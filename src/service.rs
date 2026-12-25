//! `teamrouter service`: the login service of the operating system (`src/service.js`).
//!
//! macOS gets a LaunchAgent, Linux a systemd --user unit. Both are per-user: no root, no system-wide daemon. The
//! sample writes an interpreter and a script into them; this program writes its own path.
//!
//! Up to 0.1.0 and in the sample the service is called `teamclaude`. An installation takes the place of one of that name in
//! the same step, with its config: two servers would share a config, and the second would find the port taken.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::cli::Args;
use crate::deploy::launcher::LAUNCHER_OWNER;
use crate::deploy::layout::current_platform;
use crate::deploy::process::{Run, args, current_uid, default_runner, dirname, join};
use crate::deploy::service::{Sleep, is_deployment_owned_definition, real_sleep};
use crate::error::{Error, Result};
use crate::{brand, clock, config, console_error, console_log, env, js};

pub const LABEL: &str = "com.karpeleslab.teamrouter";
pub const UNIT_NAME: &str = "teamrouter.service";
/// The names up to 0.1.0, which are the sample's.
pub const LEGACY_LABEL: &str = "com.karpeleslab.teamclaude";
pub const LEGACY_UNIT_NAME: &str = "teamclaude.service";

const HEADLESS: &str = "--headless";

mod kept;

use kept::{ConfigOf, Kept};

/// Which service manager to target, or `None` where we have nothing to offer.
pub fn service_kind(platform: &str) -> Option<&'static str> {
    match platform {
        "darwin" => Some("launchd"),
        "linux" => Some("systemd"),
        _ => None,
    }
}

pub fn launch_agent_path(home: &str) -> String {
    agent_path(home, LABEL)
}

fn agent_path(home: &str, label: &str) -> String {
    join(home, &format!("Library/LaunchAgents/{label}.plist"))
}

pub fn systemd_unit_path(home: &str, xdg_config: Option<&str>) -> String {
    unit_path(home, xdg_config, UNIT_NAME)
}

fn unit_path(home: &str, xdg_config: Option<&str>, unit: &str) -> String {
    let base = xdg_config.filter(|x| !x.is_empty()).map_or_else(|| join(home, ".config"), str::to_string);
    join(&base, &format!("systemd/user/{unit}"))
}

pub fn log_path(home: &str, platform: &str) -> String {
    log_path_of(home, platform, brand::NAME)
}

fn log_path_of(home: &str, platform: &str, name: &str) -> String {
    let directory = if platform == "darwin" { "Library/Logs" } else { ".local/state" };
    join(home, &format!("{directory}/{name}.log"))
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
/// the next upgrade deletes, a release of `teamrouter deploy`), so prefer the entry on PATH that resolves to the same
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
pub(crate) fn starts_release(candidate: &str, exec_path: &str) -> bool {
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
        environment.push(format!("    <key>TEAMROUTER_CONFIG</key>\n    <string>{}</string>", xml_escape(config)));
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
        environment.push(format!("Environment={}", systemd_quote(&format!("TEAMROUTER_CONFIG={config}"))?));
    }
    let mut command = systemd_quote(&exec.node)?;
    if let Some(entry) = &exec.entry {
        command.push(' ');
        command.push_str(&systemd_quote(entry)?);
    }
    let environment = environment.join("\n");
    Ok(format!(
        "[Unit]
Description=TeamRouter multi-account Claude proxy
Documentation=https://github.com/tapyard/teamrouter-rs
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

    /// The definition of the service, or of the one with the name up to 0.1.0.
    fn definition(&self, legacy: bool) -> String {
        if self.kind == Some("launchd") {
            agent_path(&self.home, if legacy { LEGACY_LABEL } else { LABEL })
        } else {
            let unit = if legacy { LEGACY_UNIT_NAME } else { UNIT_NAME };
            unit_path(&self.home, self.xdg_config.as_deref(), unit)
        }
    }

    /// The logs that an agent of either name was given.
    fn logs(&self) -> [String; 2] {
        [brand::NAME, brand::LEGACY_NAME].map(|name| log_path_of(&self.home, &self.platform, name))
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
            error: Some("This service is managed by teamrouter deploy. Use: teamrouter deploy status".into()),
            deployment_owned: true,
            ..ServiceResult::default()
        })),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::fs("open", file, &err)),
    }
}

/// A service of the old name which an installation replaces.
struct Old {
    file: String,
    text: String,
    /// Where the file is really, when it is a link, as from a directory of dotfiles.
    link: Option<PathBuf>,
}

impl Old {
    /// `Err` is the refusal: a definition of that name that is somebody else's.
    fn find(options: &ServiceOptions) -> Result<std::result::Result<Option<Self>, ServiceResult>> {
        let file = options.definition(true);
        if let Some(refusal) = refuse_deployment_owned(&file)? {
            return Ok(Err(refusal));
        }
        let Some(text) = read_definition(&file)? else { return Ok(Ok(None)) };
        if kept::made_here(&text) {
            let link = std::fs::read_link(&file).ok();
            return Ok(Ok(Some(Self { file, text, link })));
        }
        let why = format!(
            "{file} was not written by `service install`. If it starts this proxy, stop it and move it away: two servers \
             would share one config"
        );
        Ok(Err(ServiceResult::failed(why, Some(file))))
    }

    fn aside(&self) -> String {
        format!("{}.old", self.file)
    }

    /// Out of the service manager's sight, but not lost: somebody may have edited it.
    fn set_aside(&self) -> Result<()> {
        match (std::fs::rename(&self.file, self.aside()), &self.link) {
            // systemd takes a link to a unit elsewhere away when the unit is disabled.
            (Err(err), Some(link)) if err.kind() == std::io::ErrorKind::NotFound => {
                remove_if_present(&self.aside())?;
                std::os::unix::fs::symlink(link, self.aside()).map_err(|err| Error::fs("symlink", self.aside(), &err))
            }
            (done, _) => done.map_err(|err| Error::fs("rename", &self.file, &err)),
        }
    }

    /// Undo `set_aside`, or the removal of a link.
    fn put_back(&self) -> Result<()> {
        if std::fs::symlink_metadata(&self.file).is_ok() {
            return Ok(());
        }
        match &self.link {
            Some(link) => {
                std::os::unix::fs::symlink(link, &self.file).map_err(|err| Error::fs("symlink", &self.file, &err))
            }
            None => std::fs::rename(self.aside(), &self.file).map_err(|err| Error::fs("rename", self.aside(), &err)),
        }
    }
}

/// The text of a definition, `None` when there is none.
fn read_definition(file: &str) -> Result<Option<String>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::fs("open", file, &err)),
    }
}

/// Where the settings of a unit from `systemctl --user edit` lie.
fn drop_in_dir(unit: &str) -> String {
    format!("{unit}.d")
}

/// The texts of a unit's drop-ins, in the order systemd reads them.
fn drop_ins(unit: &str) -> Vec<String> {
    let mut files: Vec<PathBuf> =
        std::fs::read_dir(drop_in_dir(unit)).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    files.retain(|file| file.extension().is_some_and(|extension| extension == "conf"));
    files.sort();
    files
        .iter()
        .filter_map(|file| std::fs::read(file).ok())
        .map(|text| String::from_utf8_lossy(&text).into_owned())
        .collect()
}

/// What became of the drop-ins of the old unit: limits and proxies that somebody set.
#[derive(Default)]
struct CopiedDropIns {
    /// The files written, and their directory when it was made for them.
    written: Vec<String>,
    dir: Option<String>,
    /// Files that were not copied, since the new unit has others of that name.
    left: Vec<String>,
}

impl CopiedDropIns {
    fn copy(&mut self, from: &str, unit: &str) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(from) else { return Ok(()) };
        let to = drop_in_dir(unit);
        for entry in entries.flatten().map(|entry| entry.path()).filter(|entry| entry.is_file()) {
            let Some(name) = entry.file_name().map(|name| name.to_string_lossy().into_owned()) else { continue };
            let target = join(&to, &name);
            let original = std::fs::read(&entry).map_err(|err| Error::fs("open", &entry, &err))?;
            let changed = std::str::from_utf8(&original).ok().and_then(kept::without_command);
            let content = changed.map_or(original, String::into_bytes);
            if Path::new(&target).exists() {
                if std::fs::read(&target).ok() != Some(content) {
                    self.left.push(format!("{} (there is another {target})", entry.display()));
                }
                continue;
            }
            if !Path::new(&to).exists() {
                std::fs::create_dir_all(&to).map_err(|err| Error::fs("mkdir", &to, &err))?;
                self.dir = Some(to.clone());
            }
            self.written.push(target.clone());
            // With its mode: there may be a password in it.
            std::fs::copy(&entry, &target)
                .and_then(|_| std::fs::write(&target, content))
                .map_err(|err| Error::fs("copyfile", &target, &err))?;
        }
        Ok(())
    }

    fn undo(&self) {
        for file in &self.written {
            let _ = std::fs::remove_file(file);
        }
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// A definition to be written, and what it takes over from the one before it.
struct Rendered {
    text: String,
    kept: Kept,
}

/// The new definition. What was added to the installed one, or to the one of the old name, goes over.
fn render_with(options: &ServiceOptions, old: Option<&Old>) -> Result<Rendered> {
    let file = options.definition(false);
    let launchd = options.kind == Some("launchd");
    let installed = read_definition(&file)?;
    let mut kept = match (&installed, old) {
        (None, None) => Kept::default(),
        (Some(text), _) if launchd => kept::of_agent(text, &options.logs()),
        (None, Some(old)) if launchd => kept::of_agent(&old.text, &options.logs()),
        (Some(text), _) => kept::of_unit(text, &drop_ins(&file), false),
        (None, Some(old)) => kept::of_unit(&old.text, &drop_ins(&old.file), true),
    };
    if options.config_path.is_some() {
        kept = kept.without_config();
    }
    let mut path = service_path(&options.exec, &options.home, |p| Path::new(p).exists());
    // Where `claude` may be, for keep-warm: npm puts it beside `node`, which the old service had on its PATH.
    for dir in kept.path.iter().filter(|dir| dir.starts_with('/') && Path::new(dir).is_dir()) {
        if !path.split(':').any(|known| known == dir) {
            path = format!("{path}:{dir}");
        }
    }
    let config = options.config_path.as_deref();
    let text = if launchd {
        let log = log_path(&options.home, &options.platform);
        kept::into_agent(&render_launch_agent(&options.exec, &log, &path, config), &kept)
    } else {
        kept::into_unit(&render_systemd_unit(&options.exec, &path, config)?, &kept)
    };
    Ok(Rendered { text, kept })
}

/// Tell what a new definition took over, and which config it uses when that is not the usual one.
fn tell_what_was_kept(options: &ServiceOptions, file: &str, kept: &Kept, left: &[String]) {
    let log = &options.log;
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let config = if options.kind == Some("launchd") {
        kept::config_of_agent(&text)
    } else {
        kept::config_of_unit(&text, &drop_ins(file), &options.home)
    };
    match config {
        ConfigOf::Usual => {}
        ConfigOf::Path(path) => log(&format!("[TeamRouter] Config: {path}")),
        ConfigOf::File(from) => log(&format!("[TeamRouter] Config: what {from} says, or the usual one")),
    }
    let names = kept.names();
    if !names.is_empty() {
        log(&format!("[TeamRouter] Kept, since somebody added it: {}", names.join(", ")));
    }
    let left: Vec<&str> = kept.left.iter().chain(left).map(String::as_str).collect();
    if !left.is_empty() {
        log(&format!("[TeamRouter] Not carried over, so see whether you need it: {}", left.join("; ")));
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

/// Take an agent from launchd and wait until its label is free.
async fn unload(options: &ServiceOptions, label: &str) -> Result<()> {
    let target = format!("{}/{label}", options.gui_domain());
    options.call("launchctl", &["bootout", &target])?;
    let deadline = (options.now)() + LAUNCHD_UNLOAD_WAIT_MS;
    while options.call("launchctl", &["print", &target])?.code == 0 && (options.now)() < deadline {
        (options.sleep)(LAUNCHD_UNLOAD_POLL_MS).await;
    }
    Ok(())
}

pub async fn install_service(options: &ServiceOptions) -> Result<ServiceResult> {
    let Some(kind) = options.kind else {
        return Ok(ServiceResult::failed(format!("No service integration for {}", options.platform), None));
    };
    let file = options.definition(false);
    if let Some(refusal) = refuse_deployment_owned(&file)? {
        return Ok(refusal);
    }
    let old = match Old::find(options)? {
        Ok(old) => old,
        Err(refusal) => return Ok(refusal),
    };
    let new = render_with(options, old.as_ref())?;
    // What does not go over would be gone with the file.
    if !new.kept.left.is_empty() && Path::new(&file).exists() {
        let copy = format!("{file}.old");
        std::fs::copy(&file, &copy).map_err(|err| Error::fs("copyfile", &copy, &err))?;
    }
    if kind == "launchd" {
        install_agent(options, &file, &new, old.as_ref()).await
    } else {
        install_unit(options, &file, &new, old.as_ref())
    }
}

/// Load an agent; one that launchd has not finished removing answers EIO for a moment.
async fn bootstrap(options: &ServiceOptions, plist: &str) -> Result<crate::deploy::process::RunResult> {
    let domain = options.gui_domain();
    let mut boot = options.call("launchctl", &["bootstrap", &domain, plist])?;
    for pause in BOOTSTRAP_RETRY_PAUSES_MS {
        if boot.code != BOOTSTRAP_EIO {
            break;
        }
        (options.sleep)(pause).await;
        boot = options.call("launchctl", &["bootstrap", &domain, plist])?;
    }
    Ok(boot)
}

/// The end of the message when an installation failed that was to replace the service `name`.
fn restored(name: &str, back: Result<()>) -> String {
    match back {
        Ok(()) => format!("(the service {name} is as it was)"),
        Err(err) => format!("(and the service {name} could not be brought back: {})", err.message),
    }
}

/// Put the definition back that was there before, or none.
fn write_back(file: &str, before: Option<&str>) -> Result<()> {
    match before {
        Some(text) => write_unit(file, text),
        None => remove_if_present(file),
    }
}

async fn install_agent(
    options: &ServiceOptions,
    plist: &str,
    new: &Rendered,
    old: Option<&Old>,
) -> Result<ServiceResult> {
    let log = &options.log;
    let log_dir = dirname(&log_path(&options.home, &options.platform));
    std::fs::create_dir_all(&log_dir).map_err(|err| Error::fs("mkdir", &log_dir, &err))?;
    let before = read_definition(plist)?;
    // A service that was stopped stays so when the new one fails.
    let was_loaded = match old {
        Some(_) => {
            let target = format!("{}/{LEGACY_LABEL}", options.gui_domain());
            options.call("launchctl", &["print", &target])?.code == 0
        }
        None => false,
    };
    write_unit(plist, &new.text)?;
    let load = async {
        if let Some(old) = old {
            unload(options, LEGACY_LABEL).await?;
            old.set_aside()?;
        }
        // Replace any previous registration first: bootstrap fails outright when the label is already loaded.
        unload(options, LABEL).await?;
        let boot = bootstrap(options, plist).await?;
        if boot.code == BOOTSTRAP_EIO {
            // The first line is the error; launchctl's hint under it is not a way out. Say what is.
            let first = boot.stderr.trim().split('\n').next().filter(|s| !s.is_empty());
            let first = first.unwrap_or("launchctl bootstrap exited 5 (EIO)");
            return Err(Error::new(format!(
                "{first} (tried {} times). launchd may still be removing the previous service; once `teamrouter \
                 service status` reads \"not loaded\", run `teamrouter service install` again",
                BOOTSTRAP_RETRY_PAUSES_MS.len() + 1
            )));
        }
        if boot.code != 0 {
            return Err(Error::new(said(&boot.stderr, format!("launchctl bootstrap exited {}", boot.code))));
        }
        Ok(())
    };
    if let Err(err) = load.await {
        let mut error = err.message.clone();
        if let Some(old) = old {
            let back = async {
                write_back(plist, before.as_deref())?;
                old.put_back()?;
                if was_loaded {
                    let boot = bootstrap(options, &old.file).await?;
                    if boot.code != 0 {
                        return Err(Error::new(said(&boot.stderr, format!("launchctl exited {}", boot.code))));
                    }
                }
                Ok(())
            };
            error = format!("{error} {}", restored(LEGACY_LABEL, back.await));
        }
        return Ok(ServiceResult::failed(error, Some(plist.into())));
    }
    log(&format!("[TeamRouter] Service installed: {plist}"));
    if let Some(old) = old {
        log(&format!("[TeamRouter] It replaces the service of the old name, kept as {}", old.aside()));
    }
    tell_what_was_kept(options, plist, &new.kept, &[]);
    let log_file = kept::agent_text(&new.text, "StandardOutPath");
    log(&format!("[TeamRouter] Logs: {}", log_file.as_deref().unwrap_or_default()));
    Ok(ServiceResult::done(plist.into(), log_file))
}

/// What systemd makes of a unit.
struct UnitState {
    enabled: bool,
    active: bool,
}

impl UnitState {
    fn of(options: &ServiceOptions, unit: &str) -> Result<Self> {
        let answer = |verb: &str| {
            options.call("systemctl", &["--user", verb, unit]).map(|result| result.stdout.trim().to_string())
        };
        let (enabled, active) = (answer("is-enabled")?, answer("is-active")?);
        // Without an answer it is taken to be what an installation makes it.
        Ok(Self {
            enabled: enabled.is_empty() || enabled.starts_with("enabled"),
            active: active.is_empty() || ["active", "activating", "reloading"].contains(&active.as_str()),
        })
    }

    /// The command that brings it about, for a unit that is stopped and disabled.
    fn restore(&self) -> Option<&'static [&'static str]> {
        match (self.enabled, self.active) {
            (true, true) => Some(&["enable", "--now"]),
            (true, false) => Some(&["enable"]),
            (false, true) => Some(&["start"]),
            (false, false) => None,
        }
    }
}

fn install_unit(options: &ServiceOptions, unit: &str, new: &Rendered, old: Option<&Old>) -> Result<ServiceResult> {
    let log = &options.log;
    let systemctl = |argv: &[&str]| options.call("systemctl", &[&["--user"], argv].concat());
    // A command that must succeed.
    let demand = |argv: &[&str], what: String| -> Result<()> {
        let done = systemctl(argv)?;
        if done.code == 0 {
            Ok(())
        } else {
            Err(Error::new(said(&done.stderr, format!("systemctl {what}exited {}", done.code))))
        }
    };
    let Some(old) = old else {
        write_unit(unit, &new.text)?;
        systemctl(&["daemon-reload"])?;
        // Restart, not `enable --now`: starting a unit that is already running does nothing, so a reinstall left the
        // old process on the old ExecStart while reporting success. `restart` starts a stopped unit too.
        let started = demand(&["enable", UNIT_NAME], String::new())
            .and_then(|()| demand(&["restart", UNIT_NAME], "restart ".into()));
        if let Err(err) = started {
            return Ok(ServiceResult::failed(err.message.clone(), Some(unit.into())));
        }
        log(&format!("[TeamRouter] Service installed: {unit}"));
        tell_what_was_kept(options, unit, &new.kept, &[]);
        return Ok(unit_installed(options, unit));
    };

    // What there was, for the case that the new one does not start.
    let before = read_definition(unit)?;
    let new_state = before.as_ref().map(|_| UnitState::of(options, UNIT_NAME)).transpose()?;
    let old_state = UnitState::of(options, LEGACY_UNIT_NAME)?;
    let mut copied = CopiedDropIns::default();
    // The old one is stopped and disabled before the new one is enabled: whenever this ends halfway, a login starts one of them at
    // most.
    let take_over = (|| {
        copied.copy(&drop_in_dir(&old.file), unit)?;
        write_unit(unit, &new.text)?;
        systemctl(&["daemon-reload"])?;
        demand(&["disable", "--now", LEGACY_UNIT_NAME], format!("disable {LEGACY_UNIT_NAME} "))?;
        old.set_aside()?;
        systemctl(&["daemon-reload"])?;
        demand(&["enable", UNIT_NAME], String::new())?;
        demand(&["restart", UNIT_NAME], "restart ".into())
    })();
    if let Err(err) = take_over {
        let back = (|| {
            systemctl(&["disable", "--now", UNIT_NAME])?;
            write_back(unit, before.as_deref())?;
            copied.undo();
            old.put_back()?;
            systemctl(&["daemon-reload"])?;
            for (name, state) in [(LEGACY_UNIT_NAME, Some(&old_state)), (UNIT_NAME, new_state.as_ref())] {
                if let Some(command) = state.and_then(UnitState::restore) {
                    demand(&[command, &[name]].concat(), format!("{} ", command.join(" ")))?;
                }
            }
            Ok(())
        })();
        let error = format!("{} {}", err.message, restored(LEGACY_UNIT_NAME, back));
        return Ok(ServiceResult::failed(error, Some(unit.into())));
    }
    log(&format!("[TeamRouter] Service installed: {unit}"));
    log(&format!("[TeamRouter] It replaces the service of the old name, kept as {}", old.aside()));
    if !copied.written.is_empty() {
        log(&format!("[TeamRouter] The settings in {} were copied to {}", drop_in_dir(&old.file), drop_in_dir(unit)));
    }
    tell_what_was_kept(options, unit, &new.kept, &copied.left);
    Ok(unit_installed(options, unit))
}

fn unit_installed(options: &ServiceOptions, unit: &str) -> ServiceResult {
    (options.log)(&format!("[TeamRouter] Logs: journalctl --user --unit {UNIT_NAME} --follow"));
    // Without lingering the unit dies with the last login session.
    (options.log)("[TeamRouter] To keep it running with no session open: loginctl enable-linger $USER");
    ServiceResult::done(unit.into(), None)
}

fn remove_if_present(file: &str) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(Error::fs("unlink", file, &err)),
        _ => Ok(()),
    }
}

/// Remove the service, and one of the old name.
pub fn uninstall_service(options: &ServiceOptions) -> Result<ServiceResult> {
    let Some(kind) = options.kind else {
        return Ok(ServiceResult::failed("No service integration for this platform", None));
    };
    let file = options.definition(false);
    if let Some(refusal) = refuse_deployment_owned(&file)? {
        return Ok(refusal);
    }
    let here = Path::new(&file).exists();
    let old = match Old::find(options)? {
        Ok(old) => old,
        // Somebody else's, and none of ours beside it.
        Err(refusal) if !here => return Ok(refusal),
        Err(_) => None,
    };
    let mut removed = Vec::new();
    // Without either, the service manager is still told to forget the name.
    if here || old.is_none() {
        removed.push((LABEL, UNIT_NAME, file));
    }
    removed.extend(old.map(|old| (LEGACY_LABEL, LEGACY_UNIT_NAME, old.file)));
    for (label, unit, file) in &removed {
        if kind == "launchd" {
            options.call("launchctl", &["bootout", &format!("{}/{label}", options.gui_domain())])?;
            remove_if_present(file)?;
        } else {
            options.call("systemctl", &["--user", "disable", "--now", unit])?;
            remove_if_present(file)?;
            options.call("systemctl", &["--user", "daemon-reload"])?;
        }
        (options.log)(&format!("[TeamRouter] Service removed: {file}"));
    }
    Ok(ServiceResult { ok: true, file: removed.into_iter().next().map(|(.., file)| file), ..ServiceResult::default() })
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
    /// It has the name up to 0.1.0, and there is none of the new name.
    pub legacy: bool,
}

pub fn service_status(options: &ServiceOptions) -> Result<ServiceStatus> {
    let Some(kind) = options.kind else {
        return Ok(ServiceStatus { detail: "unsupported platform".into(), ..ServiceStatus::default() });
    };
    let legacy = is_legacy(options);
    let file = options.definition(legacy);
    let installed = Path::new(&file).exists();
    if kind == "launchd" {
        let label = if legacy { LEGACY_LABEL } else { LABEL };
        let result = options.call("launchctl", &["print", &format!("{}/{label}", options.gui_domain())])?;
        let pid = launchd_pid(&result.stdout);
        let detail = if result.code == 0 { "loaded" } else { "not loaded" };
        let running = result.code == 0 && pid.is_some();
        return Ok(ServiceStatus { installed, running, pid, file: Some(file), detail: detail.into(), legacy });
    }
    let unit = if legacy { LEGACY_UNIT_NAME } else { UNIT_NAME };
    let result = options.call("systemctl", &["--user", "is-active", unit])?;
    let active = result.stdout.trim();
    let detail = if active.is_empty() { result.stderr.trim() } else { active };
    Ok(ServiceStatus {
        installed,
        running: active == "active",
        pid: None,
        file: Some(file),
        detail: detail.to_string(),
        legacy,
    })
}

/// Whether the service that is installed is one of the old name.
fn is_legacy(options: &ServiceOptions) -> bool {
    !Path::new(&options.definition(false)).exists() && Path::new(&options.definition(true)).exists()
}

/// Where the installed service logs to, for a message.
pub fn current_log_path() -> String {
    let options = ServiceOptions::current();
    let name = if options.kind.is_some() && is_legacy(&options) { brand::LEGACY_NAME } else { brand::NAME };
    log_path_of(&options.home, &options.platform, name)
}

/// The unit file contents, for `service print`: what `install` would write. `None` where there is no service manager.
pub fn render_service(options: &ServiceOptions) -> Result<Option<String>> {
    if options.kind.is_none() {
        return Ok(None);
    }
    Ok(Some(render_with(options, Old::find(options)?.ok().flatten().as_ref())?.text))
}

/// What is installed, to compare with what would be written now.
pub fn read_installed(options: &ServiceOptions) -> Option<String> {
    options.kind?;
    let file = options.definition(is_legacy(options));
    std::fs::read(file).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// `teamrouter service <install|uninstall|status|print>`.
pub async fn service_command(command_args: &Args) -> Result<i32> {
    let sub = command_args.rest().first().map_or("status", String::as_str);
    let mut options = ServiceOptions::current();
    let Some(kind) = options.kind else {
        console_error!("teamrouter service: no service integration for {}", options.platform);
        console_error!("Run the proxy yourself with: teamrouter server --headless");
        return Ok(1);
    };
    // A service does not inherit the shell's TEAMROUTER_CONFIG: carry an explicit path into the unit, or the
    // service would serve a different account list than the CLI does.
    options.config_path = brand::env_var("CONFIG").filter(|c| !c.is_empty());

    match sub {
        "install" => {
            let result = install_service(&options).await?;
            if !result.ok {
                console_error!("teamrouter service install failed: {}", result.error.unwrap_or_default());
                return Ok(1);
            }
        }
        "uninstall" => {
            let result = uninstall_service(&options)?;
            if !result.ok {
                console_error!("teamrouter service uninstall failed: {}", result.error.unwrap_or_default());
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
            let (name, unit) =
                if status.legacy { (brand::LEGACY_NAME, LEGACY_UNIT_NAME) } else { (brand::NAME, UNIT_NAME) };
            if kind == "launchd" {
                console_log!("Logs:      {}", log_path_of(&options.home, &options.platform, name));
            } else {
                console_log!("Logs:      journalctl --user --unit {unit}");
            }
            if status.legacy {
                console_log!(
                    "Note:      it has the name from before 0.2.0; `teamrouter service install` takes its place"
                );
            }
        }
        _ => {
            console_error!("Usage: teamrouter service <install|uninstall|status|print>");
            return Ok(1);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
