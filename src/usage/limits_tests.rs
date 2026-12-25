use serde_json::json;

use super::*;
use crate::js::date;
use crate::support::TempDir;
use crate::usage::db::{StoreOptions, close_usage_store, open_usage_store};
use crate::usage::record::record_request;

const HOUR: f64 = 3_600_000.0;
const WEEK: f64 = 7.0 * 24.0 * HOUR;

/// Monday 16 November 2026, 00:00 UTC.
fn monday() -> f64 {
    date::utc(2026, 11, 16, 0, 0, 0, 0)
}

fn proxy(keys: Value) -> Value {
    json!({ "clientKeys": keys })
}

// js: usage-weekly-limit.test.js:16
#[test]
fn a_week_runs_from_monday_midnight_utc() {
    let monday = monday();
    assert_eq!(week_start(week_index(monday)), monday);
    assert_eq!(week_index(monday - 1.0), week_index(monday) - 1.0);
    assert_eq!(week_index(monday + WEEK - 1.0), week_index(monday));
}

// js: usage-weekly-limit.test.js:22
#[test]
fn weekly_usd_is_at_least_a_cent_and_absent_for_no_limit() {
    let of = |figure: Value| weekly_limit_for(&json!({ "weeklyUsd": figure }));
    assert_eq!(weekly_limit_for(&json!({"name": "a"})), None);
    assert_eq!(of(json!(200)), Some(WeeklyLimit::Micro(200_000_000.0)));
    assert_eq!(of(json!(0.01)), Some(WeeklyLimit::Micro(10_000.0)));
    assert_eq!(of(json!(9e9)), Some(WeeklyLimit::Micro(9e15)));
    // NaN and Infinity are `null` in a config file.
    for bad in [
        json!(0),
        json!(-1),
        json!(0.004),
        json!(0.0099999),
        json!(1e308),
        json!("200"),
        Value::Null,
        json!({}),
        json!({"toString": "bad"}),
        json!([5]),
    ] {
        assert_eq!(of(bad.clone()), Some(WeeklyLimit::Invalid), "{bad}");
    }
}

// js: usage-weekly-limit.test.js:32
#[test]
fn a_clock_that_ran_ahead_does_not_drop_the_week_being_booked() {
    let monday = monday();
    let mut limiter = WeeklyLimiter::new();
    limiter.book("agent", 5.0, monday + WEEK);
    limiter.book("agent", 5.0, monday + 2.0 * WEEK);
    limiter.book("agent", 7.0, monday);
    limiter.book("agent", 3.0, monday);
    assert_eq!(limiter.spent("agent", monday), 10.0);
    assert_eq!(limiter.spent("agent", monday + 2.0 * WEEK), 5.0);
}

// js: usage-weekly-limit.test.js:42
#[test]
fn spend_is_per_client_and_per_week() {
    let monday = monday();
    let mut limiter = WeeklyLimiter::new();
    limiter.book("agent", 1000.0, monday);
    limiter.book("agent", 2500.0, monday + HOUR);
    limiter.book("laptop", 7.0, monday);
    limiter.book("agent", 9.0, monday + WEEK);
    limiter.book("", 5.0, monday);
    limiter.book("agent", -5.0, monday);
    assert_eq!(limiter.spent("agent", monday + 2.0 * HOUR), 3500.0);
    assert_eq!(limiter.spent("laptop", monday), 7.0);
    assert_eq!(limiter.spent("agent", monday + WEEK), 9.0);
}

// js: usage-weekly-limit.test.js:55
#[test]
fn a_clock_stepping_back_keeps_the_week_it_left_and_a_third_drops_the_oldest() {
    let monday = monday();
    let mut limiter = WeeklyLimiter::new();
    limiter.book("agent", 100.0, monday);
    limiter.book("agent", 1.0, monday + WEEK);
    limiter.book("agent", 50.0, monday);
    assert_eq!(limiter.spent("agent", monday), 150.0);
    limiter.book("agent", 1.0, monday + 2.0 * WEEK);
    assert_eq!(limiter.spent("agent", monday), 0.0);
    assert_eq!(limiter.spent("agent", monday + WEEK), 1.0);
}

