//! The `teamclaude` command of a deployment (`src/deploy/launcher.js`), and the script its unit starts.
//!
//! Both start the binary of the selected release when it has one and Node otherwise. The Node program that was
//! installed from npm is still replaced and restored the sample's way: the operator migrates from it once.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::rc::Rc;

use serde_json::{Value, json};

use super::layout::Layout;
use super::process::{Run, RunOptions, RunResult, args, dirname, find_executable, is_executable, join};
use crate::error::{Error, Result};
use crate::updater::PKG_NAME;
use crate::{env, js};

pub const LAUNCHER_OWNER: &str = "teamclaude-git-deploy-v1";

/// A release's prebuilt binary, relative to the release.
pub const RELEASE_BINARY: &str = "bin/teamclaude";
/// A release's Node entry point.
pub const NODE_ENTRY: &str = "src/index.js";
/// The script of a unit or LaunchAgent, in `bin` of the deployment root.
pub const RUN_SCRIPT: &str = "teamclaude-run";

/// Written where no Node is installed: the metadata must name one, for the Node version to accept it after a
/// rollback, and a deployment of binaries never runs it.
const ABSENT_NODE: &str = "/usr/bin/node";

fn command_succeeded(result: &RunResult) -> bool {
    result.code == 0
}

fn command_error(command: &str, argv: &[String], result: &RunResult) -> Error {
    let detail = result.stderr.trim();
    let tail = if detail.is_empty() { String::new() } else { format!(": {detail}") };
    Error::new(format!("{command} {} failed with exit code {}{tail}", argv.join(" "), result.code))
}

/// `spawnSync` with no deadline of its own.
pub fn default_run() -> Run {
    super::process::default_runner(0.0)
}

/// What a deployment needs from the machine it is installed on.
#[derive(Clone, Debug, PartialEq)]
pub struct Bootstrap {
    pub node_path: String,
    pub npm_path: String,
    pub invoked_command_path: Option<String>,
    /// `global` when the npm package is installed globally, else `binary`.
    pub install_kind: String,
    pub package_version: Option<String>,
    /// Why no Node release could be started here; `None` when one can.
    pub node_error: Option<String>,
}

#[allow(clippy::type_complexity, reason = "each field is one function the sample lets a caller inject")]
pub struct Discover {
    /// The Node an earlier deployment used, the sample's `process.execPath`.
    pub exec_path: Option<String>,
    /// `None` asks the executable.
    pub node_version: Option<String>,
    pub path_env: String,
    pub find_executable: Rc<dyn Fn(&str, &str) -> Option<String>>,
    pub realpath: Rc<dyn Fn(&str) -> Option<String>>,
    pub is_executable: Rc<dyn Fn(&str) -> bool>,
    pub install_kind: Option<String>,
    /// From npm's global root to the install kind.
    pub classify_install: Rc<dyn Fn(Option<&str>) -> String>,
    pub run: Run,
    pub package_version: Option<String>,
    pub invoked_command_path: Option<String>,
    /// Fail instead of recording `node_error`.
    pub require_node: bool,
}

impl Default for Discover {
    fn default() -> Self {
        Self {
            exec_path: None,
            node_version: None,
            path_env: env::var("PATH").unwrap_or_default(),
            find_executable: Rc::new(find_executable),
            realpath: Rc::new(|p| std::fs::canonicalize(p).ok().map(|p| p.to_string_lossy().into_owned())),
            is_executable: Rc::new(is_executable),
            install_kind: None,
            classify_install: Rc::new(|root| {
                let installed = root.is_some_and(|r| package_manifest(r).is_file());
                if installed { "global".into() } else { "binary".into() }
            }),
            run: default_run(),
            package_version: None,
            invoked_command_path: std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
            require_node: false,
        }
    }
}

fn package_manifest(global_root: &str) -> std::path::PathBuf {
    std::path::Path::new(global_root).join(PKG_NAME).join("package.json")
}

fn node_too_old(version: &str) -> bool {
    let major = js::parse_int(version.split('.').next().unwrap_or_default(), 10);
    !major.is_finite() || major < 20.0
}

