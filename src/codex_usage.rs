//! Codex subscription usage (`src/codex-usage.js`), from an internal ChatGPT endpoint its own clients use. Kept apart
//! from the Anthropic probe, so that a credential goes only to the provider that issued it.

use serde_json::Value;

use crate::abort::AbortSignal;
use crate::account_manager::WindowReading;
use crate::account_routing::RoutingProxy;
use crate::codex_quota::{WindowBucket, window_bucket};
use crate::error::Error;
use crate::js::json::js_order;
use crate::js::{self, truthy};
use crate::oauth::UsageError;
use crate::transport::Headers;
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};

pub const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// `value.a ?? value.b ?? value.c`: the first of these keys that is neither missing nor null; else the last one as it
/// is, so that `Number()` of it still tells `null` (0) from `undefined` (NaN).
pub(crate) fn coalesce<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let found = keys.iter().filter_map(|key| value.get(key)).find(|v| !v.is_null());
    found.or_else(|| value.get(keys.last()?))
}

/// `Number(value)` where a missing one is `undefined`.
pub(crate) fn number_or_nan(value: Option<&Value>) -> f64 {
    value.map_or(f64::NAN, js::number_of)
}

/// A window's length in seconds and its reading.
fn window_reading(window: &Value) -> Option<(f64, WindowReading)> {
    if !js::is_object(window) {
        return None;
    }
    let used = number_or_nan(coalesce(window, &["used_percent", "usedPercentage", "utilization"]));
    let seconds = number_or_nan(coalesce(window, &["limit_window_seconds", "window_seconds"]));
    if !used.is_finite() || !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let reset = number_or_nan(coalesce(window, &["reset_at", "resetAt"]));
    let reset_at = (reset.is_finite() && reset > 0.0).then_some(reset * 1000.0);
    Some((seconds, WindowReading { utilization: Some(used / 100.0), reset_at }))
}

#[derive(Default)]
struct Windows {
    five_hour: Option<WindowReading>,
    seven_day: Option<WindowReading>,
}

/// The windows of a limit by their length, which is the header path's rule too; their place in the payload says
/// nothing.
fn classify(rate_limit: &Value) -> Windows {
    let windows: Vec<&Value> = match rate_limit {
        Value::Object(map) => js_order(map).into_iter().map(|(_, window)| window).collect(),
        Value::Array(list) => list.iter().collect(),
        _ => Vec::new(),
    };
    let readings: Vec<(f64, WindowReading)> = windows.into_iter().filter_map(window_reading).collect();
    let first =
        |window| readings.iter().find(|(s, _)| window_bucket(s / 60.0) == Some(window)).map(|(_, reading)| *reading);
    Windows { five_hour: first(WindowBucket::FiveHour), seven_day: first(WindowBucket::Weekly) }
}

struct ExtraLimit<'a> {
    slug: String,
    name: String,
    rate_limit: &'a Value,
}

/// The extra limits, each named from its own entry. A live subscription sends a list, whose indices name nothing;
/// older answers were an object by feature. `metered_feature` without its `codex_` is the name the headers use for the
/// same bucket.
fn additional_limits(additional: &Value) -> Vec<ExtraLimit<'_>> {
    fn limit_of(entry: &Value) -> &Value {
        if truthy(&entry["rate_limit"]) { &entry["rate_limit"] } else { entry }
    }
    match additional {
        Value::Array(list) => list
            .iter()
            .filter(|entry| js::is_object(entry))
            .filter_map(|entry| {
                let feature = entry["metered_feature"].as_str().unwrap_or("");
                let feature = feature.strip_prefix("codex_").unwrap_or(feature);
                let label = entry["limit_name"].as_str().unwrap_or("");
                let or = |a: &str, b: &str| if a.is_empty() { b.to_string() } else { a.to_string() };
                let slug = or(feature, label);
                (!slug.is_empty()).then(|| ExtraLimit { name: or(label, &slug), slug, rate_limit: limit_of(entry) })
            })
            .collect(),
        Value::Object(map) => js_order(map)
            .into_iter()
            .map(|(key, value)| ExtraLimit { slug: key.clone(), name: key.clone(), rate_limit: limit_of(value) })
            .collect(),
        _ => Vec::new(),
    }
}

