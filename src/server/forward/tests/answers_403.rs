use std::cell::Cell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_refusal::AccountRefusal;

fn not_allowed() -> Value {
    error("permission_error", "Request not allowed")
}

fn entitlement(code: &str) -> Value {
    let mut body = error("permission_error", "OAuth authentication is currently not allowed for this organization.");
    body["error"]["details"] = json!({"error_code": code});
    body["request_id"] = json!("req_test");
    body
}

const DENIED: &str = "oauth_not_allowed_for_organization";
const PORTAL: &str = "https://portal.anthropic.com/verify?org=test-org";

fn verification() -> Value {
    let mut body = error("permission_error", "Your account can't receive replies from Claude right now.");
    body["error"]["details"] =
        json!({"error_code": "verification_required", "remediation_url": PORTAL, "capability": "avocado"});
    body
}

/// Refuses every token but these.
async fn forbidding(live: &'static [&str]) -> FakeUpstream {
    FakeUpstream::start(
        move |req| {
            if live.contains(&token(req).as_str()) { ok() } else { Reply::json(403, &not_allowed()) }
        },
    )
    .await
}

/// Denies the organization of `t-a`.
async fn denying() -> FakeUpstream {
    FakeUpstream::start(|req| if token(req) == "t-a" { Reply::json(403, &entitlement(DENIED)) } else { ok() }).await
}

fn two() -> Rc<AccountManager> {
    pool(json!([oauth("a", json!({})), oauth("b", json!({}))]))
}

/// Two accounts called `a`, with the tokens `ta` and `tb`.
fn namesakes() -> Rc<AccountManager> {
    pool(json!([oauth("a", json!({"accessToken": "ta"})), oauth("a", json!({"accessToken": "tb"}))]))
}

