use std::cell::Cell;

use serde_json::{Value, json};

use super::*;
use crate::js::value::deep_equal;

const MINUTE: f64 = 60_000.0;

fn defaults() -> CompactSettings {
    CompactSettings {
        margin: DEFAULT_MARGIN,
        min_body_bytes: DEFAULT_MIN_BODY_BYTES,
        cooldown_ms: DEFAULT_COOLDOWN_SECONDS * 1000.0,
    }
}

// js: compact-before-switch.test.js:16
#[test]
fn the_setting_is_off_unless_it_is_true_or_an_object() {
    for raw in [json!(null), json!(false), json!(0), json!(1), json!("true"), json!("on"), json!([])] {
        assert_eq!(resolve_compact_before_switch(&raw), None, "{raw} is off");
    }
    assert_eq!(resolve_compact_before_switch(&json!(true)), Some(defaults()));
    assert_eq!(resolve_compact_before_switch(&json!({})), Some(defaults()));
    let d = defaults();
    assert_eq!((d.margin, d.min_body_bytes, d.cooldown_ms), (0.04, 400_000.0, 1_800_000.0));
}

// js: compact-before-switch.test.js:25
#[test]
fn each_field_that_is_not_a_usable_number_takes_its_default() {
    let resolve = |raw: Value| resolve_compact_before_switch(&raw).unwrap();
    assert_eq!(
        resolve(json!({"margin": 0.1, "minBodyBytes": 1000, "cooldownSeconds": 60})),
        CompactSettings { margin: 0.1, min_body_bytes: 1000.0, cooldown_ms: 60_000.0 }
    );
    // NaN and Infinity cannot be written in JSON; the config can hold null.
    for margin in [json!(0), json!(1), json!(-0.1), json!(2), json!("0.1"), json!(null)] {
        assert_eq!(resolve(json!({"margin": margin})).margin, DEFAULT_MARGIN, "margin {margin}");
    }
    for v in [json!(0), json!(-1), json!("1000"), json!(null)] {
        assert_eq!(resolve(json!({"minBodyBytes": v})).min_body_bytes, DEFAULT_MIN_BODY_BYTES, "{v}");
        assert_eq!(resolve(json!({"cooldownSeconds": v})).cooldown_ms, DEFAULT_COOLDOWN_SECONDS * 1000.0, "{v}");
    }
    assert_eq!(
        resolve(json!({"margin": "wide", "minBodyBytes": 5000})),
        CompactSettings { min_body_bytes: 5000.0, ..defaults() }
    );
}

fn window(bucket: &str, utilization: Option<f64>, threshold: f64) -> SwitchWindow {
    SwitchWindow { bucket: bucket.into(), utilization, threshold }
}

/// The facts of a request that is asked; each test changes one.
fn standard_windows() -> Vec<SwitchWindow> {
    vec![window("unified5h", Some(0.95), 0.98), window("unified7d", Some(0.40), 0.98)]
}

fn facts<'a>(asks: &'a CompactAsks, windows: &'a [SwitchWindow]) -> CompactFacts<'a> {
    CompactFacts {
        settings: Some(defaults()),
        body_bytes: 431_702.0,
        pin_key: Some("sess~conv"),
        session_id: Some("sess"),
        windows: Some(windows),
        asks,
    }
}

fn asks_at(start: f64, max_entries: usize) -> (Rc<Cell<f64>>, CompactAsks) {
    let now = Rc::new(Cell::new(start));
    let read = now.clone();
    (now, CompactAsks::new(Rc::new(move || read.get()), max_entries))
}

