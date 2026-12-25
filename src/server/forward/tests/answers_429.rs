use serde_json::{Value, json};

use super::kit::*;
use crate::js::date::iso_string;

fn throttled(retry_after: &str) -> Reply {
    Reply::json_with(
        429,
        &[("retry-after", retry_after)],
        &json!({"type": "error", "error": {"type": "rate_limit_error"}}),
    )
}

fn is_paused(pool: &AccountManager, index: i64) -> bool {
    pool.is_paused(index, now_ms())
}

// js: server-429.test.js:54
// js: server-429.test.js:65
#[tokio::test(flavor = "local")]
async fn a_persistent_429_ends_after_a_bounded_number_of_retries() {
    for retry_after in ["1", "-1"] {
        let _clock = clock_of_timers();
        let printed = console::capture();
        let upstream = FakeUpstream::start(move |_| throttled(retry_after)).await;
        let pool = pool(json!([oauth("a", json!({}))]));
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        let (response, ()) = tokio::join!(proxy.ask("x"), skip_after(&printed, "waiting 1s", 1000.0));
        assert_eq!(response.status, 429);
        assert!((1..=4).contains(&upstream.requests().len()), "{}", upstream.requests().len());
        assert_eq!(status_of(&pool, 0), AccountStatus::Active, "a rate limit does not rotate");
        assert!(is_paused(&pool, 0), "others wait for the account");
    }
}

