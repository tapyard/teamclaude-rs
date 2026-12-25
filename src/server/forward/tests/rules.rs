//! What the listener decides before a request is forwarded.

use std::cell::Cell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_manager::SelectionRequest;
use crate::classification_path::classification_path;
use crate::egress_guard::{EgressGuard, EgressOptions, Pin};
use crate::provider::Provider;
use crate::server::forward::{ForwardContext, forward_request};
use crate::server::listener::{DEFAULT_MAX_BODY_BYTES, has_dot_segment, resolve_max_body_bytes};
use crate::server::pins::{Pin as AccountPin, UnknownPin};
use crate::transport::Headers;
use crate::transport::fetch::FetchResponse;

const EVENT_LOG: &str = "/api/event_logging/v2/batch";

fn body() -> Value {
    json!({"model": "x", "messages": []})
}

async fn answering() -> FakeUpstream {
    FakeUpstream::start(|_| ok()).await
}

// ── Paths ────────────────────────────────────────────────────

// js: path-dot-segments.test.js:13
// js: path-dot-segments.test.js:27
// js: path-dot-segments.test.js:96
// js: path-dot-segments.test.js:111
// js: path-dot-segments.test.js:123
// js: path-dot-segments.test.js:175
#[test]
fn a_dot_segment_is_seen_in_every_spelling() {
    for path in [
        "/backend-api/codex/../conversations",
        "/backend-api/codex/%2e%2e/conversations",
        "/backend-api/codex/%2E%2E/conversations",
        "/v1/messages/../../api/oauth/profile",
        "/v1/messages/./count_tokens",
        "/v1/messages/%2e/count_tokens",
        "/backend-api/codex\\..\\conversations",
        "/tc-acct/a/../v1/messages",
        "/v1/..",
        // Behind an encoded separator.
        "/v1/messages/..%2f..%2fapi/oauth/profile",
        "/v1/messages/..%2F..%2Fapi/oauth/profile",
        "/backend-api/codex/..%2fconversations",
        "/v1/messages/.%2fcount_tokens",
        "/a/%2e%2e%2fb",
        "/v1/..%2f",
        // Beside a segment that cannot be decoded.
        "/tc-acct/%zz/..%2fapi/oauth/profile",
        "/tc-acct/%/a/%2e%2e/b",
        // Behind an encoded backslash.
        "/backend-api/codex/..%5cconversations",
        "/backend-api/codex/..%5Cconversations",
        "/v1/messages%5c..%5c..%5capi/oauth/profile",
        "/v1/messages/.%5ccount_tokens",
        "/a/%5c..%5cb",
    ] {
        assert!(has_dot_segment(path), "{path}");
    }
    for path in [
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1/messages?x=..",
        "/api/oauth/files/a.b.c",
        "/v1/code/sessions/abc/worker/events/stream",
        "/backend-api/codex/responses",
        "/tc-acct/%/v1/messages",
        "/a/...",
        "",
        // Encoded twice, it is literal text.
        "/a/%252e%252e/b",
        "/v1/messages/..%252f..%252fapi/oauth/profile",
        "/backend-api/codex/%252e%252e/conversations",
        "/a/%255c..%255cb",
    ] {
        assert!(!has_dot_segment(path), "{path}");
    }
}

// js: path-dot-segments.test.js:128
// js: path-dot-segments.test.js:188
#[test]
fn a_path_is_judged_decoded_once() {
    for (url, path) in [
        ("/%61pi/oauth/profile", "/api/oauth/profile"),
        ("/api/oauth%2fprofile", "/api/oauth/profile"),
        ("/v1/messages?model=%2e%2e", "/v1/messages"),
        ("/v1/messages#%2e%2e", "/v1/messages"),
        ("/a/%252e%252e/b", "/a/%2e%2e/b"),
        ("/tc-acct/%/v1/messages", "/tc-acct/%/v1/messages"),
        ("/tc-acct/%/%61pi", "/tc-acct/%/api"),
        ("", ""),
        ("/api\\oauth\\profile", "/api/oauth/profile"),
        ("/%61pi%5coauth/profile", "/api/oauth/profile"),
        ("/backend-api%5Ccodex/responses", "/backend-api/codex/responses"),
        ("/api/%255coauth/profile", "/api/%5coauth/profile"),
    ] {
        assert_eq!(classification_path(url), path, "{url}");
    }
}

