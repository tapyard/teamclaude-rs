//! `teamrouter login` and `import` as the program runs them. The cases that need the Anthropic endpoints to answer are
//! in `src/cli/login/tests.rs`, where `fetch` can be stood in for.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a failure here is a failed test")]

mod support;

use std::cell::{Cell, RefCell};
use std::process::Stdio;
use std::rc::Rc;

use serde_json::{Value, json};
use support::spawn::{Finished, command};
use support::{FakeUpstream, Reply, TempDir, closed_port, within};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Child;

fn write_config(dir: &TempDir, config: &Value) {
    dir.write("config.json", teamrouter::js::stringify(config));
}

fn read_config(dir: &TempDir) -> Value {
    teamrouter::js::parse(&dir.read("config.json")).expect("a config of valid JSON")
}

fn an_hour_on() -> f64 {
    teamrouter::clock::now_ms() + 3_600_000.0
}

fn oauth_y() -> Value {
    json!({
        "id": "y-id", "name": "y@example.com", "type": "oauth", "accountUuid": "uy", "orgUuid": "oy",
        "accessToken": "y-at-old", "refreshToken": "y-rt-old", "expiresAt": an_hour_on(),
    })
}

fn config_with(port: u16, accounts: Value) -> Value {
    json!({
        "proxy": {"port": port, "apiKey": "tc-test"},
        "upstream": "https://api.anthropic.com",
        "upstreamProxy": false,
        "accounts": accounts,
    })
}

async fn run(dir: &TempDir, args: &[&str], stdin: &str) -> Finished {
    let mut child = command(dir).args(args).stdin(Stdio::piped()).spawn().expect("start the program");
    let mut input = child.stdin.take().expect("piped stdin");
    // A command that refuses at once exits without reading.
    let _ = input.write_all(stdin.as_bytes()).await;
    drop(input);
    finished(child).await
}

