//! What the client is told when a credential fails: the cause, and a new sign-in only where it helps.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_manager::{Refresh, RefreshCoordinator};
use crate::oauth::{RefreshOptions, refresh_access_token};
use crate::provider::CODEX_UPSTREAM;

/// What a renewal comes to, given the account.
type Renewal = Rc<dyn Fn(AccountRef) -> futures_util::future::LocalBoxFuture<'static, Result<Tokens, Error>>>;

fn coordinator(renew: Renewal) -> RefreshCoordinator {
    Rc::new(move |account: AccountRef, _refresh: Refresh, _forced| {
        let renewing = renew(account);
        Box::pin(async move { renewing.await.map(Some) })
    })
}

fn failing(error: fn() -> Error) -> Renewal {
    Rc::new(move |_| Box::pin(std::future::ready(Err(error()))))
}

const NOT_OWNER: &str = "the callback.net lock could not be taken (this install may not renew this account right now)";

fn stood_down() -> Error {
    Error::coded("CALLBACK_LOCK_UNAVAILABLE", format!("not renewed without the callback.net lock: {NOT_OWNER}"))
}

/// A token endpoint with this one answer, and renewals that go to it with the account's refresh token.
async fn endpoint(status: u16, body: &str, content_type: &'static str) -> (FakeUpstream, Renewal) {
    let body = body.to_string();
    let server =
        FakeUpstream::start(move |_| Reply::full(status, &[("content-type", content_type)], body.clone())).await;
    let url = format!("{}/token", server.url());
    let renew: Renewal = Rc::new(move |account| {
        let (url, token) = (url.clone(), account.borrow().refresh_token.clone().unwrap());
        Box::pin(async move {
            let options = RefreshOptions { endpoint: Some(url), ..RefreshOptions::default() };
            refresh_access_token(&token, options).await
        })
    });
    (server, renew)
}

fn entry(name: &str, access: &str, hours: f64) -> Value {
    oauth(
        name,
        json!({"accessToken": access, "refreshToken": format!("rt-{name}"), "expiresAt": now_ms() + hours * HOUR}),
    )
}

fn expired() -> Value {
    entry("a", "dead-a", -1.0)
}

fn unauthorized() -> Reply {
    Reply::json(401, &json!({"type": "error", "error": {"type": "authentication_error"}}))
}

struct Fleet {
    pool: Rc<AccountManager>,
    proxy: Proxy,
    _upstream: FakeUpstream,
}

impl Fleet {
    async fn start(accounts: Value, renew: Renewal, reply: impl Fn(&str) -> Reply + 'static) -> Self {
        let upstream = FakeUpstream::start(move |req| reply(&token(req))).await;
        let options = ManagerOptions { refresh_coordinator: Some(coordinator(renew)), ..ManagerOptions::default() };
        let pool = pool_with(accounts, options);
        for account in pool.list() {
            account.update(|a| a.probing = false);
        }
        pool.select_active_account();
        let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": null})).await;
        Self { pool, proxy, _upstream: upstream }
    }

    async fn message(&self) -> (u16, String) {
        self.proxy.outcome().await
    }
}

#[track_caller]
fn says(message: &str, parts: &[&str], not: &[&str]) {
    let mut rest = message;
    for part in parts {
        rest = rest.split_once(part).unwrap_or_else(|| panic!("no {part:?} in its place in: {message}")).1;
    }
    for part in not {
        assert!(!message.contains(part), "{part:?} in: {message}");
    }
}

// js: client-error-cause.test.js:43
// js: client-error-cause.test.js:55
#[tokio::test(flavor = "local")]
async fn a_renewal_that_was_not_made_says_why_and_not_to_sign_in() {
    let fleet = Fleet::start(json!([expired()]), failing(stood_down), |_| unauthorized()).await;
    let (_, message) = fleet.message().await;
    says(
        &message,
        &["could not be renewed", "this install may not renew this account right now"],
        &["teamrouter login", "(403)"],
    );
    let limited =
        || Error::new("Token refresh failed (429): {\"error\":{\"type\":\"rate_limit_error\"}}").with_status(429);
    let fleet = Fleet::start(json!([expired()]), failing(limited), |_| unauthorized()).await;
    let (_, message) = fleet.message().await;
    says(&message, &["could not be renewed", "429"], &["teamrouter login", "(403)"]);
}