pub fn discover_bootstrap(options: Discover) -> Result<Bootstrap> {
    let Discover { exec_path, node_version, path_env, require_node, run, .. } = &options;
    let mut node_error = None;
    let too_old = |version: &str| format!("teamclaude deploy requires Node.js 20 or newer; found {version}");
    if let Some(version) = node_version
        && node_too_old(version)
    {
        node_error = Some(too_old(version));
    }
    let path_node = (options.find_executable)("node", path_env);
    let mut node_path = exec_path.clone().filter(|p| (options.is_executable)(p)).or_else(|| path_node.clone());
    if let (Some(exec), Some(found)) = (exec_path, &path_node) {
        let same = (options.realpath)(found).zip((options.realpath)(exec)).is_some_and(|(a, b)| a == b);
        if same {
            node_path = Some(found.clone());
        }
    }
    let node_path = node_path.filter(|p| std::path::Path::new(p).is_absolute() && (options.is_executable)(p));
    match &node_path {
        None => {
            let missing = exec_path.clone().unwrap_or_else(|| "none on PATH".into());
            node_error.get_or_insert(format!(
                "teamclaude deploy requires Node.js 20 or newer; no executable Node: {missing}"
            ));
        }
        Some(node) if node_version.is_none() => {
            let answer = run(node, &args(&["--version"]), &RunOptions::timeout(10_000.0))?;
            let version = answer.stdout.trim().trim_start_matches('v').to_string();
            if command_succeeded(&answer) && node_too_old(&version) {
                node_error.get_or_insert(too_old(&version));
            }
        }
        Some(_) => {}
    }
    if *require_node && let Some(reason) = &node_error {
        return Err(Error::new(reason.clone()));
    }

    let adjacent = node_path.as_deref().map(|n| join(&dirname(n), "npm"));
    let npm_path = adjacent
        .filter(|p| (options.is_executable)(p))
        .or_else(|| (options.find_executable)("npm", path_env))
        .filter(|p| std::path::Path::new(p).is_absolute() && (options.is_executable)(p));
    if *require_node && npm_path.is_none() {
        return Err(Error::new("Could not find an executable npm on PATH"));
    }

    let mut global_root = None;
    if let (Some(node), Some(npm), true) = (&node_path, &npm_path, options.install_kind.is_none()) {
        let answer = run(node, &args(&[npm, "root", "--global"]), &RunOptions::default())?;
        let root = answer.stdout.trim();
        if command_succeeded(&answer) && std::path::Path::new(root).is_absolute() {
            global_root = Some(root.to_string());
        }
    }
    let install_kind =
        options.install_kind.clone().unwrap_or_else(|| (options.classify_install)(global_root.as_deref()));
    let package_version = options.package_version.clone().or_else(|| {
        let root = global_root.filter(|_| install_kind == "global")?;
        crate::updater::package_version(&std::path::Path::new(&root).join(PKG_NAME))
    });

    let node_path = node_path.unwrap_or_else(|| ABSENT_NODE.into());
    let npm_path = npm_path.unwrap_or_else(|| join(&dirname(&node_path), "npm"));
    Ok(Bootstrap {
        node_path,
        npm_path,
        invoked_command_path: options.invoked_command_path,
        install_kind,
        package_version,
        node_error,
    })
}

fn is_version_owned_directory(directory: &str) -> bool {
    let normalized = directory.replace('\\', "/");
    ["/.nvm/versions/node/", "/.asdf/installs/nodejs/", "/.volta/tools/image/node/", "/Cellar/node/"]
        .iter()
        .any(|fragment| normalized.contains(fragment))
}

#[derive(Clone, Debug, PartialEq)]
pub struct LauncherChoice {
    pub path: String,
    pub path_instruction: Option<String>,
}

pub fn choose_launcher_path(layout: &Layout, path_env: &str, access: impl Fn(&str) -> bool) -> LauncherChoice {
    if layout.platform == "linux" {
        let path = layout.default_launcher.clone().unwrap_or_else(|| "/usr/local/bin/teamclaude".into());
        return LauncherChoice { path, path_instruction: None };
    }
    let stable = ["/usr/local/bin".to_string(), "/opt/homebrew/bin".to_string(), join(&layout.home, ".local/bin")];
    for directory in path_env.split(':').filter(|d| !d.is_empty()) {
        if stable.iter().any(|s| s == directory) && !is_version_owned_directory(directory) && access(directory) {
            return LauncherChoice { path: join(directory, "teamclaude"), path_instruction: None };
        }
    }
    let bin_dir = &layout.bin_dir;
    let home_relative = bin_dir
        .strip_prefix(&format!("{}/", layout.home))
        .map_or_else(|| bin_dir.clone(), |rest| format!("$HOME/{rest}"));
    LauncherChoice {
        path: join(bin_dir, "teamclaude"),
        path_instruction: Some(format!("path=(\"{home_relative}\" $path)\nexport PATH")),
    }
}

