//! What the tests of the commands share: the program run on a config of its own, with a stdin and more environment,
//! the staged race with a "server" that saves the config meanwhile, and a SOCKS5 mock.
//!
//! The race is staged, not timed (`test-helpers/config-race.js`): every config write takes `<config>.lock` first and a
//! command's opening read takes no lock. A FIFO stands where the lock would, so the program's first look at it blocks
//! until the test opens the other end; right then the file the "server" saved is renamed over the config, and the
//! FIFO removed.
#![allow(dead_code, reason = "every test binary uses its own part of this")]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failure here is a failed test")]

use std::cell::RefCell;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};

use crate::support::TempDir;
use crate::support::spawn::{self, Finished};

/// A directory holding this config.
pub fn config_dir(config: &Value) -> TempDir {
    let dir = TempDir::new();
    write_config(&dir, config);
    dir
}

pub fn write_config(dir: &TempDir, config: &Value) {
    dir.write("config.json", teamrouter::js::stringify(config));
}

pub fn config_text(dir: &TempDir) -> String {
    dir.read("config.json")
}

pub fn read_config(dir: &TempDir) -> Value {
    teamrouter::js::parse(&config_text(dir)).expect("a config of valid JSON")
}

/// What the program finds on stdin.
pub enum Input<'a> {
    None,
    Text(&'a str),
    /// Left open until the program ends.
    Open,
}

/// Run a command with more environment and a stdin.
pub async fn run_with(dir: &TempDir, args: &[&str], env: &[(&str, &str)], input: Input<'_>) -> Finished {
    let mut command = spawn::command(dir);
    command.args(args).envs(env.iter().copied()).current_dir(dir.path());
    // Local dates are compared with what this process reads them as.
    if let Some(zone) = std::env::var_os("TZ") {
        command.env("TZ", zone);
    }
    if !matches!(input, Input::None) {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().expect("start the program");
    let mut stdin = child.stdin.take();
    if let Input::Text(text) = input
        && let Some(mut pipe) = stdin.take()
    {
        // A program that stops reading early (the byte cap) closes the pipe under the write.
        let _ = pipe.write_all(text.as_bytes()).await;
    }
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("the program did not exit")
        .expect("wait for the program");
    drop(stdin);
    Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub async fn run(dir: &TempDir, args: &[&str]) -> Finished {
    run_with(dir, args, &[], Input::None).await
}

pub fn code(finished: &Finished) -> i32 {
    finished.status.code().unwrap_or(-1)
}

/// Run a command while a "server" waits to save `server_save` over the config. Returns whether the save landed, which
/// is whether the command came to take the config lock.
pub async fn run_across_race(dir: &TempDir, server_save: &str, args: &[&str]) -> (Finished, bool) {
    let config = dir.join("config.json");
    let staged = dir.write("server-save.json", server_save);
    let lock = dir.join("config.json.lock");
    let made = std::process::Command::new("mkfifo").arg(&lock).status().expect("run mkfifo");
    assert!(made.success(), "mkfifo");

    let command = run(dir, args);
    tokio::pin!(command);
    let mut raced = false;
    let finished = loop {
        tokio::select! {
            finished = &mut command => break finished,
            () = tokio::time::sleep(Duration::from_millis(5)), if !raced => {
                // Opens only once the program is opening the other end, to read what it takes for a lock.
                if let Ok(writer) = rustix::fs::open(&lock, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
                    std::fs::rename(&staged, &config).expect("the server's save");
                    std::fs::remove_file(&lock).expect("remove the FIFO");
                    drop(writer);
                    raced = true;
                }
            }
        }
    };
    if !raced {
        std::fs::remove_file(&lock).expect("remove the FIFO");
    }
    (finished, raced)
}

/// A SOCKS5 proxy without authentication which notes every CONNECT target; with `refuse` it answers "connection
/// refused", so that a request for a real host is witnessed without leaving the machine.
pub struct Socks5 {
    pub port: u16,
    connects: Rc<RefCell<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Socks5 {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Socks5 {
    pub async fn start(refuse: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback port");
        let port = listener.local_addr().expect("a bound address").port();
        let connects: Rc<RefCell<Vec<String>>> = Rc::default();
        let log = connects.clone();
        let task = tokio::task::spawn_local(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.spawn_local(serve_socks(stream, log.clone(), refuse));
            }
        });
        Self { port, connects, task }
    }

    pub fn connects(&self) -> Vec<String> {
        self.connects.borrow().clone()
    }
}

async fn serve_socks(mut client: TcpStream, log: Rc<RefCell<Vec<String>>>, refuse: bool) -> Option<()> {
    let mut greeting = [0; 2];
    client.read_exact(&mut greeting).await.ok()?;
    let mut methods = vec![0; usize::from(greeting[1])];
    client.read_exact(&mut methods).await.ok()?;
    // Credentials, when offered, are not asked for.
    client.write_all(&[5, 0]).await.ok()?;
    let mut head = [0; 4];
    client.read_exact(&mut head).await.ok()?;
    let host = if head[3] == 3 {
        let mut name = vec![0; usize::from(client.read_u8().await.ok()?)];
        client.read_exact(&mut name).await.ok()?;
        String::from_utf8_lossy(&name).into_owned()
    } else {
        let mut address = [0; 4];
        client.read_exact(&mut address).await.ok()?;
        address.map(|b| b.to_string()).join(".")
    };
    let port = client.read_u16().await.ok()?;
    log.borrow_mut().push(format!("{host}:{port}"));
    if refuse {
        client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
        return None;
    }
    let mut target = TcpStream::connect((host.as_str(), port)).await.ok()?;
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
    copy_bidirectional(&mut client, &mut target).await.ok().map(|_| ())
}

/// An API-key account.
pub fn api_key(name: &str, key: &str) -> Value {
    json!({"name": name, "type": "apikey", "apiKey": key})
}
