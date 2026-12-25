//! Requests that wait: for a pool to come back (`holdSeconds`), for a token that could not be renewed.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;

const SEC: f64 = 1000.0;

/// The 5-hour window is spent until `reset`.
fn limited(reset: f64) -> Reply {
    let retry_after = ((reset - now_ms()) / SEC).ceil().to_string();
    let reset = (reset / SEC).floor().to_string();
    Reply::json_with(
        429,
        &[
            ("retry-after", &retry_after),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-reset", &reset),
            ("anthropic-ratelimit-unified-5h-utilization", "1"),
        ],
        &json!({"type": "error", "error": {"type": "rate_limit_error"}}),
    )
}

fn refused() -> Reply {
    Reply::json(403, &error("permission_error", "Request not allowed"))
}

/// An account with a token of its own.
fn held(name: &str, token: &str, extra: Value) -> Value {
    merged(oauth(name, json!({"accessToken": token, "refreshToken": format!("r{token}")})), extra)
}

fn expired(name: &str, token: &str) -> Value {
    held(name, token, json!({"expiresAt": now_ms() - HOUR}))
}

struct Case {
    accounts: Value,
    /// Answers by token, the start of the test and whether the pool has recovered.
    answer: fn(&str, f64, bool) -> Reply,
    during: fn(&AccountManager),
    sent: &'static [&'static str],
    refreshes: usize,
}

/// A request that is held while the pool is dry, and what it does 90 s later, when an account is back.
async fn held_until_recovery(case: Case) {
    let _clock = clock_of_timers();
    let start = now_ms();
    let printed = console::capture();
    let recovered = Rc::new(Cell::new(false));
    let (is_back, answer) = (recovered.clone(), case.answer);
    let upstream = FakeUpstream::start(move |req| answer(&token(req), start, is_back.get())).await;
    let refreshes = Rc::new(Cell::new(0));
    let count = refreshes.clone();
    let refresh_fn = refreshing(move |_| {
        count.set(count.get() + 1);
        Err(Error::new("no refresh in this test"))
    });
    let pool = pool_with(case.accounts, ManagerOptions { refresh_fn, ..ManagerOptions::default() });
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"holdSeconds": 300})).await;
    let recovery = async {
        eventually("the hold", || printed.text().contains("holding connection")).await;
        (case.during)(&pool);
        recovered.set(true);
        pass_time(90.0 * SEC).await;
    };
    let (status, ()) = tokio::join!(proxy.ask_patiently(), recovery);
    assert_eq!(status, 200);
    assert_eq!(seen(&upstream), case.sent);
    assert_eq!(refreshes.get(), case.refreshes);
}

// js: hold-recovered-accounts.test.js:150
#[tokio::test(flavor = "local")]
async fn a_held_request_goes_back_to_an_account_that_recovered() {
    held_until_recovery(Case {
        accounts: json!([held("a", "ta", json!({})), held("b", "tb", json!({}))]),
        answer: |token, start, back| match token {
            "ta" if back => ok(),
            "ta" => limited(start + 90.0 * SEC),
            _ => limited(start + HOUR),
        },
        during: |_| {},
        sent: &["ta", "tb", "ta"],
        refreshes: 0,
    })
    .await;
}

fn b_recovers(token: &str, start: f64, back: bool) -> Reply {
    match token {
        "ta" => refused(),
        _ if back => ok(),
        _ => limited(start + 90.0 * SEC),
    }
}

// js: hold-recovered-accounts.test.js:170
// js: hold-recovered-accounts.test.js:194
// js: hold-recovered-accounts.test.js:218
#[tokio::test(flavor = "local")]
async fn and_never_to_one_that_was_refused() {
    held_until_recovery(Case {
        accounts: json!([held("b", "tb", json!({})), held("a", "ta", json!({}))]),
        answer: b_recovers,
        during: |_| {},
        sent: &["tb", "ta", "tb"],
        refreshes: 0,
    })
    .await;
    // Renumbered while it is held.
    held_until_recovery(Case {
        accounts: json!([
            held("b", "tb", json!({})),
            held("x", "tx", json!({"disabled": true})),
            held("a", "ta", json!({}))
        ]),
        answer: b_recovers,
        during: |pool| pool.remove_account(1),
        sent: &["tb", "ta", "tb"],
        refreshes: 0,
    })
    .await;
    // Two accounts of one name.
    held_until_recovery(Case {
        accounts: json!([held("a", "tb", json!({})), held("a", "ta", json!({}))]),
        answer: b_recovers,
        during: |_| {},
        sent: &["tb", "ta", "tb"],
        refreshes: 0,
    })
    .await;
}

