//! Switch thresholds, usage caps and the money cap.

use super::*;
use crate::console;

const BUCKETS: [&str; 6] = ["unified5h", "unified7d", "unified7dFable", "unified7dSonnet", "tokens", "requests"];

/// Two accounts, the second with `extra`.
fn fleet(extra: Value, threshold: Value) -> (Rc<AccountManager>, AccountRef, AccountRef) {
    let m = manager_with(json!([oauth("a", json!({})), oauth("b", extra)]), threshold, ManagerOptions::default());
    let (a, b) = (m.account(0).unwrap(), m.account(1).unwrap());
    (m, a, b)
}

fn threshold(m: &AccountManager, bucket: &str, account: &AccountRef) -> f64 {
    m.threshold_for(bucket, Some(&account.borrow()))
}

fn cap(m: &AccountManager, bucket: &str, account: &AccountRef) -> Option<f64> {
    m.cap_for(bucket, &account.borrow())
}

fn capped_by(m: &AccountManager, account: &AccountRef, model: Option<&str>) -> Option<String> {
    m.cap_exceeded(account, model)
}

// js: per-account-threshold.test.js:26
// js: per-account-threshold.test.js:36
// js: per-account-threshold.test.js:46
// js: per-account-threshold.test.js:54
// js: per-account-threshold.test.js:61
#[test]
fn an_accounts_own_threshold_comes_before_the_fleets() {
    let table = json!({"default": 0.98, "unified7d": 0.9});
    for (own, fleet_wide, expected) in [
        (json!(0.5), json!(0.98), [0.5; 6]),
        (json!({"unified7dFable": 0.8}), json!(0.98), [0.98, 0.98, 0.8, 0.98, 0.98, 0.98]),
        (json!({"default": 0.5, "unified7dFable": 0.8}), json!(0.98), [0.5, 0.5, 0.8, 0.5, 0.5, 0.5]),
        (json!(null), table.clone(), [0.98, 0.9, 0.98, 0.98, 0.98, 0.98]),
        (json!(0.5), table, [0.5; 6]),
    ] {
        let (m, a, b) = fleet(json!({"switchThreshold": own}), fleet_wide.clone());
        assert_eq!(BUCKETS.map(|bucket| threshold(&m, bucket, &b)), expected, "{own} over {fleet_wide}");
        assert_eq!(threshold(&m, "unified7d", &a), m.threshold_for("unified7d", None));
    }
}

// js: per-account-threshold.test.js:78
// js: per-account-threshold.test.js:95
// js: per-account-threshold.test.js:202
#[test]
fn a_threshold_out_of_range_is_dropped_with_one_line() {
    for bad in [json!(98), json!(0), json!(-0.5), json!(1.01), json!("0.9"), json!("not-a-number"), json!([0.5])] {
        let printed = console::capture();
        let (m, _, b) = fleet(json!({"switchThreshold": bad}), json!(0.98));
        assert_eq!(b.borrow().switch_threshold, Value::Null, "{bad}");
        assert_eq!((threshold(&m, "unified7d", &b), threshold(&m, "0", &b)), (0.98, 0.98));
        let lines = printed.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("Account \"b\": ignoring switchThreshold"));
    }
}

// js: per-account-threshold.test.js:216
// js: per-account-threshold.test.js:224
// js: per-account-threshold.test.js:235
#[test]
fn a_table_keeps_what_is_in_range() {
    let printed = console::capture();
    let (m, _, b) = fleet(json!({"switchThreshold": 1.0}), json!(0.98));
    assert_eq!((threshold(&m, "unified7d", &b), printed.lines().len()), (1.0, 0));
    let own = json!({"unified7d": 98, "unified5h": 0, "unified7dFable": 0.8});
    let (_, _, b) = fleet(json!({"switchThreshold": own}), json!(0.98));
    assert_eq!(b.borrow().switch_threshold, json!({"unified7dFable": 0.8}));
    let lines = printed.lines();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("switchThreshold.unified7d") && lines[0].contains("switchThreshold.unified5h"));
    assert!(!lines[0].contains("unified7dFable"));
    manager(json!([oauth("evil\n[TeamRouter] forged", json!({"switchThreshold": 98}))]));
    assert!(printed.lines().len() == 2 && !printed.lines()[1].contains('\n'));
}