async fn finished(child: Child) -> Finished {
    let output = within("the command to exit", child.wait_with_output()).await.expect("wait for the program");
    Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn code(run: &Finished) -> Option<i32> {
    run.status.code()
}

fn shown(run: &Finished) -> String {
    format!("{}\n{}", run.stdout, run.stderr)
}

/// A command parked at its key prompt: the config is loaded, nothing is saved yet.
struct Prompted {
    child: Child,
    stderr: String,
}

impl Prompted {
    async fn start(dir: &TempDir, args: &[&str]) -> Self {
        let mut child = command(dir).args(args).stdin(Stdio::piped()).spawn().expect("start the program");
        let mut pipe = child.stderr.take().expect("piped stderr");
        let mut stderr = String::new();
        let mut buf = [0; 1024];
        while !stderr.contains("Anthropic API key:") {
            let n = within("the key prompt", pipe.read(&mut buf)).await.expect("read stderr");
            assert!(n > 0, "the program exited before prompting\n{stderr}");
            stderr.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        child.stderr = Some(pipe);
        Self { child, stderr }
    }

    async fn answer(mut self, key: &str) -> Finished {
        let mut input = self.child.stdin.take().expect("piped stdin");
        input.write_all(format!("{key}\n").as_bytes()).await.expect("type the key");
        drop(input);
        let mut run = finished(self.child).await;
        run.stderr = self.stderr + &run.stderr;
        run
    }
}

// ── import ───────────────────────────────────────────────────

// js: cli-import-atomic.test.js:55
#[tokio::test(flavor = "local")]
async fn import_saves_onto_a_fresh_read_of_the_config() {
    let dir = TempDir::new();
    let proxy = TcpListener::bind("127.0.0.1:0").await.expect("bind the proxy");
    let port = proxy.local_addr().expect("its address").port();
    let config = move || {
        let mut config = config_with(3, json!([oauth_y()]));
        config["upstreamProxy"] = json!(format!("http://127.0.0.1:{port}"));
        config
    };
    write_config(&dir, &config());

    let connects = Rc::new(Cell::new(0));
    let (seen, path) = (connects.clone(), dir.join("config.json"));
    tokio::task::spawn_local(async move {
        while let Ok((mut socket, _)) = proxy.accept().await {
            let mut head = Vec::new();
            let mut buf = [0; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut buf).await {
                    Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            seen.set(seen.get() + 1);
            // The command has loaded its config and is about to save: rotate the other account's refresh token the
            // way a running server would, then fail the profile fetch.
            let mut rotated = config();
            rotated["accounts"][0]["refreshToken"] = json!("y-rt-rotated");
            rotated["accounts"][0]["accessToken"] = json!("y-at-rotated");
            std::fs::write(&path, teamrouter::js::stringify(&rotated)).expect("rotate the token");
            let _ = socket.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n").await;
        }
    });

    let creds = json!({"accessToken": "z-at", "refreshToken": "z-rt", "expiresAt": an_hour_on()}).to_string();
    let res = run(&dir, &["import", "--json", &creds, "--name", "z"], "").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(connects.get() >= 1, "the profile fetch went through the fake proxy");
    assert!(res.stdout.contains("Added account \"z\""), "{}", shown(&res));

    let saved = read_config(&dir);
    assert_eq!(saved["accounts"].as_array().map(Vec::len), Some(2));
    assert_eq!(saved["accounts"][0]["refreshToken"], "y-rt-rotated");
    assert_eq!(saved["accounts"][0]["accessToken"], "y-at-rotated");
    let z = &saved["accounts"][1];
    assert_eq!(
        (&z["name"], &z["type"], &z["accessToken"], &z["refreshToken"], &z["source"]),
        (&json!("z"), &json!("oauth"), &json!("z-at"), &json!("z-rt"), &json!("import"))
    );
}

#[tokio::test(flavor = "local")]
async fn import_refuses_what_it_cannot_read() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let res = run(&dir, &["import", "--json", "{\"refreshToken\":\"r\"}"], "").await;
    assert_eq!(code(&res), Some(1));
    assert_eq!(res.stderr, "JSON must contain \"accessToken\" (directly or under \"claudeAiOauth\")\n");

    let res = run(&dir, &["import", "--json", "null"], "").await;
    assert_eq!(code(&res), Some(1));
    assert!(res.stderr.starts_with("Failed to parse --json: "), "{}", res.stderr);

    let res = run(&dir, &["import", "--from", "~/nowhere.json"], "").await;
    assert_eq!(code(&res), Some(1));
    let missing = dir.join("nowhere.json").display().to_string();
    assert_eq!(
        res.stderr,
        format!("Failed to import from ~/nowhere.json: ENOENT: no such file or directory, open '{missing}'\n")
    );
    assert_eq!(read_config(&dir)["accounts"], json!([]));
}

// ── login --api ──────────────────────────────────────────────

// js: cli-login-api-atomic.test.js:85
#[tokio::test(flavor = "local")]
async fn login_api_saves_onto_a_fresh_read_of_the_config() {
    let dir = TempDir::new();
    let port = closed_port().await;
    write_config(&dir, &config_with(port, json!([oauth_y()])));

    let cli = Prompted::start(&dir, &["login", "--api", "--name", "api-test"]).await;
    let mut rotated = config_with(port, json!([oauth_y()]));
    rotated["accounts"][0]["refreshToken"] = json!("y-rt-rotated");
    rotated["accounts"][0]["accessToken"] = json!("y-at-rotated");
    write_config(&dir, &rotated);
    let res = cli.answer("sk-ant-test-key").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(res.stdout.contains("Added API key account \"api-test\""), "{}", shown(&res));

    let saved = read_config(&dir);
    assert_eq!(saved["accounts"].as_array().map(Vec::len), Some(2));
    assert_eq!(saved["accounts"][0]["refreshToken"], "y-rt-rotated");
    assert_eq!(saved["accounts"][0]["accessToken"], "y-at-rotated");
    let added = &saved["accounts"][1];
    assert_eq!(
        (&added["name"], &added["type"], &added["apiKey"]),
        (&json!("api-test"), &json!("apikey"), &json!("sk-ant-test-key"))
    );
}

// js: cli-login-api-atomic.test.js:117
#[tokio::test(flavor = "local")]
async fn login_api_adds_the_key_as_a_last_resort_and_priority_places_it() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(closed_port().await, json!([oauth_y()])));

    let cli = Prompted::start(&dir, &["login", "--api", "--name", "api-test"]).await;
    let res = cli.answer("sk-ant-test-key").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(res.stdout.contains("Added API key account \"api-test\" at priority 100"), "{}", res.stdout);
    assert!(res.stdout.contains("last resort"), "{}", res.stdout);
    assert_eq!(read_config(&dir)["accounts"][1]["priority"], 100);

    let cli = Prompted::start(&dir, &["login", "--api", "--name", "api-level", "--priority", "0"]).await;
    let res = cli.answer("sk-ant-other-key").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(res.stdout.contains("Added API key account \"api-level\" at priority 0"), "{}", res.stdout);
    assert!(!res.stdout.contains("last resort"), "{}", res.stdout);
    assert_eq!(read_config(&dir)["accounts"][2]["priority"], 0);
}

