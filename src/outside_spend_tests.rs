use serde_json::json;

use super::*;
use crate::js::date::iso_string;

const DAY: f64 = 24.0 * 3_600_000.0;
const WEEK: &str = "unified7d";

fn reset() -> f64 {
    1_800_000_000_000.0 + 5.0 * DAY
}

fn observe(t: &mut OutsideSpendTracker, utilization: f64, reset_at: impl Into<Option<f64>>, activity: &str, now: f64) {
    t.observe(0, WEEK, utilization, reset_at.into(), activity, now);
}

fn view(t: &OutsideSpendTracker, now: f64) -> OutsideSpendView {
    t.view(0, WEEK, now)
}

fn of(share: Option<f64>, state: OutsideSpendState, since: f64) -> OutsideSpendView {
    OutsideSpendView { share, state, since: Some(iso_string(since)) }
}

#[track_caller]
fn share(v: &OutsideSpendView, expected: f64) {
    let share = v.share.unwrap();
    assert!((share - expected).abs() < 1e-9, "share {share}");
}

// js: outside-spend.test.js:36
#[test]
fn an_idle_rise_to_the_next_reading_is_outside_spend() {
    let mut t = OutsideSpendTracker::new();
    observe(&mut t, 0.30, reset(), "seq:4", 1000.0);
    assert_eq!(view(&t, 1000.0), of(None, OutsideSpendState::NotObserved, 1000.0));
    observe(&mut t, 0.34, reset(), "seq:4", 2000.0);
    assert_eq!(view(&t, 2000.0).state, OutsideSpendState::Measured);
    share(&view(&t, 2000.0), 0.04);
}

// js: outside-spend.test.js:46
#[test]
fn a_rise_while_the_proxy_served_is_not_counted() {
    let mut t = OutsideSpendTracker::new();
    observe(&mut t, 0.30, reset(), "seq:4", 1000.0);
    observe(&mut t, 0.40, reset(), "seq:5", 2000.0);
    assert_eq!(view(&t, 2000.0), of(None, OutsideSpendState::NotMeasurable, 1000.0));
}

// js: outside-spend.test.js:53
#[test]
fn only_idle_intervals_add_up() {
    let mut t = OutsideSpendTracker::new();
    observe(&mut t, 0.30, reset(), "seq:1", 1000.0);
    observe(&mut t, 0.30, reset(), "seq:1", 2000.0);
    assert_eq!(view(&t, 2000.0).share, Some(0.0));
    observe(&mut t, 0.50, reset(), "seq:2", 3000.0);
    observe(&mut t, 0.53, reset(), "seq:2", 4000.0);
    assert_eq!(view(&t, 4000.0).state, OutsideSpendState::Measured);
    share(&view(&t, 4000.0), 0.03);
}

// js: outside-spend.test.js:65
#[test]
fn a_small_drop_is_noise_a_large_one_a_new_window() {
    let mut t = OutsideSpendTracker::new();
    observe(&mut t, 0.30, None, "seq:1", 1000.0);
    observe(&mut t, 0.34, None, "seq:1", 2000.0);
    observe(&mut t, 0.33, None, "seq:1", 3000.0);
    share(&view(&t, 3000.0), 0.04);
    observe(&mut t, 0.02, None, "seq:1", 4000.0);
    assert_eq!(view(&t, 4000.0).state, OutsideSpendState::NotObserved);
    assert_eq!(view(&t, 4000.0).since, Some(iso_string(4000.0)));
}

// js: outside-spend.test.js:76
#[test]
fn a_wobbling_reading_never_counts_twice() {
    let mut t = OutsideSpendTracker::new();
    let mut at = 1000.0;
    for u in [0.30, 0.31, 0.30, 0.31, 0.30, 0.31, 0.30, 0.31] {
        at += 1000.0;
        observe(&mut t, u, reset(), "seq:1", at);
    }
    assert_eq!(view(&t, at).state, OutsideSpendState::Measured);
    share(&view(&t, at), 0.01);
}

// js: outside-spend.test.js:85
#[test]
fn a_served_rise_raises_the_mark() {
    let mut t = OutsideSpendTracker::new();
    observe(&mut t, 0.30, reset(), "seq:1", 1000.0);
    observe(&mut t, 0.40, reset(), "seq:2", 2000.0);
    observe(&mut t, 0.38, reset(), "seq:2", 3000.0);
    observe(&mut t, 0.41, reset(), "seq:2", 4000.0);
    share(&view(&t, 4000.0), 0.01);
}