/// `accessSync(directory, W_OK | X_OK)`.
pub fn is_writable_directory(directory: &str) -> bool {
    rustix::fs::access(directory, rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK).is_ok()
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// The `teamclaude` command: the release's binary when there is one, else the sample's Node line.
pub fn render_launcher(node_path: &str, entry_path: &str, binary_path: Option<&str>) -> String {
    let binary = binary_path.map_or_else(String::new, |path| {
        let path = shell_quote(path);
        format!("if [ -x {path} ]; then exec {path} \"$@\"; fi\n")
    });
    format!(
        "#!/bin/sh\n# TeamClaude-Owner: {LAUNCHER_OWNER}\n{binary}exec {} {} \"$@\"\n",
        shell_quote(node_path),
        shell_quote(entry_path)
    )
}

/// What the unit starts, as `teamclaude-run <node> <entry> [args…]`. `exec` keeps the pid systemd watches.
pub fn render_run_script(layout: &Layout) -> String {
    let binary = shell_quote(&join(&layout.current, RELEASE_BINARY));
    format!(
        "#!/bin/sh\n# TeamClaude-Owner: {LAUNCHER_OWNER}\n\
         # Starts the selected release: its own binary when it has one, else Node.\n\
         node=$1\nentry=$2\nshift 2\n\
         if [ -x {binary} ]; then exec {binary} \"$@\"; fi\n\
         exec \"$node\" \"$entry\" \"$@\"\n"
    )
}

pub fn run_script_path(layout: &Layout) -> String {
    join(&layout.bin_dir, RUN_SCRIPT)
}

fn write_new(path: &str, contents: &str) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(path)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .map_err(|err| Error::fs("open", path, &err))
}

fn make_directory(path: &str) -> Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o755).create(path).map_err(|err| Error::fs("mkdir", path, &err))
}

fn chmod(path: &str, mode: u32) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|err| Error::fs("chmod", path, &err))
}