// js: cli-login-api-atomic.test.js:142
#[tokio::test(flavor = "local")]
async fn login_api_refuses_a_priority_that_is_not_an_integer_before_asking_for_the_key() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(closed_port().await, json!([oauth_y()])));
    let res = run(&dir, &["login", "--api", "--name", "api-test", "--priority", "high"], "").await;
    assert_eq!(code(&res), Some(1));
    assert!(res.stderr.contains("--priority wants an integer"), "{}", res.stderr);
    assert!(!res.stderr.contains("Anthropic API key:"), "{}", res.stderr);
    assert_eq!(read_config(&dir)["accounts"].as_array().map(Vec::len), Some(1), "nothing was added");
}

// js: cli-login-api-atomic.test.js:154
#[tokio::test(flavor = "local")]
async fn login_api_tells_a_running_server_to_reload_once_the_key_is_saved() {
    let server = FakeUpstream::start(|_| Reply::json(200, &json!({"ok": true, "added": 1}))).await;
    let port: u16 = server.url().rsplit(':').next().and_then(|p| p.trim_end_matches('/').parse().ok()).expect("a port");
    let dir = TempDir::new();
    write_config(&dir, &config_with(port, json!([oauth_y()])));

    let cli = Prompted::start(&dir, &["login", "--api", "--name", "api-test"]).await;
    let res = cli.answer("sk-ant-test-key").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(res.stdout.contains("Added API key account \"api-test\""), "{}", res.stdout);
    assert!(res.stdout.contains("Reloaded running server (+1 new account)"), "{}", res.stdout);
    let seen: Vec<_> = server
        .requests()
        .iter()
        .map(|r| (r.method.clone(), r.path.clone(), r.header("x-api-key").map(str::to_string)))
        .collect();
    assert_eq!(seen, [("POST".into(), "/teamclaude/reload".into(), Some("tc-test".into()))]);
}

#[tokio::test(flavor = "local")]
async fn login_api_refuses_an_empty_key() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    for stdin in ["   \n", ""] {
        let res = run(&dir, &["login", "--api"], stdin).await;
        assert_eq!(code(&res), Some(1), "{}", shown(&res));
        assert_eq!(res.stderr, "Anthropic API key: No API key provided\n");
    }
    assert_eq!(read_config(&dir)["accounts"], json!([]));
}

// ── Routing ──────────────────────────────────────────────────

// js: cli-routing.test.js:129
#[tokio::test(flavor = "local")]
async fn login_api_stores_the_routing_on_the_new_account() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let routing = "socks5h://alice:s3cret@proxy.example.com:1080";
    let args = ["login", "--api", "--name", "routed@example.com", "--routing", routing, "--no-check"];
    let res = run(&dir, &args, "sk-ant-test\n").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(res.stdout.contains("(routed via socks5h://alice:***@proxy.example.com:1080)"), "{}", res.stdout);
    assert!(!shown(&res).contains("s3cret"));
    let account = &read_config(&dir)["accounts"][0];
    assert_eq!(account["routing"], routing);
    assert_eq!(account["apiKey"], "sk-ant-test");
}

