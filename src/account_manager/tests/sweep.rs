//! Expired windows and stale readings.

use super::*;
use crate::clock::freeze;
use crate::js::date;

const STALE: f64 = 30.0 * 60_000.0;
const WEEK: f64 = 7.0 * DAY;

fn now0() -> f64 {
    date::parse("2026-11-02T12:00:00Z")
}

fn one(extra: Value) -> (Rc<AccountManager>, AccountRef) {
    let m = manager(json!([oauth("a", extra)]));
    let account = m.account(0).unwrap();
    (m, account)
}

/// The windows of an account as `(utilization, reset, seen at)`.
fn window(a: &AccountRef, bucket: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
    a.with(|a| (a.quota.utilization(bucket), a.quota.reset_of(bucket), a.quota.seen_at(bucket)))
}

const GONE: (Option<f64>, Option<f64>, Option<f64>) = (None, None, None);

// js: status-expired-windows.test.js:73
// js: status-expired-windows.test.js:59
#[test]
fn a_window_is_cleared_at_its_reset() {
    let clock = freeze(now0());
    let reset = now0() + HOUR;
    let moments = [(-1.0, false), (0.0, true), (1.0, true)];
    for bucket in ["unified5h", "unified7d", "unified7dSonnet", "unified7dFable"] {
        for (offset, cleared) in moments {
            clock.set(now0());
            let (m, a) = one(json!({}));
            set_quota(
                &a,
                json!({bucket: 0.5, format!("{bucket}Reset"): reset, format!("{bucket}SeenAt"): now0(),
                "sessionWindowStated": true}),
            );
            clock.set(reset + offset);
            m.sweep_expired_quotas();
            let left = if cleared { GONE } else { (Some(0.5), Some(reset), Some(now0())) };
            assert_eq!(window(&a, bucket), left, "{bucket} {offset}");
            assert_eq!(a.borrow().session_reset_pending, cleared && bucket == "unified5h");
        }
    }
    for (offset, cleared) in moments {
        clock.set(now0());
        // A reset with no reading is no window that ran out; the verdict is recent.
        let (m, a) = one(json!({}));
        set_quota(
            &a,
            json!({"unified5hReset": reset, "unifiedStatus": "rejected", "unifiedStatusSeenAt": reset - 60_000.0,
            "scopedWeekly": {"mythos": {"utilization": 0.5, "resetAt": reset}}}),
        );
        let key = manager(json!([api_key("k", json!({}))]));
        let k = key.account(0).unwrap();
        set_quota(
            &k,
            json!({"tokensRemaining": 10, "tokensLimit": 100, "requestsRemaining": 1, "requestsLimit": 5,
            "resetsAt": date::iso_string(reset)}),
        );
        clock.set(reset + offset);
        m.sweep_expired_quotas();
        key.sweep_expired_quotas();
        assert_eq!(
            (a.borrow().quota.unified_status.as_deref(), a.borrow().session_reset_pending),
            (Some("rejected"), false)
        );
        assert_eq!(a.borrow().quota.scoped_weekly.len(), usize::from(!cleared));
        let standard = k.with(|k| {
            let q = &k.quota;
            [q.tokens_remaining, q.tokens_limit, q.requests_remaining, q.requests_limit]
        });
        assert_eq!(standard, if cleared { [None; 4] } else { [Some(10.0), Some(100.0), Some(1.0), Some(5.0)] });
        assert_eq!(k.borrow().quota.resets_at.is_none(), cleared);
    }
}

