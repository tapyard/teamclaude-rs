//! Upstream refuses the account itself, or its billing: the account leaves the rotation and the request goes on, or
//! the client reads why it cannot.

use std::cell::Cell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_refusal::AccountRefusal;
use crate::js::stringify;
use crate::status_renderer::{RenderOptions, render_status};

fn refusal(kind: &str, message: &str, code: Option<&str>) -> Value {
    let mut body = merged(error(kind, message), json!({"request_id": "req_test"}));
    if let Some(code) = code {
        body["error"]["details"] = json!({"error_code": code});
    }
    body
}

const KYC: &str =
    "Identity verification is required to keep using Claude. Verify at https://claude.ai/settings/verify.";
const HOLD: &str =
    "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted";
const DISABLED: &str = "This organization has been disabled.";

fn verify() -> Value {
    refusal("permission_error", KYC, Some("verification_required"))
}

fn disabled() -> Value {
    refusal("invalid_request_error", DISABLED, Some("organization_disabled"))
}

fn on_hold() -> Value {
    refusal("permission_error", HOLD, Some("account_on_hold"))
}

/// Refuses account `a` with this reply and serves everyone else.
async fn refusing(reply: Reply) -> FakeUpstream {
    FakeUpstream::start(move |req| if token(req).ends_with("-a") { reply.clone() } else { ok() }).await
}

fn logins(names: &[&str]) -> Rc<AccountManager> {
    pool(names.iter().map(|name| oauth(name, json!({}))).collect())
}

/// The row of the first account.
fn row(pool: &AccountManager) -> Value {
    pool.get_status(false)["accounts"][0].clone()
}

// ── The account ──────────────────────────────────────────────

// js: account-refusal.test.js:149
#[tokio::test(flavor = "local")]
async fn a_refused_account_leaves_the_rotation_and_the_request_fails_over() {
    let json_type = "application/json";
    for (status, body, code, link, content_type) in [
        (403, verify(), "verification_required", json!("https://claude.ai/settings/verify"), json_type),
        (400, disabled(), "organization_disabled", Value::Null, json_type),
        (400, on_hold(), "account_on_hold", json!("https://claude.ai/restricted"), "Application/JSON; charset=utf-8"),
    ] {
        let reply = Reply::full(status, &[("content-type", content_type)], stringify(&body));
        let upstream = refusing(reply).await;
        let pool = logins(&["a", "b"]);
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        assert_eq!(proxy.ask("x").await.status, 200);
        let row = row(&pool);
        assert_eq!(row["status"], "error");
        let reason = &row["errorReason"];
        assert_eq!((&reason["code"], &reason["detail"]), (&json!(code), &body["error"]["message"]));
        assert_eq!((&reason["link"], &reason["remedy"]), (&link, &json!("teamclaude login")));
        pool.current_index.set(0);
        assert_eq!(proxy.ask("x").await.status, 200);
        assert_eq!(seen(&upstream), ["t-a", "t-b", "t-b"], "{code}: it is not asked again");
    }
}

// js: account-refusal.test.js:177
// js: account-refusal.test.js:361
// js: account-refusal.test.js:376
#[tokio::test(flavor = "local")]
async fn with_nobody_else_the_client_reads_upstreams_reason_after_one_attempt() {
    for (status, body, path) in [
        (400, disabled(), "/tc-acct/a/v1/messages"),
        (400, disabled(), "/v1/messages"),
        (403, on_hold(), "/v1/messages"),
    ] {
        let upstream = refusing(Reply::json(status, &body)).await;
        let proxy = Proxy::start(&logins(&["a"]), &upstream.url(), json!({})).await;
        let response = proxy.post(path, &[], &json!({"model": "x", "messages": []})).await;
        assert_eq!((response.status, seen(&upstream)), (502, vec!["t-a".to_string()]), "{path}");
        let message = response.json()["error"]["message"].as_str().unwrap().to_string();
        assert!(message.contains("\"a\"") && message.contains(body["error"]["message"].as_str().unwrap()), "{message}");
        assert!(!message.contains("Check the account"), "{message}");
    }
}