// js: cli-routing.test.js:141
#[tokio::test(flavor = "local")]
async fn login_api_without_routing_stores_no_routing_key() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let res = run(&dir, &["login", "--api", "--name", "plain@example.com"], "sk-ant-test\n").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(read_config(&dir)["accounts"][0].get("routing").is_none());
}

// js: cli-routing.test.js:149
#[tokio::test(flavor = "local")]
async fn login_api_with_an_invalid_routing_url_refuses_before_prompting() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let res = run(&dir, &["login", "--api", "--routing", "https://proxy.example.com:3128"], "sk-ant-test\n").await;
    assert_eq!(code(&res), Some(1));
    assert!(res.stderr.starts_with("Invalid --routing value: "), "{}", res.stderr);
    assert!(!res.stderr.contains("Anthropic API key"), "{}", res.stderr);
    assert_eq!(read_config(&dir)["accounts"], json!([]));
}

// js: cli-routing.test.js:318
#[tokio::test(flavor = "local")]
async fn the_inline_spelling_is_read_and_a_routing_with_no_url_is_refused() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let routing = "socks5h://alice:s3cret@proxy.example.com:1080";
    let inline = format!("--routing={routing}");
    let res = run(&dir, &["login", "--api", "--name", "inline@example.com", &inline, "--no-check"], "k\n").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert_eq!(read_config(&dir)["accounts"][0]["routing"], routing);

    for tail in [&["--routing"][..], &["--routing="], &["--routing", "--no-check"]] {
        let mut args = vec!["login", "--api", "--name", "bare@example.com"];
        args.extend_from_slice(tail);
        let res = run(&dir, &args, "sk-ant-test\n").await;
        assert_eq!(code(&res), Some(1), "{tail:?}");
        assert!(res.stderr.contains("--routing needs a proxy URL"), "{tail:?}: {}", res.stderr);
    }
    assert_eq!(read_config(&dir)["accounts"].as_array().map(Vec::len), Some(1));
}

// js: cli-routing.test.js:336
#[tokio::test(flavor = "local")]
async fn login_api_refuses_a_proxy_that_does_not_answer_before_it_asks_for_the_key() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let routing = format!("socks5://127.0.0.1:{}", closed_port().await);
    let res = run(&dir, &["login", "--api", "--name", "r@example.com", "--routing", &routing], "sk-ant-test\n").await;
    assert_eq!(code(&res), Some(1));
    assert!(res.stderr.contains("Routing proxy check failed"), "{}", res.stderr);
    assert!(!res.stderr.contains("Anthropic API key"), "{}", res.stderr);
    assert_eq!(read_config(&dir)["accounts"], json!([]));
}

#[tokio::test(flavor = "local")]
async fn a_routing_back_into_this_server_is_refused() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(3456, json!([])));
    let res = run(&dir, &["login", "--api", "--routing", "localhost:3456", "--no-check"], "k\n").await;
    assert_eq!(code(&res), Some(1));
    assert_eq!(
        res.stderr,
        "http://localhost:3456 is this server's own address; routing an account through it would loop back into this proxy.\n"
    );
}

/// A SOCKS5 proxy which records every CONNECT and refuses it, so that nothing reaches the real host.
struct RefusingSocks {
    port: u16,
    connects: Rc<RefCell<Vec<String>>>,
}

impl RefusingSocks {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the proxy");
        let port = listener.local_addr().expect("its address").port();
        let connects: Rc<RefCell<Vec<String>>> = Rc::default();
        let log = connects.clone();
        tokio::task::spawn_local(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let log = log.clone();
                tokio::task::spawn_local(async move {
                    let mut greeting = [0; 2];
                    socket.read_exact(&mut greeting).await.ok()?;
                    let mut methods = vec![0; greeting[1] as usize];
                    socket.read_exact(&mut methods).await.ok()?;
                    socket.write_all(&[5, 0]).await.ok()?;
                    let mut request = [0; 5];
                    socket.read_exact(&mut request).await.ok()?;
                    assert_eq!(request[3], 3, "socks5h resolves the name at the proxy");
                    let mut name = vec![0; request[4] as usize];
                    socket.read_exact(&mut name).await.ok()?;
                    let target = socket.read_u16().await.ok()?;
                    log.borrow_mut().push(format!("{}:{target}", String::from_utf8_lossy(&name)));
                    socket.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                    let _ = socket.read_u8().await;
                    Some(())
                });
            }
        });
        Self { port, connects }
    }

    fn url(&self) -> String {
        format!("socks5h://127.0.0.1:{}", self.port)
    }

    fn connects(&self) -> Vec<String> {
        self.connects.borrow().clone()
    }
}

