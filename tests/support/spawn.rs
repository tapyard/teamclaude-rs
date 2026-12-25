//! The real program as a child process, on a port that is verifiably its own (`test-helpers/spawn-server.js`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use super::raw;
use super::{TempDir, closed_port};

/// How many ports to try before giving up. Losing one race for a port is expected on a busy machine.
const MAX_ATTEMPTS: usize = 10;

/// The program under test.
pub fn program() -> PathBuf {
    match option_env!("CARGO_BIN_EXE_teamclaude") {
        Some(path) => path.into(),
        None => panic!("only tests under tests/ can run the program"),
    }
}

/// The program with a clean environment inside `dir`: nothing of the developer's HOME, proxies or settings.
pub fn command(dir: &TempDir) -> Command {
    let mut command = Command::new(program());
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("TEAMCLAUDE_CONFIG", dir.join("config.json"))
        .env("TEAMCLAUDE_DISABLE_AUTOUPDATE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// What a finished command printed.
pub struct Finished {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// Run a CLI command to its end.
pub async fn run(dir: &TempDir, args: &[&str]) -> Finished {
    let output = command(dir).args(args).output().await.expect("run the program");
    Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[derive(Default)]
pub struct SpawnOptions {
    pub env: Vec<(String, String)>,
    /// Further arguments after `server --headless`.
    pub args: Vec<String>,
}

/// A running server. Killed when dropped; `stop` ends it the orderly way.
pub struct ServerProcess {
    pub port: u16,
    pub pid: u32,
    pub dir: TempDir,
    pub config_path: PathBuf,
    child: Child,
    output: Rc<RefCell<String>>,
    readers: Vec<tokio::task::JoinHandle<()>>,
}

impl ServerProcess {
    /// Everything the server has printed so far, both streams.
    pub fn output(&self) -> String {
        self.output.borrow().clone()
    }

    pub fn signal(&self, name: &str) {
        let _ = std::process::Command::new("kill").arg(format!("-{name}")).arg(self.pid.to_string()).status();
    }

    /// Wait for the exit, and for the last of the output.
    pub async fn exited(&mut self) -> ExitStatus {
        let status = self.child.wait().await.expect("wait for the server");
        for reader in self.readers.drain(..) {
            let _ = reader.await;
        }
        status
    }

    /// SIGTERM, SIGKILL after five seconds, then wait.
    pub async fn stop(&mut self) -> ExitStatus {
        self.signal("TERM");
        match tokio::time::timeout(Duration::from_secs(5), self.exited()).await {
            Ok(status) => status,
            Err(_) => {
                let _ = self.child.start_kill();
                self.exited().await
            }
        }
    }
}

/// `/teamclaude/status` of a server on `port`, when something answers 200 there.
async fn status(port: u16) -> Option<Value> {
    if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        return None;
    }
    let answer = tokio::time::timeout(Duration::from_secs(2), raw::send(port, "GET", "/teamclaude/status", &[], b""));
    let response = answer.await.ok().flatten()?;
    (response.status == 200).then(|| response.json())
}

/// Start `server --headless` with the config `build` gives for a candidate port (`proxy.port` is set here), in a
/// directory of its own. Ready means that status answers with the child's own pid: another server on the port
/// would answer with a different one. A child that lost its port to a neighbour is started again on a new one.
pub async fn spawn_server(build: impl Fn(u16) -> Value, options: SpawnOptions) -> ServerProcess {
    spawn_server_in(TempDir::new(), build, options).await
}

/// The same in a given directory, for a restart with the same state.
pub async fn spawn_server_in(dir: TempDir, build: impl Fn(u16) -> Value, options: SpawnOptions) -> ServerProcess {
    let mut failures = String::new();
    let config_path = dir.join("config.json");
    for _ in 0..MAX_ATTEMPTS {
        let port = closed_port().await;
        let mut config = build(port);
        if !config["proxy"].is_object() {
            config["proxy"] = json!({});
        }
        config["proxy"]["port"] = json!(port);
        dir.write("config.json", teamclaude::js::stringify(&config));

        let mut child = command(&dir)
            .args(["server", "--headless"])
            .args(&options.args)
            .envs(options.env.iter().map(|(k, v)| (k, v)))
            .spawn()
            .expect("start the program");
        let pid = child.id().expect("a running child");
        let output: Rc<RefCell<String>> = Rc::default();
        let readers = vec![
            collect(child.stdout.take().expect("piped stdout"), output.clone()),
            collect(child.stderr.take().expect("piped stderr"), output.clone()),
        ];
        let exited = loop {
            if let Some(status) = status(port).await
                && status["server"]["pid"] == json!(pid)
            {
                return ServerProcess { port, pid, dir, config_path, child, output, readers };
            }
            if let Some(exited) = child.try_wait().expect("poll the server") {
                break exited;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        for reader in readers {
            let _ = reader.await;
        }
        let report = format!("port {port}: exited with {exited}\n{}", output.borrow());
        assert!(report.contains("already in use"), "the server exited before answering status\n{report}");
        failures.push_str(&report);
    }
    panic!("the server lost the race for a port {MAX_ATTEMPTS} times\n{failures}");
}

fn collect(
    mut pipe: impl tokio::io::AsyncRead + Unpin + 'static,
    into: Rc<RefCell<String>>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        let mut buf = [0; 4096];
        while let Ok(n) = pipe.read(&mut buf).await {
            if n == 0 {
                break;
            }
            into.borrow_mut().push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    })
}
