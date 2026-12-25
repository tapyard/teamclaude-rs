//! Storm control: the ramp, pauses, admission.

use std::cell::Cell;

use super::*;
use crate::clock::{self, sleep};
use crate::console;

fn ramped(ramp: Value) -> (Rc<AccountManager>, AccountRef) {
    let options = ManagerOptions { ramp, ..Default::default() };
    let m = manager_with(json!([oauth("a", json!({}))]), json!(0.98), options);
    let account = m.account(0).unwrap();
    (m, account)
}

/// Let whatever is due run.
async fn settle() {
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

async fn advance(ms: f64) {
    sleep(ms).await;
    settle().await;
}

/// An admission under way, how often it has looked, and whether its client has left.
struct Waiting {
    outcome: Rc<Cell<Option<bool>>>,
    checks: Rc<Cell<u32>>,
    gone: Rc<Cell<bool>>,
}

fn admit(m: &Rc<AccountManager>) -> Waiting {
    let w = Waiting { outcome: Rc::default(), checks: Rc::default(), gone: Rc::default() };
    let (m, outcome, checks, gone) = (m.clone(), w.outcome.clone(), w.checks.clone(), w.gone.clone());
    tokio::task::spawn_local(async move {
        let aborted = || {
            checks.set(checks.get() + 1);
            gone.get()
        };
        outcome.set(Some(m.admit(0, aborted).await));
    });
    w
}

// js: storm-control.test.js:21
#[test]
fn the_cap_grows_and_lifts_after_the_window() {
    let (m, a) = ramped(json!({"startConc": 1, "stepConc": 2, "stepMs": 100, "windowMs": 1000, "pollMs": 5}));
    assert_eq!(m.ramp_cap(&a, 0.0), f64::INFINITY);
    a.update(|a| a.ramp_started_at = Some(1000.0));
    for (at, cap) in [(1000.0, 1.0), (1100.0, 3.0), (1250.0, 5.0), (2000.0, f64::INFINITY)] {
        assert_eq!(m.ramp_cap(&a, at), cap);
    }
    assert_eq!(a.borrow().ramp_started_at, None);
}

// js: storm-control.test.js:36
// js: storm-control.test.js:66
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_second_request_waits_for_a_slot_or_leaves() {
    let _clock = clock::follow_tokio(1e12);
    let (m, a) = ramped(json!({"startConc": 1, "stepConc": 1, "stepMs": 10_000, "windowMs": 60_000, "pollMs": 5}));
    m.begin_ramp(&a);
    assert!(m.admit(0, || false).await);
    let second = admit(&m);
    settle().await;
    for polls in 1..=3 {
        advance(5.0).await;
        assert_eq!((second.checks.get(), second.outcome.get()), (polls + 1, None));
    }
    assert_eq!(a.borrow().in_flight, 1);
    m.release(0, true);
    advance(5.0).await;
    assert_eq!((second.outcome.get(), a.borrow().in_flight), (Some(true), 1));

    let third = admit(&m);
    advance(5.0).await;
    advance(5.0).await;
    assert_eq!(third.outcome.get(), None);
    third.gone.set(true);
    advance(5.0).await;
    assert_eq!((third.outcome.get(), a.borrow().in_flight), (Some(false), 1));
}

/// Whoever looks at the cap once the window is over also ends the ramp: a change in the middle of the decision.
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_first_request_after_the_window_ends_the_ramp_and_is_let_through() {
    let _clock = clock::follow_tokio(1e12);
    let (m, a) = ramped(json!({"startConc": 1, "stepConc": 1, "stepMs": 10_000, "windowMs": 1000, "pollMs": 5}));
    m.begin_ramp(&a);
    let admitted = [admit(&m), admit(&m), admit(&m)];
    settle().await;
    assert_eq!(admitted.iter().filter(|w| w.outcome.get() == Some(true)).count(), 1);
    advance(1000.0).await;
    advance(5.0).await;
    assert!(admitted.iter().all(|w| w.outcome.get() == Some(true)));
    assert_eq!(a.with(|a| (a.in_flight, a.ramp_started_at)), (3, None));

    // The same with nobody waiting: the state every request met from then on.
    m.pause_account(0, 1.0, None);
    advance(5000.0).await;
    assert!(m.admit(0, || false).await);
    assert_eq!(a.with(|a| (a.in_flight, a.ramp_started_at)), (4, None));
}

/// A reader of an account that may also change it is refused to a caller holding a view, whether or not it changes
/// anything this time: the defect would show only on the request that meets a lapsed window.
#[test]
fn a_held_view_is_found_by_every_reader_that_may_write() {
    let (m, a) = ramped(json!({}));
    let now = now_ms();
    let readers: [(&str, &dyn Fn()); 9] = [
        ("ramp_cap", &|| _ = m.ramp_cap(&a, now)),
        ("entitlement_denied", &|| _ = m.entitlement_denied(&a, now)),
        ("model_denied", &|| _ = m.model_denied(&a, OPUS, now)),
        ("family_refused", &|| _ = m.family_refused(&a, OPUS, now)),
        ("routing_down", &|| _ = m.routing_down(&a, now)),
        ("credential_held", &|| _ = m.credential_held(&a, now)),
        ("is_billing_rejected", &|| _ = m.is_billing_rejected(0, now)),
        ("clear_expired_quotas", &|| _ = m.clear_expired_quotas(&a)),
        ("is_available", &|| _ = m.is_available(&a, OPUS, None)),
    ];
    for (name, read) in readers {
        read();
        let view = a.borrow();
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_err();
        let message = refused.downcast_ref::<String>().unwrap();
        assert!(message.contains("may change while a view of it is held"), "{name}: {message}");
        drop(view);
        read();
    }
}

// js: storm-control.test.js:87
// js: storm-control.test.js:365
#[tokio::test(flavor = "local")]
async fn a_ramp_turned_off_does_not_pace() {
    for (enabled, shown) in
        [(json!(false), None), (json!(0), Some("0")), (json!(null), Some("null")), (json!(""), Some("\"\""))]
    {
        let printed = console::capture();
        let (m, a) = ramped(json!({"enabled": enabled}));
        assert!(!m.ramp.enabled);
        m.begin_ramp(&a);
        assert_eq!((a.with(|a| a.ramp_started_at), m.ramp_cap(&a, now_ms())), (None, f64::INFINITY));
        assert!(m.admit(0, || false).await && m.admit(0, || false).await);
        assert_eq!(a.borrow().in_flight, 2);
        let lines = printed.lines();
        assert_eq!(lines.len(), usize::from(shown.is_some()));
        if let Some(shown) = shown {
            assert!(
                lines[0].contains(&format!("enabled {shown} is not true or false, so it is read as false")),
                "{lines:?}"
            );
        }
    }
}

// js: storm-control.test.js:104
// js: storm-control.test.js:204
#[tokio::test(flavor = "local")]
async fn slots_never_go_below_zero_on_an_added_account_too() {
    let (m, a) = ramped(json!({"startConc": 1, "stepConc": 1, "stepMs": 10_000, "windowMs": 60_000, "pollMs": 5}));
    m.release(0, true);
    m.release(0, true);
    assert_eq!(a.borrow().in_flight, 0);
    let index = m.add_account(&oauth("b", json!({})));
    let b = m.account(index).unwrap();
    assert_eq!((b.borrow().in_flight, b.borrow().ramp_started_at, b.borrow().paused_until), (0, None, None));
    assert!(m.admit(index, || false).await);
    assert_eq!(b.borrow().in_flight, 1);
    m.release(index, true);
    assert_eq!(b.borrow().in_flight, 0);
}

// js: storm-control.test.js:113
// js: storm-control.test.js:123
// js: storm-control.test.js:191
// js: bounded-failover.test.js:321
#[test]
fn a_pause_is_no_hold_and_arms_the_ramp_at_its_end() {
    let (m, a) = ramped(json!({"startConc": 1, "stepConc": 1, "stepMs": 250, "windowMs": 30_000, "pollMs": 5}));
    assert!(!m.is_paused(0, now_ms()));
    m.pause_account(0, 30.0, None);
    let until = a.borrow().paused_until.unwrap();
    assert!(until > now_ms() && m.is_paused(0, now_ms()));
    assert!(!m.is_paused(0, until) && !m.is_paused(99, now_ms()));
    assert_eq!((a.borrow().status, a.borrow().rate_limited_until), (AccountStatus::Active, None));
    assert!(m.is_available(&a, OPUS, None));
    assert_eq!(a.borrow().ramp_started_at, Some(until));
    assert_eq!((m.ramp_cap(&a, until), m.ramp_cap(&a, until + 250.0)), (1.0, 2.0));
    m.pause_account(0, 1.0, None);
    assert_eq!(a.borrow().paused_until, Some(until), "never shortened");
}

// js: storm-control.test.js:134
#[tokio::test(flavor = "local")]
async fn a_length_that_is_none_holds_nothing() {
    let (m, a) = ramped(json!({"startConc": 1, "stepConc": 1, "stepMs": 10, "windowMs": 100, "pollMs": 5}));
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -5.0] {
        m.pause_account(0, bad, None);
        m.mark_rate_limited(0, bad);
    }
    {
        let a = a.borrow();
        assert_eq!((a.paused_until, a.ramp_started_at, a.rate_limited_until), (None, None, None));
        assert_eq!(a.status, AccountStatus::Active);
    }
    assert_eq!(m.ramp_cap(&a, now_ms()), f64::INFINITY);
    assert!(m.admit(0, || false).await);
    m.release(0, true);
    m.mark_rate_limited(0, 30.0);
    assert_eq!(a.borrow().status, AccountStatus::Throttled);
}

