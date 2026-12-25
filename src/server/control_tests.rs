use std::cell::Cell;

use super::super::test_rig::{Calls, KEY, NOWHERE, Rig, api_keys, keyed, rig, rig_with};
use super::*;
use crate::account_manager::{ManagerOptions, SelectionRequest};
use crate::console;
use crate::error::Error;
use crate::support::{FakeUpstream, RawResponse, Reply, TempHome};
use crate::usage::db::{StoreOptions, open_usage_store};
use crate::usage::record::record_request;

const HOUR: f64 = 3_600_000.0;
const EVIL: (&str, &str) = ("origin", "https://evil.example");

async fn upstream() -> FakeUpstream {
    FakeUpstream::start(|_| Reply::json(200, &json!({"type": "message"}))).await
}

fn error(response: &RawResponse) -> String {
    response.json()["error"].as_str().unwrap().to_string()
}

/// Whether the proxy itself refused with this status and words in `error`.
fn assert_denied(response: &RawResponse, status: u16, words: &str) {
    assert_eq!(response.status, status, "{}", response.text());
    assert_eq!(response.json()["ok"], false);
    assert!(error(response).contains(words), "{}", response.text());
}

// ── Switch ───────────────────────────────────────────────────

async fn two_people() -> Rig {
    let accounts = json!([
        {"name": "alice@example.com", "type": "apikey", "apiKey": "k1", "accountUuid": "aaaaaaaa-0000-0000-0000-000000000001"},
        {"name": "bob@example.com (Acme)", "type": "apikey", "apiKey": "k2", "accountUuid": "bbbbbbbb-0000-0000-0000-000000000002"},
    ]);
    rig(accounts, keyed(NOWHERE)).await
}

async fn switch(rig: &Rig, account: Value) -> RawResponse {
    rig.post("/teamclaude/switch", &[], &json!({"account": account})).await
}

fn selected(rig: &Rig) -> String {
    rig.manager.get_active_account(&SelectionRequest::default()).unwrap().name()
}

// js: server-switch.test.js:37
// js: server-switch.test.js:47
// js: server-switch.test.js:56
// js: server-switch.test.js:134
// js: server-switch.test.js:184
// js: control-csrf.test.js:136
#[tokio::test(flavor = "local")]
async fn a_switch_takes_every_form_of_a_pin_and_says_that_traffic_follows() {
    let rig = two_people().await;
    let done = switch(&rig, json!("bob@example.com (Acme)")).await;
    assert_eq!((done.status, rig.current()), (200, 1));
    assert_eq!(done.json(), json!({"ok": true, "account": "bob@example.com (Acme)", "eligible": true}));
    assert_eq!(selected(&rig), "bob@example.com (Acme)");
    let status = rig.get("/teamclaude/status", &[]).await.json();
    assert_eq!(status["currentAccount"], "bob@example.com (Acme)");

    assert_eq!(switch(&rig, json!("alice@example.com")).await.status, 200);
    assert_eq!(rig.current(), 0);
    assert_eq!(switch(&rig, json!("bbbbbbbb-0000-0000-0000-000000000002")).await.status, 200);
    assert_eq!(rig.current(), 1);
}

// js: server-switch.test.js:66
// js: server-switch.test.js:80
// js: server-switch.test.js:88
// js: server-switch.test.js:99
// js: server-switch.test.js:192
#[tokio::test(flavor = "local")]
async fn a_switch_that_names_nobody_moves_nothing() {
    let rig = two_people().await;
    for unknown in ["nobody@example.com", "1"] {
        let refused = switch(&rig, json!(unknown)).await;
        assert_denied(&refused, 404, unknown);
        assert_eq!(refused.json()["accounts"], json!(["alice@example.com", "bob@example.com (Acme)"]));
    }
    for body in [json!({}), json!({"account": ""}), json!({"account": "   "}), json!({"account": 7})] {
        assert_denied(&rig.post("/teamclaude/switch", &[], &body).await, 400, "missing \"account\"");
    }
    let broken = rig.send("POST", "/teamclaude/switch", &[], "not json").await;
    assert_denied(&broken, 400, "invalid request body");
    let large = switch(&rig, json!("a".repeat(70_000))).await;
    assert_denied(&large, 413, "too large");
    assert_eq!(large.header("connection").as_deref(), Some("close"));
    assert_eq!(rig.current(), 0);
}

// js: server-switch.test.js:112
// js: server-switch.test.js:204
#[tokio::test(flavor = "local")]
async fn a_switch_to_a_disabled_account_is_recorded_and_said_to_have_no_effect() {
    let accounts = json!([
        {"name": "live@example.com", "type": "apikey", "apiKey": "k1"},
        {"name": "off@example.com", "type": "apikey", "apiKey": "k2", "disabled": true},
    ]);
    let rig = rig(accounts, keyed(NOWHERE)).await;
    let printed = console::capture();
    switch(&rig, json!("live@example.com")).await;
    let off = switch(&rig, json!("off@example.com")).await;
    let body = off.json();
    assert_eq!((off.status, &body["ok"], &body["account"]), (200, &json!(true), &json!("off@example.com")));
    assert_eq!(body["eligible"], false);
    assert!(body["reason"].as_str().unwrap().contains("disabled"));
    assert_eq!(rig.current(), 1);
    assert_eq!(
        printed.lines()[..2],
        [
            "[TeamClaude] Switched to account \"live@example.com\" (manual)".to_string(),
            format!(
                "[TeamClaude] Switched to account \"off@example.com\" (manual) — {}, so rotation will not use it",
                body["reason"].as_str().unwrap()
            ),
        ]
    );
    assert_eq!(selected(&rig), "live@example.com");
}

// js: server-switch.test.js:143
// js: server-switch.test.js:164
#[tokio::test(flavor = "local")]
async fn a_switch_holds_against_priority() {
    let accounts = json!([
        {"name": "high@example.com", "type": "apikey", "apiKey": "k1", "priority": 0},
        {"name": "low@example.com", "type": "apikey", "apiKey": "k2", "priority": 1},
    ]);
    let rig = rig(accounts, keyed(NOWHERE)).await;
    let low = switch(&rig, json!("low@example.com")).await;
    assert_eq!(low.json(), json!({"ok": true, "account": "low@example.com", "eligible": true}));
    assert_eq!((rig.current(), selected(&rig).as_str()), (1, "low@example.com"));
    assert_eq!(rig.manager.preview_route_index(Some("claude-opus-5-5"), Provider::Anthropic), Some(1));

    let high = switch(&rig, json!("high@example.com")).await;
    assert_eq!(high.json(), json!({"ok": true, "account": "high@example.com", "eligible": true}));
    assert_eq!(selected(&rig), "high@example.com");
}

// js: server-switch.test.js:247
// js: server-switch.test.js:255
#[tokio::test(flavor = "local")]
async fn a_client_on_another_machine_needs_the_key_to_switch() {
    let rig = two_people().await;
    let body = js::stringify(&json!({"account": "bob@example.com (Acme)"}));
    for (headers, status, current) in [(vec![], 401, 0), (vec![KEY], 200, 1)] {
        let mut remote = rig.remote().await;
        remote.request("POST", "/teamclaude/switch", &headers, body.as_bytes()).await;
        assert_eq!(remote.read_response().await.unwrap().status, status);
        assert_eq!(rig.current(), current);
    }
}

// ── Web pages ────────────────────────────────────────────────

// js: control-csrf.test.js:46
// js: control-csrf.test.js:60
// js: control-csrf.test.js:70
// js: control-csrf.test.js:85
// js: control-csrf.test.js:120
// js: control-csrf.test.js:218
#[tokio::test(flavor = "local")]
async fn a_page_reaches_no_control_route_and_no_hook() {
    let rig = rig(api_keys(&["alice@example.com", "bob@example.com"]), keyed(NOWHERE)).await;
    let ran = rig.count_reloads();
    for slot in [
        &rig.hooks.set_account_priority,
        &rig.hooks.set_account_disabled,
        &rig.hooks.set_account_cordoned,
        &rig.hooks.remove_account,
    ] {
        let log = ran.clone();
        slot.set(Rc::new(move |_, _, _| {
            log.push("edit");
            Box::pin(async { Ok(json!({"name": "bob@example.com"})) })
        }));
    }
    let body =
        json!({"account": "bob@example.com", "place": "first", "disabled": true, "cordoned": true, "percent": 1});
    for route in
        ["switch", "reload", "priority", "disable", "account-cordon", "account-remove", "account-release", "threshold"]
    {
        for headers in [vec![EVIL], vec![("sec-fetch-site", "cross-site")], vec![EVIL, KEY]] {
            let refused = rig.post(&format!("/teamclaude/{route}"), &headers, &body).await;
            assert_denied(&refused, 403, "cross-origin");
        }
    }
    assert_eq!((ran.len(), rig.current()), (0, 0));
}

// js: control-csrf.test.js:145
// js: control-csrf.test.js:200
#[tokio::test(flavor = "local")]
async fn a_page_of_our_own_origin_and_a_caller_with_the_key_pass() {
    let rig = rig(api_keys(&["alice@example.com", "bob@example.com"]), keyed(NOWHERE)).await;
    let own = format!("http://127.0.0.1:{}", rig.port);
    let headers = [("sec-fetch-site", "same-origin"), ("origin", own.as_str())];
    let switched = rig.post("/teamclaude/switch", &headers, &json!({"account": "bob@example.com"})).await;
    assert_eq!((switched.status, rig.current()), (200, 1));
    assert_eq!(rig.get("/teamclaude/status", &[EVIL]).await.status, 403);
    assert_eq!(rig.get("/teamclaude/status", &[EVIL, KEY]).await.status, 200);
}

// js: control-csrf.test.js:161
#[tokio::test(flavor = "local")]
async fn a_page_cannot_spend_quota() {
    let upstream = upstream().await;
    let rig = rig(api_keys(&["alice@example.com"]), keyed(&upstream.url())).await;
    let message = r#"{"model":"claude-sonnet-4-6","messages":[]}"#;
    for header in [EVIL, ("sec-fetch-site", "cross-site")] {
        let refused = rig.send("POST", "/v1/messages", &[header, ("content-type", "text/plain")], message).await;
        assert_eq!(refused.status, 403);
        assert!(refused.json()["error"]["message"].as_str().unwrap().contains("cross-origin"));
    }
    assert!(upstream.requests().is_empty());
    assert_eq!(rig.send("POST", "/v1/messages", &[], message).await.status, 200);
    assert_eq!(upstream.requests().len(), 1);
}

