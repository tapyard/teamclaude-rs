//! Refresh, dead tokens and holds on renewals.

use std::cell::{Cell, RefCell};

use super::*;
use crate::account_routing::ROUTING_FAILED;
use crate::account_routing::routing_to_url;
use crate::clock;
use crate::error::{Error, Result};
use crate::js::date;
use crate::js::value::number;
use crate::oauth::RefreshOptions;
use crate::support::{FakeUpstream, Gate, Reply, TempHome, within};

/// A refresh function that also counts what it was sent.
struct Endpoint {
    sent: Rc<RefCell<Vec<String>>>,
    refresh: RefreshFn,
}

impl Endpoint {
    fn new<F>(answer: impl Fn(String) -> F + 'static) -> Self
    where
        F: Future<Output = Result<Tokens>> + 'static,
    {
        let sent: Rc<RefCell<Vec<String>>> = Rc::default();
        let log = sent.clone();
        let refresh: RefreshFn = Rc::new(move |token: String, _| {
            log.borrow_mut().push(token.clone());
            Box::pin(answer(token))
        });
        Self { sent, refresh }
    }

    fn failing(error: impl Fn() -> Error + 'static) -> Self {
        Self::new(move |_| std::future::ready(Err(error())))
    }

    fn calls(&self) -> usize {
        self.sent.borrow().len()
    }

    /// An account that holds `rt-dead` and is due for renewal.
    fn account(&self, extra: Value) -> Rc<AccountManager> {
        let mut entry =
            oauth("a", json!({"accessToken": "at-old", "refreshToken": "rt-dead", "expiresAt": now_ms() - 1000.0}));
        for (key, value) in extra.as_object().unwrap() {
            entry[key] = value.clone();
        }
        manager_with(
            json!([entry]),
            json!(0.98),
            ManagerOptions { refresh_fn: Some(self.refresh.clone()), ..Default::default() },
        )
    }
}

fn pair(access: &str, refresh: &str, expires_at: f64) -> Tokens {
    Tokens {
        access_token: Some(access.into()),
        refresh_token: Some(refresh.into()),
        expires_at: Some(expires_at),
        refresh_token_expires_at: None,
    }
}

fn auth_error(status: u16) -> Error {
    Error::new(format!("Token refresh failed ({status}): {{\"error\":\"invalid_grant\"}}")).with_status(status)
}

fn hang_up() -> Error {
    Error::new("socket hang up").with_status(500)
}

fn rate_limited(retry_after_ms: Option<f64>) -> Error {
    let mut err = Error::new("Token refresh failed (429)").with_status(429);
    if let Some(ms) = retry_after_ms {
        err.extra.insert("retryAfterMs".into(), number(ms));
    }
    err
}

fn first(m: &AccountManager) -> AccountRef {
    m.account(0).unwrap()
}

fn status(m: &AccountManager) -> AccountStatus {
    first(m).borrow().status
}

/// A grant that comes back when the test says so, with what the test says.
fn held(outcome: impl Fn() -> Result<Tokens> + 'static) -> (Endpoint, Gate) {
    let gate = Gate::new();
    let (opened, outcome) = (gate.clone(), Rc::new(outcome));
    let endpoint = Endpoint::new(move |_| {
        let (opened, outcome) = (opened.clone(), outcome.clone());
        async move {
            opened.opened().await;
            outcome()
        }
    });
    (endpoint, gate)
}

// js: dead-refresh-token.test.js:23
// js: dead-refresh-token.test.js:34
#[tokio::test(flavor = "local")]
async fn a_rejected_refresh_token_is_sent_once() {
    for (code, force) in [(400, false), (401, true)] {
        let endpoint = Endpoint::failing(move || auth_error(code));
        let m = endpoint.account(json!({}));
        m.ensure_token_fresh(0, false).await;
        assert_eq!((endpoint.calls(), status(&m)), (1, AccountStatus::Error));
        for _ in 0..25 {
            m.ensure_token_fresh(0, force).await;
        }
        assert_eq!(endpoint.calls(), 1);
    }
}

// js: dead-refresh-token.test.js:42
// js: dead-refresh-token.test.js:217
// js: dead-refresh-token.test.js:209
// js: account-error-recovery.test.js:79
#[tokio::test(flavor = "local")]
async fn a_transient_failure_is_tried_again_and_kept_as_the_reason() {
    let m = Endpoint::failing(|| Error::coded("ECONNRESET", "fetch failed")).account(json!({}));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(status(&m), AccountStatus::Active);
    let endpoint = Endpoint::failing(hang_up);
    let m = endpoint.account(json!({}));
    m.ensure_token_fresh(0, false).await;
    m.ensure_token_fresh(0, false).await;
    assert_eq!((endpoint.calls(), status(&m)), (2, AccountStatus::Active));
    assert_eq!(first(&m).borrow().credential, "at-old");
    let failure = first(&m).borrow().last_refresh_failure.clone().unwrap();
    assert_eq!((failure.reason.as_str(), failure.status), ("socket hang up", Some(500)));
    m.update_account_tokens(0, &pair("at-imported", "rt-imported", now_ms() + HOUR));
    assert_eq!(first(&m).borrow().last_refresh_failure, None);
}

// js: account-error-recovery.test.js:69
#[tokio::test(flavor = "local")]
async fn only_an_auth_rejection_is_an_error() {
    for code in [400, 401, 403] {
        let m = Endpoint::failing(move || auth_error(code)).account(json!({}));
        m.ensure_token_fresh(0, false).await;
        assert_eq!(status(&m), AccountStatus::Error);
        let reason = first(&m).borrow().error_reason.clone().unwrap();
        assert_eq!((reason.code.as_str(), reason.remedy.as_str()), ("refresh_rejected", "teamrouter login"));
        assert_eq!(reason.detail, format!("upstream rejected its refresh token ({code})"));
    }
}

// js: dead-refresh-token.test.js:51
#[tokio::test(flavor = "local")]
async fn a_new_refresh_token_lifts_the_guard() {
    let endpoint = Endpoint::new(async |token| match token.as_str() {
        "rt-dead" => Err(auth_error(400)),
        _ => Ok(pair("at-new", "rt-fresh2", now_ms() + HOUR)),
    });
    let m = endpoint.account(json!({}));
    m.ensure_token_fresh(0, false).await;
    m.ensure_token_fresh(0, false).await;
    assert_eq!(endpoint.calls(), 1);
    m.update_account_tokens(0, &pair("at-x", "rt-fresh", now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    assert_eq!((endpoint.calls(), status(&m)), (2, AccountStatus::Active));
}

// js: dead-refresh-token.test.js:70
#[tokio::test(flavor = "local")]
async fn enabling_an_account_clears_the_guard() {
    let endpoint = Endpoint::failing(|| auth_error(403));
    let m = endpoint.account(json!({}));
    m.ensure_token_fresh(0, false).await;
    m.set_disabled(0, true);
    m.set_disabled(0, false);
    m.ensure_token_fresh(0, false).await;
    assert_eq!(endpoint.calls(), 2);
}

// js: dead-refresh-token.test.js:81
// js: dead-refresh-token.test.js:117
#[tokio::test(flavor = "local")]
async fn a_successful_refresh_clears_a_stale_guard() {
    let fail = Rc::new(Cell::new(true));
    let failing = fail.clone();
    let endpoint = Endpoint::new(move |_| {
        let fail = failing.get();
        async move { if fail { Err(auth_error(400)) } else { Ok(pair("at2", "rt2", now_ms() - 1000.0)) } }
    });
    let m = endpoint.account(json!({}));
    assert_eq!(first(&m).borrow().dead_refresh_token, None);
    m.ensure_token_fresh(0, false).await;
    first(&m).update(|a| a.refresh_token = Some("rt-other".into()));
    fail.set(false);
    m.ensure_token_fresh(0, false).await;
    assert_eq!(first(&m).borrow().dead_refresh_token, None);
    m.ensure_token_fresh(0, false).await;
    assert_eq!(endpoint.calls(), 3);
}

// js: dead-refresh-token.test.js:103
#[tokio::test(flavor = "local")]
async fn a_new_access_token_beside_the_dead_refresh_token_reads_as_an_error() {
    let endpoint = Endpoint::failing(|| auth_error(400));
    let m = endpoint.account(json!({}));
    m.ensure_token_fresh(0, false).await;
    m.update_account_tokens(0, &pair("at-reimported", "rt-dead", now_ms() - 1000.0));
    assert_eq!(status(&m), AccountStatus::Active);
    m.ensure_token_fresh(0, true).await;
    assert_eq!((endpoint.calls(), status(&m)), (1, AccountStatus::Error));
}

// js: dead-refresh-token.test.js:132
// js: dead-refresh-token.test.js:172
#[tokio::test(flavor = "local")]
async fn a_failure_of_the_old_token_is_not_the_imported_ones() {
    for (error, dead) in [(auth_error(400), Some("rt-dead")), (hang_up(), None)] {
        let (endpoint, gate) = held(move || Err(error.clone()));
        let m = endpoint.account(json!({}));
        let in_flight = m.ensure_token_fresh(0, false);
        m.update_account_tokens(0, &pair("at-imported", "rt-imported", now_ms() + HOUR));
        gate.open();
        in_flight.await;
        let account = first(&m);
        let a = account.borrow();
        assert_eq!(a.dead_refresh_token.as_deref(), dead);
        assert_eq!((a.credential.as_str(), a.refresh_token.as_deref()), ("at-imported", Some("rt-imported")));
        assert_eq!((a.status, &a.last_refresh_failure), (AccountStatus::Active, &None));
        assert_eq!(*endpoint.sent.borrow(), ["rt-dead"]);
    }
}

// js: dead-refresh-token.test.js:149
#[tokio::test(flavor = "local")]
async fn a_result_for_the_old_token_does_not_replace_imported_ones() {
    let (endpoint, gate) = held(|| Ok(pair("at-stale", "rt-stale", now_ms() + HOUR)));
    let m = endpoint.account(json!({}));
    let persisted = Rc::new(Cell::new(0));
    let count = persisted.clone();
    m.on_token_refresh.set(Rc::new(move |_, _, _| count.set(count.get() + 1)));
    let in_flight = m.ensure_token_fresh(0, false);
    m.update_account_tokens(0, &pair("at-imported", "rt-imported", 4e12));
    let by_import = persisted.get();
    gate.open();
    in_flight.await;
    let account = first(&m);
    let a = account.borrow();
    assert_eq!((a.refresh_token.as_deref(), a.credential.as_str()), (Some("rt-imported"), "at-imported"));
    assert_eq!((a.expires_at, persisted.get()), (Some(4e12), by_import));
    assert!(a.refresh_in_flight.is_none());
}

// js: dead-refresh-token.test.js:185
// js: dead-refresh-token.test.js:198
#[tokio::test(flavor = "local")]
async fn a_failure_whose_hold_covers_the_imported_tokens_is_their_reason_too() {
    let (endpoint, gate) = held(|| Err(rate_limited(Some(60_000.0))));
    let m = endpoint.account(json!({}));
    let in_flight = m.ensure_token_fresh(0, false);
    m.update_account_tokens(0, &pair("at-imported", "rt-imported", now_ms() - 1000.0));
    gate.open();
    in_flight.await;
    m.ensure_token_fresh(0, false).await;
    assert_eq!(endpoint.calls(), 1);
    assert_eq!(first(&m).borrow().last_refresh_failure.as_ref().unwrap().status, Some(429));

    let (endpoint, gate) = held(|| Err(Error::coded(ROUTING_FAILED, "routing proxy down")));
    let m = endpoint.account(json!({"routing": "http://127.0.0.1:9"}));
    let in_flight = m.ensure_token_fresh(0, false);
    m.update_account_tokens(0, &pair("at-imported", "rt-imported", now_ms() - 1000.0));
    gate.open();
    in_flight.await;
    assert!(m.is_routing_down(0, now_ms()));
    assert_eq!(first(&m).borrow().last_refresh_failure.as_ref().unwrap().reason, "routing proxy down");
}

// js: dead-refresh-token.test.js:225
#[test]
fn a_token_update_writes_what_it_carries() {
    let m = manager(json!([oauth("a", json!({"accessToken": "at-1", "refreshToken": "rt-1", "expiresAt": 4e12}))]));
    let written: Rc<RefCell<Vec<Tokens>>> = Rc::default();
    let sink = written.clone();
    m.on_token_refresh.set(Rc::new(move |_, tokens, _| sink.borrow_mut().push(tokens.clone())));
    let last = || written.borrow().last().cloned().unwrap();
    let account = first(&m);
    m.update_account_tokens(0, &Tokens { refresh_token: Some("rt-2".into()), ..Tokens::default() });
    assert_eq!(last(), pair("at-1", "rt-2", 4e12));
    m.update_account_tokens(0, &Tokens { expires_at: Some(4.1e12), ..Tokens::default() });
    assert_eq!((account.borrow().credential.as_str(), account.borrow().expires_at), ("at-1", Some(4.1e12)));
    m.update_account_tokens(0, &Tokens { expires_at: Some(0.0), ..Tokens::default() });
    assert_eq!(account.borrow().expires_at, Some(4.1e12));
    // An access token without an expiry has none known, never that of the one it replaces.
    m.update_account_tokens(0, &Tokens { access_token: Some("at-3".into()), ..Tokens::default() });
    assert_eq!(last(), Tokens { expires_at: None, ..pair("at-3", "rt-2", 0.0) });
    assert_eq!(account.borrow().expires_at, None);
}

// js: dead-refresh-token.test.js:248
// js: account-error-recovery.test.js:92
#[tokio::test(flavor = "local")]
async fn a_refresh_that_worked_is_installed() {
    let m = Endpoint::new(async |_| Ok(pair("at-new", "rt-new", 4e12))).account(json!({}));
    type Heard = (i64, Tokens, Option<bool>);
    let heard: Rc<RefCell<Vec<Heard>>> = Rc::default();
    let sink = heard.clone();
    m.on_token_refresh.set(Rc::new(move |i, t, saved| sink.borrow_mut().push((i, t.clone(), saved))));
    m.ensure_token_fresh(0, false).await;
    let account = first(&m);
    let a = account.borrow();
    assert_eq!(
        (a.credential.as_str(), a.refresh_token.as_deref(), a.expires_at),
        ("at-new", Some("rt-new"), Some(4e12))
    );
    assert_eq!((a.status, a.minted), (AccountStatus::Active, true));
    assert_eq!(*heard.borrow(), [(0, pair("at-new", "rt-new", 4e12), None)]);
}

// js: dead-refresh-token.test.js:258
// js: reload-refresh-less.test.js:125
#[tokio::test(flavor = "local")]
async fn a_third_partys_credential_and_a_long_lived_one_are_never_refreshed() {
    for extra in [
        json!({"upstream": "https://glm.example/anthropic", "accessToken": "kept"}),
        json!({"longLived": true, "accessToken": "kept"}),
    ] {
        let endpoint = Endpoint::new(async |_| Ok(pair("x", "y", 4e12)));
        let m = endpoint.account(extra);
        m.ensure_token_fresh(0, false).await;
        m.ensure_token_fresh(0, true).await;
        assert_eq!((endpoint.calls(), first(&m).borrow().credential.as_str()), (0, "kept"));
    }
}

/// What two refreshes against one answer of a real token endpoint left behind.
struct Answered {
    account: AccountRef,
    calls: usize,
    errors: usize,
    held_until: Option<f64>,
    _manager: Rc<AccountManager>,
}

async fn refresh_against(code: u16, body: &str, kind: &str, codex: bool) -> Answered {
    let (body, kind) = (body.to_string(), kind.to_string());
    let endpoint = FakeUpstream::start(move |_| Reply::full(code, &[("content-type", &kind)], body.clone())).await;
    let mut entry =
        oauth("a", json!({"accessToken": "at-old", "refreshToken": "rt-a", "expiresAt": now_ms() - 1000.0}));
    if codex {
        entry["provider"] = json!("codex");
        entry["accountId"] = json!("acct-a");
    }
    let url = endpoint.url();
    let to = move |options: RefreshOptions| RefreshOptions { endpoint: Some(url.clone()), ..options };
    let to_codex = to.clone();
    let options = ManagerOptions {
        refresh_fn: Some(real(move |token, options| {
            let options = to(options);
            async move { refresh_access_token(&token, options).await }
        })),
        codex_refresh_fn: Some(real(move |token, options| {
            let options = to_codex(options);
            async move { refresh_codex_token(&token, options).await }
        })),
        ..Default::default()
    };
    let m = manager_with(json!([entry]), json!(0.98), options);
    let errors = Rc::new(Cell::new(0));
    let count = errors.clone();
    m.on_account_error.set(Rc::new(move |_| count.set(count.get() + 1)));
    m.ensure_token_fresh(0, false).await;
    // The hold of a kept refusal is noted and lapsed, so that the second call shows whether the token goes out again.
    let account = first(&m);
    let held_until = account.update(|a| a.refresh_held_until.take());
    m.ensure_token_fresh(0, false).await;
    Answered { account, calls: endpoint.requests().len(), errors: errors.get(), held_until, _manager: m }
}

fn assert_kept(answered: &Answered, code: u16, what: &str) {
    let a = answered.account.borrow();
    assert_eq!((a.status, a.refresh_token.as_deref()), (AccountStatus::Active, Some("rt-a")), "{what}");
    assert_eq!((&a.dead_refresh_token, answered.errors, answered.calls), (&None, 0, 2), "{what}");
    assert!(answered.held_until.unwrap() > now_ms(), "{what}");
    assert_eq!(a.last_refresh_failure.as_ref().unwrap().status, Some(code), "{what}");
}

// js: dead-refresh-token.test.js:319
// js: dead-refresh-token.test.js:335
#[tokio::test(flavor = "local")]
async fn a_refusal_that_is_not_about_the_grant_keeps_the_token() {
    let _home = TempHome::new();
    for (code, body, kind) in [
        (403, "<html><body>Access denied</body></html>", "text/html"),
        (401, "", "text/plain"),
        (400, "Bad Request", "text/plain"),
        (403, "{\"error\":", "application/json"),
    ] {
        assert_kept(&refresh_against(code, body, kind, false).await, code, body);
    }
    for (code, body) in [
        (401, json!({"error": "invalid_client", "error_description": "not the token"})),
        (400, json!({"error": "unauthorized_client"})),
        (400, json!({"error": "invalid_request"})),
        (400, json!({"error": "unsupported_grant_type"})),
        (400, json!({"error": "some_new_code"})),
        (403, json!({"error": "access_denied"})),
        (403, json!({"type": "error", "error": {"type": "permission_error", "message": "Request not allowed"}})),
        (401, json!({"type": "error", "error": {"type": "invalid_client", "message": "not the token"}})),
    ] {
        let body = body.to_string();
        assert_kept(&refresh_against(code, &body, "application/json", false).await, code, &body);
    }
}

// js: dead-refresh-token.test.js:349
// js: dead-refresh-token.test.js:360
// js: dead-refresh-token.test.js:373
#[tokio::test(flavor = "local")]
async fn invalid_grant_kills_the_token_and_it_is_sent_once() {
    let _home = TempHome::new();
    let nested =
        json!({"type": "error", "error": {"type": "invalid_grant", "message": "Refresh token not found or invalid"}});
    let flat = json!({"error": "invalid_grant", "error_description": "Refresh token not found or invalid"});
    for code in [400, 401, 403] {
        for (body, codex) in [(&nested, false), (&flat, false), (&json!({"error": "invalid_grant"}), true)] {
            let answered = refresh_against(code, &body.to_string(), "application/json", codex).await;
            let a = answered.account.borrow();
            assert_eq!((a.status, answered.errors, answered.calls), (AccountStatus::Error, 1, 1), "{code} {body}");
            assert_eq!(a.dead_refresh_token.as_deref(), Some("rt-a"));
            let reason = a.error_reason.as_ref().unwrap();
            assert_eq!(reason.code, "refresh_rejected");
            if !codex {
                let why = "invalid_grant: Refresh token not found or invalid";
                assert_eq!(reason.detail, format!("upstream rejected its refresh token ({code} {why})"));
            }
        }
    }
}

/// An expiring account whose tokens in `paged` are answered by a page in front of the endpoint, once `gate` opens; any
/// other token is renewed.
fn kept_for(paged: &'static [&'static str], gate: Option<Gate>) -> (Endpoint, Rc<AccountManager>) {
    let endpoint = Endpoint::new(move |token| {
        let gate = gate.clone();
        async move {
            if let Some(gate) = gate {
                gate.opened().await;
            }
            if paged.contains(&token.as_str()) {
                let mut err = Error::new("Token refresh failed (403): <html>").with_status(403);
                err.extra.insert("grantRefused".into(), json!(false));
                return Err(err);
            }
            Ok(pair(&format!("at-{token}"), &format!("{token}-next"), now_ms() + HOUR))
        }
    });
    let m = endpoint.account(json!({"refreshToken": "rt-a"}));
    (endpoint, m)
}

// js: dead-refresh-token.test.js:421
#[tokio::test(flavor = "local")]
async fn a_kept_403_holds_its_token_and_a_new_one_goes_out_at_once() {
    for by_import in [false, true] {
        for force in [false, true] {
            let (endpoint, m) = kept_for(&["rt-a"], None);
            m.ensure_token_fresh(0, false).await;
            m.ensure_token_fresh(0, false).await;
            m.ensure_token_fresh(0, true).await;
            assert_eq!(*endpoint.sent.borrow(), ["rt-a"]);
            let new = pair("at-new", "rt-new", if force { now_ms() + HOUR } else { now_ms() - 1000.0 });
            if by_import {
                first(&m).update(|a| {
                    a.credential = "at-new".into();
                    a.refresh_token = new.refresh_token.clone();
                    a.expires_at = new.expires_at;
                });
            } else {
                m.update_account_tokens(0, &new);
            }
            m.ensure_token_fresh(0, force).await;
            assert_eq!(*endpoint.sent.borrow(), ["rt-a", "rt-new"]);
            assert_eq!(first(&m).borrow().credential, "at-rt-new");
        }
    }
}

// js: dead-refresh-token.test.js:447
// js: dead-refresh-token.test.js:468
#[tokio::test(flavor = "local")]
async fn a_kept_token_is_held_though_the_account_moved_on() {
    for comes_back in [false, true] {
        let gate = Gate::new();
        let (endpoint, m) = kept_for(&["rt-a"], Some(gate.clone()));
        let in_flight = m.ensure_token_fresh(0, false);
        let expires_at = if comes_back { now_ms() + HOUR } else { now_ms() - 1000.0 };
        m.update_account_tokens(0, &pair("at-new", "rt-new", expires_at));
        gate.open();
        in_flight.await;
        if comes_back {
            m.update_account_tokens(0, &pair("at-old-again", "rt-a", now_ms() - 1000.0));
            m.ensure_token_fresh(0, false).await;
            m.ensure_token_fresh(0, true).await;
            assert_eq!(*endpoint.sent.borrow(), ["rt-a"]);
        } else {
            m.ensure_token_fresh(0, false).await;
            assert_eq!(*endpoint.sent.borrow(), ["rt-a", "rt-new"]);
            assert_eq!(first(&m).borrow().credential, "at-rt-new");
        }
    }
}

// js: dead-refresh-token.test.js:487
// js: dead-refresh-token.test.js:501
#[tokio::test(flavor = "local")]
async fn neither_a_new_access_token_nor_force_lifts_the_hold() {
    let (endpoint, m) = kept_for(&["rt-a"], None);
    m.ensure_token_fresh(0, false).await;
    m.update_account_tokens(0, &pair("at-reimported", "rt-a", now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    m.ensure_token_fresh(0, true).await;
    assert_eq!(*endpoint.sent.borrow(), ["rt-a"]);

    let (endpoint, m) = kept_for(&["rt-a"], None);
    first(&m).update(|a| a.expires_at = Some(now_ms() + HOUR));
    m.ensure_token_fresh(0, true).await;
    m.ensure_token_fresh(0, true).await;
    first(&m).update(|a| a.expires_at = Some(now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(*endpoint.sent.borrow(), ["rt-a"]);
}

// js: dead-refresh-token.test.js:517
// js: dead-refresh-token.test.js:532
#[tokio::test(flavor = "local")]
async fn a_hold_ends_with_a_renewal_and_each_kept_token_gets_its_own() {
    let (endpoint, m) = kept_for(&["rt-a"], None);
    m.ensure_token_fresh(0, false).await;
    m.update_account_tokens(0, &pair("at-new", "rt-new", now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(first(&m).borrow().credential, "at-rt-new");
    m.update_account_tokens(0, &pair("at-third", "rt-third", now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(*endpoint.sent.borrow(), ["rt-a", "rt-new", "rt-third"]);

    let (endpoint, m) = kept_for(&["rt-a", "rt-new"], None);
    m.ensure_token_fresh(0, false).await;
    m.update_account_tokens(0, &pair("at-new", "rt-new", now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    m.ensure_token_fresh(0, false).await;
    m.ensure_token_fresh(0, true).await;
    assert_eq!((endpoint.sent.borrow().len(), status(&m)), (2, AccountStatus::Active));
}

// js: dead-refresh-token.test.js:547
#[tokio::test(flavor = "local")]
async fn a_kept_token_goes_out_again_after_thirty_seconds() {
    let clock = clock::freeze(date::parse("2026-11-15T00:00:00Z"));
    let (endpoint, m) = kept_for(&["rt-a"], None);
    m.ensure_token_fresh(0, false).await;
    clock.advance(29_999.0);
    m.ensure_token_fresh(0, false).await;
    m.ensure_token_fresh(0, true).await;
    assert_eq!(endpoint.calls(), 1);
    clock.advance(1.0);
    for force in [false, false, true] {
        m.ensure_token_fresh(0, force).await;
        assert_eq!(endpoint.calls(), 2);
    }
}

// js: refresh-429.test.js:68
// js: refresh-429.test.js:81
#[tokio::test(flavor = "local")]
async fn a_429_holds_every_refresh() {
    for retry_after in [Some(120_000.0), None] {
        let endpoint = Endpoint::failing(move || rate_limited(retry_after));
        let m = endpoint.account(json!({}));
        m.ensure_token_fresh(0, false).await;
        m.ensure_token_fresh(0, true).await;
        m.ensure_token_fresh(0, true).await;
        for _ in 0..10 {
            m.ensure_token_fresh(0, false).await;
        }
        assert_eq!((endpoint.calls(), status(&m)), (1, AccountStatus::Active));
        assert_eq!(first(&m).borrow().credential, "at-old");
    }
}

// js: refresh-429.test.js:90
// js: refresh-429.test.js:169
#[tokio::test(flavor = "local")]
async fn the_hold_of_a_429_ends_and_can_be_armed_again() {
    let clock = clock::freeze(date::parse("2026-11-15T00:00:00Z"));
    let fail = Rc::new(Cell::new(true));
    let failing = fail.clone();
    let endpoint = Endpoint::new(move |_| {
        let fail = failing.get();
        async move { if fail { Err(rate_limited(Some(50.0))) } else { Ok(pair("at-new", "rt-new", now_ms() + HOUR)) } }
    });
    let m = endpoint.account(json!({}));
    m.ensure_token_fresh(0, false).await;
    clock.advance(80.0);
    fail.set(false);
    m.ensure_token_fresh(0, false).await;
    assert_eq!((endpoint.calls(), first(&m).borrow().credential.as_str()), (2, "at-new"));

    let endpoint = Endpoint::failing(|| rate_limited(None));
    let m = endpoint.account(json!({}));
    m.ensure_token_fresh(0, false).await;
    clock.advance(30_000.0);
    for force in [false, false, true] {
        m.ensure_token_fresh(0, force).await;
    }
    assert_eq!(endpoint.calls(), 2);
}

// js: refresh-429.test.js:119
// js: refresh-429.test.js:135
#[tokio::test(flavor = "local")]
async fn an_absurd_retry_after_holds_for_an_hour() {
    let _home = TempHome::new();
    for header in ["99999999999", "Fri, 31 Dec 9999 23:59:59 GMT", "9999999999999"] {
        let server = FakeUpstream::start(move |_| Reply::full(429, &[("retry-after", header)], "{}")).await;
        let url = server.url();
        let refresh = real(move |token, options: RefreshOptions| {
            let options = RefreshOptions { endpoint: Some(url.clone()), ..options };
            async move { refresh_access_token(&token, options).await }
        });
        let entry = oauth("a", json!({"expiresAt": now_ms() - 1000.0}));
        let m = manager_with(
            json!([entry]),
            json!(0.98),
            ManagerOptions { refresh_fn: Some(refresh), ..Default::default() },
        );
        m.ensure_token_fresh(0, false).await;
        let held = first(&m).borrow().refresh_held_until.unwrap() - now_ms();
        assert!(held > 0.0 && held <= HOUR, "{header}: {held}");
        m.ensure_token_fresh(0, true).await;
        assert_eq!(server.requests().len(), 1);
    }
}

// js: refresh-429.test.js:151
#[tokio::test(flavor = "local")]
async fn a_429_after_a_kept_refusal_holds_every_token() {
    let endpoint = Endpoint::new(async |token| {
        if token == "rt-a" {
            let mut err = Error::new("Token refresh failed (403)").with_status(403);
            err.extra.insert("grantRefused".into(), json!(false));
            return Err(err);
        }
        Err(rate_limited(None))
    });
    let m = endpoint.account(json!({"refreshToken": "rt-a"}));
    m.ensure_token_fresh(0, false).await;
    m.update_account_tokens(0, &pair("at-new", "rt-new", now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(*endpoint.sent.borrow(), ["rt-a", "rt-new"]);
    m.ensure_token_fresh(0, true).await;
    m.update_account_tokens(0, &pair("at-newer", "rt-newer", now_ms() - 1000.0));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(endpoint.calls(), 2);
}

// js: server-401.test.js:201
// js: server-401.test.js:224
#[tokio::test(flavor = "local")]
async fn a_forced_refresh_waits_a_while_after_the_last_one() {
    let clock = clock::freeze(date::parse("2026-11-15T00:00:00Z"));
    let endpoint = Endpoint::new(async |_| Ok(pair("at-new", "r", now_ms() + HOUR)));
    let options = ManagerOptions { refresh_fn: Some(endpoint.refresh.clone()), ..Default::default() };
    let m = manager_with(json!([oauth("a", json!({}))]), json!(0.98), options);
    for _ in 0..3 {
        m.ensure_token_fresh(0, true).await;
    }
    assert_eq!((endpoint.calls(), first(&m).borrow().credential.as_str()), (1, "at-new"));
    clock.advance(9_999.0);
    m.ensure_token_fresh(0, true).await;
    assert_eq!(endpoint.calls(), 1);
    clock.advance(1.0);
    m.ensure_token_fresh(0, true).await;
    assert_eq!(endpoint.calls(), 2);
}

// js: routing-failover.test.js:341
#[tokio::test(flavor = "local")]
async fn a_dead_proxy_is_not_a_dead_credential() {
    let m = Endpoint::failing(|| Error::coded(ROUTING_FAILED, "account routing proxy: connect ECONNREFUSED"))
        .account(json!({"routing": "socks5://127.0.0.1:1"}));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(status(&m), AccountStatus::Active);
    assert_eq!(m.unavailable_reason(&first(&m), None, None), Some("routing"));
}

#[tokio::test(flavor = "local")]
async fn overlapping_calls_share_a_grant_that_outlives_them() {
    let (endpoint, gate) = held(|| Ok(pair("at-new", "rt-new", now_ms() + HOUR)));
    let m = endpoint.account(json!({}));
    drop(m.ensure_token_fresh(0, false));
    let joined = m.ensure_token_fresh(0, true);
    assert_eq!((m.pending_refreshes().len(), m.refreshing_accounts()), (1, vec![first(&m)]));
    gate.open();
    within("the grant", joined).await;
    assert_eq!((endpoint.calls(), first(&m).borrow().credential.as_str()), (1, "at-new"));
    assert!(m.pending_refreshes().is_empty());
}

#[tokio::test(flavor = "local")]
async fn a_coordinator_may_answer_itself_or_change_nothing() {
    let endpoint = Endpoint::failing(hang_up);
    let m = endpoint.account(json!({}));
    m.set_refresh_coordinator(Rc::new(|_, _, _| Box::pin(async { Ok(None) })));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(first(&m).borrow().credential, "at-old");
    m.set_refresh_coordinator(Rc::new(|_, _, _| Box::pin(async { Ok(Some(pair("at-store", "rt-store", 4e12))) })));
    m.ensure_token_fresh(0, false).await;
    assert_eq!((first(&m).borrow().credential.as_str(), first(&m).borrow().minted), ("at-store", false));
    assert_eq!(endpoint.calls(), 0);
}

// js: refresh-token-expiry.test.js:159
// js: refresh-token-expiry.test.js:188
#[tokio::test(flavor = "local")]
async fn the_date_of_a_refresh_token_follows_its_family() {
    let day = |n: f64| now_ms() + n * DAY;
    let stated: Rc<Cell<Option<f64>>> = Rc::default();
    let answer = stated.clone();
    let count = Cell::new(0);
    let endpoint = Endpoint::new(move |_| {
        count.set(count.get() + 1);
        let tokens = Tokens {
            refresh_token_expires_at: answer.get(),
            ..pair("at", &format!("rt-{}", count.get()), now_ms() - 1000.0)
        };
        std::future::ready(Ok(tokens))
    });
    let held = day(10.0);
    let m = endpoint.account(json!({"refreshTokenExpiresAt": held}));
    // What is saved is what the listener gets: the date kept, not the one stated.
    let handed: Rc<RefCell<Vec<Option<f64>>>> = Rc::default();
    let sink = handed.clone();
    m.on_token_refresh.set(Rc::new(move |_, tokens, _| sink.borrow_mut().push(tokens.refresh_token_expires_at)));
    let expiry = || first(&m).borrow().refresh_token_expires_at;
    stated.set(Some(day(30.0)));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(expiry(), Some(held), "never pushed out");
    let earlier = day(5.0);
    stated.set(Some(earlier));
    m.ensure_token_fresh(0, false).await;
    assert_eq!(expiry(), Some(earlier));
    stated.set(None);
    m.ensure_token_fresh(0, false).await;
    assert_eq!(expiry(), Some(earlier));
    assert_eq!(*handed.borrow(), [Some(held), Some(earlier), Some(earlier)]);

    for own in [Some(day(20.0)), None] {
        m.set_refresh_coordinator(Rc::new(move |_, _, _| {
            let tokens = Tokens { refresh_token_expires_at: own, ..pair("at-s", "rt-store", now_ms() - 1000.0) };
            Box::pin(async move { Ok(Some(tokens)) })
        }));
        m.update_account_tokens(
            0,
            &Tokens { refresh_token_expires_at: Some(earlier), ..pair("at", "rt-x", now_ms() - 1000.0) },
        );
        m.ensure_token_fresh(0, false).await;
        assert_eq!(expiry(), own);
        assert_eq!(handed.borrow().last(), Some(&own));
    }
}

// js: refresh-token-expiry.test.js:205
#[test]
fn a_sign_in_brings_its_own_date_or_none() {
    let at = now_ms() + 10.0 * DAY;
    let m = manager(json!([oauth("a", json!({"refreshTokenExpiresAt": at}))]));
    let heard: Rc<RefCell<Vec<Option<f64>>>> = Rc::default();
    let sink = heard.clone();
    m.on_token_refresh.set(Rc::new(move |_, tokens, _| sink.borrow_mut().push(tokens.refresh_token_expires_at)));
    let next = now_ms() + 30.0 * DAY;
    m.update_account_tokens(0, &Tokens { refresh_token_expires_at: Some(next), ..pair("at-2", "rt-2", 4e12) });
    m.update_account_tokens(0, &pair("at-3", "rt-3", 4e12));
    assert_eq!(*heard.borrow(), [Some(next), None]);
    assert_eq!(first(&m).borrow().refresh_token_expires_at, None);
}

// js: long-lived-account.test.js:27
// js: long-lived-account.test.js:35
// js: long-lived-account.test.js:41
#[test]
fn a_long_lived_account_holds_no_refresh_token() {
    let m = manager(json!([
        oauth("year", json!({"longLived": true, "refreshToken": "rt", "refreshTokenExpiresAt": now_ms() + DAY})),
        oauth("file", json!({"longLived": true, "importFrom": "~/.claude/.credentials.json"})),
    ]));
    let (year, file) = (m.account(0).unwrap(), m.account(1).unwrap());
    assert_eq!((year.borrow().long_lived, &year.borrow().refresh_token), (true, &None));
    assert_eq!(year.borrow().refresh_token_expires_at, None);
    assert_eq!((file.borrow().long_lived, file.borrow().refresh_token.as_deref()), (false, Some("r")));
    let tokens = Tokens { refresh_token_expires_at: Some(now_ms() + DAY), ..pair("at-2", "rt-2", 4e12) };
    m.update_account_tokens(0, &tokens);
    let a = year.borrow();
    assert_eq!((a.credential.as_str(), &a.refresh_token, a.refresh_token_expires_at), ("at-2", &None, None));
}

// js: account-routing-manager.test.js:86
#[tokio::test(flavor = "local")]
async fn a_refresh_goes_by_the_accounts_own_proxy() {
    type Call = (String, Option<String>);
    let seen: Rc<RefCell<Vec<Call>>> = Rc::default();
    let sink = seen.clone();
    let refresh: RefreshFn = Rc::new(move |token, options| {
        sink.borrow_mut().push((token, options.routing.map(|r| routing_to_url(&r))));
        Box::pin(async { Ok(pair("at", "rt", 4e12)) })
    });
    let entries = json!([
        oauth("a", json!({"expiresAt": 1000, "refreshToken": "r-a", "routing": "socks5://proxy.test:1080"})),
        oauth("b", json!({"expiresAt": 1000, "refreshToken": "r-b"})),
    ]);
    let m = manager_with(entries, json!(0.98), ManagerOptions { refresh_fn: Some(refresh), ..Default::default() });
    m.ensure_token_fresh(0, false).await;
    m.ensure_token_fresh(1, false).await;
    assert_eq!(*seen.borrow(), [("r-a".into(), Some("socks5://proxy.test:1080".to_string())), ("r-b".into(), None)]);
}

/// Two accounts, the second due for renewal by a grant the test holds.
fn pool_with_a_held_grant(outcome: impl Fn() -> Result<Tokens> + 'static, extra: Value) -> (Rc<AccountManager>, Gate) {
    let (endpoint, gate) = held(outcome);
    let mut second = oauth("second", json!({"expiresAt": 1000, "refreshToken": "rt-2"}));
    for (key, value) in extra.as_object().unwrap() {
        second[key] = value.clone();
    }
    let options = ManagerOptions { refresh_fn: Some(endpoint.refresh), ..Default::default() };
    (manager_with(json!([oauth("first", json!({})), second]), json!(0.98), options), gate)
}

// js: sync-removed-in-flight.test.js:59
// js: sync-removed-in-flight.test.js:73
// js: sync-removed-in-flight.test.js:86
#[tokio::test(flavor = "local")]
async fn a_refresh_lands_on_its_account_wherever_that_is_now() {
    for removed in [0, 1] {
        let (m, gate) = pool_with_a_held_grant(|| Ok(pair("at-new", "rt-new", 4e12)), json!({}));
        let heard: Rc<RefCell<Vec<i64>>> = Rc::default();
        let sink = heard.clone();
        m.on_token_refresh.set(Rc::new(move |i, _, _| sink.borrow_mut().push(i)));
        let account = m.account(1).unwrap();
        let in_flight = m.ensure_token_fresh(1, false);
        m.remove_account(removed);
        gate.open();
        in_flight.await;
        if removed == 0 {
            assert_eq!((heard.borrow().as_slice(), account.index()), ([0].as_slice(), 0));
            assert_eq!(account.borrow().credential, "at-new");
        } else {
            assert!(heard.borrow().is_empty());
            assert_eq!((account.index(), account.borrow().credential.as_str()), (-1, "t-second"));
            m.mark_credential_rejected(account.index(), "late");
            assert_eq!(first(&m).borrow().status, AccountStatus::Active, "-1 names nobody");
        }
    }
}

// js: sync-removed-in-flight.test.js:106
#[tokio::test(flavor = "local")]
async fn a_proxy_failure_holds_the_right_account_after_a_removal() {
    let failed = || Err(Error::coded(ROUTING_FAILED, "routing proxy down"));
    let (m, gate) = pool_with_a_held_grant(failed, json!({"routing": "http://127.0.0.1:9"}));
    m.add_account(&oauth("third", json!({"routing": "http://127.0.0.1:9"})));
    let in_flight = m.ensure_token_fresh(1, false);
    m.remove_account(0);
    gate.open();
    in_flight.await;
    assert!(m.is_routing_down(0, now_ms()) && !m.is_routing_down(1, now_ms()));
}

// js: account-disable.test.js:29
// js: account-disable.test.js:39
// js: account-disable.test.js:22
#[test]
fn enabling_brings_an_account_back_and_clears_an_error() {
    let m = manager(json!([oauth("a", json!({}))]));
    let a = first(&m);
    m.set_disabled(0, true);
    assert!(!m.is_available(&a, None, None));
    m.set_disabled(0, false);
    assert!(m.is_available(&a, None, None));
    a.update(|a| {
        a.status = AccountStatus::Error;
        a.rate_limited_until = Some(now_ms() + 1e6);
    });
    m.set_disabled(0, true);
    assert_eq!(status(&m), AccountStatus::Error, "disabling is no recovery");
    m.set_disabled(0, false);
    assert_eq!((status(&m), a.borrow().rate_limited_until), (AccountStatus::Active, None));
}

// js: stale-hold-after-signin.test.js:30
// js: stale-hold-after-signin.test.js:40
#[test]
fn a_sign_in_clears_the_hold_an_error_replaced_and_no_other() {
    for in_error in [true, false] {
        let m = manager(json!([oauth("a", json!({}))]));
        m.mark_rate_limited(0, 60.0);
        let until = first(&m).borrow().rate_limited_until;
        assert!(until.is_some());
        if in_error {
            m.mark_credential_rejected(0, "401");
            assert_eq!(status(&m), AccountStatus::Error);
        }
        m.update_account_tokens(0, &pair("t2", "r2", now_ms() + DAY));
        let a = first(&m);
        let after = (a.borrow().status, a.borrow().rate_limited_until);
        let expected = if in_error { (AccountStatus::Active, None) } else { (AccountStatus::Throttled, until) };
        assert_eq!(after, expected);
    }
}

#[tokio::test(flavor = "local")]
async fn an_expiry_that_is_no_time_counts_as_reached() {
    for (written, refreshed) in [
        (json!("soon"), true),
        (json!("1000"), true),
        (json!(crate::js::to_string(now_ms() + HOUR)), false),
        // Seconds.
        (json!((now_ms() + HOUR) / 1000.0), false),
        (json!(null), false),
        (json!(0), false),
    ] {
        let endpoint = Endpoint::new(async |_| Ok(pair("at", "rt", 4e12)));
        let m = endpoint.account(json!({"expiresAt": written}));
        m.ensure_token_fresh(0, false).await;
        assert_eq!(endpoint.calls(), usize::from(refreshed), "{written}");
    }
}
