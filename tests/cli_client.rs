//! `teamclaude client` as the program runs it: the reload of a running server and concurrent writers.
//! The rest of `cli-client.test.js` is in `src/cli_client/tests.rs`.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a failure here is a failed test")]

mod support;

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};
use support::spawn::{Finished, command};
use support::{FakeUpstream, Received, Reply, SpawnOptions, TempDir, send, spawn_server, within};
use tokio::net::TcpListener;

fn write_config(dir: &TempDir, port: u16, api_key: Option<&str>, client_keys: Value) {
    let config = json!({
        "proxy": {"port": port, "apiKey": api_key, "clientKeys": client_keys},
        "upstream": "https://api.anthropic.com",
        "upstreamProxy": false,
        "accounts": [],
    });
    dir.write("config.json", teamclaude::js::stringify(&config));
}

fn proxy_of(dir: &TempDir) -> Value {
    teamclaude::js::parse(&dir.read("config.json")).expect("a config of valid JSON")["proxy"].clone()
}

async fn client(dir: &TempDir, args: &[&str]) -> Finished {
    let mut command = command(dir);
    command.arg("client").args(args);
    let output = within("the command to exit", command.output()).await.expect("run the program");
    Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn code(run: &Finished) -> Option<i32> {
    run.status.code()
}

/// A server that answers every request with what `answer` says of the key presented, and remembers the requests.
async fn reload_server(answer: impl Fn(Option<&str>) -> (u16, Value) + 'static) -> (FakeUpstream, u16) {
    let server = FakeUpstream::start(move |req: &Received| {
        let (status, body) = answer(req.header("x-api-key"));
        Reply::json(status, &body)
    })
    .await;
    let port = server.url().rsplit(':').next().and_then(|p| p.trim_end_matches('/').parse().ok()).expect("a port");
    (server, port)
}

/// The keys the requests of `server` carried; none sent is the empty string.
fn keys(server: &FakeUpstream) -> Vec<String> {
    server.requests().iter().map(|r| r.header("x-api-key").unwrap_or("").to_string()).collect()
}

fn printed_key(stdout: &str) -> String {
    let after = stdout.split("Key (shown once): ").nth(1).unwrap_or_else(|| panic!("no key printed:\n{stdout}"));
    after.split_whitespace().next().unwrap_or("").to_string()
}

fn spawned_config() -> Value {
    json!({
        "proxy": {"apiKey": "shared-secret"},
        "upstream": "http://127.0.0.1:9",
        "upstreamProxy": false,
        "accounts": [{"name": "api", "type": "apikey", "apiKey": "k1"}],
    })
}

// js: cli-client.test.js:258
#[tokio::test(flavor = "local")]
async fn client_list_reads_status_keylessly_when_no_full_scope_credential_exists() {
    let config = |_| {
        json!({
            "proxy": {"clientKeys": [
                {"name": "agent", "key": "tc-inference-key-long-enough", "scope": "inference", "weeklyUsd": 5},
            ]},
            "upstream": "http://127.0.0.1:9",
            "upstreamProxy": false,
            "accounts": [{"name": "api", "type": "apikey", "apiKey": "k1"}],
        })
    };
    // Readiness is asked for without a key, which this server answers on loopback.
    let mut server = spawn_server(config, SpawnOptions::default()).await;
    let res = client(&server.dir, &["list", "--json"]).await;
    server.stop().await;
    assert_eq!(code(&res), Some(0), "{}", res.stderr);
    let rows = teamclaude::js::parse(&res.stdout).expect("JSON");
    assert_eq!(rows[0]["weeklyUsd"], 5);
    assert_eq!(rows[0]["spentUsd"], 0, "a keyless loopback status read answered");
    assert!(rows[0]["lastUsed"].is_null(), "reachable but never used");
}

// js: cli-client.test.js:316
#[tokio::test(flavor = "local")]
async fn client_rotate_replaces_the_key_keeps_every_other_field_and_reloads_a_running_server() {
    let mut server = spawn_server(|_| spawned_config(), SpawnOptions::default()).await;
    let added = client(&server.dir, &["add", "agent", "--scope", "full", "--note", "ops"]).await;
    assert_eq!(code(&added), Some(0), "{}", added.stderr);
    let old_key = printed_key(&added.stdout);
    let before = proxy_of(&server.dir)["clientKeys"][0].clone();
    assert_eq!(before["key"], old_key.as_str());

    let remote = |key: &str| {
        let key = key.to_string();
        let port = server.port;
        async move {
            let headers = [("x-api-key", key.as_str()), ("x-forwarded-for", "203.0.113.7")];
            send(port, "GET", "/teamclaude/status", &headers, b"").await.expect("an answer").status
        }
    };
    assert_eq!(remote(&old_key).await, 200);

    let rotated = client(&server.dir, &["rotate", "agent"]).await;
    assert_eq!(code(&rotated), Some(0), "{}", rotated.stderr);
    let new_key = printed_key(&rotated.stdout);
    let after = proxy_of(&server.dir)["clientKeys"][0].clone();
    assert_eq!(
        (&after["name"], &after["key"], &after["scope"], &after["note"], &after["createdAt"]),
        (&json!("agent"), &json!(new_key), &json!("full"), &json!("ops"), &before["createdAt"])
    );
    let rotated_at = after["rotatedAt"].as_str().unwrap_or_default();
    assert!(!teamclaude::js::date::parse(rotated_at).is_nan(), "{after}");
    assert_ne!(new_key, old_key);
    assert!(rotated.stdout.contains("Reloaded running server"), "{}", rotated.stdout);
    assert_eq!(remote(&old_key).await, 401);
    assert_eq!(remote(&new_key).await, 200);
    server.stop().await;
}

// js: cli-client.test.js:546
#[tokio::test(flavor = "local")]
async fn client_add_reloads_with_a_full_scope_client_key_never_an_inference_scoped_one() {
    let (server, port) = reload_server(|key| (if key == Some("full-key") { 200 } else { 403 }, json!({}))).await;
    let dir = TempDir::new();
    let client_keys = json!([
        {"name": "agent", "key": "agent-key", "scope": "inference"},
        {"name": "typo", "key": "typo-key", "scope": "ful"},
        {"name": "ops", "key": "full-key", "scope": "full"},
    ]);
    write_config(&dir, port, None, client_keys);
    let res = client(&dir, &["add", "new-client"]).await;
    assert_eq!(code(&res), Some(0), "{}", res.stderr);
    assert_eq!(keys(&server), ["full-key"]);
}

// js: cli-client.test.js:570
#[tokio::test(flavor = "local")]
async fn client_add_reloads_a_running_server_with_the_shared_proxy_key() {
    let (server, port) = reload_server(|_| (200, json!({}))).await;
    let dir = TempDir::new();
    write_config(&dir, port, Some("shared-secret"), json!([]));
    let res = client(&dir, &["add", "mob"]).await;
    assert_eq!(code(&res), Some(0), "{}", res.stderr);
    let seen: Vec<_> = server.requests().iter().map(|r| (r.method.clone(), r.path.clone())).collect();
    assert_eq!(seen, [("POST".into(), "/teamclaude/reload".into())]);
    assert_eq!(keys(&server), ["shared-secret"]);
    assert!(res.stdout.contains("Reloaded running server"), "{}", res.stdout);
}

// js: cli-client.test.js:587
#[tokio::test(flavor = "local")]
async fn client_add_authenticates_the_reload_with_an_existing_client_key_without_a_shared_one() {
    let (server, port) = reload_server(|key| (if key == Some("existing-key") { 200 } else { 401 }, json!({}))).await;
    let dir = TempDir::new();
    write_config(&dir, port, None, json!([{"name": "existing", "key": "existing-key"}]));
    let res = client(&dir, &["add", "new-client"]).await;
    assert_eq!(code(&res), Some(0), "{}", res.stderr);
    assert_eq!(keys(&server), ["existing-key"]);
}

// js: cli-client.test.js:625
#[tokio::test(flavor = "local")]
async fn client_add_reloads_with_a_key_the_server_reads_as_full_scope() {
    // The server takes the first client key of a value, so one an inference entry shares is refused.
    let cases = [
        (
            Some("dup-key"),
            json!([{"name": "agent", "key": "dup-key", "scope": "inference"}, {"name": "ops", "key": "full-key"}]),
        ),
        (
            None,
            json!([
                {"name": "agent", "key": "dup-key", "scope": "inference"},
                {"name": "ops-old", "key": "dup-key", "scope": "full"},
                {"name": "ops", "key": "full-key"},
            ]),
        ),
    ];
    for (api_key, client_keys) in cases {
        let (server, port) = reload_server(|key| (if key == Some("full-key") { 200 } else { 403 }, json!({}))).await;
        let dir = TempDir::new();
        write_config(&dir, port, api_key, client_keys);
        let res = client(&dir, &["add", "new-client"]).await;
        assert_eq!(code(&res), Some(0), "{}", res.stderr);
        assert_eq!(keys(&server), ["full-key"]);
    }
}

// js: cli-client.test.js:643
#[tokio::test(flavor = "local")]
async fn a_failed_keyless_reload_that_is_not_a_refusal_is_not_blamed_on_the_key() {
    let (_server, port) = reload_server(|_| (500, json!({"error": "reload crashed"}))).await;
    let dir = TempDir::new();
    write_config(&dir, port, None, json!([{"name": "agent", "key": "agent-key", "scope": "inference"}]));
    let res = client(&dir, &["add", "new-client"]).await;
    assert_eq!(code(&res), Some(1));
    assert!(res.stderr.contains("not reloaded: reload crashed"), "{}", res.stderr);
    assert!(res.stderr.contains("old keys and settings"), "{}", res.stderr);
    assert!(!res.stderr.contains("control plane"), "{}", res.stderr);
}

// js: cli-client.test.js:663
#[tokio::test(flavor = "local")]
async fn client_add_says_so_plainly_when_no_configured_key_may_reload_the_server() {
    let (server, port) = reload_server(|_| (401, json!({"error": "Invalid proxy API key"}))).await;
    let dir = TempDir::new();
    write_config(&dir, port, Some("dup-key"), json!([{"name": "agent", "key": "dup-key", "scope": "inference"}]));
    let res = client(&dir, &["add", "new-client"]).await;
    assert_eq!(code(&res), Some(1));
    assert_eq!(keys(&server), [""], "no inference key is presented to the control plane");
    let said = "saved, but the running server was not reloaded: the server refused a keyless reload (Invalid proxy API key): no configured key may reach the control plane";
    assert!(res.stderr.contains(said), "{}", res.stderr);
    assert_eq!(proxy_of(&dir)["clientKeys"].as_array().map(Vec::len), Some(2), "the mutation itself landed");
}

// js: cli-client.test.js:685
#[tokio::test(flavor = "local")]
async fn a_client_mutation_reports_a_reload_failure_of_the_running_server() {
    let (_server, port) = reload_server(|_| (500, json!({"error": "reload rejected"}))).await;
    let dir = TempDir::new();
    write_config(&dir, port, Some("shared-secret"), json!([]));
    let res = client(&dir, &["add", "mob"]).await;
    assert_eq!(code(&res), Some(1));
    assert!(res.stderr.contains("reload rejected"), "{}", res.stderr);
    assert!(res.stderr.contains("saved"), "{}", res.stderr);
}

// js: cli-client.test.js:700
#[tokio::test(flavor = "local")]
async fn a_failed_rotate_says_the_old_key_stays_accepted() {
    let (_server, port) = reload_server(|_| (500, json!({"error": "reload rejected"}))).await;
    let dir = TempDir::new();
    write_config(&dir, port, Some("shared-secret"), json!([{"name": "agent", "key": "old-key"}]));
    let res = client(&dir, &["rotate", "agent"]).await;
    assert_eq!(code(&res), Some(1));
    assert!(res.stderr.contains("saved"), "{}", res.stderr);
    assert!(res.stderr.contains("old key stays accepted until then"), "{}", res.stderr);
}

// js: cli-client.test.js:718
#[tokio::test(flavor = "local")]
async fn concurrent_client_adds_preserve_every_successful_mutation() {
    let dir = Rc::new(TempDir::new());
    write_config(&dir, 3, Some("shared-secret"), json!([]));
    const NAMES: [&str; 4] = ["client-0", "client-1", "client-2", "client-3"];
    let results: Rc<RefCell<Vec<Finished>>> = Rc::default();
    let tasks: Vec<_> = NAMES
        .iter()
        .map(|name| {
            let (dir, results) = (dir.clone(), results.clone());
            tokio::task::spawn_local(async move {
                let res = client(&dir, &["add", *name]).await;
                results.borrow_mut().push(res);
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("a client add");
    }
    for res in results.borrow().iter() {
        assert_eq!(code(res), Some(0), "{}", res.stderr);
    }
    let entries = proxy_of(&dir)["clientKeys"].clone();
    let mut added: Vec<&str> = entries.as_array().into_iter().flatten().filter_map(|e| e["name"].as_str()).collect();
    added.sort_unstable();
    assert_eq!(added, NAMES);
}

// js: cli-client.test.js:749
#[tokio::test(flavor = "local")]
async fn the_top_level_help_documents_client_key_management() {
    let dir = TempDir::new();
    write_config(&dir, 3, Some("shared-secret"), json!([]));
    let output = command(&dir).arg("help").output().await.expect("run the program");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    let line = stdout.lines().find(|l| l.trim_start().starts_with("client <sub>")).unwrap_or_default();
    assert!(line.contains("Manage per-client proxy keys: add | list | rotate | set | remove"), "{stdout}");
}

// js: cli-client.test.js:782
#[tokio::test(flavor = "local")]
async fn a_mutation_does_not_hang_when_the_reload_endpoint_never_answers() {
    // It accepts, and never says anything.
    let silent = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = silent.local_addr().expect("its address").port();
    let held = tokio::task::spawn_local(async move {
        let mut open = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            open.push(socket);
        }
    });
    let dir = TempDir::new();
    write_config(&dir, port, Some("shared-secret"), json!([]));
    // `within` fails the test if the command hangs.
    let res = client(&dir, &["add", "wedged"]).await;
    held.abort();
    assert_eq!(code(&res), Some(1), "a reload that never answers fails the command");
}