/// Write the run script, replacing an older one whole.
pub fn write_run_script(layout: &Layout) -> Result<()> {
    make_directory(&layout.bin_dir)?;
    let path = run_script_path(layout);
    let temporary = format!("{path}.next-{}-{}", std::process::id(), crate::crypto::random_uuid());
    let written = write_new(&temporary, &render_run_script(layout))
        .and_then(|()| chmod(&temporary, 0o755))
        .and_then(|()| std::fs::rename(&temporary, &path).map_err(|err| Error::fs("rename", &temporary, &err)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// What stood where the `teamclaude` command goes, kept in memory until an install is final.
#[derive(PartialEq)]
pub enum SavedLauncher {
    Absent,
    Link(std::path::PathBuf),
    File { contents: Vec<u8>, mode: u32 },
}

impl SavedLauncher {
    pub fn take(path: &str) -> Result<Self> {
        let stat = match std::fs::symlink_metadata(path) {
            Ok(stat) => stat,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Absent),
            Err(err) => return Err(Error::fs("lstat", path, &err)),
        };
        if stat.is_symlink() {
            return std::fs::read_link(path).map(Self::Link).map_err(|err| Error::fs("readlink", path, &err));
        }
        let contents = std::fs::read(path).map_err(|err| Error::fs("open", path, &err))?;
        Ok(Self::File { contents, mode: stat.mode() & 0o7777 })
    }

    pub fn put_back(&self, path: &str) -> Result<()> {
        // The install may have failed over this very path, which then cannot be written to and need not be.
        if Self::take(path).is_ok_and(|there| there == *self) {
            return Ok(());
        }
        let temporary = format!("{path}.next-{}-{}", std::process::id(), crate::crypto::random_uuid());
        let made = match self {
            Self::Absent => {
                return match std::fs::remove_file(path) {
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(Error::fs("unlink", path, &err)),
                    _ => Ok(()),
                };
            }
            Self::Link(target) => std::os::unix::fs::symlink(target, &temporary),
            Self::File { contents, mode } => std::fs::write(&temporary, contents)
                .and_then(|()| std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(*mode))),
        };
        let placed =
            made.and_then(|()| std::fs::rename(&temporary, path)).map_err(|err| Error::fs("rename", &temporary, &err));
        if placed.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        placed
    }
}

/// A step of the handoff, reported to the tests.
#[derive(Clone, Debug, PartialEq)]
pub enum HandoffEvent {
    Write(String),
    Chmod(String, u32),
    Run(String, Vec<String>),
    Rename(String, String),
}

#[allow(clippy::type_complexity, reason = "each field is one function the sample lets a caller inject")]
pub struct Handoff {
    pub bootstrap: Bootstrap,
    pub launcher_path: String,
    pub entry_path: String,
    pub binary_path: Option<String>,
    pub run: Run,
    pub rename: Rc<dyn Fn(&str, &str) -> std::io::Result<()>>,
    pub nonce: String,
    pub pid: u32,
    pub on_event: Rc<dyn Fn(HandoffEvent)>,
}

impl Handoff {
    pub fn new(bootstrap: Bootstrap, launcher_path: impl Into<String>, entry_path: impl Into<String>) -> Self {
        Self {
            bootstrap,
            launcher_path: launcher_path.into(),
            entry_path: entry_path.into(),
            binary_path: None,
            run: default_run(),
            rename: Rc::new(|from, to| std::fs::rename(from, to)),
            nonce: crate::crypto::random_uuid(),
            pid: std::process::id(),
            on_event: Rc::new(|_| {}),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HandoffOutcome {
    pub launcher_path: String,
    pub npm_cleanup_pending: bool,
    /// `{ packageName, version, npmPath }`.
    pub npm_restore: Value,
    pub warning: Option<String>,
}

pub fn handoff_launcher(options: Handoff) -> Result<HandoffOutcome> {
    let Handoff { bootstrap, launcher_path, entry_path, binary_path, run, rename, nonce, pid, on_event } = options;
    let global = bootstrap.install_kind == "global";
    if global && bootstrap.package_version.as_deref().is_none_or(str::is_empty) {
        return Err(Error::new("Cannot hand off a global npm installation without its exact npm package version"));
    }
    let staged = format!("{launcher_path}.next-{pid}-{nonce}");
    make_directory(&dirname(&launcher_path))?;
    write_new(&staged, &render_launcher(&bootstrap.node_path, &entry_path, binary_path.as_deref()))?;
    on_event(HandoffEvent::Write(staged.clone()));
    chmod(&staged, 0o755)?;
    on_event(HandoffEvent::Chmod(staged.clone(), 0o755));

    let version = args(&["version"]);
    let smoke = run(&staged, &version, &RunOptions::default())?;
    if !command_succeeded(&smoke) {
        let _ = std::fs::remove_file(&staged);
        return Err(command_error(&staged, &version, &smoke));
    }

    let npm_restore = json!({
        "packageName": PKG_NAME,
        "version": if global { json!(bootstrap.package_version) } else { Value::Null },
        "npmPath": bootstrap.npm_path,
    });
    let mut npm_cleanup_pending = false;
    let mut warning = None;
    if global {
        let uninstall = args(&[&bootstrap.npm_path, "uninstall", "-g", PKG_NAME]);
        if !command_succeeded(&run(&bootstrap.node_path, &uninstall, &RunOptions::default())?) {
            npm_cleanup_pending = true;
            warning = Some(format!("Global npm cleanup is still pending. Run: npm uninstall -g {PKG_NAME}"));
        }
    }

    rename(&staged, &launcher_path).map_err(|err| {
        let cause = match err.raw_os_error() {
            Some(_) => Error::fs("rename", &staged, &err),
            None => Error::new(err.to_string()),
        };
        Error::new(format!(
            "Could not publish launcher; staged launcher remains available at {staged}: {}",
            cause.message
        ))
        .with_cause(cause)
    })?;
    on_event(HandoffEvent::Rename(staged.clone(), launcher_path.clone()));
    let verification = run(&launcher_path, &version, &RunOptions::default())?;
    if !command_succeeded(&verification) {
        return Err(command_error(&launcher_path, &version, &verification));
    }
    Ok(HandoffOutcome { launcher_path, npm_cleanup_pending, npm_restore, warning })
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedNpm {
    pub package_spec: String,
    pub node_path: String,
    pub npm_path: String,
    pub command_path: String,
}

#[allow(clippy::type_complexity, reason = "each field is one function the sample lets a caller inject")]
pub struct RestoreLookup {
    pub npm_restore: Value,
    pub node_path: String,
    pub run: Run,
    pub exists: Rc<dyn Fn(&str) -> bool>,
    pub path_env: String,
    pub find_executable: Rc<dyn Fn(&str, &str) -> Option<String>>,
}

impl RestoreLookup {
    pub fn new(npm_restore: Value, node_path: impl Into<String>, run: Run) -> Self {
        Self {
            npm_restore,
            node_path: node_path.into(),
            run,
            exists: Rc::new(|p| std::path::Path::new(p).exists()),
            path_env: env::var("PATH").unwrap_or_default(),
            find_executable: Rc::new(find_executable),
        }
    }
}

pub fn resolve_npm_restore(lookup: RestoreLookup) -> Result<ResolvedNpm> {
    let RestoreLookup { npm_restore, node_path, run, exists, path_env, find_executable } = lookup;
    if npm_restore["packageName"].as_str() != Some(PKG_NAME) {
        return Err(Error::new("Invalid npm restoration metadata"));
    }
    let mut npm_path = npm_restore["npmPath"].as_str().unwrap_or_default().to_string();
    if !exists(&npm_path) {
        let adjacent = join(&dirname(&node_path), "npm");
        if exists(&adjacent) {
            npm_path = adjacent;
        } else {
            npm_path = find_executable("npm", &path_env)
                .filter(|p| exists(p))
                .ok_or_else(|| Error::new("Could not find npm to restore the global TeamClaude package"))?;
        }
    }
    let version = npm_restore["version"].as_str().unwrap_or("latest");
    let package_spec = format!("{PKG_NAME}@{version}");
    let argv = args(&[&npm_path, "prefix", "--global"]);
    let prefix_result = run(&node_path, &argv, &RunOptions::default())?;
    if !command_succeeded(&prefix_result) {
        return Err(command_error(&npm_path, &args(&["prefix", "--global"]), &prefix_result));
    }
    let prefix = prefix_result.stdout.trim();
    if !std::path::Path::new(prefix).is_absolute() {
        let shown = if prefix.is_empty() { "(empty)" } else { prefix };
        return Err(Error::new(format!("npm returned an invalid global prefix: {shown}")));
    }
    let command_path = join(prefix, "bin/teamclaude");
    Ok(ResolvedNpm { package_spec, node_path, npm_path, command_path })
}

pub fn restore_global_npm(resolved: &ResolvedNpm, run: &Run) -> Result<()> {
    let install = args(&["install", "--global", &resolved.package_spec]);
    let mut argv = vec![resolved.npm_path.clone()];
    argv.extend(install.iter().cloned());
    let installed = run(&resolved.node_path, &argv, &RunOptions::inherited())?;
    if !command_succeeded(&installed) {
        return Err(command_error(&resolved.npm_path, &install, &installed));
    }
    let version = args(&[&resolved.command_path, "version"]);
    let verified = run(&resolved.node_path, &version, &RunOptions::default())?;
    if !command_succeeded(&verified) {
        return Err(command_error(&resolved.command_path, &args(&["version"]), &verified));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Removal {
    pub removed: bool,
    pub preserved: bool,
}

pub type ReadFile = Rc<dyn Fn(&str) -> std::io::Result<String>>;

/// `readFile(path, 'utf8')`.
pub fn read_lossy(path: &str) -> std::io::Result<String> {
    std::fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

pub fn remove_owned_launcher(launcher_path: &str, read_file: &ReadFile) -> Result<Removal> {
    let preserved = Removal { removed: false, preserved: true };
    let before = match std::fs::symlink_metadata(launcher_path) {
        Ok(before) => before,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Removal { removed: false, preserved: false });
        }
        Err(err) => return Err(Error::fs("lstat", launcher_path, &err)),
    };
    if !before.is_file() {
        return Ok(preserved);
    }
    let read = || read_file(launcher_path).map_err(|err| Error::fs("open", launcher_path, &err));
    let marker = format!("TeamClaude-Owner: {LAUNCHER_OWNER}");
    let first = read()?;
    if !first.contains(&marker) {
        return Ok(preserved);
    }
    let second = read()?;
    let after = std::fs::symlink_metadata(launcher_path).map_err(|err| Error::fs("lstat", launcher_path, &err))?;
    let same = before.dev() == after.dev() && before.ino() == after.ino() && before.mode() == after.mode();
    if !same || second != first {
        return Ok(preserved);
    }
    std::fs::remove_file(launcher_path).map_err(|err| Error::fs("unlink", launcher_path, &err))?;
    Ok(Removal { removed: true, preserved: false })
}

/// The binary of a release, whether it has one or not.
pub fn release_binary(release: &str) -> String {
    join(release, RELEASE_BINARY)
}