// js: path-dot-segments.test.js:63
// js: path-dot-segments.test.js:145
// js: process-unique-request-ids.test.js:35
#[tokio::test(flavor = "local")]
async fn such_a_path_is_refused_before_anything_is_decided_on_it() {
    let upstream = answering().await;
    let (first, second) = (pool(json!([])), pool(json!([])));
    let proxies = [
        Proxy::start(&first, &upstream.url(), json!({})).await,
        Proxy::start(&second, &upstream.url(), json!({})).await,
    ];
    let activity = [proxies[0].activity(), proxies[1].activity()];
    let paths = [
        "/backend-api/codex/../conversations",
        "/backend-api/codex/%2e%2e/conversations",
        "/v1/messages/../../api/oauth/profile",
        "/v1/messages/..%2f..%2fapi/oauth/profile",
        "/backend-api/codex/..%2fconversations",
        "/v1/messages/.%2fcount_tokens",
    ];
    for path in paths {
        for proxy in &proxies {
            let response = proxy.post(path, &[("x-api-key", "k")], &json!({})).await;
            assert_eq!(response.status, 400, "{path}");
            assert_eq!(response.json()["error"]["type"], "invalid_request_error");
        }
    }
    assert!(upstream.requests().is_empty());
    // Whichever listener took them, no two requests share an id.
    let ids: Vec<u64> =
        activity.iter().flat_map(|a| a.borrow().iter().map(|(_, id, _)| *id).collect::<Vec<_>>()).collect();
    let distinct: std::collections::HashSet<u64> = ids.iter().copied().collect();
    assert_eq!((ids.len(), distinct.len()), (12, 12));
}

// ── Providers ────────────────────────────────────────────────

fn codex(name: &str, extra: Value) -> Value {
    oauth(name, merged(json!({"provider": "codex", "accountId": format!("acct-{name}")}), extra))
}

fn picked(pool: &AccountManager, provider: Provider, exclude: &[i64]) -> Option<String> {
    let exclude = exclude.iter().copied().collect();
    pool.get_active_account(&SelectionRequest { exclude, provider, ..SelectionRequest::default() }).map(|a| a.name())
}

// js: provider-routing.test.js:16
// js: provider-routing.test.js:22
// js: provider-routing.test.js:30
// js: provider-routing.test.js:36
// js: provider-routing.test.js:43
// js: provider-routing.test.js:54
#[test]
fn a_request_stays_with_the_subscriptions_of_its_provider() {
    let claude = |name: &str| oauth(name, json!({}));
    let name = |name: &str| Some(name.to_string());
    let mixed = pool(json!([claude("claude-1"), claude("claude-2"), codex("codex-1", json!({}))]));
    assert_eq!(picked(&mixed, Provider::Codex, &[]), name("codex-1"));
    let mixed = pool(json!([codex("codex-1", json!({})), claude("claude-1")]));
    assert_eq!(picked(&mixed, Provider::Anthropic, &[]), name("claude-1"));
    assert_eq!(mixed.get_active_account(&SelectionRequest::default()).map(|a| a.name()), name("claude-1"));
    assert_eq!(picked(&pool(json!([claude("claude-1")])), Provider::Codex, &[]), None);
    let two = pool(json!([codex("codex-1", json!({})), codex("codex-2", json!({})), claude("claude-1")]));
    assert_eq!(picked(&two, Provider::Codex, &[]), name("codex-1"));
    assert_eq!(picked(&two, Provider::Codex, &[0]), name("codex-2"));
    assert_eq!(picked(&pool(json!([claude("a"), claude("b")])), Provider::Anthropic, &[]), name("a"));
}

// js: provider-routing.test.js:78
#[test]
fn a_codex_account_past_the_threshold_hands_over() {
    let pool = pool(json!([codex("codex-1", json!({})), codex("codex-2", json!({}))]));
    assert_eq!(picked(&pool, Provider::Codex, &[]).as_deref(), Some("codex-1"));
    for (index, used) in [(0, "99"), (1, "10")] {
        let headers = Headers::from([
            ("x-codex-plan-type", "pro"),
            ("x-codex-primary-used-percent", used),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "1900000000"),
        ]);
        pool.update_quota(index, &headers, None, None);
    }
    assert_eq!(picked(&pool, Provider::Codex, &[]).as_deref(), Some("codex-2"));
}