// js: per-account-threshold.test.js:279
// js: per-bucket-threshold.test.js:17
// js: per-bucket-threshold.test.js:24
// js: per-bucket-threshold.test.js:31
// js: per-bucket-threshold.test.js:37
#[test]
fn the_fleets_threshold_is_a_number_or_a_table() {
    let resolve = |set: Value, bucket: &str| {
        manager_with(json!([oauth("a", json!({}))]), set, ManagerOptions::default()).threshold_for(bucket, None)
    };
    for bucket in ["unified5h", "unified7d", "unified7dFable", "tokens", "requests", "default"] {
        assert_eq!(resolve(json!(0.9), bucket), 0.9);
    }
    let table = json!({"default": 0.98, "unified7d": 0.9});
    assert_eq!(["unified7d", "unified5h", "unified7dFable"].map(|b| resolve(table.clone(), b)), [0.9, 0.98, 0.98]);
    assert_eq!(["unified7d", "unified5h"].map(|b| resolve(json!({"unified7d": 0.5}), b)), [0.5, 0.98]);
    let malformed = json!({"default": "soon", "unified7d": null});
    assert_eq!(["unified7d", "unified5h"].map(|b| resolve(malformed.clone(), b)), [0.98, 0.98]);
    assert_eq!(resolve(Value::Null, "unified7d"), DEFAULT_SWITCH_THRESHOLD);
}

// js: per-account-threshold.test.js:83
#[test]
fn entries_of_a_table_are_ignored_one_by_one() {
    // JSON has no NaN; a string is as little a number.
    let (m, _, b) =
        fleet(json!({"switchThreshold": {"unified7d": null, "unified5h": "x", "unified7dFable": 0.8}}), json!(0.98));
    assert_eq!(["unified7d", "unified5h", "unified7dFable"].map(|k| threshold(&m, k, &b)), [0.98, 0.98, 0.8]);
}

// js: per-account-threshold.test.js:120
// js: per-account-threshold.test.js:129
// js: per-account-threshold.test.js:137
// js: per-bucket-threshold.test.js:43
// js: per-bucket-threshold.test.js:57
#[test]
fn a_threshold_gates_its_own_bucket() {
    let (m, _, b) = fleet(json!({}), json!(0.98));
    set_quota(&b, json!({"unified7d": 0.98}));
    assert_eq!(m.unavailable_reason(&b, OPUS, None), Some("quota"));
    let (m, _, b) = fleet(json!({"switchThreshold": {"unified7dFable": 0.8}}), json!(0.98));
    set_quota(&b, json!({"unified7d": 0.1, "unified7dFable": 0.85}));
    assert_eq!((m.unavailable_reason(&b, FABLE, None), m.unavailable_reason(&b, OPUS, None)), (Some("quota"), None));
    set_quota(&b, json!({"unified7dFable": 0.7}));
    assert_eq!(m.unavailable_reason(&b, FABLE, None), None);

    let readings = json!({"unified5h": 0.95, "unified7d": 0.92, "unified7dReset": now_ms() + 3.0 * DAY});
    for (set, serves) in [(json!({"default": 0.98, "unified7d": 0.9}), false), (json!(0.98), true)] {
        let (m, a, _) = fleet(json!({}), set);
        set_quota(&a, readings.clone());
        assert_eq!(m.is_available(&a, OPUS, None), serves);
    }
    let (m, a, _) = fleet(json!({}), json!({"default": 0.98, "unified7dFable": 0.8}));
    set_quota(
        &a,
        json!({"unified5h": 0.1, "unified7d": 0.2, "unified7dFable": 0.85, "unified7dFableReset": now_ms() + 3.0 * DAY}),
    );
    assert_eq!((m.is_available(&a, FABLE, None), m.is_available(&a, OPUS, None)), (false, true));
}

