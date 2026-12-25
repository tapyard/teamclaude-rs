//! Codex subscriptions: the models a plan does not serve, the quota headers of the ChatGPT backend and its refusals.

use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::js::stringify;
use crate::provider::Provider;
use crate::server::errors::codex_unsupported_model;

const RESPONSES: &str = "/backend-api/codex/responses";

fn codex(name: &str, upstream: &FakeUpstream) -> Value {
    let account = json!({"provider": "codex", "accountId": format!("acct-{name}"), "upstream": upstream.url()});
    oauth(name, account)
}

async fn fleet(names: &[&str], reply: impl Fn(&Received) -> Reply + 'static) -> Fleet {
    let upstream = FakeUpstream::start(reply).await;
    let pool = pool(names.iter().map(|name| codex(name, &upstream)).collect());
    let proxy = Proxy::start(&pool, "", json!({})).await;
    Fleet { upstream, pool, proxy }
}

struct Fleet {
    upstream: FakeUpstream,
    pool: Rc<AccountManager>,
    proxy: Proxy,
}

impl Fleet {
    async fn ask(&self, model: &str) -> RawResponse {
        self.proxy.post(RESPONSES, &[], &json!({"model": model, "input": []})).await
    }

    /// Let the pool rest on its first account again.
    fn rest_on_a(&self) {
        self.pool.current_index.set(0);
        self.pool.provider_cursors.borrow_mut().insert(Provider::Codex, 0);
    }

    fn denials(&self, index: usize) -> Value {
        self.pool.get_status(false)["accounts"][index]["modelDenials"].clone()
    }
}

// ── A model the plan does not serve ──────────────────────────

const MODEL: &str = "gpt-6.1-terra";
const OTHER: &str = "gpt-6-luna";

fn sentence(model: &str) -> String {
    format!("The '{model}' model is not supported when using Codex with a ChatGPT account.")
}

fn unsupported(model: &str) -> Value {
    json!({"detail": sentence(model)})
}

/// Accounts a and b; `refuses` answers a 400 to what it names.
async fn plans(refuses: impl Fn(&str, &str) -> Option<Value> + 'static) -> Fleet {
    fleet(&["a", "b"], move |req| {
        let account = token(req).trim_start_matches("t-").to_string();
        match refuses(&account, req.json()["model"].as_str().unwrap()) {
            Some(body) => Reply::json(400, &body),
            None => Reply::json(200, &json!({"served": account})),
        }
    })
    .await
}

fn terra_on_a(account: &str, model: &str) -> Option<Value> {
    (account == "a" && model == MODEL).then(|| unsupported(model))
}

// js: codex-model-unsupported.test.js:70
#[test]
fn the_refusal_is_read_in_every_shape_the_backend_uses() {
    let detail = sentence(MODEL);
    let read = |body: Value| codex_unsupported_model(stringify(&body).as_bytes());
    for body in [
        json!({"detail": detail}),
        json!({"detail": detail, "error": {"type": "invalid_request_error", "code": "model_not_found", "message": detail}}),
        json!({"type": "error", "status": 400, "error": {"type": "invalid_request_error", "message": detail}}),
    ] {
        assert_eq!(read(body).as_deref(), Some(MODEL));
    }
    let other = json!({"error": {"type": "invalid_request_error", "message": "Unsupported parameter: 'temperature'"}});
    assert_eq!(read(other), None);
    assert_eq!(codex_unsupported_model(b"not json"), None);
    assert_eq!(codex_unsupported_model(b""), None);
}

// js: codex-model-unsupported.test.js:81
// js: codex-model-unsupported.test.js:168
#[tokio::test(flavor = "local")]
async fn another_400_is_the_clients_and_bars_nothing() {
    let error = |message: String| json!({"error": {"type": "invalid_request_error", "message": message}});
    let echo = error(format!("Invalid input: '{}'", sentence(MODEL)));
    for body in [echo, error("Unsupported parameter: 'temperature'".into())] {
        let text = stringify(&body);
        let fleet = plans(move |_, _| Some(body.clone())).await;
        let answer = fleet.ask(MODEL).await;
        assert_eq!((answer.status, answer.text()), (400, text));
        assert_eq!(fleet.upstream.requests().len(), 1);
        assert_eq!((fleet.denials(0), fleet.denials(1)), (json!([]), json!([])));
    }
}