// js: server-429.test.js:73
#[tokio::test(flavor = "local")]
async fn a_long_retry_after_is_handed_on_and_not_slept_through() {
    let upstream = FakeUpstream::start(|_| throttled("300")).await;
    let pool = pool(json!([oauth("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let started = now_ms();
    let response = proxy.ask("x").await;
    assert!(now_ms() - started < 150_000.0);
    assert_eq!((response.status, upstream.requests().len()), (429, 1));
    assert_eq!(status_of(&pool, 0), AccountStatus::Active);
    assert!(is_paused(&pool, 0));
}

// js: server-429.test.js:124
#[tokio::test(flavor = "local")]
async fn a_rate_limit_hops_once_and_draws_in_no_third_account() {
    let _clock = clock_of_timers();
    let printed = console::capture();
    let upstream = FakeUpstream::start(|_| throttled("1")).await;
    let pool = pool(json!([oauth("a", json!({})), oauth("b", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (response, ()) = tokio::join!(proxy.ask("x"), skip_after(&printed, "waiting 1s", 1000.0));
    assert_eq!(response.status, 429);
    let mut accounts = seen(&upstream);
    accounts.sort();
    accounts.dedup();
    assert_eq!(accounts.len(), 2);
    assert_eq!((status_of(&pool, 0), status_of(&pool, 1)), (AccountStatus::Active, AccountStatus::Active));
}

// js: server-429.test.js:175
#[tokio::test(flavor = "local")]
async fn a_spent_quota_rotates_to_the_next_account() {
    let upstream = FakeUpstream::start(|req| {
        if token(req) != "t-a" {
            return Reply::json(200, &message());
        }
        Reply::json_with(
            429,
            &[("retry-after", "60"), ("anthropic-ratelimit-unified-5h-status", "rejected")],
            &json!({"type": "error", "error": {"type": "rate_limit_error"}}),
        )
    })
    .await;
    let pool = pool(json!([oauth("a", json!({})), oauth("b", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(status_of(&pool, 0), AccountStatus::Throttled);
    assert!(seen(&upstream).contains(&"t-b".to_string()));
}

// js: server-429.test.js:215
#[tokio::test(flavor = "local")]
async fn a_pool_that_is_dry_for_a_moment_is_waited_for() {
    let _clock = clock_of_timers();
    let printed = console::capture();
    let upstream = FakeUpstream::start(|_| Reply::json(200, &message())).await;
    let pool = pool(json!([oauth("a", json!({}))]));
    pool.mark_rate_limited(0, 1.0);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let started = now_ms();
    let (response, ()) = tokio::join!(proxy.ask("x"), skip_after(&printed, "waiting 1s before retry", 1000.0));
    assert_eq!((response.status, upstream.requests().len()), (200, 1));
    assert!(now_ms() - started >= 900.0);
}

// js: server-429.test.js:258
#[tokio::test(flavor = "local")]
async fn a_stale_reading_over_the_threshold_is_probed_and_not_believed_for_ever() {
    let upstream = FakeUpstream::start(|_| {
        Reply::json_with(200, &[("anthropic-ratelimit-unified-7d-utilization", "0.10")], &message())
    })
    .await;
    let pool = pool(json!([oauth("a", json!({}))]));
    let week = now_ms() + 7.0 * 24.0 * HOUR;
    pool.restore_quota_state(&json!([{"name": "a", "quota": {"unified7d": 0.98, "unified7dReset": week}}]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(upstream.requests().len(), 1);
    assert_eq!(account(&pool, 0).borrow().quota.unified_7d, Some(0.10));
}

/// One request for `claude-opus-5` to one account prepared by `setup`.
async fn refused(setup: impl FnOnce(&AccountManager), reply: Reply) -> (RawResponse, Value, usize, AccountRef) {
    let upstream = FakeUpstream::start(move |_| reply.clone()).await;
    let pool = pool(json!([oauth("a", json!({}))]));
    setup(&pool);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let response = proxy.ask("claude-opus-5").await;
    let body = response.json();
    (response, body, upstream.requests().len(), account(&pool, 0))
}

fn retry_after(response: &RawResponse) -> f64 {
    response.header("retry-after").expect("a retry-after").parse().unwrap()
}

// js: server-429.test.js:355
// js: server-429.test.js:375
#[tokio::test(flavor = "local")]
async fn a_dry_pool_says_so_with_the_wait_and_the_real_reset() {
    let (response, body, hits, account) = refused(|m| m.mark_rate_limited(0, 300.0), ok()).await;
    assert_eq!((response.status, hits), (429, 0), "nothing is sent");
    let details = &body["error"]["details"];
    assert_eq!(details["error_code"], "pool_exhausted");
    let wait = details["retry_after_seconds"].as_u64().unwrap();
    assert!(wait > 0);
    assert_eq!(response.header("retry-after"), Some(wait.to_string()));
    let until = account.borrow().rate_limited_until.unwrap();
    assert_eq!(details["resets_at"], iso_string(until));

    assert_eq!((&body["type"], &body["error"]["type"]), (&json!("error"), &json!("rate_limit_error")));
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("No account can serve this request for claude-opus-5: all 1 account"), "{message}");
    assert!(message.contains("at their quota or rate limit."), "{message}");
}

// js: server-429.test.js:384
#[tokio::test(flavor = "local")]
async fn a_wait_without_a_clock_names_no_reset() {
    let dead = |m: &AccountManager| account(m, 0).update(|a| a.status = AccountStatus::Error);
    let (response, body, hits, _) = refused(dead, ok()).await;
    assert_eq!((response.status, hits), (429, 0));
    let details = &body["error"]["details"];
    assert_eq!((&details["error_code"], &details["resets_at"]), (&json!("pool_exhausted"), &Value::Null));
    assert_eq!(details["retry_after_seconds"].as_f64().unwrap(), retry_after(&response));
}

// js: server-429.test.js:399
#[tokio::test(flavor = "local")]
async fn a_pool_with_nobody_eligible_is_not_called_exhausted() {
    let off = |m: &AccountManager| account(m, 0).update(|a| a.disabled = true);
    let (response, body, hits, _) = refused(off, ok()).await;
    assert_eq!((response.status, hits), (429, 0));
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert!(body["error"]["message"].as_str().unwrap().contains("every account eligible for it is disabled"));
    let details = &body["error"]["details"];
    assert_eq!((&details["error_code"], &details["resets_at"]), (&json!("no_eligible_account"), &Value::Null));
    assert_eq!(details["retry_after_seconds"].as_f64().unwrap(), retry_after(&response));
}

// js: server-429.test.js:414
#[tokio::test(flavor = "local")]
async fn a_429_of_upstreams_own_claims_nothing_about_the_pool() {
    let (response, body, hits, _) = refused(|_| {}, throttled("300")).await;
    assert_eq!((response.status, hits), (429, 1));
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"].get("details"), None);
}

// ── A 429 that says that retrying is useless ─────────────────

const FAST_MODE: &str =
    r#"{"type":"error","error":{"type":"rate_limit_error","message":"Usage credits are required for fast mode."}}"#;

/// Refuses `claude-fast` with these headers, except on request number `served`.
async fn fast_mode(headers: &'static [(&str, &str)], served: usize) -> (FakeUpstream, std::rc::Rc<AccountManager>) {
    let count = std::cell::Cell::new(0);
    let upstream = FakeUpstream::start(move |req| {
        count.set(count.get() + 1);
        if req.json()["model"] != "claude-fast" || count.get() == served {
            return ok();
        }
        let mut all = vec![("content-type", "application/json")];
        all.extend_from_slice(headers);
        Reply::full(429, &all, FAST_MODE)
    })
    .await;
    (upstream, pool(json!([oauth("a", json!({})), oauth("b", json!({}))])))
}

fn asked(upstream: &FakeUpstream) -> Vec<(String, String)> {
    upstream.requests().iter().map(|r| (token(r), r.json()["model"].as_str().unwrap().to_string())).collect()
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

// js: nonretryable-429.test.js:53
#[tokio::test(flavor = "local")]
async fn a_429_not_to_be_retried_is_relayed_untouched_and_pauses_nobody() {
    let (upstream, pool) = fast_mode(
        &[
            ("x-should-retry", "false"),
            ("anthropic-ratelimit-unified-overage-disabled-reason", "org_level_disabled"),
            ("anthropic-ratelimit-unified-reset", "1793491200"),
            ("request-id", "req_fast_mode"),
        ],
        0,
    )
    .await;
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let healthy = async {
        upstream.received(1).await;
        proxy.ask("claude-healthy").await
    };
    let (refused, healthy) = tokio::join!(proxy.ask("claude-fast"), healthy);
    assert_eq!((refused.status, refused.text().as_str()), (429, FAST_MODE));
    for (name, value) in [
        ("x-should-retry", Some("false")),
        ("request-id", Some("req_fast_mode")),
        ("anthropic-ratelimit-unified-overage-disabled-reason", Some("org_level_disabled")),
        ("anthropic-ratelimit-unified-reset", Some("1793491200")),
        ("retry-after", None),
    ] {
        assert_eq!(refused.header(name).as_deref(), value, "{name}");
    }
    assert_eq!((healthy.status, healthy.json()), (200, json!({"ok": true})));
    assert_eq!(asked(&upstream), pairs(&[("t-a", "claude-fast"), ("t-a", "claude-healthy")]));
    assert!(!is_paused(&pool, 0));
    assert_eq!(account(&pool, 0).borrow().ramp_started_at, None);
    assert_eq!(status_of(&pool, 0), AccountStatus::Active);
}

// js: nonretryable-429.test.js:83
#[tokio::test(flavor = "local")]
async fn not_to_be_retried_outranks_a_retry_after() {
    let (upstream, pool) = fast_mode(
        &[
            ("x-should-retry", " FALSE "),
            ("retry-after", "300"),
            ("anthropic-ratelimit-unified-overage-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-utilization", "1"),
        ],
        0,
    )
    .await;
    account(&pool, 0).update(|a| a.quota.unified_5h = Some(0.35));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let refused = proxy.ask("claude-fast").await;
    assert_eq!((refused.status, refused.text().as_str()), (429, FAST_MODE));
    assert_eq!(refused.header("retry-after").as_deref(), Some("300"));
    assert_eq!(refused.header("x-should-retry").as_deref(), Some("FALSE"));
    assert_eq!(asked(&upstream), pairs(&[("t-a", "claude-fast")]));
    assert_eq!(account(&pool, 0).borrow().quota.unified_5h, Some(0.35), "no verdict on the quota");
    assert_eq!(status_of(&pool, 0), AccountStatus::Active);
    assert!(!is_paused(&pool, 0));
    assert_eq!(proxy.ask("claude-healthy").await.status, 200);
}

// js: nonretryable-429.test.js:106
#[tokio::test(flavor = "local")]
async fn a_spent_window_rotates_whatever_it_says_of_retries() {
    let (upstream, pool) = fast_mode(
        &[
            ("x-should-retry", "false"),
            ("retry-after", "300"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-utilization", "1"),
        ],
        2,
    )
    .await;
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-fast").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
}

// js: nonretryable-429.test.js:118
#[tokio::test(flavor = "local")]
async fn a_throttle_that_may_be_retried_pauses_hops_and_waits() {
    let _clock = clock_of_timers();
    let printed = console::capture();
    let (upstream, pool) = fast_mode(&[("x-should-retry", "true"), ("retry-after", "1")], 3).await;
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (response, ()) = tokio::join!(proxy.ask("claude-fast"), skip_after(&printed, "waiting 1s", 1000.0));
    assert_eq!(response.status, 200);
    assert_eq!(asked(&upstream), pairs(&[("t-a", "claude-fast"), ("t-b", "claude-fast"), ("t-b", "claude-fast")]));
    assert!(account(&pool, 0).borrow().ramp_started_at.is_some());
}