// js: status-expired-windows.test.js:73
#[test]
fn a_spent_family_reading_is_dropped_when_stale_unless_it_is_at_its_cap() {
    let clock = freeze(now0());
    let capped = json!({"maxUsage": {"unified7dFable": 1}});
    let tomorrow = json!(now0() + DAY);
    // The account, the reading, when it was seen, its reset, and whether it is still there now.
    for (extra, used, seen, reset, kept) in [
        (json!({}), 0.99, now0() - STALE + 1.0, tomorrow.clone(), true),
        (json!({}), 0.99, now0() - STALE, tomorrow.clone(), false),
        (capped.clone(), 0.99, now0() - STALE, tomorrow.clone(), false),
        (capped.clone(), 1.0, now0() - 6.0 * DAY, json!(now0() + 1.0), true),
        (capped.clone(), 1.0, now0() - 6.0 * DAY, json!(now0()), false),
        (capped.clone(), 1.0, now0() - WEEK + 1.0, json!(null), true),
        (capped, 1.0, now0() - WEEK, json!(null), false),
    ] {
        let (m, a) = one(extra);
        set_quota(&a, json!({"unified7dFable": used, "unified7dFableReset": reset, "unified7dFableSeenAt": seen}));
        m.sweep_expired_quotas();
        let expected = if kept { (Some(used), reset.as_f64(), Some(seen)) } else { GONE };
        assert_eq!(window(&a, "unified7dFable"), expected, "{used} {seen} {reset}");
    }
    drop(clock);
}

// js: max-usage-paths.test.js:102
// js: max-usage-paths.test.js:118
#[test]
fn a_reading_at_the_operators_cap_outlives_the_staleness() {
    let options = ManagerOptions { family_stale_ms: Some(60_000.0), ..Default::default() };
    let caps = json!({"maxUsage": {"unified7dFable": 0.7}, "switchThreshold": {"unified7dFable": 0.7}});
    let m = manager_with(json!([oauth("plain", json!({})), oauth("capped", caps)]), json!(0.98), options);
    let (plain, capped) = (m.account(0).unwrap(), m.account(1).unwrap());
    let seen = now_ms() - 10.0 * 60_000.0;
    for (account, used) in [(&plain, 0.99), (&capped, 0.72)] {
        set_quota(
            account,
            json!({"unified7dFable": used, "unified7dFableReset": now_ms() + 2.0 * DAY, "unified7dFableSeenAt": seen}),
        );
    }
    m.sweep_expired_quotas();
    let fable = |a: &AccountRef| a.borrow().quota.unified_7d_fable;
    assert_eq!((fable(&plain), fable(&capped)), (None, Some(0.72)));
    assert_eq!(m.cap_exceeded(&capped, FABLE).as_deref(), Some("unified7dFable"));
    for (days, left) in [(6.0, Some(0.72)), (8.0, None)] {
        set_quota(&capped, json!({"unified7dFableReset": null, "unified7dFableSeenAt": now_ms() - days * DAY}));
        m.sweep_expired_quotas();
        assert_eq!(fable(&capped), left);
    }
}

/// 10% of the session, 20% of the week, and this much of Fable's, whose reset is a week away.
fn spend_fable(a: &AccountRef, used: f64, seen: Option<f64>) {
    set_quota(
        a,
        json!({"unified5h": 0.1, "unified7d": 0.2, "unified7dFable": used,
        "unified7dFableReset": now_ms() + WEEK, "unified7dFableSeenAt": seen}),
    );
}

// js: family-bucket-staleness.test.js:29
// js: family-bucket-staleness.test.js:37
// js: family-bucket-staleness.test.js:48
// js: family-bucket-staleness.test.js:57
// js: family-bucket-staleness.test.js:69
// js: family-bucket-staleness.test.js:103
#[test]
fn a_family_is_asked_again_once_its_spent_reading_is_stale() {
    let long_ago = now_ms() - STALE - 1.0;
    let serves = |m: &AccountManager, a: &AccountRef, model| m.is_available(a, model, None);
    let (m, a) = one(json!({}));
    spend_fable(&a, 0.98, Some(now_ms()));
    assert_eq!((serves(&m, &a, FABLE), serves(&m, &a, OPUS)), (false, true));
    spend_fable(&a, 0.98, Some(long_ago));
    assert!(serves(&m, &a, FABLE));
    assert_eq!(window(&a, "unified7dFable"), GONE);
    spend_fable(&a, 0.98, Some(long_ago));
    set_quota(&a, json!({"unified7d": 0.99, "unified7dReset": now_ms() + HOUR}));
    assert!(!serves(&m, &a, FABLE), "the shared week still gates");

    let (m, a) = one(json!({}));
    spend_fable(&a, 0.98, None);
    assert!(!serves(&m, &a, FABLE));
    let seen = window(&a, "unified7dFable").2.unwrap();
    set_quota(&a, json!({"unified7dFableSeenAt": seen - STALE - 1.0}));
    assert!(serves(&m, &a, FABLE));

    spend_fable(&a, 0.5, Some(now_ms() - 30.0 * STALE));
    assert!(serves(&m, &a, FABLE) && window(&a, "unified7dFable").0 == Some(0.5));

    let (m, a) = one(json!({}));
    set_quota(
        &a,
        json!({"unified7d": 0.2, "unified7dSonnet": 0.99, "unified7dSonnetReset": now_ms() + WEEK,
        "unified7dSonnetSeenAt": long_ago}),
    );
    assert!(serves(&m, &a, SONNET) && window(&a, "unified7dSonnet") == GONE);
}

