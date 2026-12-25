//! What runs beside the requests: the schedule of the warm-up, the MCP tools, the local model, the activity log, the
//! store of credentials.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;

use serde_json::{Value, json};
use teamrouter::callback_auth::CALLBACK_PHISHING_WARNING;
use teamrouter::clock::now_ms;
use teamrouter::js::date;
use teamrouter::warmup_schedule::create_rolling_warmup_schedule;

use super::support::{FakeUpstream, Reply, SpawnOptions, TempDir, closed_port, eventually, get, post, send};
use super::{api_key, edit, edit_and_reload, on_disk, reload, remove, said, serve, serve_in, serve_with, status};

const DAY: f64 = 86_400_000.0;

fn with_schedule(schedule: Value) -> Value {
    json!({"proxy": {"apiKey": "tc-test"}, "upstream": "https://api.anthropic.com", "autoUpdate": false,
        "switchThreshold": 0.98, "accounts": [api_key("test", "sk-test")], "warmupSchedule": schedule})
}

async fn warmup(port: u16) -> Value {
    let answer = get(port, "/teamrouter/quota", &[]).await;
    assert_eq!(answer.status, 200);
    answer.json()["warmup"].clone()
}

fn moment(value: &Value) -> f64 {
    date::parse(value.as_str().unwrap_or_default())
}

// js: server-warmup-schedule.test.js:44
#[tokio::test(flavor = "local")]
async fn a_saved_reset_schedule_is_taken_up_and_shown() {
    let server = serve(with_schedule(json!({"resetTime": "15:30", "timezone": "Europe/Moscow"}))).await;
    let shown = warmup(server.port).await;
    for (key, value) in
        [("mode", "reset"), ("timezone", "Europe/Moscow"), ("resetTime", "15:30"), ("missedRunPolicy", "skip")]
    {
        assert_eq!(shown[key], value, "{key}");
    }
    assert!(moment(&shown["nextWarmupAt"]) > now_ms(), "{shown}");
}

// js: server-warmup-schedule.test.js:59
#[tokio::test(flavor = "local")]
async fn a_saved_rolling_schedule_is_taken_up_with_its_cadence() {
    let anchor = "2030-09-01T12:30:00.000Z";
    let schedule =
        json!({"mode": "rolling", "resetTime": "15:30", "timezone": "Europe/Moscow", "anchorResetAt": anchor});
    let server = serve(with_schedule(schedule)).await;
    let shown = warmup(server.port).await;
    for (key, value) in [
        ("mode", json!("rolling")),
        ("anchorResetAt", json!(anchor)),
        ("cadenceSeconds", json!(18_000)),
        ("windowSeconds", json!(18_000)),
        ("nearResetToleranceSeconds", json!(120)),
        ("postResetBufferSeconds", json!(10)),
        ("missedRunPolicy", json!("skip")),
    ] {
        assert_eq!(shown[key], value, "{key}");
    }
    assert_eq!(moment(&shown["nextTargetResetAt"]) - moment(&shown["nextWarmupAt"]), 18_000_000.0);
}

// js: server-warmup-schedule.test.js:108
#[tokio::test(flavor = "local")]
async fn a_schedule_that_cannot_be_read_fails_the_reload_and_leaves_the_old_one() {
    let server = serve(with_schedule(json!({"resetTime": "15:30", "timezone": "Europe/Moscow"}))).await;
    edit(&server, |c| c["warmupSchedule"]["timezone"] = json!("Moscow"));
    let refused = post(server.port, "/teamrouter/reload", &[("x-api-key", "tc-test")], &json!({})).await;
    assert_eq!(refused.status, 500);
    let shown = warmup(server.port).await;
    assert_eq!((&shown["timezone"], &shown["resetTime"]), (&json!("Europe/Moscow"), &json!("15:30")));
}

