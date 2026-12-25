//! Warm-ups of a rolling slot put off until just after a reset that is close.

use super::schedule::{Bench, at, bench_with, rolling};
use super::*;

const ANCHOR: &str = "2030-09-01T12:30:00.000Z";
const SLOT: &str = "2030-09-01T07:30:00.001Z";
/// Ten seconds after the reset at 07:31:00.001.
const DUE: &str = "2030-09-01T07:31:10.001Z";
/// Its last moment.
const LATE: &str = "2030-09-01T07:32:10.001Z";

/// A schedule started a minute before its slot over accounts whose windows reset at these times, and the slot gone off.
async fn after_slot(accounts: &[(&str, Option<&str>)]) -> Bench {
    let names: Vec<&str> = accounts.iter().map(|(name, _)| *name).collect();
    let b = bench_with(named(&names), Some(rolling(ANCHOR)), at("2030-09-01T07:29:00.000Z"), |_| {
        Box::pin(std::future::ready(Ok(0)))
    });
    for (i, (_, reset)) in accounts.iter().enumerate() {
        if let Some(reset) = reset {
            set_session_reset(&b.am, i as i64, at(reset));
        }
    }
    b.warmer.start().unwrap();
    b.clock.set(at(SLOT));
    b.fire(0).await;
    b
}

const NEAR: Option<&str> = Some("2030-09-01T07:31:00.001Z");

// js: warmer.test.js:380
// js: warmer.test.js:461
#[tokio::test(flavor = "local")]
async fn a_near_reset_is_waited_for_and_a_far_one_is_not() {
    let b = after_slot(&[("near", NEAR), ("idle", None)]).await;
    assert_eq!(b.sent(), ["idle"]);
    assert_eq!(b.delays()[1], 70_000.0);
    b.clock.set(at(DUE));
    b.fire(1).await;
    assert_eq!(b.sent(), ["idle", "near"]);
    assert_eq!(b.warmer.get_status()["nextWarmupAt"], ANCHOR);
    assert!(b.lines.borrow().contains(
        &"[TeamRouter] Keep-warm delaying \"near\" until 2030-09-01T07:31:10.001Z (5h reset within 2m)".to_string()
    ));

    let b = after_slot(&[("outside", Some("2030-09-01T07:32:00.002Z"))]).await;
    assert!(b.sent().is_empty());
    assert_eq!(b.delays()[1..], [5.0 * HOUR - 1.0]);
}

// js: warmer.test.js:426
#[tokio::test(flavor = "local")]
async fn a_cooldown_is_asked_about_when_the_warm_up_is_due() {
    let _quiet = capture();
    for ended in [true, false] {
        let b = bench_with(named(&["near", "idle"]), Some(rolling(ANCHOR)), at("2030-09-01T07:29:00.000Z"), |_| {
            Box::pin(std::future::ready(Ok(0)))
        });
        set_session_reset(&b.am, 0, at("2030-09-01T07:31:00.001Z"));
        b.warmer.start().unwrap();
        b.clock.set(at(SLOT));
        deny(&b.am, 600.0);
        b.fire(0).await;
        assert_eq!(b.delays()[1], 70_000.0);
        b.clock.set(at(DUE));
        if ended {
            end_denial(&b.am);
        }
        b.fire(1).await;
        assert_eq!(b.sent().contains(&"near".into()), ended);
    }
}

// js: warmer.test.js:492
// js: warmer.test.js:526
// js: warmer.test.js:817
#[tokio::test(flavor = "local")]
async fn a_delayed_warm_up_that_is_no_longer_wanted_is_not_sent() {
    // Normal use started a new window; the timer went off hours late; keep-warm was stopped.
    for case in 0..3 {
        let b = after_slot(&[("near", NEAR)]).await;
        b.clock.set(at(DUE));
        match case {
            0 => set_session_reset(&b.am, 0, at(DUE) + 5.0 * HOUR),
            1 => b.clock.set(at("2030-09-01T13:31:10.001Z")),
            _ => b.warmer.stop(),
        }
        b.fire(1).await;
        assert!(b.sent().is_empty(), "{case}");
    }
}

/// How the scene below is held up.
#[derive(Clone, Copy, PartialEq)]
enum Hold {
    None,
    /// The token refresh waits for the gate.
    Refresh,
    /// The first run does.
    FirstSpawn,
    /// Every run fails.
    FailSpawn,
}

/// Every account delayed to 07:31:10.001, with the clock there.
struct Delayed {
    b: Bench,
    gate: Gate,
}

