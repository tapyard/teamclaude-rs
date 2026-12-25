//! The affinity cases of `affinity-persistence.test.js` which need the tracker alone.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::*;

const TTL: f64 = SESSION_KNOWN_TTL_MS;
const DIGEST: &str = "abcdefghijklmnopqrstuv";
const KEY: &str = "client/abcdefghijklmnopqrstuv";

fn identify(idx: i64) -> Option<AffinityAccount> {
    Some(AffinityAccount { id: format!("id-{idx}"), provider: "anthropic".into() })
}

fn account(idx: i64) -> Value {
    json!({"id": format!("id-{idx}"), "provider": "anthropic"})
}

fn resolve(account: &AffinityAccount) -> Option<i64> {
    account.id.strip_prefix("id-").and_then(|n| n.parse().ok())
}

/// The default saved conversation with `extra` fields over it.
fn row(extra: Value) -> Value {
    let mut row = json!({
        "key": KEY, "sessionId": "client", "conversation": DIGEST, "lastSeen": 100,
        "pins": [{"bucket": "unified7d", "account": account(1), "at": 90}], "threads": ["msg_1"],
    });
    for (name, value) in extra.as_object().unwrap() {
        row[name.as_str()] = value.clone();
    }
    row
}

fn snapshot(sessions: Vec<Value>) -> Value {
    json!({"version": 1, "sessions": sessions})
}

fn export(t: &SessionTracker, now: f64) -> Value {
    t.export_affinity(&identify, now)
}

fn restored(snapshot: &Value, now: f64) -> SessionTracker {
    let mut t = SessionTracker::new();
    t.restore_affinity(snapshot, &resolve, now);
    t
}

#[track_caller]
fn same(actual: &Value, expected: &Value) {
    assert_eq!(js::stringify(actual), js::stringify(expected));
}

fn session_rows(saved: &Value) -> &[Value] {
    saved["sessions"].as_array().unwrap()
}

// js: affinity-persistence.test.js:76
#[test]
fn the_codec_preserves_buckets_ownership_and_times_only() {
    let mut tracker = SessionTracker::new();
    let dimensions = Map::from_iter([("project".to_string(), json!("private-project"))]);
    let metadata = SessionMetadata {
        session_id: Some("client"),
        conversation: Some(DIGEST),
        client: Some("private-client"),
        dimensions: Some(&dimensions),
    };
    tracker.begin_request(KEY, 80.0, Some(&metadata));
    tracker.touch(KEY, 1, "unified7d", 90.0);
    tracker.touch(KEY, 2, "custom-route-bucket", 95.0);
    tracker.record_tokens(KEY, "unified7d", &json!({"input_tokens": 123}), 95.0);
    tracker.record_outcome(KEY, false, 95.0);
    tracker.record_thread_message(KEY, "msg_1", None, 95.0);
    tracker.note_routed(1, 95.0);
    let opaque = "opaque:arbitrary-key";
    tracker.touch(opaque, 1, "unified7d", 90.0);
    let saved = export(&tracker, 100.0);
    let both = json!([
        {"bucket": "unified7d", "account": account(1), "at": 90},
        {"bucket": "custom-route-bucket", "account": account(2), "at": 95},
    ]);
    let other = row(json!({
        "key": opaque, "sessionId": null, "conversation": null, "lastSeen": 90,
        "pins": [{"bucket": "unified7d", "account": account(1), "at": 90}], "threads": [],
    }));
    let mut expected = snapshot(vec![row(json!({"lastSeen": 100, "pins": both})), other]);
    expected["routed"] = json!([{"account": account(1), "minute": 0, "count": 1}]);
    same(&saved, &expected);

    let mut fresh = restored(&js::parse(&js::stringify(&saved)).unwrap(), 100.0);
    assert_eq!(fresh.pinned_account(opaque, "unified7d", 100.0), Some(1));
    assert_eq!(fresh.sessions[opaque].session_id, None);
    assert_eq!(fresh.sessions[opaque].conversation, None);
    assert_eq!(fresh.pinned_account(KEY, "custom-route-bucket", 100.0), Some(2));
    assert_eq!(fresh.thread_owner("client", "msg_1", 100.0), Some((KEY.into(), Some(DIGEST.into()))));
    assert_eq!(fresh.thread_owner("another-client", "msg_1", 100.0), None);
    assert_eq!(fresh.recent_requests_for(1, 100.0), 1);
    let state = &fresh.sessions[KEY];
    assert_eq!((state.first_seen, state.last_seen), (100.0, 100.0));
    assert_eq!((state.in_flight, state.count, state.starved, state.refs.len(), state.tokens.len()), (0, 0, 0, 0, 0));
    assert_eq!((&state.client, &state.dimensions), (&None, &None));
}

