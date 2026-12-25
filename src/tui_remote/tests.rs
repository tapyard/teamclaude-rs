//! Attach mode against a real server which serves canned payloads. The sample's cases that look at what the TUI draws
//! or does with a key come with the TUI; here its place is taken by a view that keeps the messages.

use std::cell::RefCell;
use std::rc::Rc;

use regex_lite::Regex;
use serde_json::{Value, json};

use super::*;
use crate::clock::now_ms;
use crate::js::date;
use crate::support::{FakeUpstream, Gate, Reply, eventually, within};
use crate::transport::fetch::override_fetch;

#[derive(Default)]
struct View {
    log: RefCell<Vec<String>>,
}

impl AttachView for View {
    fn add_log(&self, message: &str) {
        self.log.borrow_mut().push(message.to_string());
    }

    fn render(&self) {}
}

fn status_fixture() -> Value {
    let reset = now_ms() + 3_600_000.0;
    json!({
        "server": {"startedAt": date::iso_string(now_ms()), "uptimeSeconds": 42, "port": 3456},
        "probe": {"enabled": false, "intervalSeconds": 0, "running": false, "accounts": []},
        "warm": {"enabled": false, "intervalSeconds": 0, "running": false, "accounts": []},
        "currentAccount": "bravo",
        "switchThreshold": 0.98,
        "sessions": {"active": 2, "known": 3, "distribute": true, "perAccount": {"0": 1, "1": 1}},
        "routes": [{
            "name": "fable", "match": ["*fable*"], "bucket": null, "color": null, "autocreated": true,
            "pinned": null, "target": "alpha",
            "accounts": [{"name": "alpha", "eligible": true}, {"name": "bravo", "eligible": true}],
        }],
        "accounts": [
            {"name": "alpha", "type": "oauth", "orgName": null, "priority": 0, "disabled": false, "status": "active",
                "sessions": 1,
                "quota": {"unified5h": 0.4, "unified5hReset": reset, "unified7d": 0.2, "unified7dReset": reset,
                    "unified7dFable": 0.1, "unified7dFableReset": reset},
                "usage": {"totalRequests": 5}, "rateLimitedUntil": null, "pausedUntil": null},
            {"name": "bravo", "type": "apikey", "orgName": null, "priority": 0, "disabled": false, "status": "active",
                "sessions": 1,
                "quota": {"unified5h": 0.1, "unified5hReset": reset, "unified7d": 0.1, "unified7dReset": reset},
                "usage": {"totalRequests": 2}, "rateLimitedUntil": null, "pausedUntil": null},
        ],
    })
}

/// The fixture with some top-level fields replaced.
fn fixture_with(over: Value) -> Value {
    let mut status = status_fixture();
    for (key, value) in over.as_object().unwrap() {
        status[key] = value.clone();
    }
    status
}