// js: dns-rebinding.test.js:47
// js: dns-rebinding.test.js:55
// js: dns-rebinding.test.js:64
// js: dns-rebinding.test.js:71
// js: dns-rebinding.test.js:85
// js: bind-host-check.test.js:25
#[tokio::test(flavor = "local")]
async fn a_keyless_caller_has_to_name_this_machine() {
    let accounts = api_keys(&["alice@example.com"]);
    let plain = rig(accounts.clone(), keyed(NOWHERE)).await;
    let ask = async |rig: &Rig, host: &str| rig.get("/teamclaude/status", &[("host", host)]).await;
    let rebound =
        plain.get("/teamclaude/status", &[("host", "attacker.example"), ("sec-fetch-site", "same-origin")]).await;
    assert_eq!(rebound.status, 403);
    assert!(rebound.json()["error"]["message"].as_str().unwrap().contains("Host header"));
    let port = plain.port;
    for host in [format!("localhost:{port}"), format!("127.0.0.1:{port}"), format!("[::1]:{port}"), "LocalHost".into()]
    {
        let headers = [("host", host.as_str()), ("sec-fetch-site", "same-origin")];
        assert_eq!(plain.get("/teamclaude/status", &headers).await.status, 200, "{host}");
    }
    assert_eq!(plain.get("/teamclaude/status", &[("host", "attacker.example"), KEY]).await.status, 200);
    assert_eq!(ask(&plain, "192.168.7.5:1").await.status, 403);

    // Bound elsewhere by the environment, then by the config; a wildcard names nothing.
    let bound = rig_with(accounts.clone(), keyed(NOWHERE), ManagerOptions::default(), |context| {
        context.bind_host = Some("192.168.7.5".into());
    });
    let bound = bound.await;
    for (host, status) in [("192.168.7.5:1", 200), ("localhost:1", 200), ("attacker.example:1", 403)] {
        assert_eq!(ask(&bound, host).await.status, status, "{host}");
    }
    let mut config = keyed(NOWHERE);
    config["proxy"]["host"] = json!("192.0.2.10");
    let configured = rig(accounts.clone(), config.clone()).await;
    assert_eq!(ask(&configured, "192.0.2.10:3456").await.status, 200);
    assert_eq!(ask(&configured, "192.0.2.11:3456").await.status, 403);
    config["proxy"]["host"] = json!("0.0.0.0");
    let wildcard = rig(accounts, config).await;
    assert_eq!(ask(&wildcard, "0.0.0.0:3456").await.status, 403);
    assert_eq!(ask(&wildcard, "localhost:1").await.status, 200);

    // Only HTTP/1.0 can leave the Host out, and no browser speaks that.
    let mut old = crate::support::RawClient::connect(plain.port).await;
    old.send("GET /teamclaude/status HTTP/1.0\r\n\r\n").await;
    assert_eq!(old.read_response().await.unwrap().status, 200);
}

// js: reverse-proxy-loopback.test.js:99
// js: reverse-proxy-loopback.test.js:116
#[tokio::test(flavor = "local")]
async fn behind_a_reverse_proxy_nobody_is_local() {
    let upstream = upstream().await;
    let body = json!({"model": "claude-opus-5", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]});
    let mut config = keyed(&upstream.url());
    config["proxy"]["host"] = json!("127.0.0.1");
    let behind = rig(api_keys(&["pooled"]), config.clone()).await;
    let forwarded = ("x-forwarded-for", "203.0.113.7");
    assert_eq!(behind.post("/v1/messages", &[forwarded], &body).await.status, 401);
    assert!(upstream.requests().is_empty(), "the pooled credential was not spent");
    assert_eq!(behind.post("/v1/messages", &[forwarded, KEY], &body).await.status, 200);
    assert_eq!(upstream.requests()[0].header("x-api-key"), Some("sk-pooled"));
    assert_eq!(behind.post("/v1/messages", &[], &body).await.status, 200, "a plain local caller");

    config["proxy"]["trustLoopback"] = json!(false);
    let strict = rig(api_keys(&["pooled"]), config).await;
    assert_eq!(strict.post("/v1/messages", &[], &body).await.status, 401);
    assert_eq!(upstream.requests().len(), 2);
    assert_eq!(strict.post("/v1/messages", &[KEY], &body).await.status, 200);
}

// ── Unknown routes ───────────────────────────────────────────

// js: control-route-404.test.js:27
// js: brand-rename.test.js:81
#[tokio::test(flavor = "local")]
async fn an_unclaimed_route_is_answered_here_under_either_prefix() {
    let upstream = FakeUpstream::start(|_| Reply::json(404, &json!({}))).await;
    let rig = rig(api_keys(&["a"]), json!({"proxy": {}, "upstream": upstream.url()})).await;
    for path in [
        "/teamclaude/reload",
        "/teamclaude/statuss",
        "/teamclaude",
        "/teamclaude/",
        "/%74eamclaude/reload",
        "/teamclaude\\reload",
        "/teamrouter/reload",
        "/teamrouter/statuss",
        "/teamrouter",
        "/teamrouter/",
        "/%74eamrouter/reload",
        // Not part of this version.
        "/teamrouter/dashboard",
        "/teamclaude/login/start",
    ] {
        let response = rig.get(path, &[]).await;
        assert_eq!(response.status, 404, "{path}");
        assert!(error(&response).contains("unknown teamclaude control route"), "{path}");
    }
    let (renamed, legacy) = (rig.get("/teamrouter/status", &[]).await, rig.get("/teamclaude/status", &[]).await);
    assert_eq!((renamed.status, legacy.status), (200, 200));
    let keys = |r: &RawResponse| r.json().as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&renamed), keys(&legacy));
    assert_eq!(rig.get("/teamrouter/quota", &[]).await.status, 200);
    assert_denied(&rig.send("POST", "/teamrouter/reload", &[EVIL], "").await, 403, "cross-origin");
    assert!(upstream.requests().is_empty(), "nothing went out under a fleet credential");

    rig.get("/v1/models", &[]).await;
    rig.get("/teamrouterx/status", &[]).await;
    assert_eq!(upstream.requests().len(), 2, "paths outside the prefix are forwarded");
}

#[tokio::test(flavor = "local")]
async fn a_target_that_is_no_path_goes_nowhere() {
    let upstream = upstream().await;
    let rig = rig(api_keys(&["a"]), keyed(&upstream.url())).await;
    for target in ["evil.example", "evil.example:80", "*", "ftp://evil.example/x"] {
        let mut client = crate::support::RawClient::connect(rig.port).await;
        client.send(format!("GET {target} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")).await;
        assert_eq!(client.read_response().await.unwrap().status, 400, "{target}");
    }
    assert!(upstream.requests().is_empty());
}

// ── Reload, account controls ─────────────────────────────────

// js: server-reload.test.js:13
// js: server-reload.test.js:31
// js: server-reload.test.js:47
#[tokio::test(flavor = "local")]
async fn a_reload_reports_its_counts_and_keeps_its_reasons_to_the_log() {
    let rig = rig(api_keys(&["a"]), keyed(NOWHERE)).await;
    let reload = async || rig.send("POST", "/teamclaude/reload", &[], "").await;
    assert_denied(&reload().await, 501, "reload not supported");
    let called = Rc::new(Cell::new(0));
    let count = called.clone();
    rig.hooks.reload.set(Rc::new(move || {
        count.set(count.get() + 1);
        Box::pin(async { Ok(Reloaded { added: 2, removed: 0 }) })
    }));
    let done = reload().await;
    assert_eq!((done.status, done.json()), (200, json!({"ok": true, "added": 2, "removed": 0})));
    assert_eq!(called.get(), 1);

    rig.failing_reload("boom at /home/op/.teamclaude/config.json");
    let printed = console::capture();
    let failed = reload().await;
    assert_eq!((failed.status, error(&failed).as_str()), (500, "reload failed; see the proxy log"));
    assert!(printed.text().contains("boom at /home/op/.teamclaude/config.json"));
}

fn with_client_key(upstream: &str) -> Value {
    json!({"proxy": {"apiKey": "tc-test", "clientKeys": [{"name": "ci", "key": "tc-client"}]}, "upstream": upstream})
}

const CLIENT: (&str, &str) = ("x-api-key", "tc-client");

/// Account hooks that note what they are asked and answer as the real ones do.
async fn controlled() -> (Rig, Calls, Calls) {
    let rig = rig(api_keys(&["alice@example.com", "bob@example.com"]), with_client_key(NOWHERE)).await;
    let reloads = rig.count_reloads();
    let edits = Calls::default();
    for (slot, field) in [(&rig.hooks.set_account_priority, "priority"), (&rig.hooks.set_account_disabled, "disabled")]
    {
        let log = edits.clone();
        slot.set(Rc::new(move |account, value, body| {
            log.push(json!([field, account, value, body["place"], body["org"]]));
            let value = if body["place"] == "first" { json!(-1) } else { value };
            Box::pin(async move { Ok(json!({"name": account, field: value})) })
        }));
    }
    (rig, edits, reloads)
}

// js: server-account-controls.test.js:73
// js: server-account-controls.test.js:98
#[tokio::test(flavor = "local")]
async fn an_account_change_goes_through_its_hook_and_a_reload() {
    let (rig, edits, reloads) = controlled().await;
    let own = format!("http://127.0.0.1:{}", rig.port);
    let page = [("origin", own.as_str()), ("sec-fetch-site", "same-origin")];
    let cases = [
        ("priority", json!({"account": "alice@example.com", "place": "first"}), json!(-1)),
        ("priority", json!({"account": "  bob@example.com ", "priority": 3, "org": "acme"}), json!(3)),
        ("disable", json!({"account": "bob@example.com", "disabled": true}), json!(true)),
        ("disable", json!({"account": "bob@example.com", "disabled": false, "org": "acme"}), json!(false)),
    ];
    for (route, body, value) in &cases {
        let done = rig.post(&format!("/teamclaude/{route}"), &page, body).await;
        let field = if *route == "priority" { "priority" } else { "disabled" };
        let name = js::trim(body["account"].as_str().unwrap());
        assert_eq!((done.status, done.json()), (200, json!({"ok": true, "name": name, field: value})));
    }
    assert_eq!(
        edits.all(),
        [
            json!(["priority", "alice@example.com", null, "first", null]),
            json!(["priority", "bob@example.com", 3, null, "acme"]),
            json!(["disabled", "bob@example.com", true, null, null]),
            json!(["disabled", "bob@example.com", false, null, "acme"]),
        ]
    );
    assert_eq!(reloads.len(), 4);
}