// js: affinity-persistence.test.js:109
// js: affinity-persistence.test.js:130
#[test]
fn the_idle_lifetime_slides_and_restarts_do_not_renew_it() {
    let mut now = 0.0;
    let mut tracker = SessionTracker::new();
    for _ in 0..60 {
        tracker.touch("active", 1, "unified7d", now);
        now += TTL / 2.0;
    }
    let last_seen = now - TTL / 2.0;
    for _ in 0..3 {
        tracker = restored(&export(&tracker, now), now);
        assert_eq!(tracker.sessions["active"].last_seen, last_seen);
    }
    now = last_seen + TTL;
    assert_eq!(tracker.pinned_account("active", "unified7d", now), Some(1), "exact boundary is live");
    now += 1.0;
    let pin = json!({"bucket": "unified7d", "account": account(1), "at": last_seen});
    let stale = row(json!({"lastSeen": last_seen, "pins": [pin], "inFlight": 99}));
    let fresh = restored(&snapshot(vec![stale]), now);
    assert!(fresh.sessions.is_empty(), "disk inFlight cannot revive idle state");
    assert!(session_rows(&export(&tracker, now)).is_empty());

    // In flight beyond the TTL, and a wall clock stepping backwards.
    for active in [true, false] {
        let mut now = TTL * 2.0;
        let mut live = SessionTracker::new();
        if active {
            live.begin_request("clock", now, None);
        }
        live.touch("clock", 1, "unified7d", now);
        let seen = now;
        now = if active { seen + TTL + 1.0 } else { seen - 100.0 };
        if !active {
            let mut idle = restored(&export(&live, now), now);
            assert_eq!(idle.sessions["clock"].last_seen, now, "a time ahead of the clock is read as now");
            assert_eq!(idle.pinned_account("clock", "unified7d", now), Some(1));
            live.begin_request("clock", now, None);
            live.touch("clock", 2, "sibling", now);
            assert_eq!(live.pinned_account("clock", "unified7d", now), Some(1), "untouched family remains live");
        }
        let saved = export(&live, now);
        let first = &session_rows(&saved)[0];
        assert_eq!(first["lastSeen"].as_f64(), Some(now));
        assert_eq!(live.sessions["clock"].last_seen, if active { seen } else { now }, "export does not mutate");
        let pin = first["pins"].as_array().unwrap().iter().find(|p| p["bucket"] == "unified7d").unwrap();
        assert_eq!(pin["at"].as_f64(), Some(seen), "pin timestamp is preserved");
        let mut back = restored(&saved, now);
        assert_eq!(back.pinned_account("clock", "unified7d", now), Some(1));
        if !active {
            assert_eq!(back.pinned_account("clock", "sibling", now), Some(2));
        }
        assert_eq!(back.sessions["clock"].in_flight, 0);
        now = first["lastSeen"].as_f64().unwrap() + TTL + 1.0;
        assert_eq!(back.pinned_account("clock", "unified7d", now), None);
        if active {
            live.end_request("clock", now);
            now += TTL + 1.0;
            assert!(session_rows(&export(&live, now)).is_empty());
        }
    }
}