// js: codex-model-unsupported.test.js:94
#[tokio::test(flavor = "local")]
async fn a_refusal_of_a_differently_written_model_does_not_bar_the_real_one() {
    let shouted = MODEL.to_uppercase();
    let name = shouted.clone();
    let fleet = plans(move |_, model| (model == name).then(|| unsupported(model))).await;
    assert_eq!(fleet.ask(&shouted).await.status, 400);
    for account in fleet.pool.list() {
        assert_eq!(fleet.pool.unavailable_reason(&account, Some(MODEL), None), None);
    }
    assert_eq!(fleet.ask(MODEL).await.status, 200);
}

// js: codex-model-unsupported.test.js:109
#[tokio::test(flavor = "local")]
async fn a_model_the_plan_does_not_serve_fails_over_and_sits_out_alone() {
    let fleet = plans(terra_on_a).await;
    let first = fleet.ask(MODEL).await;
    assert_eq!((first.status, first.json()), (200, json!({"served": "b"})));
    let denials = fleet.denials(0);
    assert_eq!(denials.as_array().unwrap().len(), 1);
    assert_eq!((&denials[0]["model"], &denials[0]["detail"]), (&json!(MODEL), &json!(sentence(MODEL))));
    assert_eq!(denials[0]["count"].as_f64(), Some(1.0));
    assert!(crate::js::date::parse(denials[0]["until"].as_str().unwrap()) > now_ms());
    assert_eq!(status_of(&fleet.pool, 0), AccountStatus::Active);
    for model in [MODEL, OTHER] {
        fleet.rest_on_a();
        assert_eq!(fleet.ask(model).await.status, 200);
    }
    assert_eq!(seen(&fleet.upstream), ["t-a", "t-b", "t-b", "t-a"]);
}

// js: codex-model-unsupported.test.js:143
#[tokio::test(flavor = "local")]
async fn when_every_plan_refuses_the_model_the_answer_is_upstreams_400() {
    let fleet = plans(|_, model| (model == MODEL).then(|| unsupported(model))).await;
    let first = fleet.ask(MODEL).await;
    assert_eq!((first.status, first.text()), (400, stringify(&unsupported(MODEL))));
    let mut asked = seen(&fleet.upstream);
    asked.sort();
    assert_eq!(asked, ["t-a", "t-b"], "each account is asked once");
    let again = fleet.ask(MODEL).await;
    assert_eq!((again.status, &again.json()["error"]["message"]), (400, &json!(sentence(MODEL))));
    let body = json!({"model": MODEL, "input": []});
    assert_eq!(fleet.proxy.post(&format!("/tc-acct/a{RESPONSES}"), &[], &body).await.status, 400);
    assert_eq!(fleet.upstream.requests().len(), 2, "a hold is not asked again");
}

// js: codex-model-unsupported.test.js:182
#[tokio::test(flavor = "local")]
async fn a_completion_of_the_model_lifts_its_denial() {
    let refusing = Rc::new(std::cell::Cell::new(true));
    let refuses = refusing.clone();
    let fleet = plans(move |account, model| terra_on_a(account, model).filter(|_| refuses.get())).await;
    fleet.ask(MODEL).await;
    refusing.set(false);
    account(&fleet.pool, 0).update(|a| a.model_denials[0].until = Some(now_ms() - 1.0));
    account(&fleet.pool, 1).update(|a| a.disabled = true);
    assert_eq!(fleet.ask(MODEL).await.status, 200);
    assert_eq!(seen(&fleet.upstream), ["t-a", "t-b", "t-a"]);
    assert_eq!(fleet.denials(0), json!([]));
}