// js: account-max-usage.test.js:25
// js: account-max-usage.test.js:42
#[test]
fn a_cap_is_a_number_or_a_table() {
    let (m, a, b) = fleet(json!({"maxUsage": 0.6}), json!(0.98));
    for bucket in ["unified5h", "unified7d", "unified7dFable", "tokens"] {
        assert_eq!((cap(&m, bucket, &b), cap(&m, bucket, &a)), (Some(0.6), None));
    }
    let (m, _, b) = fleet(json!({"maxUsage": {"unified7d": 0.6, "unified7dFable": 0.8}}), json!(0.98));
    assert_eq!(["unified7d", "unified7dFable", "unified5h"].map(|k| cap(&m, k, &b)), [Some(0.6), Some(0.8), None]);
    let (m, _, b) = fleet(json!({"maxUsage": {"default": 0.5, "unified7dFable": 0.8}}), json!(0.98));
    assert_eq!(["unified5h", "unified7dFable"].map(|k| cap(&m, k, &b)), [Some(0.5), Some(0.8)]);
}

// js: account-max-usage.test.js:51
// js: account-max-usage.test.js:61
// js: account-max-usage.test.js:77
// js: account-max-usage.test.js:99
// js: account-max-usage.test.js:108
// js: account-max-usage.test.js:259
#[test]
fn a_cap_stops_what_its_window_meters() {
    // The cap, the readings, and what stops Fable and Opus.
    let both = json!({"unified7d": 0.6, "unified7dFable": 0.8});
    let shared = json!({"unified5h": 0.6, "unified7d": 0.6});
    for (max_usage, readings, fable, opus) in [
        (
            json!({"unified7dFable": 0.8}),
            json!({"unified5h": 0.1, "unified7d": 0.2, "unified7dFable": 0.8}),
            Some("unified7dFable"),
            None,
        ),
        (shared.clone(), json!({"unified5h": 0.6, "unified7d": 0.1}), Some("unified5h"), Some("unified5h")),
        (shared, json!({"unified5h": 0.1, "unified7d": 0.61}), Some("unified7d"), Some("unified7d")),
        (both.clone(), json!({"unified7d": 0.5, "unified7dFable": 0.7}), None, None),
        (both.clone(), json!({"unified7d": 0.5, "unified7dFable": 0.8}), Some("unified7dFable"), None),
        (both.clone(), json!({"unified7d": 0.6, "unified7dFable": 0.1}), Some("unified7d"), Some("unified7d")),
        (both, json!({"unified7d": 0.6, "unified7dFable": null}), Some("unified7d"), Some("unified7d")),
        (json!({"unified7d": 0.6}), json!({"unified7d": 0.59}), None, None),
        (json!({"unified7d": 0.6}), json!({"unified7d": 0.6}), Some("unified7d"), Some("unified7d")),
        // A cap of 0 is reached without a reading.
        (json!({"unified7dFable": 0}), json!({}), Some("unified7dFable"), None),
    ] {
        let (m, _, b) = fleet(json!({"maxUsage": max_usage}), json!(0.98));
        set_quota(&b, readings.clone());
        let what = format!("{max_usage} {readings}");
        assert_eq!(capped_by(&m, &b, FABLE).as_deref(), fable, "{what}");
        assert_eq!(capped_by(&m, &b, OPUS).as_deref(), opus, "{what}");
        if fable.is_some() && opus.is_none() {
            assert_eq!(capped_by(&m, &b, None), None);
        }
    }
}

// js: account-max-usage.test.js:117
// js: account-max-usage.test.js:163
// js: account-max-usage.test.js:182
#[test]
fn a_cap_reads_live_windows_and_the_advisors_family() {
    let (m, a, b) = fleet(json!({"maxUsage": {"unified7d": 0.6}}), json!(0.98));
    set_quota(&b, json!({"unified7d": 0.9, "unified7dReset": now_ms() - 1000.0}));
    assert_eq!((capped_by(&m, &b, OPUS), b.borrow().quota.unified_7d), (None, None));
    set_quota(&a, json!({"unified7d": 0.7, "unified7dFable": 0.9}));
    assert_eq!((capped_by(&m, &a, FABLE), m.unavailable_reason(&a, FABLE, None)), (None, None));

    let (m, _, b) = fleet(json!({"maxUsage": {"unified7dFable": 0.8}}), json!(0.98));
    set_quota(&b, json!({"unified7dFable": 0.85}));
    assert_eq!(m.unavailable_reason(&b, OPUS, FABLE), Some("advisor-capped"));
}

