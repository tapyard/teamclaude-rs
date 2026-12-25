use serde_json::{Value, json};

use super::*;
use crate::account_manager::BackendQuota;
use crate::js::date;

/// The part of an account this module reads, from a row as the sample's tests write it.
fn account(row: &Value) -> Account {
    let text = |name: &str| row[name].as_str().map(str::to_string);
    let quota = &row["quota"];
    let number = |name: &str| quota[name].as_f64();
    let mut account = Account {
        name: text("name").unwrap_or_default(),
        kind: text("type").unwrap_or_default(),
        rate_limit_tier: text("rateLimitTier"),
        seat_tier: text("seatTier"),
        ..Account::default()
    };
    account.quota = Quota {
        unified_5h: number("unified5h"),
        unified_5h_reset: number("unified5hReset"),
        unified_7d: number("unified7d"),
        unified_7d_reset: number("unified7dReset"),
        unified_7d_sonnet: number("unified7dSonnet"),
        unified_7d_sonnet_reset: number("unified7dSonnetReset"),
        unified_7d_fable: number("unified7dFable"),
        unified_7d_fable_reset: number("unified7dFableReset"),
        session_window_stated: quota["sessionWindowStated"].as_bool(),
        weekly_window_stated: quota["weeklyWindowStated"].as_bool(),
        ..Quota::default()
    };
    account
}

fn summary(rows: &[Value]) -> Value {
    let accounts: Vec<Account> = rows.iter().map(account).collect();
    build_quota_summary(accounts.iter().map(|a| (a, None)))
}

fn column(summary: &Value, name: &str) -> Vec<Value> {
    summary["accounts"].as_array().unwrap().iter().map(|a| a[name].clone()).collect()
}

// js: quota-summary-weekly-window.test.js:12
#[test]
fn weekly_window_follows_what_was_stated_and_is_null_until_one_has() {
    let out = summary(&[
        json!({"name": "no-weekly", "type": "oauth", "quota": {"weeklyWindowStated": false}}),
        json!({"name": "weekly", "type": "oauth", "quota": {"weeklyWindowStated": true}}),
        json!({"name": "unread", "type": "oauth", "quota": {}}),
    ]);
    assert_eq!(column(&out, "weeklyWindow"), [json!(false), json!(true), Value::Null]);
    assert_eq!(column(&out, "sessionWindow"), [Value::Null, Value::Null, Value::Null]);
}

// js: quota-summary-weekly-window.test.js:22
// js: quota-summary-weekly-window.test.js:40
#[test]
fn a_window_no_known_plan_has_is_null_and_not_left_out() {
    let reset = crate::clock::now_ms() + 86_400_000.0;
    let team = json!({"name": "team", "type": "oauth", "seatTier": "team_standard", "quota": {"weeklyWindowStated": false,
        "unified5h": 0.38, "unified5hReset": reset, "sessionWindowStated": true}});
    let out = summary(&[team]);
    assert_eq!(out["accounts"][0]["weeklyWindow"], false);
    assert_eq!(crate::oauth_usage::oauth_usage(&out).get("seven_day"), Some(&Value::Null));

    let ultra = json!({"name": "ultra", "type": "oauth", "rateLimitTier": "default_claude_max_20x", "quota": {
        "sessionWindowStated": false, "unified7d": 0.5, "unified7dReset": reset, "weeklyWindowStated": true}});
    // Without a Claude tier a Codex plan counts neither as known nor against the statement.
    let codex = json!({"name": "codex", "type": "codex", "quota": {"sessionWindowStated": false}});
    let out = summary(&[ultra, codex]);
    assert_eq!(out["aggregate"].get("fiveHour"), Some(&Value::Null));
    assert_eq!(crate::oauth_usage::oauth_usage(&out).get("five_hour"), Some(&Value::Null));
}

/// T3 Code's reading of the inference-key body (`claudeUsageLimits.ts`), as the sample's test ports it.
mod consumer {
    use super::*;

    const WEEK_MINS: u32 = 7 * 24 * 60;

    fn quota_window(bucket: &Value, id: &str, kind: &str, label: &str, mins: u32) -> Option<Value> {
        let utilization = bucket["utilization"].as_f64().filter(|u| u.is_finite())?;
        let used = if utilization >= 1.0 { 100.0 } else { ((utilization * 1000.0).floor() / 10.0).clamp(0.0, 100.0) };
        let mut window = json!({
            "id": id, "kind": kind, "label": label, "usedPercent": used, "windowDurationMins": mins,
        });
        if let Some(resets) = bucket["nextResetAt"].as_f64().filter(|t| t.is_finite() && *t > 0.0).and_then(date::iso) {
            window["resetsAt"] = json!(resets);
        }
        Some(window)
    }

