//! A model family the account's plan wants usage credits for: another account serves it, and when all of them refuse,
//! one is asked again per request.

use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_manager::FamilyRefusal;
use crate::env;
use crate::js::stringify;
use crate::status_renderer::{RenderOptions, render_status};
use crate::tui::columns::barred_families;

const FABLE: &str = "claude-fable-5-2";
const OPUS: &str = "claude-opus-4-6";
const MESSAGES: &str = "/v1/messages";
const TO_A: &str = "/tc-acct/a/v1/messages";

/// The refusal upstream answers with; a null in the arguments leaves the field out.
fn refusal(details: Value, error: Value) -> Value {
    let put = |mut base: Value, extra: Value| {
        for (key, value) in extra.as_object().unwrap() {
            if value.is_null() {
                base.as_object_mut().unwrap().remove(key);
            } else {
                base[key] = value.clone();
            }
        }
        base
    };
    let base = json!({"error_code": "credits_required", "can_user_purchase_credits": true,
        "has_chargeable_saved_payment_method": true, "disabled_reason": "org_level_disabled",
        "exhausted_included_allowance": false, "model": FABLE, "model_display_name": "Fable",
        "notice": {"title": "Fable requires usage credits",
            "text": "Buy usage credits to keep using Fable or switch models to continue this chat.",
            "cta": {"copy": "Buy credits", "intent": "buy_credit", "redirect_hint": null}, "is_dismissible": true}});
    let base = json!({"type": "rate_limit_error", "message": "Usage credits are required for this model.",
        "details": put(base, details)});
    json!({"type": "error", "error": put(base, error), "request_id": "req_test"})
}

fn plain_refusal() -> Value {
    refusal(json!({}), json!({}))
}

const NO_RETRY: &[(&str, &str)] = &[("x-should-retry", "false"), ("request-id", "req_test")];

fn refused() -> Option<Reply> {
    Some(Reply::json_with(429, NO_RETRY, &plain_refusal()))
}

/// What the upstream is asked: the account, the model and the model of the advisor.
struct Asked {
    account: String,
    model: String,
    advisor: Option<String>,
}

impl Asked {
    fn is(&self, account: &str, model: &str) -> bool {
        self.account == account && self.model == model
    }
}

fn fable_on_a(asked: &Asked) -> Option<Reply> {
    if asked.is("a", FABLE) { refused() } else { None }
}

struct Fleet {
    upstream: FakeUpstream,
    pool: Rc<AccountManager>,
    proxy: Proxy,
}

impl Fleet {
    /// Logins with these names; what `refuses` leaves to them is served.
    async fn start(names: &[&str], refuses: impl Fn(&Asked) -> Option<Reply> + 'static) -> Self {
        Self::refreshing(names, None, refuses).await
    }

    async fn refreshing(
        names: &[&str],
        refresh_fn: Option<RefreshFn>,
        refuses: impl Fn(&Asked) -> Option<Reply> + 'static,
    ) -> Self {
        let upstream = FakeUpstream::start(move |req| {
            let (body, text) = (req.json(), |v: &Value| v.as_str().map(str::to_string));
            let account = token(req).trim_start_matches("t-").to_string();
            let served = Reply::json(200, &json!({"served": account}));
            let advisor = text(&body["tools"][0]["model"]);
            refuses(&Asked { account, model: text(&body["model"]).unwrap(), advisor }).unwrap_or(served)
        })
        .await;
        let accounts = names.iter().map(|name| oauth(name, json!({}))).collect();
        let pool = pool_with(accounts, ManagerOptions { refresh_fn, ..ManagerOptions::default() });
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        Self { upstream, pool, proxy }
    }

    async fn post(&self, path: &str, model: &str) -> RawResponse {
        self.proxy.post(path, &[], &json!({"model": model, "messages": []})).await
    }

    async fn ask(&self, model: &str) -> RawResponse {
        self.post(MESSAGES, model).await
    }

    /// Who served a request for `model`.
    async fn server(&self, model: &str) -> String {
        served(&self.ask(model).await)
    }

