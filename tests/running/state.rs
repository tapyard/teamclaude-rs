//! What is kept over a restart and beside the config: the affinity, the usage history.

use serde_json::{Value, json};

use super::support::{FakeUpstream, Gate, Reply, ServerProcess, SpawnOptions, TempDir, get, post, within};
use super::{api_key, ask, edit_and_reload, said, serve, serve_in, status};

const STATE: &str = "config.state.json";
const KEY: (&str, &str) = ("x-api-key", "test-key");

fn accounts(ids: &[&str]) -> Value {
    let account = |id: &&str| json!({"id": id, "name": id, "type": "apikey", "apiKey": format!("synthetic-{id}")});
    ids.iter().map(account).collect()
}

fn affinity(dir: &TempDir) -> Value {
    teamclaude::js::parse(&dir.read(STATE)).unwrap()["affinity"].clone()
}

/// A request of the session `client`; which key served it.
async fn turn(server: &ServerProcess, path: &str, opening: &str, thread: Option<Value>) -> String {
    let mut body =
        json!({"model": "claude-opus-5", "messages": [{"role": "user", "content": opening}], "max_tokens": 1});
    if let Some(thread) = thread {
        body["thread"] = thread;
    }
    let answer = post(server.port, path, &[KEY, ("x-claude-code-session-id", "client")], &body).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    answer.json()["key"].as_str().unwrap().to_string()
}

fn take_dir(server: &mut ServerProcess) -> TempDir {
    std::mem::take(&mut server.dir)
}

// js: affinity-startup.test.js:29
#[tokio::test(flavor = "local")]
async fn conversations_keep_their_accounts_over_a_restart_when_asked_to() {
    let gate = Gate::new();
    let hold = gate.clone();
    let upstream = FakeUpstream::start(move |req| {
        let answer = json!({"id": "msg_synthetic", "type": "message", "role": "assistant", "content": [],
            "key": req.header("x-api-key")});
        if req.json()["thread"].is_null() {
            return Reply::json(200, &answer);
        }
        let body = answer.to_string();
        let head =
            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n", body.len());
        Reply::raw("").wait(&hold).then_raw(head + &body)
    })
    .await;
    let config = |order: &[&str]| {
        json!({"proxy": {"apiKey": "test-key", "drainTimeoutSeconds": 30}, "upstream": upstream.url(), "messageThreads": true,
            "persistSessionAffinity": true, "distributeSessions": true, "quotaProbeSeconds": 0, "accounts": accounts(order)})
    };
    let mut server = serve(config(&["a", "b", "c"])).await;
    assert_eq!(turn(&server, "/v1/messages", "beta", None).await, "synthetic-a");
    assert_eq!(turn(&server, "/v1/messages", "alpha", None).await, "synthetic-b");
    assert_eq!(server.stop().await.code(), Some(0));
    let dir = take_dir(&mut server);
    assert_eq!(affinity(&dir)["sessions"].as_array().unwrap().len(), 2);

    let mut server = serve_in(dir, config(&["a", "c", "b"]), SpawnOptions::default()).await;
    assert_eq!(turn(&server, "/v1/messages", "alpha", None).await, "synthetic-b");
    let pin = json!({"sessionId": "client", "account": "a"});
    assert_eq!(post(server.port, "/teamclaude/session-pin", &[KEY], &pin).await.status, 200);
    assert_eq!(turn(&server, "/v1/messages", "alpha", None).await, "synthetic-a");
    assert_eq!(turn(&server, "/tc-acct/c/v1/messages", "alpha", None).await, "synthetic-c");

    // A reload does not turn the setting off. The answer that names the thread comes after the first save of the stop,
    // so only the save after the drain can hold it.
    edit_and_reload(&server, |c| c["persistSessionAffinity"] = json!(false)).await;
    let before = upstream.requests().len();
    let late = turn(&server, "/v1/messages", "late-thread", Some(json!({"type": "create"})));
    let stop = async {
        upstream.received(before + 1).await;
        server.signal("TERM");
        said(&server, "[TeamClaude] Draining:").await;
        let early = affinity(&server.dir);
        assert!(early["sessions"].as_array().unwrap().iter().all(|s| s["threads"] == json!([])), "{early}");
        gate.open();
    };
    tokio::join!(late, stop);
    within("the server ends", server.exited()).await;
    let last = affinity(&server.dir);
    let knows = |s: &Value| s["threads"].as_array().unwrap().contains(&json!("msg_synthetic"));
    assert!(last["sessions"].as_array().unwrap().iter().any(knows), "{last}");
}

