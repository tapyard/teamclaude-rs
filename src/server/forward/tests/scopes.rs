//! A token that lacks the scope of an endpoint: the account stays, and nothing but a read of Claude Code's own ever
//! goes out on the client's login instead (`relays.rs`).

use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::js::stringify;
use crate::server::errors::is_oauth_scope_401;

const CLIENT: (&str, &str) = ("authorization", "Bearer client-token");

pub fn scope_401() -> Value {
    json!({"type": "error", "error": {"type": "authentication_error", "reason": "oauth_scope_insufficient",
        "message": "OAuth token lacks a scope this endpoint accepts"}})
}

pub fn scope_403() -> Value {
    json!({"type": "error", "error": {"type": "permission_error",
        "message": "OAuth token does not meet scope requirement user:profile",
        "details": {"error_code": "oauth_scope_insufficient", "required_scopes": ["user:profile"], "match": "any"}}})
}

/// Two logins for inference only, which hold no refresh token.
pub fn inference_only() -> Rc<AccountManager> {
    let long_lived = |name: &str| json!({"name": name, "type": "oauth", "accessToken": format!("t-{name}")});
    pool(json!([long_lived("a"), long_lived("b")]))
}

/// Serves the client's own token and answers any other with this refusal.
pub async fn scoped(status: u16, refusal: Value) -> FakeUpstream {
    FakeUpstream::start(move |req| if token(req) == "client-token" { ok() } else { Reply::json(status, &refusal) })
        .await
}

// js: scope-401-keeps-account.test.js:86
#[test]
fn the_scope_401_is_read_from_its_reason_or_its_code() {
    let is = |body: Value| is_oauth_scope_401(stringify(&body).as_bytes());
    assert!(is(scope_401()));
    assert!(is(json!({"error": {"details": {"error_code": "oauth_scope_insufficient"}}})));
    assert!(!is(error("authentication_error", "Invalid bearer token")));
    assert!(!is_oauth_scope_401(b"not json"));
}

// js: scope-401-keeps-account.test.js:112
// js: scope-401-keeps-account.test.js:129
#[tokio::test(flavor = "local")]
async fn a_401_about_the_scope_of_a_completion_is_the_clients_and_costs_no_account() {
    let upstream = scoped(401, scope_401()).await;
    let pool = inference_only();
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let body = json!({"model": "x", "messages": []});
    for _ in 0..2 {
        let response = proxy.post("/v1/messages?beta=true", &[CLIENT], &body).await;
        assert_eq!((response.status, response.json()), (401, scope_401()));
    }
    assert_eq!(proxy.get("/api/scope-limited", &[]).await.status, 401, "without a login of the client's own");
    assert_eq!(seen(&upstream), ["t-a"; 3]);
    assert_eq!((status_of(&pool, 0), status_of(&pool, 1)), (AccountStatus::Active, AccountStatus::Active));
}

// js: scope-401-keeps-account.test.js:138
#[tokio::test(flavor = "local")]
async fn any_other_401_takes_the_account_out_and_quotes_upstream() {
    let printed = console::capture();
    let upstream = scoped(401, error("authentication_error", "Invalid bearer token")).await;
    let pool = pool(json!([{"name": "dead", "type": "oauth", "accessToken": "dead-token"}]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let response = proxy.post("/v1/messages?beta=true", &[CLIENT], &json!({"model": "x", "messages": []})).await;
    assert_ne!(response.status, 401, "Claude Code reads a 401 as its own login having died");
    assert_eq!(seen(&upstream), ["dead-token"]);
    assert_eq!(status_of(&pool, 0), AccountStatus::Error);
    let quoted = |line: &String| line.contains("401 on \"dead\"") && line.contains("upstream: Invalid bearer token");
    assert!(printed.lines().iter().any(quoted), "{}", printed.text());
}

// js: scope-403-client-credential.test.js:169
// js: scope-403-client-credential.test.js:186
// js: scope-403-client-credential.test.js:204
// js: scope-403-client-credential.test.js:223
#[tokio::test(flavor = "local")]
async fn a_403_about_the_scope_never_sends_the_clients_login_where_it_does_not_belong() {
    let upstream = scoped(403, scope_403()).await;
    let body = json!({"model": "x", "messages": []});
    let fresh = async || Proxy::start(&inference_only(), &upstream.url(), json!({})).await;
    let completion = fresh().await.post("/v1/messages?beta=true", &[CLIENT], &body).await;
    let without_a_login = fresh().await.get("/api/profile-required", &[]).await;
    assert_eq!((completion.status, without_a_login.status), (502, 502));
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-a", "t-b"]);
    let pinned = fresh().await.get("/tc-acct/b/api/profile-required", &[CLIENT]).await;
    assert_eq!((pinned.status, &seen(&upstream)[4..]), (502, &["t-b".to_string()][..]));

    let codex = json!([{"name": "codex:a", "type": "oauth", "provider": "codex", "accountId": "acct-a",
        "accessToken": "t-codex", "upstream": upstream.url()}]);
    let proxy = Proxy::start(&pool(codex), &upstream.url(), json!({})).await;
    assert_eq!(proxy.get("/backend-api/codex/models", &[CLIENT]).await.status, 502, "another provider's account");
    assert_eq!(seen(&upstream)[5..], ["t-codex"]);
}