    async fn advised(&self) -> RawResponse {
        let tools = json!([{"type": "advisor_20260301", "name": "advisor", "model": FABLE}]);
        self.proxy.post(MESSAGES, &[], &json!({"model": OPUS, "messages": [], "tools": tools})).await
    }

    /// `(account, model)` of every request after the first `from`.
    fn asked_since(&self, from: usize) -> Vec<(String, String)> {
        let requests = self.upstream.requests();
        let one = |req: &Received| {
            (token(req).trim_start_matches("t-").to_string(), req.json()["model"].as_str().unwrap().to_string())
        };
        requests[from..].iter().map(one).collect()
    }

    fn reason(&self, index: i64, model: &str) -> Option<&'static str> {
        self.pool.unavailable_reason(&account(&self.pool, index), Some(model), None)
    }

    fn held(&self, index: i64, model: &str) -> Option<FamilyRefusal> {
        self.pool.family_refusal(&account(&self.pool, index), Some(model))
    }

    /// Let the pool rest on its first account again.
    fn rest_on_a(&self) {
        self.pool.current_index.set(0);
    }
}

fn served(response: &RawResponse) -> String {
    assert_eq!(response.status, 200, "{}", response.text());
    response.json()["served"].as_str().unwrap().to_string()
}

fn asked(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(account, model)| ((*account).to_string(), (*model).to_string())).collect()
}

fn retry_after(response: &RawResponse) -> f64 {
    assert_eq!(response.status, 429);
    response.header("retry-after").unwrap().parse().unwrap()
}

// js: credits-required-failover.test.js:120
#[tokio::test(flavor = "local")]
async fn a_family_refused_for_credits_is_served_by_another_account() {
    let variants: [&[(&str, &str)]; 5] = [
        NO_RETRY,
        &[],
        &[
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.1"),
        ],
        &[("anthropic-ratelimit-unified-status", "rejected")],
        &[
            ("x-should-retry", "false"),
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.2"),
        ],
    ];
    for headers in variants {
        let fleet = Fleet::start(&["a", "b"], move |asked| {
            asked.is("a", FABLE).then(|| Reply::json_with(429, headers, &plain_refusal()))
        })
        .await;
        assert_eq!(fleet.server(FABLE).await, "b", "{headers:?}");
        assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE), ("b", FABLE)]));
        let held = fleet.held(0, FABLE).unwrap();
        assert_eq!(held.reason, "not-in-plan");
        assert!(held.until.unwrap() > now_ms() + 23.0 * HOUR);
        assert!(!fleet.pool.is_paused(0, now_ms()));
        assert_eq!((fleet.reason(0, FABLE), fleet.reason(0, OPUS)), (Some("credits-required"), None));
    }
}

// js: credits-required-failover.test.js:136
#[tokio::test(flavor = "local")]
async fn a_402_with_the_credits_code_is_about_the_family_and_not_about_billing() {
    let fleet = Fleet::start(&["a", "b"], |asked| {
        let quota = [
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-utilization", "1"),
        ];
        let body = refusal(json!({}), json!({"type": "billing_error"}));
        asked.is("a", FABLE).then(|| Reply::json_with(402, &[NO_RETRY, &quota[..]].concat(), &body))
    })
    .await;
    assert_eq!(fleet.server(FABLE).await, "b");
    assert_eq!(fleet.reason(0, FABLE), Some("credits-required"));
    fleet.rest_on_a();
    assert_eq!(fleet.server(OPUS).await, "a");
    assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE), ("b", FABLE), ("a", OPUS)]));
}

