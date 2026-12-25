use serde_json::{Value, json};

use super::*;

const SHARED: &str = "unified7d";
const FABLE: &str = "unified7dFable";
const T0: f64 = 1_000_000.0;
const KNOWN: f64 = SESSION_KNOWN_TTL_MS;
const ACTIVE: f64 = SESSION_ACTIVE_TTL_MS;

fn tracker() -> SessionTracker {
    SessionTracker::new()
}

fn meta<'a>(session_id: &'a str, conversation: &'a str) -> SessionMetadata<'a> {
    SessionMetadata { session_id: Some(session_id), conversation: Some(conversation), ..SessionMetadata::default() }
}

fn pins(st: &mut SessionTracker, id: &str, bucket: &str, now: f64) -> Option<i64> {
    st.pinned_account(id, bucket, now)
}

fn number(stats: &Value, name: &str) -> f64 {
    stats[name].as_f64().unwrap()
}

/// Compared as text, so that the order of keys counts too.
#[track_caller]
fn same(actual: &Value, expected: &Value) {
    assert_eq!(js::stringify(actual), js::stringify(expected));
}

fn item(st: &mut SessionTracker, id: &str, now: f64) -> Value {
    let stats = st.stats(now, true);
    stats["items"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone()
}

fn item_ids(st: &mut SessionTracker, now: f64) -> Vec<String> {
    let stats = st.stats(now, true);
    stats["items"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect()
}

// js: session-tracker.test.js:15
#[test]
fn touch_records_a_session_and_pins_it() {
    let mut st = tracker();
    st.touch("s1", 2, SHARED, T0);
    assert_eq!(pins(&mut st, "s1", SHARED, T0), Some(2));
    assert_eq!(pins(&mut st, "unknown", SHARED, T0), None);
}

// js: session-tracker.test.js:23
#[test]
fn a_later_touch_re_pins_the_session() {
    let mut st = tracker();
    st.touch("s1", 0, SHARED, T0);
    st.touch("s1", 3, SHARED, T0);
    assert_eq!(pins(&mut st, "s1", SHARED, T0), Some(3));
}

// js: session-tracker.test.js:31
#[test]
fn a_pin_is_per_bucket() {
    let mut st = tracker();
    st.touch("s1", 0, SHARED, T0);
    st.touch("s1", 1, FABLE, T0);
    assert_eq!(pins(&mut st, "s1", SHARED, T0), Some(0));
    assert_eq!(pins(&mut st, "s1", FABLE, T0), Some(1));
    st.touch("s1", 2, FABLE, T0);
    assert_eq!(pins(&mut st, "s1", SHARED, T0), Some(0), "the shared pin moved with it");
    assert_eq!(pins(&mut st, "s1", FABLE, T0), Some(2));
}

// js: session-tracker.test.js:43
#[test]
fn a_bucket_with_no_pin_reads_as_unpinned() {
    let mut st = tracker();
    assert_eq!(pins(&mut st, "s1", SHARED, T0), None);
    st.touch("s1", 0, SHARED, T0);
    assert_eq!(pins(&mut st, "s1", FABLE, T0), None);
}

// js: session-tracker.test.js:56
#[test]
fn a_touch_with_no_usable_bucket_records_the_session_and_pins_nothing() {
    let mut st = tracker();
    st.touch("s1", 2, None, T0);
    st.touch("s2", 2, "", T0);
    assert_eq!(pins(&mut st, "s1", SHARED, T0), None);
    assert_eq!(pins(&mut st, "s2", SHARED, T0), None);
    assert_eq!(number(&st.stats(T0, false), "known"), 2.0, "both are still tracked as running sessions");
}

// js: session-tracker.test.js:66
#[test]
fn touch_with_no_session_id_is_a_no_op() {
    let mut st = tracker();
    assert!(st.touch(None, 1, SHARED, T0).is_none());
    assert!(st.touch("", 1, SHARED, T0).is_none());
    assert!(st.sessions.is_empty());
}

// js: session-tracker.test.js:72
#[test]
fn a_session_is_forgotten_after_the_known_window() {
    let mut st = tracker();
    st.touch("s1", 1, SHARED, T0);
    let later = T0 + KNOWN + 1.0;
    assert_eq!(pins(&mut st, "s1", SHARED, later), None);
    assert_eq!(number(&st.stats(later, false), "known"), 0.0);
}

// js: session-tracker.test.js:81
#[test]
fn a_session_idle_past_the_window_is_forgotten_by_its_own_next_request() {
    for arrive_by_begin in [true, false] {
        let mut st = tracker();
        st.begin_request("s1", T0, None);
        st.touch("s1", 1, SHARED, T0);
        st.end_request("s1", T0);
        let later = T0 + KNOWN + 1.0;
        if arrive_by_begin {
            st.begin_request("s1", later, None);
        } else {
            st.touch("s1", None, None, later);
        }
        assert_eq!(pins(&mut st, "s1", SHARED, later), None, "{arrive_by_begin} brought the pin back");
        assert_eq!(st.sessions["s1"].first_seen, later, "the old record was kept");
    }
}

// js: session-tracker.test.js:97
#[test]
fn a_session_idle_exactly_the_window_keeps_its_pin() {
    let mut st = tracker();
    st.touch("s1", 1, SHARED, T0);
    st.begin_request("s1", T0 + KNOWN, None);
    assert_eq!(pins(&mut st, "s1", SHARED, T0 + KNOWN), Some(1));
}

// js: session-tracker.test.js:106
#[test]
fn a_session_stays_known_but_goes_inactive() {
    let mut st = tracker();
    st.touch("s1", 1, SHARED, T0);
    let later = T0 + ACTIVE + 1.0;
    let stats = st.stats(later, false);
    assert_eq!((number(&stats, "known"), number(&stats, "active")), (1.0, 0.0));
    assert_eq!(st.active_count_for(1, later), 0);
}

// js: session-tracker.test.js:117
#[test]
fn an_in_flight_request_keeps_a_session_active() {
    let mut st = tracker();
    st.begin_request("s1", T0, None);
    st.touch("s1", 1, SHARED, T0);
    let mut t = T0 + ACTIVE * 3.0;
    assert_eq!(number(&st.stats(t, false), "active"), 1.0, "still active while in flight");
    assert_eq!(st.active_count_for(1, t), 1);
    st.end_request("s1", t);
    assert_eq!(number(&st.stats(t, false), "active"), 1.0);
    t += ACTIVE + 1.0;
    assert_eq!(number(&st.stats(t, false), "active"), 0.0);
}

// js: session-tracker.test.js:134
#[test]
fn an_in_flight_session_is_never_expired() {
    let mut st = tracker();
    st.begin_request("s1", T0, None);
    st.touch("s1", 0, SHARED, T0);
    let t = T0 + KNOWN * 2.0;
    assert_eq!(pins(&mut st, "s1", SHARED, t), Some(0), "pin survives while in flight");
    assert_eq!(number(&st.stats(t, false), "known"), 1.0);
    st.end_request("s1", t);
    assert_eq!(pins(&mut st, "s1", SHARED, t + KNOWN + 1.0), None);
}

// js: session-tracker.test.js:148
#[test]
fn concurrent_requests_balance_in_and_out() {
    let mut st = tracker();
    st.begin_request("s1", T0, None);
    st.begin_request("s1", T0, None);
    st.touch("s1", 2, SHARED, T0);
    let t = T0 + ACTIVE + 1.0;
    st.end_request("s1", t);
    assert_eq!(st.active_count_for(2, t), 1);
    st.end_request("s1", t);
    assert_eq!(st.active_count_for(2, t + ACTIVE + 1.0), 0);
}

// js: session-tracker.test.js:162
#[test]
fn active_count_for_counts_recently_active_sessions_on_the_account() {
    let mut st = tracker();
    st.touch("a", 0, SHARED, T0);
    st.touch("b", 0, SHARED, T0);
    st.touch("c", 1, SHARED, T0);
    assert_eq!([0, 1, 2].map(|i| st.active_count_for(i, T0)), [2, 1, 0]);
}

// js: session-tracker.test.js:173
#[test]
fn stats_attributes_known_sessions_after_they_stop_being_load() {
    let mut st = tracker();
    st.touch("claude-idle", 0, SHARED, T0);
    st.touch("codex-recent", 1, SHARED, T0);
    let t = T0 + ACTIVE + 1.0;
    st.touch("codex-recent", 1, SHARED, t);
    let stats = st.stats(t, false);
    same(&stats["perAccount"], &json!({"1": 1}));
    same(&stats["knownPerAccount"], &json!({"0": 1, "1": 1}));
}

// js: session-tracker.test.js:186
#[test]
fn a_session_on_two_accounts_is_load_on_both_once_each() {
    let mut st = tracker();
    st.touch("split", 0, SHARED, T0);
    st.touch("split", 1, FABLE, T0);
    st.touch("whole", 0, SHARED, T0);
    st.touch("whole", 0, FABLE, T0);
    assert_eq!(st.active_count_for(0, T0), 2, "split + whole, each once");
    assert_eq!(st.active_count_for(1, T0), 1);
    assert_eq!(st.stats(T0, false)["perAccount"], json!({"0": 2, "1": 1}));
}

// js: session-tracker.test.js:203
#[test]
fn a_pin_stops_counting_as_load_once_its_bucket_goes_quiet() {
    let mut st = tracker();
    st.touch("s1", 1, FABLE, T0);
    let t = T0 + ACTIVE * 2.0;
    st.touch("s1", 0, SHARED, t);
    assert_eq!(st.active_count_for(0, t), 1);
    assert_eq!(st.active_count_for(1, t), 0, "a four-minute-old pin still reads as load");
    same(&st.stats(t, false)["perAccount"], &json!({"0": 1}));
    assert_eq!(pins(&mut st, "s1", FABLE, t), Some(1));
}

// js: session-tracker.test.js:221
#[test]
fn an_account_still_counts_as_load_when_its_long_request_ends() {
    let mut st = tracker();
    st.begin_request("s1", T0, None);
    st.touch("s1", 0, SHARED, T0);
    let t = T0 + ACTIVE * 3.0;
    st.end_request("s1", t);
    assert_eq!(number(&st.stats(t, false), "active"), 1.0);
    assert_eq!(st.active_count_for(0, t), 1, "the account that served it dropped out");
    same(&st.stats(t, false)["perAccount"], &json!({"0": 1}));
    assert_eq!(st.active_count_for(0, t + ACTIVE + 1.0), 0);
}

// js: session-tracker.test.js:242
#[test]
fn two_concurrent_requests_on_different_families_refresh_the_wrong_pin() {
    let mut st = tracker();
    let mut t = T0;
    st.begin_request("s1", t, None);
    st.touch("s1", 0, SHARED, t);
    t += 10_000.0;
    st.begin_request("s1", t, None);
    st.touch("s1", 1, FABLE, t);
    t += 30_000.0;
    st.end_request("s1", t);
    t += ACTIVE * 3.0;
    st.end_request("s1", t);
    assert_eq!(st.active_count_for(0, t), 0);
    assert_eq!(st.active_count_for(1, t), 1);
    assert_eq!(number(&st.stats(t, false), "active"), 1.0);
    same(&st.stats(t, false)["perAccount"], &json!({"1": 1}));
}

// js: session-tracker.test.js:264
#[test]
fn a_finished_request_does_not_revive_a_pin_it_was_not_spending() {
    let mut st = tracker();
    st.touch("s1", 1, FABLE, T0);
    let t = T0 + ACTIVE * 2.0;
    st.begin_request("s1", t, None);
    st.touch("s1", 0, SHARED, t);
    let end = t + ACTIVE * 3.0;
    st.end_request("s1", end);
    assert_eq!(st.active_count_for(0, end), 1, "the account it was spending");
    assert_eq!(st.active_count_for(1, end), 0, "the quiet pin stays quiet");
}

// js: session-tracker.test.js:280
#[test]
fn a_request_that_ends_while_another_is_outstanding_refreshes_no_pin() {
    let mut st = tracker();
    st.begin_request("s1", T0, None);
    st.touch("s1", 0, SHARED, T0);
    st.begin_request("s1", T0 + 10_000.0, None);
    st.touch("s1", 1, FABLE, T0 + 10_000.0);
    st.end_request("s1", T0 + 40_000.0);
    st.begin_request("s1", T0 + 60_000.0, None);
    st.touch("s1", 0, SHARED, T0 + 60_000.0);
    st.end_request("s1", T0 + 70_000.0);
    st.end_request("s1", T0 + 70_000.0);
    let t = T0 + 10_000.0 + ACTIVE + 20_000.0;
    assert_eq!(st.active_count_for(0, t), 1);
    assert_eq!(st.active_count_for(1, t), 0);
}

// js: session-tracker.test.js:309
#[test]
fn a_live_request_holds_up_every_pin_of_the_session() {
    let mut st = tracker();
    st.touch("s1", 1, FABLE, T0);
    let t = T0 + ACTIVE * 2.0;
    st.begin_request("s1", t, None);
    st.touch("s1", 0, SHARED, t);
    let later = t + ACTIVE * 3.0;
    assert_eq!(st.active_count_for(0, later), 1);
    assert_eq!(st.active_count_for(1, later), 1, "the quiet pin is held up with it");
    st.end_request("s1", later);
    assert_eq!(st.active_count_for(1, later), 0, "and released when the request ends");
}

// js: session-tracker.test.js:323
#[test]
fn remap_accounts_renumbers_pins_above_a_removal_and_drops_those_on_it() {
    let mut st = tracker();
    st.touch("s1", 0, SHARED, T0);
    st.touch("s1", 2, FABLE, T0);
    st.touch("s2", 1, SHARED, T0);
    st.remap_accounts(&|idx| match idx {
        1 => None,
        i if i > 1 => Some(i - 1),
        i => Some(i),
    });
    assert_eq!(pins(&mut st, "s1", SHARED, T0), Some(0));
    assert_eq!(pins(&mut st, "s1", FABLE, T0), Some(1));
    assert_eq!(pins(&mut st, "s2", SHARED, T0), None);
}

// js: session-tracker.test.js:335
#[test]
fn stats_reports_known_active_and_distribution() {
    let mut st = tracker();
    st.touch("a", 0, SHARED, T0);
    st.touch("b", 0, SHARED, T0);
    st.touch("c", 1, SHARED, T0);
    let stats = st.stats(T0, false);
    assert_eq!((number(&stats, "known"), number(&stats, "active")), (3.0, 3.0));
    same(&stats["perAccount"], &json!({"0": 2, "1": 1}));
}

// js: session-tracker.test.js:347
#[test]
fn stats_sweeps_forgotten_sessions() {
    let mut st = tracker();
    st.touch("old", 0, SHARED, T0);
    let t = T0 + KNOWN + 1.0;
    st.touch("new", 1, SHARED, t);
    st.stats(t, false);
    assert!(!st.sessions.contains_key("old"));
    assert!(st.sessions.contains_key("new"));
}

// js: session-tracker.test.js:358
#[test]
fn pinned_session_ids_skips_unpinned_ones() {
    let mut st = tracker();
    st.touch("pinned-a", 0, SHARED, T0);
    st.touch("pinned-b", 1, FABLE, T0);
    st.begin_request("no-pin", T0, None);
    let mut ids = st.pinned_session_ids(T0);
    ids.sort();
    assert_eq!(ids, ["pinned-a", "pinned-b"]);
}

// js: session-tracker.test.js:367
#[test]
fn pinned_session_ids_drops_forgotten_sessions() {
    let mut st = tracker();
    st.touch("old", 0, SHARED, T0);
    let t = T0 + KNOWN + 1.0;
    st.touch("fresh", 1, SHARED, t);
    assert_eq!(st.pinned_session_ids(t), ["fresh"]);
    assert!(!st.sessions.contains_key("old"));
}

fn labelled<'a>(client: &'a str, dimensions: &'a Map<String, Value>) -> SessionMetadata<'a> {
    SessionMetadata { client: Some(client), dimensions: Some(dimensions), ..SessionMetadata::default() }
}

fn project(name: &str) -> Map<String, Value> {
    Map::from_iter([("project".to_string(), json!(name))])
}

// js: session-tracker.test.js:379
#[test]
fn stats_carries_no_rows_unless_detail_is_asked_for() {
    let mut st = tracker();
    let dimensions = project("skaile-dev");
    st.begin_request("s1", T0, Some(&labelled("alice", &dimensions)));
    assert!(st.stats(T0, false).get("items").is_none());
    assert!(st.stats(T0, true)["items"].is_array());
    assert_eq!(st.stats(T0, false)["known"], st.stats(T0, true)["known"]);
}

// js: session-tracker.test.js:391
#[test]
fn a_detail_row_carries_labels_and_tokens() {
    let mut st = tracker();
    let dimensions = project("skaile-dev");
    st.begin_request("s1", T0, Some(&labelled("alice", &dimensions)));
    st.touch("s1", 0, SHARED, T0);
    st.touch("s1", 1, FABLE, T0);
    let usage = json!({
        "cache_read_input_tokens": 900, "cache_creation_input_tokens": 50, "input_tokens": 10, "output_tokens": 5,
    });
    st.record_tokens("s1", SHARED, &usage, T0);

    let row = item(&mut st, "s1", T0);
    assert_eq!(row["client"], "alice");
    same(&row["dimensions"], &json!({"project": "skaile-dev"}));
    same(&row["pins"], &json!({SHARED: 0, FABLE: 1}));
    assert_eq!(number(&row["tokens"][SHARED], "cacheRead"), 900.0);
    assert_eq!(number(&row["tokens"][SHARED], "context"), 960.0);
    assert_eq!(number(&row, "inFlight"), 1.0);
    assert_eq!(row["active"], true);
    assert_eq!(
        row.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "id",
            "active",
            "inFlight",
            "requests",
            "starved",
            "firstSeen",
            "lastSeen",
            "session",
            "conversation",
            "client",
            "dimensions",
            "pins",
            "tokens"
        ]
    );
}

// js: session-tracker.test.js:420
#[test]
fn detail_rows_are_newest_first() {
    let mut st = tracker();
    st.touch("old", 0, SHARED, T0);
    st.touch("new", 0, SHARED, T0 + 1000.0);
    assert_eq!(item_ids(&mut st, T0 + 1000.0), ["new", "old"]);
    let t = T0 + 1000.0 + KNOWN + 1.0;
    st.touch("newest", 0, SHARED, t);
    assert_eq!(item_ids(&mut st, t), ["newest"]);
}

// js: session-tracker.test.js:432
#[test]
fn a_request_without_labels_does_not_erase_them() {
    let mut st = tracker();
    let dimensions = project("p1");
    let none = Map::new();
    st.begin_request("s1", T0, Some(&labelled("alice", &dimensions)));
    st.begin_request("s1", T0, None);
    st.begin_request("s1", T0, Some(&SessionMetadata { dimensions: Some(&none), ..SessionMetadata::default() }));
    let row = item(&mut st, "s1", T0);
    assert_eq!(row["client"], "alice");
    same(&row["dimensions"], &json!({"project": "p1"}));
}

// js: session-tracker.test.js:445
#[test]
fn the_session_map_is_capped_and_the_idlest_go_first() {
    let mut st = tracker();
    let mut t = T0;
    for i in 0..MAX_SESSIONS {
        let id = format!("flood-{i}");
        st.begin_request(id.as_str(), t, None);
        st.end_request(id.as_str(), t);
        t += 1.0;
    }
    assert_eq!(st.sessions.len(), MAX_SESSIONS);
    st.begin_request("one-more", t, None);
    assert_eq!(st.sessions.len(), MAX_SESSIONS, "the cap holds");
    assert!(!st.sessions.contains_key("flood-0"), "the session seen longest ago went first");
    assert!(st.sessions.contains_key("flood-1"));
    assert!(st.sessions.contains_key("one-more"));
}

// js: session-tracker.test.js:461
#[test]
fn the_cap_never_evicts_a_session_in_flight() {
    let mut st = tracker();
    let mut t = T0;
    st.begin_request("streaming", t, None);
    t += 1.0;
    for i in 0..MAX_SESSIONS {
        st.touch(format!("flood-{i}").as_str(), 0, SHARED, t);
        t += 1.0;
    }
    assert!(st.sessions.contains_key("streaming"), "in-flight sessions are load, not garbage");
    assert_eq!(st.sessions.len(), MAX_SESSIONS);
}

// js: session-tracker.test.js:474
#[test]
fn a_refusal_naming_the_session_reaches_every_conversation_of_it() {
    let mut st = tracker();
    for key in ["s1/conv-a", "s1/conv-b", "s2/conv-c"] {
        let session_id = key.split('/').next();
        st.begin_request(key, T0, Some(&SessionMetadata { session_id, ..SessionMetadata::default() }));
        st.touch(key, 0, SHARED, T0);
    }
    assert_eq!(st.record_outcome_for_session("s1", false, T0), 2, "both of s1, neither of s2");
    let starved = |st: &SessionTracker| ["s1/conv-a", "s1/conv-b", "s2/conv-c"].map(|k| st.sessions[k].starved);
    assert_eq!(starved(&st), [1, 1, 0]);
    st.record_outcome_for_session("s1", true, T0);
    assert_eq!(st.sessions["s1/conv-a"].starved, 0);
    assert_eq!(st.record_outcome_for_session("nobody", false, T0), 0);
    assert_eq!(st.record_outcome_for_session(None, false, T0), 0);
}

// js: session-tracker.test.js:497
#[test]
fn an_over_long_pin_key_is_keyed_by_its_first_characters() {
    let mut st = tracker();
    let base = "x".repeat(MAX_KEY_LENGTH);
    let tail = |n: &str| format!("{base}-tail-{n}");
    st.touch(tail("one").as_str(), 3, SHARED, T0);
    assert!(st.sessions.contains_key(&base));
    assert_eq!(st.sessions.keys().next().unwrap().len(), MAX_KEY_LENGTH);
    assert_eq!(pins(&mut st, &tail("two"), SHARED, T0), Some(3), "the same prefix is the same conversation");
    st.begin_request(tail("three").as_str(), T0, None);
    assert_eq!(st.sessions[&base].in_flight, 1);
    st.end_request(tail("three").as_str(), T0);
    assert_eq!(st.sessions[&base].in_flight, 0);
    assert_eq!(st.pinned_accounts(tail("four").as_str(), T0), [3]);
    assert_eq!(st.sessions.len(), 1);
}

// js: session-tracker.test.js:517
#[test]
fn begin_request_sweeps_on_the_same_throttle_as_touch() {
    let mut st = tracker();
    st.begin_request("s1", T0, None);
    st.end_request("s1", T0);
    st.begin_request("s2", T0 + KNOWN + 1.0, None);
    assert!(!st.sessions.contains_key("s1"), "the idle session was shed");
    assert_eq!(st.sessions.len(), 1);
}

fn threaded() -> SessionTracker {
    let mut st = tracker();
    st.begin_request("S/conv", T0, Some(&meta("S", "conv")));
    st.end_request("S/conv", T0);
    st
}

fn owner(st: &mut SessionTracker, session: &str, message: &str, now: f64) -> Option<(String, Option<String>)> {
    st.thread_owner(session, message, now)
}

fn conv() -> Option<(String, Option<String>)> {
    Some(("S/conv".into(), Some("conv".into())))
}

// js: session-tracker.test.js:538
#[test]
fn a_threaded_message_leads_back_to_its_conversation() {
    let mut st = threaded();
    st.record_thread_message("S/conv", "msg_1", None, T0);
    assert_eq!(owner(&mut st, "S", "msg_1", T0), conv());
    assert_eq!(owner(&mut st, "S", "msg_unknown", T0), None);
}

// js: session-tracker.test.js:546
#[test]
fn a_thread_followed_turn_by_turn_stays() {
    let mut st = threaded();
    st.record_thread_message("S/conv", "msg_1", None, T0);
    st.record_thread_message("S/conv", "msg_2", Some("msg_1"), T0);
    st.record_thread_message("S/conv", "msg_3", Some("msg_2"), T0);
    assert_eq!(owner(&mut st, "S", "msg_3", T0), conv());
}

// js: session-tracker.test.js:555
#[test]
fn threads_sharing_one_conversation_keep_their_place() {
    let mut st = threaded();
    st.record_thread_message("S/conv", "msg_parent1", None, T0);
    st.record_thread_message("S/conv", "msg_fork1", None, T0);
    st.record_thread_message("S/conv", "msg_parent2", Some("msg_parent1"), T0);
    st.record_thread_message("S/conv", "msg_fork2", Some("msg_fork1"), T0);
    assert_eq!(owner(&mut st, "S", "msg_parent2", T0), conv());
    assert_eq!(owner(&mut st, "S", "msg_fork2", T0), conv());
}

// js: session-tracker.test.js:568
#[test]
fn a_message_id_from_another_session_leads_nowhere() {
    let mut st = threaded();
    st.record_thread_message("S/conv", "msg_1", None, T0);
    assert_eq!(owner(&mut st, "OTHER", "msg_1", T0), None);
}

// js: session-tracker.test.js:577
#[test]
fn a_forgotten_conversation_takes_its_threads_with_it() {
    let mut st = threaded();
    st.record_thread_message("S/conv", "msg_1", None, T0);
    let t = T0 + KNOWN + 1.0;
    assert_eq!(owner(&mut st, "S", "msg_1", t), None);
    st.record_thread_message("S/conv", "msg_2", Some("msg_1"), t);
    assert_eq!(owner(&mut st, "S", "msg_2", t), None);
    assert_eq!(number(&st.stats(t, false), "known"), 0.0);
}

// js: session-tracker.test.js:588
#[test]
fn a_conversation_holds_a_bounded_number_of_thread_messages() {
    let mut st = threaded();
    for i in 0..=MAX_THREAD_MESSAGES {
        st.record_thread_message("S/conv", &format!("msg_{i}"), None, T0);
    }
    assert_eq!(owner(&mut st, "S", "msg_0", T0), None);
    assert_eq!(owner(&mut st, "S", &format!("msg_{MAX_THREAD_MESSAGES}"), T0), conv());
}

// js: session-tracker.test.js:598
#[test]
fn conversations_of_lists_the_live_conversations_of_a_session() {
    let mut st = tracker();
    st.begin_request("s1#a", T0, Some(&meta("s1", "a")));
    st.touch("s1#a", 0, SHARED, T0).unwrap().model = Some("claude-opus-4-1".into());
    st.record_tokens("s1#a", SHARED, &json!({"input_tokens": 500}), T0);
    st.end_request("s1#a", T0);
    st.begin_request("s1#b", T0, Some(&meta("s1", "b")));
    st.begin_request("s2#c", T0, Some(&meta("s2", "c")));
    st.touch("s1", 1, SHARED, T0);

    let rows = st.conversations_of("s1", T0);
    let mut ids: Vec<&str> = rows.iter().map(|r| r.row.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["s1", "s1#a", "s1#b"]);
    let find = |rows: &[ConversationRow], id: &str| rows.iter().find(|r| r.row.id == id).unwrap().clone();
    let a = find(&rows, "s1#a");
    assert_eq!(a.model.as_deref(), Some("claude-opus-4-1"));
    assert_eq!(a.row.tokens[SHARED].context, 500.0);
    assert_eq!(a.row.pins.iter().collect::<Vec<_>>(), [(&SHARED.to_string(), &0)]);
    assert_eq!(a.pin_bucket.as_deref(), Some(SHARED));
    let t = T0 + 1.0;
    st.touch("s1#a", 1, FABLE, t);
    assert_eq!(find(&st.conversations_of("s1", t), "s1#a").pin_bucket.as_deref(), Some(FABLE), "the newest pin");
    assert_eq!(find(&rows, "s1#b").model, None, "nothing routed for it yet");

    st.end_request("s1#b", t);
    let late = t + KNOWN + 1.0;
    st.touch("s1", 1, SHARED, late);
    let ids: Vec<String> = st.conversations_of("s1", late).into_iter().map(|r| r.row.id).collect();
    assert_eq!(ids, ["s1"], "expired records are skipped");
    assert!(st.conversations_of(None, late).is_empty());
}

// js: session-pin.test.js:224
#[test]
fn knows_session_matches_the_session_behind_a_conversation_key() {
    let (session, other) = ("3f2a1b9c-0000-4000-8000-000000000001", "9d0e4c11-0000-4000-8000-000000000002");
    let mut st = tracker();
    assert!(!st.knows_session(session, T0));
    let key = format!("{session}#abc");
    st.begin_request(key.as_str(), T0, Some(&meta(session, "abc")));
    st.end_request(key.as_str(), T0);
    assert!(st.knows_session(session, T0));
    st.touch(other, None, None, T0);
    assert!(st.knows_session(other, T0), "a key with no conversation is the session id itself");
    assert!(!st.knows_session(None, T0));
}

// ── outcomes (session-starved.test.js) ──

// js: session-starved.test.js:76
#[test]
fn the_streak_advances_on_failure_and_one_answer_resets_it() {
    let sid = "sess-starved";
    let mut st = tracker();
    st.begin_request(sid, T0, None);
    for _ in 0..5 {
        st.record_outcome(sid, false, T0);
    }
    assert_eq!(number(&item(&mut st, sid, T0), "starved"), 5.0);
    assert_eq!(st.record_outcome(sid, true, T0), Some(0));
    for _ in 0..5 {
        st.record_outcome(sid, false, T0);
    }
    assert_eq!(number(&item(&mut st, sid, T0), "starved"), 5.0, "and it climbs again");
}

// js: session-starved.test.js:86
#[test]
fn an_outcome_for_a_forgotten_session_creates_nothing() {
    let mut st = tracker();
    assert_eq!(st.record_outcome("never-seen", false, T0), None);
    assert!(!st.sessions.contains_key("never-seen"));
}

// ── the routed ring (load-distribution.test.js) ──

// js: load-distribution.test.js:28
#[test]
fn recent_requests_for_counts_inside_the_window() {
    let mut t = tracker();
    let mut now = 1_000_000.0;
    t.note_routed(0, now);
    t.note_routed(0, now + 1.0);
    t.note_routed(1, now + 2.0);
    assert_eq!([0, 1, 2].map(|i| t.recent_requests_for(i, now + 2.0)), [2, 1, 0]);
    now += LOAD_WINDOW_MS + 5.0;
    assert_eq!([0, 1].map(|i| t.recent_requests_for(i, now)), [0, 0]);
    t.note_routed(0, now);
    assert_eq!(t.recent_requests_for(0, now), 1);
    t.note_routed(1, now + 1000.0);
    t.note_routed(0, now + 2000.0);
    assert_eq!(t.recent_requests_for(0, now + LOAD_WINDOW_MS + 500.0), 1);
    assert_eq!(t.recent_requests_for(1, now + LOAD_WINDOW_MS + 500.0), 1);
}

// js: load-distribution.test.js:46
#[test]
fn the_routed_ring_is_bounded_and_survives_a_reindex() {
    let now = 5_000_000.0;
    let mut t = tracker();
    for i in 0..MAX_ROUTED + 10 {
        t.note_routed((i % 2) as i64, now);
    }
    assert_eq!(t.recent_requests_for(0, now) + t.recent_requests_for(1, now), MAX_ROUTED);
    t.remap_accounts(&|idx| (idx == 0).then_some(7));
    assert_eq!(t.recent_requests_for(7, now), MAX_ROUTED / 2);
    assert_eq!(t.recent_requests_for(1, now), 0);
    assert_eq!(t.recent_requests_for(0, now), 0);
}

// js: load-distribution.test.js:57
#[test]
fn note_routed_ignores_a_null_account() {
    let mut t = tracker();
    t.note_routed(None, T0);
    assert_eq!(t.recent_requests_for(0, T0), 0);
}

// ── token totals (session-token-accounting.test.js) ──

const SID: &str = "sess-a";
const OPUS_BUCKET: &str = SHARED;
const FABLE_BUCKET: &str = FABLE;

fn start_usage() -> Value {
    json!({"input_tokens": 12, "cache_read_input_tokens": 4000, "cache_creation_input_tokens": 300, "output_tokens": 1})
}

fn start_usage_with(read: u32, input: u32) -> Value {
    let mut usage = start_usage();
    usage["cache_read_input_tokens"] = json!(read);
    usage["input_tokens"] = json!(input);
    usage
}

fn tracker_with(id: &str) -> SessionTracker {
    let mut t = tracker();
    t.touch(id, None, None, T0);
    t
}

fn tokens_for(t: &SessionTracker, bucket: &str) -> Tokens {
    t.sessions[SID].tokens[bucket]
}

// js: session-token-accounting.test.js:46
#[test]
fn a_usage_report_is_attributed_to_its_session() {
    let mut t = tracker_with(SID);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), T0);
    let got = tokens_for(&t, OPUS_BUCKET);
    assert_eq!(
        (got.cache_read, got.cache_creation, got.input, got.output, got.reports),
        (4000.0, 300.0, 12.0, 1.0, 1.0)
    );
}