// js: family-bucket-staleness.test.js:77
// js: family-bucket-staleness.test.js:92
#[test]
fn an_answer_and_a_probe_both_renew_a_familys_reading() {
    let (m, a) = one(json!({}));
    spend_fable(&a, 0.98, Some(now_ms() - STALE - 1.0));
    assert!(m.is_available(&a, FABLE, None));
    m.update_quota(
        0,
        &unified(&[("7d_oi-utilization", "1.0"), ("7d_oi-reset", &seconds(now_ms() + WEEK))]),
        None,
        None,
    );
    assert!(!m.is_available(&a, FABLE, None) && window(&a, "unified7dFable").2.is_some());
    let fable = WindowReading { utilization: Some(0.0), reset_at: None };
    m.apply_usage_data(0, &crate::oauth::Usage { seven_day_fable: Some(fable), ..Default::default() });
    assert!(m.is_available(&a, FABLE, None) && window(&a, "unified7dFable").0 == Some(0.0));
}

// js: family-bucket-staleness.test.js:115
// js: family-bucket-staleness.test.js:126
#[test]
fn staleness_is_per_account_and_survives_a_restart() {
    let entries = json!([oauth("a", json!({})), oauth("b", json!({}))]);
    let m = manager(entries.clone());
    let (a, b) = (m.account(0).unwrap(), m.account(1).unwrap());
    spend_fable(&a, 0.98, Some(now_ms() - STALE - 1.0));
    spend_fable(&b, 0.98, Some(now_ms()));
    assert!(m.refresh_expired_quotas(None, None, None));
    assert_eq!((window(&a, "unified7dFable").0, window(&b, "unified7dFable").0), (None, Some(0.98)));
    let restored = manager(entries);
    restored.restore_quota_state(&m.export_quota_state());
    assert_eq!(window(&restored.account(1).unwrap(), "unified7dFable"), window(&b, "unified7dFable"));
}

// js: unified-status.test.js:24
// js: unified-status.test.js:33
// js: unified-status.test.js:42
// js: unified-status.test.js:56
// js: unified-status.test.js:69
// js: unified-status.test.js:118
#[test]
fn upstreams_rejection_bars_while_it_is_fresh() {
    let options = || ManagerOptions { status_stale_ms: Some(1000.0), ..Default::default() };
    let healthy = || {
        let m = manager_with(json!([oauth("a", json!({}))]), json!(0.98), options());
        let a = m.account(0).unwrap();
        set_quota(&a, json!({"unified5h": 0.1, "unified7d": 0.2, "unified7dReset": now_ms() + 3.0 * DAY}));
        (m, a)
    };
    let verdict = |m: &AccountManager, status| m.update_quota(0, &unified(&[("status", status)]), None, None);
    let reason = |m: &AccountManager, a: &AccountRef| m.unavailable_reason(a, None, None);
    for (status, expected) in [("rejected", Some("upstream-rejected")), ("allowed", None), ("allowed_warning", None)] {
        let (m, a) = healthy();
        verdict(&m, status);
        assert_eq!(reason(&m, &a), expected);
    }
    let (m, a) = healthy();
    verdict(&m, "rejected");
    verdict(&m, "allowed");
    assert_eq!(reason(&m, &a), None);
    // Stale; restored without a time, where the clock starts at the first use; gone with its session window.
    verdict(&m, "rejected");
    a.update(|a| *a.quota.unified_status_seen_at.as_mut().unwrap() -= 1001.0);
    assert_eq!((reason(&m, &a), a.borrow().quota.unified_status.clone()), (None, None));
    set_quota(&a, json!({"unifiedStatus": "rejected", "unifiedStatusSeenAt": null}));
    assert_eq!(reason(&m, &a), Some("upstream-rejected"));
    a.update(|a| *a.quota.unified_status_seen_at.as_mut().unwrap() -= 1001.0);
    assert_eq!(reason(&m, &a), None);
    set_quota(&a, json!({"unified5hReset": now_ms() + 1000.0}));
    verdict(&m, "rejected");
    assert_eq!(reason(&m, &a), Some("upstream-rejected"));
    set_quota(&a, json!({"unified5hReset": now_ms() - 1.0}));
    assert_eq!((reason(&m, &a), a.borrow().quota.unified_status.clone()), (None, None));
    verdict(&m, "rejected");
    m.clear_upstream_rejected(0);
    assert_eq!(reason(&m, &a), None);
}