// js: usage-weekly-limit.test.js:66
#[test]
fn a_key_at_its_limit_is_refused_with_figure_spend_and_reset() {
    let monday = monday();
    let mut limiter = WeeklyLimiter::new();
    let config = proxy(json!([{"name": "agent", "weeklyUsd": 1}, {"name": "laptop"}]));
    limiter.book("agent", 999_999.0, monday);
    assert_eq!(limit_refusal(&limiter, &config, Some("agent"), monday), None);
    limiter.book("agent", 1.0, monday);
    assert_eq!(
        limit_refusal(&limiter, &config, Some("agent"), monday).as_deref(),
        Some("weekly spending limit of $1.00 reached (spent $1.00); it resets at 2026-11-23T00:00:00.000Z")
    );
    assert_eq!(limit_refusal(&limiter, &config, Some("agent"), monday + WEEK), None);
    limiter.book("laptop", 1e12, monday);
    assert_eq!(limit_refusal(&limiter, &config, Some("laptop"), monday), None, "no weeklyUsd, no limit");
    assert_eq!(limit_refusal(&limiter, &config, None, monday), None);
}

// js: usage-weekly-limit.test.js:80
#[test]
fn a_key_name_is_matched_trimmed() {
    let mut limiter = WeeklyLimiter::new();
    limiter.book("agent", 10_000.0, monday());
    let config = proxy(json!([{"name": " agent ", "weeklyUsd": 0.01}]));
    assert!(limit_refusal(&limiter, &config, Some("agent"), monday()).unwrap().contains("reached"));
}

// js: usage-weekly-limit.test.js:86
#[test]
fn a_key_whose_figure_cannot_be_read_is_refused() {
    let config = proxy(json!([{"name": "agent", "weeklyUsd": "50"}]));
    let refusal = limit_refusal(&WeeklyLimiter::new(), &config, Some("agent"), monday()).unwrap();
    assert!(refusal.contains("not a number"), "{refusal}");
}

// js: usage-weekly-limit.test.js:90
#[test]
fn status_lists_each_limited_key_and_its_spend() {
    let monday = monday();
    let mut limiter = WeeklyLimiter::new();
    limiter.book("agent", 30_004_999.0, monday);
    limiter.book("loop", 9_000_000.0, monday);
    let config = proxy(json!([
        {"name": "agent", "weeklyUsd": 200}, {"name": "loop", "weeklyUsd": 5}, {"name": "laptop"},
        {"name": "bad", "weeklyUsd": 0},
    ]));
    let resets = "2026-11-23T00:00:00.000Z";
    let listed = Value::Array(client_limit_status(&limiter, &config, monday + HOUR));
    let expected = json!([
        {"name": "agent", "weeklyUsd": 200, "spentUsd": 30, "remainingUsd": 170, "resetsAt": resets},
        {"name": "loop", "weeklyUsd": 5, "spentUsd": 9, "remainingUsd": 0, "resetsAt": resets},
        {"name": "bad", "invalid": true},
    ]);
    assert_eq!(js::stringify(&listed), js::stringify(&expected));
}

// js: usage-weekly-limit.test.js:102
#[test]
fn seeding_reads_the_current_week_back_and_only_that_week() {
    let monday = monday();
    let dir = TempDir::new();
    let now = monday + 3.0 * HOUR;
    let store = open_usage_store(StoreOptions {
        path: dir.join("usage.db"),
        now: Some(std::rc::Rc::new(move || now)),
        ..StoreOptions::default()
    });
    for (ts, caller, cost) in [
        (monday - 1.0, "agent", 1000),
        (monday, "agent", 20),
        (monday + 2.0 * HOUR, "agent", 3),
        (monday + WEEK, "agent", 4000),
        (monday + HOUR, "laptop", 7),
    ] {
        record_request(
            &store,
            &json!({"ts": ts, "caller": caller, "model": "m", "account": "a", "input": 1, "costMicro": cost}),
        );
    }
    let mut limiter = WeeklyLimiter::new();
    limiter.seed(&store, store.now());
    limiter.book("agent", 1.0, monday + 3.0 * HOUR);
    assert_eq!(limiter.spent("agent", monday + 3.0 * HOUR), 24.0);
    assert_eq!(limiter.spent("laptop", monday), 7.0);
    close_usage_store(&store);
}
