//! Failing over: one hop for a rate limit or a 5xx, none for a pin, and the pool's cursor stays where it is.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_manager::SelectionRequest;
use crate::env;

fn fleet(names: &[&str]) -> Rc<AccountManager> {
    pool(names.iter().map(|name| oauth(name, json!({}))).collect())
}

fn is_paused(pool: &AccountManager, index: i64) -> bool {
    pool.is_paused(index, now_ms())
}

fn throttled(retry_after: &str) -> Reply {
    Reply::json_with(
        429,
        &[("retry-after", retry_after)],
        &json!({"type": "error", "error": {"type": "rate_limit_error"}}),
    )
}

fn overloaded() -> Reply {
    Reply::json(529, &error("overloaded_error", "Overloaded"))
}

fn not_allowed() -> Reply {
    Reply::json(403, &error("permission_error", "Request not allowed"))
}

/// An upstream that answers by the token.
async fn by_token(answer: impl Fn(&str) -> Reply + 'static) -> FakeUpstream {
    FakeUpstream::start(move |req| answer(&token(req))).await
}

// ── A 429 without any header ─────────────────────────────────

const HEADERLESS: &str = "TEAMCLAUDE_HEADERLESS_429_RETRY_DELAY_MS";

fn unavailable() -> Reply {
    Reply::json(429, &error("rate_limit_error", "This model is not available."))
}

/// Refuses `claude-retired` without headers, whoever asks.
async fn retiring() -> FakeUpstream {
    FakeUpstream::start(|req| if req.json()["model"] == "claude-retired" { unavailable() } else { ok() }).await
}

// js: request-scoped-429.test.js:81
#[tokio::test(flavor = "local")]
async fn a_429_that_follows_the_request_is_asked_once_more_and_handed_on() {
    let _env = env::scoped(&[(HEADERLESS, Some("25"))]);
    let upstream = retiring().await;
    let pool = fleet(&["a", "b"]);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let started = now_ms();
    let refused = proxy.ask("claude-retired").await;
    assert_eq!((refused.status, refused.header("retry-after")), (429, None), "no wait is made up");
    assert!(refused.text().contains("not available"));
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-b"], "one hop, one retry, no third account");
    assert!(now_ms() - started < 5000.0);
    assert!(!is_paused(&pool, 0) && !is_paused(&pool, 1));
    assert_eq!(proxy.ask("claude-fine").await.status, 200);
    assert_eq!(seen(&upstream)[3], "t-a", "the cursor stayed");
}

