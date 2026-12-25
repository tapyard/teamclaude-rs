//! The path of a request that goes out on the client's own login, from the listener through `relay.rs`; the start of
//! the server around it.

use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};

use super::kit::*;
use super::scopes::{inference_only, scope_401, scope_403, scoped};
use crate::env;
use crate::forward_target::allow_loopback_forward;
use crate::support::{TempDir, closed_port};

const OWN: (&str, &str) = ("authorization", "Bearer client-own-token");
const KEY: (&str, &str) = ("x-api-key", "k");

/// What an upstream saw of a request that must not carry anything of ours.
fn assert_own(sent: &Received) {
    assert_eq!((sent.header("authorization"), sent.header("x-api-key")), (Some(OWN.1), None), "{}", sent.path);
}

/// A proxy with one login, whose token must not appear on these paths.
async fn fleet(upstream: &FakeUpstream, proxy: Value) -> Proxy {
    Proxy::start(&pool(json!([oauth("a", json!({}))])), &upstream.url(), json!({"proxy": proxy})).await
}

// ── Paths of the client's own ────────────────────────────────

// js: privacy-consents-relay.test.js:91
// js: privacy-consents-relay.test.js:107
// js: privacy-consents-relay.test.js:118
// js: privacy-consents-relay.test.js:157
#[tokio::test(flavor = "local")]
async fn privacy_consents_are_the_clients_in_every_mode_and_under_a_pin() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({"show": false}))).await;
    let pooled = json!({"apiKey": "k", "controlPlane": "pool"});
    let tunnel = Proxy::tunnel(&pool(json!([oauth("a", json!({}))])), &upstream.url(), json!({}), "a").await;
    for proxy in [fleet(&upstream, json!({"apiKey": "k"})).await, fleet(&upstream, pooled).await, tunnel] {
        for (method, path) in [
            ("GET", "/v1/privacy-consents/checkup"),
            ("POST", "/v1/privacy-consents/check"),
            ("PUT", "/v1/privacy-consents"),
            ("PUT", "/v1/privacy-consents?beta=true"),
        ] {
            let body = if method == "GET" { "" } else { "{\"consent_type\":\"placeholder\"}" };
            let headers = [KEY, OWN, ("content-type", "application/json")];
            assert_eq!(proxy.try_send(method, path, &headers, body.as_bytes()).await.unwrap().status, 200);
            let sent = upstream.requests().pop().unwrap();
            assert_own(&sent);
            assert_eq!((sent.method.as_str(), sent.path.as_str(), sent.body), (method, path, body.into()));
        }
        proxy.get("/v1/privacy-consentsX", &[KEY, OWN]).await;
        assert_eq!(seen(&upstream).pop().unwrap(), "t-a", "outside the namespace");
    }
}

// js: oauth-client-credential.test.js:315
#[tokio::test(flavor = "local")]
async fn a_pin_in_the_path_gives_no_identity_to_the_clients_own_plane() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let proxy = fleet(&upstream, json!({"apiKey": "k"})).await;
    for path in [
        "/api/oauth/profile",
        "/api/oauth/file_upload",
        "/v1/code/sessions/abc/worker/events/stream",
        "/%61pi/oauth/profile",
        "/api/frame/deploy/direct",
        "/v1/mcp_servers?limit=1000",
        "/v1/privacy-consents/checkup",
        "/api/eval/sdk-test",
        "/api/eval-authed/sdk-test",
        "/api/claude_code/policy_limits",
    ] {
        assert_eq!(proxy.get(&format!("/tc-acct/a{path}"), &[KEY, OWN]).await.status, 200);
        let sent = upstream.requests().pop().unwrap();
        assert_own(&sent);
        assert_eq!(sent.path, path, "the pin is taken out and nothing else changed");
    }
}