// js: session-token-accounting.test.js:61
#[test]
fn successive_reports_accumulate() {
    let mut t = tracker_with(SID);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), T0);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), T0);
    let got = tokens_for(&t, OPUS_BUCKET);
    assert_eq!((got.input, got.cache_read, got.reports), (24.0, 8000.0, 2.0));
}

// js: session-token-accounting.test.js:74
#[test]
fn context_tracks_the_latest_input_side() {
    let mut t = tracker_with(SID);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), T0);
    assert_eq!(tokens_for(&t, OPUS_BUCKET).context, 4312.0);
    t.record_tokens(SID, OPUS_BUCKET, &json!({"output_tokens": 500}), T0);
    assert_eq!(tokens_for(&t, OPUS_BUCKET).context, 4312.0);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage_with(9000, 12), T0);
    assert_eq!(tokens_for(&t, OPUS_BUCKET).context, 9312.0);
}

// js: session-token-accounting.test.js:89
#[test]
fn a_report_for_an_untracked_session_is_dropped() {
    let mut t = tracker();
    assert_eq!(t.record_tokens("never-seen", OPUS_BUCKET, &start_usage(), T0), None);
    assert!(t.sessions.is_empty());
    assert_eq!(t.record_tokens(None, OPUS_BUCKET, &start_usage(), T0), None);
    assert!(t.sessions.is_empty());
}

