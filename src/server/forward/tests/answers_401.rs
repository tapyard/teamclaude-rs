use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::json;

use super::kit::*;

/// Accepts only these tokens, as upstream does once a token was revoked before its time.
async fn revoking(live: &'static [&str]) -> FakeUpstream {
    FakeUpstream::start(move |req| {
        if live.contains(&token(req).as_str()) {
            ok()
        } else {
            Reply::json(401, &error("authentication_error", "OAuth access token has been revoked"))
        }
    })
    .await
}

fn renewing_with(access: &'static [&str]) -> (ManagerOptions, Rc<Cell<usize>>) {
    let refreshes = Rc::new(Cell::new(0));
    let count = refreshes.clone();
    let refresh_fn = refreshing(move |_| {
        count.set(count.get() + 1);
        Ok(tokens(access[count.get() - 1], "r"))
    });
    (ManagerOptions { refresh_fn, ..ManagerOptions::default() }, refreshes)
}

// js: server-401.test.js:46
#[tokio::test(flavor = "local")]
async fn a_401_renews_the_token_and_asks_the_same_account_again() {
    let upstream = revoking(&["fresh"]).await;
    let (options, refreshes) = renewing_with(&["fresh"]);
    let pool = pool_with(json!([oauth("a", json!({"accessToken": "revoked"}))]), options);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(refreshes.get(), 1);
    assert_eq!(seen(&upstream), ["revoked", "fresh"]);
    assert_eq!(status_of(&pool, 0), AccountStatus::Active);
}

// js: server-401.test.js:74
#[tokio::test(flavor = "local")]
async fn a_401_whose_renewal_is_refused_fails_over() {
    let upstream = revoking(&["t-b"]).await;
    let refresh_fn = refreshing(|_| Err(Error::new("Token refresh failed (400): invalid_grant").with_status(400)));
    let pool = pool_with(
        json!([oauth("a", json!({"accessToken": "revoked", "refreshToken": "dead"})), oauth("b", json!({}))]),
        ManagerOptions { refresh_fn, ..ManagerOptions::default() },
    );
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(seen(&upstream), ["revoked", "t-b"]);
    assert_eq!((status_of(&pool, 0), status_of(&pool, 1)), (AccountStatus::Error, AccountStatus::Active));
}

// js: server-401.test.js:110
// js: server-401.test.js:139
#[tokio::test(flavor = "local")]
async fn a_401_that_survives_the_renewal_ends_the_request() {
    let upstream = revoking(&[]).await;
    let (options, refreshes) = renewing_with(&["t1"]);
    let pool = pool_with(json!([oauth("a", json!({"accessToken": "t"}))]), options);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    // Without an end the account would be sent the request for ever.
    let response = within("the answer", proxy.ask("x")).await;
    assert_eq!(response.status, 502, "never the account's own 401");
    assert_eq!(refreshes.get(), 1);
    assert_eq!(seen(&upstream), ["t", "t1"]);
    assert_ne!(status_of(&pool, 0), AccountStatus::Error, "a later request may still repair it");
}

// js: server-401.test.js:174
#[tokio::test(flavor = "local")]
async fn a_rejected_api_key_is_not_retried_but_held() {
    let upstream = revoking(&[]).await;
    let pool = pool(json!([{"name": "k", "type": "api_key", "apiKey": "sk-bad"}]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 502);
    assert_eq!(upstream.requests().len(), 1);
    assert_eq!(status_of(&pool, 0), AccountStatus::Active);
    assert_eq!(pool.unavailable_reason(&account(&pool, 0), None, None), Some("credential"));
    assert_ne!(proxy.ask("x").await.status, 401);
    assert_eq!(upstream.requests().len(), 1);
}

// js: server-401.test.js:246
#[tokio::test(flavor = "local")]
async fn requests_in_a_row_rotate_the_token_once() {
    let upstream = revoking(&[]).await;
    let (mut options, refreshes) = renewing_with(&["t1", "t2"]);
    options.forced_refresh_floor_ms = Some(10_000.0);
    let pool = pool_with(json!([oauth("a", json!({"accessToken": "t0"}))]), options);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 502);
    assert_eq!(proxy.ask("x").await.status, 502);
    assert_eq!(refreshes.get(), 1);
}

