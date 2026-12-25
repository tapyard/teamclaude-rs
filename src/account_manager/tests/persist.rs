//! What the state file keeps, and whose row it is.

use std::cell::RefCell;

use super::*;
use crate::js::{self, date};
use crate::session_tracker::SessionMetadata;

fn round_trip(value: &Value) -> Value {
    js::parse(&js::stringify(value)).unwrap()
}

fn weeks(m: &AccountManager) -> Vec<Option<f64>> {
    m.list().iter().map(|a| a.borrow().quota.unified_7d).collect()
}

/// Save a pool with these shares of the week, and restore it onto the other entries.
fn restart(from: Value, used: &[f64], to: Value) -> Vec<Option<f64>> {
    let source = manager(from);
    for (account, used) in source.list().iter().zip(used) {
        set_quota(account, json!({"unified7d": used}));
    }
    let restored = manager(to);
    restored.restore_quota_state(&round_trip(&source.export_quota_state()));
    weeks(&restored)
}

// js: quota-persistence.test.js:10
#[test]
fn a_saved_row_carries_identity_and_readings_and_no_credential() {
    let m = manager(json!([oauth("a", json!({"accountUuid": "p1", "orgUuid": "o1", "orgName": "Acme"}))]));
    set_quota(&m.account(0).unwrap(), json!({"unified7d": 0.42}));
    let saved = m.export_quota_state();
    // The bytes a Node version would write for the same state.
    let expected = concat!(
        r#"[{"id":null,"accountUuid":"p1","accountId":null,"userId":null,"provider":"anthropic","orgUuid":"o1","orgName":"Acme","name":"a","#,
        r#""profile":{"organizationType":null,"rateLimitTier":null,"seatTier":null,"hasClaudeMax":null,"hasClaudePro":null,"subscriptionLost":null,"familyRefusals":[]},"#,
        r#""quota":{"unified5h":null,"unified7d":0.42,"unified7dSonnet":null,"unified7dFable":null,"unified5hReset":null,"unified7dReset":null,"#,
        r#""unified7dSonnetReset":null,"unified7dFableReset":null,"unified5hSeenAt":null,"unified7dSeenAt":null,"unified7dSonnetSeenAt":null,"#,
        r#""unified7dFableSeenAt":null,"unifiedStatus":null,"unifiedStatusSeenAt":null,"tokensLimit":null,"tokensRemaining":null,"requestsLimit":null,"#,
        r#""requestsRemaining":null,"resetsAt":null,"scopedWeekly":{},"sessionWindowStated":null,"weeklyWindowStated":null},"#,
        r#""adaptive":{"burnRate":{},"concCap":null},"outsideSpend":{}}]"#,
    );
    assert_eq!(js::stringify(&saved), expected);
}