// js: hold-recovered-accounts.test.js:238
// js: hold-recovered-accounts.test.js:278
#[tokio::test(flavor = "local")]
async fn nor_to_one_whose_token_could_not_be_renewed() {
    held_until_recovery(Case {
        accounts: json!([held("b", "tb", json!({})), expired("a", "ta")]),
        answer: |token, start, back| match token {
            _ if back => ok(),
            "tb" => limited(start + 90.0 * SEC),
            _ => limited(start + HOUR),
        },
        during: |_| {},
        sent: &["tb", "tb"],
        refreshes: 1,
    })
    .await;
    held_until_recovery(Case {
        accounts: json!([held("a", "tb", json!({})), expired("a", "ta"), held("c", "tc", json!({}))]),
        answer: |token, start, back| match token {
            "tb" if back => ok(),
            "tb" => limited(start + 90.0 * SEC),
            _ => limited(start + HOUR),
        },
        during: |_| {},
        sent: &["tb", "tc", "tb"],
        refreshes: 1,
    })
    .await;
}

// js: hold-recovered-accounts.test.js:262
#[tokio::test(flavor = "local")]
async fn an_unrenewed_token_beside_a_spent_namesake_is_held_and_not_answered() {
    let printed = console::capture();
    let start = now_ms();
    let upstream = FakeUpstream::start(move |_| limited(start + 90.0 * SEC)).await;
    let refresh_fn = refreshing(|_| Err(Error::new("no refresh in this test")));
    let pool = pool_with(
        json!([held("a", "tb", json!({})), expired("a", "ta")]),
        ManagerOptions { refresh_fn, ..ManagerOptions::default() },
    );
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"holdSeconds": 300})).await;
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[], br#"{"model":"x"}"#).await;
    eventually("the hold", || printed.text().contains("holding connection")).await;
    assert_eq!(seen(&upstream), ["tb"]);
}