    pub fn windows(aggregate: &Value) -> Vec<Value> {
        let mut windows: Vec<Value> = [
            ("fiveHour", "five_hour", "session", "Session", 5 * 60),
            ("weeklyShared", "seven_day", "weekly", "Weekly", WEEK_MINS),
        ]
        .into_iter()
        .filter_map(|(bucket, id, kind, label, mins)| quota_window(&aggregate[bucket], id, kind, label, mins))
        .collect();
        let shared = windows.iter().find(|w| w["id"] == "seven_day").map(|w| w["usedPercent"].clone());
        for (bucket, name) in [("weeklySonnet", "Sonnet"), ("weeklyFable", "Fable")] {
            let id = format!("seven_day_{}", name.to_lowercase());
            let label = format!("Weekly · {name}");
            // A plan without a bucket of its own reports the shared week here; drawing it would repeat a bar.
            if let Some(window) = quota_window(&aggregate[bucket], &id, "weekly", &label, WEEK_MINS)
                && Some(&window["usedPercent"]) != shared.as_ref()
            {
                windows.push(window);
            }
        }
        windows
    }
}

// js: teamclaude-quota-consumer.test.js:104
#[test]
fn the_inference_key_quota_body_feeds_t3_codes_fallback_parser() {
    let fixture: Value = js::parse(include_str!("../tests/fixtures/teamclaude-quota-consumers.json")).unwrap();
    for case in fixture["cases"].as_array().unwrap() {
        let name = &case["name"];
        let out = summary(case["accounts"].as_array().unwrap());
        let aggregate = &out["aggregate"];
        assert_eq!(
            aggregate.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["fiveHour", "weeklyShared", "weeklySonnet", "weeklyFable"],
            "{name}"
        );
        let windows = Value::Array(consumer::windows(aggregate));
        assert!(js::value::deep_equal(&windows, &case["windows"]), "{name}: {windows}");
    }
}

#[test]
fn a_backend_window_fills_in_and_never_joins_the_aggregate() {
    let _clock = crate::clock::freeze(1_000_000.0);
    let mut glm = account(&json!({"name": "glm", "type": "apikey", "rateLimitTier": "default_claude_max_5x"}));
    let window = |utilization, reset_at| Some(WindowReading { utilization: Some(utilization), reset_at });
    glm.quota.backend = Some(BackendQuota {
        five_hour: window(0.5, Some(2_000_000.0)),
        weekly: window(0.25, Some(999_999.0)),
        monthly: window(0.75, None),
        at: 900_000.0,
        ..BackendQuota::default()
    });
    glm.quota.tokens_limit = Some(100.0);
    glm.quota.tokens_remaining = Some(40.0);
    glm.quota.resets_at = Some("2026-01-01T00:00:00Z".into());
    let out = build_quota_summary([(&glm, Some(json!({"spent": 1})))]);
    let row = &out["accounts"][0];
    assert_eq!(
        js::stringify(&row["buckets"]["fiveHour"]),
        r#"{"utilization":0.5,"remaining":0.5,"resetAt":2000000,"source":"backendFiveHour","observedAt":900000}"#
    );
    assert_eq!(row["buckets"]["weeklyShared"], Value::Null, "an expired window is skipped");
    assert_eq!(row["buckets"]["monthly"]["source"], "backendMonthly");
    assert_eq!(
        js::stringify(&row["buckets"]["tokens"]),
        r#"{"utilization":0.6,"remaining":0.4,"resetAt":"2026-01-01T00:00:00Z","source":"tokens","limit":100,"remainingAmount":40}"#
    );
    assert_eq!(row["credit"]["spent"], 1);
    assert_eq!(out["aggregate"]["fiveHour"], Value::Null);
}

#[test]
fn an_account_with_no_known_tier_is_listed_and_an_exempt_one_is_counted() {
    let out = summary(&[
        json!({"name": "ultra", "type": "oauth", "rateLimitTier": "x_ultra", "quota": {"sessionWindowStated": false}}),
        json!({"name": "pro", "type": "oauth", "seatTier": "team_standard", "quota": {"unified5h": 0.5}}),
        json!({"name": "who", "type": "oauth", "quota": {}}),
    ]);
    assert_eq!(out["aggregate"]["fiveHour"]["exemptAccounts"], 1);
    assert_eq!(out["aggregate"]["fiveHour"]["exemptWeight"].as_f64(), Some(20.0));
    assert_eq!(out["unknownTiers"], json!([{"name": "who", "rateLimitTier": null, "seatTier": null}]));
}

#[test]
fn a_fleet_which_meters_no_window_of_a_kind_says_null_and_does_not_leave_it_out() {
    let reset = crate::clock::now_ms() + 86_400_000.0;
    let team = json!({"name": "team", "type": "oauth", "seatTier": "team_standard", "quota": {
        "weeklyWindowStated": false, "unified5h": 0.38, "unified5hReset": reset, "sessionWindowStated": true}});
    let weekly = crate::oauth_usage::oauth_usage(&summary(&[team]));
    assert_eq!(weekly.get("seven_day"), Some(&Value::Null), "{weekly}");

    let ultra = json!({"name": "ultra", "type": "oauth", "rateLimitTier": "default_claude_max_20x", "quota": {
        "sessionWindowStated": false, "unified7d": 0.5, "unified7dReset": reset, "weeklyWindowStated": true}});
    let codex = json!({"name": "codex", "type": "codex", "quota": {"sessionWindowStated": false}});
    let out = summary(&[ultra, codex]);
    assert_eq!(out["aggregate"]["fiveHour"], Value::Null);
    let session = crate::oauth_usage::oauth_usage(&out);
    assert_eq!(session.get("five_hour"), Some(&Value::Null), "{session}");
}