/// The free rate-limit reset credits of an account.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResetCreditCounts {
    /// What it holds.
    pub available: f64,
    /// Upstream's view of how many would reset something now; `None` when it does not say.
    pub applicable: Option<f64>,
}

/// `None` when the payload says nothing usable: "none" and "not told" are different things.
fn reset_credits(raw: &Value) -> Option<ResetCreditCounts> {
    if !js::is_object(raw) {
        return None;
    }
    let available = credit_count(raw.get("available_count"))?;
    Some(ResetCreditCounts { available, applicable: credit_count(raw.get("applicable_available_count")) })
}

/// The most credits shown: the count is drawn in a column two digits wide, whatever the payload says.
const RESET_CREDIT_COUNT_MAX: f64 = 99.0;

/// A credit counter as a whole number of 0 to 99, `None` when it is not a count.
pub fn credit_count(value: Option<&Value>) -> Option<f64> {
    credit_count_of(number_or_nan(value))
}

/// `credit_count` of a number.
pub fn credit_count_of(n: f64) -> Option<f64> {
    (n.is_finite() && n >= 0.0).then(|| n.trunc().min(RESET_CREDIT_COUNT_MAX))
}

/// A weekly limit scoped to some models.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexModelLimit {
    pub slug: String,
    pub name: String,
    pub utilization: f64,
    pub reset_at: Option<f64>,
}

/// What a usage read says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexUsage {
    pub five_hour: Option<WindowReading>,
    pub seven_day: Option<WindowReading>,
    pub model_buckets: Vec<CodexModelLimit>,
    pub plan_type: Option<String>,
    pub reset_credits: Option<ResetCreditCounts>,
}

/// The `/wham/usage` payload as quota readings.
pub fn normalize_codex_usage_payload(data: &Value) -> CodexUsage {
    let shared = classify(if truthy(&data["rate_limit"]) { &data["rate_limit"] } else { &data["rate_limits"] });
    let mut model_buckets = Vec::new();
    let mut extra_five_hour: Option<WindowReading> = None;
    for extra in additional_limits(&data["additional_rate_limits"]) {
        let windows = classify(extra.rate_limit);
        // The tightest, also of a limit that states no weekly window.
        if let Some(reading) = windows.five_hour
            && extra_five_hour.is_none_or(|held| reading.utilization > held.utilization)
        {
            extra_five_hour = Some(reading);
        }
        if let Some(reading) = windows.seven_day {
            model_buckets.push(CodexModelLimit {
                slug: extra.slug,
                name: extra.name,
                utilization: reading.utilization.unwrap_or(0.0),
                reset_at: reading.reset_at,
            });
        }
    }
    CodexUsage {
        // The shared limit of a subscription may state no five-hour window; an extra limit's is then all there is to
        // learn. It never replaces a shared one: it meters the models it names, and must not bar the others.
        five_hour: shared.five_hour.or(extra_five_hour),
        seven_day: shared.seven_day,
        model_buckets,
        plan_type: Some(&data["plan_type"]).filter(|plan| truthy(plan)).map(js::string_of),
        reset_credits: reset_credits(&data["rate_limit_reset_credits"]),
    }
}