// js: credits-required-failover.test.js:149
// js: credits-required-failover.test.js:161
#[tokio::test(flavor = "local")]
async fn a_shared_window_that_is_spent_is_the_quotas_affair() {
    for message in [None, Some("Usage credits are required for fast mode.")] {
        let fleet = Fleet::start(&["a", "b"], move |asked| {
            let headers = [
                ("x-should-retry", "false"),
                ("retry-after", "300"),
                ("anthropic-ratelimit-unified-7d-status", "rejected"),
                ("anthropic-ratelimit-unified-7d-utilization", "1"),
            ];
            let error = message.map_or(json!({}), |message| json!({"message": message}));
            (asked.account == "a").then(|| Reply::json_with(429, &headers, &refusal(json!({}), error)))
        })
        .await;
        assert_eq!(fleet.server(FABLE).await, "b");
        assert_eq!(fleet.reason(0, OPUS), Some("throttled"));
        assert_ne!((message.is_some(), fleet.reason(0, FABLE)), (true, Some("credits-required")));
        assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE), ("b", FABLE)]));
    }
}

// js: credits-required-failover.test.js:183
#[tokio::test(flavor = "local")]
async fn a_refusal_that_is_not_about_the_family_is_the_clients_alone() {
    let option = |what: &str| json!({"message": format!("Usage credits are required for {what}.")});
    for body in [
        refusal(json!({"error_code": null}), json!({})),
        refusal(json!({"model": null}), json!({"message": "You must buy usage credits."})),
        refusal(json!({}), option("fast mode")),
        refusal(json!({}), option("long context")),
        refusal(json!({}), option("1M context")),
        refusal(json!({}), option("priority tier")),
    ] {
        let (text, first) = (stringify(&body), std::cell::Cell::new(true));
        let fleet = Fleet::start(&["a", "b"], move |_| {
            let headers = [("anthropic-ratelimit-unified-status", "rejected")];
            first.replace(false).then(|| Reply::json_with(429, &headers, &body))
        })
        .await;
        let answer = fleet.ask(FABLE).await;
        assert_eq!((answer.status, answer.text()), (429, text));
        fleet.rest_on_a();
        assert_eq!(fleet.server(FABLE).await, "a");
        assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE), ("a", FABLE)]));
    }
}

// js: credits-required-failover.test.js:200
#[tokio::test(flavor = "local")]
async fn the_next_request_for_the_family_skips_the_account_and_others_do_not() {
    let fleet = Fleet::start(&["a", "b"], fable_on_a).await;
    assert_eq!(fleet.ask(FABLE).await.status, 200);
    fleet.rest_on_a();
    assert_eq!(fleet.ask(FABLE).await.status, 200);
    fleet.pool.mark_rate_limited(1, 600.0);
    assert_eq!(fleet.server(OPUS).await, "a");
    assert_eq!(fleet.asked_since(2), asked(&[("b", FABLE), ("a", OPUS)]));
}

// ── When every account is held ───────────────────────────────

// js: credits-required-failover.test.js:218
#[tokio::test(flavor = "local")]
async fn a_request_that_finds_every_account_held_asks_the_oldest_again() {
    let body = |call: usize| {
        refusal(json!({}), json!({"message": format!("Usage credits are required for this model. (call {call})")}))
    };
    let calls = std::cell::Cell::new(0);
    let fleet = Fleet::start(&["a", "b"], move |_| {
        calls.set(calls.get() + 1);
        let call = calls.get();
        let id = format!("req_{call}");
        let headers = [("x-should-retry", "false"), ("request-id", id.as_str())];
        (call <= 4).then(|| Reply::json_with(if call == 4 { 403 } else { 429 }, &headers, &body(call)))
    })
    .await;
    for (call, id) in [(2, "req_2"), (3, "req_3")] {
        let answer = fleet.ask(FABLE).await;
        assert_eq!((answer.status, answer.text()), (429, stringify(&body(call))));
        assert_eq!(answer.header("request-id").as_deref(), Some(id));
        assert_eq!(answer.header("x-should-retry").as_deref(), Some("false"));
    }
    let forbidden = fleet.ask(FABLE).await;
    assert!(retry_after(&forbidden) > 0.0, "a second try never relays a 403");
    assert_eq!(fleet.server(FABLE).await, "a");
    // Each refusal moves its account to the back of the order.
    assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE), ("b", FABLE), ("a", FABLE), ("b", FABLE), ("a", FABLE)]));
    assert_eq!(fleet.reason(0, FABLE), None);
}

