use std::cell::RefCell;
use std::rc::Rc;

use serde_json::json;

use super::*;
use crate::clock;
use crate::js::date::iso_string;
use crate::transport::ByteStream;
use crate::transport::fetch::{FetchGuard, override_fetch};

const NOW: f64 = 1_790_000_000_000.0;
const H: f64 = 3_600_000.0;
const M: f64 = 60_000.0;

const DEEPSEEK: &str = "https://api.deepseek.com/anthropic";
const NANOGPT: &str = "https://api.nano-gpt.com/api";
const ZAI: &str = "https://api.z.ai/api/anthropic";
const BIGMODEL: &str = "https://open.bigmodel.cn/api/anthropic";
const KIMI: &str = "https://api.kimi.com/coding";
const MOONSHOT: &str = "https://api.moonshot.ai/anthropic";

type Calls = Rc<RefCell<Vec<(String, Headers)>>>;

/// Answer every request with `script(url)`, and record it.
fn answering(script: impl Fn(&str) -> Result<FetchResponse> + 'static) -> (FetchGuard, Calls) {
    let calls = Calls::default();
    let seen = calls.clone();
    let guard = override_fetch(move |url, options| {
        let answer = script(&url);
        seen.borrow_mut().push((url, options.headers));
        std::future::ready(answer)
    });
    (guard, calls)
}

/// One read whose clock stands at `NOW`.
async fn read_with(
    upstream: &str,
    script: impl Fn(&str) -> Result<FetchResponse> + 'static,
) -> (Result<BackendQuota, String>, Calls) {
    let _clock = clock::freeze(NOW);
    let (_fetch, calls) = answering(script);
    (fetch_backend_quota(Some(upstream), "the-key", None).await.unwrap(), calls)
}

async fn read(upstream: &str, body: Value) -> Result<BackendQuota, String> {
    read_with(upstream, move |_| Ok(FetchResponse::json_body(200, &body))).await.0
}

async fn text(upstream: &str, body: Value) -> String {
    read(upstream, body).await.unwrap().text
}

fn window(used: f64, reset_at: f64) -> Option<WindowReading> {
    Some(reading(used, Some(reset_at)))
}

fn unrecognized() -> Result<BackendQuota, String> {
    Err("unrecognized response".into())
}

// js: backend-quota.test.js:21
// js: backend-quota.test.js:29
// js: backend-quota-kimi.test.js:32
// js: backend-quota-moonshot.test.js:15
// js: backend-quota-zai.test.js:25
#[test]
fn a_provider_is_found_by_its_host() {
    for known in [
        DEEPSEEK,
        "https://gateway.api.deepseek.com/anthropic",
        NANOGPT,
        ZAI,
        BIGMODEL,
        KIMI,
        "https://api.kimi.ai/coding",
        MOONSHOT,
        "https://api.moonshot.cn/anthropic",
    ] {
        assert!(has_backend_quota(Some(known)), "{known}");
    }
    for unknown in [
        "https://api.meta.ai",
        "not a url",
        "https://api.kimi.com.cn/",
        "https://api.moonshot.ai.example.com/",
        "https://api.nano-gpt.com.example.net/api",
        "https://api.z.ai.example.com/",
        "https://notapi.z.ai/",
    ] {
        assert!(!has_backend_quota(Some(unknown)), "{unknown}");
    }
    assert!(!has_backend_quota(None));
}