// js: affinity-persistence.test.js:169
#[test]
fn restored_times_ahead_of_the_clock_are_clamped() {
    let mut now = 10.0 * TTL;
    let pinned = |key: &str, last_seen: f64, idx: i64, at: f64| {
        let pin = json!({"bucket": "unified7d", "account": account(idx), "at": at});
        row(json!({"key": key, "lastSeen": last_seen, "pins": [pin]}))
    };
    let saved = snapshot(vec![
        pinned("ahead", now + 30.0 * TTL, 1, now + 40.0 * TTL),
        pinned("behind", now - 5.0, 2, now - 9.0),
        pinned("max", f64::MAX, 1, f64::MAX),
    ]);
    let mut tracker = restored(&saved, now);
    for key in ["ahead", "max"] {
        let s = &tracker.sessions[key];
        assert_eq!((s.last_seen, s.first_seen, s.pins["unified7d"].at), (now, now, now), "{key}");
    }
    assert_eq!(tracker.sessions["behind"].last_seen, now - 5.0);
    assert_eq!(tracker.sessions["behind"].pins["unified7d"].at, now - 9.0);
    assert_eq!(tracker.pinned_account("ahead", "unified7d", now), Some(1));
    now += TTL + 1.0;
    assert_eq!(tracker.pinned_account("ahead", "unified7d", now), None);
    assert_eq!(tracker.pinned_account("max", "unified7d", now), None);
    assert!(session_rows(&export(&tracker, now)).is_empty());
}

// js: affinity-persistence.test.js:191
#[test]
fn malformed_records_cannot_create_affinity() {
    for bad in [
        Value::Null,
        json!({}),
        json!({"version": 2, "sessions": [row(json!({}))]}),
        json!({"version": 1, "sessions": {}}),
    ] {
        assert!(restored(&bad, 100.0).sessions.is_empty(), "{bad}");
    }
    let bad_rows = [
        Value::Null,
        json!({}),
        row(json!({"key": ""})),
        row(json!({"sessionId": "s".repeat(129)})),
        row(json!({"conversation": "x".repeat(23)})),
        row(json!({"lastSeen": -1})),
        row(json!({"lastSeen": "100"})),
        row(json!({"pins": {}, "threads": {}})),
    ];
    for bad in bad_rows {
        assert!(restored(&snapshot(vec![bad.clone()]), 100.0).sessions.is_empty(), "{bad}");
    }
    let duplicate = row(json!({"pins": [], "threads": ["msg_other"]}));
    let mut tracker = restored(&snapshot(vec![row(json!({})), duplicate]), 100.0);
    assert_eq!(tracker.sessions.len(), 1);
    assert_eq!(tracker.pinned_account(KEY, "unified7d", 100.0), Some(1));
    assert_eq!(tracker.thread_owner("client", "msg_other", 100.0), None);
    let invalid_pins = [
        Value::Null,
        json!({}),
        json!({"bucket": "", "account": account(1), "at": 90}),
        json!({"bucket": "string-time", "account": account(1), "at": "90"}),
        json!({"bucket": "null-time", "account": account(1), "at": null}),
        json!({"bucket": "negative", "account": account(1), "at": -1}),
        json!({"bucket": "missing", "account": {}, "at": 90}),
    ];
    for pin in invalid_pins {
        let threads = json!(["msg_1", "", 123, "x".repeat(129)]);
        let saved = snapshot(vec![row(json!({"lastSeen": 95, "pins": [pin.clone()], "threads": threads}))]);
        let mut clean = restored(&saved, 100.0);
        assert!(clean.pinned_accounts(KEY, 100.0).is_empty(), "{pin}");
        same(&session_rows(&export(&clean, 100.0))[0]["threads"], &json!(["msg_1"]));
    }
}

// js: affinity-persistence.test.js:221
#[test]
fn restore_bounds_conversations_and_thread_ids() {
    let threads: Vec<String> = (0..35).map(|j| format!("msg_{j}")).collect();
    let rows = (0..MAX_SESSIONS + 2)
        .map(|i| {
            let id = format!("s{i}");
            row(json!({
                "key": id, "sessionId": id, "conversation": null, "lastSeen": i, "pins": [], "threads": threads,
            }))
        })
        .collect();
    let now = 100_000.0;
    let mut tracker = restored(&snapshot(rows), now);
    assert_eq!(tracker.sessions.len(), MAX_SESSIONS);
    assert_eq!(tracker.thread_owner("s0", "msg_34", now), None);
    assert_eq!(tracker.thread_owner("s2", "msg_2", now), None);
    assert!(tracker.thread_owner("s2", "msg_3", now).is_some());
    let saved = export(&tracker, now);
    assert_eq!(session_rows(&saved).len(), MAX_SESSIONS);
    assert_eq!(session_rows(&saved)[0]["key"], format!("s{}", MAX_SESSIONS + 1));
}

