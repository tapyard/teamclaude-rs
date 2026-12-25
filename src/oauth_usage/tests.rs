use serde_json::{Value, json};

use super::*;
use crate::js::value::deep_equal;

/// Taken from the live fleet aggregate by the sample.
const RESET: f64 = 1_793_667_600_493.0;

fn fixtures() -> Value {
    js::parse(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/oauth-usage-consumers.json"))).unwrap()
}

fn fixture(name: &str) -> Value {
    let cases = fixtures()["cases"].as_array().unwrap().clone();
    cases.into_iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("fixture {name}"))
}

fn of_fixture(name: &str) -> Value {
    oauth_usage(&fixture(name)["summary"])
}

fn same(got: &Value, want: &Value) {
    assert!(deep_equal(got, want), "got {got}\nwant {want}");
}

fn keys(value: &Value) -> Vec<&str> {
    value.as_object().unwrap().keys().map(String::as_str).collect()
}

fn row(name: &str, percent: f64, resets_at: Value) -> Value {
    json!({"kind": "weekly_scoped", "group": "weekly", "percent": percent, "resets_at": resets_at,
        "scope": {"model": {"display_name": name}}})
}

// js: oauth-usage.test.js:129
#[test]
fn the_aggregate_becomes_percent_used_and_iso_reset_times() {
    let out = oauth_usage(&json!({"aggregate": {
        "fiveHour": {"utilization": 0.26, "nextResetAt": js::date::utc(2026, 11, 2, 17, 20, 0, 0)},
        "weeklyShared": {"utilization": 1, "nextResetAt": RESET},
        "weeklySonnet": {"utilization": 0.523, "nextResetAt": RESET},
        "weeklyFable": {"utilization": 0.02, "nextResetAt": RESET},
    }}));
    same(
        &out,
        &json!({
            "five_hour": {"utilization": 26, "resets_at": "2026-11-02T17:20:00.000Z"},
            "seven_day": {"utilization": 100, "resets_at": "2026-11-03T01:00:00.493Z"},
            "seven_day_sonnet": null,
            "seven_day_opus": null,
        }),
    );
}

// js: oauth-usage.test.js:148
#[test]
fn a_plan_that_meters_no_window_answers_null_and_an_unknown_one_is_omitted() {
    let no_session = of_fixture("no-session-window");
    assert_eq!(no_session.get("five_hour"), Some(&Value::Null));
    same(&no_session["seven_day"], &json!({"utilization": 40, "resets_at": "2026-11-03T01:00:00.493Z"}));
    let no_weekly = of_fixture("team-seat-no-weekly-window");
    assert_eq!(no_weekly.get("seven_day"), Some(&Value::Null));
    same(&no_weekly["five_hour"], &json!({"utilization": 38, "resets_at": "2026-11-02T21:20:00.000Z"}));
    let unknown = of_fixture("unknown-windows");
    same(&unknown, &json!({"seven_day_sonnet": null, "seven_day_opus": null}));

    let pool = |flag: &str, first: bool| {
        let mut one = json!({"tier": {"weight": 1}});
        let mut five = json!({"tier": {"weight": 5}});
        one[flag] = json!(first);
        five[flag] = json!(false);
        oauth_usage(&json!({"accounts": [one, five]}))
    };
    assert!(pool("sessionWindow", true).get("five_hour").is_none());
    assert!(pool("weeklyWindow", true).get("seven_day").is_none());
    let unweighted = oauth_usage(&json!({"accounts": [{"tier": {"weight": null}, "sessionWindow": false}]}));
    assert!(unweighted.get("five_hour").is_none());
}

// js: oauth-usage.test.js:181
#[test]
fn a_family_row_exists_only_where_a_known_plan_meters_that_family() {
    let shared_only = of_fixture("shared-only-account");
    assert_eq!(shared_only["seven_day_sonnet"], Value::Null);
    assert!(shared_only.get("limits").is_none());
    let own = of_fixture("own-fable-meter");
    same(&own["limits"], &json!([row("Fable", 80.0, json!("2026-11-04T01:00:00.000Z"))]));
    assert_eq!(own["seven_day_sonnet"], Value::Null);
}

// js: oauth-usage.test.js:197
#[test]
fn a_mixed_pool_combines_effective_capacity_by_tier_weight() {
    let out = of_fixture("mixed-pool-sonnet");
    same(&out["seven_day_sonnet"], &json!({"utilization": 84, "resets_at": "2026-11-02T01:00:00.000Z"}));
    same(&out["limits"], &json!([row("Sonnet", 84.0, json!("2026-11-02T01:00:00.000Z"))]));
}