// js: max-usage-paths.test.js:148
#[test]
fn cap_bars_asks_for_the_advisor_unless_it_is_only_preferred() {
    for (mode, advisor) in [("strict", Some("unified7dFable")), ("prefer", None)] {
        let options = ManagerOptions { advisor_eligibility: json!(mode), ..Default::default() };
        let m = manager_with(json!([oauth("c", json!({"maxUsage": {"unified7dFable": 0.7}}))]), json!(0.98), options);
        let c = m.account(0).unwrap();
        set_quota(&c, json!({"unified7dFable": 0.8}));
        let bars = |model, advisor| m.cap_bars(&c, model, advisor, CapQuery::default());
        assert_eq!(bars(OPUS, None), None);
        assert_eq!(bars(OPUS, FABLE).as_deref(), advisor);
        assert_eq!(bars(FABLE, None).as_deref(), Some("unified7dFable"));
        assert_eq!(m.pin_bars(&c, FABLE, None, Provider::Codex).as_deref(), Some("provider"));
        assert_eq!(m.pin_bars(&c, FABLE, None, Provider::Anthropic).as_deref(), Some("unified7dFable"));
    }
}

// js: account-max-spend.test.js:62
// js: account-max-spend.test.js:75
#[test]
fn the_money_cap_is_judged_first_and_lifts_with_the_month() {
    let (m, _, b) = fleet(json!({"maxSpend": 20}), json!(0.98));
    let spend = |used| b.update(|a| a.quota.spend = usd(used));
    spend(1435.0);
    assert_eq!((capped_by(&m, &b, OPUS), m.unavailable_reason(&b, OPUS, None)), (None, None));
    spend(2000.0);
    assert_eq!(
        (capped_by(&m, &b, OPUS).as_deref(), m.unavailable_reason(&b, OPUS, None)),
        (Some("spend"), Some("spend-capped"))
    );
    spend(0.0);
    assert_eq!(capped_by(&m, &b, OPUS), None);

    let (m, _, b) = fleet(json!({"maxSpend": 20, "maxUsage": 0.5}), json!(0.98));
    set_quota(&b, json!({"unified5h": 1.0, "unified7d": 0.6}));
    b.update(|a| a.quota.spend = usd(2000.0));
    assert_eq!(capped_by(&m, &b, OPUS).as_deref(), Some("spend"));
    set_quota(&b, json!({"unified5h": 0.1}));
    b.update(|a| a.quota.spend = usd(0.0));
    assert_eq!(capped_by(&m, &b, OPUS).as_deref(), Some("unified7d"));
}

/// Past its money cap with quota left: 20% of the session, 30% of the week, 40% of Fable's, and `readings` over that.
fn past_the_cap(extra: Value, readings: Value) -> (Rc<AccountManager>, AccountRef) {
    let mut entry = oauth("budget", json!({"maxSpend": 10, "allowExtraUsage": true}));
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    let m = manager(json!([entry]));
    let b = m.account(0).unwrap();
    b.update(|a| a.quota.spend = usd(2000.0));
    set_quota(
        &b,
        json!({"unified5h": 0.2, "unified5hReset": now_ms() + 4.0 * HOUR, "unified7d": 0.3,
        "unified7dReset": now_ms() + 3.0 * DAY, "unified7dFable": 0.4, "unified7dFableReset": now_ms() + 3.0 * DAY}),
    );
    set_quota(&b, readings);
    (m, b)
}

