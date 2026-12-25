use std::cell::Cell;

use serde_json::{Value, json};

use super::*;
use crate::js::value::deep_equal;

/// Far from the epoch, so that a slot number has a realistic size.
const T0: f64 = 400.0 * 24.0 * 3_600_000.0;
const HOUR: f64 = 3_600_000.0;

fn clock_at(start: f64) -> (Rc<Cell<f64>>, NowFn) {
    let now = Rc::new(Cell::new(start));
    let read = now.clone();
    (now, Rc::new(move || read.get()))
}

fn tracker_at(start: f64) -> (Rc<Cell<f64>>, ClientUsageTracker) {
    let (now, read) = clock_at(start);
    (now, ClientUsageTracker::new(read, usize::MAX))
}

fn requests(n: f64) -> UsageCounters {
    UsageCounters { requests: n, ..UsageCounters::default() }
}

fn input(n: f64) -> UsageCounters {
    UsageCounters { input_tokens: n, ..UsageCounters::default() }
}

fn both(requests: f64, input_tokens: f64) -> UsageCounters {
    UsageCounters { requests, input_tokens, ..UsageCounters::default() }
}

fn at(v: &Value) -> f64 {
    v.as_f64().unwrap()
}

fn keys(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

fn every_window(requests: u32, input: u32, output: u32) -> Value {
    let usage = json!({"requests": requests, "connections": 0, "inputTokens": input, "outputTokens": output});
    json!({"5h": usage, "24h": usage})
}

// js: client-usage.test.js:36
#[test]
fn the_tracker_aggregates_per_name_and_drops_unattributed_records() {
    let (_, mut t) = tracker_at(1000.0);
    t.record("alice", requests(1.0));
    t.record("alice", UsageCounters { input_tokens: 7.0, output_tokens: 3.0, ..UsageCounters::default() });
    t.record("", both(1.0, 99.0));
    t.record("", requests(1.0));
    let want = json!({"alice": {
        "requests": 1, "connections": 0, "inputTokens": 7, "outputTokens": 3, "lastUsed": "1970-01-01T00:00:01.000Z",
        "windows": every_window(1, 7, 3),
    }});
    let got = t.export();
    assert!(deep_equal(&got, &want), "{got}");
}

// js: client-usage.test.js:51
#[test]
fn restore_is_additive_and_survives_malformed_entries() {
    let (_, mut t) = tracker_at(5000.0);
    t.record("alice", UsageCounters { requests: 2.0, input_tokens: 10.0, output_tokens: 5.0, connections: 0.0 });
    t.restore(&json!({
        "alice": {"requests": 3, "inputTokens": 1, "outputTokens": 1, "lastUsed": "1970-01-01T00:00:02.000Z"},
        "bob": {"requests": 1, "inputTokens": 4, "outputTokens": 2, "lastUsed": "not-a-date"},
        "": {"requests": 9},
        "mallory": "not-an-object",
    }));
    let out = t.export();
    assert_eq!(at(&out["alice"]["requests"]), 5.0);
    assert_eq!(at(&out["alice"]["inputTokens"]), 11.0);
    assert_eq!(out["alice"]["lastUsed"], "1970-01-01T00:00:05.000Z");
    let bob = json!({"requests": 1, "connections": 0, "inputTokens": 4, "outputTokens": 2, "lastUsed": null});
    assert!(deep_equal(&out["bob"], &bob), "{out}");
    assert!(out.get("mallory").is_none());
    assert_eq!(keys(&out).len(), 2);
}

// js: client-usage.test.js:212
#[test]
fn export_keeps_a_hostile_client_name_as_a_plain_key() {
    let mut t = ClientUsageTracker::default();
    t.record("__proto__", requests(1.0));
    assert_eq!(at(&t.export()["__proto__"]["requests"]), 1.0);
}

// js: client-usage.test.js:223
#[test]
fn per_client_accounting_stays_uncapped() {
    let mut t = ClientUsageTracker::default();
    let n = DEFAULT_USAGE_DIMENSION_MAX_KEYS + 50;
    for i in 0..n {
        t.record(&format!("c{i}"), requests(1.0));
    }
    assert_eq!(keys(&t.export()).len(), n);
}

fn capped(max_keys: usize) -> ClientUsageTracker {
    ClientUsageTracker::new(Rc::new(clock::now_ms), max_keys)
}

// js: client-usage.test.js:229
#[test]
fn an_over_cap_value_folds_into_other_and_never_evicts_a_row() {
    let mut t = capped(3);
    t.record("a", both(1.0, 10.0));
    t.record("b", requests(1.0));
    t.record("c", requests(1.0));
    for name in ["d", "e", "f"] {
        t.record(name, both(1.0, 5.0));
    }
    let out = t.export();
    assert_eq!(keys(&out), ["(other)", "a", "b", "c"]);
    assert_eq!(at(&out["a"]["inputTokens"]), 10.0);
    assert_eq!(at(&out[OVERFLOW_KEY]["requests"]), 3.0);
    assert_eq!(at(&out[OVERFLOW_KEY]["inputTokens"]), 15.0);
    t.record("a", requests(1.0));
    assert_eq!(at(&t.export()["a"]["requests"]), 2.0);
}

// js: client-usage.test.js:252
#[test]
fn a_restored_snapshot_cannot_be_evicted_by_later_traffic() {
    let mut t = capped(2);
    t.restore(&json!({"old": {"requests": 7, "inputTokens": 70, "lastUsed": "2020-01-01T00:00:00.000Z"}}));
    t.record("new", requests(1.0));
    t.record("newer", requests(1.0));
    let out = t.export();
    assert_eq!(at(&out["old"]["requests"]), 7.0);
    assert_eq!(at(&out[OVERFLOW_KEY]["requests"]), 1.0);
}

// js: client-usage.test.js:262
#[test]
fn a_dimension_value_of_proto_lands_as_a_key() {
    let mut t = UsageDimensionTracker::default();
    assert_eq!(sanitize_usage_dimension_value("__proto__").as_deref(), Some("__proto__"));
    t.record("project", "__proto__", requests(1.0));
    assert_eq!(at(&t.export()["project"]["__proto__"]["requests"]), 1.0);
}

// js: client-usage.test.js:275
#[test]
fn a_dimension_name_that_is_not_an_identifier_is_refused() {
    let mut t = UsageDimensionTracker::default();
    t.record("__proto__", "v", requests(1.0));
    t.record("bad name!", "v", requests(1.0));
    assert_eq!(t.export(), json!({}));
}

// js: client-usage.test.js:282
#[test]
fn dimensions_are_resolved_from_configured_headers_only() {
    let proxy = json!({"usageDimensions": [
        {"name": "project", "header": "X-Teamclaude-Project"},
        {"name": "ref", "header": "x-teamclaude-ref"},
        {"name": "bad name!", "header": "x-ignored"},
        {"name": "creds", "header": "authorization"},
        {"name": "creds2", "header": "cookie"},
    ]});
    let headers = Headers::from([
        ("x-teamclaude-project", "skaile-dev"),
        ("x-claude-code-session-id", "sess-1"),
        ("authorization", "Bearer secret"),
        ("cookie", "a=b"),
    ]);
    let project = Dimension { name: "project".into(), key: "skaile-dev".into() };
    assert_eq!(resolve_usage_dimensions(&proxy, &headers), [project]);
    let mut names: Vec<String> = usage_dimension_header_names(&proxy).into_iter().collect();
    names.sort();
    names.retain(|name| !name.starts_with("x-teamrouter-"));
    assert_eq!(names, ["x-teamclaude-project", "x-teamclaude-ref"]);
    assert_eq!(resolve_usage_dimensions(&json!({}), &headers), []);
    assert_eq!(resolve_usage_dimensions(&Value::Null, &headers), []);
}

/// A header of ours is read under both names, whichever the config has, and neither goes upstream.
#[test]
fn a_dimension_header_of_ours_may_come_under_the_new_and_the_old_name() {
    let project = |key: &str| vec![Dimension { name: "project".into(), key: key.into() }];
    for configured in ["x-teamclaude-project", "X-TeamRouter-Project"] {
        let proxy = json!({"usageDimensions": [{"name": "project", "header": configured}]});
        let of = |headers: &[(&str, &str)]| resolve_usage_dimensions(&proxy, &headers.iter().copied().collect());
        assert_eq!(of(&[("x-teamclaude-project", "old")]), project("old"));
        assert_eq!(of(&[("x-teamrouter-project", "new")]), project("new"));
        assert_eq!(of(&[("x-teamclaude-project", "old"), ("x-teamrouter-project", "new")]), project("new"));
        assert_eq!(of(&[("x-project", "other")]), []);
        let names: Vec<String> = usage_dimension_header_names(&proxy).into_iter().collect();
        assert_eq!(names, ["x-teamrouter-project", "x-teamclaude-project"]);
    }
    let own = json!({"usageDimensions": [{"name": "p", "header": "x-my-teamclaude-project"}]});
    assert_eq!(usage_dimension_header_names(&own).into_iter().collect::<Vec<_>>(), ["x-my-teamclaude-project"]);
}

// js: client-usage.test.js:311
#[test]
fn dimension_values_are_sanitized_and_length_capped() {
    let clean = sanitize_usage_dimension_value;
    assert_eq!(clean("  my \u{1b}[31mproject\n ").as_deref(), Some("my project"));
    assert_eq!(clean(&"x".repeat(500)).unwrap().len(), 200);
    // A repeated header arrives joined.
    let proxy = json!({"usageDimensions": [{"name": "p", "header": "x-p"}]});
    let mut headers = Headers::new();
    headers.set_all("x-p", vec!["a".into(), "b".into()]);
    assert_eq!(resolve_usage_dimensions(&proxy, &headers)[0].key, "a, b");
    assert_eq!(clean("   "), None);
    assert_eq!(resolve_usage_dimensions(&proxy, &Headers::new()), []);
}

// js: client-usage.test.js:319
#[test]
fn the_recorder_books_one_request_and_its_tokens_to_every_target() {
    let client_usage = Rc::new(RefCell::new(ClientUsageTracker::default()));
    let dimension_usage = Rc::new(RefCell::new(UsageDimensionTracker::default()));
    let dimensions = vec![Dimension { name: "project".into(), key: "skaile-dev".into() }];
    let recorder =
        create_usage_recorder(Some("ci"), Some(client_usage.clone()), dimensions, Some(dimension_usage.clone()));
    recorder.record_request();
    recorder.on_usage(100.0, 20.0);
    assert_eq!(at(&client_usage.borrow_mut().export()["ci"]["requests"]), 1.0);
    assert_eq!(at(&client_usage.borrow_mut().export()["ci"]["inputTokens"]), 100.0);
    assert_eq!(at(&dimension_usage.borrow_mut().export()["project"]["skaile-dev"]["outputTokens"]), 20.0);
    let none = create_usage_recorder(None, Some(client_usage), Vec::new(), Some(dimension_usage));
    assert!(none.is_empty());
}

// js: client-usage.test.js:385
#[test]
fn a_window_rolls_up_only_the_traffic_inside_it() {
    let (now, mut t) = tracker_at(T0);
    t.record("alice", both(1.0, 100.0));
    now.set(now.get() + 6.0 * HOUR);
    t.record("alice", both(1.0, 10.0));
    now.set(now.get() + HOUR);
    let e = t.export()["alice"].clone();
    assert_eq!(at(&e["inputTokens"]), 110.0);
    assert_eq!(at(&e["windows"]["24h"]["inputTokens"]), 110.0);
    assert_eq!(at(&e["windows"]["24h"]["requests"]), 2.0);
    assert_eq!(at(&e["windows"]["5h"]["inputTokens"]), 10.0);
    assert_eq!(at(&e["windows"]["5h"]["requests"]), 1.0);
}

// js: client-usage.test.js:401
#[test]
fn a_slot_that_leaves_the_longest_window_is_deleted() {
    let (now, mut t) = tracker_at(T0);
    t.record("alice", both(1.0, 100.0));
    now.set(now.get() + 25.0 * HOUR);
    t.record("alice", both(1.0, 5.0));
    let e = t.export()["alice"].clone();
    assert_eq!(at(&e["inputTokens"]), 105.0);
    assert_eq!(at(&e["windows"]["24h"]["inputTokens"]), 5.0);
    assert_eq!(keys(&t.export_state()["alice"]["slots"]).len(), 1);
}

// js: client-usage.test.js:414
#[test]
fn the_status_snapshot_has_windows_and_the_state_snapshot_has_slots() {
    let (_, mut t) = tracker_at(T0);
    t.record("alice", requests(1.0));
    let status = t.export();
    assert!(status["alice"].get("windows").is_some() && status["alice"].get("slots").is_none());
    let state = t.export_state();
    assert!(state["alice"].get("slots").is_some() && state["alice"].get("windows").is_none());
}

fn saved_at_t0() -> Value {
    let (_, mut before) = tracker_at(T0);
    before.record("alice", both(1.0, 100.0));
    before.export_state()
}

// js: client-usage.test.js:426
#[test]
fn a_restart_resumes_the_window_from_the_state_file() {
    let (_, mut after) = tracker_at(T0 + HOUR);
    after.restore(&saved_at_t0());
    let e = after.export()["alice"].clone();
    assert_eq!(at(&e["windows"]["5h"]["inputTokens"]), 100.0);
    assert_eq!(at(&e["windows"]["24h"]["inputTokens"]), 100.0);
}

// js: client-usage.test.js:441
#[test]
fn restore_drops_slots_that_aged_out() {
    let (_, mut after) = tracker_at(T0 + 48.0 * HOUR);
    after.restore(&saved_at_t0());
    let e = after.export()["alice"].clone();
    assert_eq!(at(&e["inputTokens"]), 100.0);
    assert!(e.get("windows").is_none());
    assert!(after.export_state()["alice"].get("slots").is_none());
}

// js: client-usage.test.js:457
#[test]
fn a_state_file_without_slots_invents_no_window() {
    let (_, mut t) = tracker_at(T0);
    t.restore(&json!({"alice": {"requests": 2, "inputTokens": 5, "lastUsed": js::date::iso_string(T0 - 1000.0)}}));
    let e = t.export()["alice"].clone();
    assert_eq!(at(&e["requests"]), 2.0);
    assert!(e.get("windows").is_none());
}

// js: client-usage.test.js:465
#[test]
fn restore_ignores_a_malformed_or_expired_slot_key() {
    let (_, mut t) = tracker_at(T0);
    let current = slot_of(T0);
    let mut slots = json!({"not-a-slot": {"requests": 5}});
    slots[current.to_string()] = json!({"requests": 1, "inputTokens": 9});
    slots[(current - 10_000).to_string()] = json!({"requests": 7});
    slots[(current - 1).to_string()] = json!("nonsense");
    t.restore(&json!({"alice": {"requests": 1, "slots": slots}}));
    let e = t.export()["alice"].clone();
    assert_eq!(at(&e["windows"]["5h"]["requests"]), 1.0);
    assert_eq!(at(&e["windows"]["5h"]["inputTokens"]), 9.0);
}

// js: client-usage.test.js:483
#[test]
fn a_dimension_tracker_windows_and_persists_the_same_way() {
    let (_, read) = clock_at(T0);
    let mut before = UsageDimensionTracker::new(read.clone(), DEFAULT_USAGE_DIMENSION_MAX_KEYS);
    before.record("project", "widgets", both(1.0, 40.0));
    let mut after = UsageDimensionTracker::new(read, DEFAULT_USAGE_DIMENSION_MAX_KEYS);
    after.restore(&before.export_state());
    assert_eq!(at(&after.export()["project"]["widgets"]["windows"]["24h"]["inputTokens"]), 40.0);
}

// js: client-usage.test.js:493
#[test]
fn a_client_with_traffic_in_any_window_carries_every_window() {
    let (now, mut t) = tracker_at(T0);
    t.record("alice", both(1.0, 5.0));
    now.set(now.get() + 6.0 * HOUR);
    let windows = t.export()["alice"]["windows"].clone();
    assert_eq!(keys(&windows), ["24h", "5h"]);
    let zero = json!({"requests": 0, "connections": 0, "inputTokens": 0, "outputTokens": 0});
    assert!(deep_equal(&windows["5h"], &zero), "{windows}");
    assert_eq!(at(&windows["24h"]["inputTokens"]), 5.0);
}

// js: client-usage.test.js:505
#[test]
fn a_client_with_nothing_in_any_window_carries_none() {
    let (now, mut t) = tracker_at(T0);
    t.record("alice", requests(1.0));
    now.set(now.get() + 30.0 * HOUR);
    assert!(t.export()["alice"].get("windows").is_none());
    assert_eq!(at(&t.export()["alice"]["requests"]), 1.0);
}

// js: client-usage.test.js:517
#[test]
fn a_slot_is_retained_as_long_as_the_longest_window_reads_it() {
    let (now, mut t) = tracker_at(T0);
    t.record("alice", input(100.0));
    now.set(now.get() + 24.0 * HOUR);
    t.record("alice", input(1.0));
    assert_eq!(at(&t.export()["alice"]["windows"]["24h"]["inputTokens"]), 101.0);
    now.set(now.get() + USAGE_SLOT_MS);
    t.record("alice", input(1.0));
    assert_eq!(at(&t.export()["alice"]["windows"]["24h"]["inputTokens"]), 2.0);
}

// js: client-usage.test.js:535
#[test]
fn restore_refuses_a_slot_from_the_future() {
    let current = slot_of(T0);
    let mut slots = Map::new();
    for i in 0..96 {
        slots.insert((current - i).to_string(), json!({"inputTokens": 1000}));
    }
    slots.insert((current + 200).to_string(), json!({"inputTokens": 1}));
    let (_, mut t) = tracker_at(T0);
    t.restore(&json!({"alice": {"requests": 1, "slots": slots}}));
    assert_eq!(at(&t.export()["alice"]["windows"]["24h"]["inputTokens"]), 96_000.0);
    assert_eq!(keys(&t.export_state()["alice"]["slots"]).len(), 96);
}

// js: client-usage.test.js:551
#[test]
fn a_forward_clock_step_ages_the_window_by_the_step_and_no_further() {
    let (now, mut t) = tracker_at(T0);
    for _ in 0..96 {
        t.record("alice", input(1000.0));
        now.set(now.get() + USAGE_SLOT_MS);
    }
    now.set(now.get() - USAGE_SLOT_MS);
    now.set(now.get() + 3.0 * HOUR);
    t.record("alice", input(1.0));
    now.set(now.get() - 3.0 * HOUR);
    assert_eq!(keys(&t.export_state()["alice"]["slots"]).len(), 86);
    assert_eq!(at(&t.export()["alice"]["inputTokens"]), 96_001.0);
}

// js: client-usage.test.js:572
#[test]
fn a_key_that_stops_recording_does_not_hold_its_slots() {
    let (now, mut t) = tracker_at(T0);
    t.record("alice", both(1.0, 100.0));
    t.record("bob", both(1.0, 100.0));
    now.set(now.get() + 48.0 * HOUR);
    t.record("alice", requests(1.0));
    let state = t.export_state();
    assert!(state["bob"].get("slots").is_none());
    assert_eq!(at(&state["bob"]["requests"]), 1.0);
    assert_eq!(keys(&state["alice"]["slots"]).len(), 1);
}