// js: credits-required-failover.test.js:255
#[tokio::test(flavor = "local")]
async fn a_second_try_that_fails_otherwise_gives_the_holds_wait_and_its_place() {
    let not_allowed = json!({"error": {"message": "OAuth authentication is currently not allowed for this organization.",
        "details": {"error_code": "oauth_not_allowed_for_organization"}}});
    for (status, error) in [
        (401, json!({"error": {"message": "Invalid OAuth token."}})),
        (403, not_allowed),
        (503, json!({"error": {"message": "Service unavailable."}})),
        (429, json!({"error": {"message": "Rate limited."}})),
    ] {
        let held = Rc::new(std::cell::Cell::new(false));
        let (all_held, error) = (held.clone(), merged(json!({"type": "error"}), error));
        let fleet = Fleet::start(&["a", "b"], move |asked| {
            if !all_held.get() {
                let body = refusal(json!({"exhausted_included_allowance": true}), json!({}));
                return Some(Reply::json_with(429, NO_RETRY, &body));
            }
            let limited = [("x-should-retry", "true"), ("retry-after", "5")];
            let headers = if status == 429 { &limited[..] } else { NO_RETRY };
            (asked.account == "a").then(|| Reply::json_with(status, headers, &error))
        })
        .await;
        account(&fleet.pool, 0).update(|a| a.refresh_token = None);
        assert_eq!(fleet.ask(FABLE).await.status, 429);
        held.set(true);
        let wait = retry_after(&fleet.ask(FABLE).await);
        assert!(wait > 3000.0 && wait <= 3600.0, "{status}: the hold is an hour, not {wait}s");
        match status {
            401 => {
                let code = account(&fleet.pool, 0).borrow().error_reason.as_ref().map(|e| e.code.clone());
                assert_eq!(code.as_deref(), Some("credential_rejected"));
            }
            403 => assert_eq!(fleet.reason(0, OPUS), Some("entitlement")),
            429 => assert!(fleet.pool.is_paused(0, now_ms())),
            _ => {}
        }
        assert_eq!(fleet.server(FABLE).await, "b", "{status}");
        assert_eq!(fleet.asked_since(2), asked(&[("a", FABLE), ("b", FABLE)]));
    }
}

// js: credits-required-failover.test.js:284
#[tokio::test(flavor = "local")]
async fn a_401_to_a_second_try_renews_the_token_and_sends_nothing_more() {
    let held = Rc::new(std::cell::Cell::new(false));
    let all_held = held.clone();
    let renew = refreshing(|_| Ok(tokens("t-a-fresh", "r-fresh")));
    let fleet = Fleet::refreshing(&["a", "b"], renew, move |asked| {
        if !all_held.get() {
            return refused();
        }
        (asked.account == "a").then(|| Reply::json(401, &json!({})))
    })
    .await;
    assert_eq!(fleet.ask(FABLE).await.status, 429);
    held.set(true);
    assert!(retry_after(&fleet.ask(FABLE).await) > 0.0);
    assert_eq!(account(&fleet.pool, 0).borrow().credential, "t-a-fresh");
    assert_eq!(fleet.asked_since(2), asked(&[("a", FABLE)]));
}

// ── The end of a hold ────────────────────────────────────────

// js: credits-required-failover.test.js:301
#[tokio::test(flavor = "local")]
async fn a_served_request_lifts_the_hold() {
    let refusing = Rc::new(std::cell::Cell::new(true));
    let refuses = refusing.clone();
    let fleet = Fleet::start(&["a", "b"], move |asked| if refuses.get() { fable_on_a(asked) } else { None }).await;
    assert_eq!(fleet.ask(FABLE).await.status, 200);
    account(&fleet.pool, 0).update(|a| a.family_refusals[0].until = Some(now_ms() - 1.0));
    refusing.set(false);
    fleet.pool.mark_rate_limited(1, 600.0);
    assert_eq!(fleet.server(FABLE).await, "a");
    assert_eq!(fleet.asked_since(2), asked(&[("a", FABLE)]));
    assert!(fleet.held(0, FABLE).is_none());
}

