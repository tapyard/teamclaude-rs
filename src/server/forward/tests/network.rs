//! The way to the upstream: hosts that do not resolve, an account's own proxy, a full queue, and what of the client's
//! headers gets there.

use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_routing::parse_routing_url;
use crate::env;
use crate::status_renderer::{RenderOptions, UNAVAILABLE_TEXT, render_status};
use crate::support::{Socks5Proxy, closed_port};
use crate::sx::{SxManager, SxMode, SxProxy};
use crate::transport::net::{self, lookup_error};

fn keys(names: &[&str]) -> Value {
    names.iter().map(|name| api_key(name, json!({}))).collect()
}

/// A completion; `None` when the connection was closed instead.
async fn ask(proxy: &Proxy) -> Option<RawResponse> {
    let body = br#"{"model":"claude-opus-5","messages":[]}"#;
    proxy.try_send("POST", "/v1/messages", &[("content-type", "application/json")], body).await
}

fn attempts(printed: &console::Capture) -> usize {
    printed.lines().iter().filter(|line| line.contains("Upstream error")).count()
}

// ── A host that does not resolve ─────────────────────────────

/// No name has an address.
fn no_names() -> net::LookupGuard {
    net::override_lookup(Rc::new(|host| Box::pin(async move { Err(lookup_error(&host, "ENOTFOUND")) })))
}

// js: unreachable-upstream.test.js:57
// js: unreachable-upstream.test.js:108
#[tokio::test(flavor = "local")]
async fn an_unresolvable_host_is_tried_once_and_is_no_exhausted_pool() {
    let _names = no_names();
    for (names, second_host, expected) in [(&["a", "b", "c", "d"][..], false, 1), (&["a", "b"][..], true, 2)] {
        let printed = console::capture();
        let pool = pool(keys(names));
        if second_host {
            account(&pool, 1).update(|a| a.upstream = Some("http://two.invalid".into()));
        }
        let proxy = Proxy::start(&pool, "http://one.invalid", json!({"proxy": {}})).await;
        assert!(ask(&proxy).await.is_none(), "closed, for the client to try again");
        assert!(printed.text().contains("ENOTFOUND"), "{}", printed.text());
        assert_eq!(attempts(&printed), expected, "{}", printed.text());
    }
}

// js: unreachable-upstream.test.js:76
#[tokio::test(flavor = "local")]
async fn an_account_on_another_host_takes_the_request_over() {
    let _names = no_names();
    let printed = console::capture();
    let good = FakeUpstream::start(|_| ok()).await;
    let pool = pool(keys(&["a", "b"]));
    account(&pool, 1).update(|a| a.upstream = Some(good.url()));
    let proxy = Proxy::start(&pool, "http://one.invalid", json!({"proxy": {}})).await;
    assert_eq!(ask(&proxy).await.unwrap().status, 200);
    assert_eq!((attempts(&printed), seen(&good)), (1, vec!["sk-b".to_string()]));
}

/// `broken` on a host that does not resolve, `good` on this upstream.
fn broken_and(good: &FakeUpstream, routes: Value) -> Rc<AccountManager> {
    let accounts = json!([
        api_key("broken", json!({"upstream": "https://does-not-exist.invalid"})),
        api_key("good", json!({"priority": 1, "upstream": good.url()})),
    ]);
    pool_with(accounts, ManagerOptions { routes, ..ManagerOptions::default() })
}

// js: dns-transient.test.js:51
// js: dns-transient.test.js:84
// js: dns-transient.test.js:115
// js: dns-transient.test.js:150
#[tokio::test(flavor = "local")]
async fn a_host_that_does_not_resolve_fails_over_only_to_one_that_may_serve_the_model() {
    let _names = no_names();
    let good = FakeUpstream::start(|_| ok()).await;
    let plain = json!({"model": "claude-x", "messages": []});
    let advised = merged(
        plain.clone(),
        json!({"tools": [{"type": "advisor_20260301", "name": "advisor", "model": "claude-advisor-x"}]}),
    );
    let only_broken = |glob: &str| json!([{"name": "r", "match": [glob], "accounts": ["broken"]}]);
    let alone = pool(json!([api_key("k", json!({"upstream": "https://does-not-exist.invalid"}))]));
    for (pool, body, served) in [
        (alone, &plain, false),
        (broken_and(&good, Value::Null), &plain, true),
        (broken_and(&good, only_broken("claude-*")), &plain, false),
        // The other account runs the main model, if not the advisor.
        (broken_and(&good, only_broken("claude-advisor-x")), &advised, true),
    ] {
        let proxy = Proxy::start(&pool, "https://does-not-exist.invalid", json!({})).await;
        let body = crate::js::stringify(body);
        let answer = proxy.try_send("POST", "/v1/messages", &[], body.as_bytes()).await;
        assert_eq!(answer.map(|a| (a.status, a.text())), served.then(|| (200, "{\"ok\":true}".to_string())));
    }
    assert_eq!(seen(&good), ["sk-good", "sk-good"]);
}