async fn delayed(names: &[&str], hold: Hold) -> Delayed {
    let gate = Gate::new();
    let held = gate.clone();
    let refresh: RefreshFn = Rc::new(move |_, _| {
        let held = held.clone();
        Box::pin(async move {
            held.opened().await;
            let tokens = Tokens {
                access_token: Some("t-2".into()),
                refresh_token: Some("r-2".into()),
                expires_at: Some(now_ms() + HOUR),
                refresh_token_expires_at: None,
            };
            Ok(tokens)
        })
    });
    let due = if hold == Hold::Refresh { json!({"expiresAt": now_ms() - 1000.0}) } else { json!({}) };
    let entries: Vec<Value> = names.iter().map(|name| oauth(name, due.clone())).collect();
    let options = ManagerOptions { refresh_fn: Some(refresh), ..ManagerOptions::default() };
    let am = AccountManager::new(&entries, json!(0.98), options);
    let held = gate.clone();
    let b = bench_with(am, Some(rolling(ANCHOR)), at("2030-09-01T07:29:00.000Z"), move |nth| {
        let gate = (hold == Hold::FirstSpawn && nth == 1).then(|| held.clone());
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.opened().await;
            }
            if hold == Hold::FailSpawn { Err(Error::new("spawn claude ENOENT")) } else { Ok(0) }
        })
    });
    for i in 0..names.len() {
        set_session_reset(&b.am, i as i64, at("2030-09-01T07:31:00.001Z"));
    }
    b.warmer.start().unwrap();
    b.clock.set(at(SLOT));
    b.fire(0).await;
    assert_eq!(b.delays()[1..=names.len()], vec![70_000.0; names.len()]);
    b.clock.set(at(DUE));
    Delayed { b, gate }
}

impl Delayed {
    /// The first delayed warm-up goes off, with what `act` does while it is held, and ends.
    async fn held(&self, act: impl FnOnce(&Bench)) {
        let run = self.b.fire(1);
        assert!(run.result().is_none());
        act(&self.b);
        self.gate.open();
        run.await;
    }

    fn dropped(&self) -> Vec<String> {
        self.b.lines.borrow().iter().filter(|line| line.contains("Keep-warm dropped")).cloned().collect()
    }
}

/// Something that happens to the bench, and what the log then says.
type Ending<'a> = (&'a dyn Fn(&Bench), &'a str);

fn drop_line(name: &str, why: &str) -> String {
    format!("[TeamRouter] Keep-warm dropped the delayed warm-up of \"{name}\" ({why})")
}

fn new_window(b: &Bench, index: i64) {
    set_session_reset(&b.am, index, b.clock.get() + 5.0 * HOUR);
}

// js: warmer.test.js:559
// js: warmer.test.js:598
// js: warmer.test.js:637
#[tokio::test(flavor = "local")]
async fn what_changes_during_the_token_refresh_counts() {
    let _quiet = capture();
    let w = delayed(&["near"], Hold::Refresh).await;
    w.held(|b| b.clock.set(at(LATE))).await;
    assert!(w.b.sent().is_empty());
    let w = delayed(&["near"], Hold::Refresh).await;
    w.held(|b| new_window(b, 0)).await;
    assert!(w.b.sent().is_empty());
    let w = delayed(&["near"], Hold::Refresh).await;
    w.held(|b| b.warmer.reschedule_schedule(None).unwrap()).await;
    assert!(w.b.sent().is_empty());
    assert_eq!(w.b.warmer.get_status()["mode"], "off");
}

// js: warmer.test.js:677
#[tokio::test(flavor = "local")]
async fn a_new_configuration_ends_a_run_that_has_started() {
    let w = delayed(&["near"], Hold::FirstSpawn).await;
    w.held(|b| {
        assert!(!b.calls.borrow()[0].signal.aborted());
        b.warmer.reschedule_schedule(None).unwrap();
        assert!(b.calls.borrow()[0].signal.aborted());
    })
    .await;
}

// js: warmer.test.js:720
// js: warmer.test.js:771
#[tokio::test(flavor = "local")]
async fn warm_ups_of_one_moment_go_out_one_after_another() {
    for used_meanwhile in [false, true] {
        let w = delayed(&["first", "second"], Hold::FirstSpawn).await;
        let runs = [w.b.fire(1), w.b.fire(2)];
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // The second waits for the first one's child.
        assert_eq!(w.b.sent(), ["first"]);
        if used_meanwhile {
            new_window(&w.b, 1);
        }
        w.gate.open();
        for run in runs {
            run.await;
        }
        assert_eq!(w.b.sent().len(), if used_meanwhile { 1 } else { 2 });
    }
}