// js: privacy-consents-relay.test.js:134
#[tokio::test(flavor = "local")]
async fn a_checkup_in_the_background_costs_no_long_lived_login() {
    let upstream =
        FakeUpstream::start(|req| if token(req) == "client-own-token" { ok() } else { Reply::json(401, &scope_401()) })
            .await;
    let long_lived = |name: &str| oauth(name, json!({"longLived": true, "expiresAt": now_ms() + 8760.0 * HOUR}));
    let pool = pool(json!([long_lived("a"), long_lived("b"), long_lived("c")]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.get("/v1/privacy-consents/checkup", &[KEY, OWN]).await.status, 200);
    assert_eq!(seen(&upstream), ["client-own-token"]);
    assert!(pool.list().iter().all(|a| a.borrow().status == AccountStatus::Active));
}

const FORWARDED: [(&str, &str); 7] = [
    ("x-forwarded-for", "203.0.113.7, 10.0.0.1"),
    ("x-forwarded-host", "proxy.internal.example"),
    ("x-forwarded-proto", "https"),
    ("x-forwarded-port", "443"),
    ("x-real-ip", "203.0.113.7"),
    ("forwarded", "for=203.0.113.7;proto=https;host=proxy.internal.example"),
    ("via", "1.1 caddy"),
];

/// What a client sends beside its login, `x-tc-project` being a usage dimension.
fn labelled() -> Vec<(&'static str, &'static str)> {
    [&[KEY, OWN, ("x-tc-project", "private/repo"), ("x-tc-other", "kept")][..], &FORWARDED].concat()
}

fn assert_only_the_clients(sent: &Received) {
    assert_own(sent);
    assert_eq!((sent.header("x-tc-project"), sent.header("x-tc-other")), (None, Some("kept")), "{}", sent.path);
    for (name, _) in FORWARDED {
        assert_eq!(sent.header(name), None, "{name} on {}", sent.path);
    }
}

fn dimensions(headers: &[&str]) -> Value {
    let list: Vec<Value> = headers.iter().map(|h| json!({"name": format!("d-{h}"), "header": h})).collect();
    json!({"apiKey": "k", "usageDimensions": list})
}

// js: upstream-credential-hygiene.test.js:86
// js: upstream-credential-hygiene.test.js:104
// js: upstream-credential-hygiene.test.js:308
#[tokio::test(flavor = "local")]
async fn a_relay_sends_the_clients_headers_without_ours_and_a_front_proxys() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let proxy = fleet(&upstream, dimensions(&["x-tc-project"])).await;
    for path in ["/v1/code/sessions/abc/worker/events", "/api/oauth/profile"] {
        assert_eq!(proxy.get(path, &labelled()).await.status, 200);
    }
    let sent = upstream.requests();
    assert_eq!(sent.len(), 2);
    sent.iter().for_each(assert_only_the_clients);
}

// js: upstream-credential-hygiene.test.js:122
// js: upstream-credential-hygiene.test.js:159
// js: upstream-credential-hygiene.test.js:201
// js: upstream-credential-hygiene.test.js:330
#[tokio::test(flavor = "local")]
async fn a_handshake_does_too_and_keeps_what_makes_it_one() {
    let accept = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
    let upstream = FakeUpstream::start(move |_| Reply::raw(accept).close()).await;
    let handshake = [
        ("connection", "Upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="), // gitleaks:allow
        ("sec-websocket-version", "13"),
    ];
    let names: Vec<&str> = handshake.iter().map(|(name, _)| *name).chain(["x-tc-project"]).collect();
    let proxy = fleet(&upstream, dimensions(&names)).await;
    let mut client = RawClient::connect(proxy.port).await;
    client.request("GET", "/v1/session_ingress/ws/abc", &[&handshake[..], &labelled()].concat(), b"").await;
    assert!(client.read_head().await.unwrap().starts_with("HTTP/1.1 101"));
    let sent = &upstream.requests()[0];
    assert_only_the_clients(sent);
    for (name, value) in handshake {
        assert!(sent.header(name).is_some_and(|v| v.eq_ignore_ascii_case(value)), "{name}: {:?}", sent.header(name));
    }
}