// js: session-token-accounting.test.js:103
#[test]
fn a_report_for_an_expired_session_is_dropped_with_it() {
    let mut t = SessionTracker::with_ttls(100.0, ACTIVE);
    t.touch(SID, None, None, 1000.0);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), 1000.0);
    assert_eq!(tokens_for(&t, OPUS_BUCKET).cache_read, 4000.0);
    assert_eq!(t.record_tokens(SID, OPUS_BUCKET, &start_usage(), 1500.0), None);
    assert!(!t.sessions.contains_key(SID), "the expired record was left behind");
}

// js: session-token-accounting.test.js:117
#[test]
fn a_stream_that_stops_after_its_first_report_keeps_what_it_spent() {
    let mut t = tracker_with(SID);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), T0);
    let got = tokens_for(&t, OPUS_BUCKET);
    assert_eq!((got.cache_read, got.output, got.reports), (4000.0, 1.0, 1.0));
}

// js: session-token-accounting.test.js:126
#[test]
fn a_malformed_report_contributes_zero() {
    let mut t = tracker_with(SID);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), T0);
    let bad = json!({"input_tokens": null, "cache_read_input_tokens": "lots"});
    t.record_tokens(SID, OPUS_BUCKET, &bad, T0);
    let got = tokens_for(&t, OPUS_BUCKET);
    for value in [got.cache_read, got.cache_creation, got.input, got.output, got.context, got.reports] {
        assert!(value.is_finite());
    }
    assert_eq!(got.cache_read, 4000.0, "a non-numeric field added nothing");
}