// js: server-warmup-schedule.test.js:140
#[tokio::test(flavor = "local")]
async fn a_reload_leaves_an_unchanged_schedule_running() {
    let wanted = json!({"resetTime": "15:30", "timezone": "Europe/Moscow"});
    let schedule = create_rolling_warmup_schedule(&wanted, now_ms() + 6.0 * 3_600_000.0).unwrap();
    let moved = date::iso_string(moment(&schedule["anchorResetAt"]) + DAY);
    let server = serve(with_schedule(schedule)).await;
    reload(&server).await;
    edit_and_reload(&server, |c| c["warmupSchedule"]["anchorResetAt"] = json!(moved)).await;
    let next = status(&server).await["warm"]["nextWarmupAt"].as_str().unwrap().to_string();
    said(&server, &format!("Keep-warm scheduled for {next}")).await;
    assert_eq!(server.output().matches("Keep-warm scheduled for").count(), 2, "{}", server.output());
}

/// A request to the MCP endpoint; its status and result.
async fn rpc(port: u16, method: &str, params: Value) -> (u16, Value) {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let answer = post(port, "/teamrouter/mcp", &[], &body).await;
    let result = if answer.status == 200 { answer.json()["result"].clone() } else { Value::Null };
    (answer.status, result)
}

async fn tool(port: u16, name: &str, arguments: Value) -> Value {
    let (status, result) = rpc(port, "tools/call", json!({"name": name, "arguments": arguments})).await;
    assert_eq!(status, 200, "{name}");
    assert_ne!(result["isError"], true, "{name}: {result}");
    result["structuredContent"].clone()
}

fn names(listed: &Value) -> Vec<&str> {
    listed["accounts"].as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect()
}

fn named<'a>(listed: &'a Value, name: &str) -> &'a Value {
    listed["accounts"].as_array().unwrap().iter().find(|a| a["name"] == name).unwrap()
}

// js: mcp-e2e.test.js:29
#[tokio::test(flavor = "local")]
async fn the_mcp_tools_change_the_server_and_its_file() {
    let server = serve(json!({"proxy": {"apiKey": "tc-test", "mcp": "read"}, "switchThreshold": 0.98,
        "upstream": format!("http://127.0.0.1:{}", closed_port().await),
        "accounts": [api_key("a@example.com", "k1"), api_key("b@example.com", "k2"), api_key("c@example.com", "k3")]}))
    .await;
    let port = server.port;
    let count = async || rpc(port, "tools/list", json!({})).await.1["tools"].as_array().unwrap().len();
    assert_eq!(count().await, 3);
    edit_and_reload(&server, |c| c["proxy"]["mcp"] = json!("full")).await;
    assert!(count().await > 3);

    tool(port, "set_threshold", json!({"percent": 80})).await;
    assert_eq!(
        (&on_disk(&server)["switchThreshold"], &status(&server).await["switchThreshold"]),
        (&json!(0.8), &json!(0.8))
    );

    tool(port, "set_account_enabled", json!({"account": "b@example.com", "enabled": false})).await;
    tool(port, "set_account_priority", json!({"account": "c@example.com", "priority": -1})).await;
    for listed in [status(&server).await, on_disk(&server)] {
        assert_eq!(named(&listed, "b@example.com")["disabled"], true);
        assert_eq!(named(&listed, "c@example.com")["priority"], -1);
    }

    tool(port, "remove_account", json!({"account": "b@example.com"})).await;
    let kept = ["a@example.com", "c@example.com"];
    assert_eq!(names(&status(&server).await), kept);
    let saved = on_disk(&server);
    assert_eq!(names(&saved), kept);
    assert_eq!((&named(&saved, kept[0])["apiKey"], &saved["switchThreshold"]), (&json!("k1"), &json!(0.8)));
    // A save of accounts writes no resolved defaults into the file.
    let mut keys: Vec<&String> = saved.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["accounts", "proxy", "switchThreshold", "upstream", "upstreamProxy"]);

    tool(port, "reload_config", json!({})).await;
    assert_eq!(names(&status(&server).await), kept);
    let summary = tool(port, "get_status", json!({})).await;
    assert_eq!((names(&summary), &summary["server"]["port"]), (kept.to_vec(), &json!(port)));

    // Without a `proxy` section there is no `mcp` either.
    edit_and_reload(&server, |c| remove(c, "proxy")).await;
    assert_eq!(rpc(port, "ping", json!({})).await.0, 404);
}