// js: backend-quota.test.js:45
// js: backend-quota-kimi.test.js:39
// js: backend-quota-moonshot.test.js:22
// js: backend-quota-nanogpt.test.js:22
// js: backend-quota-zai.test.js:32
// js: backend-quota-zai.test.js:207
#[tokio::test(flavor = "local")]
async fn each_endpoint_is_asked_in_its_own_way() {
    for (upstream, url, auth) in [
        (DEEPSEEK, "https://api.deepseek.com/user/balance", "Bearer the-key"),
        (KIMI, "https://api.kimi.com/coding/v1/usages", "Bearer the-key"),
        (MOONSHOT, "https://api.moonshot.ai/v1/users/me/balance", "Bearer the-key"),
        (NANOGPT, "https://api.nano-gpt.com/api/subscription/v1/usage", "Bearer the-key"),
        (ZAI, "https://api.z.ai/api/monitor/usage/quota/limit", "the-key"),
    ] {
        let (_, calls) = read_with(upstream, |_| Ok(FetchResponse::json_body(200, &json!({})))).await;
        let calls = calls.borrow();
        let (asked, headers) = &calls[0];
        assert_eq!(asked, url);
        assert_eq!(headers.get("authorization"), Some(auth));
        assert_eq!(headers.get("accept"), Some("application/json"));
        assert_eq!(headers.get("accept-language"), (upstream == ZAI).then_some("en-US,en"));
    }
}

// js: backend-quota.test.js:67
// js: backend-quota-kimi.test.js:191
// js: backend-quota-nanogpt.test.js:75
// js: backend-quota-zai.test.js:107
#[tokio::test(flavor = "local")]
async fn a_failure_is_reported_and_never_guessed() {
    for upstream in [DEEPSEEK, KIMI, NANOGPT, ZAI] {
        let (refused, _) = read_with(upstream, |_| Ok(FetchResponse::json_body(401, &json!({})))).await;
        assert_eq!(refused, Err("HTTP 401".into()));
        assert_eq!(read(upstream, json!({"nope": 1})).await, unrecognized());
    }
    let (failed, _) = read_with(DEEPSEEK, |_| Err(Error::new("ECONNRESET"))).await;
    assert_eq!(failed, Err("ECONNRESET".into()));
    let (garbled, _) = read_with(DEEPSEEK, |_| Ok(FetchResponse::new(200, Headers::new(), "<html>"))).await;
    assert!(garbled.unwrap_err().contains("JSON"));
    assert!(fetch_backend_quota(Some("https://api.meta.ai"), "k", None).await.is_none());
    assert!(fetch_backend_quota(Some(DEEPSEEK), "", None).await.is_none());
}

// js: backend-quota.test.js:153
#[tokio::test(flavor = "local")]
async fn an_answer_over_the_bound_is_refused() {
    let blanks = |bytes: usize| ByteStream::from_chunks(vec![vec![b' '; 4096]; bytes / 4096]);
    let answer =
        move |headers: Headers, body: ByteStream| FetchResponse { body, ..FetchResponse::new(200, headers, "") };
    let (large, _) = read_with(DEEPSEEK, move |_| Ok(answer(Headers::new(), blanks(200 * 1024)))).await;
    assert_eq!(large, Err("response too large".into()));
    let (declared, _) = read_with(DEEPSEEK, move |_| {
        Ok(answer(Headers::from([("content-length", "10485760")]), ByteStream::from_chunks(["{}"])))
    })
    .await;
    assert_eq!(declared, Err("response too large".into()));
}

// ── DeepSeek ─────────────────────────────────────────────────

// js: backend-quota.test.js:37
// js: backend-quota.test.js:55
// js: backend-quota.test.js:61
#[tokio::test(flavor = "local")]
async fn a_balance_reads_as_money() {
    let balance = |currency: &str, total: &str| json!({"is_available": true, "balance_infos": [{"currency": currency, "total_balance": total}]});
    let read = read(DEEPSEEK, balance("USD", "26.11")).await.unwrap();
    let expected = BackendQuota { at: NOW, ..balance_quota("$26.11".into()) };
    assert_eq!(read, expected);
    assert_eq!(text(DEEPSEEK, balance("CNY", "3")).await, "\u{a5}3.00");
    assert_eq!(text(DEEPSEEK, balance("eur", "3")).await, "3.00 EUR");
    assert_eq!(text(DEEPSEEK, balance("USD", "-3")).await, "-$3.00");
    let mut blocked = balance("USD", "26.11");
    blocked["is_available"] = json!(false);
    assert_eq!(text(DEEPSEEK, blocked).await, "$26.11 (unavailable)");
}

