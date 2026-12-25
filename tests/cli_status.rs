//! `teamrouter status`, `local`, `attach` and `callback` as the program runs them, against stand-ins on loopback.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a failure here is a failed test")]

mod support;

use std::cell::RefCell;
use std::process::Stdio;
use std::rc::Rc;

use serde_json::{Value, json};
use support::spawn::{Finished, command};
use support::{FakeUpstream, Reply, SpawnOptions, TempDir, closed_port, spawn_server, within};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn config_at(port: u16) -> Value {
    json!({
        "proxy": {"port": port, "apiKey": "tc-test"},
        "upstream": "https://api.anthropic.com",
        "upstreamProxy": false,
        "accounts": [{"name": "a@example.com", "type": "apikey", "apiKey": "k1"}],
    })
}

async fn invoke(dir: &TempDir, args: &[&str], env: &[(&str, &str)]) -> Finished {
    let mut command = command(dir);
    command.args(args).envs(env.iter().copied());
    let output = within("the command to exit", command.output()).await.expect("run the program");
    Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn port_of(url: &str) -> u16 {
    url.rsplit(':').next().and_then(|p| p.trim_end_matches('/').parse().ok()).expect("a port")
}

fn big_status() -> Value {
    let reset = teamrouter::clock::now_ms() as u64 + 3_600_000;
    let accounts: Vec<Value> = (0..400)
        .map(|i| {
            json!({
                "name": format!("account-{i}@example.com"), "type": "oauth", "orgName": format!("Org {i}"),
                "priority": 0, "disabled": false, "status": "active", "sessions": 0,
                "quota": {"unified5h": 0.4, "unified5hReset": reset, "unified7d": 0.2, "unified7dReset": reset},
                "usage": {"totalRequests": i}, "rateLimitedUntil": null, "pausedUntil": null,
            })
        })
        .collect();
    json!({
        "server": {"startedAt": "2026-01-01T00:00:00.000Z", "uptimeSeconds": 42, "port": 3456},
        "probe": {"enabled": false, "intervalSeconds": 0, "running": false, "accounts": []},
        "warm": {"enabled": false, "intervalSeconds": 0, "running": false, "accounts": []},
        "currentAccount": "account-0@example.com",
        "switchThreshold": 0.98,
        "sessions": {"active": 0, "known": 0, "distribute": false, "perAccount": {}},
        "routes": [],
        "accounts": accounts,
    })
}

async fn control_plane(status: Value) -> FakeUpstream {
    FakeUpstream::start(move |req| {
        if req.method == "GET" && req.path == "/teamclaude/status" {
            Reply::json(200, &status)
        } else {
            Reply::json(404, &json!({"error": "not found"}))
        }
    })
    .await
}

// js: cli-status-pipe.test.js:85
#[tokio::test(flavor = "local")]
async fn status_json_through_a_pipe_delivers_the_whole_payload_before_exiting() {
    let status = big_status();
    let expected = teamrouter::js::stringify_indent(&status, 2);
    assert!(expected.len() > 64 * 1024, "the fixture must outgrow the pipe buffer to prove anything");
    let server = control_plane(status.clone()).await;
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_at(port_of(&server.url()))));

    let res = invoke(&dir, &["status", "--json"], &[]).await;
    assert_eq!(res.status.code(), Some(0), "{}", res.stderr);
    let seen: Vec<_> = server
        .requests()
        .iter()
        .map(|r| (r.method.clone(), r.path.clone(), r.header("x-api-key").map(str::to_string)))
        .collect();
    assert_eq!(seen, [("GET".into(), "/teamclaude/status".into(), Some("tc-test".into()))]);
    assert_eq!(res.stdout.len(), expected.len() + 1);
    assert_eq!(res.stdout.trim_end(), expected);
}

#[tokio::test(flavor = "local")]
async fn status_renders_the_payload_and_colours_only_when_asked() {
    let server = control_plane(big_status()).await;
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_at(port_of(&server.url()))));
    let plain = invoke(&dir, &["status"], &[]).await;
    assert_eq!(plain.status.code(), Some(0), "{}", plain.stderr);
    assert!(plain.stdout.contains("account-0@example.com") && !plain.stdout.contains('\x1b'));
    for args in [&["status", "--color=always"][..], &["status", "--color", "always"]] {
        let coloured = invoke(&dir, args, &[]).await;
        assert!(coloured.stdout.contains('\x1b'), "{args:?}");
    }
}