// js: upstream-credential-hygiene.test.js:246
// js: upstream-credential-hygiene.test.js:262
#[tokio::test(flavor = "local")]
async fn a_token_exchange_carries_its_three_headers_unless_one_is_a_label() {
    let sent = [("content-type", "text/plain; label=a"), ("accept", "text/plain; label=b"), ("user-agent", "label-c")];
    let own = [("content-type", "application/json"), ("accept", "application/json"), ("user-agent", "node")];
    for (labels, expected) in [(&["x-tc-project"][..], sent), (&["content-type", "accept", "user-agent"][..], own)] {
        let upstream = FakeUpstream::start(|_| ok()).await;
        let proxy = fleet(&upstream, dimensions(labels)).await;
        let headers = [&[KEY][..], &sent].concat();
        let body = b"{\"grant_type\":\"refresh_token\"}";
        assert_eq!(proxy.try_send("POST", "/v1/oauth/token", &headers, body).await.unwrap().status, 200);
        for (name, value) in expected {
            assert_eq!(upstream.requests()[0].header(name), Some(value));
        }
    }
}

// js: upstream-credential-hygiene.test.js:369
#[tokio::test(flavor = "local")]
async fn an_absolute_request_leaves_a_front_proxys_headers_here() {
    let target = FakeUpstream::start(|_| ok()).await;
    let proxy = Proxy::start(&pool(json!([api_key("a", json!({}))])), "https://api.anthropic.com", json!({})).await;
    allow_loopback_forward(&proxy.server.info());
    let headers = [&[KEY, ("x-custom", "kept")][..], &FORWARDED].concat();
    assert_eq!(proxy.get(&format!("{}/ping", target.url()), &headers).await.status, 200);
    let sent = &target.requests()[0];
    assert_eq!(sent.header("x-custom"), Some("kept"));
    for (name, _) in FORWARDED {
        assert_eq!(sent.header(name), None, "{name}");
    }
}

// ── A token without the scope ────────────────────────────────

const CLIENT: (&str, &str) = ("authorization", "Bearer client-token");

// js: scope-401-keeps-account.test.js:94
#[tokio::test(flavor = "local")]
async fn a_read_the_pooled_token_has_no_scope_for_goes_out_on_the_clients() {
    let printed = console::capture();
    let upstream = scoped(401, scope_401()).await;
    let pool = inference_only();
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    for _ in 0..2 {
        let response = proxy.get("/api/scope-limited", &[KEY, CLIENT]).await;
        assert_eq!((response.status, response.json()), (200, json!({"ok": true})));
        assert_eq!(resting(&pool), "a");
    }
    assert_eq!(seen(&upstream), ["t-a", "client-token", "t-a", "client-token"]);
    assert!(pool.list().iter().all(|a| a.borrow().status == AccountStatus::Active));
    let said = |line: &String| line.contains("lacks a scope") && line.contains("stays in rotation");
    assert!(printed.lines().iter().any(said), "{}", printed.text());
}

// js: scope-403-client-credential.test.js:63
// js: scope-403-client-credential.test.js:87
// js: scope-403-client-credential.test.js:246
#[tokio::test(flavor = "local")]
async fn a_403_about_the_scope_does_the_same() {
    let labels = dimensions(&["x-tc-project"]);
    for (proxy_config, path) in [
        (labels.clone(), "/api/profile-required"),
        (merged(labels, json!({"controlPlane": "pool"})), "/api/claude_cli/bootstrap?entrypoint=cli"),
    ] {
        let upstream = scoped(403, scope_403()).await;
        let pool = inference_only();
        let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": proxy_config})).await;
        let response = proxy.get(path, &[KEY, CLIENT, ("x-tc-project", "private/repo")]).await;
        assert_eq!((response.status, response.json()), (200, json!({"ok": true})));
        assert_eq!(seen(&upstream), ["t-a", "client-token"]);
        for sent in upstream.requests() {
            assert_eq!((sent.header("x-api-key"), sent.header("x-tc-project")), (None, None));
        }
        assert_eq!(resting(&pool), "a");
    }
}