/// The same readings give the bytes the Node version saves (`tests/fixtures/make-quota-state.mjs`), and what it saved is
/// taken up whole: a switch between the two loses nothing either way.
#[test]
fn the_state_is_the_one_the_node_version_writes() {
    let now = date::parse("2026-11-02T12:00:00Z");
    let _clock = crate::clock::freeze(now);
    let login = |name: &str, extra: Value| {
        let mut entry = oauth(name, extra);
        entry["accessToken"] = json!(format!("at-{name}"));
        entry["refreshToken"] = json!(format!("rt-{name}"));
        entry
    };
    let entries = json!([
        login("max", json!({"id": "x1", "accountUuid": "p1", "orgUuid": "o1", "hasClaudeMax": true, "hasClaudePro": false,
            "rateLimitTier": "default_claude_max_20x"})),
        login("cx", json!({"id": "x2", "provider": "codex", "accountId": "acc"})),
        {"id": "x3", "name": "key", "type": "apikey", "apiKey": "k", "credit": {"amount": 200, "cycleStart": "2026-11-02"}},
    ]);
    let m = manager(entries.clone());
    let answer = unified(&[
        ("5h-utilization", "0.2"),
        ("5h-reset", "1793628000"),
        ("7d-utilization", "0.4"),
        ("7d-reset", "1793880000"),
        ("7d_oi-utilization", "0.5"),
        ("status", "allowed"),
    ]);
    m.update_quota(0, &answer, OPUS, Some(200));
    let fable = WindowReading { utilization: Some(0.5), reset_at: None };
    let banked = crate::oauth::BankedResets {
        available: 1.0,
        applicable: 1.0,
        expires_at: Some(now + 1.0),
        ..Default::default()
    };
    m.apply_usage_data(
        0,
        &crate::oauth::Usage {
            scoped_weekly: [("fable".to_string(), fable)].into_iter().collect(),
            scoped_weekly_listed: true,
            reset_credits: Some(banked),
            ..Default::default()
        },
    );
    m.apply_profile_data(0, &json!({"hasClaudeMax": false, "hasClaudePro": false}));
    m.mark_family_refused(0, FABLE, "allowance-spent", Some("d"));
    m.account(0).unwrap().update(|a| a.family_refusals[0].armed_at = now);
    m.pause_account(0, 5.0, Some(8.0));
    m.mark_credential_rejected(0, "why");
    let codex = headers(
        "x-codex-",
        &[
            ("plan-type", "pro".into()),
            ("primary-used-percent", "35".into()),
            ("primary-window-minutes", "10080".into()),
            ("primary-reset-at", "1793880000".into()),
        ],
    );
    m.update_quota(1, &codex, Some("gpt-5"), Some(200));
    m.apply_codex_usage_data(
        1,
        &crate::codex_usage::CodexUsage {
            seven_day: Some(WindowReading { utilization: Some(0.36), reset_at: Some(1793880000000.0) }),
            reset_credits: Some(crate::codex_usage::ResetCreditCounts { available: 2.0, applicable: None }),
            ..Default::default()
        },
    );
    let tokens = headers(
        "anthropic-ratelimit-tokens-",
        &[("limit", "1000".into()), ("remaining", "100".into()), ("reset", "2026-11-02T13:00:00Z".into())],
    );
    m.update_quota(2, &tokens, OPUS, Some(200));
    m.record_token_usage(2, None, OPUS, &json!({"input_tokens": 1_000_000, "output_tokens": 0}));

    let node = crate::support::renamed(include_str!("../../../tests/fixtures/quota-state-node.json"));
    let node = js::parse(&node).unwrap()["state"].clone();
    assert_eq!(js::stringify(&m.export_quota_state()), js::stringify(&node));
    let after = manager(entries);
    after.restore_quota_state(&node);
    assert!(js::value::deep_equal(&after.export_quota_state(), &node));
    assert_eq!(after.account(0).unwrap().borrow().status, AccountStatus::Error);
}

// js: quota-persistence.test.js:33
// js: quota-persistence.test.js:48
// js: quota-persistence.test.js:64
#[test]
fn readings_plan_and_learning_survive_a_restart() {
    let entry = json!([oauth(
        "a",
        json!({"accountUuid": "p1", "orgUuid": "o1", "organizationType": "claude_team",
        "rateLimitTier": "default_raven", "seatTier": "team_standard"})
    )]);
    let m = manager(entry);
    let a = m.account(0).unwrap();
    set_quota(
        &a,
        json!({"unified5h": 0.3, "unified7d": 0.6, "unified7dReset": now_ms() + HOUR, "sessionWindowStated": true,
        "weeklyWindowStated": false}),
    );
    a.update(|a| {
        a.quota.claude_reset_hold_until = Some(now_ms() + HOUR);
        a.quota.reset_credits = Some(ResetCredits {
            available: 2.0,
            applicable: Some(1.0),
            seen_at: 5.0,
            expires_at: None,
            fable: Some(1.0),
            fable_expires_at: Some(7.0),
        });
    });
    let now = now_ms();
    for (used, at) in [(0.10, now), (0.20, now + 5.0 * 60_000.0)] {
        m.burn_rate_learner.borrow_mut().observe_utilization(0, "unified7d", used, at);
    }
    m.concurrency_learner.borrow_mut().restore(0, &json!(3.5));

    let saved = round_trip(&m.export_quota_state());
    assert_eq!(
        js::stringify(&saved[0]["quota"]["resetCredits"]),
        r#"{"available":2,"applicable":1,"expiresAt":null,"fable":1,"fableExpiresAt":7,"seenAt":5}"#
    );
    let after = manager(json!([oauth("a", json!({"accountUuid": "p1", "orgUuid": "o1"}))]));
    after.restore_quota_state(&saved);
    let b = after.account(0).unwrap();
    assert_eq!(b.borrow().quota, a.borrow().quota);
    let plan =
        |a: &AccountRef| a.with(|a| (a.organization_type.clone(), a.rate_limit_tier.clone(), a.seat_tier.clone()));
    assert_eq!(plan(&b), (Some("claude_team".into()), Some("default_raven".into()), Some("team_standard".into())));
    assert_eq!(
        after.burn_rate_learner.borrow().reserve(0, "unified7d"),
        m.burn_rate_learner.borrow().reserve(0, "unified7d")
    );
    assert_eq!((after.concurrency_learner.borrow().cap(0), b.borrow().probing), (3.5, false));
}