// js: credits-required-failover.test.js:317
#[tokio::test(flavor = "local")]
async fn an_answer_to_a_request_sent_before_the_refusal_lifts_nothing() {
    let finish = Gate::new();
    let (gate, first) = (finish.clone(), std::cell::Cell::new(true));
    let fleet = Fleet::start(&["a", "b"], move |asked| {
        if !asked.is("a", FABLE) {
            return None;
        }
        if first.replace(false) { Some(late(&gate, &json!({"served": "a"}))) } else { refused() }
    })
    .await;
    let meanwhile = async {
        fleet.upstream.received(1).await;
        assert_eq!(fleet.post(TO_A, FABLE).await.json(), plain_refusal());
        finish.open();
    };
    let (pending, ()) = tokio::join!(fleet.server(FABLE), meanwhile);
    assert_eq!(pending, "a");
    fleet.rest_on_a();
    assert_eq!(fleet.server(FABLE).await, "b");
    assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE), ("a", FABLE), ("b", FABLE)]));
}

// js: credits-required-failover.test.js:341
#[tokio::test(flavor = "local")]
async fn a_refusal_of_the_advisors_family_does_not_bar_the_main_model() {
    let fleet = Fleet::start(&["a", "b"], |asked| {
        if asked.account == "a" && asked.advisor.as_deref() == Some(FABLE) { refused() } else { None }
    })
    .await;
    fleet.pool.set_advisor_eligibility(&json!("prefer"));
    assert_eq!(served(&fleet.advised().await), "b");
    fleet.rest_on_a();
    assert_eq!(served(&fleet.advised().await), "b");
    fleet.rest_on_a();
    assert_eq!(fleet.server(OPUS).await, "a");
    assert_eq!(fleet.asked_since(0), asked(&[("a", OPUS), ("b", OPUS), ("b", OPUS), ("a", OPUS)]));
}

// ── A pin and a conversation ─────────────────────────────────

// js: credits-required-failover.test.js:354
#[tokio::test(flavor = "local")]
async fn a_pin_gets_upstreams_refusal_even_from_an_account_out_of_service() {
    let fleet = Fleet::start(&["a"], fable_on_a).await;
    fleet.pool.set_cordoned(0, true);
    account(&fleet.pool, 0).update(|a| a.disabled = true);
    let answer = fleet.post(TO_A, FABLE).await;
    assert_eq!((answer.status, answer.text()), (429, stringify(&plain_refusal())));
    assert_eq!(answer.header("request-id").as_deref(), Some("req_test"));
    assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE)]));
    assert_eq!(fleet.held(0, FABLE).unwrap().reason, "not-in-plan");
}

// js: credits-required-failover.test.js:367
#[tokio::test(flavor = "local")]
async fn a_conversation_asks_its_own_cordoned_account_again() {
    let refusing = Rc::new(std::cell::Cell::new(false));
    let refuses = refusing.clone();
    let fleet = Fleet::start(&["a"], move |_| if refuses.get() { refused() } else { None }).await;
    let ask = || async { fleet.proxy.turn("existing-conversation", &json!({"model": FABLE, "messages": []})).await };
    assert_eq!(served(&ask().await), "a");
    fleet.pool.set_cordoned(0, true);
    refusing.set(true);
    let answer = ask().await;
    assert_eq!((answer.status, answer.text()), (429, stringify(&plain_refusal())));
    refusing.set(false);
    assert_eq!(served(&ask().await), "a");
    assert_eq!(fleet.asked_since(0).len(), 3);
}