/// A GET may come with a body, which no path of ours sends on. Its length must not be sent on either: on a kept connection
/// the upstream would take the next request, of whoever makes it, for that body.
#[tokio::test(flavor = "local")]
async fn a_body_that_is_not_sent_on_is_not_announced() {
    let upstream = scoped(403, scope_403()).await;
    for (path, accounts) in [
        ("/api/profile-required", &["t-a", "client-token"][..]),
        ("/v1/code/sessions", &["client-token"]),
        ("/v1/models", &["t-a", "client-token"]),
    ] {
        for method in ["GET", "HEAD"] {
            let proxy = Proxy::start(&inference_only(), &upstream.url(), json!({})).await;
            let before = upstream.requests().len();
            let headers = [KEY, CLIENT, ("content-type", "text/plain")];
            let response = proxy.try_send(method, path, &headers, b"GET /smuggled HTTP/1.1\r\nhost: x\r\n\r\n").await;
            let served = method == "GET" || accounts.len() == 1;
            assert_eq!(response.unwrap().status == 200, served, "{method} {path}");
            let sent = upstream.requests().split_off(before);
            if served {
                assert_eq!(sent.iter().map(token).collect::<Vec<_>>(), accounts, "{method} {path}");
            }
            for sent in sent {
                assert_eq!((sent.header("content-length"), sent.header("transfer-encoding")), (None, None));
                assert_eq!((sent.method.as_str(), sent.path.as_str()), (method, path));
            }
        }
    }
    let proxy = Proxy::start(&inference_only(), &upstream.url(), json!({})).await;
    for method in ["get", "Head", "FETCH"] {
        let refused = proxy.try_send(method, "/v1/code/sessions", &[KEY, CLIENT], b"abc").await.unwrap();
        assert_eq!(refused.status, 400, "{method}");
    }
}

/// Refuses every pooled token for its scope; the client's gets `reply`.
async fn after_scope(reply: Reply) -> FakeUpstream {
    FakeUpstream::start(
        move |req| {
            if token(req) == "client-token" { reply.clone() } else { Reply::json(403, &scope_403()) }
        },
    )
    .await
}

fn unfinished(body: &str) -> Reply {
    Reply::chunked(200, &[("content-type", "application/json")]).chunk(body.to_string()).stall()
}

// js: scope-403-client-credential.test.js:114
// js: upstream-timeout.test.js:422
#[tokio::test(flavor = "local")]
async fn an_answer_on_the_clients_login_that_is_too_large_or_stops_is_a_502() {
    let _env = env::scoped(&[
        ("TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES", Some("4096")),
        ("TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS", Some("300")),
    ]);
    for (reply, body, line) in [
        (
            unfinished(&"a".repeat(8192)),
            "Upstream response too large",
            "Client-credential relay: upstream answer larger than 4096 bytes, not relayed",
        ),
        (unfinished("{\"settings\":"), "Upstream unreachable", "idle for 300ms"),
    ] {
        let printed = console::capture();
        let upstream = after_scope(reply).await;
        let proxy = Proxy::start(&inference_only(), &upstream.url(), json!({})).await;
        let activity = proxy.activity();
        let response = proxy.get("/api/profile-required", &[KEY, CLIENT]).await;
        assert!(response.status == 502 && response.text().contains(body), "{}", response.text());
        assert_eq!(ended(&activity, 1).await.status, Some(502));
        assert_eq!(seen(&upstream), ["t-a", "client-token"]);
        assert!(printed.text().contains(line), "{}", printed.text());
    }
}

// ── The token exchange ───────────────────────────────────────

async fn exchange(proxy: &Proxy, body: &[u8]) -> RawResponse {
    let headers = [KEY, ("content-type", "application/json")];
    proxy.try_send("POST", "/v1/oauth/token", &headers, body).await.expect("an answer")
}