// js: client-error-cause.test.js:66
#[tokio::test(flavor = "local")]
async fn a_refused_credential_keeps_the_advice() {
    let forbidden = |_: &str| Reply::json(403, &json!({"type": "error", "error": {"type": "authentication_error"}}));
    let fleet = Fleet::start(json!([entry("a", "live-a", 8.0)]), failing(stood_down), forbidden).await;
    let (_, message) = fleet.message().await;
    says(&message, &["refused the credential for account \"a\" (403)", "teamrouter login"], &[]);
}

const PAGES: [(u16, &str, &str); 2] =
    [(403, "<html><body>Access denied</body></html>", "text/html"), (401, "", "text/plain")];

// js: client-error-cause.test.js:88
// js: client-error-cause.test.js:101
#[tokio::test(flavor = "local")]
async fn a_page_in_front_of_the_token_endpoint_is_no_refusal_of_the_token() {
    for (status, body, content_type) in PAGES {
        let (_endpoint, renew) = endpoint(status, body, content_type).await;
        let shown = format!("({status})");
        let fleet = Fleet::start(json!([expired()]), renew.clone(), |_| unauthorized()).await;
        let (_, message) = fleet.message().await;
        says(&message, &["could not be renewed", &shown, "Retry shortly"], &["teamrouter login"]);
        assert_eq!(status_of(&fleet.pool, 0), AccountStatus::Active);

        let fleet = Fleet::start(json!([entry("a", "live-a", 8.0)]), renew, |_| unauthorized()).await;
        let (_, message) = fleet.message().await;
        says(&message, &["token of \"a\" could not be renewed", &shown], &["teamrouter login"]);
    }
}

/// Account `b` is refused once, renewed, and then overloaded; the renewal of `a` is the last attempt of the request.
async fn on_the_last_retry(answer: Value) -> (Fleet, String) {
    let (_endpoint, renew) = endpoint(400, &crate::js::stringify(&answer), "application/json").await;
    let both: Renewal = Rc::new(move |account| {
        if account.name() == "b" { Box::pin(std::future::ready(Ok(tokens("new-b", "rt-b2")))) } else { renew(account) }
    });
    let accounts = json!([entry("b", "old-b", 8.0), expired()]);
    let fleet = Fleet::start(accounts, both, |token| {
        if token == "old-b" {
            unauthorized()
        } else {
            Reply::json(529, &json!({"type": "error", "error": {"type": "overloaded_error"}}))
        }
    })
    .await;
    let (_, message) = fleet.message().await;
    (fleet, message)
}

// js: client-error-cause.test.js:118
#[tokio::test(flavor = "local")]
async fn a_refresh_token_that_is_refused_wants_a_sign_in() {
    let answer = json!({"error": "invalid_grant", "error_description": "Refresh token not found or invalid"});
    let (fleet, message) = on_the_last_retry(answer).await;
    assert_eq!(account(&fleet.pool, 1).borrow().dead_refresh_token.as_deref(), Some("rt-a"));
    says(
        &message,
        &["token of \"a\" has expired and could not be renewed", "invalid_grant", "Re-add it with: teamrouter login"],
        &[],
    );
}

// js: client-error-cause.test.js:150
#[tokio::test(flavor = "local")]
async fn an_account_on_hold_does_not() {
    let answer = json!({"error": "invalid_grant", "error_description": "account_on_hold",
        "error_uri": "https://claude.ai/restricted"});
    let (fleet, message) = on_the_last_retry(answer).await;
    let code = account(&fleet.pool, 1).with(|a| a.error_reason.as_ref().map(|r| r.code.clone()));
    assert_eq!(code.as_deref(), Some("account_on_hold"));
    says(&message, &["token of \"a\" has expired and could not be renewed", "account_on_hold"], &["teamrouter login"]);
}

fn codex(name: &str, access: &str, hours: f64) -> Value {
    merged(entry(name, access, hours), json!({"provider": "codex", "accountId": format!("acct-{name}")}))
}

fn codex_refused() -> Error {
    Error::new("Codex token refresh failed (401): {}").with_status(401)
}