// js: oauth-usage.test.js:215
#[test]
fn a_family_tie_takes_the_earlier_reset() {
    let out = of_fixture("family-tie-earliest-reset");
    same(&out["limits"], &json!([row("Fable", 50.0, json!("2026-11-03T01:00:00.493Z"))]));
}

fn bucket(utilization: f64, reset_at: f64, source: &str) -> Value {
    json!({"utilization": utilization, "resetAt": reset_at, "source": source})
}

fn weekly_account(weight: u32, shared: (f64, f64), fable: (f64, f64, &str)) -> Value {
    let shared = bucket(shared.0, shared.1, "unified7d");
    json!({"tier": {"weight": weight}, "sessionWindow": false, "weeklyWindow": true, "buckets": {
        "fiveHour": null, "weeklyShared": shared, "weeklySonnet": shared,
        "weeklyFable": bucket(fable.0, fable.1, fable.2),
    }})
}

fn aggregate(utilization: f64, reset: f64, fable_reset: f64) -> Value {
    json!({
        "fiveHour": null,
        "weeklyShared": {"utilization": utilization, "nextResetAt": reset},
        "weeklySonnet": {"utilization": utilization, "nextResetAt": reset},
        "weeklyFable": {"utilization": utilization, "nextResetAt": fable_reset},
    })
}

// js: oauth-usage.test.js:226
#[test]
fn overage_is_compared_raw_but_capped_per_account_before_weighting() {
    let (mon, wed, thu) = (1_793_581_200_000.0, 1_793_754_000_000.0, 1_793_840_400_000.0);
    let out = oauth_usage(&json!({
        "accounts": [
            weekly_account(20, (1.0, mon), (1.7, wed, "unified7dFable")),
            weekly_account(20, (0.3, thu), (0.3, thu, "unified7d")),
        ],
        "aggregate": aggregate(0.65, mon, wed),
    }));
    same(&out["limits"], &json!([row("Fable", 65.0, json!("2026-11-04T01:00:00.000Z"))]));
    same(&out["seven_day"], &json!({"utilization": 65, "resets_at": "2026-11-02T01:00:00.000Z"}));
    assert_eq!(out["seven_day_sonnet"], Value::Null);
}

// js: oauth-usage.test.js:271
#[test]
fn a_negative_family_reading_contributes_zero() {
    let (mon, thu) = (1_793_581_200_000.0, 1_793_840_400_000.0);
    let out = oauth_usage(&json!({
        "accounts": [
            weekly_account(20, (0.0, mon), (-0.5, mon, "unified7dFable")),
            weekly_account(5, (0.6, thu), (0.6, thu, "unified7d")),
        ],
        "aggregate": aggregate(0.12, mon, mon),
    }));
    same(&out["limits"], &json!([row("Fable", 12.0, json!("2026-11-02T01:00:00.000Z"))]));
}

// js: oauth-usage.test.js:316
#[test]
fn an_unrepresentable_reset_keeps_the_row_and_the_rest() {
    let shared_reset = 1_793_667_600_493.0;
    for reset in [8.64e15 + 1.0, 9_007_199_254_740_991.0] {
        let shared = bucket(0.4, shared_reset, "unified7d");
        let out = oauth_usage(&json!({
            "accounts": [{"tier": {"weight": 20}, "sessionWindow": true, "weeklyWindow": true, "buckets": {
                "fiveHour": bucket(0.25, 1_793_654_400_000.0, "unified5h"),
                "weeklyShared": shared, "weeklySonnet": shared,
                "weeklyFable": bucket(0.8, reset, "unified7dFable"),
            }}],
            "aggregate": {
                "fiveHour": {"utilization": 0.25, "nextResetAt": 1_793_654_400_000.0_f64},
                "weeklyShared": {"utilization": 0.4, "nextResetAt": shared_reset},
            },
        }));
        assert_eq!(out["limits"][0]["resets_at"], Value::Null, "{reset}");
        assert_eq!(out["limits"][0]["percent"].as_f64(), Some(80.0));
        same(&out["seven_day"], &json!({"utilization": 40, "resets_at": "2026-11-03T01:00:00.493Z"}));
    }
}