// js: storm-control.test.js:153
// js: storm-control.test.js:174
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_pause_holds_requests_until_it_lifts_or_they_leave() {
    let _clock = clock::follow_tokio(1e12);
    let (m, a) = ramped(json!({"startConc": 10, "stepConc": 1, "stepMs": 10, "windowMs": 60_000, "pollMs": 5}));
    a.update(|a| a.paused_until = Some(now_ms() + 120.0));
    let held = admit(&m);
    for _ in 1..120 {
        advance(1.0).await;
    }
    assert_eq!((held.outcome.get(), a.borrow().in_flight), (None, 0));
    advance(1.0).await;
    assert_eq!((held.outcome.get(), a.borrow().in_flight), (Some(true), 1));

    let (m, a) = ramped(json!({"pollMs": 5}));
    a.update(|a| a.paused_until = Some(now_ms() + 10_000.0));
    let leaving = admit(&m);
    advance(20.0).await;
    advance(20.0).await;
    assert_eq!(leaving.outcome.get(), None);
    leaving.gone.set(true);
    advance(20.0).await;
    assert_eq!((leaving.outcome.get(), a.borrow().in_flight), (Some(false), 0));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_request_waiting_on_a_removed_account_takes_no_slot() {
    let _clock = clock::follow_tokio(1e12);
    let (m, a) = ramped(json!({"pollMs": 5}));
    a.update(|a| a.paused_until = Some(now_ms() + 10_000.0));
    let waiting = admit(&m);
    settle().await;
    m.remove_account(0);
    advance(20.0).await;
    assert_eq!((waiting.outcome.get(), a.borrow().in_flight), (Some(true), 0));
}

// js: storm-control.test.js:241
// js: storm-control.test.js:306
#[test]
fn values_the_ramp_cannot_use_are_named_and_dropped() {
    // Infinity (1e999 in a config) is the one value of the sample's list that JSON cannot hold here.
    let printed = console::capture();
    let (m, _) = ramped(json!({"startConc": "1", "stepConc": 0, "stepMs": -250, "pollMs": null, "enabled": "false",
        "startconc": 2}));
    assert_eq!(m.ramp, RAMP_DEFAULTS);
    let lines = printed.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    for named in [
        "startConc \"1\"",
        "stepConc 0",
        "stepMs -250",
        "pollMs null",
        "enabled \"false\" is not true or false, so it is read as true",
        "startconc (not a setting)",
    ] {
        assert!(lines[0].contains(named), "{named} in {}", lines[0]);
    }
    ramped(json!({"startConc": [1], "stepConc": ["2"], "stepMs": {}}));
    for named in ["startConc [1]", "stepConc [\"2\"]", "stepMs {}"] {
        assert!(printed.lines()[1].contains(named), "{named} in {}", printed.lines()[1]);
    }
    ramped(json!([]));
    assert!(printed.lines()[2].contains("stormRamp: ignoring [] — it must be an object"));
}

// js: storm-control.test.js:252
// js: storm-control.test.js:262
#[test]
fn usable_values_are_kept_and_what_is_no_object_is_said() {
    let printed = console::capture();
    let (m, _) = ramped(
        json!({"enabled": false, "startConc": 0.5, "stepConc": 2, "stepMs": 100, "windowMs": 1000, "pollMs": 5}),
    );
    let expected =
        StormRamp { enabled: false, start_conc: 0.5, step_conc: 2.0, step_ms: 100.0, window_ms: 1000.0, poll_ms: 5.0 };
    assert_eq!(m.ramp, expected);
    assert_eq!(ramped(json!(null)).0.ramp, RAMP_DEFAULTS);
    assert!(printed.lines().is_empty());
    for (n, bad) in [json!(false), json!("off"), json!([1, 2])].into_iter().enumerate() {
        assert_eq!(ramped(bad).0.ramp, RAMP_DEFAULTS);
        assert_eq!(printed.lines().len(), n + 1);
        assert!(printed.lines()[n].contains("it must be an object"));
    }
}

// js: storm-control.test.js:271
// js: storm-control.test.js:286
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_bad_start_neither_loosens_nor_blocks_the_ramp() {
    let _clock = clock::follow_tokio(1e12);
    let (m, a) = ramped(json!({"startConc": "1", "stepMs": 10_000, "pollMs": 5}));
    m.begin_ramp(&a);
    assert_eq!(m.ramp_cap(&a, a.with(|a| a.ramp_started_at).unwrap()), 1.0);
    let waits: Vec<Waiting> = (0..5).map(|_| admit(&m)).collect();
    settle().await;
    assert_eq!(waits.iter().filter(|w| w.outcome.get() == Some(true)).count(), 1);
    waits.iter().for_each(|w| w.gone.set(true));
    advance(5.0).await;
    assert!(waits.iter().all(|w| w.outcome.get().is_some()));

    let (m, a) = ramped(json!({"startConc": 0, "stepConc": 0, "windowMs": 2000, "pollMs": 5}));
    m.begin_ramp(&a);
    assert_eq!(m.ramp_cap(&a, a.with(|a| a.ramp_started_at).unwrap()), 1.0);
    let first = admit(&m);
    settle().await;
    assert_eq!(first.outcome.get(), Some(true));
}

// js: storm-control.test.js:315
#[test]
fn a_poll_a_timer_cannot_keep_is_replaced() {
    for poll in [json!(0), json!(0.001), json!(1), json!(4), json!(2.5), json!(7.5), json!(536_870_912), json!(3e9)] {
        let printed = console::capture();
        assert_eq!(ramped(json!({"pollMs": poll})).0.ramp.poll_ms, 50.0);
        assert_eq!(printed.lines().len(), 1);
        let shown = crate::js::string_of(&poll);
        assert!(printed.lines()[0].contains(&format!("pollMs {shown}")), "{}", printed.text());
    }
    for poll in [5.0, 536_870_911.0] {
        let printed = console::capture();
        assert_eq!(ramped(json!({"pollMs": poll})).0.ramp.poll_ms, poll);
        assert!(printed.lines().is_empty());
    }
}

// js: storm-control.test.js:335
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_waiting_request_looks_again_after_each_poll() {
    let _clock = clock::follow_tokio(1e12);
    for (poll, every) in [(0, 50.0), (1, 50.0), (5, 5.0)] {
        let (m, a) = ramped(json!({"pollMs": poll, "stepMs": 10_000}));
        m.begin_ramp(&a);
        assert!(m.admit(0, || false).await);
        let waiting = admit(&m);
        settle().await;
        for checks in 1..=2 {
            assert_eq!(waiting.checks.get(), checks);
            advance(every - 1.0).await;
            assert_eq!(waiting.checks.get(), checks, "pollMs {poll}");
            advance(1.0).await;
            assert_eq!(waiting.checks.get(), checks + 1, "pollMs {poll}");
        }
        waiting.gone.set(true);
        advance(every).await;
        assert_eq!(waiting.outcome.get(), Some(false));
    }
}