fn new_credentials() -> String {
    json!({"accessToken": "new-token", "refreshToken": "new-refresh", "expiresAt": an_hour_on()}).to_string()
}

fn routed(routing: &str) -> Value {
    json!({
        "name": "routed@example.com", "type": "oauth", "accessToken": "old-token", "refreshToken": "old-refresh",
        "routing": routing,
    })
}

// js: cli-routing.test.js:348
#[tokio::test(flavor = "local")]
async fn import_of_a_routed_account_leaves_through_the_routing_it_already_has() {
    let socks = RefusingSocks::start().await;
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([routed(&socks.url())])));
    let creds = new_credentials();
    let res = run(&dir, &["import", "--json", &creds, "--name", "routed@example.com", "--no-check"], "").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    let said = format!("Using the routing stored on \"routed@example.com\": {}", socks.url());
    assert!(res.stdout.contains(&said), "{}", res.stdout);
    assert_eq!(socks.connects(), ["api.anthropic.com:443"], "the profile lookup went to the account's proxy");
    let accounts = &read_config(&dir)["accounts"];
    assert_eq!(accounts.as_array().map(Vec::len), Some(1));
    assert_eq!(accounts[0]["accessToken"], "new-token");
    assert_eq!(accounts[0]["routing"], socks.url(), "a borrowed routing is used, not rewritten");
}

// js: cli-routing.test.js:375
#[tokio::test(flavor = "local")]
async fn import_of_another_account_borrows_nothing() {
    let socks = RefusingSocks::start().await;
    let dir = TempDir::new();
    let mut config = config_with(1, json!([routed(&socks.url())]));
    // The fleet path goes to a port nothing listens on, so that the unrouted lookup fails here.
    config["upstreamProxy"] = json!(format!("http://127.0.0.1:{}", closed_port().await));
    write_config(&dir, &config);
    let creds = new_credentials();
    let res = run(&dir, &["import", "--json", &creds, "--name", "other@example.com"], "").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(!res.stdout.contains("Using the routing stored"), "{}", res.stdout);
    assert_eq!(socks.connects(), Vec::<String>::new());
    let other = &read_config(&dir)["accounts"][1];
    assert_eq!(other["name"], "other@example.com");
    assert!(other.get("routing").is_none());
}

// js: cli-routing.test.js:399
#[tokio::test(flavor = "local")]
async fn routing_none_signs_in_without_a_proxy_and_clears_the_stored_one() {
    let socks = RefusingSocks::start().await;
    let dir = TempDir::new();
    let mut config = config_with(1, json!([routed(&socks.url())]));
    config["upstreamProxy"] = json!(format!("http://127.0.0.1:{}", closed_port().await));
    write_config(&dir, &config);
    let creds = new_credentials();
    let args = ["import", "--json", &creds, "--name", "routed@example.com", "--routing", "none"];
    let res = run(&dir, &args, "").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(!res.stdout.contains("Using the routing stored"), "{}", res.stdout);
    assert_eq!(socks.connects(), Vec::<String>::new(), "the stored proxy was not used");
    let account = &read_config(&dir)["accounts"][0];
    assert_eq!(account["accessToken"], "new-token");
    assert!(account.get("routing").is_none(), "the key is gone rather than null");

    let fresh = TempDir::new();
    write_config(&fresh, &config_with(1, json!([])));
    let res = run(&fresh, &["login", "--api", "--name", "plain@example.com", "--routing=none"], "sk-ant-test\n").await;
    assert_eq!(code(&res), Some(0), "{}", shown(&res));
    assert!(read_config(&fresh)["accounts"][0].get("routing").is_none(), "not a proxy named \"none\"");
}

