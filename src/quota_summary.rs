//! The quota payload shared by the control endpoint and status clients (`src/quota-summary.js`).

use serde_json::{Map, Value, json};

use crate::account_manager::{Account, Quota, WindowReading};
use crate::clock::now_ms;
use crate::js;

/// A subscription's quota capacity relative to a Claude Pro account.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaTier {
    pub rate_limit_tier: Option<String>,
    pub seat_tier: Option<String>,
    pub weight: Option<f64>,
}

impl QuotaTier {
    pub fn to_json(&self) -> Value {
        json!({
            "rateLimitTier": self.rate_limit_tier,
            "seatTier": self.seat_tier,
            "weight": self.weight.map_or(Value::Null, js::value::number),
        })
    }
}

pub fn quota_tier(account: &Account) -> QuotaTier {
    let stated = |v: &Option<String>| v.as_ref().filter(|s| !s.is_empty()).cloned();
    let rate_limit_tier = stated(&account.rate_limit_tier);
    let seat_tier = stated(&account.seat_tier);
    let rate = rate_limit_tier.as_deref().unwrap_or("").to_lowercase();
    let seat = seat_tier.as_deref().unwrap_or("").to_lowercase();
    // Ultra is the plan Max 20x was renamed to, at the same weekly limit.
    let weight = if rate.contains("20x") || rate.contains("x20") || rate.contains("ultra") || seat == "team_tier_2" {
        Some(20.0)
    } else if rate.contains("5x") || rate.contains("x5") || seat == "team_tier_1" {
        Some(5.0)
    } else if seat == "team_standard"
        || rate == "default_claude_ai"
        || account.organization_type.as_deref() == Some("claude_pro")
        || account.has_claude_pro == Some(true)
    {
        Some(1.0)
    } else {
        None
    };
    QuotaTier { rate_limit_tier, seat_tier, weight }
}

const BUCKETS: [&str; 4] = ["fiveHour", "weeklyShared", "weeklySonnet", "weeklyFable"];

fn clean(value: f64) -> f64 {
    js::round(value * 1e12) / 1e12
}

fn num(v: Option<f64>) -> Value {
    v.map_or(Value::Null, js::value::number)
}

fn bucket(utilization: Option<f64>, reset_at: Value, source: &str) -> Option<Map<String, Value>> {
    let used = utilization.filter(|u| u.is_finite())?;
    let mut out = Map::new();
    out.insert("utilization".into(), js::value::number(used));
    out.insert("remaining".into(), js::value::number(clean((1.0 - used).max(0.0))));
    out.insert("resetAt".into(), reset_at);
    out.insert("source".into(), json!(source));
    Some(out)
}

/// A third-party backend window fills in where no unified field exists; an expired one is skipped. `observedAt` is
/// when the probe took the reading: a failed probe keeps the last good one.
fn backend_window(window: Option<&WindowReading>, source: &str, at: Option<f64>) -> Option<Map<String, Value>> {
    let window = window?;
    if window.reset_at.is_some_and(|reset| reset <= now_ms()) {
        return None;
    }
    let mut value = bucket(window.utilization, num(window.reset_at), source)?;
    value.insert("observedAt".into(), num(at.filter(|t| t.is_finite())));
    Some(value)
}

fn standard_bucket(
    limit: Option<f64>,
    remaining: Option<f64>,
    reset_at: Option<&str>,
    source: &str,
) -> Option<Map<String, Value>> {
    let (limit, remaining) = (limit?, remaining?);
    if limit <= 0.0 {
        return None;
    }
    let mut value = bucket(Some(1.0 - remaining / limit), json!(reset_at), source)?;
    value.insert("limit".into(), js::value::number(limit));
    value.insert("remainingAmount".into(), js::value::number(remaining));
    Some(value)
}

fn account_buckets(quota: &Quota) -> Map<String, Value> {
    let shared = bucket(quota.unified_7d, num(quota.unified_7d_reset), "unified7d");
    let backend = quota.backend.as_ref();
    let at = backend.map(|b| b.at);
    // A family without a bucket of its own reports the shared week.
    let family = |own: Option<f64>, own_reset: Option<f64>, source: &str| match own {
        Some(_) => bucket(own, num(own_reset), source),
        None => bucket(quota.unified_7d, num(quota.unified_7d_reset), "unified7d"),
    };
    let or_null = |v: Option<Map<String, Value>>| v.map_or(Value::Null, Value::Object);
    let mut buckets = Map::new();
    let five_hour = bucket(quota.unified_5h, num(quota.unified_5h_reset), "unified5h")
        .or_else(|| backend_window(backend.and_then(|b| b.five_hour.as_ref()), "backendFiveHour", at));
    buckets.insert("fiveHour".into(), or_null(five_hour));
    let weekly = shared.or_else(|| backend_window(backend.and_then(|b| b.weekly.as_ref()), "backendWeekly", at));
    buckets.insert("weeklyShared".into(), or_null(weekly));
    let sonnet = family(quota.unified_7d_sonnet, quota.unified_7d_sonnet_reset, "unified7dSonnet");
    buckets.insert("weeklySonnet".into(), or_null(sonnet));
    let fable = family(quota.unified_7d_fable, quota.unified_7d_fable_reset, "unified7dFable");
    buckets.insert("weeklyFable".into(), or_null(fable));
    // Monthly, tokens and requests appear only when there is a reading.
    let optional = [
        ("monthly", backend_window(backend.and_then(|b| b.monthly.as_ref()), "backendMonthly", at)),
        ("tokens", standard_bucket(quota.tokens_limit, quota.tokens_remaining, quota.resets_at.as_deref(), "tokens")),
        (
            "requests",
            standard_bucket(quota.requests_limit, quota.requests_remaining, quota.resets_at.as_deref(), "requests"),
        ),
    ];
    for (name, value) in optional {
        if let Some(value) = value {
            buckets.insert(name.into(), Value::Object(value));
        }
    }
    buckets
}