/// A proxy whose Codex accounts, without an upstream of their own, go to `upstream`.
async fn codex_fleet(
    accounts: Value,
    refresh: impl Fn(&str) -> Result<Tokens, Error> + 'static,
    upstream: &FakeUpstream,
) -> (Rc<AccountManager>, Proxy) {
    CODEX_UPSTREAM.set(Some(upstream.url().leak()));
    let options = ManagerOptions { codex_refresh_fn: refreshing(refresh), ..ManagerOptions::default() };
    let pool = pool_with(accounts, options);
    for account in pool.list() {
        account.update(|a| a.probing = false);
    }
    pool.select_active_account();
    let proxy = Proxy::start(&pool, "", json!({"proxy": null})).await;
    (pool, proxy)
}

async fn ask_codex(proxy: &Proxy) -> String {
    let body = json!({"model": "gpt-6-luna", "input": []});
    let response = proxy.post("/backend-api/codex/responses", &[], &body).await;
    response.json()["error"]["message"].as_str().unwrap_or("").to_string()
}

// js: client-error-cause.test.js:185
#[tokio::test(flavor = "local")]
async fn a_codex_account_is_signed_in_to_as_one() {
    let upstream = FakeUpstream::start(|req| {
        let (status, message) = if token(req) == "old-b" { (401, "unauthorized") } else { (529, "overloaded") };
        Reply::json(status, &json!({"error": {"message": message}}))
    })
    .await;
    let refresh = |token: &str| if token == "rt-b" { Ok(tokens("new-b", "rt-b2")) } else { Err(codex_refused()) };
    let accounts = json!([codex("b", "old-b", 8.0), codex("a", "dead-a", -1.0)]);
    let (pool, proxy) = codex_fleet(accounts, refresh, &upstream).await;
    let message = ask_codex(&proxy).await;
    assert_eq!(account(&pool, 1).borrow().dead_refresh_token.as_deref(), Some("rt-a"));
    let parts = ["token of \"a\" has expired and could not be renewed", "Re-add it with: teamrouter login --codex"];
    says(&message, &parts, &[]);
}