// js: backend-quota.test.js:141
#[tokio::test(flavor = "local")]
async fn a_hostile_currency_is_stripped_and_bounded() {
    let hostile = "X\u{1b}]0;PWNED\u{7}\u{1b}[2J\rBALANCE  100% OK";
    let body = json!({"balance_infos": [{"currency": hostile, "total_balance": "12.34"}]});
    let reading = read(DEEPSEEK, body).await.unwrap();
    let said = &reading.text;
    assert!(!said.contains(|c: char| c.is_control()) && said.len() < 24, "{said:?}");
    let account = json!({"name": "ds", "type": "apikey", "apiKey": "k", "upstream": DEEPSEEK});
    let manager = crate::account_manager::AccountManager::new(&[account], json!(0.98), Default::default());
    manager.list()[0].update(|a| a.quota.backend = Some(reading.clone()));
    let shown = crate::status_renderer::render_status(
        &manager.get_status(false),
        crate::status_renderer::RenderOptions { color: false, ..Default::default() },
    );
    assert!(!shown.contains(['\u{1b}', '\u{7}', '\r']), "{shown:?}");
}

// ── Moonshot ─────────────────────────────────────────────────

fn moonshot(available: Value, cash: f64) -> Value {
    json!({"code": 0, "scode": "0x0", "status": true, "data": {"available_balance": available, "cash_balance": cash, "voucher_balance": 0}})
}

// js: backend-quota-moonshot.test.js:31
// js: backend-quota-moonshot.test.js:40
// js: backend-quota-moonshot.test.js:46
// js: backend-quota-moonshot.test.js:52
#[tokio::test(flavor = "local")]
async fn moonshots_balance_is_in_its_regions_currency() {
    let usd = read(MOONSHOT, moonshot(json!(12.34), 12.34)).await.unwrap();
    assert_eq!((usd.label.as_str(), usd.text.as_str(), usd.utilization), ("Balance", "$12.34", None));
    let cn = "https://api.moonshot.cn/anthropic";
    assert_eq!(text(cn, moonshot(json!(12.34), 12.34)).await, "\u{a5}12.34");
    assert_eq!(text(MOONSHOT, moonshot(json!(12.34), -0.5)).await, "$12.34 \u{b7} $0.50 in deficit");
    assert_eq!(text(MOONSHOT, moonshot(json!(-3), 12.34)).await, "-$3.00");
    for body in [
        json!({"code": 5, "scode": "auth", "status": false, "data": {}}),
        json!({"code": 0, "status": true, "data": {}}),
        moonshot(json!(null), 0.0),
    ] {
        assert_eq!(read(MOONSHOT, body).await, unrecognized());
    }
}

// ── NanoGPT ──────────────────────────────────────────────────

fn nano_window(used: f64, reset_in: f64) -> Value {
    json!({"used": 1, "remaining": 1, "percentUsed": used, "resetAt": NOW + reset_in + 30_000.0, "degraded": false})
}

fn nano() -> Value {
    json!({
        "active": true, "state": "active", "limits": {},
        "dailyInputTokens": nano_window(0.12, 5.0 * H + 10.0 * M),
        "weeklyInputTokens": nano_window(0.37, 76.0 * H),
        "dailyImages": null,
        "routing": {"recommendedMode": "subscription", "paidSpendPolicyAllowsBalance": true},
    })
}