// js: dns-transient.test.js:185
#[tokio::test(flavor = "local")]
async fn a_pin_to_such_a_host_is_answered() {
    let _names = no_names();
    let pool = pool(json!([api_key("k", json!({"upstream": "https://does-not-exist.invalid"}))]));
    let proxy = Proxy::start(&pool, "https://does-not-exist.invalid", json!({})).await;
    let response = proxy.post("/tc-acct/k/v1/messages", &[], &json!({"model": "claude-x", "messages": []})).await;
    assert_eq!(response.status, 429);
    assert!(response.text().contains("Pinned account is unavailable"), "{}", response.text());
}

// js: unreachable-upstream.test.js:139
#[tokio::test(flavor = "local")]
async fn an_account_out_of_service_is_no_other_host_to_go_to() {
    let printed = console::capture();
    let good = FakeUpstream::start(|_| ok()).await;
    let pool = pool(keys(&["a", "b", "c", "d"]));
    account(&pool, 3).update(|a| {
        a.upstream = Some(good.url());
        a.disabled = true;
    });
    let dead = format!("http://127.0.0.1:{}", closed_port().await);
    let proxy = Proxy::start(&pool, &dead, json!({"proxy": {}})).await;
    assert!(ask(&proxy).await.is_none());
    assert_eq!(attempts(&printed), 1);
}

// ── An account's own proxy ───────────────────────────────────

/// `routed`, behind this proxy, and `direct` after it.
async fn routed(proxy_url: &str, alone: bool) -> (FakeUpstream, Rc<AccountManager>, Proxy) {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &message())).await;
    let mut accounts = vec![api_key("routed", json!({"priority": 0, "routing": proxy_url}))];
    if !alone {
        accounts.push(api_key("direct", json!({"priority": 1})));
    }
    let pool = pool(json!(accounts));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    (upstream, pool, proxy)
}

fn routing_lines(printed: &console::Capture) -> Vec<String> {
    printed.lines().into_iter().filter(|line| line.contains("Routing proxy failed")).collect()
}

// js: routing-failover.test.js:180
#[tokio::test(flavor = "local")]
async fn an_account_whose_proxy_is_dead_fails_over_and_sits_out() {
    let printed = console::capture();
    let dead = closed_port().await;
    let (upstream, pool, proxy) = routed(&format!("socks5://alice:s3cret@127.0.0.1:{dead}"), false).await;
    assert_eq!(ask(&proxy).await.unwrap().status, 200);
    let failed = routing_lines(&printed);
    assert_eq!(failed.len(), 1, "{failed:?}");
    for part in ["for account \"routed\"", "socks5://alice:***@127.0.0.1", "out of rotation for 30s"] {
        assert!(failed[0].contains(part), "no {part} in {}", failed[0]);
    }
    assert!(!printed.text().contains("s3cret"));
    assert_eq!(pool.unavailable_reason(&account(&pool, 0), None, None), Some("routing"));
    let status = pool.get_status(false);
    let row = &status["accounts"][0];
    assert_eq!(row["unavailable"], "routing");
    assert!(crate::js::date::parse(row["routingFailedUntil"].as_str().unwrap()) > now_ms());

    assert_eq!(ask(&proxy).await.unwrap().status, 200);
    assert_eq!(routing_lines(&printed).len(), 1, "the next request does not pay for it again");
    assert_eq!(seen(&upstream), ["sk-direct", "sk-direct"]);
    let text = render_status(&status, RenderOptions { color: false, now: now_ms() });
    let explained = UNAVAILABLE_TEXT.iter().find(|(reason, _)| *reason == "routing").unwrap().1;
    assert!(text.contains(explained) && text.contains("routing proxy down, retry in"), "{text}");
}

// js: routing-failover.test.js:225
#[tokio::test(flavor = "local")]
async fn a_proxy_that_never_answers_is_a_failure_of_the_proxy() {
    let _env = env::scoped(&[("TEAMCLAUDE_ROUTING_TIMEOUT_MS", Some("80"))]);
    let printed = console::capture();
    let hole = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = hole.local_addr().unwrap().port();
    let (upstream, pool, proxy) = routed(&format!("socks5h://127.0.0.1:{port}"), false).await;
    assert_eq!(ask(&proxy).await.unwrap().status, 200);
    assert_eq!(seen(&upstream), ["sk-direct"]);
    let failed = routing_lines(&printed);
    assert_eq!(failed.len(), 1);
    assert!(failed[0].contains("SOCKS5 handshake timed out after 80ms"), "{}", failed[0]);
    assert_eq!(pool.unavailable_reason(&account(&pool, 0), None, None), Some("routing"));
}