// js: provider-routing.test.js:165
// js: provider-routing.test.js:177
#[tokio::test(flavor = "local")]
async fn a_codex_path_draws_on_the_codex_pool_however_it_is_spelled() {
    let upstream = answering().await;
    let pool = pool(json!([oauth("claude-1", json!({})), codex("codex-1", json!({"upstream": upstream.url()}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    for (path, credential, sent) in [
        ("/backend-api\\codex/conversations", "t-codex-1", "/backend-api/codex/conversations"),
        ("/backend-api/codex\\responses", "t-codex-1", "/backend-api/codex/responses"),
        ("/backend-api%5ccodex/responses", "t-codex-1", "/backend-api%5ccodex/responses"),
        ("/backend-api%2fcodex/responses", "t-codex-1", "/backend-api%2fcodex/responses"),
        ("/v1/messages", "t-claude-1", "/v1/messages"),
    ] {
        assert_eq!(proxy.get(path, &[]).await.status, 200, "{path}");
        let last = upstream.requests().pop().unwrap();
        assert_eq!((token(&last).as_str(), last.path.as_str()), (credential, sent), "{path}");
    }
}

// js: provider-routing.test.js:187
#[tokio::test(flavor = "local")]
async fn a_hop_of_a_pinned_request_stays_within_the_provider() {
    let pool = pool(json!([codex("cx", json!({}))]));
    let config = crate::config::live(json!({"upstream": "http://127.0.0.1:9"}));
    let context = Rc::new(ProxyContext::new(pool.clone(), config));
    let host = crate::transport::Server::from_fn(move |req, res| {
        let (context, pool) = (context.clone(), pool.clone());
        async move {
            let mut ctx = ForwardContext::for_model("claude-opus-4-1");
            ctx.pin = AccountPin::new(&pool, &[0], UnknownPin::default());
            ctx.hop_to = pool.account(0);
            forward_request(&context, &req, &res, "{}".into(), &mut ctx).await;
        }
    });
    let port = host.listen(0, "127.0.0.1").await.unwrap().port();
    let response = crate::support::post(port, "/v1/messages", &[], &json!({})).await;
    let message = "Pinned account \"cx\" is a codex subscription and cannot serve a anthropic request.";
    assert_eq!((response.status, response.json()), (400, error("invalid_request_error", message)));
}

// ── Telemetry and blocked models ─────────────────────────────

// js: event-logging-mode.test.js:44
// js: event-logging-mode.test.js:56
// js: event-logging-mode.test.js:68
// js: event-logging-mode.test.js:80
#[tokio::test(flavor = "local")]
async fn telemetry_is_blocked_hidden_or_shown() {
    for (mode, path, forwarded, shown) in [
        ("block", EVENT_LOG, 0, 0),
        ("hide", EVENT_LOG, 1, 0),
        ("show", EVENT_LOG, 1, 1),
        ("block", "/v1/messages", 1, 1),
    ] {
        let upstream = answering().await;
        let proxy =
            Proxy::start(&pool(json!([oauth("a", json!({}))])), &upstream.url(), json!({"eventLogging": mode})).await;
        let activity = proxy.activity();
        assert_eq!(proxy.post(path, &[], &json!({"events": []})).await.status, 200, "{mode}");
        assert_eq!(upstream.requests().len(), forwarded, "{mode}");
        let paths = |kind: &str| told(&activity, kind).into_iter().map(|i| i.path.unwrap()).collect::<Vec<_>>();
        let expected = vec![path.to_string(); shown];
        assert_eq!((paths("start"), paths("end")), (expected.clone(), expected), "{mode} {path}");
    }
}

// js: model-blocklist.test.js:36
// js: model-blocklist.test.js:48
// js: model-blocklist.test.js:58
// js: model-blocklist.test.js:68
#[tokio::test(flavor = "local")]
async fn a_blocked_model_is_refused_here() {
    for (blocked, model, refused) in [
        (json!(["*fable*"]), "claude-fable-5", true),
        (json!(["*fable*"]), "claude-opus-4-8", false),
        (json!([]), "claude-fable-5", false),
        (json!(["claude-fable-5"]), "claude-fable-5", true),
        (json!(["claude-fable-5"]), "claude-fable-5-mini", false),
    ] {
        let upstream = answering().await;
        let config = json!({"blockedModels": blocked});
        let proxy = Proxy::start(&pool(json!([oauth("a", json!({}))])), &upstream.url(), config).await;
        let response = proxy.ask(model).await;
        assert_eq!(response.status, if refused { 400 } else { 200 }, "{blocked} {model}");
        assert_eq!(upstream.requests().len(), usize::from(!refused));
        if refused {
            let message = format!("Model \"{model}\" is blocked by teamclaude (matched {}).", blocked[0]);
            assert_eq!(response.json(), error("invalid_request_error", &message));
        }
    }
}

// ── The exit address ─────────────────────────────────────────

/// A guard for one address whose probe sees these, the last one for ever.
fn guard(seen: &'static [&str], hold_ms: f64) -> EgressGuard {
    let probes = Cell::new(0);
    EgressGuard::new(EgressOptions {
        pin: Some(Pin::List(vec!["203.0.113.7".into()])),
        ttl_ms: 0.0,
        hold_ms,
        poll_ms: 5.0,
        fetch: Some(Rc::new(move |_, _| {
            let ip = seen[probes.replace(probes.get() + 1).min(seen.len() - 1)];
            Box::pin(std::future::ready(Ok(FetchResponse::new(200, Headers::new(), ip))))
        })),
        ..EgressOptions::default()
    })
}

// js: egress-hold.test.js:51
// js: egress-hold.test.js:68
// js: egress-hold.test.js:91
// js: egress-hold.test.js:109
#[tokio::test(flavor = "local")]
async fn a_request_waits_for_the_pinned_exit_address() {
    let (home, pinned) = ("192.0.2.55", "203.0.113.7");
    let steady: &'static [&str] = &["203.0.113.7"];
    for (egress, status) in [
        (None, 200),
        (Some(guard(steady, 1000.0)), 200),
        (Some(guard(&["192.0.2.55", "192.0.2.55", "203.0.113.7"], 5000.0)), 200),
        (Some(guard(&["192.0.2.55"], 40.0)), 503),
    ] {
        let upstream = answering().await;
        let pool = pool(json!([api_key("a", json!({}))]));
        let proxy = Proxy::with(&pool, &upstream.url(), json!({}), |context| context.egress = egress).await;
        let response = proxy.ask("x").await;
        assert_eq!(response.status, status);
        assert_eq!(upstream.requests().len(), usize::from(status == 200));
        if status == 503 {
            let text = response.text();
            assert!(text.contains(home) && text.contains(pinned), "{text}");
            assert_eq!(response.header("retry-after").as_deref(), Some("30"));
        }
    }
}

// ── The size of a body ───────────────────────────────────────

const CAP: usize = 1024;

fn oversized() -> Value {
    json!({"model": "claude-sonnet-4-6", "messages": [{"role": "user", "content": "x".repeat(4 * CAP)}]})
}

// js: request-body-cap.test.js:62
// js: request-body-cap.test.js:75
#[tokio::test(flavor = "local")]
async fn a_body_past_the_cap_is_refused_and_not_forwarded() {
    let upstream = answering().await;
    let config = json!({"proxy": {"apiKey": "k", "maxBodyBytes": CAP}});
    let proxy = Proxy::start(&pool(json!([api_key("a", json!({}))])), &upstream.url(), config).await;
    let activity = proxy.activity();
    let refused = proxy.post("/v1/messages", &[("x-api-key", "k")], &oversized()).await;
    assert_eq!(refused.status, 413);
    assert!(refused.text().contains("too large"));
    let end = ended(&activity, 1).await;
    assert_eq!((end.status, end.account.as_deref()), (Some(413), Some("(too large)")));
    assert_eq!(told(&activity, "end").len(), 1);
    assert!(upstream.requests().is_empty());
    assert_eq!(proxy.ask("claude-sonnet-4-6").await.status, 200);
    assert_eq!(upstream.requests().len(), 1);
}

// js: request-body-cap.test.js:177
#[test]
fn the_cap_is_a_number_or_one_in_quotes_and_zero_is_none() {
    for (setting, expected) in [
        (Value::Null, DEFAULT_MAX_BODY_BYTES),
        (json!(4096), 4096.0),
        (json!("4096"), 4096.0),
        (json!(""), DEFAULT_MAX_BODY_BYTES),
        (json!(-1), DEFAULT_MAX_BODY_BYTES),
        (json!(0), f64::INFINITY),
    ] {
        assert_eq!(resolve_max_body_bytes(&json!({"proxy": {"maxBodyBytes": setting}})), expected, "{setting}");
    }
    assert_eq!(resolve_max_body_bytes(&Value::Null), DEFAULT_MAX_BODY_BYTES);
    const { assert!(DEFAULT_MAX_BODY_BYTES >= 64.0 * 1024.0 * 1024.0) };
}

// ── The request's id, and what a log line may hold ───────────

const ECHO: &str = "x-teamclaude-request-id";

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            14 => b == b'4',
            19 => b"89ab".contains(&b),
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

// js: request-correlation.test.js:101
// js: request-correlation.test.js:113
// js: request-correlation.test.js:132
#[tokio::test(flavor = "local")]
async fn a_plain_id_is_echoed_and_any_other_replaced() {
    let proxy = Proxy::start(&pool(json!([])), "http://127.0.0.1:1", json!({})).await;
    let (long, longer) = ("a".repeat(128), "x".repeat(129));
    let echoed = async |ids: &[&str]| {
        let headers: Vec<(&str, &str)> = ids.iter().map(|id| ("x-request-id", *id)).collect();
        let response = proxy.post("/v1/messages/../x", &headers, &json!({})).await;
        assert_eq!(response.status, 400);
        response.header(ECHO).unwrap()
    };
    for id in ["Req.abc:123-XYZ", "req_1", &long] {
        assert_eq!(echoed(&[id]).await, id);
    }
    for ids in [
        &["bad id"][..],
        &["a/b"],
        &["req+1"],
        &[longer.as_str()],
        &["Req.abc", "Req.abc"],
        &["Req.abc", "Req.def"],
        &[],
    ] {
        let id = echoed(ids).await;
        assert!(is_uuid(&id), "{ids:?}: {id}");
    }
}

fn with_id(id: &'static str) -> [(&'static str, &'static str); 1] {
    [("x-request-id", id)]
}

// js: request-correlation.test.js:141
#[tokio::test(flavor = "local")]
async fn the_pools_own_refusal_carries_the_id() {
    let upstream = answering().await;
    let pool = pool(json!([oauth("alpha", json!({"maxUsage": {"unified7d": 0.6}}))]));
    set_quota(&account(&pool, 0), json!({"unified7d": 0.7, "unified7dReset": now_ms() + 144.0 * HOUR}));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let response = proxy.post("/v1/messages", &with_id("exhausted-1"), &body()).await;
    assert_eq!((response.status, response.header(ECHO).as_deref()), (429, Some("exhausted-1")));
    assert!(upstream.requests().is_empty());
}

// js: request-correlation.test.js:156
// js: request-correlation.test.js:176
// js: request-correlation.test.js:189
// js: request-correlation.test.js:200
#[tokio::test(flavor = "local")]
async fn the_id_goes_both_ways_and_an_upstreams_own_stays_beside_it() {
    let upstream = FakeUpstream::start(|req| match req.header("x-request-id") {
        Some("stream.1") => {
            Reply::sse().event(&json!({"type": "message_start"})).event(&json!({"type": "message_stop"})).end()
        }
        Some("caller-1") => Reply::json_with(200, &[("x-request-id", "upstream-req-7f3a")], &message()),
        Some("caller-2") => Reply::json_with(200, &[(ECHO, "impostor")], &message()),
        _ => Reply::json(200, &message()),
    })
    .await;
    let pool = pool(json!([api_key("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let ask = async |id: &'static str| {
        let response = proxy.post("/v1/messages", &with_id(id), &body()).await;
        assert_eq!((response.status, response.header(ECHO).as_deref()), (200, Some(id)));
        response
    };
    let streamed = ask("stream.1").await;
    assert_eq!(streamed.header("content-type").as_deref(), Some("text/event-stream"));
    assert!(streamed.text().contains("message_stop"));
    assert_eq!(ask("caller-1").await.header("x-request-id").as_deref(), Some("upstream-req-7f3a"));
    ask("caller-2").await;
    ask("forward.me-1").await;
    assert_eq!(upstream.requests()[3].header("x-request-id"), Some("forward.me-1"));
}

// js: request-correlation.test.js:211
// js: request-correlation.test.js:253
#[tokio::test(flavor = "local")]
async fn a_failover_is_two_attempts_of_one_request() {
    let upstream = FakeUpstream::start(|req| {
        if token(req) == "sk-dead" {
            Reply::json(401, &error("authentication_error", "invalid"))
        } else {
            Reply::json(200, &message())
        }
    })
    .await;
    let pool = pool(json!([api_key("dead", json!({})), api_key("live", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let activity = proxy.activity();
    proxy.post("/v1/messages", &with_id("corr-9"), &body()).await;
    ended(&activity, 1).await;
    let generated = proxy.post("/v1/messages", &with_id("bad id"), &body()).await.header(ECHO).unwrap();
    assert!(is_uuid(&generated));
    assert_eq!(ended(&activity, 2).await.attempts, 1);
    assert_eq!(told(&activity, "end")[0].attempts, 2);
    let routed: Vec<(u64, String)> = activity
        .borrow()
        .iter()
        .filter(|(kind, _, _)| *kind == "routed")
        .map(|(_, id, info)| (*id, info.account.clone().unwrap()))
        .collect();
    assert_eq!(routed.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>(), ["dead", "live", "live"]);
    assert!(routed[0].0 == routed[1].0 && routed[1].0 != routed[2].0, "{routed:?}");
    let ids = |kind: &str| told(&activity, kind).into_iter().map(|i| i.caller_request_id.unwrap()).collect::<Vec<_>>();
    let expected = ["corr-9".to_string(), generated];
    assert_eq!((ids("start"), ids("end")), (expected.to_vec(), expected.to_vec()));
}

// js: safe-text.test.js:35
#[tokio::test(flavor = "local")]
async fn a_pin_cannot_forge_a_line_of_the_activity_log() {
    let proxy =
        Proxy::start(&pool(json!([api_key("acct", json!({}))])), "http://127.0.0.1:1", json!({"proxy": {}})).await;
    let activity = proxy.activity();
    for pin in ["%1b%5b2J%1b%5b1;1H", "%0a12:00:00  [someone-else] POST v1 messages".replace(' ', "%20").as_str()] {
        assert_eq!(proxy.post(&format!("/tc-acct/{pin}/v1/messages"), &[], &json!({})).await.status, 404);
    }
    let lines: Vec<String> = told(&activity, "end")
        .iter()
        .map(|i| {
            let (method, path) = (i.method.as_deref().unwrap(), i.path.as_deref().unwrap());
            format!("{method} {path} → {} ({})", i.account.as_deref().unwrap(), i.status.unwrap())
        })
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| !l.contains(['\x1b', '\r', '\n'])), "{lines:?}");
    assert!(lines[1].contains("someone-else"));
}

// js: server-error-paths.test.js:69
#[tokio::test(flavor = "local")]
async fn a_hook_that_fails_before_the_forward_leaves_an_answer() {
    let proxy = Proxy::start(&pool(json!([api_key("a", json!({}))])), "http://127.0.0.1:1", json!({"proxy": {}})).await;
    let activity = proxy.activity();
    proxy.hooks.on_request_start.set(Rc::new(|_, _| panic!("injected failure above the forward")));
    assert_eq!(proxy.ask("claude-opus-5").await.status, 502);
    // And the row it may have opened is closed.
    assert_eq!(told(&activity, "end")[0].status, Some(502));
}

// js: server-error-paths.test.js:90
#[tokio::test(flavor = "local")]
async fn a_hook_that_fails_after_the_answer_takes_nothing_away() {
    let events = ["message_start", "content_block_delta", "message_stop"].map(|kind| json!({"type": kind}));
    let upstream =
        FakeUpstream::start(move |_| events.iter().fold(Reply::sse(), |reply, event| reply.event(event)).end()).await;
    let pool = pool(json!([api_key("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let reached = Gate::new();
    let gate = reached.clone();
    proxy.hooks.on_request_end.set(Rc::new(move |_, _| {
        gate.open();
        panic!("injected failure after the response");
    }));
    let response = proxy.ask("claude-opus-5").await;
    assert_eq!((response.status, response.complete), (200, true));
    assert!(response.text().contains("message_stop"));
    within("the hook", reached.opened()).await;
}