/// What the aggregates read of an account's summary.
struct Summary {
    tier: QuotaTier,
    session_window: Option<bool>,
    buckets: Map<String, Value>,
}

fn aggregate_bucket(accounts: &[Summary], key: &str) -> Option<Map<String, Value>> {
    let mut capacity = 0.0;
    let mut used = 0.0;
    let mut remaining = 0.0;
    let mut known = 0u64;
    let mut next_reset: Option<f64> = None;
    for account in accounts {
        let (Some(weight), Some(value)) = (account.tier.weight, account.buckets.get(key).filter(|v| !v.is_null()))
        else {
            continue;
        };
        // A backend reading never joins the fleet aggregates: its units are the provider's own.
        if value["source"].as_str().is_some_and(|s| s.starts_with("backend")) {
            continue;
        }
        let Some(utilization) = value["utilization"].as_f64() else { continue };
        let bounded = utilization.clamp(0.0, 1.0);
        capacity += weight;
        used += weight * bounded;
        remaining += weight * (1.0 - bounded);
        known += 1;
        if let Some(reset) = value["resetAt"].as_f64()
            && next_reset.is_none_or(|next| reset < next)
        {
            next_reset = Some(reset);
        }
    }
    if known == 0 {
        return None;
    }
    let n = js::value::number;
    let mut out = Map::new();
    out.insert("capacityWeight".into(), n(clean(capacity)));
    out.insert("usedWeight".into(), n(clean(used)));
    out.insert("remainingWeight".into(), n(clean(remaining)));
    out.insert("utilization".into(), n(clean(used / capacity)));
    out.insert("remaining".into(), n(clean(remaining / capacity)));
    out.insert("knownAccounts".into(), json!(known));
    out.insert("nextResetAt".into(), num(next_reset));
    Some(out)
}

/// The weighted capacity the 5-hour aggregate leaves out because the window does not apply to it, so "the fleet's
/// session quota is nearly spent" can be told from "most of the fleet has none".
fn five_hour_exempt(accounts: &[Summary], aggregate: Option<Map<String, Value>>) -> Option<Map<String, Value>> {
    let mut aggregate = aggregate?;
    let mut exempt = 0u64;
    let mut weight = 0.0;
    for account in accounts {
        let has_bucket = account.buckets.get("fiveHour").is_some_and(|v| !v.is_null());
        let Some(tier_weight) = account.tier.weight else { continue };
        if !has_bucket && account.session_window == Some(false) {
            exempt += 1;
            weight += tier_weight;
        }
    }
    aggregate.insert("exemptAccounts".into(), json!(exempt));
    aggregate.insert("exemptWeight".into(), js::value::number(clean(weight)));
    Some(aggregate)
}

/// `buildQuotaSummary`. Each account comes with its API credit view (`api_credit`), which the caller builds for an
/// account that has a credit config: money, not a utilization window, so it joins no aggregate.
pub fn build_quota_summary<'a>(accounts: impl IntoIterator<Item = (&'a Account, Option<Value>)>) -> Value {
    let mut rows = Vec::new();
    let mut summaries = Vec::new();
    let mut unknown_tiers = Vec::new();
    for (account, credit) in accounts {
        let tier = quota_tier(account);
        // Whether the plan meters the window: false once a reading said it does not, null before one has.
        let session_window = account.quota.session_window_stated;
        let buckets = account_buckets(&account.quota);
        let mut row = Map::new();
        row.insert("name".into(), json!(account.name));
        row.insert("type".into(), json!(account.kind));
        row.insert("disabled".into(), json!(account.disabled));
        row.insert("status".into(), json!(account.status.as_str()));
        row.insert("tier".into(), tier.to_json());
        row.insert("sessionWindow".into(), json!(session_window));
        row.insert("weeklyWindow".into(), json!(account.quota.weekly_window_stated));
        row.insert("buckets".into(), Value::Object(buckets.clone()));
        if let Some(credit) = credit {
            row.insert("credit".into(), credit);
        }
        rows.push(Value::Object(row));
        if account.kind == "oauth" && tier.weight.is_none() {
            unknown_tiers.push(json!({
                "name": account.name,
                "rateLimitTier": tier.rate_limit_tier,
                "seatTier": tier.seat_tier,
            }));
        }
        summaries.push(Summary { tier, session_window, buckets });
    }
    let mut aggregate = Map::new();
    for key in BUCKETS {
        let mut bucket = aggregate_bucket(&summaries, key);
        if key == "fiveHour" {
            bucket = five_hour_exempt(&summaries, bucket);
        }
        aggregate.insert(key.into(), bucket.map_or(Value::Null, Value::Object));
    }
    json!({"accounts": rows, "aggregate": aggregate, "unknownTiers": unknown_tiers})
}

#[cfg(test)]
#[path = "quota_summary_tests.rs"]
mod tests;