// js: session-token-accounting.test.js:142
#[test]
fn two_families_keep_their_totals_apart() {
    let mut t = tracker_with(SID);
    t.record_tokens(SID, OPUS_BUCKET, &start_usage(), T0);
    t.record_tokens(SID, FABLE_BUCKET, &start_usage_with(90, 3), T0);
    let (opus, fable) = (tokens_for(&t, OPUS_BUCKET), tokens_for(&t, FABLE_BUCKET));
    assert_eq!((opus.cache_read, fable.cache_read), (4000.0, 90.0));
    assert_eq!((opus.context, fable.context), (4312.0, 393.0));
}

// js: session-token-accounting.test.js:153
#[test]
fn a_report_with_no_bucket_is_dropped() {
    let mut t = tracker_with(SID);
    assert_eq!(t.record_tokens(SID, None, &start_usage(), T0), None);
    assert!(t.sessions[SID].tokens.is_empty());
}

// js: session-token-accounting.test.js:228
#[test]
fn stats_totals_known_sessions_and_the_live_footprint() {
    let mut t = tracker();
    t.touch("a", None, None, T0);
    t.touch("b", None, None, T0);
    t.record_tokens("a", OPUS_BUCKET, &start_usage(), T0);
    t.record_tokens("b", OPUS_BUCKET, &start_usage_with(1000, 12), T0);
    let s = t.stats(T0, false);
    let tokens = &s["tokens"];
    assert_eq!(number(tokens, "cacheRead"), 5000.0);
    assert_eq!(number(tokens, "input"), 24.0);
    assert_eq!(number(tokens, "reports"), 2.0);
    assert_eq!(number(tokens, "activeContext"), 4312.0 + 1312.0);
}