// js: quota-persistence.test.js:79
// js: quota-persistence.test.js:132
// js: quota-persistence.test.js:142
// js: quota-persistence.test.js:152
// js: quota-persistence.test.js:162
// js: quota-persistence.test.js:171
// js: quota-persistence.test.js:181
// js: quota-persistence.test.js:191
// js: quota-persistence.test.js:201
// js: quota-persistence.test.js:221
#[test]
fn a_row_goes_to_its_own_entry_only() {
    let row = |name: &str, extra: Value| oauth(name, extra);
    let id = |id: &str, name: &str| oauth(name, json!({"id": id}));
    let person = |id: &str, name: &str, uuid: &str| oauth(name, json!({"id": id, "accountUuid": uuid}));
    let codex = |name: &str, more: Value| {
        let mut entry = oauth(name, json!({"provider": "codex"}));
        for (key, value) in more.as_object().unwrap() {
            entry[key] = value.clone();
        }
        entry
    };
    // By identity, not by place.
    let acme = row("a@x.com (Acme)", json!({"accountUuid": "p1", "orgUuid": "o1"}));
    let personal = row("a@x.com (Personal)", json!({"accountUuid": "p1", "orgUuid": "o2"}));
    assert_eq!(restart(json!([acme, personal]), &[0.1, 0.9], json!([personal, acme])), [Some(0.9), Some(0.1)]);
    let two = json!([id("a", "alice"), id("b", "bob")]);
    assert_eq!(
        restart(two.clone(), &[0.1, 0.9], json!([id("a", "alice"), id("b", "carol"), id("c", "bob")])),
        [Some(0.1), Some(0.9), None]
    );
    assert_eq!(restart(two, &[0.1, 0.9], json!([id("a", "alice"), id("c", "bob")])), [Some(0.1), None]);
    let known = json!([person("a", "alice", "p1"), person("b", "bob", "p2")]);
    for newcomer in [person("c", "robert", "p2"), id("c", "bob")] {
        assert_eq!(
            restart(known.clone(), &[0.1, 0.9], json!([person("a", "alice", "p1"), newcomer])),
            [Some(0.1), None]
        );
    }
    let bob = json!({"id": "b", "accountId": "w1", "userId": "u1"});
    let mut robert = bob.clone();
    robert["id"] = json!("c");
    assert_eq!(restart(json!([codex("bob", bob)]), &[0.9], json!([codex("robert", robert.clone())])), [None]);
    let removed = json!([codex("ann", json!({"id": "a"})), codex("bob", json!({"id": "b", "accountId": "w1"}))]);
    assert_eq!(restart(removed, &[0.1, 1.0], json!([codex("ann", robert)])), [None]);
    let no_org = json!([id("w", "bob"), person("p", "bob", "p1")]);
    let in_org = row("bob", json!({"id": "n", "accountUuid": "p1", "orgUuid": "o1"}));
    assert_eq!(restart(no_org, &[0.08, 1.0], json!([in_org])), [None]);
    assert_eq!(
        restart(
            json!([person("a", "bob", "p1")]),
            &[0.9],
            json!([person("a", "bob", "p1"), person("c", "bob2", "p1")])
        ),
        [Some(0.9), None]
    );
    // The entry's id now names somebody else.
    assert_eq!(
        restart(known, &[0.1, 0.9], json!([person("a", "alice", "p3"), person("b", "bob", "p2")])),
        [None, Some(0.9)]
    );
}

// js: quota-persistence.test.js:210
#[test]
fn a_row_of_an_older_version_is_found_by_identity() {
    let entry = |id: &str, name: &str| oauth(name, json!({"id": id}));
    let source = manager(json!([entry("a", "alice"), entry("b", "bob")]));
    set_quota(&source.account(0).unwrap(), json!({"unified7d": 0.1}));
    set_quota(&source.account(1).unwrap(), json!({"unified7d": 0.9}));
    let mut saved = source.export_quota_state();
    for row in saved.as_array_mut().unwrap() {
        row.as_object_mut().unwrap().shift_remove("id");
    }
    let restored = manager(json!([entry("b", "bob"), entry("a", "alice")]));
    restored.restore_quota_state(&saved);
    assert_eq!(weeks(&restored), [Some(0.9), Some(0.1)]);
}