// js: request-body-cap.test.js:83
// js: request-body-cap.test.js:98
// js: request-body-cap.test.js:145
// js: upstream-timeout.test.js:407
#[tokio::test(flavor = "local")]
async fn a_token_exchange_is_bounded_both_ways_and_relayed_byte_for_byte() {
    let printed = console::capture();
    let _env = env::scoped(&[
        ("TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES", Some("4096")),
        ("TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS", Some("300")),
    ]);
    let capped = json!({"apiKey": "k", "maxBodyBytes": 1024});
    let upstream = FakeUpstream::start(|_| ok()).await;
    assert_eq!(exchange(&fleet(&upstream, capped).await, &[b'x'; 4096]).await.status, 413);
    assert!(upstream.requests().is_empty());

    for (reply, body, line) in [
        (
            unfinished(&"a".repeat(8192)),
            "Upstream response too large",
            "Token refresh passthrough: upstream answer larger than 4096 bytes, not relayed",
        ),
        (unfinished("{\"type\":"), "Upstream unreachable", "Raw relay error: "),
    ] {
        let upstream = FakeUpstream::start(move |_| reply.clone()).await;
        let response = exchange(&fleet(&upstream, json!({"apiKey": "k"})).await, b"{}").await;
        assert!(response.status == 502 && response.text().contains(body), "{}", response.text());
        assert!(printed.text().contains(line), "{}", printed.text());
    }
    assert!(printed.text().contains("idle for 300ms"), "{}", printed.text());

    let answer = b"{\"error\":\"invalid_grant\",\"error_description\":\"caf\xe9 \xff\"}";
    let latin1 = [("content-type", "application/json; charset=iso-8859-1")];
    let upstream = FakeUpstream::start(move |_| Reply::full(400, &latin1, &answer[..])).await;
    let response = exchange(&fleet(&upstream, json!({"apiKey": "k"})).await, b"{}").await;
    assert_eq!((response.status, response.body.as_slice()), (400, &answer[..]));
}

// ── The server around it ─────────────────────────────────────