// js: warmer.test.js:1011
#[tokio::test(flavor = "local")]
async fn every_way_a_delayed_warm_up_ends_unsent_is_said() {
    let _quiet = capture();
    let late = format!("not sent by {LATE}");
    let window = "5h window already running";
    // Something that has happened by the time it is due.
    let before: [Ending; 8] = [
        (&|b| new_window(b, 0), window),
        (
            &|b| {
                deny(&b.am, 600.0);
            },
            "entitlement cooldown",
        ),
        (&|b| b.am.account(0).unwrap().update(|a| a.disabled = true), "no longer eligible"),
        // Removed in this process, which reloads nothing: its pin could name another account.
        (&|b| b.am.remove_account(0), "account removed"),
        (&|b| b.clock.set(at(LATE)), &late),
        // The old timer goes off all the same, and says nothing more.
        (&|b| b.warmer.reschedule_schedule(Some(rolling(ANCHOR))).unwrap(), RECONFIGURED),
        (&|b| b.warmer.stop(), STOPPED),
        (&|b| b.warmer.reschedule(0.0), RECONFIGURED),
    ];
    for (act, why) in before {
        let w = delayed(&["near"], Hold::None).await;
        act(&w.b);
        w.b.fire(1).await;
        assert_eq!((w.dropped(), w.b.sent().len()), (vec![drop_line("near", why)], 0), "{why}");
    }

    // Something that happens during its token refresh. When two things hold, the run stops on the first of its checks.
    let during: [Ending; 5] = [
        (&|b| b.clock.set(at(LATE)), &late),
        (&|b| new_window(b, 0), window),
        (
            &|b| {
                b.clock.set(at(LATE));
                new_window(b, 0);
            },
            &late,
        ),
        (&|b| b.warmer.reschedule_schedule(None).unwrap(), RECONFIGURED),
        (&|b| b.warmer.stop(), STOPPED),
    ];
    for (act, why) in during {
        let w = delayed(&["near"], Hold::Refresh).await;
        w.held(act).await;
        assert_eq!((w.dropped(), w.b.sent().len()), (vec![drop_line("near", why)], 0), "{why}");
    }

    // Something that happens while it waits behind another.
    let behind: [Ending; 2] = [(&|b| b.clock.set(at(LATE)), &late), (&|b| new_window(b, 1), window)];
    for (act, why) in behind {
        let w = delayed(&["first", "second"], Hold::FirstSpawn).await;
        let runs = [w.b.fire(1), w.b.fire(2)];
        act(&w.b);
        w.gate.open();
        for run in runs {
            run.await;
        }
        assert_eq!((w.dropped(), w.b.sent()), (vec![drop_line("second", why)], vec!["first".into()]), "{why}");
    }

    // What stood it down is over by the time the reason is read: the window resets right after the check of it.
    let w = delayed(&["near"], Hold::Refresh).await;
    let run = w.b.fire(1);
    let resets_at = at(DUE) + 1.0;
    set_session_reset(&w.b.am, 0, resets_at);
    let account = w.b.am.account(0).unwrap();
    assert_eq!(w.b.warmer.warm_skip_reason(&account), Some(window));
    w.b.reset_after_reads(2, resets_at);
    w.gate.open();
    run.await;
    assert_eq!((w.dropped(), w.b.sent().len()), (vec![drop_line("near", "no longer a warm target")], 0));
}

// js: warmer.test.js:1020
#[tokio::test(flavor = "local")]
async fn stopping_says_it_of_each_delayed_warm_up() {
    let w = delayed(&["first", "second"], Hold::None).await;
    w.b.warmer.stop();
    assert_eq!(w.dropped(), [drop_line("first", STOPPED), drop_line("second", STOPPED)]);
    assert!(w.b.sent().is_empty());
}

// js: warmer.test.js:1029
// js: warmer.test.js:1036
// js: warmer.test.js:1048
#[tokio::test(flavor = "local")]
async fn a_warm_up_that_is_sent_or_recorded_drops_nothing() {
    let _quiet = capture();
    let w = delayed(&["near"], Hold::None).await;
    w.b.fire(1).await;
    assert_eq!((w.b.sent(), w.dropped().len()), (vec!["near".into()], 0));

    // A rejected token refresh.
    let w = delayed(&["near"], Hold::Refresh).await;
    w.held(|b| set_status(&b.am, 0, AccountStatus::Error)).await;
    assert_eq!((w.b.sent().len(), w.dropped().len()), (0, 0));
    assert_eq!(row(&w.b.warmer, 0)["status"], "error");

    let w = delayed(&["near"], Hold::FailSpawn).await;
    w.b.fire(1).await;
    assert_eq!((w.b.sent().len(), w.dropped().len()), (1, 0));
    assert_eq!(row(&w.b.warmer, 0)["status"], "error");
}

// js: warmer.test.js:1112
// js: warmer.test.js:1159
#[tokio::test(flavor = "local")]
async fn a_reload_drops_delayed_warm_ups_only_with_a_new_schedule() {
    let w = delayed(&["first", "second"], Hold::None).await;
    w.b.warmer.reload_schedule(rolling(ANCHOR)).unwrap();
    w.b.fire(1).await;
    w.b.fire(2).await;
    assert_eq!((w.dropped().len(), w.b.sent()), (0, vec!["first".into(), "second".into()]));

    let w = delayed(&["first", "second"], Hold::None).await;
    w.b.warmer.reload_schedule(rolling("2030-09-02T12:30:00.000Z")).unwrap();
    assert_eq!(w.dropped(), [drop_line("first", RECONFIGURED), drop_line("second", RECONFIGURED)]);
}

// js: warmer.test.js:1189
#[tokio::test(flavor = "local")]
async fn a_renumbered_account_keeps_its_delayed_warm_up() {
    let _quiet = capture();
    let w = delayed(&["first", "second"], Hold::None).await;
    w.b.am.remove_account(0);
    w.b.fire(1).await;
    w.b.fire(2).await;
    assert_eq!((w.b.sent(), w.dropped()), (vec!["second".into()], vec![drop_line("first", "account removed")]));
}
