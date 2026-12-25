//! What `spawnSync` and `node:path` do for the modules of a deployment.

use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::error::{Result, errno_code};

/// What a finished command left behind.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    /// The deadline passed and only the direct child was killed.
    pub timed_out: bool,
}

/// The options of one call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunOptions {
    pub cwd: Option<String>,
    /// Milliseconds; `None` takes the runner's default, 0 is no limit.
    pub timeout_ms: Option<f64>,
    /// `stdio: 'inherit'`.
    pub inherit: bool,
    /// The whole environment of the child; `None` hands over this process's.
    pub env: Option<Vec<(String, String)>>,
    /// `killSignal: 'SIGKILL'` instead of SIGTERM.
    pub kill_hard: bool,
}

impl RunOptions {
    pub fn inherited() -> Self {
        Self { inherit: true, ..Self::default() }
    }

    pub fn timeout(ms: f64) -> Self {
        Self { timeout_ms: Some(ms), ..Self::default() }
    }
}

/// A command runner. `Err` is a runner that threw; a command that failed or could not start is a `RunResult`.
pub type Run = Rc<dyn Fn(&str, &[String], &RunOptions) -> Result<RunResult>>;

/// `argv` from string slices.
pub fn args(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|a| (*a).to_string()).collect()
}

/// A runner that waits `default_ms` for a piped command. One that writes to the operator's terminal has no limit of
/// its own: `journalctl --follow` and `npm install` end when they end, and Ctrl-C is there.
pub fn default_runner(default_ms: f64) -> Run {
    Rc::new(move |command, argv, options| {
        let limit = options.timeout_ms.unwrap_or(if options.inherit { 0.0 } else { default_ms });
        Ok(spawn_sync(command, argv, options, limit))
    })
}

/// How long the pipes of a killed or finished child may stay open: a grandchild can hold them.
const PIPE_GRACE: Duration = Duration::from_secs(2);

fn drain(pipe: Option<impl Read + Send + 'static>) -> Option<mpsc::Receiver<Vec<u8>>> {
    pipe.map(|mut pipe| {
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = [0; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if send.send(chunk.get(..n).unwrap_or_default().to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        receive
    })
}

fn collect(receiver: Option<mpsc::Receiver<Vec<u8>>>) -> String {
    let mut bytes = Vec::new();
    if let Some(receiver) = receiver {
        let deadline = Instant::now() + PIPE_GRACE;
        while let Ok(chunk) = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            bytes.extend_from_slice(&chunk);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Start a program that may have been written a moment ago. A process which another thread forked while the file was
/// open for writing holds that descriptor until its own exec, and until then this one is refused with ETXTBSY.
fn spawn_settled(command: &mut Command) -> io::Result<std::process::Child> {
    const TRIES: u32 = 10;
    for attempt in 0..TRIES {
        match command.spawn() {
            Err(err) if err.kind() == io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(1 << attempt));
            }
            done => return done,
        }
    }
    command.spawn()
}

/// `spawnSync(command, argv, { encoding: 'utf8', … })`.
pub fn spawn_sync(command: &str, argv: &[String], options: &RunOptions, limit_ms: f64) -> RunResult {
    let mut child = Command::new(command);
    child.args(argv).env_clear().envs(options.env.clone().unwrap_or_else(crate::env::all));
    if let Some(cwd) = &options.cwd {
        child.current_dir(cwd);
    }
    if super::running::children_are_shielded() {
        child.process_group(0);
    }
    if !options.inherit {
        child.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let failed = |err: &io::Error| RunResult {
        code: 1,
        stderr: format!("spawnSync {command} {}", errno_code(err)),
        ..RunResult::default()
    };
    let mut child = match spawn_settled(&mut child) {
        Ok(child) => child,
        Err(err) => return failed(&err),
    };
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = (limit_ms > 0.0).then(|| Instant::now() + crate::clock::duration(limit_ms));
    let mut timed_out = false;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(err) => return failed(&err),
        }
        if !timed_out && deadline.is_some_and(|d| Instant::now() >= d) {
            timed_out = true;
            if options.kill_hard {
                let _ = child.kill();
            } else if let Some(pid) = i32::try_from(child.id()).ok().and_then(rustix::process::Pid::from_raw) {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            }
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    };
    let mut result = RunResult {
        code: status.and_then(|s| s.code()).unwrap_or(1),
        stdout: collect(stdout),
        stderr: collect(stderr),
        timed_out,
    };
    if timed_out && result.stderr.is_empty() {
        result.stderr = format!("spawnSync {command} ETIMEDOUT");
    }
    result
}

/// The real user id.
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// `path.join(a, b)` for the clean paths used here.
pub fn join(base: &str, name: &str) -> String {
    Path::new(base).join(name).to_string_lossy().into_owned()
}

/// `path.dirname(p)`.
pub fn dirname(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| ".".into())
}

/// `path.basename(p)`.
pub fn basename(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `path.resolve(p)`: absolute, with `.` and `..` worked out by name, links left alone.
pub fn resolve(path: &str) -> String {
    let mut out = PathBuf::from("/");
    let full = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        std::env::current_dir().unwrap_or_else(|_| "/".into()).join(path)
    };
    for part in full.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out.to_string_lossy().into_owned()
}

/// Whether `child` is `parent` or somewhere under it.
pub fn is_at_or_below(parent: &str, child: &str) -> bool {
    Path::new(&resolve(child)).starts_with(resolve(parent))
}

/// Whether `child` is under `parent`, not `parent` itself.
pub fn is_below(parent: &str, child: &str) -> bool {
    is_at_or_below(parent, child) && resolve(parent) != resolve(child)
}

/// `accessSync(path, X_OK)` for a file.
pub fn is_executable(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The first executable called `command` in a `PATH` value.
pub fn find_executable(command: &str, path_env: &str) -> Option<String> {
    path_env
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| resolve(&join(d, command)))
        .find(|candidate| is_executable(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::TempDir;

    #[test]
    fn a_program_still_open_for_writing_is_started_once_it_is_closed() {
        let dir = TempDir::new();
        let path = dir.join("program");
        std::fs::copy("/bin/true", &path).unwrap();
        let run = || spawn_sync(path.to_str().unwrap(), &[], &RunOptions::default(), 60_000.0);
        let held = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        assert!(run().stderr.ends_with("ETXTBSY"), "it does not wait for ever");
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(held);
        });
        assert_eq!(run(), RunResult::default());
        closer.join().unwrap();
    }
}