// js: oauth-usage.test.js:343
#[test]
fn percent_used_floors_below_100() {
    for (fraction, percent) in
        [(0.99996, 99.99), (1.0, 100.0), (0.523, 52.3), (0.0003, 0.03), (0.999999, 99.99), (100.5, 100.0)]
    {
        let out = oauth_usage(&json!({"aggregate": {"weeklyShared": {"utilization": fraction, "nextResetAt": RESET}}}));
        assert_eq!(out["seven_day"]["utilization"].as_f64(), Some(percent), "{fraction}");
    }
}

// js: oauth-usage.test.js:358
#[test]
fn the_payload_carries_only_the_documented_fields() {
    let out = of_fixture("own-fable-meter");
    assert_eq!(keys(&out), ["five_hour", "seven_day", "seven_day_sonnet", "seven_day_opus", "limits"]);
    assert_eq!(keys(&out["limits"][0]), ["kind", "group", "percent", "resets_at", "scope"]);
    assert_eq!(keys(&out["limits"][0]["scope"]["model"]), ["display_name"]);
    let body = js::stringify(&out);
    for forbidden in ["extra_usage", "spend", "cedar_ember"] {
        assert!(!body.contains(forbidden), "{forbidden} must never be emitted");
    }
    assert!(of_fixture("shared-only-account").get("limits").is_none());
}

// The two consumers of the payload, as the sample's test ports them: Claude Code 2.1.337 projects `limits[]`
// onto `rate_limits.model_scoped`, and T3 Code parses `rate_limits`.

fn claude_code_rate_limits(usage: &Value, allowlist: &Value) -> Value {
    let names: Vec<String> = allowlist.as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_lowercase()).collect();
    let limits = usage["limits"].as_array();
    let scoped: Vec<Value> = limits
        .into_iter()
        .flatten()
        .filter(|e| e["kind"] == "weekly_scoped")
        .filter(|e| e["scope"]["model"]["display_name"].as_str().is_some_and(|n| names.contains(&n.to_lowercase())))
        .map(|e| {
            json!({"display_name": e["scope"]["model"]["display_name"], "utilization": e["percent"],
                "resets_at": e["resets_at"]})
        })
        .collect();
    let mut out = usage.clone();
    if !scoped.is_empty() {
        out["model_scoped"] = Value::Array(scoped);
        return out;
    }
    let names_models = limits.into_iter().flatten().any(|e| !e.is_object() || !e["scope"]["model"].is_null());
    let answered =
        limits.is_some() && (!usage["five_hour"].is_null() || !usage["seven_day"].is_null()) && !names_models;
    if answered {
        out["model_scoped"] = json!([]);
    }
    out
}

fn t3_window(id: String, kind: &str, label: String, window: &Value) -> Option<Value> {
    let used = window["utilization"].as_f64()?;
    let mut out = json!({"id": id, "kind": kind, "label": label, "usedPercent": used.clamp(0.0, 100.0)});
    let resets_at = window["resets_at"].as_str().map(js::date::parse).and_then(js::date::iso);
    if let Some(resets_at) = resets_at {
        out["resetsAt"] = json!(resets_at);
    }
    Some(out)
}

fn t3_windows(rate_limits: &Value) -> Value {
    let mut windows = Vec::new();
    for (id, kind, label) in [("five_hour", "session", "Session"), ("seven_day", "weekly", "Weekly")] {
        windows.extend(t3_window(id.into(), kind, label.into(), &rate_limits[id]));
    }
    for entry in rate_limits["model_scoped"].as_array().into_iter().flatten() {
        let Some(name) = entry["display_name"].as_str() else { continue };
        let token = name.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        windows.extend(t3_window(format!("seven_day_{token}"), "weekly", format!("Weekly · {name}"), entry));
    }
    Value::Array(windows)
}

// js: oauth-usage.test.js:371
#[test]
fn the_consumer_fixture_projects_through_claude_code_and_t3_code() {
    let fixtures = fixtures();
    let allowlist = &fixtures["claudeCodeAllowlist"];
    for entry in fixtures["cases"].as_array().unwrap() {
        let name = &entry["name"];
        let usage = oauth_usage(&entry["summary"]);
        assert!(deep_equal(&usage, &entry["usage"]), "{name}: {usage}");
        let rate_limits = claude_code_rate_limits(&usage, allowlist);
        assert!(deep_equal(&rate_limits, &entry["rateLimits"]), "{name}: {rate_limits}");
        let windows = t3_windows(&rate_limits);
        assert!(deep_equal(&windows, &entry["t3Windows"]), "{name}: {windows}");
    }
}