// js: cli-switch.test.js:232
#[tokio::test(flavor = "local")]
async fn status_tells_a_down_server_from_a_silent_one() {
    let dir = TempDir::new();
    let port = closed_port().await;
    dir.write("config.json", teamrouter::js::stringify(&config_at(port)));
    let res = invoke(&dir, &["status"], &[]).await;
    assert_eq!(res.status.code(), Some(1));
    assert_eq!(
        res.stderr,
        format!(
            "Cannot connect to proxy at localhost:{port}\nIs the server running? Start with: teamrouter server\nDetails: fetch failed\n"
        )
    );

    let silent = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = silent.local_addr().expect("its address").port();
    dir.write("config.json", teamrouter::js::stringify(&config_at(port)));
    let res = invoke(&dir, &["status"], &[("TEAMCLAUDE_STATUS_TIMEOUT_MS", "100")]).await;
    assert_eq!(res.status.code(), Some(1));
    assert!(res.stderr.contains("did not answer status within 100ms."), "{}", res.stderr);
    assert!(res.stderr.contains("event loop may be stalled"), "{}", res.stderr);
    assert!(res.stderr.contains("Check the service log: "), "{}", res.stderr);
    assert!(!res.stderr.contains("Is the server running"), "{}", res.stderr);
}

// js: status-server-version.test.js:17
#[tokio::test(flavor = "local")]
async fn the_status_route_reports_the_running_package_version() {
    let dead = closed_port().await;
    let config = move |_| {
        json!({
            "proxy": {"apiKey": "tc-test"},
            "upstream": format!("http://127.0.0.1:{dead}"),
            "upstreamProxy": false,
            "accounts": [{"name": "a@example.com", "type": "apikey", "apiKey": "k1"}],
        })
    };
    let mut server = spawn_server(config, SpawnOptions::default()).await;
    let status = support::get(server.port, "/teamrouter/status", &[("x-api-key", "tc-test")]).await.json();
    let block = &status["server"];
    // Clients decide by it what a server can do, so it is the version of the original.
    assert_eq!(block["version"], "1.1.34");
    assert_eq!(block["implementation"], json!({"name": "teamrouter-rs", "version": env!("CARGO_PKG_VERSION")}));
    assert!(block["startedAt"].is_string(), "{block}");
    assert_eq!(block["pid"], server.pid);
    assert!(block["versionLabel"].as_str().is_some_and(|label| !label.trim().is_empty()), "{block}");
    assert!(block["updateAvailable"].is_boolean(), "{block}");
    server.stop().await;
}

// ── attach and local ─────────────────────────────────────────

#[tokio::test(flavor = "local")]
async fn attach_needs_a_terminal() {
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_at(1)));
    let res = invoke(&dir, &["attach"], &[]).await;
    assert_eq!(res.status.code(), Some(1));
    assert_eq!(res.stderr, "teamrouter attach needs a terminal. For a one-shot readout use: teamrouter status\n");
}

#[tokio::test(flavor = "local")]
async fn local_status_shows_the_servers_instance_or_what_is_configured() {
    let status = json!({"localAI": {"state": "stopped", "models": ["q"], "imageModel": "i", "log": ["one"]}});
    let server = control_plane(status).await;
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_at(port_of(&server.url()))));
    let res = invoke(&dir, &["local"], &[]).await;
    assert_eq!(res.status.code(), Some(0), "{}", res.stderr);
    assert_eq!(
        res.stdout,
        "Local AI    stopped; the next local request starts it\n  models    q (images: i)\n  | one\n"
    );

    let port = closed_port().await;
    dir.write("config.json", teamrouter::js::stringify(&config_at(port)));
    let res = invoke(&dir, &["local", "status"], &[]).await;
    assert_eq!(res.status.code(), Some(0), "{}", res.stderr);
    assert_eq!(
        res.stdout,
        format!(
            "No server answers on port {port}.\nlocalAI: not enabled, version latest\nNo oxinfer installed (teamrouter local install).\n"
        )
    );

    let res = invoke(&dir, &["local", "nonsense"], &[]).await;
    assert_eq!(res.status.code(), Some(1));
    assert!(res.stderr.starts_with("Usage: teamrouter local install"), "{}", res.stderr);
}