// js: quota-persistence.test.js:231
// js: quota-persistence.test.js:241
// js: quota-persistence.test.js:267
#[test]
fn what_a_state_file_may_hold() {
    let m = manager(json!([
        oauth("a", json!({"accountUuid": "p1"})),
        oauth("b", json!({"accountUuid": "p2"})),
        oauth("c", json!({"accountUuid": "p3"})),
    ]));
    for nothing in
        [Value::Null, json!({}), json!([null, 3, {"accountUuid": "p1"}, {"accountUuid": "p1", "quota": null}])]
    {
        m.restore_quota_state(&nothing);
        assert_eq!(weeks(&m), [None; 3]);
    }
    m.restore_quota_state(&json!([{"accountUuid": "p1", "quota": {"unified7d": 0.5, "unified7dReset": 1000}}]));
    assert_eq!(weeks(&m)[0], Some(0.5));
    m.refresh_expired_quotas(None, None, None);
    assert_eq!(weeks(&m)[0], None);

    let at = date::iso_string(now_ms() + HOUR);
    m.restore_quota_state(&json!([
        {"accountUuid": "p1", "quota": {"tokensLimit": 0, "tokensRemaining": 0, "requestsLimit": 0, "requestsRemaining": 0, "resetsAt": at}},
        {"accountUuid": "p2", "quota": {"tokensLimit": 1000, "tokensRemaining": 100, "requestsLimit": 50, "requestsRemaining": 5, "resetsAt": at}},
        {"accountUuid": "p3", "quota": {"tokensRemaining": 7, "requestsRemaining": 3, "resetsAt": at}},
    ]));
    let limits = |i: i64| {
        let account = m.account(i).unwrap();
        let q = &account.borrow().quota;
        ([q.tokens_limit, q.tokens_remaining, q.requests_limit, q.requests_remaining], q.resets_at.clone())
    };
    let used = |i: i64| m.max_utilization(&m.account(i).unwrap().borrow(), None);
    assert_eq!((limits(0), used(0)), (([None; 4], Some(at.clone())), 0.0));
    assert_eq!((limits(1).0, used(1)), ([Some(1000.0), Some(100.0), Some(50.0), Some(5.0)], 0.9));
    assert_eq!(limits(2).0, [None, Some(7.0), None, Some(3.0)]);
}

// js: identity-provider.test.js:47
// js: identity-provider.test.js:68
#[test]
fn a_codex_account_restores_its_own_quota_and_not_its_namesakes() {
    let claude = oauth("me@example.com", json!({"accountUuid": "uuid-1", "orgUuid": "org-1", "orgName": "Acme"}));
    let codex = oauth("me@example.com", json!({"provider": "codex", "accountId": "chatgpt-1"}));
    let m = manager(json!([claude, codex]));
    m.restore_quota_state(&json!([{"accountUuid": "uuid-1", "orgUuid": "org-1", "orgName": "Acme", "name": "me@example.com",
        "quota": {"unified7d": 0.69, "unified7dFable": 1, "scopedWeekly": {"fable": {"utilization": 1, "resetAt": now_ms() + DAY}}}}]));
    assert_eq!(weeks(&m), [Some(0.69), None]);
    let other = m.account(1).unwrap();
    assert!(other.borrow().quota.unified_7d_fable.is_none() && other.borrow().quota.scoped_weekly.is_empty());
    let m = manager(json!([codex]));
    let mut saved = m.export_quota_state();
    saved[0]["quota"]["unified7d"] = json!(0.35);
    m.restore_quota_state(&saved);
    assert_eq!(weeks(&m), [Some(0.35)]);
}

// ── Affinity ─────────────────────────────────────────────────

fn three() -> Vec<Value> {
    ["a", "b", "c"].map(|id| api_key(id, json!({"id": id}))).to_vec()
}

const KEY: &str = "client/abcdefghijklmnopqrstuv";