/// The fake oxinfer (`src/local_ai/fake_oxinfer.sh`) turns into this: nothing in an ordinary run.
#[test]
fn fake_oxinfer_process() {
    let Some(dir) = std::env::var_os("FAKE_OXINFER_DIR").map(PathBuf::from) else { return };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    eprintln!("[API: http://127.0.0.1:{port}/v1 (OpenAI-compatible), Authorization: Bearer KEY]");
    for stream in listener.incoming().flatten() {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (mut path, mut length) = (String::new(), 0);
        for line in reader.by_ref().lines().map_while(Result::ok).take_while(|l| !l.is_empty()) {
            if path.is_empty() {
                path = line.split(' ').nth(1).unwrap_or_default().to_string();
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let answer = if path == "/health" {
            json!({"status": "ok", "degraded": false, "warnings": []})
        } else {
            let mut log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("requests")).unwrap();
            writeln!(log, "{path}").unwrap();
            json!({"id": "msg_local", "type": "message", "role": "assistant", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "hi from local"}], "usage": {"input_tokens": 1, "output_tokens": 1}})
        }
        .to_string();
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}",
            answer.len()
        );
        let _ = write!(&stream, "{head}\r\n\r\n{answer}");
    }
}

// js: local-ai-e2e.test.js:17
#[tokio::test(flavor = "local")]
async fn the_local_instance_starts_with_the_server_serves_its_model_and_ends_with_it() {
    let fake = TempDir::new();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/src/local_ai/fake_oxinfer.sh");
    std::os::unix::fs::symlink(script, fake.join("oxinfer")).unwrap();
    fake.write("test-binary", std::env::current_exe().unwrap().to_string_lossy().as_bytes());
    fake.write("test-name", "services::fake_oxinfer_process");
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({"id": "msg_upstream"}))).await;
    let local = json!({"name": "local", "type": "apikey", "localAI": true, "modelMap": {"local-qwen": "qwen"}});
    let mut server = serve(json!({"proxy": {"apiKey": "tc-test"}, "upstream": upstream.url(),
        "accounts": [api_key("a@example.com", "k1"), local],
        "localAI": {"enabled": true, "binary": fake.join("oxinfer"), "models": {"qwen": "Qwen/Qwen3-0.6B"}, "idleShutdownMinutes": 5}}))
    .await;
    let running = async {
        loop {
            let shown = status(&server).await;
            if shown["localAI"]["state"] == "running" {
                return shown;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let shown = super::support::within("the instance runs", running).await;
    let instance = &shown["localAI"];
    let pid = instance["pid"].as_i64().unwrap();
    assert!(pid > 0 && instance["port"].as_i64().unwrap() > 0 && instance["enabled"] == true);
    assert_eq!((&instance["idleShutdownMinutes"], &instance["models"]), (&json!(5), &json!(["qwen"])));
    assert!(!shown.to_string().contains("OXINFER_API_KEY"));

    let body = json!({"model": "local-qwen", "max_tokens": 5, "messages": []});
    let answer = post(server.port, "/v1/messages", &[("x-api-key", "tc-test")], &body).await;
    assert_eq!(answer.status, 200, "{}", server.output());
    assert_eq!(answer.json()["content"][0]["text"], "hi from local");
    assert_eq!((upstream.requests().len(), fake.read("requests").lines().count()), (0, 1));

    server.stop().await;
    let gone = || !std::path::Path::new(&format!("/proc/{pid}")).exists();
    eventually("the instance is gone", gone).await;
}

// js: codex-reset-strategy.test.js:700
#[tokio::test(flavor = "local")]
async fn a_line_of_the_redeemer_reaches_the_activity_log() {
    let dir = TempDir::new();
    let activity = dir.join("activity.log");
    let now = now_ms();
    let quota = json!({"unified7d": 1, "unified7dReset": now + DAY, "unified7dSeenAt": now});
    let state = json!({"quota": [{"provider": "codex", "accountId": "acct-a", "name": "a", "quota": quota}]});
    dir.write("config.state.json", state.to_string());
    let account = json!({"name": "a", "type": "oauth", "provider": "codex", "accountId": "acct-a", "accessToken": "t-a",
        "refreshToken": "r-a", "expiresAt": now + 3_600_000.0, "upstream": format!("http://127.0.0.1:{}", closed_port().await)});
    let config = json!({"proxy": {"apiKey": "tc-test"}, "autoRedeemResets": true, "autoRedeemMinDaysToReset": 3, "accounts": [account]});
    let args = vec!["--activity-log".into(), activity.to_string_lossy().into_owned()];
    let server = serve_in(dir, config, SpawnOptions { args, ..SpawnOptions::default() }).await;
    // The first request of a dry pool is a probe; the next one within its minute is refused.
    let headers = [("content-type", "application/json"), ("x-api-key", "tc-test")];
    let ask = || {
        send(server.port, "POST", "/backend-api/codex/responses", &headers, br#"{"model":"gpt-5.6-sol","input":[]}"#)
    };
    ask().await;
    assert_eq!(ask().await.unwrap().status, 429);
    let line = "Codex rate-limit reset on \"a\" skipped — natural weekly reset is ";
    said(&server, line).await;
    let written = || std::fs::read_to_string(&activity).is_ok_and(|text| text.contains(line));
    eventually("the activity log has the line", written).await;
    let text = std::fs::read_to_string(&activity).unwrap();
    let said = text.lines().find(|l| l.contains(line)).unwrap();
    assert!(said.contains("d away, under the 3d minimum") && !said.contains("[TeamRouter]"), "{said}");
}

// js: callback-phishing-warning.test.js:40
#[tokio::test(flavor = "local")]
async fn a_server_signed_in_to_callback_net_repeats_the_warning() {
    const CLIENT: &str = "oaap-test00-aaaa-bbbb-cccc-dddddddd";
    let dir = TempDir::new();
    let token = json!({"access_token": "at-1", "refresh_token": "rt-1", "client_id": CLIENT, "obtained_at": 1});
    dir.write("config.callback.json", token.to_string());
    let env = vec![
        // Nothing listens there: the sync fails and nothing leaves the machine.
        ("TEAMCLAUDE_CALLBACK_API_BASE".into(), format!("http://127.0.0.1:{}", closed_port().await)),
        ("TEAMCLAUDE_CALLBACK_CLIENT_ID".into(), CLIENT.into()),
    ];
    let config = json!({"proxy": {"apiKey": "tc-test"}, "accounts": [api_key("a", "k-a")]});
    let server = serve_in(dir, config, SpawnOptions { env, ..SpawnOptions::default() }).await;
    said(&server, "[TeamRouter] Signed in to callback.net: account tokens are synced").await;
    for line in CALLBACK_PHISHING_WARNING {
        said(&server, &format!("[TeamRouter] {line}")).await;
    }
}

#[tokio::test(flavor = "local")]
async fn the_activity_log_has_a_line_for_each_request_and_everything_printed() {
    let dir = TempDir::new();
    let activity = dir.join("activity.log");
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({"type": "message"}))).await;
    let args = vec!["--activity-log".into(), activity.to_string_lossy().into_owned()];
    let config = json!({"proxy": {"clientKeys": [{"name": "lap\u{1b}[2Jtop", "key": "tc-laptop"}]}, "upstream": upstream.url(),
        "accounts": [api_key("work", "k1")]});
    let server = serve_with(config, SpawnOptions { args, env: vec![("TZ".into(), "UTC".into())] }).await;
    let body = json!({"model": "claude-x", "messages": [], "output_config": {"effort": "high"}});
    let headers = [("x-api-key", "tc-laptop"), ("x-claude-code-session-id", "abcdef-123")];
    let answer = post(server.port, "/tc-acct/work/v1/messages", &headers, &body).await;
    assert_eq!(answer.status, 200);
    let line = " [lap top] abcdef POST /v1/messages (claude-x·high) → work [pin] (200, ";
    let written = || std::fs::read_to_string(&activity).is_ok_and(|text| text.contains(line));
    super::support::eventually("the request is logged", written).await;
    let text = std::fs::read_to_string(&activity).unwrap();
    assert!(text.lines().all(|l| l.as_bytes().get(2) == Some(&b':') && l.get(8..10) == Some("  ")), "{text}");
    assert!(text.contains("  TeamRouter Proxy\n"), "{text}");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&activity).unwrap().permissions().mode() & 0o777, 0o600);
}