// ── login --long-lived ───────────────────────────────────────

/// A `PATH` whose openers only record that they were called.
fn inert_openers(dir: &TempDir) -> String {
    use std::os::unix::fs::PermissionsExt;
    for opener in ["xdg-open", "open"] {
        let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\n", dir.join("opened").display());
        let path = dir.write(&format!("bin/{opener}"), script);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("make it executable");
        support::runnable(&path);
    }
    dir.join("bin").display().to_string()
}

async fn paste_flow(dir: &TempDir, args: &[&str]) -> Finished {
    let child = command(dir)
        .args(args)
        .env("PATH", inert_openers(dir))
        .stdin(Stdio::piped())
        .spawn()
        .expect("start the program");
    let mut child = child;
    let mut input = child.stdin.take().expect("piped stdin");
    // An empty answer stops the login before any network call.
    let _ = input.write_all(b"\n").await;
    drop(input);
    finished(child).await
}

// js: oauth-long-lived.test.js:246
#[tokio::test(flavor = "local")]
async fn login_long_lived_refuses_another_login_kind_beside_it() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    for other in ["--api", "--codex", "--oauth"] {
        let res = paste_flow(&dir, &["login", other, "--long-lived"]).await;
        assert_eq!(code(&res), Some(1), "{other}");
        assert!(res.stderr.contains("cannot be combined with --api, --codex or --oauth"), "{other}: {}", res.stderr);
    }
}

// js: oauth-long-lived.test.js:260
#[tokio::test(flavor = "local")]
async fn login_long_lived_runs_the_long_lived_paste_flow() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let res = paste_flow(&dir, &["login", "--long-lived", "--name", "year"]).await;
    assert!(!dir.join("opened").exists(), "the long-lived login opened a browser");
    let url = res.stdout.split_whitespace().find(|w| w.starts_with("https://claude.ai/oauth/authorize"));
    let url = url.unwrap_or_else(|| panic!("no authorize URL printed:\n{}", shown(&res)));
    assert!(url.contains("&scope=user%3Ainference&"), "{url}");
    assert!(res.stderr.contains("No authorization code provided"), "{}", res.stderr);
    assert!(res.stderr.contains("  teamrouter login --token An ordinary login"), "{}", res.stderr);
    assert_eq!(code(&res), Some(1));
}

// js: oauth-long-lived.test.js:278
#[tokio::test(flavor = "local")]
async fn login_long_lived_without_a_name_stops_before_the_sign_in_link() {
    let dir = TempDir::new();
    write_config(&dir, &config_with(1, json!([])));
    let res = paste_flow(&dir, &["login", "--long-lived"]).await;
    assert_eq!(code(&res), Some(1));
    assert!(!res.stdout.contains("https://claude.ai/oauth/authorize"), "a sign-in link was printed:\n{}", res.stdout);
    assert!(res.stderr.contains("--long-lived needs --name"), "{}", res.stderr);
    assert!(!dir.join("opened").exists());
}

#[tokio::test(flavor = "local")]
async fn org_picks_whose_routing_an_import_borrows() {
    let (first, second) = (RefusingSocks::start().await, RefusingSocks::start().await);
    let dir = TempDir::new();
    let entry = |org: &str, socks: &str| {
        let mut entry = routed(socks);
        entry["name"] = json!(format!("routed@example.com ({org})"));
        entry["orgName"] = json!(org);
        entry
    };
    write_config(&dir, &config_with(1, json!([entry("First", &first.url()), entry("Second", &second.url())])));
    let creds = new_credentials();
    let args = ["import", "--json", &creds, "--name", "routed@example.com", "--org", "Second", "--no-check"];
    let res = run(&dir, &args, "").await;
    let said = format!("Using the routing stored on \"routed@example.com (Second)\": {}", second.url());
    assert!(res.stdout.contains(&said), "{}", shown(&res));
    assert_eq!((first.connects().len(), second.connects().len()), (0, 1), "{}", shown(&res));
}