// js: server-account-controls.test.js:120
// js: server-account-controls.test.js:138
// js: server-account-controls.test.js:155
#[tokio::test(flavor = "local")]
async fn a_failed_account_change_tells_refused_from_broken_from_not_live() {
    let (rig, edits, reloads) = controlled().await;
    let move_first = json!({"account": "alice@example.com", "place": "first"});
    let fail = |name: &'static str, message: &'static str| {
        rig.hooks
            .set_account_disabled
            .set(Rc::new(move |_, _, _| Box::pin(async move { Err(Error::new(message).with_name(name)) })));
    };
    let disable = json!({"account": "a@x", "disabled": true});
    let refusal = "\"a@x\" matches 2 accounts (one, two) — name the org too";
    fail(CONFIG_OP_ERROR, refusal);
    let refused = rig.post("/teamclaude/disable", &[], &disable).await;
    assert_eq!((refused.status, refused.json()), (400, json!({"ok": false, "error": refusal})));

    let printed = console::capture();
    fail("Error", "EACCES: /etc/teamclaude/config.json");
    let broken = rig.post("/teamclaude/disable", &[], &disable).await;
    assert_eq!((broken.status, error(&broken).as_str()), (500, "account change failed; see the proxy log"));
    assert!(printed.text().contains("Account control failed: EACCES"));
    assert_eq!(reloads.len(), 0, "nothing was written, so nothing is reloaded");

    rig.failing_reload("token refresh failed for alice");
    let half = rig.post("/teamclaude/priority", &[], &move_first).await;
    let expected = "saved to the config file, but the reload failed; see the proxy log";
    assert_eq!((half.status, half.json()), (500, json!({"ok": false, "error": expected})));
    assert_eq!(edits.len(), 1, "the write did happen");
}

// js: server-account-controls.test.js:172
// js: server-account-controls.test.js:197
// js: server-account-controls.test.js:216
#[tokio::test(flavor = "local")]
async fn an_account_change_is_refused_before_any_write() {
    let (controlled, edits, reloads) = controlled().await;
    let routes = [
        ("/teamclaude/priority", json!({"account": "alice@example.com", "place": "first"})),
        ("/teamclaude/disable", json!({"account": "alice@example.com", "disabled": true})),
    ];
    for (path, body) in &routes {
        let refused = controlled.post(path, &[CLIENT], body).await;
        assert_eq!((refused.status, error(&refused).as_str()), (403, "a client key cannot change accounts"));
    }
    for body in ["{}", r#"{"account":""}"#, r#"{"account":"   "}"#, r#"{"account":42}"#, "null", ""] {
        let refused = controlled.send("POST", "/teamclaude/priority", &[], body).await;
        assert_eq!((refused.status, error(&refused).as_str()), (400, "missing \"account\""), "{body}");
    }
    let broken = controlled.send("POST", "/teamclaude/disable", &[], "{not json").await;
    assert_eq!((broken.status, error(&broken).as_str()), (400, "invalid request body"));
    assert_eq!((edits.len(), reloads.len()), (0, 0));
    assert_eq!(controlled.post(routes[1].0, &[KEY], &routes[1].1).await.status, 200);
    assert_eq!(edits.len(), 1);

    // Hooks without a reload, a reload without hooks.
    let bare = rig(api_keys(&["alice@example.com"]), keyed(NOWHERE)).await;
    let log = edits.clone();
    bare.hooks.set_account_priority.set(Rc::new(move |_, _, _| {
        log.push("written");
        Box::pin(async { Ok(Value::Null) })
    }));
    let refused = bare.post(routes[0].0, &[], &routes[0].1).await;
    assert_eq!((refused.status, error(&refused).as_str()), (501, "reload not supported"));
    assert_eq!(edits.len(), 1);
    let bare = rig(api_keys(&["alice@example.com"]), keyed(NOWHERE)).await;
    bare.count_reloads();
    for ((path, body), what) in routes.iter().zip(["priority not supported", "enable/disable not supported"]) {
        assert_denied(&bare.post(path, &[], body).await, 501, what);
    }
}