// js: outside-spend.test.js:94
#[test]
fn an_earlier_reset_does_not_restart_the_window() {
    let mut t = OutsideSpendTracker::new();
    t.observe(0, "unified7dFable", 0.10, Some(reset()), "seq:1", 1000.0);
    t.observe(0, "unified7dFable", 0.15, Some(reset() - 2.0 * DAY), "seq:1", 2000.0);
    let v = t.view(0, "unified7dFable", 2000.0);
    assert_eq!(v.state, OutsideSpendState::Measured);
    share(&v, 0.05);
}

// js: outside-spend.test.js:103
#[test]
fn a_moved_reset_starts_a_new_window_and_a_passed_one_stops_reporting() {
    let mut t = OutsideSpendTracker::new();
    observe(&mut t, 0.30, 10_000.0, "seq:1", 1000.0);
    observe(&mut t, 0.35, 10_000.0, "seq:1", 2000.0);
    assert_eq!(view(&t, 2000.0).state, OutsideSpendState::Measured);
    assert_eq!(view(&t, 10_000.0).state, OutsideSpendState::NotObserved, "the window is over");
    observe(&mut t, 0.36, 10_000.0 + 7.0 * DAY, "seq:1", 3000.0);
    assert_eq!(view(&t, 3000.0).state, OutsideSpendState::NotObserved, "new window, first reading");
}

// js: outside-spend.test.js:113
#[test]
fn the_windows_survive_a_restart() {
    let mut t1 = OutsideSpendTracker::new();
    observe(&mut t1, 0.30, reset(), "seq:1", 1000.0);
    observe(&mut t1, 0.34, reset(), "seq:1", 2000.0);
    let saved = js::parse(&js::stringify(&t1.export(0))).unwrap();
    assert!(saved[WEEK].get("lastActivity").is_none(), "the process-local stamp is not saved");
    let mut t2 = OutsideSpendTracker::new();
    t2.restore(0, &saved, 3000.0);
    // The same stamp as before the restart must still not count as idle.
    observe(&mut t2, 0.50, reset(), "seq:1", 4000.0);
    assert_eq!(view(&t2, 4000.0).state, OutsideSpendState::Measured);
    share(&view(&t2, 4000.0), 0.04);
}

// js: outside-spend.test.js:129
#[test]
fn restore_drops_garbage_and_windows_that_are_over() {
    let mut t = OutsideSpendTracker::new();
    let garbage = json!({
        "unified7d": {"lastU": "x"},
        "unified7dFable": {"lastU": 0.1, "lastAt": 1, "since": 1, "resetAt": 5},
        "": {},
    });
    t.restore(0, &garbage, 10.0);
    assert!(t.view_all(0, 10.0).is_empty());
    t.restore(0, &json!(null), 10.0);
    t.restore(0, &json!([1, 2]), 10.0);
    assert!(t.view_all(0, 10.0).is_empty());
}

// js: outside-spend.test.js:138
#[test]
fn remap_accounts_follows_a_reindexing_and_drops_removed_accounts() {
    let mut t = OutsideSpendTracker::new();
    t.observe(0, WEEK, 0.1, Some(reset()), "seq:0", 1.0);
    t.observe(1, WEEK, 0.2, Some(reset()), "seq:0", 1.0);
    t.remap_accounts(&|i| (i != 0).then_some(0));
    assert_eq!(t.view_all(0, 2.0).keys().collect::<Vec<_>>(), [WEEK]);
    assert!(t.view_all(1, 2.0).is_empty());
}

#[test]
fn a_reindex_keeps_scoped_windows_and_forget_drops_them() {
    let mut t = OutsideSpendTracker::new();
    t.observe(1, "scoped:opus", 0.2, None, "a", 1000.0);
    t.observe(2, WEEK, 0.2, None, "a", 1000.0);
    t.remap_accounts(&|i| (i == 1).then_some(0));
    assert_eq!(t.view_all(0, 1000.0).keys().collect::<Vec<_>>(), ["scoped:opus"]);
    assert!(t.view_all(2, 1000.0).is_empty());
    t.forget(0);
    assert!(t.view_all(0, 1000.0).is_empty());
    assert_eq!(outside_spend_key("scoped:fable"), "unified7dFable");
    assert_eq!(outside_spend_key("scoped:sonnet"), "unified7dSonnet");
    assert_eq!(outside_spend_key("scoped:opus"), "scoped:opus");
}