#[tokio::test(flavor = "local")]
async fn local_install_downloads_nothing_when_a_binary_is_configured() {
    let dir = TempDir::new();
    let mut config = config_at(1);
    config["localAI"] = json!({"binary": "/opt/oxinfer"});
    dir.write("config.json", teamrouter::js::stringify(&config));
    let res = invoke(&dir, &["local", "install"], &[]).await;
    assert_eq!(res.status.code(), Some(0), "{}", res.stderr);
    assert_eq!(
        res.stdout,
        "localAI.binary is set (/opt/oxinfer): that executable is used, and nothing is downloaded.\n"
    );

    config["localAI"] = json!(7);
    dir.write("config.json", teamrouter::js::stringify(&config));
    let res = invoke(&dir, &["local", "install"], &[]).await;
    assert_eq!(res.status.code(), Some(1));
    assert!(res.stderr.starts_with("Bad localAI setting in "), "{}", res.stderr);
}

// ── callback ─────────────────────────────────────────────────

const CLIENT: &str = "oaap-test00-aaaa-bbbb-cccc-dddddddddddd";

#[derive(Default)]
struct Store {
    /// The challenge of each code shown.
    codes: Vec<(String, String)>,
    tokens_bought: usize,
    revoked: Vec<String>,
}

fn pairs(text: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(text.as_bytes()).into_owned().collect()
}

fn value<'a>(pairs: &'a [(String, String)], key: &str) -> &'a str {
    pairs.iter().find(|(k, _)| k == key).map_or("", |(_, v)| v)
}

/// The callback.net routes the command uses.
async fn mock_api(store: Rc<RefCell<Store>>) -> FakeUpstream {
    FakeUpstream::start(move |req| {
        let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
        let body = String::from_utf8_lossy(&req.body).into_owned();
        let refused = |token: &str| Reply::json(400, &json!({"result": "error", "code": 400, "token": token}));
        let mut store = store.borrow_mut();
        match path {
            // The approval page, approved: it shows the code.
            "/_rest/OAuth2:auth" => {
                let asked = pairs(query);
                if value(&asked, "client_id") != CLIENT || value(&asked, "redirect_uri") != "showcode:" {
                    return refused("error_invalid_client_id");
                }
                let code = format!("code-{}", store.codes.len() + 1);
                store.codes.push((code.clone(), value(&asked, "code_challenge").to_string()));
                Reply::full(200, &[("content-type", "text/plain")], code)
            }
            "/_special/rest/OAuth2:token" => {
                let form = pairs(&body);
                let verifier = value(&form, "code_verifier");
                let challenge = teamrouter::callback_auth::pkce_challenge(verifier);
                let shown = store.codes.iter().any(|(code, c)| code == value(&form, "code") && *c == challenge);
                if !shown {
                    return refused("error_invalid_grant");
                }
                store.tokens_bought += 1;
                let token = json!({"access_token": "at-1", "refresh_token": "rt-1", "token_type": "Bearer", "expires_in": 3600});
                Reply::json(200, &token)
            }
            "/_special/rest/OAuth2:me" if req.header("authorization") == Some("Bearer at-1") => {
                Reply::json(200, &json!({"sub": "oaur-1", "email": "someone@example.com", "name": "Some\u{1b}[2JOne"}))
            }
            "/_special/rest/OAuth2:revoke" => {
                let token = teamrouter::js::parse(&body).map(|b| b["token"].as_str().unwrap_or("").to_string());
                store.revoked.push(token.unwrap_or_default());
                Reply::json(200, &json!({"result": "success"}))
            }
            _ => Reply::json(404, &json!({"result": "error", "code": 404, "error": "not found"})),
        }
    })
    .await
}