// js: routing-failover.test.js:260
#[tokio::test(flavor = "local")]
async fn the_only_accounts_dead_proxy_is_the_answer() {
    let printed = console::capture();
    let dead = closed_port().await;
    let (upstream, _pool, proxy) = routed(&format!("socks5://127.0.0.1:{dead}"), true).await;
    for _ in 0..2 {
        let response = ask(&proxy).await.expect("an answer, not a closed connection");
        assert_eq!(response.status, 429);
        let wait: f64 = response.header("retry-after").unwrap().parse().unwrap();
        assert!((1.0..=30.0).contains(&wait), "{wait}");
        let message = response.json()["error"]["message"].as_str().unwrap().to_string();
        assert!(message.contains("account \"routed\" cannot reach its routing proxy"), "{message}");
        assert!(!message.to_lowercase().contains("quota"), "{message}");
    }
    assert_eq!(routing_lines(&printed).len(), 1, "the second request never dialled the dead proxy");
    assert!(upstream.requests().is_empty());
}

// js: routing-failover.test.js:290
#[tokio::test(flavor = "local")]
async fn the_hold_of_a_dead_proxy_is_short_and_ends_with_an_answer_or_another_proxy() {
    let dead = format!("socks5://127.0.0.1:{}", closed_port().await);
    let (upstream, pool, proxy) = routed(&dead, false).await;
    let held = account(&pool, 0);
    assert_eq!(pool.mark_routing_failed(1, None), None, "an account without a proxy has none to fail");
    let until = pool.mark_routing_failed(0, None).unwrap();
    assert!(until > now_ms() && until <= now_ms() + 30_050.0);
    assert_eq!(pool.mark_routing_failed(0, Some(5.0)), Some(until), "a shorter hold does not shorten a longer one");
    assert!(pool.is_routing_down(0, now_ms()) && !pool.is_routing_down(0, until + 1.0));
    assert_eq!(held.borrow().routing_failed_until, None);

    let socks = Socks5Proxy::start().await;
    let give = |url: &str| pool.set_routing(0, parse_routing_url(url).unwrap());
    pool.mark_routing_failed(0, None);
    give(&dead);
    assert!(pool.is_routing_down(0, now_ms()), "the same address again changes nothing");
    give(&format!("socks5://127.0.0.1:{}", socks.port()));
    assert!(!pool.is_routing_down(0, now_ms()));

    held.update(|a| a.routing_failed_until = Some(now_ms() + 30_000.0));
    let body = json!({"model": "claude-test-model", "max_tokens": 1, "messages": []});
    assert_eq!(proxy.post("/tc-acct/routed/v1/messages", &[], &body).await.status, 200, "a pin still names it");
    assert_eq!((socks.seen().host.as_str(), socks.seen().port), ("127.0.0.1", upstream.port));
    assert_eq!(held.borrow().routing_failed_until, None);
}

// ── sx.org ───────────────────────────────────────────────────

/// Provisioned for 429s with a proxy that is not there.
async fn sx() -> Rc<SxManager> {
    let sx = SxManager::new(|_| {});
    sx.api_key.replace(Some("k".into()));
    sx.proxy.replace(Some(SxProxy { host: "127.0.0.1".into(), port: closed_port().await, ..SxProxy::default() }));
    sx.mode.set(SxMode::On429);
    Rc::new(sx)
}

/// One 429 for a second, then answers.
async fn limited_once() -> FakeUpstream {
    let first = std::cell::Cell::new(true);
    FakeUpstream::start(move |_| {
        if !first.replace(false) {
            return Reply::json(200, &message());
        }
        let headers = [("retry-after", "1"), ("anthropic-ratelimit-unified-status", "allowed")];
        Reply::json_with(429, &headers, &error("rate_limit_error", "slow down"))
    })
    .await
}