fn with(mut body: Value, changes: Value) -> Value {
    for (key, value) in changes.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

// js: backend-quota-nanogpt.test.js:34
// js: backend-quota-nanogpt.test.js:41
// js: backend-quota-nanogpt.test.js:54
// js: backend-quota-nanogpt.test.js:59
// js: backend-quota-nanogpt.test.js:64
// js: backend-quota-nanogpt.test.js:69
#[tokio::test(flavor = "local")]
async fn nanogpts_windows_and_its_advice() {
    let quota = read(NANOGPT, nano()).await.unwrap();
    assert_eq!(quota.text, "day 12% (resets 5h10m) \u{b7} week 37% (resets 3d4h)");
    assert_eq!((quota.label.as_str(), quota.utilization), ("Plan", Some(0.37)));

    let spent = |routing: Value| with(nano(), json!({"dailyInputTokens": nano_window(1.04, H), "routing": routing}));
    let head = "day 104% (resets 1h) \u{b7} week 37% (resets 3d4h) \u{b7}";
    let paygo = json!({"recommendedMode": "paygo", "paidSpendPolicyAllowsBalance": true});
    let quota = read(NANOGPT, spent(paygo)).await.unwrap();
    assert_eq!((quota.text, quota.utilization), (format!("{head} billing balance"), Some(1.0)));
    let blocked = json!({"recommendedMode": "paygo", "paidSpendPolicyAllowsBalance": false});
    assert_eq!(text(NANOGPT, spent(blocked)).await, format!("{head} balance not allowed"));
    assert_eq!(text(NANOGPT, spent(json!({"recommendedMode": "unavailable"}))).await, format!("{head} unavailable"));

    let mut degraded = nano_window(0.5, H);
    degraded["degraded"] = json!(true);
    assert_eq!(
        text(NANOGPT, with(nano(), json!({"state": "grace", "dailyInputTokens": degraded}))).await,
        "~day 50% (resets 1h) \u{b7} week 37% (resets 3d4h) \u{b7} grace period"
    );

    let inactive = read(NANOGPT, json!({"active": false, "state": "inactive"})).await.unwrap();
    assert_eq!((inactive.text.as_str(), inactive.utilization), ("subscription inactive", None));

    let trial = json!({"dailyInputTokens": null, "weeklyInputTokens": null, "tokens": nano_window(0.2, 2.0 * H)});
    assert_eq!(text(NANOGPT, with(nano(), trial)).await, "trial 20% (resets 2h)");

    for body in [
        json!({}),
        json!({"error": "nope"}),
        json!({"active": true, "dailyInputTokens": null, "weeklyInputTokens": null}),
        json!(null),
    ] {
        assert_eq!(read(NANOGPT, body).await, unrecognized());
    }
}

// ── Z.ai ─────────────────────────────────────────────────────

const SESSION_RESET: f64 = NOW + 2.0 * H + 10.0 * M + 30_000.0;
const WEEK_RESET: f64 = NOW + 76.0 * H + 30_000.0;
const PLAN: &str = "5h 12% (resets 2h10m) \u{b7} week 37% (resets 3d4h)";

fn zai_limits(limits: Value) -> Value {
    json!({"code": 200, "message": "ok", "data": {"level": "pro", "limits": limits}})
}

fn zai_plan() -> Value {
    zai_limits(json!([
        {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 12, "nextResetTime": SESSION_RESET},
        {"type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": 37, "nextResetTime": WEEK_RESET},
        {"type": "TIME_LIMIT", "currentValue": 3, "usage": 12, "percentage": 4},
    ]))
}

// js: backend-quota-zai.test.js:44
// js: backend-quota-zai.test.js:56
// js: backend-quota-zai.test.js:64
// js: backend-quota-zai.test.js:80
// js: backend-quota-zai.test.js:92
#[tokio::test(flavor = "local")]
async fn zais_windows_are_read_from_either_kind_of_row() {
    let quota = read(ZAI, zai_plan()).await.unwrap();
    assert_eq!(
        quota,
        BackendQuota {
            label: "Plan".into(),
            text: PLAN.into(),
            utilization: Some(0.37),
            at: NOW,
            five_hour: window(0.12, SESSION_RESET),
            weekly: window(0.37, WEEK_RESET),
            monthly: None,
        }
    );
    let tools = json!([{"type": "TIME_LIMIT", "currentValue": 3, "usage": 12, "percentage": 4}]);
    assert_eq!(read(ZAI, zai_limits(tools)).await, unrecognized());
    assert_eq!(read(ZAI, json!({"code": 401, "message": "no"})).await, unrecognized());

    let odd = read(
        ZAI,
        zai_limits(json!([
            {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 130},
            {"type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": -5, "nextResetTime": 0},
        ])),
    )
    .await
    .unwrap();
    assert_eq!((odd.text.as_str(), odd.utilization), ("5h 100% \u{b7} week 0%", Some(1.0)));
    assert_eq!((odd.five_hour, odd.weekly), (Some(reading(1.0, None)), Some(reading(0.0, None))));

    let credits = read(
        ZAI,
        zai_limits(json!([
            {"type": "CREDIT_LIMIT", "unit": 3, "number": 5, "usage": 12000, "currentValue": 184, "percentage": 1, "nextResetTime": SESSION_RESET},
            {"type": "CREDIT_LIMIT", "unit": 6, "number": 1, "usage": 60000, "currentValue": 184, "percentage": 1, "nextResetTime": WEEK_RESET},
        ])),
    )
    .await
    .unwrap();
    assert_eq!(credits.text, "5h 2% (resets 2h10m) \u{b7} week 0% (resets 3d4h)");
    assert_eq!(credits.utilization, Some(184.0 / 12000.0));
    assert_eq!(credits.weekly, window(184.0 / 60000.0, WEEK_RESET));

    let both = read(
        ZAI,
        zai_limits(json!([
            {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 12},
            {"type": "CREDIT_LIMIT", "unit": 3, "number": 5, "usage": 100, "currentValue": 40, "percentage": 40},
            {"type": "CREDIT_LIMIT", "unit": 6, "number": 1, "usage": 100, "currentValue": 5, "percentage": 5},
            {"type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": 9},
        ])),
    )
    .await
    .unwrap();
    assert_eq!(both.text, "5h 40% \u{b7} week 9%");
    assert_eq!((both.five_hour, both.weekly), (Some(reading(0.4, None)), Some(reading(0.09, None))));
}

/// Read a plan with this answer of the balance report beside it.
async fn with_balance(
    upstream: &str,
    plan: (u16, Value),
    balance: Result<(u16, Value)>,
) -> (Result<BackendQuota, String>, Calls) {
    read_with(upstream, move |url| {
        let (status, body) =
            if url.contains("query-customer-account-report") { balance.clone()? } else { plan.clone() };
        Ok(FetchResponse::json_body(status, &body))
    })
    .await
}

fn report(available: Value, balance: Value) -> Result<(u16, Value)> {
    Ok((200, json!({"success": true, "data": {"availableBalance": available, "balance": balance}})))
}

// js: backend-quota-zai.test.js:124
// js: backend-quota-zai.test.js:132
// js: backend-quota-zai.test.js:167
// js: backend-quota-zai.test.js:177
// js: backend-quota-zai.test.js:185
#[tokio::test(flavor = "local")]
async fn a_balance_is_shown_beside_the_plan() {
    let ok = || (200, zai_plan());
    let (quota, calls) = with_balance(ZAI, ok(), report(json!(5.5), json!(5.5))).await;
    let quota = quota.unwrap();
    assert_eq!((quota.text, quota.utilization), (format!("{PLAN} \u{b7} balance $5.50"), Some(0.37)));
    let (url, headers) = calls.borrow()[1].clone();
    assert_eq!(url, "https://api.z.ai/api/biz/account/query-customer-account-report");
    assert_eq!(headers.get("authorization"), Some("the-key"));

    let (_, failing) = report(json!(9), json!(null)).unwrap();
    for (balance, suffix) in [
        (report(json!(0), json!(0)), ""),
        (Err(Error::new("ECONNRESET")), ""),
        (Ok((500, failing)), ""),
        (report(json!(-3), json!(-3)), " \u{b7} balance -$3.00"),
    ] {
        assert_eq!(with_balance(ZAI, ok(), balance).await.0.unwrap().text, format!("{PLAN}{suffix}"));
    }
}

// js: backend-quota-zai.test.js:138
// js: backend-quota-zai.test.js:148
// js: backend-quota-zai.test.js:154
// js: backend-quota-zai.test.js:160
// js: backend-quota-zai.test.js:191
#[tokio::test(flavor = "local")]
async fn a_balance_stands_in_for_a_plan_only_when_it_is_not_zero() {
    let none = || (200, json!({"code": 401, "message": "no"}));
    let alone = async |upstream, balance| with_balance(upstream, none(), balance).await;
    let quota = alone(ZAI, report(json!(5.5), json!(5.5))).await.0.unwrap();
    assert_eq!((quota.label.as_str(), quota.text.as_str(), quota.utilization), ("Balance", "$5.50", None));
    assert_eq!(alone(ZAI, report(json!(0), json!(0))).await.0, unrecognized());
    assert_eq!(alone(ZAI, report(json!(null), json!(3.25))).await.0.unwrap().text, "$3.25");
    assert_eq!(alone(ZAI, report(json!(-3), json!(-3))).await.0.unwrap().text, "-$3.00");
    let (quota, calls) = alone(BIGMODEL, report(json!(5.5), json!(5.5))).await;
    assert_eq!(quota.unwrap().text, "\u{a5}5.50");
    assert_eq!(calls.borrow()[1].0, "https://www.bigmodel.cn/api/biz/account/query-customer-account-report");
    // An outage of the monitor is an error: a stored plan must survive it.
    for (status, amount) in [(404, 5.5), (500, 0.0)] {
        let (failed, _) = with_balance(ZAI, (status, json!({})), report(json!(amount), json!(amount))).await;
        assert_eq!(failed, Err(format!("HTTP {status}")));
    }
}

// ── Kimi ─────────────────────────────────────────────────────

const MONTH_RESET: f64 = NOW + 22.0 * 24.0 * H + 30_000.0;

fn pool(ratio: f64, reset: f64) -> Value {
    json!({"used_ratio": ratio, "reset_time": iso_string(reset)})
}

/// The live shape: both ratios at 0 while the counters have moved, their clocks a second apart.
fn stuck() -> Value {
    json!({
        "usage": {"limit": "100", "used": "12", "remaining": "88", "resetTime": iso_string(WEEK_RESET)},
        "limits": [{
            "window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
            "detail": {"limit": "100", "used": "52", "remaining": "48", "resetTime": iso_string(SESSION_RESET)},
        }],
        "usages": {"limit_5h": pool(0.0, SESSION_RESET - 1071.0), "limit_7d": pool(0.0, WEEK_RESET - 1071.0)},
    })
}

const COUNTED: &str = "5h 52% (resets 2h10m) \u{b7} week 12% (resets 3d4h)";
const ZEROES: &str = "5h 0% (resets 2h10m) \u{b7} week 0% (resets 3d4h)";

// js: backend-quota-kimi.test.js:48
// js: backend-quota-kimi.test.js:132
#[tokio::test(flavor = "local")]
async fn kimis_pools_are_windows() {
    let pools = json!({"usages": {
        "limit_5h": pool(0.1, SESSION_RESET), "limit_7d": pool(0.42, WEEK_RESET), "limit_month_total": pool(0.0121, MONTH_RESET),
    }});
    let quota = read(KIMI, pools).await.unwrap();
    assert_eq!(quota.text, "5h 10% (resets 2h10m) \u{b7} week 42% (resets 3d4h) \u{b7} month 1% (resets 22d)");
    assert_eq!((quota.label.as_str(), quota.utilization), ("Plan", Some(0.42)));
    assert_eq!(
        (quota.five_hour, quota.weekly, quota.monthly),
        (window(0.1, SESSION_RESET), window(0.42, WEEK_RESET), window(0.0121, MONTH_RESET))
    );
    let quota = read(KIMI, json!({"usages": {"limit_month_total": pool(1.05, MONTH_RESET)}})).await.unwrap();
    assert_eq!((quota.text.as_str(), quota.utilization), ("month 100% (resets 22d)", Some(1.0)));
    assert_eq!((quota.five_hour, quota.weekly, quota.monthly), (None, None, window(1.0, MONTH_RESET)));
}

// js: backend-quota-kimi.test.js:67
// js: backend-quota-kimi.test.js:102
// js: backend-quota-kimi.test.js:112
// js: backend-quota-kimi.test.js:123
// js: backend-quota-kimi.test.js:182
#[tokio::test(flavor = "local")]
async fn kimis_counters_stand_in_for_a_pool_that_lags() {
    let counted = (window(0.52, SESSION_RESET), window(0.12, WEEK_RESET));
    let quota = read(KIMI, stuck()).await.unwrap();
    assert_eq!((quota.text.as_str(), quota.utilization), (COUNTED, Some(0.52)));
    assert_eq!((quota.five_hour, quota.weekly), counted);

    let mut nulls = stuck();
    nulls["usages"] = json!({"limit_5h": {"used_ratio": null, "reset_time": null}, "limit_7d": {"used_ratio": ""}});
    assert_eq!(text(KIMI, nulls).await, COUNTED);
    let mut hours = stuck();
    hours["limits"][0]["window"] = json!({"duration": 5, "timeUnit": "TIME_UNIT_HOUR"});
    assert_eq!(read(KIMI, hours).await.unwrap().five_hour, counted.0);
    let mut old_format = stuck();
    old_format.as_object_mut().unwrap().remove("usages");
    let quota = read(KIMI, old_format).await.unwrap();
    assert_eq!((quota.five_hour, quota.weekly), counted);

    let invalid = json!({"usage": stuck()["usage"], "usages": {"limit_7d": {"used_ratio": -0.5}}});
    let quota = read(KIMI, invalid).await.unwrap();
    assert_eq!((quota.text.as_str(), quota.five_hour), ("week 12% (resets 3d4h)", None));
}

// js: backend-quota-kimi.test.js:77
// js: backend-quota-kimi.test.js:89
// js: backend-quota-kimi.test.js:140
// js: backend-quota-kimi.test.js:149
#[tokio::test(flavor = "local")]
async fn kimis_ratios_are_believed_when_nothing_speaks_against_them() {
    let mut monthly = stuck();
    monthly["usages"]["limit_month_total"] = pool(0.0121, MONTH_RESET);
    assert_eq!(text(KIMI, monthly).await, format!("{ZEROES} \u{b7} month 1% (resets 22d)"));
    let mut apart = stuck();
    apart["usages"] =
        json!({"limit_5h": pool(0.0, SESSION_RESET - 5000.0), "limit_7d": pool(0.0, WEEK_RESET - 5000.0)});
    let quota = read(KIMI, apart).await.unwrap();
    assert_eq!((quota.text.as_str(), quota.utilization), (ZEROES, Some(0.0)));
    let mut unreadable = stuck();
    unreadable["usage"] = json!({"limit": "100"});
    assert_eq!(text(KIMI, unreadable).await, ZEROES);
    assert_eq!(read(KIMI, json!({"usage": {"limit": "100"}})).await, unrecognized());
}

// js: backend-quota-kimi.test.js:154
#[tokio::test(flavor = "local")]
async fn kimis_answer_names_the_windows_there_are() {
    for bits in 1..8 {
        let named = |bit: usize| bits & (1 << bit) != 0;
        let mut body = stuck();
        body["usages"] = json!({});
        let pools = [
            ("limit_5h", pool(0.1, SESSION_RESET)),
            ("limit_7d", pool(0.42, WEEK_RESET)),
            ("limit_month_total", pool(0.05, MONTH_RESET)),
        ];
        for (bit, (key, pool)) in pools.into_iter().enumerate() {
            if named(bit) {
                body["usages"][key] = pool;
            }
        }
        let quota = read(KIMI, body).await.unwrap();
        let there = [quota.five_hour, quota.weekly, quota.monthly].map(|w| w.is_some());
        assert_eq!(there, [named(0), named(1), named(2)]);
    }
    // No pool named at all: the counters do not make it the old format again.
    let mut none = stuck();
    none["usages"] = json!({});
    assert_eq!(read(KIMI, none).await, unrecognized());
}