// js: affinity-persistence.test.js:237
#[test]
fn pins_follow_entry_ids_and_ambiguous_ones_are_dropped() {
    let source = manager(json!(three()));
    {
        let mut tracker = source.session_tracker.borrow_mut();
        let metadata = SessionMetadata {
            session_id: Some("client"),
            conversation: Some("abcdefghijklmnopqrstuv"),
            client: None,
            dimensions: None,
        };
        tracker.begin_request(KEY, now_ms(), Some(&metadata));
        tracker.touch(KEY, 1, "unified7d", now_ms());
        tracker.record_thread_message(KEY, "msg_1", None, now_ms());
    }
    // A disabled account is still an identity.
    source.set_disabled(1, true);
    let saved = round_trip(&source.export_affinity_state());
    assert_eq!(saved["sessions"][0]["pins"][0]["account"], json!({"id": "b", "provider": "anthropic"}));

    let pinned = |entries: Vec<Value>| {
        let m = manager(json!(entries));
        m.restore_affinity_state(&saved);
        let mut tracker = m.session_tracker.borrow_mut();
        assert!(tracker.thread_owner("client", "msg_1", now_ms()).is_some());
        tracker.pinned_account(KEY, "unified7d", now_ms())
    };
    let mut renamed = three();
    renamed.rotate_left(1);
    renamed[0]["name"] = json!("renamed");
    assert_eq!(pinned(renamed), Some(0));
    let without = three().into_iter().filter(|a| a["id"] != "b").collect();
    let mut twice = three();
    twice.push(twice[1].clone());
    let mut elsewhere = three();
    elsewhere[1]["provider"] = json!("codex");
    for entries in [without, twice, elsewhere] {
        assert_eq!(pinned(entries), None);
    }
    let anonymous = manager(json!([api_key("a", json!({}))]));
    anonymous.session_tracker.borrow_mut().touch("anon", 0, "unified7d", now_ms());
    assert_eq!(anonymous.export_affinity_state()["sessions"], json!([]));
}

// ── Accounts that come and go ────────────────────────────────

// js: adaptive-distribution.test.js:409
#[test]
fn what_is_kept_by_place_follows_a_removal() {
    let m = manager(json!([oauth("a", json!({})), oauth("b", json!({})), oauth("c", json!({}))]));
    let now = now_ms();
    for (index, used) in [(1, 0.11), (2, 0.20)] {
        let mut learner = m.burn_rate_learner.borrow_mut();
        learner.observe_utilization(index, "unified7d", 0.10, now);
        learner.observe_utilization(index, "unified7d", used, now + 5.0 * 60_000.0);
        m.concurrency_learner.borrow_mut().restore(index, &json!(3 * index));
        m.outside_spend.borrow_mut().observe(index, "unified7d", used, None, "seq:0", now);
    }
    let reserve = |index| m.burn_rate_learner.borrow().reserve(index, "unified7d");
    let (b, c) = (reserve(1), reserve(2));
    m.route_pins.borrow_mut().extend([("x".to_string(), 0), ("y".to_string(), 2)]);
    m.session_tracker.borrow_mut().touch("s", 2, "unified7d", now);
    assert!(m.set_current_account(2) && !m.set_current_account(9));
    let removed: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = removed.clone();
    m.on_account_removed.set(Rc::new(move |a| sink.borrow_mut().push(a.name())));

    let first = m.account(0).unwrap();
    m.remove_account(0);
    m.remove_account(7);
    assert_eq!((removed.borrow().as_slice(), first.index()), (["a".to_string()].as_slice(), -1));
    assert_eq!(m.list().iter().map(|a| (a.name(), a.index())).collect::<Vec<_>>(), [("b".into(), 0), ("c".into(), 1)]);
    assert_eq!((reserve(0), reserve(1)), (b, c));
    let cap = |index| m.concurrency_learner.borrow().cap(index);
    assert_eq!((cap(0), cap(1)), (3.0, 6.0));
    assert!(
        m.outside_spend.borrow().view_all(2, now).is_empty() && !m.outside_spend.borrow().view_all(1, now).is_empty()
    );
    assert_eq!(m.route_pins.borrow().iter().map(|(k, v)| (k.as_str(), *v)).collect::<Vec<_>>(), [("y", 1)]);
    assert_eq!(m.session_tracker.borrow_mut().pinned_account("s", "unified7d", now), Some(1));
    assert_eq!(
        (m.current_index.get(), m.manual_account.borrow().as_ref().map(AccountRef::name)),
        (1, Some("c".into()))
    );
    // The current account goes: the cursor is left at a neighbour, and the manual choice is nobody.
    m.remove_account(1);
    assert_eq!((m.current_index.get(), m.manual_account.borrow().is_none()), (0, true));
    assert!(m.provider_cursors.borrow().is_empty());
}