// js: affinity-persistence.test.js:271
#[test]
fn a_saved_conversation_restores_a_bounded_number_of_pins() {
    let mut pins = vec![json!({"bucket": "b".repeat(129), "account": account(1), "at": 90})];
    pins.extend(
        (0..MAX_AFFINITY_PINS + 5).map(|i| json!({"bucket": format!("bucket-{i}"), "account": account(1), "at": 90})),
    );
    let tracker = restored(&snapshot(vec![row(json!({"pins": pins}))]), 100.0);
    let restored_pins = &tracker.sessions[KEY].pins;
    assert_eq!(restored_pins.len(), MAX_AFFINITY_PINS);
    assert!(!restored_pins.contains_key(&"b".repeat(129)));
    assert!(restored_pins.contains_key("bucket-0"));
    assert_eq!(session_rows(&export(&tracker, 100.0))[0]["pins"].as_array().unwrap().len(), MAX_AFFINITY_PINS);
}

fn windows(entries: &[(&str, f64)]) -> Windows {
    entries.iter().map(|(name, at)| ((*name).to_string(), *at)).collect()
}

// js: affinity-persistence.test.js:310
#[test]
fn a_pin_saves_the_reading_taken_on_its_own_account_only() {
    let mut tracker = SessionTracker::new();
    tracker.touch(KEY, 1, "unified7d", 90.0);
    tracker.touch(KEY, 2, "other", 95.0);
    tracker.touch(KEY, 0, "bare", 95.0);
    let own = tracker.refs_for(KEY, "unified7d", true, 100.0).unwrap();
    {
        let mut r = own.borrow_mut();
        r.idx = Some(1);
        r.windows = windows(&[("unified7d", 5000.0)]);
        r.handed_back = Some(windows(&[("unified7d", 9000.0)]));
        r.provider = Some("anthropic".into());
    }
    // A reading left on another account by a preemption the next request has not followed yet.
    let other = tracker.refs_for(KEY, "other", true, 100.0).unwrap();
    other.borrow_mut().idx = Some(0);
    other.borrow_mut().windows = windows(&[("unified7d", 7000.0)]);
    let saved = export(&tracker, 100.0);
    let reading = json!({"windows": {"unified7d": 5000}, "handedBack": {"unified7d": 9000}, "provider": "anthropic"});
    same(
        &session_rows(&saved)[0]["pins"],
        &json!([
            {"bucket": "unified7d", "account": account(1), "at": 90, "reading": reading},
            {"bucket": "other", "account": account(2), "at": 95},
            {"bucket": "bare", "account": account(0), "at": 95},
        ]),
    );
}

// js: affinity-persistence.test.js:384
#[test]
fn a_malformed_or_oversized_reading_is_dropped_and_its_pin_kept() {
    let good = json!({"unified7d": 5000});
    let many: Map<String, Value> = (0..65).map(|i| (format!("w{i}"), json!(5000 + i))).collect();
    let mut long = Map::new();
    long.insert("w".repeat(129), json!(5000));
    let bad = [
        Value::Null,
        json!("x"),
        json!([]),
        json!({"windows": null}),
        json!({"windows": []}),
        json!({"windows": [["unified7d", 5000]]}),
        json!({"windows": {"unified7d": "5000"}}),
        json!({"windows": {"unified7d": -1}}),
        json!({"windows": {"unified7d": null}}),
        json!({"windows": {"": 5000}}),
        json!({ "windows": long }),
        json!({"windows": {"unified7d": 5000, "w": -1}}),
        json!({ "windows": many }),
        json!({"windows": good, "handedBack": "x"}),
        json!({"windows": good, "handedBack": {"unified7d": -1}}),
        json!({"windows": good, "provider": ""}),
        json!({"windows": good, "provider": 7}),
    ];
    for reading in bad {
        let pin = json!({"bucket": "unified7d", "account": account(1), "at": 90, "reading": reading.clone()});
        let mut tracker = restored(&snapshot(vec![row(json!({"pins": [pin]}))]), 100.0);
        assert_eq!(tracker.pinned_account(KEY, "unified7d", 100.0), Some(1), "{reading}");
        assert!(tracker.sessions[KEY].refs.is_empty(), "{reading}");
    }
}

