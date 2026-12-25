//! The program itself: `teamclaude server --headless` in front of a fake upstream.

mod support;

use serde_json::json;
use support::{FakeUpstream, RawClient, Reply, SpawnOptions, TempDir, get, spawn_server};

fn sse(text: &str) -> serde_json::Value {
    json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": text}})
}

#[tokio::test(flavor = "local")]
async fn a_message_streams_through_the_running_program() {
    let gate = support::Gate::new();
    let rest = gate.clone();
    let upstream =
        FakeUpstream::start(move |_| Reply::sse().event(&sse("one")).wait(&rest).event(&sse("two")).end()).await;
    let url = upstream.url();
    let config = move |_| {
        json!({
            "proxy": {"apiKey": "tc-test"},
            "upstream": url,
            "accounts": [
                {"name": "off", "type": "apikey", "apiKey": "sk-off", "disabled": true},
                {"name": "work", "type": "oauth", "accessToken": "at-work"},
            ],
        })
    };
    let mut server = spawn_server(config, SpawnOptions::default()).await;
    let status = get(server.port, "/teamclaude/status", &[("x-api-key", "tc-test")]).await.json();
    assert_eq!(status["server"]["pid"], server.pid);
    assert_eq!(status["accounts"][1]["name"], "work");

    let mut client = RawClient::connect(server.port).await;
    let body = br#"{"model":"claude-x","stream":true,"messages":[]}"#;
    client
        .request("POST", "/v1/messages", &[("x-api-key", "tc-test"), ("content-type", "application/json")], body)
        .await;
    let head = client.read_until("\"one\"").await;
    assert!(head.starts_with("HTTP/1.1 200 ") && head.contains("content-type: text/event-stream"), "{head}");
    gate.open();
    client.read_until("\"two\"").await;
    let seen = &upstream.requests()[0];
    assert_eq!((seen.header("authorization"), seen.header("x-api-key")), (Some("Bearer at-work"), None));
    assert_eq!(seen.body, &body[..]);

    let exit = server.stop().await;
    assert_eq!(exit.code(), Some(0), "{}", server.output());
    assert!(server.output().contains(&format!("  Bind:       127.0.0.1:{} (localhost only)", server.port)));
    assert!(server.output().contains("[TeamClaude] Shutting down..."));
}

#[tokio::test(flavor = "local")]
async fn commands_print_and_exit_as_expected() {
    let dir = TempDir::new();
    let version = support::spawn::run(&dir, &["version"]).await;
    // The first line is the version alone: scripts read it.
    assert_eq!(
        (version.status.code(), version.stdout.as_str()),
        (Some(0), concat!(env!("CARGO_PKG_VERSION"), "\n", "teamclaude-rs, a port of TeamClaude 1.1.34\n"))
    );
    let unknown = support::spawn::run(&dir, &["nonsense"]).await;
    assert_eq!(unknown.status.code(), Some(1));
    assert!(unknown.stderr.starts_with("Unknown command: nonsense\n"));
    // The first run writes a config and says what is missing.
    let empty = support::spawn::run(&dir, &["server", "--headless"]).await;
    assert_eq!(empty.status.code(), Some(1));
    assert!(empty.stdout.starts_with("Created config at ") && empty.stderr.starts_with("No accounts configured.\n"));
}