/// Run `teamrouter callback …`. Stdin is closed at once unless `approve`, when the printed URL is approved and the
/// code it shows is typed.
async fn callback(dir: &TempDir, base: &str, args: &[&str], approve: bool) -> Finished {
    let mut child = command(dir)
        .arg("callback")
        .args(args)
        .env("TEAMCLAUDE_CALLBACK_API_BASE", base)
        .env("TEAMCLAUDE_CALLBACK_CLIENT_ID", CLIENT)
        .stdin(Stdio::piped())
        .spawn()
        .expect("start the program");
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut printed = String::new();
    if approve {
        let mut buf = [0; 1024];
        let url = loop {
            let url = printed.split_inclusive('\n').find(|l| l.contains("/_rest/OAuth2:auth") && l.ends_with('\n'));
            if let Some(url) = url {
                break url.trim().to_string();
            }
            let n = within("the approval URL", stdout.read(&mut buf)).await.expect("read stdout");
            assert!(n > 0, "no approval URL:\n{printed}");
            printed.push_str(&String::from_utf8_lossy(&buf[..n]));
        };
        let port = port_of(base);
        let target = url.strip_prefix(base).expect("a URL of the store");
        let code = support::get(port, target, &[]).await.text();
        let mut input = stdin.take().expect("piped stdin");
        input.write_all(format!("{code}\n").as_bytes()).await.expect("type the code");
    }
    drop(stdin);
    let mut rest = Vec::new();
    within("the output", stdout.read_to_end(&mut rest)).await.expect("read stdout");
    printed.push_str(&String::from_utf8_lossy(&rest));
    let output = within("the command to exit", child.wait_with_output()).await.expect("wait for the program");
    Finished { status: output.status, stdout: printed, stderr: String::from_utf8_lossy(&output.stderr).into_owned() }
}

// js: callback-auth.test.js:436
#[tokio::test(flavor = "local")]
async fn callback_login_status_and_logout() {
    let store: Rc<RefCell<Store>> = Rc::default();
    let api = mock_api(store.clone()).await;
    let base = api.url().trim_end_matches('/').to_string();
    let dir = TempDir::new();
    let token_path = dir.join("config.callback.json");

    let before = callback(&dir, &base, &["status"], false).await;
    assert_eq!(before.status.code(), Some(1));
    assert!(before.stderr.contains("Not signed in to callback.net"), "{}", before.stderr);

    // Nothing pasted: stdin ends before a code arrives.
    let closed = callback(&dir, &base, &["login", "--no-browser"], false).await;
    assert_eq!(closed.status.code(), Some(1), "{}", closed.stdout);
    let why = "callback.net sign-in failed: stdin closed before a code was entered";
    assert!(closed.stderr.contains(why), "{}", closed.stderr);
    assert!(!token_path.exists());

    let login = callback(&dir, &base, &["login", "--no-browser"], true).await;
    assert_eq!(login.status.code(), Some(0), "{}", login.stderr);
    // The phishing warning comes before the URL, so that it is read before approving.
    let warned = login.stdout.find(teamrouter::callback_auth::CALLBACK_PHISHING_WARNING[0]);
    assert!(warned.is_some() && warned < login.stdout.find("Open this URL"), "{}", login.stdout);
    let url = format!("{base}/_rest/OAuth2:auth?response_type=code&client_id={CLIENT}&redirect_uri=showcode%3A&");
    assert!(login.stdout.contains(&url), "{}", login.stdout);
    assert!(login.stderr.contains("Paste the code callback.net shows after you approve: "), "{}", login.stderr);
    assert!(!login.stdout.contains("Waiting for approval"));
    assert!(login.stdout.contains("Signed in to callback.net as Some One <someone@example.com>"), "{}", login.stdout);
    let saved = teamrouter::js::parse(&dir.read("config.callback.json")).expect("the saved token");
    assert_eq!((&saved["access_token"], &saved["client_id"]), (&json!("at-1"), &json!(CLIENT)));
    assert!(!dir.join("config.json").exists(), "signing in does not create the config");

    let status = callback(&dir, &base, &["status"], false).await;
    assert_eq!(status.status.code(), Some(0), "{}", status.stderr);
    assert!(status.stdout.contains("Signed in to callback.net as Some One <someone@example.com>"));

    // Already signed in: nothing is replaced unless asked.
    let again = callback(&dir, &base, &["login", "--no-browser"], false).await;
    assert_eq!(again.status.code(), Some(0), "{}", again.stderr);
    assert!(again.stdout.contains("Already signed in to callback.net as Some One"), "{}", again.stdout);
    assert_eq!(store.borrow().tokens_bought, 1);

    let forced = callback(&dir, &base, &["login", "--no-browser", "--force"], true).await;
    assert_eq!(forced.status.code(), Some(0), "{}", forced.stderr);
    assert!(forced.stdout.contains("Signed in to callback.net as Some One"), "{}", forced.stdout);
    assert_eq!(store.borrow().tokens_bought, 2, "--force signs in again");

    let logout = callback(&dir, &base, &["logout"], false).await;
    assert_eq!(logout.status.code(), Some(0), "{}", logout.stderr);
    assert!(logout.stdout.contains("Signed out of callback.net."), "{}", logout.stdout);
    assert_eq!(store.borrow().revoked, ["rt-1"]);
    assert!(!token_path.exists());

    let bad = callback(&dir, &base, &["frobnicate"], false).await;
    assert_eq!(bad.status.code(), Some(1));
    assert!(bad.stderr.contains("Usage: teamrouter callback login"), "{}", bad.stderr);
}