// js: affinity-persistence.test.js:496
#[test]
fn a_snapshot_without_a_request_window_restores_pins_with_an_empty_window() {
    let mut source = SessionTracker::new();
    source.touch(KEY, 1, "unified7d", 90.0);
    source.note_routed(1, 90.0);
    let mut saved = export(&source, 100.0);
    assert!(saved["routed"].is_array(), "the window is saved beside the conversations");
    saved.as_object_mut().unwrap().remove("routed");
    assert_eq!(saved.as_object().unwrap().keys().collect::<Vec<_>>(), ["version", "sessions"]);
    let mut back = restored(&saved, 100.0);
    assert_eq!(back.pinned_account(KEY, "unified7d", 100.0), Some(1));
    assert_eq!(back.recent_requests_for(1, 100.0), 0);
    assert!(back.routed.is_empty());
    assert!(export(&back, 100.0).get("routed").is_none(), "an empty window writes no field");
}

// js: affinity-persistence.test.js:512
#[test]
fn a_malformed_request_bucket_is_dropped_alone_and_the_window_is_bounded() {
    use RoutedDropReason as R;
    let now = 15.0 * 60_000.0;
    let good = json!({"account": account(1), "minute": 14, "count": 1});
    let with = |name: &str, value: Value| {
        let mut bucket = good.clone();
        bucket[name] = value;
        bucket
    };
    // A minute of NaN or Infinity is `null` in a JSON file, which is the third of these.
    let bad = [
        (Value::Null, R::NotAnObject),
        (json!("x"), R::NotAnObject),
        (json!(7), R::NotAnObject),
        (json!({}), R::AccountInvalid),
        (with("account", Value::Null), R::AccountInvalid),
        (with("account", json!({})), R::AccountInvalid),
        (with("account", json!({"id": "", "provider": "anthropic"})), R::AccountInvalid),
        (with("account", json!({"id": "id-2"})), R::AccountInvalid),
        (with("account", json!({"id": "id-2", "provider": 7})), R::AccountInvalid),
        (with("minute", Value::Null), R::MinuteNotInteger),
        (with("minute", json!(14.5)), R::MinuteNotInteger),
        (with("minute", json!(-1)), R::MinuteNegative),
        (with("count", json!(1.5)), R::CountNotInteger),
        (with("count", json!("2")), R::CountNotInteger),
        (with("count", Value::Null), R::CountNotInteger),
        (with("count", json!(0)), R::CountNotPositive),
        (with("count", json!(-3)), R::CountNotPositive),
        (with("minute", json!(3)), R::OutsideWindow),
        (with("account", json!({"id": "missing", "provider": "anthropic"})), R::AccountUnresolved),
    ];
    // An array is an object to JS's `typeof`, and the sample refuses it by name.
    let bad = bad.into_iter().chain([(json!([]), R::NotAnObject)]);
    let read = |bucket: &Value| read_routed_bucket(bucket, &resolve, now);
    assert_eq!(read(&good), RoutedBucket::Ok { at: now - 1.0, idx: 1, count: 1.0 });
    for minute in [15, 16] {
        assert_eq!(read(&with("minute", json!(minute))), RoutedBucket::Ok { at: now, idx: 1, count: 1.0 });
    }
    for idx in [Some(-1), None] {
        assert_eq!(
            read_routed_bucket(&good, &|_| idx, now),
            RoutedBucket::Dropped(R::AccountUnresolved),
            "resolved to {idx:?}"
        );
    }
    for (bucket, reason) in bad {
        assert_eq!(read(&bucket), RoutedBucket::Dropped(reason), "case {bucket}");
        let mut saved = snapshot(vec![row(json!({}))]);
        saved["routed"] = json!([good.clone(), bucket.clone()]);
        let mut tracker = restored(&saved, now);
        assert_eq!(tracker.routed_counts, HashMap::from([(1, 1)]), "case {bucket}");
        assert_eq!(tracker.pinned_account(KEY, "unified7d", now), Some(1), "case {bucket}");
    }
    for routed in [Value::Null, json!("x"), json!({}), json!(5)] {
        let mut saved = snapshot(vec![row(json!({}))]);
        saved["routed"] = routed.clone();
        let mut tracker = restored(&saved, now);
        assert!(tracker.routed.is_empty(), "field {routed}");
        assert_eq!(tracker.pinned_account(KEY, "unified7d", now), Some(1), "field {routed}");
    }
    let mut saved = snapshot(vec![]);
    saved["routed"] = json!([
        {"account": account(2), "minute": 5, "count": MAX_ROUTED},
        {"account": account(1), "minute": 9, "count": 3},
    ]);
    let mut flood = restored(&saved, now);
    assert_eq!(flood.routed.len(), MAX_ROUTED, "never more entries than the ring holds");
    assert_eq!(flood.recent_requests_for(1, now), 3, "the newest requests are the ones kept");
    assert_eq!(flood.recent_requests_for(2, now), MAX_ROUTED - 3);
}