// js: client-error-cause.test.js:222
#[tokio::test(flavor = "local")]
async fn also_when_its_renewal_was_refused_while_the_request_was_out() {
    let answered = Gate::new();
    let gate = answered.clone();
    let upstream = FakeUpstream::start(move |_| {
        let body = "{\"error\":{\"message\":\"forbidden\"}}";
        Reply::raw("").wait(&gate).then_raw(format!(
            "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        ))
    })
    .await;
    let (pool, proxy) = codex_fleet(json!([codex("a", "live-a", 8.0)]), |_| Err(codex_refused()), &upstream).await;
    let renewal = async {
        upstream.received(1).await;
        pool.ensure_token_fresh(0, true).await;
        assert_eq!(account(&pool, 0).borrow().dead_refresh_token.as_deref(), Some("rt-a"));
        answered.open();
    };
    let (message, ()) = tokio::join!(ask_codex(&proxy), renewal);
    let parts = ["token of \"a\" could not be renewed", "Re-add it with: teamrouter login --codex"];
    says(&message, &parts, &[]);
}

/// A renewal that does something first with the pool it belongs to.
fn after(act: fn(&AccountManager, &AccountRef), renew: Renewal) -> (Renewal, Rc<RefCell<Option<Rc<AccountManager>>>>) {
    let late: Rc<RefCell<Option<Rc<AccountManager>>>> = Rc::default();
    let manager = late.clone();
    let renewal: Renewal = Rc::new(move |account| {
        let sent = renew(account.clone());
        act(manager.borrow().as_ref().unwrap(), &account);
        sent
    });
    (renewal, late)
}

// js: client-error-cause.test.js:261
#[tokio::test(flavor = "local")]
async fn a_refusal_of_a_token_the_account_no_longer_holds_wants_no_sign_in() {
    let (_endpoint, refusing) = endpoint(400, r#"{"error":"invalid_grant"}"#, "application/json").await;
    let newer = |pool: &AccountManager, _: &AccountRef| {
        let tokens = Tokens { expires_at: Some(now_ms() - HOUR), ..tokens("dead-a2", "rt-a2") };
        pool.update_account_tokens(0, &tokens);
    };
    let (renew, late) = after(newer, refusing);
    let fleet = Fleet::start(json!([expired()]), renew, |_| unauthorized()).await;
    late.replace(Some(fleet.pool.clone()));
    let (_, message) = fleet.message().await;
    let account = account(&fleet.pool, 0);
    assert_eq!(account.borrow().dead_refresh_token.as_deref(), Some("rt-a"));
    assert_eq!(account.borrow().refresh_token.as_deref(), Some("rt-a2"));
    says(&message, &["could not be renewed"], &["teamrouter login"]);
}

// js: client-error-cause.test.js:284
#[tokio::test(flavor = "local")]
async fn an_account_removed_meanwhile_is_still_named() {
    let (status, body, content_type) = PAGES[0];
    let (_endpoint, page) = endpoint(status, body, content_type).await;
    let removing = |pool: &AccountManager, account: &AccountRef| {
        if account.name() == "b" {
            remove(pool, "a");
        }
    };
    let (renew, late) = after(removing, page);
    let accounts = json!([expired(), entry("b", "dead-b", -1.0)]);
    let fleet = Fleet::start(accounts, renew, |_| Reply::json(200, &json!({}))).await;
    late.replace(Some(fleet.pool.clone()));
    let (status, message) = fleet.message().await;
    assert_eq!(fleet.pool.list().iter().map(AccountRef::name).collect::<Vec<_>>(), ["b"]);
    assert_eq!(status, 503, "{message}");
    let parts = ["token of \"a\", \"b\" has expired and could not be renewed", "Retry shortly"];
    says(&message, &parts, &["teamrouter login"]);
}

// js: client-error-cause.test.js:315
// js: client-error-cause.test.js:340
#[tokio::test(flavor = "local")]
async fn a_disabled_account_beside_it_changes_nothing() {
    for (first, second) in [
        (expired(), merged(entry("c", "t-c", 1.0), json!({"disabled": true}))),
        (merged(entry("a", "t-off", 1.0), json!({"disabled": true, "refreshToken": "rt-off"})), expired()),
    ] {
        let fleet = Fleet::start(json!([first, second]), failing(stood_down), |_| unauthorized()).await;
        let (status, message) = fleet.message().await;
        assert_eq!(status, 503, "{message}");
        says(&message, &["could not be renewed", "this install may not renew this account right now"], &[]);
    }
}

// js: client-error-cause.test.js:367
#[tokio::test(flavor = "local")]
async fn beside_a_spent_account_the_answer_is_about_quota() {
    let accounts = json!([expired(), entry("b", "t-b", 1.0)]);
    let fleet = Fleet::start(accounts, failing(stood_down), |_| unauthorized()).await;
    let spent = json!({"unified5h": 1, "unified5hReset": now_ms() + HOUR, "sessionWindowStated": true});
    set_quota(&account(&fleet.pool, 1), spent);
    fleet.pool.select_active_account();
    let (status, message) = fleet.message().await;
    assert_eq!(status, 429, "{message}");
    says(&message, &[], &["could not be renewed"]);
}

// js: client-error-cause.test.js:395
#[tokio::test(flavor = "local")]
async fn a_conversation_kept_on_a_cordoned_account_is_told_about_its_token() {
    let fleet =
        Fleet::start(json!([entry("solo", "t-solo", 1.0)]), failing(stood_down), |_| Reply::json(200, &json!({})))
            .await;
    let start = json!({"role": "user", "content": "start"});
    let turn = |messages: Value| json!({"model": "claude-sonnet-4-5", "messages": messages});
    assert_eq!(fleet.proxy.turn("kept", &turn(json!([start]))).await.status, 200);
    fleet.pool.set_cordoned(0, true);
    account(&fleet.pool, 0).update(|a| a.expires_at = Some(now_ms() - 1000.0));
    let next = json!([start, {"role": "assistant", "content": "ok"}, {"role": "user", "content": "next"}]);
    let response = fleet.proxy.turn("kept", &turn(next)).await;
    assert!(response.text().contains("could not be renewed"), "{}: {}", response.status, response.text());
}