// js: request-scoped-429.test.js:109
#[tokio::test(flavor = "local")]
async fn one_that_clears_on_the_retry_is_never_shown() {
    let _env = env::scoped(&[(HEADERLESS, Some("300"))]);
    let _clock = clock_of_timers();
    let printed = console::capture();
    let refused = Cell::new(0);
    let upstream = FakeUpstream::start(move |_| {
        refused.set(refused.get() + 1);
        if refused.get() <= 2 { unavailable() } else { ok() }
    })
    .await;
    let proxy = Proxy::start(&fleet(&["a", "b"]), &upstream.url(), json!({})).await;
    let started = now_ms();
    let (response, ()) = tokio::join!(proxy.ask("claude-retired"), skip_after(&printed, "in 300ms", 300.0));
    assert_eq!(response.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-b"]);
    assert!(now_ms() - started >= 300.0, "the setting is what is waited");
}

const RETRYING_B: &str = "429 followed the request onto \"b\" with no rate-limit headers — retrying";

// js: request-scoped-429.test.js:145
#[tokio::test(flavor = "local")]
async fn a_retry_whose_account_is_removed_hands_on_its_refusal() {
    let _env = env::scoped(&[(HEADERLESS, Some("25"))]);
    let upstream = by_token(|token| if token == "t-c" { ok() } else { unavailable() }).await;
    let pool = fleet(&["a", "b", "c"]);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let removing = pool.clone();
    let _lines = on_line(move |line| {
        if line.contains(RETRYING_B) {
            remove(&removing, "b");
        }
    });
    let refused = proxy.ask("claude-retired").await;
    assert_eq!(refused.status, 429);
    assert!(refused.text().contains("not available"));
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
    assert_eq!(resting(&pool), "a");
}

// js: request-scoped-429.test.js:172
#[tokio::test(flavor = "local")]
async fn the_retry_runs_on_the_first_account_of_the_list_too() {
    let _env = env::scoped(&[(HEADERLESS, Some("25"))]);
    let upstream = retiring().await;
    let pool = fleet(&["a", "b"]);
    pool.current_index.set(1);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-retired").await.status, 429);
    assert_eq!(seen(&upstream), ["t-b", "t-a", "t-a"]);
}

// js: request-scoped-429.test.js:188
#[tokio::test(flavor = "local")]
async fn the_retry_stays_on_its_account_though_it_is_throttled_meanwhile() {
    let _env = env::scoped(&[(HEADERLESS, Some("25"))]);
    let upstream = retiring().await;
    let pool = fleet(&["a", "b", "c"]);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let throttling = pool.clone();
    let _lines = on_line(move |line| {
        if line.contains(RETRYING_B) {
            throttling.mark_rate_limited(1, 60.0);
        }
    });
    assert_eq!(proxy.ask("claude-retired").await.status, 429);
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-b"]);
}

// js: request-scoped-429.test.js:207
#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_during_the_wait_is_not_retried_for() {
    let _env = env::scoped(&[(HEADERLESS, Some("600000"))]);
    let printed = console::capture();
    let upstream = retiring().await;
    let proxy = Proxy::start(&fleet(&["a", "b"]), &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[], br#"{"model":"claude-retired"}"#).await;
    eventually("the wait", || printed.text().contains("retrying it once")).await;
    drop(client);
    // The wait ends with the client, not with its time.
    eventually("the end of the request", || told(&activity, "end").len() == 1).await;
    assert_eq!(told(&activity, "end")[0].status, Some(499));
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
}

// js: request-scoped-429.test.js:231
#[tokio::test(flavor = "local")]
async fn with_an_answer_on_the_wire_the_retry_is_skipped() {
    use crate::server::forward::{ForwardContext, forward_request};
    let _env = env::scoped(&[(HEADERLESS, Some("25"))]);
    let upstream = retiring().await;
    let pool = fleet(&["a", "b"]);
    let context = Rc::new(ProxyContext::new(pool, crate::config::live(json!({"upstream": upstream.url()}))));
    let body = json!({"model": "claude-retired", "messages": []});
    let bytes = bytes::Bytes::from(crate::js::stringify(&body));
    let host = crate::transport::Server::from_fn(move |req, res| {
        let (context, body) = (context.clone(), bytes.clone());
        async move {
            res.write_head(200, [("content-type", "application/json")]);
            let mut ctx = ForwardContext::for_model("claude-retired");
            forward_request(&context, &req, &res, body, &mut ctx).await;
            res.end_with(r#"{"served":"before the 429"}"#);
        }
    });
    let port = host.listen(0, "127.0.0.1").await.unwrap().port();
    let response = crate::support::post(port, "/v1/messages", &[], &body).await;
    assert_eq!((response.status, response.json()), (200, json!({"served": "before the 429"})));
    assert_eq!(seen(&upstream), ["t-a", "t-b"], "the hop, and no retry");
}

// js: request-scoped-429.test.js:268
#[tokio::test(flavor = "local")]
async fn a_request_that_could_wait_twice_waits_once() {
    let _env = env::scoped(&[(HEADERLESS, Some("400"))]);
    let _clock = clock_of_timers();
    let printed = console::capture();
    let upstream = retiring().await;
    let pool = fleet(&["a", "b", "c"]);
    // Nobody to hop to at first, and somebody after the wait.
    for index in [1, 2] {
        account(&pool, index).update(|a| a.paused_until = Some(now_ms() + 200.0));
    }
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (response, ()) = tokio::join!(proxy.ask("claude-retired"), skip_after(&printed, "in 400ms", 400.0));
    assert_eq!(response.status, 429);
    assert_eq!(upstream.requests().len(), 3, "the refusal, the retry and the hop after it");
    assert_eq!(printed.text().matches("in 400ms").count(), 1);
}

// js: request-scoped-429.test.js:289
#[tokio::test(flavor = "local")]
async fn with_nobody_to_hop_to_there_is_one_retry_after_two_seconds() {
    let _clock = clock_of_timers();
    let printed = console::capture();
    let upstream = retiring().await;
    let pool = fleet(&["a"]);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let started = now_ms();
    let (response, ()) = tokio::join!(proxy.ask("claude-retired"), skip_after(&printed, "in 2000ms", 2000.0));
    assert_eq!((response.status, upstream.requests().len()), (429, 2));
    let took = now_ms() - started;
    assert!((1900.0..10_000.0).contains(&took), "{took}");
    assert!(!is_paused(&pool, 0));
}

// js: request-scoped-429.test.js:303
#[tokio::test(flavor = "local")]
async fn a_delay_of_zero_switches_the_retry_off() {
    let _env = env::scoped(&[(HEADERLESS, Some("0"))]);
    for names in [&["a", "b"][..], &["a"]] {
        let upstream = retiring().await;
        let pool = fleet(names);
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        let started = now_ms();
        let response = proxy.ask("claude-retired").await;
        assert_eq!((response.status, response.header("retry-after")), (429, None));
        let every: Vec<String> = names.iter().map(|n| format!("t-{n}")).collect();
        assert_eq!(seen(&upstream), every, "the hop where there is one, and no retry");
        assert!(now_ms() - started < 1500.0);
        assert!((0..names.len()).all(|i| !is_paused(&pool, i as i64)));
    }
}

// js: request-scoped-429.test.js:325
#[tokio::test(flavor = "local")]
async fn a_429_with_a_retry_after_is_a_throttle() {
    let _clock = clock_of_timers();
    let printed = console::capture();
    let upstream = by_token(|_| throttled("1")).await;
    let pool = fleet(&["a"]);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let watch = async {
        eventually("the wait", || printed.text().contains("waiting 1s")).await;
        assert!(is_paused(&pool, 0));
        pass_time(1000.0).await;
    };
    tokio::join!(proxy.ask("claude-retired"), watch);
}

// ── One hop ──────────────────────────────────────────────────

// js: bounded-failover.test.js:45
// js: bounded-failover.test.js:174
// js: bounded-failover.test.js:237
// js: bounded-failover.test.js:525
#[tokio::test(flavor = "local")]
async fn a_rate_limit_and_a_5xx_go_to_an_idle_account() {
    let headerless = Reply::json_with(429, &[("x-should-retry", "true")], &error("rate_limit_error", "Error"));
    for reply in [throttled("60"), headerless, overloaded()] {
        let upstream = by_token(move |token| if token == "t-a" { reply.clone() } else { ok() }).await;
        let proxy = Proxy::start(&fleet(&["a", "b"]), &upstream.url(), json!({})).await;
        assert_eq!(proxy.ask("claude-x").await.status, 200);
        assert_eq!(seen(&upstream), ["t-a", "t-b"]);
    }
}

// js: bounded-failover.test.js:63
#[tokio::test(flavor = "local")]
async fn a_served_request_is_sent_once() {
    let upstream = by_token(|_| ok()).await;
    let proxy = Proxy::start(&fleet(&["a", "b"]), &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    let (one, two) = tokio::join!(proxy.ask("claude-x"), proxy.ask("claude-x"));
    assert_eq!((one.status, two.status, upstream.requests().len()), (200, 200, 3));
}

// js: bounded-failover.test.js:79
#[tokio::test(flavor = "local")]
async fn a_hop_never_lands_on_an_account_that_was_tried() {
    let upstream = by_token(|token| if token == "t-a" { not_allowed() } else { throttled("300") }).await;
    let proxy = Proxy::start(&fleet(&["a", "b"]), &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 429);
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
}

// js: bounded-failover.test.js:102
#[tokio::test(flavor = "local")]
async fn after_a_hop_the_account_it_went_around_is_not_tried_again() {
    for first in [throttled("1"), overloaded()] {
        let upstream = by_token(move |token| match token {
            "t-a" => first.clone(),
            "t-b" => not_allowed(),
            _ => ok(),
        })
        .await;
        let proxy = Proxy::start(&fleet(&["a", "b", "c"]), &upstream.url(), json!({})).await;
        assert_eq!(proxy.ask("claude-x").await.status, 200);
        assert_eq!(seen(&upstream), ["t-a", "t-b", "t-c"]);
    }
}

// js: bounded-failover.test.js:139
#[tokio::test(flavor = "local")]
async fn a_5xx_after_a_rate_limit_hops_on_and_not_back() {
    let refused = Cell::new(false);
    let upstream = by_token(move |token| match token {
        "t-a" if !refused.replace(true) => Reply::json_with(
            429,
            &[("retry-after", "30"), ("anthropic-ratelimit-requests-remaining", "0")],
            &error("rate_limit_error", "slow down"),
        ),
        "t-b" => overloaded(),
        _ => ok(),
    })
    .await;
    let pool = pool(json!([oauth("a", json!({})), oauth("b", json!({})), oauth("c", json!({"priority": 1}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-c"]);
}

// js: bounded-failover.test.js:194
// js: bounded-failover.test.js:208
#[tokio::test(flavor = "local")]
async fn a_second_429_goes_to_the_client_though_a_third_account_would_serve() {
    for names in [&["a", "b"][..], &["a", "b", "c"]] {
        let upstream = by_token(|token| if token == "t-c" { ok() } else { throttled("300") }).await;
        let proxy = Proxy::start(&fleet(names), &upstream.url(), json!({})).await;
        assert_eq!(proxy.ask("claude-x").await.status, 429);
        assert_eq!(seen(&upstream), ["t-a", "t-b"]);
    }
}

// js: bounded-failover.test.js:253
#[tokio::test(flavor = "local")]
async fn a_529_of_the_whole_provider_stops_after_one_hop() {
    let upstream = by_token(|_| overloaded()).await;
    let proxy = Proxy::start(&fleet(&["a", "b"]), &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 529);
    assert_eq!(upstream.requests().len(), 2);
}

fn spent(retry_after: &str) -> Reply {
    Reply::json_with(
        429,
        &[("retry-after", retry_after), ("anthropic-ratelimit-unified-5h-status", "rejected")],
        &json!({"type": "error", "error": {"type": "rate_limit_error"}}),
    )
}

// js: bounded-failover.test.js:266
#[tokio::test(flavor = "local")]
async fn a_spent_quota_rotates_and_throttles() {
    let upstream = by_token(|token| if token == "t-a" { spent("60") } else { ok() }).await;
    let pool = fleet(&["a", "b"]);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
    assert_eq!(status_of(&pool, 0), AccountStatus::Throttled);
}

// js: bounded-failover.test.js:290
#[tokio::test(flavor = "local")]
async fn a_spent_quota_at_the_end_of_a_hop_rotates_on() {
    let upstream = by_token(|token| match token {
        "t-a" => throttled("1"),
        "t-b" => spent("1"),
        _ => ok(),
    })
    .await;
    let proxy = Proxy::start(&fleet(&["a", "b", "c"]), &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-c"]);
}

/// Weekly windows that reset one after another, with rollover routing on and traffic resting on `a`.
fn rolling(names: &[&str], first: usize) -> Rc<AccountManager> {
    let accounts =
        names.iter().enumerate().map(|(i, n)| oauth(n, json!({"disabled": i < first}))).collect::<Vec<Value>>();
    let expiry_routing = json!({"enabled": true, "preempt": true});
    let pool = pool_with(json!(accounts), ManagerOptions { expiry_routing, ..ManagerOptions::default() });
    for (i, account) in pool.list().iter().enumerate() {
        account.update(|a| {
            a.quota.unified_5h = Some(0.1);
            a.quota.unified_7d = Some(0.4);
            a.quota.unified_7d_reset = Some(now_ms() + (10.0 + i as f64 * 10.0) * HOUR);
            a.probing = false;
        });
    }
    pool.select_active_account();
    pool
}

/// The window of an account rolls.
fn roll(pool: &AccountManager, index: i64) {
    account(pool, index).update(|a| a.quota.unified_7d_reset = Some(now_ms() + 500.0 * HOUR));
}

// js: bounded-failover.test.js:335
#[tokio::test(flavor = "local")]
async fn a_hop_picked_again_keeps_off_the_account_a_rollover_left() {
    let upstream = by_token(|token| if token == "t-b" { overloaded() } else { ok() }).await;
    let pool = rolling(&["a", "b", "c"], 0);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a"]);
    roll(&pool, 0);
    let removing = pool.clone();
    let _lines = on_line(move |line| {
        if line.contains("failing over once to \"c\"") {
            remove(&removing, "c");
        }
    });
    let response = proxy.ask("claude-x").await;
    assert_eq!(seen(&upstream)[1..], ["t-b"]);
    assert_ne!(response.status, 200);
}

// js: bounded-failover.test.js:387
#[tokio::test(flavor = "local")]
async fn a_rate_limit_hop_does_not_undo_a_rollover() {
    let upstream = by_token(|token| if token == "t-b" { throttled("300") } else { ok() }).await;
    let options = json!({"enabled": true, "tolerance": 1.5, "preempt": true});
    let pool = pool_with(
        json!([oauth("a", json!({})), oauth("b", json!({})), oauth("c", json!({}))]),
        ManagerOptions { expiry_routing: options, ..ManagerOptions::default() },
    );
    for (i, account) in pool.list().iter().enumerate() {
        let hours = if i == 0 { 10.0 } else { 20.0 + i as f64 * 10.0 };
        account.update(|a| {
            a.quota.unified_7d = Some(0.4);
            a.quota.unified_7d_reset = Some(now_ms() + hours * HOUR);
        });
    }
    pool.current_index.set(0);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a"]);
    roll(&pool, 0);
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    let chain = seen(&upstream)[1..].to_vec();
    assert!(chain.contains(&"t-b".into()) && !chain.contains(&"t-a".into()), "{chain:?}");
}

// js: bounded-failover.test.js:446
#[tokio::test(flavor = "local")]
async fn nor_when_the_accounts_are_renumbered_meanwhile() {
    let pool = rolling(&["x", "a", "b"], 1);
    let removing = pool.clone();
    let upstream = by_token(move |token| {
        if token != "t-b" {
            return ok();
        }
        // x goes: a becomes 0, b becomes 1.
        removing.remove_account(0);
        throttled("300")
    })
    .await;
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a"]);
    roll(&pool, 1);
    assert_eq!(proxy.ask("claude-x").await.status, 429);
    assert_eq!(seen(&upstream)[1..], ["t-b"]);
}

// js: bounded-failover.test.js:516
#[tokio::test(flavor = "local")]
async fn a_pinned_request_is_never_moved() {
    let broken = Reply::json(500, &error("api_error", "x"));
    for (reply, status) in [(overloaded(), 529), (broken, 500), (throttled("3600"), 429)] {
        let upstream = by_token(move |token| if token == "t-a" { reply.clone() } else { ok() }).await;
        let proxy = Proxy::start(&fleet(&["a", "b"]), &upstream.url(), json!({})).await;
        let body = json!({"model": "claude-x", "messages": []});
        assert_eq!(proxy.post("/tc-acct/a/v1/messages", &[], &body).await.status, status);
        let seen = seen(&upstream);
        assert!(!seen.is_empty() && seen.iter().all(|t| t == "t-a"), "{seen:?}");
    }
}

// ── A hop is a detour ────────────────────────────────────────

// js: hop-keeps-cursor.test.js:58
#[tokio::test(flavor = "local")]
async fn a_rate_limit_hop_leaves_the_cursor() {
    let _clock = clock_of_timers();
    let refused = Cell::new(false);
    let upstream =
        by_token(move |token| if token == "t-a" && !refused.replace(true) { throttled("1") } else { ok() }).await;
    let pool = fleet(&["a", "b"]);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
    assert_eq!(resting(&pool), "a");
    pass_time(1100.0).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!((resting(&pool).as_str(), seen(&upstream)[2].as_str()), ("a", "t-a"));
}

// js: hop-keeps-cursor.test.js:77
// js: hop-keeps-cursor.test.js:93
#[tokio::test(flavor = "local")]
async fn a_5xx_hop_leaves_the_cursor_wherever_it_goes() {
    for (from, to) in [("t-a", "t-b"), ("t-b", "t-a")] {
        let printed = console::capture();
        let refused = Cell::new(false);
        let upstream =
            by_token(move |token| if token == from && !refused.replace(true) { overloaded() } else { ok() }).await;
        let pool = fleet(&["a", "b"]);
        let start = i64::from(from == "t-b");
        pool.current_index.set(start);
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        assert_eq!(proxy.ask("claude-x").await.status, 200);
        assert_eq!(seen(&upstream), [from, to]);
        assert_eq!(pool.current_index.get(), start);
        assert!(!printed.text().contains("was removed before the hop reached it"));
        proxy.ask("claude-x").await;
        assert_eq!(seen(&upstream)[2], from);
    }
}

// js: hop-keeps-cursor.test.js:123
#[tokio::test(flavor = "local")]
async fn a_hop_whose_account_is_removed_is_picked_again() {
    let upstream = by_token(|token| if token == "t-a" { overloaded() } else { ok() }).await;
    let pool = pool(json!([
        oauth("a", json!({})),
        oauth("b", json!({})),
        oauth("x", json!({"disabled": true})),
        oauth("d", json!({})),
    ]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let removing = pool.clone();
    let _lines = on_line(move |line| {
        if line.contains("failing over once to \"b\"") {
            remove(&removing, "b");
        }
    });
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-d"]);
    assert_eq!(resting(&pool), "a");
}

// js: hop-keeps-cursor.test.js:160
#[tokio::test(flavor = "local")]
async fn a_hop_picked_again_respects_a_pause() {
    let upstream = by_token(|token| if token == "t-a" { overloaded() } else { ok() }).await;
    let pool = pool(json!([oauth("a", json!({})), oauth("b", json!({})), oauth("c", json!({"priority": 1}))]));
    pool.pause_account(2, 60.0, None);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let lines = Rc::new(RefCell::new(Vec::new()));
    let (removing, log) = (pool.clone(), lines.clone());
    let _lines = on_line(move |line| {
        log.borrow_mut().push(line.to_string());
        if line.contains("failing over once to \"b\"") {
            remove(&removing, "b");
        }
    });
    let response = within("the answer", proxy.ask("claude-x")).await;
    let again = lines.borrow().iter().find(|l| l.contains("\"b\" was removed before the hop reached it")).cloned();
    assert!(again.unwrap().ends_with("— no other account can take it now"));
    assert_eq!((response.status, response.header("retry-after").as_deref()), (429, Some("60")));
    assert_eq!(seen(&upstream), ["t-a"]);
    assert_eq!(resting(&pool), "a");
}

// js: hop-keeps-cursor.test.js:202
#[tokio::test(flavor = "local")]
async fn picking_an_alternate_moves_nothing() {
    let pool = fleet(&["a", "b"]);
    let ask = |exclude: &[i64]| SelectionRequest {
        exclude: exclude.iter().copied().collect(),
        model: Some("claude-x".into()),
        ..SelectionRequest::default()
    };
    pool.get_active_account(&ask(&[]));
    let before = pool.current_index.get();
    assert_eq!(pool.pick_alternate(&ask(&[before])).unwrap().name(), "b");
    assert_eq!(pool.current_index.get(), before);
    assert_eq!(pool.pick_alternate(&ask(&[0, 1])), None);
}