// ── Quota ────────────────────────────────────────────────────

const SOL: &str = "gpt-5.6-sol";

// js: codex-quota-headers.test.js:49
// js: codex-quota-headers.test.js:70
#[tokio::test(flavor = "local")]
async fn the_quota_headers_reach_the_account() {
    let reset = (now_ms() / 1000.0).floor() + 3.0 * 86_400.0;
    let headers = [
        ("x-codex-primary-used-percent", "35"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-primary-reset-at", &crate::js::to_string(reset)),
        ("x-codex-secondary-used-percent", "0"),
        ("x-codex-secondary-window-minutes", "0"),
        ("x-codex-plan-type", "pro"),
    ];
    let reply = Reply::json_with(200, &headers, &json!({}));
    let weekly = fleet(&["codex"], move |_| reply.clone()).await;
    weekly.ask(SOL).await;
    let quota = account(&weekly.pool, 0).borrow().quota.clone();
    assert_eq!((quota.unified_7d, quota.unified_7d_reset), (Some(0.35), Some(reset * 1000.0)));
    assert_eq!(quota.plan_type.as_deref(), Some("pro"));

    let session = fleet(&["codex"], |_| {
        let headers = [("x-codex-primary-used-percent", "12"), ("x-codex-primary-window-minutes", "300")];
        Reply::json_with(200, &headers, &json!({}))
    })
    .await;
    session.ask(SOL).await;
    assert_eq!(account(&session.pool, 0).borrow().quota.unified_5h, Some(0.12));
}

// js: codex-model-limits.test.js:74
// js: codex-model-limits.test.js:92
// js: codex-model-limits.test.js:100
#[tokio::test(flavor = "local")]
async fn the_limit_that_served_a_model_is_kept_per_model() {
    let wide = [("x-codex-primary-used-percent", "8"), ("x-codex-primary-window-minutes", "10080")];
    let first = std::cell::Cell::new(true);
    let upstream = FakeUpstream::start(move |req| {
        let limit = match req.json()["model"].as_str().unwrap() {
            "gpt-reserve" => Some("base_model_inference"),
            "gpt-5.5" if !first.replace(false) => None,
            _ => Some("premium"),
        };
        let limit = limit.map(|limit| ("x-codex-active-limit", limit));
        Reply::json_with(200, &wide.into_iter().chain(limit).collect::<Vec<_>>(), &json!({}))
    })
    .await;
    let pool = pool(json!([oauth("claude", json!({})), codex("codex", &upstream)]));
    let fleet = Fleet { proxy: Proxy::start(&pool, "", json!({})).await, pool, upstream };
    for model in ["gpt-5.5", "gpt-reserve", "gpt-5.5"] {
        assert_eq!(fleet.ask(model).await.status, 200);
    }
    let status = fleet.pool.get_status(false);
    let limits = |index: usize| status["accounts"][index]["quota"].get("codexModelLimits").cloned();
    assert_eq!(limits(0), None, "a Claude account has none");
    let expected = json!({"gpt-5.5": "premium", "gpt-reserve": "base_model_inference"});
    assert_eq!(limits(1), Some(expected), "an answer without the header changes nothing");
}

/// A 429 with `retry-after: 45`, the primary window at `used` percent and `more`.
fn spent(used: &str, more: &[(&str, &str)]) -> Reply {
    let headers = [
        ("retry-after", "45"),
        ("x-codex-plan-type", "pro"),
        ("x-codex-primary-used-percent", used),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-secondary-used-percent", "0"),
        ("x-codex-secondary-window-minutes", "0"),
    ];
    Reply::json_with(429, &[&headers, more].concat(), &json!({"error": {"type": "usage_limit_reached"}}))
}

fn in_six_hours() -> f64 {
    (now_ms() / 1000.0).floor() + 6.0 * 3600.0
}

fn spent_weekly(reset: f64) -> Reply {
    spent("100", &[("x-codex-primary-reset-at", &crate::js::to_string(reset))])
}

/// Two subscriptions, the first of which refuses with `reply`.
async fn first_refuses(reply: Reply) -> Fleet {
    let is_first = |req: &Received| token(req) == "t-codex-1";
    fleet(&["codex-1", "codex-2"], move |req| if is_first(req) { reply.clone() } else { Reply::json(200, &json!({})) })
        .await
}

// js: codex-quota-rejection.test.js:154
#[tokio::test(flavor = "local")]
async fn a_spent_subscription_is_held_for_the_retry_after_and_the_request_rotates() {
    let reset = in_six_hours();
    let fleet = first_refuses(spent_weekly(reset)).await;
    let before = now_ms();
    assert_eq!(fleet.ask(SOL).await.status, 200);
    let after = now_ms();
    assert_eq!(seen(&fleet.upstream), ["t-codex-1", "t-codex-2"]);
    let account = account(&fleet.pool, 0);
    let a = account.borrow();
    let hold = a.rate_limited_until.unwrap();
    assert_eq!(a.status, AccountStatus::Throttled);
    assert!(
        !a.paused_until.is_some_and(|until| until > now_ms()),
        "a rejection holds the account, it does not pause it"
    );
    assert!(hold >= before + 45_000.0 && hold <= after + 45_000.0, "not the reset of the window: {}", hold - before);
    assert_eq!((a.quota.unified_7d, a.quota.unified_7d_reset), (Some(1.0), Some(reset * 1000.0)));
}

// js: codex-quota-rejection.test.js:211
// js: codex-quota-rejection.test.js:240
#[tokio::test(flavor = "local")]
async fn a_lone_spent_subscription_is_not_asked_a_second_time() {
    let named = [
        ("x-codex-gpt-5-limit-name", "gpt-5"),
        ("x-codex-gpt-5-primary-used-percent", "100"),
        ("x-codex-gpt-5-primary-window-minutes", "300"),
        ("x-codex-gpt-5-secondary-used-percent", "42"),
        ("x-codex-gpt-5-secondary-window-minutes", "10080"),
    ];
    // A session window is spent for the whole account, even when it is listed under a model.
    let cases = [(spent_weekly(in_six_hours()), Some(1.0), Some(0.0)), (spent("42", &named), Some(0.42), Some(1.0))];
    for (reply, week, session) in cases {
        let fleet = fleet(&["codex-1"], move |_| reply.clone()).await;
        assert_eq!(fleet.ask(SOL).await.status, 429);
        assert_eq!(fleet.upstream.requests().len(), 1);
        assert!(!fleet.pool.is_paused(0, now_ms()));
        assert_eq!(status_of(&fleet.pool, 0), AccountStatus::Throttled);
        let quota = account(&fleet.pool, 0).borrow().quota.clone();
        assert_eq!((quota.unified_7d, quota.unified_5h.or(Some(0.0))), (week, session));
    }
}

// js: codex-quota-rejection.test.js:270
#[tokio::test(flavor = "local")]
async fn a_spent_week_of_one_model_rotates_the_request_without_holding_the_account() {
    let named = [
        ("x-codex-gpt-5-limit-name", "gpt-5"),
        ("x-codex-gpt-5-secondary-used-percent", "100"),
        ("x-codex-gpt-5-secondary-window-minutes", "10080"),
    ];
    let fleet = first_refuses(spent("50", &named)).await;
    assert_eq!(fleet.ask(SOL).await.status, 200);
    assert_eq!(seen(&fleet.upstream), ["t-codex-1", "t-codex-2"]);
    let account = account(&fleet.pool, 0);
    let a = account.borrow();
    assert_eq!((a.status, a.rate_limited_until, a.quota.unified_7d), (AccountStatus::Active, None, Some(0.5)));
    assert!(!a.paused_until.is_some_and(|until| until > now_ms()));
}