// js: server-account-controls.test.js:238
#[tokio::test(flavor = "local")]
async fn the_status_lists_what_the_gate_refuses() {
    let (rig, ..) = controlled().await;
    let caller = async |headers: &[(&str, &str)]| rig.get("/teamclaude/status", headers).await.json()["caller"].clone();
    let client = caller(&[CLIENT]).await;
    assert_eq!((&client["kind"], &client["client"]), (&json!("client"), &json!("ci")));
    let mut refused: Vec<&str> = client["refused"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for path in &refused {
        assert_eq!(rig.post(path, &[CLIENT], &json!({})).await.status, 403, "{path}");
    }
    // The sample lists /teamclaude/login/* too, which this version does not have.
    refused.sort_unstable();
    assert_eq!(
        refused,
        [
            "/teamclaude/account-cordon",
            "/teamclaude/account-release",
            "/teamclaude/account-remove",
            "/teamclaude/disable",
            "/teamclaude/drain",
            "/teamclaude/priority",
            "/teamclaude/resets/read",
            "/teamclaude/resets/redeem",
            "/teamclaude/session-advice/decline",
            "/teamclaude/session-pin",
            "/teamclaude/threshold",
            "/teamclaude/undrain",
        ]
    );
    let operator = json!({"kind": "operator", "client": null, "refused": []});
    assert_eq!(caller(&[KEY]).await, operator);
    assert_eq!(caller(&[]).await, operator, "a local caller without a key is the operator");
}

/// A hook that edits `config` as the real one does, and a reload that carries the flag over.
fn cordoning(rig: &Rig, accounts: Value) -> Rc<std::cell::RefCell<Value>> {
    let config = Rc::new(std::cell::RefCell::new(json!({"accounts": accounts})));
    let file = config.clone();
    rig.hooks.set_account_cordoned.set(Rc::new(move |account, cordoned, body| {
        let org = body["org"].as_str();
        let done = crate::config_ops::set_account_cordoned(&mut file.borrow_mut(), &account, &cordoned, org);
        Box::pin(async move { done.map(|(name, cordoned)| json!({"name": name, "cordoned": cordoned})) })
    }));
    let (file, manager) = (config.clone(), rig.manager.clone());
    rig.hooks.reload.set(Rc::new(move || {
        for (i, row) in file.borrow()["accounts"].as_array().unwrap().iter().enumerate() {
            manager.set_cordoned(i as i64, row["cordoned"] == true);
        }
        Box::pin(async { Ok(Reloaded::default()) })
    }));
    config
}

// js: account-cordon.test.js:226
#[tokio::test(flavor = "local")]
async fn a_cordon_answers_what_is_left_and_who_still_takes_work() {
    let two = rig(api_keys(&["a0", "a1"]), keyed(NOWHERE)).await;
    let config = cordoning(&two, api_keys(&["a0", "a1"]));
    two.manager.session_tracker.borrow_mut().touch("conversation-1", 0, "unified7d", now_ms());
    let printed = console::capture();
    let cordon = async |rig: &Rig, body: Value| rig.post("/teamclaude/account-cordon", &[KEY], &body).await;
    let done = cordon(&two, json!({"account": "a0", "cordoned": true})).await;
    assert_eq!(done.json(), json!({"ok": true, "name": "a0", "cordoned": true, "remaining": 1, "inService": 1}));
    assert_eq!(config.borrow()["accounts"][0]["cordoned"], true);
    let done = cordon(&two, json!({"account": "a1", "cordoned": true})).await;
    assert_eq!(done.json(), json!({"ok": true, "name": "a1", "cordoned": true, "remaining": 0, "inService": 0}));
    let done = cordon(&two, json!({"account": "a0", "cordoned": false})).await;
    assert_eq!(done.json(), json!({"ok": true, "name": "a0", "cordoned": false, "inService": 0}));
    assert!(config.borrow()["accounts"][0].get("cordoned").is_none());
    assert!(printed.text().contains("[TeamClaude] Uncordoned account \"a0\" (control endpoint)"));
    let odd = cordon(&two, json!({"account": "a0", "cordoned": "yes"})).await;
    assert_denied(&odd, 400, "cordoned must be true or false");
    assert_eq!(cordon(&two, json!({"account": "nobody", "cordoned": true})).await.status, 400);
    // A pinned session is new work too.
    let pin = json!({"sessionId": SESSION, "account": "a1"});
    let refused = two.post("/teamclaude/session-pin", &[KEY], &pin).await;
    assert_denied(&refused, 409, "account \"a1\" is cordoned");

    // One email in two organizations: the answer counts the one that was named.
    let twins = json!([
        {"name": "me@example.com", "type": "apikey", "apiKey": "k1", "orgName": "Alpha", "orgUuid": "org-alpha"},
        {"name": "me@example.com", "type": "apikey", "apiKey": "k2", "orgName": "Beta", "orgUuid": "org-beta"},
    ]);
    let twin = rig(twins.clone(), keyed(NOWHERE)).await;
    let config = cordoning(&twin, twins);
    twin.manager.session_tracker.borrow_mut().touch("on-beta", 1, "unified7d", now_ms());
    let done = cordon(&twin, json!({"account": "me@example.com", "org": "Beta", "cordoned": true})).await;
    assert_eq!(done.json()["remaining"], 1, "{}", done.text());
    assert_eq!(config.borrow()["accounts"][1]["cordoned"], true);
    assert!(config.borrow()["accounts"][0].get("cordoned").is_none());

    let bare = rig(api_keys(&["a0"]), keyed(NOWHERE)).await;
    assert_eq!(cordon(&bare, json!({"account": "a0", "cordoned": true})).await.status, 501);
}

// js: account-remove.test.js:35
#[tokio::test(flavor = "local")]
async fn a_removal_updates_the_config_and_the_fleet_behind_its_gates() {
    let accounts = api_keys(&["a0@example.com", "a1@example.com"]);
    let stored = Rc::new(std::cell::RefCell::new(json!({"accounts": accounts})));
    let rig = rig(accounts, with_client_key(NOWHERE)).await;
    let file = stored.clone();
    rig.hooks.remove_account.set(Rc::new(move |account, _, body| {
        let removed = crate::config_ops::remove_account(&mut file.borrow_mut(), &account, body["org"].as_str());
        Box::pin(async move { removed.map(|name| json!({"name": name, "removed": true})) })
    }));
    let (file, manager, reloads) = (stored.clone(), rig.manager.clone(), Calls::default());
    let log = reloads.clone();
    rig.hooks.reload.set(Rc::new(move || {
        log.push("reload");
        for account in manager.list().iter().rev() {
            let kept = file.borrow()["accounts"].as_array().unwrap().iter().any(|a| a["name"] == account.name());
            if !kept {
                manager.remove_account(account.index());
            }
        }
        Box::pin(async { Ok(Reloaded::default()) })
    }));
    let printed = console::capture();
    let remove = async |headers: &[(&str, &str)], body: &str| {
        rig.send("POST", "/teamclaude/account-remove", headers, body).await
    };
    assert_eq!(remove(&[CLIENT], r#"{"account":"a0@example.com"}"#).await.status, 403);
    for (body, status, words) in [
        ("{not json".to_string(), 400, "invalid request body"),
        (r#"{"account":"   "}"#.into(), 400, "missing \"account\""),
        (r#"{"account":"missing@example.com"}"#.into(), 400, "no account matches"),
        (format!(r#"{{"account":"{}"}}"#, "x".repeat(70 * 1024)), 413, "too large"),
    ] {
        assert_denied(&remove(&[KEY], &body).await, status, words);
    }
    assert_eq!((reloads.len(), rig.names().len()), (0, 2));

    let done = remove(&[KEY], r#"{"account":"a0@example.com"}"#).await;
    assert_eq!((done.status, done.json()), (200, json!({"ok": true, "name": "a0@example.com", "removed": true})));
    assert_eq!((reloads.len(), rig.names()), (1, vec!["a1@example.com".to_string()]));
    assert_eq!(stored.borrow()["accounts"].as_array().unwrap().len(), 1);
    assert!(printed.text().contains("Removed account \"a0@example.com\" (control endpoint)"));
}

// js: account-remove.test.js:105
#[tokio::test(flavor = "local")]
async fn a_removal_needs_its_hooks_and_without_a_key_this_machine() {
    let body = json!({"account": "a0@example.com"});
    let make = async |config: Value| rig(api_keys(&["a0@example.com"]), config).await;
    let remove = |rig: &Rig| {
        rig.hooks
            .remove_account
            .set(Rc::new(|_, _, _| Box::pin(async { Ok(json!({"name": "a0@example.com", "removed": true})) })));
    };
    let bare = make(keyed(NOWHERE)).await;
    assert_denied(&bare.post("/teamclaude/account-remove", &[KEY], &body).await, 501, "removal not supported");
    remove(&bare);
    assert_denied(&bare.post("/teamclaude/account-remove", &[KEY], &body).await, 501, "reload not supported");
    bare.failing_reload("disk gone");
    assert_denied(&bare.post("/teamclaude/account-remove", &[KEY], &body).await, 500, "reload failed");

    let open = make(json!({"proxy": {}, "upstream": NOWHERE})).await;
    remove(&open);
    open.count_reloads();
    let foreign = open.post("/teamclaude/account-remove", &[("host", "attacker.example")], &body).await;
    assert_denied(&foreign, 403, "the Host header does not name this proxy");
    let forwarded = open.post("/teamclaude/account-remove", &[("x-forwarded-for", "203.0.113.9")], &body).await;
    assert_denied(&forwarded, 403, "the account removal route serves only this machine");
}

// js: account-release.test.js:75
#[tokio::test(flavor = "local")]
async fn a_release_answers_what_it_released() {
    let account = |name: &str| {
        json!({"name": name, "type": "oauth", "accessToken": format!("t-{name}"), "refreshToken": "r",
            "expiresAt": now_ms() + HOUR})
    };
    let options = ManagerOptions { distribute_sessions: json!(true), ..ManagerOptions::default() };
    let rig = rig_with(json!([account("a0"), account("a1")]), keyed(NOWHERE), options, |_| {}).await;
    for (account, days) in rig.manager.list().iter().zip([100.0, 10.0]) {
        account.update(|a| {
            a.quota.unified_7d = Some(0.1);
            a.quota.unified_7d_reset = Some(now_ms() + days * HOUR);
        });
    }
    rig.manager.session_tracker.borrow_mut().touch("running", 0, "unified7d", now_ms());
    let release = async |body: &str| rig.send("POST", "/teamclaude/account-release", &[KEY], body).await;
    let done = release(r#"{"account":"a0"}"#).await;
    assert_eq!(
        (done.status, done.json()),
        (200, json!({"ok": true, "account": "a0", "released": 1, "stillCurrent": false}))
    );
    let missing = release("{}").await;
    assert_eq!((missing.status, &missing.json()["accounts"]), (400, &json!(["a0", "a1"])));
    assert_eq!(release(r#"{"account":"nobody"}"#).await.status, 404);
    assert_eq!(release("{not json").await.status, 400);
}

// ── Threshold ────────────────────────────────────────────────

struct Threshold {
    home: TempHome,
    rig: Rig,
    reloads: Calls,
}

impl Threshold {
    async fn new(extra: Value) -> Self {
        let home = TempHome::new();
        let accounts = api_keys(&["alice@example.com", "bob@example.com"]);
        let mut config = json!({"proxy": {"port": 3, "apiKey": "tc-test"}, "accounts": accounts});
        config.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        home.write_config(&config);
        let rig = rig(accounts, with_client_key(NOWHERE)).await;
        let reloads = rig.count_reloads();
        Self { home, rig, reloads }
    }

    async fn set(&self, percent: Value) -> RawResponse {
        self.rig.post("/teamclaude/threshold", &[], &json!({"percent": percent})).await
    }

    fn stored(&self) -> Option<f64> {
        self.home.read_config()["switchThreshold"].as_f64()
    }
}

// js: server-threshold.test.js:76
// js: server-threshold.test.js:88
// js: server-threshold.test.js:99
// js: server-threshold.test.js:106
// js: server-threshold.test.js:150
#[tokio::test(flavor = "local")]
async fn a_threshold_is_stored_as_a_ratio_and_applied() {
    let t = Threshold::new(json!({"switchThreshold": {"default": 0.98, "unified7d": 0.8}})).await;
    let first = t.set(json!(90)).await;
    assert_eq!((first.status, &first.json()["switchThreshold"]), (200, &json!(0.9)));
    assert_eq!((&first.json()["dropped"], t.stored()), (&json!(["unified7d"]), Some(0.9)));
    // Another writer's edits survive: the file is read again under its lock.
    let mut disk = t.home.read_config();
    disk["distributeSessions"] = json!("adaptive");
    disk["accounts"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "carol@example.com", "type": "apikey", "apiKey": "k3"}));
    t.home.write_config(&disk);
    for (percent, ratio) in [(json!(91), 0.91), (json!(91.55), 0.916), (json!("85"), 0.85), (json!(88), 0.88)] {
        let done = t.set(percent).await;
        assert_eq!(done.json(), json!({"ok": true, "switchThreshold": ratio, "dropped": []}));
        assert_eq!(t.stored(), Some(ratio));
    }
    assert_eq!(t.reloads.len(), 5);
    let after = t.home.read_config();
    assert_eq!((&after["distributeSessions"], after["accounts"].as_array().unwrap().len()), (&json!("adaptive"), 3));
}

// js: server-threshold.test.js:118
// js: server-threshold.test.js:131
// js: server-threshold.test.js:141
// js: server-threshold.test.js:198
// js: server-threshold.test.js:224
#[tokio::test(flavor = "local")]
async fn a_refused_threshold_writes_nothing() {
    let t = Threshold::new(json!({"switchThreshold": 0.95})).await;
    for percent in [json!(0), json!(101), json!(-5), json!("ninety"), json!(true), json!([95]), json!(null), json!({})]
    {
        assert_denied(&t.set(percent).await, 400, "1 to 100");
    }
    let absent = t.rig.post("/teamclaude/threshold", &[], &json!({})).await;
    assert_denied(&absent, 400, "1 to 100");
    assert_eq!(t.rig.send("POST", "/teamclaude/threshold", &[], "not json").await.status, 400);
    let client = t.rig.post("/teamclaude/threshold", &[CLIENT], &json!({"percent": 50})).await;
    assert_denied(&client, 403, "client key");
    assert_eq!(t.rig.get("/teamclaude/threshold", &[]).await.status, 404);
    assert_eq!((t.stored(), t.reloads.len()), (Some(0.95), 0));
    let shared = t.rig.post("/teamclaude/threshold", &[KEY], &json!({"percent": 50})).await;
    assert_eq!((shared.status, t.stored(), t.reloads.len()), (200, Some(0.5), 1));
}

// js: server-threshold.test.js:169
// js: server-threshold.test.js:181
#[tokio::test(flavor = "local")]
async fn a_threshold_that_cannot_be_applied_says_so() {
    let t = Threshold::new(json!({"switchThreshold": 0.95})).await;
    t.rig.failing_reload("boom");
    assert_denied(&t.set(json!(93)).await, 500, "saved");
    assert_eq!(t.stored(), Some(0.93));

    let bare = rig(api_keys(&["a"]), keyed(NOWHERE)).await;
    let refused = bare.post("/teamclaude/threshold", &[], &json!({"percent": 80})).await;
    assert_denied(&refused, 501, "not supported");
    assert_eq!(t.stored(), Some(0.93));
}

// ── Sessions ─────────────────────────────────────────────────

const SESSION: &str = "3f2a1b9c-0000-4000-8000-000000000001";

async fn sessions(options: ManagerOptions) -> Rig {
    rig_with(api_keys(&["a", "b"]), with_client_key(NOWHERE), options, |_| {}).await
}

fn advising() -> ManagerOptions {
    ManagerOptions {
        session_advice: json!({"enabled": true}),
        expiry_routing: json!({"enabled": true}),
        ..ManagerOptions::default()
    }
}

// js: session-advice-endpoint.test.js:96
// js: session-advice-endpoint.test.js:120
#[tokio::test(flavor = "local")]
async fn session_advice_is_for_the_operator() {
    let rig = sessions(ManagerOptions { session_advice: json!({"enabled": true}), ..ManagerOptions::default() }).await;
    let body = rig.get("/teamclaude/session-advice?session=9d0e4c11", &[KEY]).await.json();
    assert_eq!(
        (&body["account"], &body["reason"], &body["recommendation"]),
        (&Value::Null, &json!("unknown-session"), &Value::Null)
    );
    let path = format!("/teamclaude/session-advice?session={SESSION}");
    assert_denied(&rig.get(&path, &[CLIENT]).await, 403, "cannot read session advice");
    let decline = json!({"sessionId": SESSION});
    assert_eq!(rig.post("/teamclaude/session-advice/decline", &[CLIENT], &decline).await.status, 403);
    assert!(rig.manager.advice_cooldowns.borrow().is_empty());
    assert_eq!(rig.get(&path, &[KEY]).await.status, 200);
    for query in ["?session=not%20a%20session", ""] {
        let refused = rig.get(&format!("/teamrouter/session-advice{query}"), &[KEY]).await;
        assert_denied(&refused, 400, "missing or malformed \"session\"");
    }
}

/// Two accounts in front of an upstream that reports 5000 input tokens for the "main task" and 50 for anything else.
async fn working(options: ManagerOptions) -> (FakeUpstream, Rig) {
    let upstream = FakeUpstream::start(|req| {
        let main = String::from_utf8_lossy(&req.body).contains("main task");
        let usage = json!({"input_tokens": if main { 5000 } else { 50 }, "output_tokens": 1});
        Reply::json(200, &json!({"id": "msg", "type": "message", "content": [], "usage": usage}))
    })
    .await;
    let rig = rig_with(api_keys(&["a", "b"]), keyed(&upstream.url()), options, |_| {}).await;
    (upstream, rig)
}

async fn say(rig: &Rig, content: &str) {
    let body = json!({"model": "claude-opus-4-1", "max_tokens": 1, "messages": [{"role": "user", "content": content}]});
    let headers = [KEY, ("x-claude-code-session-id", SESSION)];
    assert_eq!(rig.post("/v1/messages", &headers, &body).await.status, 200);
}

async fn advice(rig: &Rig, route: &str) -> Value {
    rig.get(&format!("{route}?session={SESSION}"), &[KEY]).await.json()
}

// js: session-advice-endpoint.test.js:77
#[tokio::test(flavor = "local")]
async fn a_sessions_account_and_context_are_told_also_without_advice() {
    let (_upstream, rig) = working(ManagerOptions::default()).await;
    say(&rig, "main task").await;
    let expected = json!({"session": SESSION, "account": "a", "via": "affinity", "context": 5000,
        "advice": {"enabled": false, "ask": false}, "recommendation": null, "reason": "disabled"});
    for route in ["/teamclaude/session-advice", "/teamrouter/session-advice"] {
        assert_eq!(js::stringify(&advice(&rig, route).await), js::stringify(&expected), "{route}");
    }
    for query in ["?session=not%20a%20session", ""] {
        assert_eq!(rig.get(&format!("/teamclaude/session-advice{query}"), &[KEY]).await.status, 400, "{query}");
    }
    let unknown = rig.get("/teamclaude/session-advice?session=9d0e4c11", &[KEY]).await.json();
    assert_eq!(unknown["reason"], "disabled");
}

// js: session-advice-endpoint.test.js:106
#[tokio::test(flavor = "local")]
async fn of_several_conversations_the_main_one_is_told() {
    let options = ManagerOptions { distribute_sessions: json!(true), ..ManagerOptions::default() };
    let (upstream, rig) = working(options).await;
    say(&rig, "sub task").await;
    say(&rig, "main task").await;
    let told = advice(&rig, "/teamclaude/session-advice").await;
    let served = upstream.requests()[1].header("x-api-key").unwrap().replace("sk-", "");
    assert_eq!((&told["context"], &told["via"], &told["account"]), (&json!(5000), &json!("affinity"), &json!(served)));
}

// js: session-advice-endpoint.test.js:135
#[tokio::test(flavor = "local")]
async fn a_decline_holds_the_advice() {
    let (_upstream, rig) = working(advising()).await;
    say(&rig, "main task").await;
    let decline =
        async |id: &str| rig.post("/teamclaude/session-advice/decline", &[KEY], &json!({"sessionId": id})).await;
    assert_eq!(decline("bad id").await.status, 400);
    assert_eq!(decline(SESSION).await.json(), json!({"ok": true, "recorded": true}));
    assert_eq!(advice(&rig, "/teamclaude/session-advice").await["reason"], "cooldown");

    let off = sessions(ManagerOptions::default()).await;
    let answer = off.post("/teamclaude/session-advice/decline", &[KEY], &json!({"sessionId": SESSION})).await;
    assert_eq!(answer.json(), json!({"ok": true, "recorded": false}));
    assert!(off.manager.advice_cooldowns.borrow().is_empty());
}

// js: session-advice-endpoint.test.js:154
#[tokio::test(flavor = "local")]
async fn a_session_pin_starts_the_cooldown_only_while_advice_is_on() {
    let on = sessions(advising()).await;
    let pin = async |rig: &Rig, account: Value| {
        let body = json!({"sessionId": SESSION, "account": account});
        rig.post("/teamclaude/session-pin", &[KEY], &body).await
    };
    let cleared = pin(&on, Value::Null).await;
    let expected = json!({"ok": true, "sessionId": SESSION, "account": null, "cleared": false, "seen": false});
    assert_eq!((cleared.status, cleared.json()), (200, expected));
    assert!(on.manager.advice_cooldowns.borrow().is_empty(), "clearing a pin is no move");
    let printed = console::capture();
    let pinned = pin(&on, json!("b")).await;
    let expected = json!({"ok": true, "sessionId": SESSION, "account": "b", "seen": false, "eligible": true});
    assert_eq!((pinned.status, pinned.json()), (200, expected));
    assert!(printed.text().contains("[TeamClaude] Session 3f2a1b9c pinned to account \"b\" (manual)"));
    assert!(on.manager.advice_cooldowns.borrow().contains_key(SESSION));
    assert_eq!(pin(&on, Value::Null).await.json()["cleared"], true);
    assert_eq!(pin(&on, json!("nobody")).await.status, 404);
    let missing = on.post("/teamclaude/session-pin", &[KEY], &json!({"sessionId": SESSION})).await;
    assert_denied(&missing, 400, "null clears the pin");

    let off = sessions(ManagerOptions::default()).await;
    assert_eq!(pin(&off, json!("b")).await.status, 200);
    assert!(off.manager.advice_cooldowns.borrow().is_empty());
    let decline = off.post("/teamclaude/session-advice/decline", &[KEY], &json!({"sessionId": SESSION})).await;
    assert_eq!(decline.json(), json!({"ok": true, "recorded": false}));
}

// js: session-pin.test.js:136
// js: session-pin.test.js:162
#[tokio::test(flavor = "local")]
async fn a_session_pin_needs_a_well_formed_session_an_account_and_the_operator() {
    let rig = sessions(ManagerOptions::default()).await;
    let pin = async |body: Value, key: (&str, &str)| rig.post("/teamclaude/session-pin", &[key], &body).await;
    for session in [Value::Null, json!(""), json!("has space"), json!("x".repeat(129)), json!(7)] {
        assert_denied(&pin(json!({"sessionId": session, "account": "b"}), KEY).await, 400, "sessionId");
    }
    assert_denied(&pin(json!({}), KEY).await, 400, "sessionId");
    for body in [json!({"sessionId": SESSION, "account": "  "}), json!({"sessionId": SESSION, "account": 3})] {
        assert_eq!(pin(body, KEY).await.status, 400);
    }
    assert_eq!(rig.send("POST", "/teamclaude/session-pin", &[KEY], "{not json").await.status, 400);
    let unknown = pin(json!({"sessionId": SESSION, "account": "nobody"}), KEY).await;
    assert_eq!((unknown.status, &unknown.json()["accounts"]), (404, &json!(["a", "b"])));

    let whole = json!({"sessionId": SESSION, "account": "b"});
    let refused = pin(whole.clone(), CLIENT).await;
    assert_eq!(
        (refused.status, refused.json()),
        (403, json!({"ok": false, "error": "a client key cannot pin sessions"}))
    );
    assert_eq!(rig.manager.session_pins.borrow_mut().get(Some(SESSION), now_ms()), None);
    let unseen = pin(whole, KEY).await;
    assert_eq!((unseen.status, &unseen.json()["seen"]), (200, &json!(false)));
    assert_eq!(rig.manager.session_pins.borrow_mut().get(Some(SESSION), now_ms()).as_deref(), Some("b"));
}

// js: manual-switch-priority.test.js:556
#[tokio::test(flavor = "local")]
async fn a_switch_reports_that_it_is_outranked_and_a_session_pin_is_not() {
    let accounts = json!([
        {"name": "automatic", "type": "apikey", "apiKey": "1", "priority": 0},
        {"name": "manual", "type": "apikey", "apiKey": "2", "priority": 10},
    ]);
    let options = ManagerOptions { distribute_sessions: json!("adaptive"), ..ManagerOptions::default() };
    let rig = rig_with(accounts, keyed(NOWHERE), options, |_| {}).await;
    let switched = switch(&rig, json!("manual")).await.json();
    assert_eq!(switched["eligible"], false);
    let reason = switched["reason"].as_str().unwrap();
    assert!(reason.contains("outranked by higher-priority account \"automatic\""), "{reason}");
    let pin = json!({"sessionId": SESSION, "account": "manual"});
    let pinned = rig.post("/teamclaude/session-pin", &[], &pin).await.json();
    assert_eq!((&pinned["eligible"], pinned.get("reason")), (&json!(true), None));
}

// js: subscription-switch.test.js:19
#[tokio::test(flavor = "local")]
async fn a_switch_to_a_subscription_with_credits_is_followed_past_its_week() {
    use crate::oauth::normalize_usage_payload;
    for weekly in [98, 100] {
        let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({"ok": true}))).await;
        let accounts = json!([
            {"name": "subscriber@example.com", "type": "oauth", "accessToken": "subscription-token",
                "expiresAt": now_ms() + HOUR, "allowExtraUsage": true, "preferExtraUsage": true},
            {"name": "api", "type": "apikey", "apiKey": "api-key", "priority": 100},
        ]);
        let rig = rig(accounts, keyed(&upstream.url())).await;
        rig.manager.current_index.set(1);
        let usage = json!({
            "five_hour": {"utilization": 0}, "seven_day": {"utilization": weekly},
            "extra_usage": {"is_enabled": true, "user_disabled": false},
            "spend": {"used": {"amount_minor": 0, "currency": "GBP", "exponent": 2},
                "limit": {"amount_minor": 15000, "currency": "GBP", "exponent": 2}},
        });
        rig.manager.apply_usage_data(0, &normalize_usage_payload(&usage, now_ms()));
        let switched = switch(&rig, json!("subscriber@example.com")).await;
        assert_eq!(switched.json(), json!({"ok": true, "account": "subscriber@example.com", "eligible": true}));
        for _ in 0..2 {
            let message = json!({"model": "claude-opus-5", "max_tokens": 1, "messages": []});
            let answer = rig.post("/v1/messages", &[], &message).await;
            assert_eq!((answer.status, answer.json()), (200, json!({"ok": true})));
            let status = rig.manager.get_status(false);
            assert_eq!(status["currentAccount"], "subscriber@example.com");
            assert_eq!(status["accounts"][0]["onExtraUsage"], json!(weekly == 100));
        }
        let seen: Vec<_> = upstream.requests().iter().map(|r| r.header("authorization").map(str::to_string)).collect();
        assert_eq!(seen, vec![Some("Bearer subscription-token".to_string()); 2]);
    }
}

// ── Drain ────────────────────────────────────────────────────

const START: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n";
const STOP: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// An upstream that holds a request with `x-test-hold` open until the gate opens.
async fn holding(gate: &crate::support::Gate) -> FakeUpstream {
    let gate = gate.clone();
    FakeUpstream::start(move |req| match req.header("x-test-hold") {
        Some(_) => Reply::sse().chunk(START).wait(&gate).chunk(STOP).end(),
        None => Reply::json(200, &json!({"type": "message"})),
    })
    .await
}

const MESSAGE: &str = r#"{"model":"claude-test","messages":[]}"#;

async fn open_stream(rig: &Rig) -> crate::support::RawClient {
    let mut client = crate::support::RawClient::connect(rig.port).await;
    client.request("POST", "/v1/messages", &[KEY, ("x-test-hold", "1")], MESSAGE.as_bytes()).await;
    client.read_until("message_start").await;
    client
}

// js: server-drain.test.js:94
// js: server-drain.test.js:124
// js: server-drain.test.js:141
#[tokio::test(flavor = "local")]
async fn a_drain_refuses_the_new_finishes_the_old_and_is_lifted() {
    let gate = crate::support::Gate::new();
    let upstream = holding(&gate).await;
    let printed = console::capture();
    let mut shared = None;
    let rig = rig_with(api_keys(&["acct"]), keyed(&upstream.url()), ManagerOptions::default(), |context| {
        shared = Some(context.drain.clone());
    });
    let (rig, drain) = (rig.await, shared.unwrap());
    let state = async || rig.get("/teamclaude/status", &[KEY]).await.json()["drain"].clone();
    assert_eq!(state().await, json!({"draining": false, "since": null, "inFlight": 0}));
    let mut open = open_stream(&rig).await;
    let drained = rig.send("POST", "/teamclaude/drain", &[KEY], "").await;
    assert_eq!((drained.status, &drained.json()["draining"]), (200, &json!(true)));
    let during = state().await;
    assert_eq!((&during["draining"], &during["inFlight"]), (&json!(true), &json!(1)));
    assert!(js::date::parse(during["since"].as_str().unwrap()).is_finite());

    let mut client = crate::support::RawClient::connect(rig.port).await;
    client.request("POST", "/v1/messages", &[KEY], MESSAGE.as_bytes()).await;
    let refused = client.read_response().await.unwrap();
    assert_eq!((refused.status, refused.header("connection").as_deref()), (503, Some("close")));
    assert!(refused.header("retry-after").unwrap().parse::<u32>().is_ok());
    let error = &refused.json()["error"];
    assert_eq!((&error["type"], &error["details"]["error_code"]), (&json!("overloaded_error"), &json!("draining")));
    assert!(error["message"].as_str().unwrap().contains("draining"));
    assert_eq!((upstream.requests().len(), drain.status().in_flight), (1, 1));

    gate.open();
    open.read_until("message_stop").await;
    assert!(crate::support::within("the drain", drain.wait_for_idle(f64::INFINITY)).await);
    let after = state().await;
    assert_eq!((&after["inFlight"], &after["since"]), (&json!(0), &during["since"]));

    let back = rig.send("POST", "/teamclaude/undrain", &[KEY], "").await;
    assert_eq!((back.status, &back.json()["draining"]), (200, &json!(false)));
    assert_eq!(rig.send("POST", "/v1/messages", &[KEY], MESSAGE).await.status, 200);
    assert_eq!(upstream.requests().len(), 2);
    assert!(printed.text().contains("Draining: new requests get 503 until /teamclaude/undrain (1 in flight)"));
    assert!(printed.text().contains("Drain lifted: accepting new requests"));
}

// js: server-drain.test.js:165
// js: server-drain.test.js:183
// js: server-drain.test.js:194
#[tokio::test(flavor = "local")]
async fn only_the_operator_drains_and_a_client_that_leaves_is_not_waited_for() {
    let upstream = holding(&crate::support::Gate::new()).await;
    let _printed = console::capture();
    let (rig, _) = scoped(&upstream, json!({})).await;
    let draining = async || rig.get("/teamclaude/status", &[KEY]).await.json()["drain"]["draining"].clone();
    for key in [FULL, SCOPED] {
        for path in ["/teamclaude/drain", "/teamclaude/undrain"] {
            let refused = rig.send("POST", path, &[key], "").await;
            assert_eq!((refused.status, &refused.json()["ok"]), (403, &json!(false)));
        }
    }
    assert_denied(&rig.send("POST", "/teamclaude/drain", &[KEY, EVIL], "").await, 403, "cross-origin");
    assert_eq!(draining().await, false);
    let open = open_stream(&rig).await;
    assert_eq!(rig.get("/teamclaude/status", &[KEY]).await.json()["drain"]["inFlight"], 1);
    drop(open);
    upstream.all_closed().await;
    let idle = async { while rig.get("/teamclaude/status", &[KEY]).await.json()["drain"]["inFlight"] != 0 {} };
    crate::support::within("nothing in flight", idle).await;
    rig.send("POST", "/teamclaude/drain", &[KEY], "").await;
    assert_eq!(rig.send("POST", "/teamclaude/undrain", &[FULL], "").await.status, 403);
    assert_eq!(draining().await, true);
}

// ── Status, quota, usage ─────────────────────────────────────

fn team() -> Value {
    json!([{"name": "team", "type": "oauth", "accessToken": "token", "rateLimitTier": "default_raven", "seatTier": "team_standard"}])
}

// js: quota-endpoint.test.js:11
#[tokio::test(flavor = "local")]
async fn the_quota_is_answered_here_with_what_the_application_adds() {
    let upstream = upstream().await;
    let rig = rig(team(), keyed(&upstream.url())).await;
    rig.manager.list()[0].update(|a| (a.quota.unified_5h, a.quota.unified_7d) = (Some(0.25), Some(0.05)));
    let warmup = json!({
        "enabled": true, "mode": "reset", "timezone": "Europe/Moscow", "resetTime": "15:30", "warmupTime": "10:30",
        "windowSeconds": 18_000, "nextWarmupAt": "2026-09-02T07:30:00.000Z",
        "nextTargetResetAt": "2026-09-02T12:30:00.000Z", "missedRunPolicy": "skip",
    });
    let extra = json!({"warmup": warmup});
    rig.hooks.get_quota_extra.set(Rc::new(move || extra.clone()));
    let response = rig.get("/teamclaude/quota", &[]).await;
    let body = response.json();
    assert_eq!((response.status, &body["accounts"][0]["name"]), (200, &json!("team")));
    assert_eq!(body["accounts"][0]["tier"]["weight"].as_f64(), Some(1.0));
    assert_eq!(body["aggregate"]["fiveHour"]["remaining"], 0.75);
    assert_eq!(body["aggregate"]["weeklySonnet"]["remaining"], 0.95);
    assert_eq!(body["warmup"], warmup);
    assert!(upstream.requests().is_empty());
}

// js: quota-endpoint.test.js:71
#[tokio::test(flavor = "local")]
async fn a_hook_that_fails_is_a_502() {
    let rig = rig(team(), keyed(NOWHERE)).await;
    rig.hooks.get_quota_extra.set(Rc::new(|| panic!("bad warm-up schedule")));
    let printed = console::capture();
    let response = rig.get("/teamclaude/quota", &[]).await;
    let expected = json!({"type": "error", "error": {"type": "proxy_error", "message": "Internal proxy error"}});
    assert_eq!((response.status, response.json()), (502, expected));
    assert!(printed.text().contains("Unhandled error: bad warm-up schedule"));
}

#[tokio::test(flavor = "local")]
async fn the_status_has_the_applications_part_in_front_and_the_servers_behind() {
    let mut config = with_client_key(NOWHERE);
    config["proxy"]["clientKeys"][0]["weeklyUsd"] = json!(5);
    let rig = rig(api_keys(&["a", "b"]), config).await;
    rig.hooks.get_status_extra.set(Rc::new(|| json!({"server": {"port": 1}, "sessions": "hidden by ours"})));
    rig.hooks.describe_auto_redeem.set(Rc::new(|a| if a.name() == "b" { json!({"held": true}) } else { Value::Null }));
    let response = rig.get("/teamclaude/status", &[]).await;
    assert!(response.text().starts_with("{\n  \"server\": {\n    \"port\": 1\n"));
    let body = response.json();
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    assert_eq!(keys[..2], ["server", "sessions"]);
    assert_eq!(keys[keys.len() - 4..], ["caller", "clientLimits", "upstreamPool", "drain"]);
    assert_eq!(body["sessions"]["active"], 0);
    assert_eq!(
        (&body["accounts"][0]["autoRedeem"], &body["accounts"][1]["autoRedeem"]["held"]),
        (&Value::Null, &json!(true))
    );
    assert_eq!((&body["clientLimits"][0]["name"], &body["clientLimits"][0]["remainingUsd"]), (&json!("ci"), &json!(5)));
    assert_eq!(body["upstreamPool"]["perOriginLimit"], 256);
}

// js: usage-route.test.js:17
// js: usage-route.test.js:53
// js: usage-route.test.js:69
#[tokio::test(flavor = "local")]
async fn the_usage_route_serves_each_window_without_a_credential() {
    let config = json!({"proxy": {"clientKeys": [{"name": "laptop", "key": "tc-test"}]}, "upstream": NOWHERE});
    let store = open_usage_store(StoreOptions { path: ":memory:".into(), ..StoreOptions::default() });
    let row = json!({"caller": "laptop", "model": "m", "account": "a", "input": 10, "output": 5});
    record_request(&store, &row);
    let kept = store.clone();
    let rig =
        rig_with(api_keys(&["a"]), config.clone(), ManagerOptions::default(), |context| context.usage_store = kept)
            .await;
    for window in ["5h", "24h", "7d", "30d"] {
        let response = rig.get(&format!("/teamclaude/usage?window={window}"), &[KEY]).await;
        let body = response.json();
        assert_eq!((response.status, &body["window"], &body["available"]), (200, &json!(window), &json!(true)));
        assert_eq!(body["totals"]["tokens"].as_f64(), Some(15.0));
        assert_eq!(
            (&body["callers"][0]["caller"], body["callers"][0]["share"].as_f64()),
            (&json!("laptop"), Some(1.0))
        );
        assert_eq!(body["callerModels"][0]["caller"], "laptop");
        for secret in ["apiKey", "accessToken", "refreshToken", "tc-test", "sk-ant"] {
            assert!(!response.text().contains(secret), "{secret}");
        }
    }
    for query in ["?window=1y", "?window=__proto__", "?window=toString", ""] {
        assert_eq!(rig.get(&format!("/teamclaude/usage{query}"), &[KEY]).await.status, 400, "{query}");
    }
    let without = super::super::test_rig::rig(api_keys(&["a"]), config).await;
    let response = without.get("/teamclaude/usage?window=5h", &[KEY]).await;
    assert_eq!((response.status, &response.json()["available"]), (200, &json!(false)));
}

// js: oauth-usage.test.js:396
// js: oauth-usage.test.js:418
// js: oauth-usage.test.js:439
#[tokio::test(flavor = "local")]
async fn the_subscription_usage_is_the_pools_and_behind_the_key() {
    let upstream = FakeUpstream::start(|_| Reply::json(401, &json!({}))).await;
    let rig = rig(team(), keyed(&upstream.url())).await;
    rig.manager.list()[0].update(|a| {
        (a.quota.unified_5h, a.quota.unified_5h_reset) = (Some(0.25), Some(now_ms() + HOUR));
    });
    let expected = crate::oauth_usage::oauth_usage(&rig.manager.get_quota_summary());
    assert_eq!(expected["five_hour"]["utilization"], 25.0);
    for query in ["", "?cedar_ember=1", "?at_wall=1&skip_spend=1", "?at_wall=1&cedar_ember=1&skip_spend=1"] {
        let response = rig.get(&format!("/api/oauth/usage{query}"), &[KEY]).await;
        assert_eq!((response.status, response.header("content-type").as_deref()), (200, Some("application/json")));
        assert_eq!(response.text(), js::stringify_indent(&expected, 2), "{query}");
    }
    let forwarded = ("x-forwarded-for", "203.0.113.7");
    for path in ["/api/oauth/usage?cedar_ember=1", "/teamclaude/quota"] {
        let refused = rig.get(path, &[forwarded]).await;
        let error =
            json!({"type": "error", "error": {"type": "authentication_error", "message": "Invalid proxy API key"}});
        assert_eq!((refused.status, refused.json()), (401, error));
        for key in [KEY, ("authorization", "Bearer tc-test")] {
            assert_eq!(rig.get(path, &[forwarded, key]).await.status, 200, "{path} {key:?}");
        }
    }
    assert!(upstream.requests().is_empty());
}

// js: oauth-usage.test.js:463
#[tokio::test(flavor = "local")]
async fn a_pinned_address_answers_the_usage_route_here_too() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let rig = rig(json!([{"name": "pinned-account", "type": "apikey", "apiKey": "k"}]), keyed(&upstream.url())).await;
    let path = "/tc-acct/pinned-account/api/oauth/usage?at_wall=1";
    let answer = rig.get(path, &[("x-forwarded-for", "203.0.113.7"), KEY]).await;
    let expected = crate::oauth_usage::oauth_usage(&rig.manager.get_quota_summary());
    assert_eq!((answer.status, answer.json()), (200, expected));
    assert!(upstream.requests().is_empty());
}

// js: dashboard.test.js:253
#[tokio::test(flavor = "local")]
async fn a_page_of_this_origin_may_switch_and_another_may_not() {
    let rig = rig(api_keys(&["a", "b"]), keyed(NOWHERE)).await;
    let current = async || rig.get("/teamclaude/status", &[KEY]).await.json()["currentAccount"].clone();
    assert_eq!(current().await, "a");
    let own = format!("http://127.0.0.1:{}", rig.port);
    let here = [KEY, ("origin", own.as_str()), ("sec-fetch-site", "same-origin")];
    let switched = rig.post("/teamclaude/switch", &here, &json!({"account": "b"})).await;
    assert_eq!((switched.status, switched.json()), (200, json!({"ok": true, "account": "b", "eligible": true})));
    assert_eq!(current().await, "b");
    let elsewhere = [KEY, ("origin", "https://evil.example"), ("sec-fetch-site", "cross-site")];
    let refused = rig.post("/teamclaude/switch", &elsewhere, &json!({"account": "a"})).await;
    assert_denied(&refused, 403, "cross-origin");
    assert_eq!(current().await, "b");
}

// js: dashboard.test.js:295
#[tokio::test(flavor = "local")]
async fn a_page_of_this_origin_may_probe() {
    let rig = rig(api_keys(&["a"]), keyed(NOWHERE)).await;
    let calls = Calls::default();
    let log = calls.clone();
    rig.hooks.probe_quota.set(Rc::new(move || {
        log.push("probe");
        Box::pin(async { Ok(()) })
    }));
    let own = format!("http://127.0.0.1:{}", rig.port);
    let headers = [("origin", own.as_str()), ("sec-fetch-site", "same-origin")];
    let answer = rig.send("POST", "/teamclaude/probe", &headers, "").await;
    assert_eq!((answer.json(), calls.len()), (json!({"ok": true}), 1));
}

// js: dashboard.test.js:323
#[test]
fn status_names_the_current_account_of_each_provider() {
    let login = |name: &str| json!({"name": name, "type": "oauth", "accessToken": "t", "refreshToken": "r", "expiresAt": now_ms() + HOUR});
    let mut codex = login("codex");
    codex["provider"] = json!("codex");
    codex["accountId"] = json!("acct");
    let manager =
        crate::account_manager::AccountManager::new(&[login("claude"), codex], json!(0.98), ManagerOptions::default());
    let request = crate::account_manager::SelectionRequest {
        model: Some("gpt-5.6-sol".into()),
        provider: crate::provider::Provider::Codex,
        ..Default::default()
    };
    manager.get_active_account(&request);
    assert_eq!(manager.get_status(false)["currentAccounts"], json!({"anthropic": "claude", "codex": "codex"}));
}

// js: codex-reset-strategy.test.js:636
// js: codex-reset-strategy.test.js:738
#[tokio::test(flavor = "local")]
async fn status_tells_how_reset_credits_are_spent_when_the_hooks_are_there() {
    use crate::codex_reset_credits::{CodexRedeemerOptions, ResetCreditRedeemer};
    let codex = json!([{"name": "a", "type": "oauth", "provider": "codex", "accountId": "acct-a", "accessToken": "t",
        "refreshToken": "r", "expiresAt": now_ms() + HOUR}]);
    let clock = crate::clock::freeze(now_ms());
    let mut config = keyed(NOWHERE);
    config["autoRedeemResets"] = json!(true);
    config["autoRedeemMaxPerDay"] = json!(2);
    let rig = rig(codex, config).await;
    rig.manager.list()[0].update(|a| {
        (a.quota.unified_7d, a.quota.unified_7d_reset) = (Some(1.0), Some(now_ms() + 3.5 * 24.0 * HOUR));
    });
    let bare = rig.get("/teamclaude/status", &[KEY]).await.json();
    assert_eq!((bare["accounts"][0].get("autoRedeem"), bare.get("redeemPolicy")), (None, None));

    let options = CodexRedeemerOptions { config: Some(rig.config.clone()), ..CodexRedeemerOptions::default() };
    let redeemer = ResetCreditRedeemer::new(rig.manager.clone(), options);
    let (describing, telling) = (redeemer.clone(), redeemer);
    rig.hooks.describe_auto_redeem.set(Rc::new(move |account| {
        describing.describe(account).as_ref().map_or(Value::Null, crate::codex_reset_policy::Standing::to_json)
    }));
    rig.hooks.get_status_extra.set(Rc::new(move || json!({"redeemPolicy": telling.policy_status()})));
    let told = rig.get("/teamclaude/status", &[KEY]).await.json();
    let standing = json!({"armed": true, "exemptReason": null, "creditValueWeeks": 0.5, "daysToReset": 3.5});
    assert_eq!(told["accounts"][0]["autoRedeem"], standing);
    let policy = json!({"minDaysToReset": 0, "maxShare": 1, "maxPerDay": 2, "redeemedLast24h": 0});
    assert_eq!(js::stringify(&told["redeemPolicy"]), js::stringify(&policy));
    drop(clock);
}

// js: log-after-tui-patch.test.js:62
// js: log-after-tui-patch.test.js:82
#[tokio::test(flavor = "local")]
async fn what_the_server_says_later_goes_to_the_console_of_that_time() {
    let ip = FakeUpstream::start(|_| Reply::full(200, &[], "203.0.113.7")).await;
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({"ok": true}))).await;
    let config = json!({"proxy": {}, "upstream": upstream.url(), "egress": {"pin": "auto", "checkUrl": ip.url()}});
    let before = console::capture();
    let rig = rig(api_keys(&["a"]), config).await;
    let after = console::capture();
    let mut client = crate::support::RawClient::connect(rig.port).await;
    client.send("CONNECT 169.254.169.254:80 HTTP/1.1\r\nHost: 169.254.169.254:80\r\n\r\n").await;
    assert!(client.read_head().await.unwrap().starts_with("HTTP/1.1 403 Forbidden"));
    let answer = rig.post("/v1/messages", &[], &json!({"model": "x", "messages": []})).await;
    assert_eq!(answer.status, 200);
    let said = after.text();
    let refused = said.lines().find(|l| l.contains("CONNECT 169.254.169.254:80 refused: ")).unwrap();
    assert!(refused.contains("link-local"), "{refused}");
    assert!(said.contains("Egress pinned to 203.0.113.7"), "{said}");
    drop(after);
    assert_eq!(before.lines(), Vec::<String>::new());
}

// ── Keys of scope inference ──────────────────────────────────

const SCOPED: (&str, &str) = ("x-api-key", "tc-agent-inference");
const FULL: (&str, &str) = ("x-api-key", "tc-laptop-full");

async fn scoped(upstream: &FakeUpstream, change: Value) -> (Rig, Calls) {
    let mut proxy = json!({"apiKey": "tc-test", "mcp": "read", "clientKeys": [
        {"name": "agent", "key": "tc-agent-inference", "scope": "inference"},
        {"name": "laptop", "key": "tc-laptop-full"},
    ]});
    proxy.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
    let rig = rig(api_keys(&["acct"]), json!({"proxy": proxy, "upstream": upstream.url()})).await;
    let reloads = rig.count_reloads();
    (rig, reloads)
}

fn paths(upstream: &FakeUpstream) -> Vec<String> {
    upstream.requests().into_iter().map(|r| r.path).collect()
}

// js: client-key-scope.test.js:109
// js: client-key-scope.test.js:117
// js: client-key-scope.test.js:131
#[tokio::test(flavor = "local")]
async fn an_inference_key_has_the_model_api_and_nothing_else() {
    let upstream = upstream().await;
    let (rig, reloads) = scoped(&upstream, json!({})).await;
    let served = rig.post("/v1/messages", &[SCOPED], &json!({"model": "x", "messages": []})).await;
    assert_eq!((served.status, paths(&upstream)), (200, vec!["/v1/messages".to_string()]));
    for (method, path) in [
        ("GET", "/teamclaude/status"),
        ("POST", "/teamclaude/quota"),
        ("POST", "/teamclaude/reload"),
        ("POST", "/teamclaude/switch"),
        ("POST", "/teamclaude/probe"),
        ("POST", "/teamclaude/threshold"),
        ("POST", "/teamclaude/priority"),
        ("POST", "/teamclaude/disable"),
        ("POST", "/teamclaude/account-cordon"),
        ("POST", "/teamclaude/account-remove"),
        ("POST", "/teamclaude/account-release"),
        ("POST", "/teamclaude/session-pin"),
        ("POST", "/teamclaude/drain"),
        ("POST", "/teamclaude/undrain"),
        ("GET", "/teamclaude/resets"),
        ("POST", "/teamclaude/resets/read"),
        ("POST", "/teamclaude/resets/redeem"),
        ("POST", "/teamclaude/login/start"),
        ("POST", "/teamclaude/login/finish"),
        ("POST", "/teamclaude/login/cancel"),
        ("POST", "/teamclaude/mcp"),
        ("GET", "/teamclaude/mcp"),
        ("POST", "/teamclaude/no-such-route"),
        ("GET", "/%74eamclaude/status"),
        ("POST", "/%74eamclaude/reload"),
        ("GET", "/teamrouter/status"),
        ("POST", "/teamrouter/reload"),
        ("GET", "/%74eamrouter/status"),
        ("POST", "/teamclaude%2Freload"),
        ("POST", "/teamclaude\\reload"),
    ] {
        let body = if method == "POST" { r#"{"account":"acct","percent":50}"# } else { "" };
        let refused = rig.send(method, path, &[SCOPED], body).await;
        assert_denied(&refused, 403, "scoped to inference");
    }
    assert_eq!((upstream.requests().len(), reloads.len()), (1, 0));
}

// js: client-key-scope.test.js:161
#[tokio::test(flavor = "local")]
async fn a_key_without_a_scope_keeps_its_control_routes() {
    let upstream = upstream().await;
    let (rig, reloads) = scoped(&upstream, json!({})).await;
    let caller = rig.get("/teamclaude/status", &[FULL]).await.json()["caller"].clone();
    assert_eq!((&caller["kind"], &caller["client"], caller.get("scope")), (&json!("client"), &json!("laptop"), None));
    assert!(caller["refused"].as_array().unwrap().contains(&json!("/teamclaude/priority")));
    assert_eq!(rig.send("POST", "/teamclaude/reload", &[FULL], "").await.status, 200);
    assert_eq!(reloads.len(), 1);
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    assert_eq!(rig.post("/teamclaude/mcp", &[FULL], &list).await.status, 200);
    let served = rig.post("/v1/messages", &[FULL], &json!({"model": "x", "messages": []})).await;
    assert_eq!((served.status, paths(&upstream)), (200, vec!["/v1/messages".to_string()]));
}

// js: client-key-scope.test.js:244
#[tokio::test(flavor = "local")]
async fn a_mistyped_scope_on_the_only_key_does_not_open_the_gate() {
    let _printed = console::capture();
    let upstream = upstream().await;
    let keys = json!([{"name": "typo", "key": "typo-key", "scope": "inferance"}]);
    let (rig, _) = scoped(&upstream, json!({"apiKey": null, "trustLoopback": false, "clientKeys": keys})).await;
    let message = json!({"model": "x", "messages": []});
    let typo = ("x-api-key", "typo-key");
    assert_eq!(rig.post("/v1/messages", &[("x-api-key", "wrong-key")], &message).await.status, 401);
    assert_eq!(rig.post("/v1/messages", &[], &message).await.status, 401);
    assert_eq!(rig.post("/v1/messages", &[typo], &message).await.status, 200);
    assert_eq!(rig.get("/teamclaude/status", &[typo]).await.status, 403);
    assert_eq!(paths(&upstream), ["/v1/messages"]);
}

// js: client-key-scope.test.js:275
// js: client-key-scope.test.js:291
#[tokio::test(flavor = "local")]
async fn an_inference_key_is_refused_the_cliproxy_api_however_it_is_shown() {
    let upstream = upstream().await;
    let (rig, _) = scoped(&upstream, json!({"cliproxyApi": "read"})).await;
    let usage = r#"{"method":"GET","url":"https://api.anthropic.com/api/oauth/usage","auth_index":"x"}"#;
    for (method, path, body, served) in [
        ("GET", "/v0/management/auth-files", "", 200),
        ("GET", "/v0/%6danagement/auth-files", "", 200),
        ("POST", "/v0/management/api-call", usage, 404),
    ] {
        for name in ["x-api-key", "authorization", "x-management-key"] {
            let show = |key: &str| if name == "authorization" { format!("Bearer {key}") } else { key.to_string() };
            let refused = rig.send(method, path, &[(name, &show(SCOPED.1))], body).await;
            assert_denied(&refused, 403, "scoped to inference");
            let full = rig.send(method, path, &[(name, &show(FULL.1))], body).await;
            assert_eq!(full.status, served, "{name} {path}: {}", full.text());
        }
    }
    let (off, _) = scoped(&upstream, json!({})).await;
    for key in ["Bearer tc-laptop-full", "Bearer tc-test"] {
        assert_eq!(off.get("/v0/management/auth-files", &[("authorization", key)]).await.status, 404);
    }
    assert_eq!(off.get("/v0/management/auth-files", &[SCOPED]).await.status, 403);
    assert!(upstream.requests().is_empty());
}

const QUOTA_PATHS: [&str; 5] =
    ["/teamclaude/quota", "/teamrouter/quota?x=1", "/teamclaude/%71uota", "/%74eamrouter/quota", "/teamclaude%2Fquota"];

// js: client-key-scope-quota.test.js:79
// js: client-key-scope-quota.test.js:94
// js: client-key-scope-quota.test.js:116
// js: client-key-scope-quota.test.js:132
#[tokio::test(flavor = "local")]
async fn an_inference_key_reads_the_pools_aggregate_alone() {
    let upstream = upstream().await;
    let accounts = json!([{"name": "owner@example.com", "type": "oauth", "accessToken": "at", "refreshToken": "rt",
        "expiresAt": now_ms() + HOUR, "rateLimitTier": "default_claude_max_20x", "accountUuid": "acct-uuid-1234"}]);
    let _clock = crate::clock::freeze(1_790_000_000_000.0);
    let proxy = json!({"apiKey": "tc-test", "clientKeys": [
        {"name": "friend", "key": "tc-agent-inference", "scope": "inference"},
        {"name": "laptop", "key": "tc-laptop-full"},
    ]});
    let rig = rig(accounts, json!({"proxy": proxy, "upstream": upstream.url()})).await;
    rig.manager.list()[0].update(|a| {
        let q = &mut a.quota;
        (q.unified_5h, q.unified_5h_reset, q.unified_5h_seen_at) = (Some(0.25), Some(now_ms() + HOUR), Some(now_ms()));
    });
    let reloads = rig.count_reloads();
    rig.hooks.get_quota_extra.set(Rc::new(|| json!({"warmup": {"enabled": false}})));
    let summary = rig.manager.get_quota_summary();
    assert!(summary["aggregate"]["fiveHour"].is_object());
    let mut whole = summary.clone();
    whole["warmup"] = json!({"enabled": false});
    for path in QUOTA_PATHS {
        let scoped = rig.get(path, &[SCOPED]).await;
        assert_eq!((scoped.status, scoped.header("cache-control").as_deref()), (200, Some("no-store")), "{path}");
        assert_eq!(js::stringify(&scoped.json()), js::stringify(&json!({"aggregate": summary["aggregate"]})), "{path}");
        for key in [FULL, KEY] {
            let full = rig.get(path, &[key]).await;
            assert_eq!((full.status, full.header("cache-control").as_deref()), (200, Some("no-store")));
            assert_eq!(js::stringify(&full.json()), js::stringify(&whole), "{path}");
        }
    }
    for (method, path) in [
        ("GET", "/teamclaude/status"),
        ("GET", "/teamclaude/usage"),
        ("POST", "/teamclaude/reload"),
        ("POST", "/teamclaude/quota"),
        ("HEAD", "/teamclaude/quota"),
        ("GET", "/teamclaude/quota/x"),
        ("GET", "/teamclaude/quota/"),
        ("GET", "/teamclaude/quotas"),
        ("GET", "/teamrouter/quotas"),
    ] {
        let refused = rig.send(method, path, &[SCOPED], "").await;
        assert_eq!(refused.status, 403, "{method} {path}");
        assert!(method == "HEAD" || error(&refused).contains("scoped to inference"));
    }
    rig.config.borrow_mut()["proxy"]["trustLoopback"] = json!(false);
    for path in QUOTA_PATHS {
        let refused = rig.get(path, &[]).await;
        assert!(refused.status == 401 && !refused.text().contains("aggregate"), "{path}");
    }
    assert_eq!((upstream.requests().len(), reloads.len()), (0, 0));
}

// ── Probe and resets ─────────────────────────────────────────

#[tokio::test(flavor = "local")]
async fn a_probe_needs_a_prober() {
    let rig = rig(api_keys(&["a"]), keyed(NOWHERE)).await;
    let probe = async || rig.send("POST", "/teamclaude/probe", &[], "").await;
    assert_denied(&probe().await, 501, "quota probe not supported");
    rig.hooks.probe_quota.set(Rc::new(|| Box::pin(async { Ok(()) })));
    assert_eq!(probe().await.json(), json!({"ok": true}));
    rig.hooks.probe_quota.set(Rc::new(|| Box::pin(async { Err(Error::new("secret path")) })));
    let printed = console::capture();
    assert_eq!(error(&probe().await), "quota probe failed; see the proxy log");
    assert!(printed.text().contains("secret path"));
}

#[test]
fn names_are_matched_among_the_running_accounts_as_in_the_config() {
    let accounts = json!([
        {"name": "a@x (One)", "type": "apikey", "apiKey": "1", "orgName": "One", "orgUuid": "11-22"},
        {"name": "a@x (Two)", "type": "apikey", "apiKey": "2", "orgName": "Two"},
        {"name": "a@x", "type": "apikey", "apiKey": "3"},
    ]);
    let manager = crate::account_manager::AccountManager::new(
        accounts.as_array().unwrap(),
        json!(0.98),
        ManagerOptions::default(),
    );
    let list = manager.list();
    let indices =
        |query: &str, org: Option<&str>| matching(&list, query, org).iter().map(AccountRef::index).collect::<Vec<_>>();
    assert_eq!(indices("a@x", None), [2], "an exact name wins");
    assert_eq!(indices("a@x (Two)", None), [1]);
    assert_eq!(indices("nobody", None), [0i64; 0]);
    assert_eq!(matching(&list[..2], "a@x", None).len(), 2);
    assert_eq!(matching(&list[..2], "a@x", Some("11"))[0].index(), 0);
}

#[tokio::test(flavor = "local")]
async fn the_status_names_each_conversation_only_when_session_detail_is_exactly_true() {
    let upstream = upstream().await;
    for (setting, named) in [(json!(true), true), (json!("true"), false), (Value::Null, false)] {
        let mut config = keyed(&upstream.url());
        config["proxy"]["sessionDetail"] = setting.clone();
        let rig = rig(api_keys(&["one"]), config).await;
        let headers = [KEY, ("x-claude-code-session-id", "s-1")];
        let body = json!({"model": "claude-opus-5", "messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(rig.post("/v1/messages", &headers, &body).await.status, 200);
        let status = rig.get("/teamclaude/status", &[KEY]).await.json();
        assert_eq!(status["sessions"].get("items").is_some(), named, "{setting}: {}", status["sessions"]);
    }
}

#[tokio::test(flavor = "local")]
async fn a_pinned_base_url_is_answered_the_usage_of_the_pool_here() {
    let upstream = upstream().await;
    let rig = rig(api_keys(&["pinned-account"]), keyed(&upstream.url())).await;
    let headers = [KEY, ("x-forwarded-for", "203.0.113.7")];
    let answer = rig.get("/tc-acct/pinned-account/api/oauth/usage?at_wall=1", &headers).await;
    let plain = rig.get("/api/oauth/usage", &headers).await;
    assert_eq!((answer.status, answer.json()), (200, plain.json()));
    assert!(upstream.requests().is_empty(), "answered by the proxy itself");
}

#[tokio::test(flavor = "local")]
async fn any_other_path_goes_out_under_an_account_of_the_pool() {
    let upstream = upstream().await;
    let rig = rig(api_keys(&["one"]), keyed(&upstream.url())).await;
    assert_eq!(rig.get("/v1/models?limit=2", &[KEY]).await.status, 200);
    let count = json!({"model": "claude-opus-5", "messages": []});
    assert_eq!(rig.post("/v1/messages/count_tokens", &[KEY], &count).await.status, 200);
    let sent = upstream.requests();
    assert_eq!(sent.len(), 2);
    for (request, path) in sent.iter().zip(["/v1/models?limit=2", "/v1/messages/count_tokens"]) {
        assert_eq!(request.path, path);
        assert_eq!(request.header("x-api-key"), Some("sk-one"), "{path}");
    }
}