// js: session-token-accounting.test.js:240
#[test]
fn an_idle_session_keeps_totals_but_leaves_the_footprint() {
    let mut t = SessionTracker::with_ttls(KNOWN, 100.0);
    t.touch("a", None, None, 1000.0);
    t.record_tokens("a", OPUS_BUCKET, &start_usage(), 1000.0);
    assert_eq!(number(&t.stats(1000.0, false)["tokens"], "activeContext"), 4312.0);
    let s = t.stats(1500.0, false);
    assert_eq!(number(&s, "active"), 0.0);
    assert_eq!(number(&s["tokens"], "cacheRead"), 4000.0);
    assert_eq!(number(&s["tokens"], "activeContext"), 0.0);
}

// js: session-token-accounting.test.js:253
#[test]
fn stats_reports_each_family_and_the_total() {
    let mut t = tracker();
    t.touch("a", None, None, T0);
    t.record_tokens("a", OPUS_BUCKET, &start_usage(), T0);
    t.record_tokens("a", FABLE_BUCKET, &start_usage_with(90, 3), T0);
    let s = t.stats(T0, false);
    let by = &s["tokens"]["byBucket"];
    assert_eq!(number(&by[OPUS_BUCKET], "cacheRead"), 4000.0);
    assert_eq!(number(&by[FABLE_BUCKET], "cacheRead"), 90.0);
    assert_eq!(number(&s["tokens"], "cacheRead"), 4090.0);
    assert_eq!(number(&by[OPUS_BUCKET], "activeContext"), 4312.0);
    assert_eq!(number(&by[FABLE_BUCKET], "activeContext"), 393.0);
    assert_eq!(number(&s["tokens"], "activeContext"), 4705.0);
}