// js: affinity-startup.test.js:99
#[tokio::test(flavor = "local")]
async fn without_a_literal_true_the_affinity_is_neither_read_nor_kept() {
    assert_eq!(teamclaude::config::create_default_config()["persistSessionAffinity"], false);
    for flag in [None, Some(json!(false)), Some(json!("true"))] {
        let dir = TempDir::new();
        let now = teamclaude::clock::now_ms();
        let pin = json!({"bucket": "unified7d", "account": {"id": "b", "provider": "anthropic"}, "at": now - 1.0});
        let session = json!({"key": "seed", "sessionId": null, "conversation": null, "lastSeen": now, "pins": [pin], "threads": []});
        let seeded = json!({"quota": {}, "affinity": {"version": 1, "sessions": [session]}});
        dir.write(STATE, seeded.to_string());
        let mut config = json!({"proxy": {"apiKey": "test-key"}, "accounts": accounts(&["a", "b", "c"])});
        if let Some(flag) = flag {
            config["persistSessionAffinity"] = flag;
        }
        let mut server = serve_in(dir, config, SpawnOptions::default()).await;
        assert_eq!(status(&server).await["sessions"]["known"], 0);
        server.stop().await;
        assert_eq!(teamclaude::js::parse(&server.dir.read(STATE)).unwrap().get("affinity"), None);
    }
}

// js: affinity-startup.test.js:118
#[tokio::test(flavor = "local")]
async fn a_state_that_cannot_be_used_does_not_keep_the_server_down() {
    for contents in [None, Some("{broken"), Some(r#"{"affinity":{"version":9,"sessions":[]}}"#)] {
        let dir = TempDir::new();
        if let Some(contents) = contents {
            dir.write(STATE, contents);
        }
        let config =
            json!({"proxy": {"apiKey": "test-key"}, "persistSessionAffinity": true, "accounts": accounts(&["a"])});
        let mut server = serve_in(dir, config, SpawnOptions::default()).await;
        server.stop().await;
        assert_eq!(affinity(&server.dir), json!({"version": 1, "sessions": []}), "{contents:?}");
    }
}

async fn one_request_then_usage(history: Option<bool>) -> (ServerProcess, Value) {
    let usage =
        json!({"type": "message", "model": "m", "content": [], "usage": {"input_tokens": 3, "output_tokens": 5}});
    let upstream = FakeUpstream::start(move |_| Reply::json(200, &usage)).await;
    let mut config = json!({"proxy": {"apiKey": "tc-test"}, "upstream": upstream.url(), "accounts": [api_key("a@example.com", "k1")]});
    if let Some(on) = history {
        config["proxy"]["usageHistory"] = json!(on);
    }
    let server = serve(config).await;
    assert_eq!(ask(&server, "m").await.status, 200);
    let usage = get(server.port, "/teamclaude/usage?window=5h", &[]).await.json();
    (server, usage)
}

// js: usage-history-config.test.js:56
#[tokio::test(flavor = "local")]
async fn without_the_setting_no_usage_history_is_kept() {
    let (server, usage) = one_request_then_usage(None).await;
    assert_eq!((&usage["available"], &usage["totals"]["requests"]), (&json!(false), &json!(0)));
    assert!(!server.dir.join("config.usage.db").exists());
}

// js: usage-history-config.test.js:65
#[tokio::test(flavor = "local")]
async fn the_usage_history_holds_a_request() {
    let (_server, usage) = one_request_then_usage(Some(true)).await;
    let totals = &usage["totals"];
    assert_eq!(usage["available"], true);
    assert_eq!((&totals["requests"], &totals["input"], &totals["output"]), (&json!(1), &json!(3), &json!(5)));
}