// js: routing-sx-429.test.js:115
// js: routing-sx-429.test.js:144
#[tokio::test(flavor = "local")]
async fn a_rate_limit_goes_out_by_sx_unless_the_account_has_a_proxy_of_its_own() {
    for own_proxy in [true, false] {
        let _clock = clock_of_timers();
        let printed = console::capture();
        let (upstream, socks, sx) = (limited_once().await, Socks5Proxy::start().await, sx().await);
        let routing = json!({"routing": format!("socks5://127.0.0.1:{}", socks.port())});
        let pool = pool(json!([api_key("a", if own_proxy { routing } else { json!({}) })]));
        let given = sx.clone();
        let proxy = Proxy::with(&pool, &upstream.url(), json!({"proxy": {}}), |c| c.sx = Some(given)).await;
        if own_proxy {
            let (answer, ()) =
                tokio::join!(ask(&proxy), skip_after(&printed, "waiting 1s, retrying same account", 1000.0));
            assert_eq!((answer.unwrap().status, upstream.requests().len()), (200, 2));
            assert_eq!(socks.seen().port, upstream.port);
            assert!(!sx.is_recently_rate_limited());
        } else {
            let armed = async {
                eventually("the retry", || printed.text().contains("retrying via sx.org")).await;
                assert!(sx.is_recently_rate_limited());
                pass_time(1000.0).await;
            };
            tokio::join!(ask(&proxy), armed);
        }
        assert_eq!(printed.text().contains("retrying via sx.org"), !own_proxy, "{}", printed.text());
    }
}

// ── A full queue ─────────────────────────────────────────────

// js: upstream-overload.test.js:38
#[test]
fn a_request_past_the_queue_is_refused_here_and_is_about_no_account() {
    // The pool of connections reads its limits once per thread.
    let alone = std::thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build_local(Default::default());
        runtime.unwrap().block_on(overload());
    });
    alone.join().unwrap();
}

async fn overload() {
    let _env =
        env::scoped(&[("TEAMCLAUDE_UPSTREAM_MAX_SOCKETS", Some("1")), ("TEAMCLAUDE_UPSTREAM_MAX_QUEUE", Some("0"))]);
    let release = Gate::new();
    let gate = release.clone();
    let upstream = FakeUpstream::start(move |_| late(&gate, &json!({}))).await;
    let pool = pool(keys(&["a", "b"]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let activity = proxy.activity();
    let meanwhile = async {
        upstream.received(1).await;
        let refused = ask(&proxy).await.unwrap();
        assert_eq!((refused.status, refused.header("retry-after").as_deref()), (503, Some("1")));
        assert_eq!(refused.json()["error"]["type"], "overloaded_error");
        assert_eq!(upstream.requests().len(), 1, "on neither account");
        let end = ended(&activity, 1).await;
        assert_eq!((end.status, end.account.as_deref()), (Some(503), Some("(upstream queue full)")));
        assert!(pool.list().iter().all(|a| a.borrow().status == AccountStatus::Active));
        release.open();
    };
    let (first, ()) = tokio::join!(ask(&proxy), meanwhile);
    assert_eq!(first.unwrap().status, 200);
    assert_eq!(ask(&proxy).await.unwrap().status, 200);
    assert_eq!(upstream.requests().len(), 2);
}

// ── The client's headers ─────────────────────────────────────

// js: upstream-credential-hygiene.test.js:45
// js: upstream-credential-hygiene.test.js:66
// js: upstream-credential-hygiene.test.js:286
#[tokio::test(flavor = "local")]
async fn the_accounts_credential_replaces_the_clients_and_a_proxys_headers_stop_here() {
    let forwarded = [
        ("x-forwarded-for", "203.0.113.7, 10.0.0.1"),
        ("x-forwarded-host", "proxy.internal.example"),
        ("x-forwarded-proto", "https"),
        ("x-forwarded-port", "443"),
        ("x-real-ip", "203.0.113.7"),
        ("forwarded", "for=203.0.113.7;proto=https;host=proxy.internal.example"),
        ("via", "1.1 caddy"),
    ];
    let own = [
        ("x-api-key", "k"),
        ("authorization", "Bearer client-anthropic-oauth-token"),
        ("anthropic-beta", "oauth-2025-04-20"),
    ];
    for (account, credential, absent) in [
        (api_key("a", json!({})), ("x-api-key", "sk-a"), "authorization"),
        (oauth("a", json!({})), ("authorization", "Bearer t-a"), "x-api-key"),
    ] {
        let upstream = FakeUpstream::start(|_| ok()).await;
        let proxy = Proxy::start(&pool(json!([account])), &upstream.url(), json!({})).await;
        let body = json!({"model": "claude-sonnet-4-6", "messages": []});
        assert_eq!(proxy.post("/v1/messages", &[&own[..], &forwarded].concat(), &body).await.status, 200);
        let sent = &upstream.requests()[0];
        assert_eq!((sent.header(credential.0), sent.header(absent)), (Some(credential.1), None));
        assert_eq!(sent.header("anthropic-beta"), Some("oauth-2025-04-20"));
        for (name, _) in forwarded {
            assert_eq!(sent.header(name), None, "{name}");
        }
    }
}