// js: account-refusal.test.js:210
// js: account-refusal.test.js:348
#[tokio::test(flavor = "local")]
async fn an_ordinary_400_and_any_of_an_api_key_are_the_clients() {
    let ordinary =
        |size: usize| refusal("invalid_request_error", &format!("messages: Field required{}", " ".repeat(size)), None);
    let a_key = pool(json!([api_key("a", json!({})), api_key("b", json!({}))]));
    for (pool, body) in [
        (logins(&["a", "b"]), ordinary(0)),
        (logins(&["a", "b"]), ordinary(1024 * 1024)),
        (a_key, refusal("invalid_request_error", DISABLED, None)),
    ] {
        let upstream = refusing(Reply::json(400, &body)).await;
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        let response = proxy.ask("x").await;
        assert_eq!(response.status, 400);
        assert!(response.text() == stringify(&body), "unchanged");
        assert_eq!((upstream.requests().len(), status_of(&pool, 0)), (1, AccountStatus::Active));
    }
}

// js: account-refusal.test.js:223
#[tokio::test(flavor = "local")]
async fn requests_queued_on_the_account_go_elsewhere_once_it_is_found_refused() {
    let release = Gate::new();
    let gate = release.clone();
    let body = stringify(&verify());
    let held =
        format!("HTTP/1.1 403 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len());
    let upstream = refusing(Reply::raw("").wait(&gate).then_raw(held)).await;
    let ramp =
        json!({"enabled": true, "startConc": 1, "stepConc": 1, "stepMs": 3_600_000, "windowMs": 30_000, "pollMs": 5});
    let pool = pool_with(
        json!([oauth("a", json!({})), oauth("b", json!({}))]),
        ManagerOptions { ramp, ..ManagerOptions::default() },
    );
    account(&pool, 0).update(|a| a.ramp_started_at = Some(now_ms()));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let both_there = async {
        eventually("both on the account", || told(&activity, "routed").len() == 2).await;
        release.open();
    };
    let (one, two, ()) = tokio::join!(proxy.ask("x"), proxy.ask("x"), both_there);
    assert_eq!((one.status, two.status), (200, 200));
    let mut asked = seen(&upstream);
    asked.sort();
    assert_eq!(asked, ["t-a", "t-b", "t-b"]);
}

// js: account-refusal.test.js:244
#[tokio::test(flavor = "local")]
async fn a_rejected_refresh_token_does_not_hide_the_refusal() {
    for refused_first in [true, false] {
        let release = Gate::new();
        let gate = release.clone();
        let refresh: RefreshFn = Rc::new(move |_, _| {
            let gate = gate.clone();
            Box::pin(async move {
                gate.opened().await;
                Err(Error::new("invalid_grant").with_status(400))
            })
        });
        let pool = pool_with(
            json!([oauth("a", json!({}))]),
            ManagerOptions { refresh_fn: Some(refresh), ..Default::default() },
        );
        let refuse = || {
            let refusal = AccountRefusal {
                code: "account_on_hold".into(),
                message: HOLD.into(),
                link: Some("https://claude.ai/restricted".into()),
            };
            pool.mark_refused(&account(&pool, 0), &refusal);
        };
        let refresh = pool.ensure_token_fresh(0, true);
        if refused_first {
            refuse();
        }
        release.open();
        within("the renewal", refresh).await;
        if !refused_first {
            refuse();
        }
        let row = row(&pool);
        assert_eq!((&row["status"], &row["errorReason"]["code"]), (&json!("error"), &json!("account_on_hold")));
        assert_eq!(row["errorReason"]["link"], "https://claude.ai/restricted");
    }
}

// js: account-refusal.test.js:266
#[tokio::test(flavor = "local")]
async fn a_refusal_of_an_account_that_was_removed_meanwhile_marks_no_other() {
    for status in [400, 403] {
        let release = Gate::new();
        let head = [("content-type", "application/json")];
        let reply = Reply::chunked(status, &head).chunk(stringify(&on_hold())).wait(&release).end();
        let upstream = refusing(reply).await;
        let pool = logins(&["a", "b"]);
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        let removing = async {
            upstream.received(1).await;
            remove(&pool, "a");
            release.open();
        };
        tokio::join!(proxy.ask("x"), removing);
        let row = row(&pool);
        assert_eq!((&row["name"], &row["status"]), (&json!("b"), &json!("active")));
    }
}

// js: account-refusal.test.js:320
#[tokio::test(flavor = "local")]
async fn a_400_that_is_no_json_reaches_the_client_as_it_comes() {
    for content_type in ["text/event-stream", "text/event-stream; profile=\"application/json\""] {
        let body = format!("event: error\ndata: {}\n\n", stringify(&error("invalid_request_error", "messages: x")));
        let release = Gate::new();
        let reply = Reply::chunked(400, &[("content-type", content_type)]).chunk(body.clone()).wait(&release).end();
        let upstream = refusing(reply).await;
        let pool = logins(&["a", "b"]);
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        let mut client = RawClient::connect(proxy.port).await;
        client.request("POST", "/v1/messages", &[], b"{\"model\":\"x\"}").await;
        assert!(client.read_until("\r\n\r\n").await.starts_with("HTTP/1.1 400"), "before the body ends");
        release.open();
        client.read_until("0\r\n\r\n").await;
        assert_eq!((seen(&upstream), status_of(&pool, 0)), (vec!["t-a".to_string()], AccountStatus::Active));
    }
}

// js: apikey-401-cooldown.test.js:215
#[tokio::test(flavor = "local")]
async fn a_rejected_key_sits_out_a_while_and_serves_again() {
    let down = Rc::new(Cell::new(true));
    let gateway_down = down.clone();
    let upstream = FakeUpstream::start(move |req| {
        let refused = token(req) == "sk-gateway" && gateway_down.get();
        if refused { Reply::json(401, &error("authentication_error", "invalid")) } else { Reply::json(200, &message()) }
    })
    .await;
    let pool = pool(json!([api_key("gateway", json!({})), api_key("other", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let gateway = account(&pool, 0);
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(gateway.borrow().status, AccountStatus::Active);
    assert!(gateway.borrow().credential_rejected_until.unwrap() > now_ms());
    proxy.ask("x").await;
    assert_eq!(seen(&upstream), ["sk-gateway", "sk-other", "sk-other"]);
    down.set(false);
    gateway.update(|a| a.credential_rejected_until = Some(now_ms() - 1.0));
    pool.set_disabled(1, true);
    assert_eq!(proxy.ask("x").await.status, 200);
    assert_eq!(seen(&upstream)[3..], ["sk-gateway"]);
    let a = gateway.borrow();
    assert_eq!((a.credential_rejections, a.credential_rejected_until), (0, None));
}

// ── Its billing ──────────────────────────────────────────────

fn low_credit() -> Value {
    error(
        "invalid_request_error",
        "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.",
    )
}

fn empty_key() -> Value {
    api_key("empty", json!({"priority": 100}))
}

fn subscription(extra: Value) -> Value {
    merged(oauth("subscription", json!({"allowExtraUsage": true, "refreshToken": null})), extra)
}

/// A pool whose probe of a spent account stays out of the way, and its proxy.
async fn billed(accounts: Value, upstream: &FakeUpstream) -> (Rc<AccountManager>, Proxy) {
    let pool = pool(accounts);
    pool.next_probe_at.set(now_ms() + 60_000.0);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    (pool, proxy)
}

/// Refuses for its billing while the flag is set.
async fn depleted(flag: &Rc<Cell<bool>>) -> FakeUpstream {
    let depleted = flag.clone();
    FakeUpstream::start(move |_| if depleted.get() { Reply::json(400, &low_credit()) } else { ok() }).await
}

fn hold_of(pool: &AccountManager, index: i64) -> (Option<&'static str>, bool) {
    let account = account(pool, index);
    let held = account.borrow().billing_rejected_until.is_some();
    (pool.unavailable_reason(&account, None, None), held)
}

// js: billing-error.test.js:58
#[tokio::test(flavor = "local")]
async fn a_billing_refusal_fails_over_to_a_subscription_that_may_bill() {
    for (status, body, weekly) in [
        (400, low_credit(), 0.98),
        (400, low_credit(), 1.0),
        (402, error("billing_error", "Billing is unavailable."), 1.0),
    ] {
        let reply = Reply::json(status, &body);
        let upstream =
            FakeUpstream::start(move |req| if token(req) == "sk-empty" { reply.clone() } else { ok() }).await;
        let (pool, proxy) = billed(json!([subscription(json!({})), empty_key()]), &upstream).await;
        account(&pool, 0).update(|a| {
            a.quota.unified_7d = Some(weekly);
            a.quota.spend = Some(crate::account_manager::Spend { enabled: true, ..Default::default() });
        });
        for _ in 0..2 {
            let response = proxy.ask("claude-opus-5").await;
            assert_eq!((response.status, response.json()), (200, json!({"ok": true})));
        }
        assert_eq!(seen(&upstream), ["sk-empty", "t-subscription", "t-subscription"]);
        assert_eq!(hold_of(&pool, 1).0, Some("billing"));
        assert!(!pool.is_probeable(&account(&pool, 1)));
        let text = render_status(&pool.get_status(false), RenderOptions { color: false, now: now_ms() }).to_lowercase();
        let says = |line: &str| line.contains("billing") && line.contains("purchase credits");
        assert!(text.lines().any(says), "{text}");
    }
}

// js: billing-error.test.js:77
#[tokio::test(flavor = "local")]
async fn a_depleted_pool_says_so_and_does_not_ask_again() {
    let upstream = depleted(&Rc::new(Cell::new(true))).await;
    for accounts in [json!([empty_key()]), json!([empty_key(), subscription(json!({"disabled": true}))])] {
        let before = upstream.requests().len();
        let (_pool, proxy) = billed(accounts, &upstream).await;
        for _ in 0..2 {
            let response = proxy.ask("claude-opus-5").await;
            let message = "Upstream billing refused every eligible account. Check billing or purchase credits; TeamClaude retries after the billing cooldown.";
            assert_eq!((response.status, response.json()), (402, error("billing_error", message)));
        }
        assert_eq!(upstream.requests().len(), before + 1);
    }
}

// js: billing-error.test.js:94
// js: billing-error.test.js:166
#[tokio::test(flavor = "local")]
async fn a_replenished_key_serves_again_after_its_hold_or_under_a_pin() {
    for pinned in [false, true] {
        let empty = Rc::new(Cell::new(true));
        let upstream = depleted(&empty).await;
        let (pool, proxy) = billed(json!([empty_key()]), &upstream).await;
        assert_eq!(proxy.ask("claude-opus-5").await.status, 402);
        assert!(account(&pool, 0).borrow().billing_rejected_until.unwrap() > now_ms());
        assert_eq!(hold_of(&pool, 0).0, Some("billing"));
        empty.set(false);
        let path = if pinned { "/tc-acct/empty/v1/messages" } else { "/v1/messages" };
        if !pinned {
            account(&pool, 0).update(|a| a.billing_rejected_until = Some(now_ms() - 1.0));
        }
        let response = proxy.post(path, &[], &json!({"model": "claude-opus-5", "messages": []})).await;
        assert_eq!((response.status, response.json()), (200, json!({"ok": true})));
        assert_eq!((hold_of(&pool, 0), upstream.requests().len()), ((None, false), 2));
        assert_eq!(row(&pool)["billingRejectedUntil"], Value::Null);
    }
}

// js: billing-error.test.js:137
#[tokio::test(flavor = "local")]
async fn a_success_that_was_out_when_the_hold_began_lifts_it() {
    let (release, first) = (Gate::new(), Cell::new(true));
    let gate = release.clone();
    let upstream = FakeUpstream::start(move |_| {
        if first.replace(false) { late(&gate, &json!({"ok": true})) } else { Reply::json(400, &low_credit()) }
    })
    .await;
    let (pool, proxy) = billed(json!([empty_key()]), &upstream).await;
    let meanwhile = async {
        upstream.received(1).await;
        assert_eq!(proxy.ask("claude-opus-5").await.status, 402);
        assert_eq!(hold_of(&pool, 0).0, Some("billing"));
        release.open();
    };
    let (served, ()) = tokio::join!(proxy.ask("claude-opus-5"), meanwhile);
    assert_eq!(served.status, 200);
    assert_eq!((hold_of(&pool, 0), upstream.requests().len()), ((None, false), 2));
}

// js: billing-error.test.js:117
#[tokio::test(flavor = "local")]
async fn a_400_that_is_not_about_billing_is_relayed_unchanged() {
    for body in [
        stringify(&error("invalid_request_error", "messages: field required")),
        "not JSON".into(),
        stringify(&error("invalid_request_error", &"x".repeat(100_000))),
    ] {
        let headers = [("content-type", "application/json"), ("x-diagnostic", "preserved")];
        let reply = Reply::full(400, &headers, body.clone());
        let upstream = FakeUpstream::start(move |_| reply.clone()).await;
        let (pool, proxy) = billed(json!([api_key("valid", json!({}))]), &upstream).await;
        let response = proxy.ask("claude-opus-5").await;
        assert_eq!((response.status, response.header("x-diagnostic").as_deref()), (400, Some("preserved")));
        assert!(response.text() == body);
        assert_eq!((hold_of(&pool, 0), upstream.requests().len()), ((None, false), 1));
    }
}