// js: session-pin.test.js:72
#[tokio::test(flavor = "local")]
async fn a_pinned_session_goes_to_its_account_and_every_other_with_the_fleet() {
    let (session, other) = ("3f2a1b9c-0000-4000-8000-000000000001", "9d0e4c11-0000-4000-8000-000000000002");
    let upstream = FakeUpstream::start(|_| Reply::json(200, &message())).await;
    let pool = pool(json!([api_key("a", json!({})), api_key("b", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let turn = json!({"model": "claude-sonnet-4-6", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
    let pin = async |account: Value| {
        let body = json!({"sessionId": session, "account": account});
        let response = proxy.post("/teamclaude/session-pin", &[KEY], &body).await;
        assert_eq!(response.status, 200);
        response.json()
    };
    proxy.turn(session, &turn).await;
    let set = pin(json!("b")).await;
    assert_eq!((&set["account"], &set["seen"], &set["eligible"]), (&json!("b"), &json!(true), &json!(true)));
    proxy.turn(session, &turn).await;
    proxy.turn(other, &turn).await;
    proxy.post("/v1/messages", &[KEY], &turn).await;
    assert_eq!(seen(&upstream)[1..], ["sk-b", "sk-a", "sk-a"]);
    assert_eq!(resting(&pool), "a");
    assert_eq!(pin(Value::Null).await["cleared"], true);
    proxy.turn(session, &turn).await;
    assert_eq!(seen(&upstream).pop().unwrap(), "sk-a");
    assert_eq!(pin(Value::Null).await["cleared"], false);
}

// js: usage-weekly-limit-server.test.js:98
#[tokio::test(flavor = "local")]
async fn a_key_over_its_weekly_figure_still_reads_the_status() {
    let usage = json!({"input_tokens": 1000, "output_tokens": 500});
    let reply = json!({"type": "message", "model": "claude-sonnet-5-5", "usage": usage});
    let upstream = FakeUpstream::start(move |_| Reply::json(200, &reply)).await;
    let keys = json!([{"name": "agent", "key": "tc-agent", "weeklyUsd": 0.01}]);
    let proxy = fleet(&upstream, json!({"apiKey": "k", "clientKeys": keys})).await;
    let agent = [("x-api-key", "tc-agent")];
    let body = json!({"model": "claude-sonnet-5-5", "messages": []});
    for expected in [200, 200, 403] {
        assert_eq!(proxy.post("/v1/messages", &agent, &body).await.status, expected);
    }
    let status = proxy.get("/teamclaude/status", &agent).await;
    assert_eq!(status.status, 200);
    let limit = &status.json()["clientLimits"][0];
    let number = |field: &str| limit[field].as_f64().unwrap();
    assert_eq!(limit["name"], "agent");
    assert_eq!((number("weeklyUsd"), number("spentUsd"), number("remainingUsd")), (0.01, 0.01, 0.0));
}

// js: server-error-paths.test.js:138
#[tokio::test(flavor = "local")]
async fn a_status_hook_that_fails_is_answered() {
    let _printed = console::capture();
    let proxy = Proxy::start(&pool(json!([api_key("a", json!({}))])), "http://127.0.0.1:1", json!({})).await;
    proxy.hooks.get_status_extra.set(std::rc::Rc::new(|| panic!("status hook blew up")));
    assert_eq!(proxy.get("/teamclaude/status", &[KEY]).await.status, 502);
}

// js: server-log.test.js:91
// js: request-log-sweep.test.js:96
#[tokio::test(flavor = "local")]
async fn the_server_makes_its_log_directory_and_sweeps_it_at_the_start() {
    let dir = TempDir::new();
    let logs = dir.join("made/logs");
    let upstream = FakeUpstream::start(|_| ok()).await;
    let config = json!({"logDir": logs.to_str().unwrap()});
    let start =
        || async { Proxy::start(&pool(json!([api_key("a", json!({}))])), &upstream.url(), config.clone()).await };
    let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let files = || -> Vec<_> { std::fs::read_dir(&logs).unwrap().map(|entry| entry.unwrap().path()).collect() };
    let proxy = start().await;
    assert_eq!(mode(&logs), 0o700);
    assert_eq!(proxy.ask("x").await.status, 200);
    eventually("the log", || files().len() == 1).await;
    let fresh = files().remove(0);
    assert_eq!(mode(&fresh), 0o600);
    drop(proxy);

    let old = dir.write("made/logs/20200101_000000.000_00001.log", "x");
    let age = std::time::SystemTime::now() - std::time::Duration::from_secs(240 * 3600);
    std::fs::File::options().write(true).open(&old).unwrap().set_modified(age).unwrap();
    let _proxy = start().await;
    eventually("the sweep", || !old.exists()).await;
    assert!(fresh.exists());
}

// js: server-log.test.js:170
#[tokio::test(flavor = "local")]
async fn a_log_directory_that_cannot_be_made_is_said_once_and_requests_go_on() {
    let printed = console::capture();
    let dir = TempDir::new();
    let file = dir.write("file", "x");
    let upstream = FakeUpstream::start(|_| ok()).await;
    let config = json!({"logDir": file.join("logs").to_str().unwrap()});
    let proxy = Proxy::start(&pool(json!([api_key("a", json!({}))])), &upstream.url(), config).await;
    for _ in 0..2 {
        assert_eq!(proxy.ask("x").await.status, 200);
    }
    let lines = printed.lines();
    let said = |text: &str| lines.iter().filter(|line| line.contains(text)).count();
    assert_eq!(said("Request logging disabled: cannot create logDir"), 1, "{lines:?}");
    assert_eq!(said("abandoned"), 0, "{lines:?}");
}

// js: server-keepalive.test.js:17
#[tokio::test(flavor = "local")]
async fn an_idle_connection_outlives_a_clients_pool() {
    let proxy = Proxy::start(&pool(json!([])), &format!("http://127.0.0.1:{}", closed_port().await), json!({})).await;
    let mut client = RawClient::connect(proxy.port).await;
    client.request("GET", "/teamclaude/status", &[KEY], b"").await;
    assert_eq!(client.read_response().await.unwrap().status, 200);
    // Longer than reqwest keeps an idle connection.
    pass_time(91_000.0).await;
    client.request("GET", "/teamclaude/status", &[KEY], b"").await;
    assert_eq!(client.read_response().await.unwrap().status, 200, "on the same connection");
}