/// A request to two accounts that both have a second to wait each time, until `back` seconds after the start.
async fn limited_until(back: f64, hold_seconds: f64) -> (u16, Vec<f64>, FakeUpstream) {
    let _clock = clock_of_timers();
    let start = now_ms();
    let printed = console::capture();
    let times = Rc::new(RefCell::new(Vec::new()));
    let log = times.clone();
    let upstream = FakeUpstream::start(move |_| {
        log.borrow_mut().push(now_ms() - start);
        if now_ms() < start + back * SEC { limited(now_ms() + SEC) } else { ok() }
    })
    .await;
    let pool = pool(json!([held("a", "ta", json!({})), held("b", "tb", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"holdSeconds": hold_seconds})).await;
    let response = driven(&printed, proxy.ask("x")).await;
    let times = times.borrow().clone();
    (response.status, times, upstream)
}

// js: hold-recovered-accounts.test.js:301
#[tokio::test(flavor = "local")]
async fn a_retry_that_is_still_limited_waits_again() {
    let (status, times, _) = limited_until(3.0, 6.0).await;
    assert_eq!(status, 200);
    // One round goes to both accounts, and a second lies between two rounds.
    for round in times.windows(3) {
        assert!(round[2] - round[0] >= 900.0, "sent without a wait: {times:?}");
    }
}

// js: hold-recovered-accounts.test.js:327
#[tokio::test(flavor = "local")]
async fn a_hold_whose_budget_runs_out_ends_in_a_429() {
    let (status, times, _) = limited_until(f64::INFINITY, 6.0).await;
    assert_eq!(status, 429);
    assert!(times.len() <= 20, "{}", times.len());
}

// js: hold-recovered-accounts.test.js:342
#[tokio::test(flavor = "local")]
async fn without_a_hold_a_short_wait_is_still_absorbed_once() {
    let _clock = clock_of_timers();
    let start = now_ms();
    let printed = console::capture();
    let upstream =
        FakeUpstream::start(move |_| if now_ms() < start + 5.0 * SEC { limited(start + 5.0 * SEC) } else { ok() })
            .await;
    let pool = pool(json!([held("a", "ta", json!({})), held("b", "tb", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"holdSeconds": 0})).await;
    let response = driven(&printed, proxy.ask("x")).await;
    assert_eq!((response.status, upstream.requests().len()), (200, 3), "{:?}", printed.lines());
}

// js: hold-log-lines.test.js:51
#[tokio::test(flavor = "local")]
async fn the_line_about_a_hold_names_a_window_that_outlasts_it() {
    let printed = console::capture();
    let reset = ((now_ms() + 2.5 * HOUR) / SEC).floor().to_string();
    let upstream = FakeUpstream::start(move |req| {
        if token(req) != "t-a" {
            return ok();
        }
        Reply::json_with(
            429,
            &[
                ("retry-after", "3600"),
                ("anthropic-ratelimit-unified-5h-status", "rejected"),
                ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
                ("anthropic-ratelimit-unified-5h-reset", &reset),
                ("anthropic-ratelimit-unified-7d-status", "allowed"),
                ("anthropic-ratelimit-unified-7d-utilization", "0.17"),
            ],
            &error("rate_limit_error", "limit"),
        )
    })
    .await;
    let pool = pool(json!([oauth("a", json!({})), oauth("b", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("claude-x").await.status, 200);
    let line = printed.lines().into_iter().find(|l| l.contains("Quota rejection (429)")).unwrap();
    let (_, tail) = line.split_once("throttling 3600s (5h window resets in 2h ").expect(&line);
    let (minutes, tail) = tail.split_once('m').unwrap();
    assert!(minutes.parse::<u32>().is_ok());
    assert_eq!(tail, ") and switching account");
}

// ── A token that could not be renewed ────────────────────────

fn stand_down() -> Error {
    Error::coded("CALLBACK_LOCK_UNAVAILABLE", "not renewed without the callback.net lock: the lock was not to be had")
}

/// Refuses the tokens `dead-*`; the pool is told to rest on its best account.
async fn renewals(accounts: Value, refresh_fn: Option<RefreshFn>) -> (FakeUpstream, Rc<AccountManager>, Proxy) {
    let upstream = FakeUpstream::start(|req| {
        if token(req).starts_with("dead-") {
            Reply::json(401, &json!({"type": "error", "error": {"type": "authentication_error"}}))
        } else {
            ok()
        }
    })
    .await;
    let pool = pool_with(accounts, ManagerOptions { refresh_fn, ..ManagerOptions::default() });
    for account in pool.list() {
        account.update(|a| a.probing = false);
    }
    pool.select_active_account();
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": null})).await;
    (upstream, pool, proxy)
}

// js: no-forward-without-renewal.test.js:52
#[tokio::test(flavor = "local")]
async fn an_expired_token_is_not_sent_and_the_client_is_told() {
    let (upstream, _pool, proxy) = renewals(json!([expired("a", "dead-a")]), refreshing(|_| Err(stand_down()))).await;
    let (status, message) = proxy.outcome().await;
    assert!(upstream.requests().is_empty());
    assert_eq!(status, 503);
    assert!(message.contains("expired and could not be renewed"), "{message}");
}

// js: no-forward-without-renewal.test.js:64
#[tokio::test(flavor = "local")]
async fn another_account_serves_instead() {
    let accounts = json!([expired("a", "dead-a"), held("b", "live-b", json!({"expiresAt": now_ms() + 8.0 * HOUR}))]);
    let (upstream, pool, proxy) = renewals(accounts, refreshing(|_| Err(stand_down()))).await;
    account(&pool, 0).update(|a| a.quota.unified_5h = Some(0.1));
    assert_eq!(proxy.ask("claude-sonnet-4-5").await.status, 200);
    assert_eq!(seen(&upstream), ["live-b"]);
}

// js: no-forward-without-renewal.test.js:74
#[tokio::test(flavor = "local")]
async fn a_renewal_that_works_is_used() {
    let (upstream, _pool, proxy) =
        renewals(json!([expired("a", "dead-a")]), refreshing(|_| Ok(tokens("live-a2", "rt-a2")))).await;
    assert_eq!(proxy.ask("claude-sonnet-4-5").await.status, 200);
    assert_eq!(seen(&upstream), ["live-a2"]);
}

fn page_in_front() -> Error {
    let mut err = Error::new("Token refresh failed (403): <html>Access denied</html>").with_status(403);
    err.extra.insert("grantRefused".into(), json!(false));
    err
}

fn expired_tokens(access: &str, refresh: &str) -> Tokens {
    Tokens { expires_at: Some(now_ms() - HOUR), ..tokens(access, refresh) }
}

// js: no-forward-without-renewal.test.js:88
#[tokio::test(flavor = "local")]
async fn a_new_refresh_token_is_renewed_inside_the_hold_of_the_old_one() {
    let sent = Rc::new(RefCell::new(Vec::new()));
    let log = sent.clone();
    let refresh_fn = refreshing(move |token| {
        log.borrow_mut().push(token.to_string());
        if token == "rdead-a" {
            Err(page_in_front())
        } else {
            Ok(tokens(&format!("live-{token}"), &format!("{token}-next")))
        }
    });
    let (upstream, pool, proxy) = renewals(json!([expired("a", "dead-a")]), refresh_fn).await;
    assert_eq!(proxy.ask("claude-sonnet-4-5").await.status, 503);
    pool.update_account_tokens(0, &expired_tokens("dead-new", "rt-new"));
    assert_eq!(proxy.ask("claude-sonnet-4-5").await.status, 200);
    assert_eq!(*sent.borrow(), ["rdead-a", "rt-new"]);
    assert_eq!(seen(&upstream), ["live-rt-new"]);
}

fn rate_limited_endpoint() -> Error {
    let mut err = Error::new("Token refresh failed (429): {}").with_status(429);
    err.extra.insert("retryAfterMs".into(), json!(120_000));
    err
}

// js: unrenewed-retry-after.test.js:32
// js: unrenewed-retry-after.test.js:41
// js: unrenewed-retry-after.test.js:53
#[tokio::test(flavor = "local")]
async fn the_503_says_when_a_renewal_may_be_tried_again() {
    let off = held("a", "off-a", json!({"disabled": true}));
    for (others, fail, expected) in [
        (vec![], rate_limited_endpoint as fn() -> Error, 31.0..=120.0),
        // Nothing holds the renewal: the short default.
        (vec![], stand_down, 30.0..=30.0),
        // By its own record, not by that of its namesake.
        (vec![off], rate_limited_endpoint, 31.0..=120.0),
    ] {
        let mut accounts = others;
        accounts.push(expired("a", "dead-a"));
        let (_upstream, _pool, proxy) = renewals(json!(accounts), refreshing(move |_| Err(fail()))).await;
        let response = proxy.ask("claude-sonnet-4-5").await;
        assert_eq!(response.status, 503);
        let retry_after: f64 = response.header("retry-after").unwrap().parse().unwrap();
        assert!(expected.contains(&retry_after), "{retry_after}");
    }
}

// js: unrenewed-retry-after.test.js:69
#[tokio::test(flavor = "local")]
async fn the_503_counts_down_the_hold_of_the_token_it_has() {
    let clock = clock::freeze(1_794_700_800_000.0);
    let sent = Rc::new(RefCell::new(Vec::new()));
    let log = sent.clone();
    let refresh_fn = refreshing(move |token| {
        log.borrow_mut().push(token.to_string());
        Err(if token == "rdead-a" {
            page_in_front()
        } else {
            Error::new("Token refresh failed (500): {}").with_status(500)
        })
    });
    let (_upstream, pool, proxy) = renewals(json!([expired("a", "dead-a")]), refresh_fn).await;
    let retry_after = async || {
        let response = proxy.ask("claude-sonnet-4-5").await;
        (response.status, response.header("retry-after").unwrap())
    };
    assert_eq!(retry_after().await, (503, "30".into()));
    clock.advance(20_000.0);
    assert_eq!(retry_after().await, (503, "10".into()));
    pool.update_account_tokens(0, &expired_tokens("dead-new", "rt-new"));
    assert_eq!(retry_after().await, (503, "30".into()), "nothing holds the new token");
    assert_eq!(*sent.borrow(), ["rdead-a", "rt-new"]);
}
