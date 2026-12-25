//! The server on a terminal of its own: the TUI takes the console over and gives the terminal back.

use std::io::Write;
use std::os::fd::OwnedFd;
use std::process::Stdio;

use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcgetattr, tcsetwinsize};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::Child;

use super::api_key;
use super::support::{TempDir, closed_port, post, spawn, within};

struct Screen {
    dir: TempDir,
    child: Child,
    port: u16,
    terminal: std::fs::File,
    /// Held, so that the settings of the terminal can be read after the end.
    side: OwnedFd,
    reader: tokio::fs::File,
    shown: String,
}

impl Screen {
    async fn start(config: serde_json::Value) -> Self {
        Self::start_with(config, &[]).await
    }

    async fn start_with(config: serde_json::Value, env: &[(&str, &str)]) -> Self {
        let port = closed_port().await;
        let mut config = config;
        if config["upstreamProxy"].is_null() {
            config["upstreamProxy"] = json!(false);
        }
        config["proxy"] = json!({"apiKey": "tc-test", "port": port});
        let dir = TempDir::new();
        dir.write("config.json", config.to_string());
        let terminal = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&terminal).unwrap();
        unlockpt(&terminal).unwrap();
        tcsetwinsize(&terminal, Winsize { ws_row: 30, ws_col: 160, ws_xpixel: 0, ws_ypixel: 0 }).unwrap();
        let name = ptsname(&terminal, Vec::new()).unwrap().into_string().unwrap();
        let side = std::fs::OpenOptions::new().read(true).write(true).open(name).unwrap();
        let end = || Stdio::from(side.try_clone().unwrap());
        let child = spawn::command(&dir)
            .args(["server", "--activity-log", &dir.join("activity.log").to_string_lossy()])
            .env("TERM", "xterm-256color")
            // No browser is opened.
            .env("TEAMCLAUDE_REMOTE", "1")
            .envs(env.iter().copied())
            .stdin(end())
            .stdout(end())
            .stderr(end())
            .spawn()
            .unwrap();
        let terminal = std::fs::File::from(terminal);
        let reader = tokio::fs::File::from_std(terminal.try_clone().unwrap());
        Self { dir, child, port, terminal, side: side.into(), reader, shown: String::new() }
    }

    /// Read the screen until `text` was drawn on it.
    async fn shows(&mut self, text: &str) {
        let read = async {
            let mut buf = [0; 65536];
            while !self.shown.contains(text) {
                let n = self.reader.read(&mut buf).await.unwrap();
                self.shown.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(20), read).await.is_err() {
            panic!("never shown: {text:?}; last on the screen: {:?}", self.shown.split("\x1b[H").last());
        }
    }

    fn press(&mut self, key: &str) {
        self.terminal.write_all(key.as_bytes()).unwrap();
    }
}

const ALTERNATE_SCREEN: &str = "\x1b[?1049h";
const NORMAL_SCREEN: &str = "\x1b[?1049l";

#[tokio::test(flavor = "local")]
async fn the_screen_replays_what_start_up_said_and_gives_the_terminal_back() {
    let mut account = api_key("work", "k1");
    account["models"] = json!(["x"]);
    let mut screen = Screen::start(json!({"upstream": "http://127.0.0.1:9", "accounts": [account]})).await;
    screen.shows("with 1 account(s)").await;
    let raw = tcgetattr(&screen.side).unwrap();
    assert!(!raw.local_modes.contains(rustix::termios::LocalModes::ICANON));
    let before = screen.shown.split(ALTERNATE_SCREEN).next().unwrap().to_string();
    // The title and nothing else: the rest would be painted over.
    assert_eq!(before, "\x1b[22;2t\x1b]0;teamclaude 1/1 work\x07");
    let log = screen.dir.read("activity.log");
    let said: Vec<&str> = log.lines().map(|l| l.get(10..).unwrap()).collect();
    assert!(said[0].starts_with("Deprecated: account \"work\" uses \"models\""), "{log}");
    assert!(said[1].starts_with("Starting on account \"work\""), "{log}");
    assert_eq!(said[2], format!("Listening on port {} with 1 account(s)", screen.port));

    // What a request makes the server say goes to the screen as well.
    post(screen.port, "/teamclaude/switch", &[], &json!({"account": "work"})).await;
    screen.shows("Switched to account \"work\" (manual)").await;

    screen.press("q");
    screen.shows("\x1b[23;2t").await;
    assert!(screen.shown.contains(NORMAL_SCREEN));
    assert_eq!(within("the server ends", screen.child.wait()).await.unwrap().code(), Some(0));
    let mode = tcgetattr(&screen.side).unwrap();
    assert!(mode.local_modes.contains(rustix::termios::LocalModes::ICANON | rustix::termios::LocalModes::ECHO));
    assert!(screen.dir.join("config.state.json").exists());
}

#[tokio::test(flavor = "local")]
async fn a_start_that_fails_says_why_on_the_terminal() {
    let mut screen = Screen::start(json!({"accounts": []})).await;
    screen.shows("teamclaude login").await;
    assert!(screen.shown.starts_with("No accounts configured."), "{}", screen.shown);
    assert_eq!(within("the server ends", screen.child.wait()).await.unwrap().code(), Some(1));
    assert!(!screen.shown.contains(ALTERNATE_SCREEN));
}

/// The panel gets its link from the sign-in this server runs; nothing is sent before a code is pasted.
#[tokio::test(flavor = "local")]
async fn a_sign_in_starts_from_the_screen_and_is_called_off_there() {
    let mut screen =
        Screen::start(json!({"upstreamProxy": "http://127.0.0.1:9", "accounts": [super::oauth("work")]})).await;
    screen.shows("with 1 account(s)").await;
    screen.press("l");
    screen.shows("sign in via browser").await;
    screen.press("\r");
    screen.shows("/oauth/authorize?").await;
    screen.press("\x1b");
    screen.shows("Sign-in cancelled for \"work\"").await;
    screen.press("\x03");
    assert_eq!(within("the server ends", screen.child.wait()).await.unwrap().code(), Some(0));
}

#[tokio::test(flavor = "local")]
async fn the_title_is_left_alone_when_asked_to() {
    let config = json!({"upstream": "http://127.0.0.1:9", "accounts": [api_key("work", "k1")]});
    let mut screen = Screen::start_with(config, &[("TEAMCLAUDE_NO_TITLE", "1")]).await;
    screen.shows("with 1 account(s)").await;
    screen.press("q");
    screen.shows(NORMAL_SCREEN).await;
    assert_eq!(within("the server ends", screen.child.wait()).await.unwrap().code(), Some(0));
    // Neither saved, set nor given back.
    for sequence in ["\x1b[22;2t", "\x1b]0;", "\x1b[23;2t"] {
        assert!(!screen.shown.contains(sequence), "{sequence:?}");
    }
}