// js: credits-required-failover.test.js:383
#[tokio::test(flavor = "local")]
async fn a_pin_to_the_refusing_account_reaches_upstream_and_stays() {
    let refusing = Rc::new(std::cell::Cell::new(true));
    let refuses = refusing.clone();
    let fleet = Fleet::start(&["a", "b"], move |asked| if refuses.get() { fable_on_a(asked) } else { None }).await;
    let answer = fleet.post(TO_A, FABLE).await;
    assert_eq!((answer.status, answer.text()), (429, stringify(&plain_refusal())));
    assert_eq!(fleet.asked_since(0), asked(&[("a", FABLE)]));
    assert_eq!(fleet.held(0, FABLE).unwrap().count, 1);
    refusing.set(false);
    assert_eq!(served(&fleet.post(TO_A, FABLE).await), "a");
    assert!(fleet.held(0, FABLE).is_none());
}

// js: credits-required-failover.test.js:398
#[tokio::test(flavor = "local")]
async fn a_refusal_of_fast_mode_is_relayed_and_holds_nothing() {
    let body = error("rate_limit_error", "Usage credits are required for fast mode.");
    let text = stringify(&body);
    let fleet = Fleet::start(&["a", "b"], move |_| Some(Reply::json_with(429, NO_RETRY, &body))).await;
    let answer = fleet.ask("claude-fast").await;
    assert_eq!((answer.status, answer.text()), (429, text));
    assert_eq!(fleet.asked_since(0), asked(&[("a", "claude-fast")]));
    assert!(fleet.held(0, "claude-fast").is_none());
}

// js: credits-required-failover.test.js:408
#[tokio::test(flavor = "local")]
async fn the_wait_is_the_quotas_when_the_other_account_lacks_the_advisor() {
    let fleet = Fleet::start(&["a", "b"], fable_on_a).await;
    assert_eq!(fleet.server(FABLE).await, "b");
    fleet.pool.mark_rate_limited(1, 600.0);
    let wait = retry_after(&fleet.advised().await);
    assert!(wait > 300.0 && wait <= 600.0, "{wait}");
    assert_eq!(fleet.asked_since(2), []);
}

// js: credits-required-failover.test.js:421
#[tokio::test(flavor = "local")]
async fn an_error_body_that_goes_silent_is_given_up() {
    let _env = env::scoped(&[("TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS", Some("100"))]);
    let stalls = std::cell::Cell::new(true);
    let fleet = Fleet::start(&["a"], move |_| {
        let headers = [("content-type", "application/json"), ("anthropic-ratelimit-unified-status", "rejected")];
        stalls.replace(false).then(|| Reply::chunked(429, &headers).chunk(stringify(&plain_refusal())).stall())
    })
    .await;
    let body = stringify(&json!({"model": FABLE, "messages": []}));
    assert!(fleet.proxy.try_send("POST", MESSAGES, &[], body.as_bytes()).await.is_none(), "no answer to pass on");
    fleet.upstream.all_closed().await;
    assert_eq!(fleet.reason(0, FABLE), None);
    assert_eq!(fleet.server(FABLE).await, "a");
}

// js: credits-required-failover.test.js:487
#[test]
fn a_refusal_survives_a_restart_and_is_shown() {
    let fresh = || pool(json!([oauth("a", json!({"accountUuid": "u-a"}))]));
    let before = fresh();
    before.mark_family_refused(0, Some(FABLE), "not-in-plan", Some("Usage credits are required for this model."));
    let restarted = fresh();
    restarted.restore_quota_state(&crate::js::parse(&stringify(&before.export_quota_state())).unwrap());
    let reason = |model| restarted.unavailable_reason(&account(&restarted, 0), Some(model), None);
    assert_eq!((reason(FABLE), reason(OPUS)), (Some("credits-required"), None));
    let status = restarted.get_status(false);
    let row = &status["accounts"][0];
    assert_eq!(
        (&row["familyRefusals"][0]["family"], &row["familyRefusals"][0]["reason"]),
        (&json!("fable"), &json!("not-in-plan"))
    );
    let text = render_status(&status, RenderOptions { color: false, now: now_ms() });
    assert!(text.contains("Fable not in plan (usage credits required; re-check in "), "{text}");
    assert_eq!(barred_families(row, |_| 1.0, now_ms()), ["Fable"]);
}