// js: server-401.test.js:276
#[tokio::test(flavor = "local")]
async fn the_hold_of_one_refresh_token_does_not_stop_the_renewal_of_the_next() {
    let upstream = revoking(&["fresh"]).await;
    let sent = Rc::new(RefCell::new(Vec::new()));
    let log = sent.clone();
    let refresh_fn = refreshing(move |token| {
        log.borrow_mut().push(token.to_string());
        if token == "r-kept" {
            // A page in front of the endpoint, not its refusal.
            let mut err = Error::new("Token refresh failed (403): <html>Access denied</html>").with_status(403);
            err.extra.insert("grantRefused".into(), json!(false));
            return Err(err);
        }
        Ok(tokens("fresh", "r3"))
    });
    let expired = json!({"accessToken": "expired", "refreshToken": "r-kept", "expiresAt": now_ms() - HOUR});
    let pool = pool_with(json!([oauth("a", expired)]), ManagerOptions { refresh_fn, ..ManagerOptions::default() });
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 503);
    pool.update_account_tokens(0, &tokens("revoked", "r-new"));
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(*sent.borrow(), ["r-kept", "r-new"]);
    assert_eq!(seen(&upstream), ["revoked", "fresh"]);
}

// js: server-401.test.js:313
#[tokio::test(flavor = "local")]
async fn a_removal_during_a_renewal_leaves_each_account_its_own() {
    let upstream = revoking(&["b2"]).await;
    let refreshed = Rc::new(RefCell::new(Vec::new()));
    let late: Rc<RefCell<Option<Rc<AccountManager>>>> = Rc::default();
    let (log, manager) = (refreshed.clone(), late.clone());
    let refresh_fn = refreshing(move |token| {
        log.borrow_mut().push(token.to_string());
        if token == "ra" {
            // x goes: a becomes 0, b becomes 1.
            manager.borrow().as_ref().unwrap().remove_account(0);
        }
        Ok(tokens(&format!("{}2", &token[1..]), &format!("{token}2")))
    });
    let entry = |name: &str, off: bool| {
        oauth(name, json!({"accessToken": name, "refreshToken": format!("r{name}"), "disabled": off}))
    };
    let pool = pool_with(
        json!([entry("x", true), entry("a", false), entry("b", false), entry("y", true)]),
        ManagerOptions { refresh_fn, ..ManagerOptions::default() },
    );
    late.replace(Some(pool.clone()));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(*refreshed.borrow(), ["ra", "rb"]);
    assert_eq!(seen(&upstream), ["a", "a2", "b", "b2"]);
    late.replace(None);
}

// ── Accounts that cannot renew ───────────────────────────────

/// Refuses the credentials `sk-dead` and `t-dead`.
async fn half_dead() -> FakeUpstream {
    FakeUpstream::start(|req| match token(req).as_str() {
        "sk-dead" | "t-dead" => Reply::json(401, &error("authentication_error", "invalid")),
        _ => Reply::json(200, &message()),
    })
    .await
}

// js: auth-401-failover.test.js:51
#[tokio::test(flavor = "local")]
async fn a_rejected_key_fails_over_and_leaves_rotation() {
    let printed = console::capture();
    let upstream = half_dead().await;
    let pool = pool(json!([api_key("dead", json!({})), api_key("live", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    assert_eq!(proxy.ask("claude-test").await.status, 200);
    assert_eq!(seen(&upstream), ["sk-dead", "sk-live"]);
    assert_eq!(status_of(&pool, 0), AccountStatus::Active);
    assert_eq!(pool.unavailable_reason(&account(&pool, 0), None, None), Some("credential"));
    let said = |line: &String| line.contains("\"dead\"") && line.contains("held out of rotation for 60s");
    assert!(printed.lines().iter().any(said), "{}", printed.text());
    assert_eq!(proxy.ask("claude-test").await.status, 200);
    assert_eq!(seen(&upstream), ["sk-dead", "sk-live", "sk-live"]);
}

// js: auth-401-failover.test.js:73
#[tokio::test(flavor = "local")]
async fn a_login_without_a_refresh_token_is_out_for_good() {
    let upstream = half_dead().await;
    let pool = pool(json!([oauth("dead", json!({"refreshToken": null})), api_key("live", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    assert_eq!(proxy.ask("claude-test").await.status, 200);
    assert_eq!(seen(&upstream)[0], "t-dead");
    assert_eq!(status_of(&pool, 0), AccountStatus::Error);
}

// js: auth-401-failover.test.js:86
#[tokio::test(flavor = "local")]
async fn with_every_account_rejected_the_client_gets_an_error_of_the_proxys() {
    let upstream = half_dead().await;
    let pool = pool(json!([api_key("dead", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    assert_eq!(proxy.ask("claude-test").await.status, 502);
}