// js: unified-status.test.js:89
#[test]
fn the_reason_names_whose_decision_it_was() {
    let m = manager(json!([oauth("a", json!({})), oauth("b", json!({})), oauth("c", json!({"disabled": true}))]));
    m.update_quota(0, &unified(&[("status", "rejected")]), None, None);
    set_quota(&m.account(1).unwrap(), json!({"unified5h": 0.99}));
    let reasons: Vec<_> = m.list().iter().map(|a| m.unavailable_reason(a, None, None)).collect();
    assert_eq!(reasons, [Some("upstream-rejected"), Some("quota"), Some("disabled")]);
}

// js: claude-session-window.test.js:466
#[test]
fn a_session_reading_on_a_plan_without_the_window_waits_for_its_reset_only() {
    let (m, a) = one(json!({}));
    let (reset, seen) = (now_ms() + HOUR, now_ms() - 60_000.0);
    set_quota(
        &a,
        json!({"unified5h": 0.99, "unified5hReset": reset, "unified5hSeenAt": seen, "sessionWindowStated": false}),
    );
    m.sweep_expired_quotas();
    assert_eq!(window(&a, "unified5h"), (Some(0.99), Some(reset), Some(seen)));
    assert_eq!(m.unavailable_reason(&a, None, None), Some("quota"));
    set_quota(&a, json!({"unified5hReset": null}));
    m.sweep_expired_quotas();
    assert_eq!((window(&a, "unified5h"), a.borrow().session_reset_pending), (GONE, false));
}

/// The end of a session window is an event for the switch that follows it. On a plan without the window it is one only
/// when the reading was keeping the account out.
#[test]
fn a_session_reset_is_kept_for_the_request_that_can_use_it() {
    for (stated, used, extra, pending) in [
        (true, 0.5, json!({}), true),
        (false, 0.5, json!({}), false),
        (false, 0.99, json!({}), true),
        (false, 0.7, json!({"maxUsage": 0.6}), true),
        (false, 0.3, json!({"maxUsage": 0}), true),
    ] {
        let (m, a) = one(extra);
        set_quota(&a, json!({"unified5h": used, "unified5hReset": now_ms() - 1000.0, "sessionWindowStated": stated}));
        m.sweep_expired_quotas();
        assert_eq!(a.borrow().session_reset_pending, pending, "{stated} {used}");
        assert!(!m.refresh_expired_quotas(None, None, None), "already cleared");
        assert!(!a.borrow().session_reset_pending, "spent on sight");
    }
    // With expiry routing on, a poll leaves the event, and so does a request that cannot be sent there.
    let options = ManagerOptions { expiry_routing: json!({"enabled": true}), ..Default::default() };
    let m = manager_with(json!([oauth("a", json!({})), oauth("b", json!({}))]), json!(0.98), options);
    let b = m.account(1).unwrap();
    set_quota(&b, json!({"unified5h": 0.5, "unified5hReset": now_ms() - 1000.0}));
    let pending = || b.borrow().session_reset_pending;
    m.refresh_expired_quotas(None, None, None);
    assert!(pending());
    m.refresh_expired_quotas(OPUS, Some(&[1].into()), None);
    assert!(pending());
    m.refresh_expired_quotas(OPUS, Some(&[].into()), None);
    assert!(!pending());
}
