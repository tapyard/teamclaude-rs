//! `cordon`, `uncordon`, `release` and `warmup` against the running program: what a command writes, the server takes
//! up by its reload (`account-cordon-server.test.js`, `server-warmup-schedule.test.js`).
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod cli_common;
mod support;

use cli_common::{Input, code, read_config, run_with};
use serde_json::{Value, json};
use support::spawn::{ServerProcess, spawn_server_in};
use support::{FakeUpstream, Reply, SpawnOptions, TempDir, get, send, spawn_server};

const SESSION: &str = "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";

/// Run a command against this server's config; its stdout.
async fn cli(dir: &TempDir, args: &[&str]) -> String {
    let finished = run_with(dir, args, &[], Input::None).await;
    assert_eq!(code(&finished), 0, "{args:?}: {}", finished.stderr);
    finished.stdout
}

fn two_accounts(upstream: &str) -> impl Fn(u16) -> Value {
    let upstream = upstream.to_string();
    move |_| {
        json!({
            "proxy": {"apiKey": "tc-test"},
            "upstream": upstream,
            "upstreamProxy": false,
            "accounts": [
                {"name": "work", "type": "apikey", "apiKey": "k-work"},
                {"name": "personal", "type": "apikey", "apiKey": "k-personal"},
            ],
        })
    }
}

async fn upstream() -> FakeUpstream {
    FakeUpstream::start(|_| Reply::json(200, &json!({}))).await
}

/// Send a message of one session; the key of the account that served it.
async fn post(server: &ServerProcess, upstream: &FakeUpstream, first: &str) -> String {
    let body = json!({"model": "claude-opus-5", "messages": [{"role": "user", "content": first}]});
    let headers =
        [("content-type", "application/json"), ("x-api-key", "tc-test"), ("x-claude-code-session-id", SESSION)];
    let response = send(server.port, "POST", "/v1/messages", &headers, body.to_string().as_bytes()).await;
    assert_eq!(response.unwrap().status, 200);
    let served = upstream.requests();
    served.last().unwrap().header("x-api-key").unwrap().to_string()
}

async fn accounts(server: &ServerProcess) -> Vec<Value> {
    let status = get(server.port, "/teamclaude/status", &[("x-api-key", "tc-test")]).await.json();
    status["accounts"].as_array().unwrap().clone()
}

async fn cordons(server: &ServerProcess) -> Vec<Value> {
    accounts(server).await.iter().map(|a| json!([a["name"], a["cordoned"]])).collect()
}

// js: account-cordon-server.test.js:36
#[tokio::test(flavor = "local")]
async fn a_cordon_is_applied_live_keeps_the_conversation_and_survives_a_restart() {
    let upstream = upstream().await;
    let mut server = spawn_server(two_accounts(&upstream.url()), SpawnOptions::default()).await;
    assert_eq!(post(&server, &upstream, "the running one").await, "k-work");

    let out = cli(&server.dir, &["cordon", "work"]).await;
    assert!(out.contains("Cordoned account \"work\": no new conversations go to it"), "{out}");
    assert_eq!(read_config(&server.dir)["accounts"][0]["cordoned"], true);
    let rows = accounts(&server).await;
    assert_eq!(
        (&rows[0]["cordoned"], &rows[0]["cordonRemaining"], &rows[1]["cordoned"]),
        (&json!(true), &json!(1), &json!(false))
    );
    assert!(rows[1].get("cordonRemaining").is_none());

    assert_eq!(post(&server, &upstream, "the running one").await, "k-work", "the conversation on it stays");
    assert_eq!(post(&server, &upstream, "a new one").await, "k-personal", "nothing new goes to it");

    // A pinned launch naming it is new work, refused before anything starts, in any spelling the proxy would take.
    for pin in ["work", "WORK"] {
        let finished = run_with(&server.dir, &["run"], &[("TC_ACCT", pin)], Input::None).await;
        assert_eq!(code(&finished), 1);
        let errors = &finished.stderr;
        assert!(errors.contains("is cordoned: it takes no new conversations"), "{errors}");
    }

    // The flag is the config's, so a restart keeps it.
    server.stop().await;
    let saved = read_config(&server.dir);
    let ServerProcess { dir, .. } = server;
    let mut server = spawn_server_in(dir, |_| saved.clone(), SpawnOptions::default()).await;
    assert_eq!(cordons(&server).await, [json!(["work", true]), json!(["personal", false])]);
    assert_eq!(post(&server, &upstream, "another new one").await, "k-personal");

    let out = cli(&server.dir, &["uncordon", "work"]).await;
    assert!(out.contains("Uncordoned account \"work\""), "{out}");
    assert!(read_config(&server.dir)["accounts"][0].get("cordoned").is_none());
    assert_eq!(cordons(&server).await, [json!(["work", false]), json!(["personal", false])]);
    server.stop().await;
}

// js: account-cordon-server.test.js:102
#[tokio::test(flavor = "local")]
async fn release_empties_the_pins_on_an_account_and_keeps_it_in_service() {
    let upstream = upstream().await;
    let mut server = spawn_server(two_accounts(&upstream.url()), SpawnOptions::default()).await;
    post(&server, &upstream, "the running one").await;
    assert_eq!(accounts(&server).await[0]["knownSessions"], 1);

    let out = cli(&server.dir, &["release", "work"]).await;
    assert!(out.contains("Released 1 conversation pinned to \"work\""), "{out}");
    let after = accounts(&server).await[0].clone();
    assert_eq!((&after["knownSessions"], &after["disabled"]), (&json!(0), &json!(false)));
    server.stop().await;
}

async fn api_key_server() -> ServerProcess {
    let config = |_| {
        json!({
            "proxy": {"apiKey": "tc-test"},
            "upstream": "https://api.anthropic.com",
            "upstreamProxy": false,
            "autoUpdate": false,
            "switchThreshold": 0.98,
            "accounts": [{"name": "test", "type": "apikey", "apiKey": "sk-test"}],
        })
    };
    spawn_server(config, SpawnOptions::default()).await
}

async fn warmup_quota(server: &ServerProcess) -> Value {
    get(server.port, "/teamclaude/quota", &[]).await.json()["warmup"].clone()
}

// js: server-warmup-schedule.test.js:79
#[tokio::test(flavor = "local")]
async fn warmup_reset_reloads_a_running_server_with_the_schedule() {
    let mut server = api_key_server().await;
    cli(&server.dir, &["warmup", "reset", "15:30", "--timezone", "Europe/Moscow"]).await;
    let warmup = warmup_quota(&server).await;
    assert_eq!((&warmup["mode"], &warmup["resetTime"]), (&json!("reset"), &json!("15:30")));
    server.stop().await;
}

// js: server-warmup-schedule.test.js:92
#[tokio::test(flavor = "local")]
async fn warmup_rolling_reloads_a_running_server_keeping_the_anchor() {
    let mut server = api_key_server().await;
    cli(&server.dir, &["warmup", "rolling", "15:30", "--timezone", "Europe/Moscow"]).await;
    let saved = read_config(&server.dir);
    let warmup = warmup_quota(&server).await;
    assert_eq!(warmup["mode"], "rolling");
    assert_eq!(warmup["anchorResetAt"], saved["warmupSchedule"]["anchorResetAt"]);
    assert_eq!(warmup["cadenceSeconds"], 18_000);
    let at = |key: &str| teamclaude::js::date::parse(warmup[key].as_str().unwrap_or(""));
    assert_eq!(at("nextTargetResetAt") - at("nextWarmupAt"), 18_000_000.0);
    server.stop().await;
}