/// Read an account's usage without an inference request. `credential` and `account_id` are the account's.
pub async fn fetch_codex_usage(
    credential: &str,
    account_id: Option<&str>,
    routing: Option<&RoutingProxy>,
) -> Result<CodexUsage, UsageError> {
    let Some(account_id) = account_id.filter(|id| !id.is_empty() && !credential.is_empty()) else {
        return Err(UsageError { error: "missing Codex account identity".into(), status: None, retry_at: None });
    };
    let mut headers = Headers::from([("accept", "application/json"), ("chatgpt-account-id", account_id)]);
    headers.set("authorization", format!("Bearer {credential}"));
    let options = UpstreamOptions {
        headers,
        signal: Some(AbortSignal::timeout(10_000.0)),
        routing: routing.cloned(),
        ..UpstreamOptions::default()
    };
    let failed = |err: Error| UsageError {
        error: if err.message.is_empty() { err.name.to_string() } else { err.message.clone() },
        status: None,
        retry_at: None,
    };
    let res = proxy_fetch(CODEX_USAGE_URL, options).await.map_err(failed)?;
    if !res.ok() {
        return Err(UsageError { error: format!("HTTP {}", res.status), status: Some(res.status), retry_at: None });
    }
    Ok(normalize_codex_usage_payload(&res.json().await.map_err(failed)?))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use serde_json::json;

    use super::*;
    use crate::transport::fetch::{FetchOptions, FetchResponse, override_fetch};

    const WEEK: i64 = 604_800;
    const SESSION: i64 = 18_000;

    fn window(used: i64, seconds: i64, reset: i64) -> Value {
        json!({"used_percent": used, "limit_window_seconds": seconds, "reset_at": reset})
    }

    fn reading(utilization: f64, reset_at: f64) -> Option<WindowReading> {
        Some(WindowReading { utilization: Some(utilization), reset_at: Some(reset_at) })
    }

    fn limit(slug: &str, name: &str, utilization: f64) -> CodexModelLimit {
        CodexModelLimit { slug: slug.into(), name: name.into(), utilization, reset_at: Some(1_700_604_800_000.0) }
    }

    fn payload() -> Value {
        json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": window(25, SESSION, 1_700_000_000),
                "secondary_window": window(40, WEEK, 1_700_604_800),
            },
            "additional_rate_limits": {"code_review": {"primary_window": window(10, WEEK, 1_700_604_800)}},
        })
    }

    // js: codex-usage.test.js:16
    #[test]
    fn windows_and_model_buckets_are_read() {
        let usage = normalize_codex_usage_payload(&payload());
        assert_eq!(usage.five_hour, reading(0.25, 1_700_000_000_000.0));
        assert_eq!(usage.seven_day, reading(0.4, 1_700_604_800_000.0));
        assert_eq!(usage.model_buckets, [limit("code_review", "code_review", 0.1)]);
        assert_eq!(usage.plan_type.as_deref(), Some("pro"));
    }

    // js: codex-usage.test.js:28
    // js: codex-usage.test.js:50
    #[test]
    fn a_window_is_filed_by_its_own_length() {
        let read = |windows: Value| normalize_codex_usage_payload(&json!({"rate_limit": windows}));
        let month = window(40, 2_592_000, 1_702_000_000);
        let monthly = read(json!({"primary_window": month, "secondary_window": null}));
        assert_eq!((monthly.five_hour, monthly.seven_day), (None, None));
        assert_eq!(read(json!({"primary_window": window(40, 3600, 1_700_000_000)})).five_hour, None);
        let weekly = window(40, WEEK, 1_700_604_800);
        // A monthly window in front does not hide the weekly one.
        for windows in [
            json!({"primary_window": month, "secondary_window": weekly}),
            json!({"primary_window": weekly, "secondary_window": null}),
        ] {
            let usage = read(windows);
            assert_eq!((usage.five_hour, usage.seven_day), (None, reading(0.4, 1_700_604_800_000.0)));
        }
        // Missing numbers are no window, and a null reset is no time.
        assert_eq!(read(json!({"w": {"limit_window_seconds": WEEK}})).seven_day, None);
        let undated = read(json!({"w": {"used_percent": 1, "limit_window_seconds": WEEK, "reset_at": null}})).seven_day;
        assert_eq!(undated.unwrap().reset_at, None);
    }

    /// An extra limit as a live subscription sends it.
    fn spark(windows: Value) -> Value {
        json!({"limit_name": "GPT-5.3-Codex-Spark", "metered_feature": "codex_bengalfox", "rate_limit": windows})
    }

    // js: codex-usage.test.js:64
    // js: codex-usage.test.js:92
    #[test]
    fn a_list_of_extra_limits_is_named_from_its_entries() {
        let usage = normalize_codex_usage_payload(&json!({
            "rate_limit": {"primary_window": window(7, WEEK, 1_700_604_800)},
            "additional_rate_limits": [
                spark(json!({
                    "primary_window": window(0, SESSION, 1_700_018_000),
                    "secondary_window": window(3, WEEK, 1_700_604_800),
                })),
                {
                    "limit_name": "gpt-reserve",
                    "metered_feature": "base_model_inference",
                    "rate_limit": {"primary_window": window(1, WEEK, 1_700_604_800)},
                },
                {"rate_limit": {"primary_window": window(5, WEEK, 1_700_604_800)}},
            ],
        }));
        assert_eq!(
            usage.model_buckets,
            [limit("bengalfox", "GPT-5.3-Codex-Spark", 0.03), limit("base_model_inference", "gpt-reserve", 0.01)]
        );
    }

    // js: codex-usage.test.js:107
    // js: codex-usage.test.js:131
    // js: codex-usage.test.js:151
    #[test]
    fn an_extra_limit_fills_in_a_missing_five_hour_window_and_replaces_none() {
        let read = |shared: Value, extra: Value| {
            normalize_codex_usage_payload(&json!({"rate_limit": shared, "additional_rate_limits": [spark(extra)]}))
        };
        let weekly_only = || json!({"primary_window": window(7, WEEK, 1_700_604_800), "secondary_window": null});
        let usage = read(
            weekly_only(),
            json!({
                "primary_window": window(40, SESSION, 1_700_018_000),
                "secondary_window": window(3, WEEK, 1_700_604_800),
            }),
        );
        assert_eq!(usage.five_hour, reading(0.4, 1_700_018_000_000.0));
        assert_eq!(usage.seven_day, reading(0.07, 1_700_604_800_000.0));

        let both = json!({
            "primary_window": window(10, SESSION, 1_700_018_000),
            "secondary_window": window(7, WEEK, 1_700_604_800),
        });
        let usage = read(both, json!({"primary_window": window(99, SESSION, 1_700_099_000)}));
        assert_eq!(usage.five_hour, reading(0.1, 1_700_018_000_000.0));

        let usage = read(weekly_only(), json!({"primary_window": window(55, SESSION, 1_700_018_000)}));
        assert_eq!(usage.five_hour, reading(0.55, 1_700_018_000_000.0));
        assert!(usage.model_buckets.is_empty());
    }

    // js: codex-usage.test.js:166
    // js: codex-usage.test.js:181
    #[tokio::test(flavor = "local")]
    async fn the_read_is_scoped_to_the_account_and_keeps_the_status() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let requests = seen.clone();
        let _fetch = override_fetch(move |url, options: FetchOptions| {
            let first = requests.borrow().is_empty();
            requests.borrow_mut().push((url, options));
            async move { Ok(FetchResponse::json_body(if first { 200 } else { 401 }, &payload())) }
        });
        let usage = fetch_codex_usage("secret", Some("acct-1"), None).await.unwrap();
        assert_eq!(usage.seven_day.unwrap().utilization, Some(0.4));
        let refused = fetch_codex_usage("secret", Some("acct-1"), None).await.unwrap_err();
        assert_eq!((refused.error.as_str(), refused.status), ("HTTP 401", Some(401)));
        let nobody = fetch_codex_usage("secret", None, None).await.unwrap_err();
        assert_eq!(nobody.error, "missing Codex account identity");
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        let (url, options) = &seen[0];
        assert_eq!((url.as_str(), options.method_or_get()), (CODEX_USAGE_URL, "GET"));
        assert_eq!(options.headers.get("Authorization"), Some("Bearer secret"));
        assert_eq!(options.headers.get("ChatGPT-Account-Id"), Some("acct-1"));
    }

    // js: codex-usage.test.js:192
    // js: codex-usage.test.js:200
    // js: codex-usage.test.js:205
    // js: codex-usage.test.js:212
    #[test]
    fn reset_credits_are_small_whole_numbers_or_not_known() {
        let read = |credits: Value| {
            let mut data = payload();
            data["rate_limit_reset_credits"] = credits;
            normalize_codex_usage_payload(&data).reset_credits.map(|c| (c.available, c.applicable))
        };
        let counts = |a: Value, b: Value| read(json!({"available_count": a, "applicable_available_count": b}));
        assert_eq!(counts(json!(1), json!(0)), Some((1.0, Some(0.0))));
        assert_eq!(normalize_codex_usage_payload(&payload()).reset_credits, None);
        assert_eq!(read(json!({"available_count": "lots"})), None);
        assert_eq!(read(json!({"available_count": 2})), Some((2.0, None)));
        assert_eq!(counts(json!(1.9), json!(1.2)), Some((1.0, Some(1.0))));
        assert_eq!(counts(json!(1e9), json!(250)), Some((99.0, Some(99.0))));
        assert_eq!(counts(json!("3"), json!("0")), Some((3.0, Some(0.0))));
        for none in [json!("Infinity"), json!("NaN"), json!(-1)] {
            assert_eq!(counts(none, json!(1)), None);
        }
        assert_eq!(counts(json!(2), json!("Infinity")), Some((2.0, None)));
    }
}