// js: compact-before-switch.test.js:60
#[test]
fn a_long_conversation_inside_the_margin_is_asked() {
    let (_, asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let windows = standard_windows();
    let d = decide_compact_before_switch(facts(&asks, &windows));
    assert!(d.ask);
    assert_eq!(d.window.unwrap().bucket, "unified5h");
}

// js: compact-before-switch.test.js:66
#[test]
fn the_weekly_window_that_gates_the_model_asks_as_well() {
    let (_, asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let windows = [window("unified5h", Some(0.10), 0.98), window("unified7dFable", Some(0.87), 0.90)];
    let d = decide_compact_before_switch(facts(&asks, &windows));
    assert!(d.ask);
    assert_eq!(d.window.unwrap().bucket, "unified7dFable");
}

// js: compact-before-switch.test.js:75
#[test]
fn the_margin_is_measured_from_each_windows_own_threshold() {
    let (_, asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let at = |utilization, threshold| {
        let windows = [window("unified5h", Some(utilization), threshold)];
        let d = decide_compact_before_switch(facts(&asks, &windows));
        (d.ask, d.reason)
    };
    assert_eq!(at(0.939, 0.98).1, "not-near");
    assert!(at(0.94, 0.98).0, "the margin is inclusive at its lower edge");
    assert!(at(0.979, 0.98).0);
    assert_eq!(at(0.98, 0.98).1, "at-threshold");
    assert!(at(0.57, 0.6).0);
    assert_eq!(at(0.95, 0.6).1, "at-threshold");
}

// js: compact-before-switch.test.js:86
#[test]
fn an_account_at_either_threshold_is_not_asked() {
    let (_, asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let windows = [window("unified5h", Some(0.95), 0.98), window("unified7d", Some(0.99), 0.98)];
    let d = decide_compact_before_switch(facts(&asks, &windows));
    assert_eq!(d, CompactDecision { ask: false, reason: "at-threshold", window: None });
}

// js: compact-before-switch.test.js:94
#[test]
fn everything_short_of_the_full_set_of_facts_forwards() {
    let (_, asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let windows = standard_windows();
    let all = facts(&asks, &windows);
    let reason = |f| decide_compact_before_switch(f).reason;
    assert_eq!(reason(CompactFacts { settings: None, ..all }), "off");
    assert_eq!(reason(CompactFacts { session_id: None, ..all }), "no-session");
    assert_eq!(reason(CompactFacts { pin_key: None, ..all }), "no-session");
    assert_eq!(reason(CompactFacts { body_bytes: 399_999.0, ..all }), "small-body");
    assert!(decide_compact_before_switch(CompactFacts { body_bytes: 400_000.0, ..all }).ask);
    assert_eq!(reason(CompactFacts { body_bytes: f64::NAN, ..all }), "small-body");
    assert_eq!(reason(CompactFacts { windows: None, ..all }), "no-account");
    assert_eq!(reason(CompactFacts { windows: Some(&[]), ..all }), "no-account");
    let unread = [window("unified5h", None, 0.98), window("unified7d", None, 0.98)];
    assert_eq!(reason(CompactFacts { windows: Some(&unread), ..all }), "not-near");
}

// js: compact-before-switch.test.js:110
#[test]
fn the_decision_writes_nothing() {
    let (_, asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let windows = standard_windows();
    assert!(decide_compact_before_switch(facts(&asks, &windows)).ask);
    assert!(decide_compact_before_switch(facts(&asks, &windows)).ask);
    assert_eq!(asks.asked, 0);
    assert!(asks.conversations.is_empty());
}

// js: compact-before-switch.test.js:118
#[test]
fn a_conversation_is_asked_once_per_cooldown() {
    let (now, mut asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let windows = standard_windows();
    let cooldown = defaults().cooldown_ms;
    assert!(decide_compact_before_switch(facts(&asks, &windows)).ask);
    asks.record("sess~conv", "sess", 431_702.0, cooldown);
    let sized = |body_bytes| decide_compact_before_switch(CompactFacts { body_bytes, ..facts(&asks, &windows) });
    assert_eq!(sized(433_702.0).reason, "conversation-cooldown");
    now.set(now.get() + cooldown - 1.0);
    assert_eq!(sized(863_404.0).reason, "conversation-cooldown");
    now.set(now.get() + 1.0);
    assert!(sized(431_702.0).ask, "asked again once the cooldown has run");
}

// js: compact-before-switch.test.js:132
#[test]
fn a_session_is_asked_once_per_two_minutes_then_only_on_a_body_as_large() {
    let (now, mut asks) = asks_at(1_000_000.0, MAX_COMPACT_ASKS);
    let windows = standard_windows();
    let cooldown = defaults().cooldown_ms;
    asks.record("sess~conv", "sess", 431_702.0, cooldown);
    // The turn retried after compaction opens with the summary: a new key.
    let compacted = |session_id: &str, pin_key: &str, body_bytes| {
        let f = facts(&asks, &windows);
        decide_compact_before_switch(CompactFacts {
            session_id: Some(session_id),
            pin_key: Some(pin_key),
            body_bytes,
            ..f
        })
    };
    assert_eq!(compacted("sess", "sess~summary", 863_404.0).reason, "session-gap");
    now.set(now.get() + SESSION_GAP_MS);
    assert_eq!(compacted("sess", "sess~summary", 410_000.0).reason, "session-smaller");
    assert!(compacted("sess", "sess~summary", 431_702.0).ask, "grown back to the size asked");
    assert!(compacted("other", "other~c", 410_000.0).ask);
    now.set(now.get() + cooldown);
    assert!(compacted("sess", "sess~summary", 410_000.0).ask, "the session record expires with the cooldown");
}

// js: compact-before-switch.test.js:150
#[test]
fn the_session_record_keeps_the_largest_body_asked() {
    let (now, mut asks) = asks_at(0.0, MAX_COMPACT_ASKS);
    let cooldown = defaults().cooldown_ms;
    asks.record("s~big", "s", 900_000.0, cooldown);
    now.set(now.get() + 3.0 * MINUTE);
    asks.record("s~small", "s", 500_000.0, cooldown);
    now.set(now.get() + 3.0 * MINUTE);
    assert_eq!(asks.blocks("s~third", "s", 600_000.0, cooldown, asks.now()), Some("session-smaller"));
    assert_eq!(asks.blocks("s~third", "s", 900_000.0, cooldown, asks.now()), None);
    assert_eq!(asks.asked, 2);
}

// js: compact-before-switch.test.js:162
#[test]
fn the_record_is_bounded() {
    let (now, mut asks) = asks_at(0.0, 3);
    let cooldown = defaults().cooldown_ms;
    for i in 0..5 {
        asks.record(&format!("s{i}~c"), &format!("s{i}"), 500_000.0, cooldown);
        now.set(now.get() + 1000.0);
    }
    let keys = |map: &IndexMap<String, AskRecord>| map.keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&asks.conversations), ["s2~c", "s3~c", "s4~c"]);
    assert_eq!(keys(&asks.sessions), ["s2", "s3", "s4"]);
    assert_eq!(asks.blocks("s0~c", "s0", 500_000.0, cooldown, asks.now()), None);
    now.set(now.get() + cooldown);
    asks.record("late~c", "late", 500_000.0, cooldown);
    assert_eq!(keys(&asks.conversations), ["late~c"]);
    assert_eq!(keys(&asks.sessions), ["late"]);
    assert_eq!(asks.asked, 6);
}

// js: compact-before-switch.test.js:177
#[test]
fn the_message_carries_bytes_over_four_and_a_maximum_just_below() {
    assert_eq!(prompt_too_long_counts(431_702.0), (107_926.0, 107_000.0));
    assert_eq!(prompt_too_long_counts(400_000.0), (100_000.0, 99_000.0));
    for bytes in [1.0, 7.0, 4000.0, 4001.0, 400_000.0, 431_702.0, 3_999_999.0, 64.0 * 1024.0 * 1024.0] {
        let (tokens, maximum) = prompt_too_long_counts(bytes);
        assert!(maximum >= 1.0 && maximum < tokens, "{bytes} bytes: {tokens} > {maximum}");
        assert!(tokens - maximum <= 1000.0, "{bytes} bytes: the gap stays small");
    }
    let body = js::parse(&prompt_too_long_body(431_702.0)).unwrap();
    assert_eq!(
        body,
        json!({"type": "error", "error": {"type": "invalid_request_error",
            "message": "prompt is too long: 107926 tokens > 107000 maximum"}})
    );
}

// js: compact-before-switch.test.js:280
#[test]
fn status_reports_the_setting_as_resolved_and_the_counter() {
    let mut asks = CompactAsks::default();
    let same = |got: Value, want: Value| assert!(deep_equal(&got, &want), "{got}");
    same(compact_before_switch_status(&Value::Null, Some(&asks)), json!({"enabled": false, "asked": 0}));
    same(compact_before_switch_status(&json!("yes"), None), json!({"enabled": false, "asked": 0}));
    asks.record("s~c", "s", 500_000.0, 1000.0);
    same(
        compact_before_switch_status(&json!(true), Some(&asks)),
        json!({"enabled": true, "margin": 0.04, "minBodyBytes": 400_000, "cooldownSeconds": 1800, "asked": 1}),
    );
    same(
        compact_before_switch_status(&json!({"margin": 0.1, "cooldownSeconds": "soon"}), Some(&asks)),
        json!({"enabled": true, "margin": 0.1, "minBodyBytes": 400_000, "cooldownSeconds": 1800, "asked": 1}),
    );
    same(compact_before_switch_status(&json!(false), Some(&asks)), json!({"enabled": false, "asked": 1}));
}