/// A stand-in control plane: `route` answers a `METHOD /path`, anything else is 404.
async fn fake(route: impl Fn(&str) -> Option<Reply> + 'static) -> FakeUpstream {
    FakeUpstream::start(move |req| {
        route(&format!("{} {}", req.method, req.path))
            .unwrap_or_else(|| Reply::full(404, &[("content-type", "application/json")], r#"{"error":"not found"}"#))
    })
    .await
}

async fn standard() -> FakeUpstream {
    let status = status_fixture();
    fake(move |route| match route {
        "GET /teamclaude/status" => Some(Reply::json(200, &status)),
        "POST /teamclaude/reload" => Some(Reply::json(200, &json!({"ok": true, "added": 0}))),
        "POST /teamclaude/switch" => Some(Reply::json(200, &json!({"ok": true}))),
        _ => None,
    })
    .await
}

struct Session {
    control: Rc<RemoteControl>,
    am: Rc<RefCell<RemoteAccountManager>>,
    view: Rc<View>,
    session: Rc<AttachSession>,
}

fn attach(control: RemoteControl, poll_ms: Option<f64>) -> Session {
    let control = Rc::new(control);
    let am = Rc::new(RefCell::new(RemoteAccountManager::new()));
    let view = Rc::new(View::default());
    let session = AttachSession::new(control.clone(), am.clone(), view.clone(), poll_ms);
    Session { control, am, view, session }
}

fn session_for(server: &FakeUpstream) -> Session {
    attach(RemoteControl::new(server.port, Some("secret".into())), None)
}

fn names(am: &RemoteAccountManager) -> Vec<&str> {
    am.accounts.iter().filter_map(|a| a["name"].as_str()).collect()
}

#[track_caller]
fn matches(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "no /{pattern}/ in {text:?}");
}

// js: tui-remote.test.js:116
#[tokio::test(flavor = "local")]
async fn the_status_call_carries_the_key_and_returns_the_payload() {
    let server = standard().await;
    let session = session_for(&server);
    let status = session.control.status().await.unwrap();
    assert_eq!(status["currentAccount"], "bravo");
    let seen: Vec<_> = server
        .requests()
        .iter()
        .map(|r| (r.method.clone(), r.path.clone(), r.header("x-api-key").map(str::to_string)))
        .collect();
    assert_eq!(seen, [("GET".into(), "/teamclaude/status".into(), Some("secret".into()))]);
}

// js: tui-remote.test.js:126
#[tokio::test(flavor = "local")]
async fn a_non_2xx_status_is_an_error() {
    let server = fake(|route| (route == "GET /teamclaude/status").then(|| Reply::full(500, &[], "boom"))).await;
    let err = session_for(&server).control.status().await.unwrap_err();
    matches(&err.message, "500");
}

fn asked(server: &FakeUpstream) -> Vec<(String, String)> {
    server.requests().iter().map(|r| (r.method.clone(), r.path.clone())).collect()
}

// js: tui-remote.test.js:133
#[tokio::test(flavor = "local")]
async fn reload_posts_to_the_control_endpoint() {
    let server = standard().await;
    let answer = session_for(&server).control.reload().await.unwrap();
    assert!(js::value::deep_equal(&answer, &json!({"ok": true, "added": 0})));
    assert_eq!(asked(&server), [("POST".into(), "/teamclaude/reload".into())]);
}

// js: tui-remote.test.js:139
#[tokio::test(flavor = "local")]
async fn switching_names_the_account_in_the_body() {
    let server = standard().await;
    session_for(&server).control.switch_account("alpha").await.unwrap();
    assert_eq!(asked(&server), [("POST".into(), "/teamclaude/switch".into())]);
    assert_eq!(server.requests()[0].json(), json!({"account": "alpha"}));
}

fn status_and_switch(switch: impl Fn() -> Reply + 'static) -> impl Fn(&str) -> Option<Reply> {
    let status = status_fixture();
    move |route| match route {
        "GET /teamclaude/status" => Some(Reply::json(200, &status)),
        "POST /teamclaude/switch" => Some(switch()),
        _ => None,
    }
}

// js: tui-remote.test.js:146
#[tokio::test(flavor = "local")]
async fn a_server_without_switching_says_so() {
    let status = status_fixture();
    let server = fake(move |route| (route == "GET /teamclaude/status").then(|| Reply::json(200, &status))).await;
    let err = session_for(&server).control.switch_account("alpha").await.unwrap_err();
    matches(&err.message, "(?i)does not support");
}

// js: tui-remote.test.js:156
#[tokio::test(flavor = "local")]
async fn an_unresolvable_account_is_reported_by_reason() {
    let server = fake(status_and_switch(|| {
        Reply::json(404, &json!({"ok": false, "error": "no such account \"ghost\"", "accounts": ["alpha", "bravo"]}))
    }))
    .await;
    let err = session_for(&server).control.switch_account("ghost").await.unwrap_err();
    matches(&err.message, "no such account \"ghost\"");
}

// js: tui-remote.test.js:171
#[tokio::test(flavor = "local")]
async fn a_200_from_something_else_is_not_a_switch() {
    let server =
        fake(status_and_switch(|| Reply::full(200, &[("content-type", "text/html")], "<html>hello</html>"))).await;
    let err = session_for(&server).control.switch_account("alpha").await.unwrap_err();
    matches(&err.message, "not a teamclaude control endpoint");
}

// js: tui-remote.test.js:184
#[tokio::test(flavor = "local")]
async fn a_rejection_with_200_is_a_rejection() {
    let server = fake(|route| {
        (route == "POST /teamclaude/reload")
            .then(|| Reply::json(200, &json!({"ok": false, "error": "reload not supported"})))
    })
    .await;
    let err = session_for(&server).control.reload().await.unwrap_err();
    matches(&err.message, "reload not supported");
}

fn applied(status: &Value) -> RemoteAccountManager {
    let mut am = RemoteAccountManager::new();
    am.apply_status(status);
    am
}

// js: tui-remote.test.js:196
#[test]
fn a_payload_fills_the_read_surface() {
    let am = applied(&status_fixture());
    assert_eq!(names(&am), ["alpha", "bravo"]);
    assert_eq!(am.accounts.iter().filter_map(|a| a["index"].as_u64()).collect::<Vec<_>>(), [0, 1]);
    assert_eq!(am.accounts[0]["quota"]["unified7dFable"].as_f64(), Some(0.1));
    assert_eq!(am.current_index, 1);
    assert_eq!(am.switch_threshold.as_f64(), Some(0.98));
    assert!(am.distribute_sessions);
    assert!(js::value::deep_equal(
        &am.session_stats(),
        &json!({"active": 2, "known": 3, "perAccount": {"0": 1, "1": 1}})
    ));
    assert_eq!(am.get_routes()[0]["name"], "fable");
    assert!(am.connected);
}

// js: tui-remote.test.js:211
#[test]
fn an_unknown_current_account_marks_nothing() {
    assert_eq!(applied(&fixture_with(json!({"currentAccount": "gone"}))).current_index, -1);
}

// js: tui-remote.test.js:221
#[test]
fn threshold_for_resolves_an_override_off_the_wire() {
    let row = |name: &str, threshold: Value| {
        json!({"name": name, "type": "oauth", "orgName": null, "priority": 0, "disabled": false, "status": "active",
            "sessions": 1, "switchThreshold": threshold, "quota": {}, "usage": {"totalRequests": 0},
            "rateLimitedUntil": null, "pausedUntil": null})
    };
    let am = applied(&fixture_with(json!({"switchThreshold": 0.98,
        "accounts": [row("alpha", json!(1.0)), row("bravo", json!({"unified7dFable": 0.8}))]})));
    let (alpha, bravo) = (&am.accounts[0], &am.accounts[1]);
    assert_eq!(am.threshold_for("unified7d", Some(alpha)), 1.0);
    assert_eq!(am.threshold_for("unified7dFable", Some(bravo)), 0.8);
    assert_eq!(am.threshold_for("unified7d", Some(bravo)), 0.98);
    assert_eq!(am.threshold_for("unified7d", None), 0.98);
}

// js: tui-remote.test.js:250
#[test]
fn a_route_target_is_resolved_by_glob() {
    let am = applied(&status_fixture());
    assert_eq!(am.preview_route_index("claude-fable-5"), Some(0));
    assert_eq!(am.preview_route_index("claude-opus-4"), None);
}

// js: tui-remote.test.js:257
#[test]
fn a_route_without_a_serving_account_yields_no_marker() {
    let mut status = status_fixture();
    status["routes"][0]["target"] = Value::Null;
    assert_eq!(applied(&status).preview_route_index("claude-fable-5"), None);
}

// js: tui-remote.test.js:265
#[test]
fn no_routes_and_no_quota_read_as_nothing() {
    let am = applied(&json!({"accounts": [{"name": "alpha", "type": "oauth", "status": "active"}]}));
    assert!(am.get_routes().is_empty());
    assert_eq!(am.preview_route_index("claude-fable-5"), None);
    assert_eq!(am.accounts[0]["quota"], json!({}));
    assert!(js::value::deep_equal(&am.session_stats(), &json!({"active": 0, "known": 0, "perAccount": {}})));
    am.refresh_expired_quotas();
}

// js: tui-remote.test.js:287
#[tokio::test(flavor = "local")]
async fn a_reply_that_is_no_status_is_a_connection_problem() {
    let server = fake(|route| {
        (route == "GET /teamclaude/status").then(|| Reply::json(200, &json!({"hello": "this is some other service"})))
    })
    .await;
    let session = session_for(&server);
    session.session.poll().await;
    assert!(!session.am.borrow().connected);
    matches(&session.view.log.borrow()[0], "not a teamclaude status endpoint");
    assert!(session.am.borrow().accounts.is_empty());
}

// js: tui-remote.test.js:308
#[test]
fn a_lost_connection_keeps_the_snapshot_as_stale() {
    let mut am = applied(&status_fixture());
    am.mark_disconnected(&Error::new("ECONNREFUSED"));
    assert!(!am.connected);
    matches(am.last_error.as_deref().unwrap(), "ECONNREFUSED");
    assert_eq!(names(&am), ["alpha", "bravo"]);
    am.apply_status(&status_fixture());
    assert!(am.connected);
    assert_eq!(am.last_error, None);
}

// js: tui-remote.test.js:324
#[tokio::test(flavor = "local")]
async fn a_failing_poll_is_logged_once() {
    let fail = Rc::new(std::cell::Cell::new(false));
    let failing = fail.clone();
    let status = status_fixture();
    let server = fake(move |route| {
        (route == "GET /teamclaude/status")
            .then(|| if failing.get() { Reply::full(503, &[], "down") } else { Reply::json(200, &status) })
    })
    .await;
    let session = session_for(&server);
    let dropped = || {
        let lost = Regex::new("(?i)lost|503").unwrap();
        session.view.log.borrow().iter().filter(|l| lost.is_match(l)).count()
    };
    session.session.poll().await;
    assert!(session.am.borrow().connected);
    assert_eq!(session.am.borrow().accounts.len(), 2);
    fail.set(true);
    session.session.poll().await;
    assert!(!session.am.borrow().connected);
    assert_eq!(dropped(), 1);
    session.session.poll().await;
    assert_eq!(dropped(), 1);
}

// js: tui-remote.test.js:349
#[tokio::test(flavor = "local")]
async fn a_wedged_server_collects_one_request_only() {
    let gate = Gate::new();
    let held = gate.clone();
    let status = status_fixture();
    let server = fake(move |route| {
        (route == "GET /teamclaude/status").then(|| {
            let body = js::stringify(&status);
            Reply::chunked(200, &[("content-type", "application/json")]).wait(&held).chunk(body).end()
        })
    })
    .await;
    let session = session_for(&server);
    // No deadline short enough to matter.
    session.control.timeout_ms.set(Some(60_000.0));
    let first = {
        let session = session.session.clone();
        tokio::task::spawn_local(async move { session.poll().await })
    };
    eventually("the request reaches the server", || !server.requests().is_empty()).await;
    session.session.poll().await;
    session.session.poll().await;
    assert_eq!(server.requests().len(), 1);
    gate.open();
    within("the first poll", first).await.unwrap();
    assert_eq!(server.requests().len(), 1);
    session.session.poll().await;
    assert_eq!(server.requests().len(), 2);
}

// js: tui-remote.test.js:377
#[tokio::test(flavor = "local")]
async fn a_poll_without_an_answer_is_a_lost_connection() {
    let server = fake(|route| (route == "GET /teamclaude/status").then(Reply::hang)).await;
    let mut control = RemoteControl::new(server.port, Some("secret".into()));
    control.timeout_ms = std::cell::Cell::new(Some(60.0));
    let session = attach(control, None);
    session.am.borrow_mut().apply_status(&status_fixture());
    within("the poll", session.session.poll()).await;
    assert!(!session.am.borrow().connected);
    matches(&session.view.log.borrow()[0], "no reply within");
    assert_eq!(names(&session.am.borrow()), ["alpha", "bravo"]);
    session.session.stop();
}

// js: tui-remote.test.js:393
#[test]
fn the_poll_deadline_follows_the_interval() {
    let derived = attach(RemoteControl::new(1, None), Some(4000.0));
    assert_eq!(derived.control.timeout_ms.get(), Some(12_000.0));
    let mut fixed = RemoteControl::new(1, None);
    fixed.timeout_ms = std::cell::Cell::new(Some(250.0));
    assert_eq!(attach(fixed, Some(4000.0)).control.timeout_ms.get(), Some(250.0));
}

fn stubbed(status: u16, body: &'static str) -> (crate::transport::fetch::FetchGuard, Rc<RefCell<Vec<String>>>) {
    let calls = Rc::new(RefCell::new(Vec::new()));
    let seen = calls.clone();
    let guard = override_fetch(move |url, _| {
        seen.borrow_mut().push(url);
        async move { Ok(FetchResponse::new(status, [("content-type", "text/plain")], body)) }
    });
    (guard, calls)
}

fn elsewhere(api_key: Option<&str>) -> RemoteControl {
    let mut control = RemoteControl::new(3456, api_key.map(str::to_string));
    control.host = "192.0.2.10".into();
    control
}

// js: tui-remote.test.js:425
#[tokio::test(flavor = "local")]
async fn the_client_talks_to_the_host_it_was_given() {
    let (_guard, calls) = stubbed(200, r#"{"accounts":[]}"#);
    elsewhere(None).status().await.unwrap();
    assert_eq!(*calls.borrow(), ["http://192.0.2.10:3456/teamclaude/status"]);
}

// js: tui-remote.test.js:435
#[tokio::test(flavor = "local")]
async fn on_loopback_a_401_blames_the_port() {
    let server = fake(|route| (route == "GET /teamclaude/status").then(|| Reply::full(401, &[], "nope"))).await;
    let err = RemoteControl::new(server.port, Some("k".into())).status().await.unwrap_err();
    matches(&err.message, "(?i)something other than teamclaude");
    let (_guard, _) = stubbed(401, "nope");
    let err = elsewhere(Some("k")).status().await.unwrap_err();
    matches(&err.message, "(?i)rejected the proxy API key");
}

const CLIP: &str = "\x1b]52;c;aGVsbG8=\x07";

// js: tui-remote.test.js:739
#[tokio::test(flavor = "local")]
async fn an_error_reason_off_the_wire_is_stripped_and_clamped() {
    let status = status_fixture();
    let server = fake(move |route| match route {
        "GET /teamclaude/status" => Some(Reply::json(200, &status)),
        "POST /teamclaude/reload" => {
            let error = format!("nope{CLIP}\x1b[2J{}", "y".repeat(500));
            Some(Reply::json(200, &json!({"ok": false, "error": error})))
        }
        "POST /teamclaude/switch" => {
            Some(Reply::json(404, &json!({"ok": false, "error": format!("no such account{CLIP}")})))
        }
        _ => None,
    })
    .await;
    let control = session_for(&server).control;
    let err = control.reload().await.unwrap_err();
    assert!(!err.message.contains(['\x1b', '\x07']));
    assert!(err.message.len() <= 200);
    matches(&err.message, "^nope");
    let err = control.switch_account("ghost").await.unwrap_err();
    assert!(err.answered);
    assert!(!err.message.contains(['\x1b', '\x07']));
    matches(&err.message, "^no such account");
}

fn answering_status(reply: impl Fn() -> Reply + 'static) -> impl Fn(&str) -> Option<Reply> {
    move |route| (route == "GET /teamclaude/status").then(&reply)
}

// js: tui-remote.test.js:767
#[tokio::test(flavor = "local")]
async fn a_declared_oversized_reply_is_refused_unread() {
    // The body never finishes; the client must not wait for it.
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{{\"accounts\":[",
        2 * 1024 * 1024
    );
    let server = fake(answering_status(move || Reply::raw(head.clone()).stall())).await;
    let session = session_for(&server);
    let err = within("the refusal", session.control.status()).await.unwrap_err();
    matches(&err.message, "too large");
}

// js: tui-remote.test.js:779
#[tokio::test(flavor = "local")]
async fn a_chunked_reply_is_abandoned_past_the_cap() {
    let server = fake(answering_status(|| {
        let reply = Reply::chunked(200, &[("content-type", "application/json")]);
        (0..24).fold(reply, |reply, _| reply.chunk("x".repeat(64 * 1024))).chunk("]").end()
    }))
    .await;
    let err = session_for(&server).control.status().await.unwrap_err();
    matches(&err.message, "too large");
}

// js: tui-remote.test.js:793
#[tokio::test(flavor = "local")]
async fn a_reply_under_the_cap_is_read_whole() {
    let big = fixture_with(json!({"note": "y".repeat(200 * 1024)}));
    let server = fake(answering_status(move || Reply::json(200, &big))).await;
    let status = session_for(&server).control.status().await.unwrap();
    assert_eq!(status["note"].as_str().map(str::len), Some(200 * 1024));
}

/// The part of `tui-remote.test.js:680` that does not need the frame.
#[test]
fn a_hostile_payload_is_coerced_and_stripped() {
    let am = applied(&fixture_with(json!({
        "currentAccount": format!("alpha{CLIP}"),
        "routes": [{"name": 5, "match": [format!("*fable*{CLIP}"), 7], "bucket": "\x1b[2Jbkt", "color": ["red"],
            "pinned": format!("alpha{CLIP}"), "target": {"x": 1},
            "accounts": [{"name": 9, "eligible": "yes"}, {"name": "bravo\x1b[2J", "eligible": true}]}],
        "accounts": [
            {"name": 5, "type": {"evil": true}, "status": format!("active{CLIP}\r\nforged"), "orgName": "org\x1b[2J",
                "quota": {}},
            {"name": format!("alpha{CLIP}"), "type": "oauth\u{9b}2J", "status": "active",
                "unavailable": format!("disabled{CLIP}"), "quota": {}},
            {"name": "x".repeat(500), "type": "oauth", "status": "active", "quota": {}},
        ],
    })));
    assert_eq!(am.accounts[0]["name"], "5");
    matches(am.accounts[1]["name"].as_str().unwrap(), "^alpha");
    assert_eq!(am.accounts[2]["name"], "x".repeat(64).as_str());
    assert_eq!(am.accounts[0]["type"], "?");
    matches(am.accounts[0]["status"].as_str().unwrap(), "^active ");
    matches(am.accounts[1]["type"].as_str().unwrap(), "^oauth");
    assert_eq!(am.current_index, 1);
    assert_eq!(am.routes[0]["name"], "5");
    assert_eq!(am.routes[0]["match"][1], "7");
    assert_eq!(am.routes[0]["accounts"][0]["eligible"], true);
    assert_eq!(am.routes[0]["accounts"][1]["eligible"], true);
    assert_eq!(am.routes[0]["accounts"][0]["name"], "9");
    let text = js::stringify(&json!([am.accounts, am.routes]));
    for escape in ["\\u001b", "\\u0007", "\u{9b}", "\\r", "\\n"] {
        assert!(!text.contains(escape), "{escape:?} in {text}");
    }
}