#[tokio::test(flavor = "local")]
async fn callback_sync_needs_a_running_server_and_reports_the_pass() {
    let dir = TempDir::new();
    let port = closed_port().await;
    dir.write("config.json", teamrouter::js::stringify(&config_at(port)));
    let res = invoke(&dir, &["callback", "sync"], &[]).await;
    assert_eq!(res.status.code(), Some(1));
    assert!(res.stderr.starts_with("No server is running; it syncs with callback.net"), "{}", res.stderr);

    let status = json!({"callbackSync": {"rows": 1, "lastSyncAt": 1_700_000_000_000_u64}});
    let server = control_plane(status).await;
    dir.write("config.json", teamrouter::js::stringify(&config_at(port_of(&server.url()))));
    let res = invoke(&dir, &["callback", "sync"], &[]).await;
    assert_eq!(res.status.code(), Some(0), "{}", res.stderr);
    assert_eq!(res.stdout, "Synced with callback.net: 1 account in the store (last pass 2023-11-14T22:13:20.000Z).\n");
}

// js: callback-phishing-warning.test.js:40
#[tokio::test(flavor = "local")]
async fn a_server_signed_in_to_callback_net_warns_about_phishing_at_start() {
    // The session token lives beside the config; the store is a dead port, so the sync pass fails offline.
    let dir = TempDir::new();
    let token = json!({"access_token": "at-1", "refresh_token": "rt-1", "client_id": CLIENT, "obtained_at": 1});
    dir.write("config.callback.json", teamrouter::js::stringify(&token));
    let base = format!("http://127.0.0.1:{}", closed_port().await);
    let config = |_| {
        json!({"proxy": {"apiKey": "tc-test"}, "upstreamProxy": false,
               "accounts": [{"name": "a", "type": "apikey", "apiKey": "k-a"}]})
    };
    let env = vec![
        ("TEAMCLAUDE_CALLBACK_API_BASE".to_string(), base),
        ("TEAMCLAUDE_CALLBACK_CLIENT_ID".to_string(), CLIENT.to_string()),
    ];
    let mut server = support::spawn::spawn_server_in(dir, config, SpawnOptions { env, args: Vec::new() }).await;
    // The server may answer before it has said all of this.
    let mut said = vec!["Signed in to callback.net: account tokens are synced"];
    said.extend(teamrouter::callback_auth::CALLBACK_PHISHING_WARNING);
    support::eventually("the phishing warning at start", || {
        let output = server.output();
        said.iter().all(|line| output.contains(line))
    })
    .await;
    server.stop().await;
}