// js: affinity-persistence.test.js:557
#[test]
fn requests_saved_ahead_of_a_stepped_back_clock_are_counted() {
    let minute = 60_000.0;
    let mut live = SessionTracker::new();
    live.note_routed(2, minute);
    for i in 0..5 {
        live.note_routed(1, 3.0 * minute + f64::from(i) * 1000.0);
    }
    let saved = export(&live, 4.0 * minute);
    let back = 2.0 * minute;
    let mut tracker = restored(&saved, back);
    assert_eq!(
        [1, 2].map(|idx| tracker.recent_requests_for(idx, back)),
        [1, 2].map(|idx| live.recent_requests_for(idx, back))
    );
}

// js: affinity-persistence.test.js:569
#[test]
fn restored_request_counts_follow_the_account_identity() {
    let now = 60_000.0;
    let mut source = SessionTracker::new();
    for (idx, at) in [(0, 10), (1, 20), (1, 21), (2, 30), (2, 31), (2, 32)] {
        source.note_routed(idx, f64::from(at) * 1000.0);
    }
    let saved = export(&source, now);
    // id-0 is gone, id-2 now sits first and id-1 second.
    let mut tracker = SessionTracker::new();
    let renumbered = |a: &AffinityAccount| match a.id.as_str() {
        "id-2" => Some(0),
        "id-1" => Some(1),
        _ => None,
    };
    tracker.restore_affinity(&saved, &renumbered, now);
    assert_eq!([0, 1, 2].map(|i| tracker.recent_requests_for(i, now)), [3, 2, 0]);
    let named = |i: i64| identify(if i == 0 { 2 } else { 1 });
    let again = tracker.export_affinity(&named, now);
    let mut routed = again["routed"].as_array().unwrap().clone();
    routed.sort_by_key(|r| r["account"]["id"].as_str().unwrap().to_string());
    same(
        &Value::Array(routed),
        &json!([{"account": account(1), "minute": 0, "count": 2}, {"account": account(2), "minute": 0, "count": 3}]),
    );
}

// js: affinity-persistence.test.js:587
#[test]
fn restored_requests_leave_the_window_on_schedule() {
    let minute = 60_000.0;
    let mut times = Vec::new();
    let mut at = 1_000.0;
    while at < 25.0 * minute {
        times.push(at);
        at += 37_000.0;
    }
    let save = 25.0 * minute;
    let start = save + 3.0 * minute;
    let mut live = SessionTracker::new();
    for at in &times {
        live.note_routed(1, *at);
    }
    let mut saved = export(&live, save);
    let mut routed = vec![json!({"account": account(2), "minute": 1, "count": 4})];
    routed.extend(saved["routed"].as_array().unwrap().clone());
    saved["routed"] = Value::Array(routed);
    let mut fresh = restored(&saved, start);
    let in_window = times.iter().filter(|at| **at >= start - LOAD_WINDOW_MS).count();
    assert_eq!(fresh.routed.len(), in_window, "a bucket that ended before the window is not restored");
    assert_eq!(fresh.recent_requests_for(2, start), 0);
    let mut at = start;
    while at <= start + LOAD_WINDOW_MS + minute {
        let expected = times.iter().filter(|t| **t >= at - LOAD_WINDOW_MS).count();
        let early = times.iter().filter(|t| **t >= at - LOAD_WINDOW_MS - minute && **t < at - LOAD_WINDOW_MS).count();
        let got = fresh.recent_requests_for(1, at);
        assert!(got >= expected && got <= expected + early, "at {at}: {got} restored, {expected} uninterrupted");
        at += 1_000.0;
    }
    let last = times[times.len() - 1];
    assert_eq!(fresh.recent_requests_for(1, last + LOAD_WINDOW_MS + minute), 0);
}
