//! The `/api/oauth/usage` answer, from the pool's quota summary (`src/oauth-usage.js`).
//!
//! Percentages used, 0 to 100, and ISO 8601 reset times. The family rows are effective pool capacity: family
//! spend also counts against the shared week, so that window bounds a family even where it has no meter.

use serde_json::{Map, Value, json};

use crate::js;
use crate::js::value::number;

/// A family row's own bucket in the summary and the source tag that marks it as its own meter.
struct Family {
    bucket: &'static str,
    source: &'static str,
    name: &'static str,
}

const SONNET: Family = Family { bucket: "weeklySonnet", source: "unified7dSonnet", name: "Sonnet" };
const FABLE: Family = Family { bucket: "weeklyFable", source: "unified7dFable", name: "Fable" };

/// `Number(value?.[key])`: missing is NaN, `null` is 0.
fn field(value: &Value, key: &str) -> f64 {
    value.get(key).map_or(f64::NAN, js::number_of)
}

/// The client shows one decimal and treats 100 as exhausted, so a fraction just short of full must not round
/// into it. The epsilon only absorbs binary noise.
fn percent_used(u: f64) -> Option<f64> {
    if !u.is_finite() {
        return None;
    }
    if u >= 1.0 {
        return Some(100.0);
    }
    Some(((u.clamp(0.0, 1.0) * 10_000.0 + 1e-7).floor() / 100.0).min(99.99))
}

/// A reset the client can carry; one outside the range of a date is unknown.
fn iso_reset(ms: f64) -> Value {
    if !ms.is_finite() || ms <= 0.0 {
        return Value::Null;
    }
    js::date::iso(ms).map_or(Value::Null, Value::String)
}

fn window_value(bucket: &Value) -> Option<Value> {
    if bucket.is_null() {
        return None;
    }
    let utilization = percent_used(field(bucket, "utilization"))?;
    Some(json!({"utilization": number(utilization), "resets_at": iso_reset(field(bucket, "nextResetAt"))}))
}

/// `Null` only when the pool knows every account meters no such window; nothing known omits it.
fn stated_window(bucket: &Value, flag: &str, accounts: &[&Value]) -> Option<Value> {
    window_value(bucket).or_else(|| {
        (!accounts.is_empty() && accounts.iter().all(|a| a[flag] == Value::Bool(false))).then_some(Value::Null)
    })
}

#[derive(Clone, Copy)]
struct Reading {
    utilization: f64,
    reset_at: Option<f64>,
}

/// Backend windows carry the provider's own units and never join a fleet aggregate. Above 1 stays raw so that
/// overage still picks the tighter window; a negative reading is floored.
fn reading(bucket: &Value) -> Option<Reading> {
    if bucket.is_null() || bucket["source"].as_str().is_some_and(|s| s.starts_with("backend")) {
        return None;
    }
    let utilization = field(bucket, "utilization");
    if !utilization.is_finite() {
        return None;
    }
    let reset_at = field(bucket, "resetAt");
    Some(Reading {
        utilization: utilization.max(0.0),
        reset_at: Some(reset_at).filter(|at| at.is_finite() && *at > 0.0),
    })
}

/// The earlier of two known resets.
fn earlier(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Effective pool capacity of one family: per account of known weight, the larger of its family and its shared
/// weekly reading, weighted by tier after capping at a full allowance. A row exists only when some account has
/// its own meter.
fn family_row(accounts: &[Value], family: &Family) -> Option<Value> {
    let mut capacity_weight = 0.0;
    let mut used_weight = 0.0;
    let mut next_reset = None;
    let mut own_meter = false;
    for account in accounts {
        let weight = &account["tier"]["weight"];
        if weight.is_null() {
            continue;
        }
        let weight = js::number_of(weight);
        let own_bucket = &account["buckets"][family.bucket];
        let own = if own_bucket["source"] == family.source { reading(own_bucket) } else { None };
        let shared = reading(&account["buckets"]["weeklyShared"]);
        own_meter |= own.is_some();
        let effective = match (own, shared) {
            (Some(own), Some(shared)) if own.utilization > shared.utilization => own,
            (Some(own), Some(shared)) if shared.utilization > own.utilization => shared,
            (Some(own), Some(shared)) => {
                Reading { utilization: own.utilization, reset_at: earlier(own.reset_at, shared.reset_at) }
            }
            (Some(one), None) | (None, Some(one)) => one,
            (None, None) => continue,
        };
        capacity_weight += weight;
        // One account's paid overage must not erase another's remaining included capacity.
        used_weight += weight * effective.utilization.min(1.0);
        next_reset = earlier(next_reset, effective.reset_at);
    }
    if !own_meter || capacity_weight == 0.0 {
        return None;
    }
    let utilization = percent_used(used_weight / capacity_weight).map_or(Value::Null, number);
    Some(json!({"utilization": utilization, "resets_at": iso_reset(next_reset.unwrap_or(0.0))}))
}

fn push_limit(limits: &mut Vec<Value>, row: Option<&Value>, name: &str) {
    let Some(row) = row else { return };
    limits.push(json!({
        "kind": "weekly_scoped",
        "group": "weekly",
        "percent": row["utilization"],
        "resets_at": row["resets_at"],
        "scope": {"model": {"display_name": name}},
    }));
}

/// Translate an `AccountManager#getQuotaSummary()` payload into `/api/oauth/usage`.
pub fn oauth_usage(summary: &Value) -> Value {
    let aggregate = &summary["aggregate"];
    let accounts = summary["accounts"].as_array().map_or(&[][..], Vec::as_slice);
    let weighted: Vec<&Value> = accounts.iter().filter(|a| !a["tier"]["weight"].is_null()).collect();
    let mut usage = Map::new();
    if let Some(five_hour) = stated_window(&aggregate["fiveHour"], "sessionWindow", &weighted) {
        usage.insert("five_hour".into(), five_hour);
    }
    if let Some(seven_day) = stated_window(&aggregate["weeklyShared"], "weeklyWindow", &weighted) {
        usage.insert("seven_day".into(), seven_day);
    }
    let sonnet = family_row(accounts, &SONNET);
    let fable = family_row(accounts, &FABLE);
    let mut limits = Vec::new();
    push_limit(&mut limits, fable.as_ref(), FABLE.name);
    push_limit(&mut limits, sonnet.as_ref(), SONNET.name);
    // The CLI still reads the legacy key, which means the Sonnet row.
    usage.insert("seven_day_sonnet".into(), sonnet.unwrap_or_default());
    // Opus has no fleet bucket; an object would invent one.
    usage.insert("seven_day_opus".into(), Value::Null);
    // An omitted list is "unknown"; an empty one would claim no family window.
    if !limits.is_empty() {
        usage.insert("limits".into(), Value::Array(limits));
    }
    Value::Object(usage)
}

#[cfg(test)]
mod tests;