// js: server-403.test.js:88
#[tokio::test(flavor = "local")]
async fn a_403_about_our_credential_reaches_the_client_as_a_proxy_error() {
    let upstream = forbidding(&[]).await;
    let pool = pool(json!([oauth("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let response = proxy.ask("x").await;
    assert_eq!(response.status, 502);
    assert_eq!(response.json()["error"]["type"], "proxy_error");
    let message = response.json()["error"]["message"].as_str().unwrap().to_string();
    assert!(message.contains("account \"a\"") && message.contains("teamrouter login"), "{message}");
    assert_eq!(upstream.requests().len(), 1);
}

/// An error body may be any JSON. It is read for codes and messages, which such a body does not have.
#[tokio::test(flavor = "local")]
async fn an_error_body_of_another_shape_is_an_answer_like_any_other() {
    for body in ["{\"error\":\"forbidden\"}", "\"x\"", "[]", "1", "null"] {
        for (status, answered) in [(403, 502), (429, 429), (400, 400), (402, 402), (500, 500), (401, 502)] {
            let upstream =
                FakeUpstream::start(move |_| Reply::full(status, &[("content-type", "application/json")], body)).await;
            let _env = crate::env::scoped(&[("TEAMCLAUDE_HEADERLESS_429_RETRY_DELAY_MS", Some("0"))]);
            let pool = pool(json!([api_key("a", json!({})), api_key("b", json!({}))]));
            let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
            let printed = console::capture();
            let (got, message) = proxy.outcome().await;
            assert_eq!(got, answered, "{status} {body}: {message}");
            assert!(message != "Internal proxy error" && !printed.text().contains("Unhandled"), "{}", printed.text());
            assert!(pool.list().iter().all(|a| a.borrow().in_flight == 0));
        }
    }
}

// js: server-403.test.js:115
#[tokio::test(flavor = "local")]
async fn a_403_fails_over() {
    let upstream = forbidding(&["t-b"]).await;
    let proxy = Proxy::start(&two(), &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
}

// js: server-403.test.js:142
// js: server-403.test.js:177
#[tokio::test(flavor = "local")]
async fn with_every_reachable_account_refused_the_error_names_them() {
    for third in [None, Some(json!({"disabled": true})), Some(json!({"cordoned": true}))] {
        let upstream = forbidding(&[]).await;
        let mut accounts = vec![oauth("a", json!({})), oauth("b", json!({}))];
        accounts.extend(third.clone().map(|extra| oauth("c", extra)));
        let proxy = Proxy::start(&pool(json!(accounts)), &upstream.url(), json!({})).await;
        let (status, message) = proxy.outcome().await;
        assert_eq!(status, 502, "{third:?}: {message}");
        assert!(message.contains("\"a\"") && message.contains("\"b\""), "{message}");
    }
}

fn conversation() -> (Value, Value) {
    let start = json!({"role": "user", "content": "start"});
    let next = json!([start, {"role": "assistant", "content": "ok"}, {"role": "user", "content": "next"}]);
    (json!({"model": "claude-opus-5", "messages": [start]}), json!({"model": "claude-opus-5", "messages": next}))
}

// js: server-403.test.js:208
#[tokio::test(flavor = "local")]
async fn the_refusal_of_the_cordoned_account_a_conversation_is_kept_on_is_the_whole_story() {
    let refuse = Rc::new(Cell::new(false));
    let refusing = refuse.clone();
    let upstream = FakeUpstream::start(move |_| {
        if refusing.get() { Reply::json(403, &not_allowed()) } else { Reply::json(200, &json!({})) }
    })
    .await;
    let pool = pool(json!([oauth("solo", json!({}))]));
    account(&pool, 0).update(|a| a.probing = false);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (start, next) = conversation();
    assert_eq!(proxy.turn("kept", &start).await.status, 200);
    pool.set_cordoned(0, true);
    refuse.set(true);
    let response = proxy.turn("kept", &next).await;
    assert_eq!(response.status, 502, "{}", response.text());
    assert!(response.text().contains("\\\"solo\\\""));
}

// js: server-403.test.js:258
#[tokio::test(flavor = "local")]
async fn a_conversation_that_just_left_its_cordoned_account_does_not_count_it() {
    let started = Rc::new(Cell::new(false));
    let next_phase = started.clone();
    let upstream = FakeUpstream::start(move |req| {
        if !next_phase.get() {
            return Reply::json(200, &json!({}));
        }
        if token(req) != "t-solo" {
            return Reply::json(403, &not_allowed());
        }
        let reset = ((now_ms() + HOUR) / 1000.0).floor().to_string();
        Reply::json_with(
            429,
            &[
                ("retry-after", "3600"),
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-5h-utilization", "1"),
                ("anthropic-ratelimit-unified-5h-reset", &reset),
            ],
            &error("rate_limit_error", "limit"),
        )
    })
    .await;
    let pool = pool(json!([oauth("solo", json!({})), oauth("a", json!({}))]));
    for account in pool.list() {
        account.update(|a| a.probing = false);
    }
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (start, next) = conversation();
    pool.set_current_account(0);
    assert_eq!(proxy.turn("moved", &start).await.status, 200);
    started.set(true);
    pool.set_cordoned(0, true);
    let response = proxy.turn("moved", &next).await;
    assert_eq!(response.status, 502, "{}", response.text());
    assert!(response.text().contains("\\\"a\\\""));
}

// js: server-403.test.js:317
// js: server-403.test.js:359
#[tokio::test(flavor = "local")]
async fn a_refusal_beside_an_account_out_of_quota_is_still_a_wait() {
    for same_name in [false, true] {
        let upstream = FakeUpstream::start(|req| {
            if token(req) == "ta" {
                return Reply::json(403, &not_allowed());
            }
            Reply::json_with(
                429,
                &[("retry-after", "300"), ("anthropic-ratelimit-unified-5h-status", "rejected")],
                &json!({"type": "error", "error": {"type": "rate_limit_error"}}),
            )
        })
        .await;
        let second = if same_name { "a" } else { "b" };
        let pool = pool(json!([oauth("a", json!({"accessToken": "ta"})), oauth(second, json!({"accessToken": "tb"}))]));
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        let response = proxy.ask("x").await;
        assert_eq!(response.status, 429, "{}", response.text());
        assert_eq!(response.json()["error"]["type"], "rate_limit_error");
        assert_eq!(seen(&upstream), ["ta", "tb"]);
    }
}

// js: server-403.test.js:402
#[tokio::test(flavor = "local")]
async fn two_refused_accounts_of_one_name_are_told_once() {
    let upstream = forbidding(&[]).await;
    let proxy = Proxy::start(&namesakes(), &upstream.url(), json!({})).await;
    let (status, message) = proxy.outcome().await;
    assert_eq!(status, 502, "{message}");
    assert!(message.contains("\"a\""));
    assert_eq!(message.matches("refused the credential").count(), 1, "{message}");
    assert_eq!(seen(&upstream), ["ta", "tb"]);
}

// ── An organization that denies OAuth ────────────────────────

// js: server-403.test.js:430
// js: server-403.test.js:574
#[tokio::test(flavor = "local")]
async fn a_denied_organization_sits_out_until_its_cooldown_ends() {
    let upstream = denying().await;
    let pool = two();
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b"]);
    assert!(account(&pool, 0).borrow().entitlement_denied_until.unwrap() > now_ms());

    pool.current_index.set(0);
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-b"]);

    account(&pool, 0).update(|a| a.entitlement_denied_until = Some(now_ms() - 1.0));
    pool.current_index.set(0);
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-b", "t-a", "t-b"]);
}

// js: server-403.test.js:456
#[tokio::test(flavor = "local")]
async fn a_denial_is_remembered_until_a_completion_is_served() {
    let mode = Rc::new(Cell::new("deny"));
    let now = mode.clone();
    let upstream = FakeUpstream::start(move |req| match (token(req).as_str(), now.get()) {
        ("t-a", "deny") => Reply::json(403, &entitlement(DENIED)),
        ("t-a", "broken") => {
            Reply::raw("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"ok\"")
                .close()
        }
        ("t-a", "redirect") => Reply::full(302, &[("location", "/login")], ""),
        _ => ok(),
    })
    .await;
    let pool = two();
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let denial = || account(&pool, 0).borrow().entitlement_denial.clone();
    let readmit = || {
        account(&pool, 0).update(|a| a.entitlement_denied_until = Some(now_ms() - 1.0));
        pool.current_index.set(0);
    };
    assert_eq!(proxy.ask("x").await.status, 200);
    let first = denial().unwrap();
    assert_eq!(
        (first.detail.as_deref(), first.count),
        (Some("OAuth authentication is currently not allowed for this organization."), 1)
    );

    readmit();
    let sent_at = now_ms();
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(denial().unwrap().count, 2);
    assert!(account(&pool, 0).borrow().entitlement_denied_until.unwrap() >= sent_at + 15.0 * 60_000.0);

    // Neither a redirect, nor a side endpoint, nor a head whose body never arrives says that inference is allowed.
    mode.set("redirect");
    readmit();
    assert_eq!(proxy.ask("x").await.status, 302);
    mode.set("serve");
    readmit();
    let body = json!({"model": "x", "messages": []});
    assert_eq!(proxy.post("/v1/messages/count_tokens", &[], &body).await.status, 200);
    assert_eq!(denial().unwrap().count, 2);
    mode.set("broken");
    readmit();
    let text = crate::js::stringify(&body);
    proxy.try_send("POST", "/v1/messages", &[("content-type", "application/json")], text.as_bytes()).await;
    assert_eq!(denial().unwrap().count, 2);

    // A completion does, spelled the way it is normalised before it is sent.
    mode.set("serve");
    readmit();
    assert_eq!(proxy.post("/v1\\messages", &[], &body).await.status, 200);
    assert_eq!(denial(), None);
}

// js: server-403.test.js:541
#[tokio::test(flavor = "local")]
async fn another_403_with_the_same_words_is_about_one_request() {
    let upstream = FakeUpstream::start(|req| {
        if token(req) == "t-a" { Reply::json(403, &entitlement("different_permission_error")) } else { ok() }
    })
    .await;
    let pool = two();
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(account(&pool, 0).borrow().entitlement_denied_until, None);
    pool.current_index.set(0);
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(seen(&upstream), ["t-a", "t-b", "t-a", "t-b"]);
}

// js: server-403.test.js:596
#[tokio::test(flavor = "local")]
async fn a_request_queued_on_an_account_leaves_it_when_another_is_denied_there() {
    let gate = Gate::new();
    let answered = gate.clone();
    let upstream = FakeUpstream::start(move |req| {
        if token(req) == "t-a" {
            let body = crate::js::stringify(&entitlement(DENIED));
            Reply::raw("").wait(&answered).then_raw(format!(
                "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            ))
        } else {
            ok()
        }
    })
    .await;
    let ramp = json!({"enabled": true, "startConc": 1, "stepConc": 1, "stepMs": 1000, "windowMs": 30_000, "pollMs": 5});
    let pool = pool_with(
        json!([oauth("a", json!({})), oauth("b", json!({}))]),
        ManagerOptions { ramp, ..ManagerOptions::default() },
    );
    account(&pool, 0).update(|a| a.ramp_started_at = Some(now_ms()));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let denied = async {
        // Both requests chose `a`, and only one of them has its slot.
        upstream.received(1).await;
        eventually("the second request at the proxy", || proxy.server.connection_count() == 2).await;
        gate.open();
    };
    let (first, second, ()) = tokio::join!(proxy.ask("x"), proxy.ask("x"), denied);
    assert_eq!((first.status, second.status), (200, 200));
    let count = |name: &str| seen(&upstream).iter().filter(|t| *t == name).count();
    assert_eq!((count("t-a"), count("t-b")), (1, 2));
}

// js: server-403.test.js:621
#[tokio::test(flavor = "local")]
async fn a_pool_that_is_all_cooling_says_when_it_is_back() {
    let upstream = FakeUpstream::start(|_| Reply::json(403, &entitlement(DENIED))).await;
    let proxy = Proxy::start(&pool(json!([oauth("only", json!({}))])), &upstream.url(), json!({})).await;
    assert_eq!(proxy.ask("x").await.status, 502);
    let response = proxy.ask("x").await;
    assert_eq!(response.status, 429);
    let retry_after: f64 = response.header("retry-after").unwrap().parse().unwrap();
    assert!(retry_after > 60.0 && retry_after <= 300.0, "{retry_after}");
    assert_eq!(seen(&upstream), ["t-only"]);
}

// js: server-403.test.js:649
// js: server-403.test.js:674
#[tokio::test(flavor = "local")]
async fn with_every_organization_denied_the_policy_is_named_and_no_login() {
    for off in [false, true] {
        let upstream = FakeUpstream::start(|_| Reply::json(403, &entitlement(DENIED))).await;
        let mut accounts = vec![oauth("a", json!({})), oauth("b", json!({}))];
        if off {
            accounts.push(oauth("off", json!({"disabled": true})));
        }
        let proxy = Proxy::start(&pool(json!(accounts)), &upstream.url(), json!({})).await;
        let (status, message) = proxy.outcome().await;
        assert_eq!(status, 502, "{message}");
        for part in [
            "No account served this request",
            "Every account this request could use returned OAuth entitlement denial",
            DENIED,
            "\"a\"",
            "\"b\"",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert!(!message.contains("teamrouter login") && !message.contains("\"off\""), "{message}");
        assert_eq!(seen(&upstream), ["t-a", "t-b"]);
    }
}

// js: server-403.test.js:709
#[tokio::test(flavor = "local")]
async fn a_denial_and_a_plain_refusal_are_not_all_denials() {
    let upstream = FakeUpstream::start(|req| {
        Reply::json(403, &if token(req) == "ta" { entitlement(DENIED) } else { not_allowed() })
    })
    .await;
    let proxy = Proxy::start(&namesakes(), &upstream.url(), json!({})).await;
    let (status, message) = proxy.outcome().await;
    assert_eq!(status, 502, "{message}");
    assert!(!message.contains("OAuth entitlement denial"), "{message}");
    assert!(message.contains("refused the credential for account \"a\" (403)"), "{message}");
    assert_eq!(seen(&upstream), ["ta", "tb"]);
}

// js: server-403.test.js:740
// js: server-403.test.js:764
#[tokio::test(flavor = "local")]
async fn a_403_that_cannot_be_read_denies_nothing() {
    let mut padded = entitlement(DENIED);
    padded["padding"] = json!("x".repeat(70 * 1024));
    for reply in [Reply::full(403, &[("content-type", "text/plain")], DENIED), Reply::json(403, &padded)] {
        let upstream = FakeUpstream::start(move |_| reply.clone()).await;
        let pool = pool(json!([oauth("only", json!({}))]));
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        assert_eq!(proxy.ask("x").await.status, 502);
        assert_eq!(account(&pool, 0).borrow().entitlement_denied_until, None);
    }
}

// js: server-403.test.js:788
#[tokio::test(flavor = "local")]
async fn a_pinned_request_goes_to_its_account_alone() {
    let upstream = denying().await;
    let pool = pool(json!([oauth("a account", json!({})), oauth("b account", json!({"accessToken": "t-b"}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let body = json!({"model": "x", "messages": []});
    assert_eq!(proxy.post("/tc-acct/b%20account/v1/messages", &[], &body).await.status, 200);
    assert_eq!(seen(&upstream), ["t-b"]);
}

// ── An account that waits for an identity check ──────────────

// js: server-403.test.js:811
#[tokio::test(flavor = "local")]
async fn a_verification_hold_names_the_portal_and_no_login() {
    let upstream = FakeUpstream::start(|_| Reply::json(403, &verification())).await;
    let pool = pool(json!([oauth("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (status, message) = proxy.outcome().await;
    assert_eq!(status, 502);
    assert!(message.contains("identity verification") && message.contains(PORTAL), "{message}");
    assert!(!message.contains("teamrouter login"), "{message}");
    assert_eq!(account(&pool, 0).borrow().entitlement_denied_until, None);
}

// js: server-403.test.js:850
#[tokio::test(flavor = "local")]
async fn the_message_describes_the_refused_account_and_not_its_namesake() {
    let upstream = forbidding(&[]).await;
    let pool = pool(json!([
        oauth("a", json!({"accessToken": "off", "disabled": true})),
        oauth("a", json!({"accessToken": "tb"})),
    ]));
    let earlier = AccountRefusal {
        code: "account_on_hold".into(),
        message: "An earlier hold on the disabled account.".into(),
        link: Some("https://claude.ai/restricted".into()),
    };
    pool.mark_refused(&account(&pool, 0), &earlier);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (status, message) = proxy.outcome().await;
    assert_eq!(status, 502, "{message}");
    assert_eq!(
        message,
        "Upstream refused the credential for account \"a\" (403). Check the account, then re-add it with: teamrouter login"
    );
    assert_eq!(seen(&upstream), ["tb"]);
}

// js: server-403.test.js:880
#[tokio::test(flavor = "local")]
async fn a_hold_and_a_refusal_on_namesakes_are_both_told() {
    let upstream =
        FakeUpstream::start(|req| Reply::json(403, &if token(req) == "ta" { verification() } else { not_allowed() }))
            .await;
    let proxy = Proxy::start(&namesakes(), &upstream.url(), json!({})).await;
    let (status, message) = proxy.outcome().await;
    assert_eq!(status, 502, "{message}");
    for part in ["identity verification for account \"a\"", PORTAL, "refused the credential for account \"a\" (403)"] {
        assert!(message.contains(part), "{part}: {message}");
    }
    assert_eq!(seen(&upstream), ["ta", "tb"]);
}

// js: server-403.test.js:927
#[tokio::test(flavor = "local")]
async fn each_refusal_prints_its_own_status() {
    let upstream = FakeUpstream::start(|req| {
        if token(req) == "ta" {
            Reply::json(401, &error("authentication_error", "invalid token"))
        } else {
            Reply::json(403, &not_allowed())
        }
    })
    .await;
    // Without a refresh token the 401 is a refusal at once.
    let pool = pool(json!([
        oauth("a", json!({"accessToken": "ta", "refreshToken": null})),
        oauth("a", json!({"accessToken": "tb"})),
    ]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let (status, message) = proxy.outcome().await;
    assert_eq!(status, 502, "{message}");
    for status in ["(401)", "(403)"] {
        assert!(message.contains(&format!("refused the credential for account \"a\" {status}")), "{message}");
    }
    assert_eq!(seen(&upstream), ["ta", "tb"]);
}