// js: account-max-spend.test.js:121
// js: account-max-spend.test.js:132
// js: account-max-spend.test.js:140
// js: account-max-spend.test.js:148
// js: account-max-spend.test.js:165
// js: account-max-spend.test.js:173
// js: account-max-spend.test.js:182
// js: account-max-spend.test.js:188
// js: account-max-spend.test.js:196
#[test]
fn past_the_money_cap_only_what_is_provably_free_is_served() {
    const CAPPED: Option<&str> = Some("spend-capped");
    let past = now_ms() - 1000.0;
    let no_week = json!({"unified7d": null, "unified7dReset": null, "weeklyWindowStated": false});
    let no_session = json!({"unified5h": null, "unified5hReset": null, "sessionWindowStated": false});
    let and = |mut base: Value, key: &str, value: f64| {
        base[key] = json!(value);
        base
    };
    for (readings, any, opus, fable, sonnet) in [
        (json!({}), None, None, None, None),
        (json!({"unified5h": 1.0}), CAPPED, CAPPED, CAPPED, CAPPED),
        (json!({"unified7d": 1.0}), CAPPED, CAPPED, CAPPED, CAPPED),
        (json!({"unified7d": 1.3}), CAPPED, CAPPED, CAPPED, CAPPED),
        // Past the threshold it is a preference, not the money cap.
        (json!({"unified7d": 0.99}), Some("quota"), Some("quota"), Some("quota"), Some("quota")),
        (json!({"unified7dFable": 1.0}), None, None, CAPPED, None),
        (json!({"unified5h": null}), CAPPED, CAPPED, CAPPED, CAPPED),
        (json!({"unified7d": null}), CAPPED, CAPPED, CAPPED, CAPPED),
        (json!({"unified5h": 0.1, "unified5hReset": past}), CAPPED, CAPPED, CAPPED, CAPPED),
        (json!({"unified7d": 0.1, "unified7dReset": past}), CAPPED, CAPPED, CAPPED, CAPPED),
        (json!({"unifiedStatus": "rejected", "unifiedStatusSeenAt": now_ms()}), CAPPED, CAPPED, CAPPED, CAPPED),
        (no_week.clone(), None, None, None, None),
        (and(no_week, "unified5h", 1.0), CAPPED, CAPPED, CAPPED, CAPPED),
        (no_session.clone(), None, None, None, None),
        (and(no_session, "unified7d", 1.0), CAPPED, CAPPED, CAPPED, CAPPED),
    ] {
        let (m, b) = past_the_cap(json!({}), readings.clone());
        let reasons = [None, OPUS, FABLE, SONNET].map(|model| m.unavailable_reason(&b, model, None));
        assert_eq!(reasons, [any, opus, fable, sonnet], "{readings}");
    }
}

// js: account-max-spend.test.js:156
// js: account-max-spend.test.js:204
// js: account-max-spend.test.js:218
#[test]
fn the_money_cap_covers_learned_families_and_the_advisor() {
    let opus_at = |used: f64| json!({"scopedWeekly": {"opus": {"utilization": used, "resetAt": now_ms() + 3.0 * DAY}}});
    let (m, b) = past_the_cap(json!({}), opus_at(1.0));
    let bars = |m: &AccountManager, b: &AccountRef, model, advisor| m.cap_bars(b, model, advisor, CapQuery::default());
    assert_eq!(m.unavailable_reason(&b, OPUS, None), Some("spend-capped"));
    assert_eq!(bars(&m, &b, FABLE, OPUS).as_deref(), Some("spend"));
    set_quota(&b, opus_at(0.5));
    assert_eq!(m.unavailable_reason(&b, OPUS, None), None);

    let (m, b) = past_the_cap(json!({}), json!({"unified7dFable": 1.0}));
    assert_eq!((bars(&m, &b, OPUS, None), bars(&m, &b, OPUS, FABLE).as_deref()), (None, Some("spend")));
    assert_eq!(m.unavailable_reason(&b, OPUS, FABLE), Some("spend-capped"));
    m.set_advisor_eligibility(&json!("prefer"));
    assert_eq!(bars(&m, &b, OPUS, FABLE), None);

    let (m, b) = past_the_cap(json!({"maxUsage": 0.15}), json!({}));
    assert_eq!(capped_by(&m, &b, OPUS).as_deref(), Some("unified5h"));
    assert_eq!(m.unavailable_reason(&b, OPUS, None), Some("capped"));
}
