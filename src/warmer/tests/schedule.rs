//! The schedule: its timers are the test's own, and cancelling them does nothing, so that an outdated one still fires.

use super::*;

pub(super) struct FakeTimer {
    pub delay: f64,
    due: RefCell<Option<Due>>,
}

/// A warmer on a clock and timers of the test's.
pub(super) struct Bench {
    pub am: Rc<AccountManager>,
    pub warmer: Rc<Warmer>,
    pub clock: Rc<Cell<f64>>,
    /// After how many more readings the clock jumps, and to when.
    jump: Rc<Cell<Option<(u32, f64)>>>,
    pub timers: Log<FakeTimer>,
    pub calls: Log<SpawnSpec>,
    pub lines: Log<String>,
}

pub(super) fn at(time: &str) -> f64 {
    date::parse(time)
}

pub(super) fn rolling(anchor: &str) -> Value {
    json!({"mode": "rolling", "resetTime": "15:30", "timezone": "Europe/Moscow", "anchorResetAt": anchor})
}

pub(super) fn daily() -> Value {
    json!({"resetTime": "15:30", "timezone": "Europe/Moscow"})
}

/// `spawn` answers each run by its number, from 1.
pub(super) fn bench_with(
    am: Rc<AccountManager>,
    schedule: Option<Value>,
    now: f64,
    spawn: impl Fn(usize) -> LocalBoxFuture<'static, Result<i32>> + 'static,
) -> Bench {
    let clock = Rc::new(Cell::new(now));
    let (timers, calls, lines): (Log<FakeTimer>, Log<SpawnSpec>, Log<String>) = Default::default();
    let jump: Rc<Cell<Option<(u32, f64)>>> = Rc::default();
    let (time, jumping) = (clock.clone(), jump.clone());
    let now_fn = move || {
        if let Some((reads, to)) = jumping.get() {
            jumping.set(reads.checked_sub(1).map(|left| (left, to)));
            if reads == 0 {
                time.set(to);
            }
        }
        time.get()
    };
    let (armed, seen, said) = (timers.clone(), calls.clone(), lines.clone());
    let spawn_fn: SpawnFn = Rc::new(move |spec| {
        seen.borrow_mut().push(spec);
        let nth = seen.borrow().len();
        spawn(nth)
    });
    let options = WarmerOptions {
        schedule,
        now_fn: Rc::new(now_fn),
        set_timeout: Rc::new(move |delay, due| {
            armed.borrow_mut().push(FakeTimer { delay, due: RefCell::new(Some(due)) });
            Rc::new(|| {})
        }),
        log: Rc::new(move |line| said.borrow_mut().push(line.into())),
        ..options(spawn_fn)
    };
    let warmer = Warmer::new(am.clone(), options);
    Bench { am, warmer, clock, jump, timers, calls, lines }
}

fn bench(am: Rc<AccountManager>, schedule: Value, now: &str) -> Bench {
    let b = bench_with(am, Some(schedule), at(now), |_| Box::pin(std::future::ready(Ok(0))));
    b.warmer.start().unwrap();
    b
}

impl Bench {
    /// Let a timer go off.
    pub fn fire(&self, nth: usize) -> Promise<()> {
        let due = self.timers.borrow()[nth].due.take().expect("a timer goes off once");
        due()
    }

    /// The clock stands at `to` from the reading after the next `reads`.
    pub fn reset_after_reads(&self, reads: u32, to: f64) {
        self.jump.set(Some((reads, to)));
    }

    pub fn delays(&self) -> Vec<f64> {
        self.timers.borrow().iter().map(|t| t.delay).collect()
    }

    pub fn sent(&self) -> Vec<String> {
        sent(&self.calls)
    }

    fn next(&self) -> String {
        self.warmer.get_status()["nextWarmupAt"].as_str().unwrap().to_string()
    }
}

// js: warmer.test.js:292
#[tokio::test(flavor = "local")]
async fn a_daily_schedule_waits_for_its_time() {
    let b = bench(named(&["a"]), daily(), "2026-09-01T06:00:00.000Z");
    assert!(b.sent().is_empty());
    assert_eq!((b.delays(), b.next()), (vec![1.5 * HOUR], "2026-09-01T07:30:00.000Z".into()));
    b.clock.set(at("2026-09-01T07:30:00.001Z"));
    b.fire(0).await;
    assert_eq!(b.sent(), ["a"]);
    assert_eq!((b.delays()[1], b.next()), (24.0 * HOUR - 1.0, "2026-09-02T07:30:00.000Z".into()));
}

// js: warmer.test.js:322
// js: warmer.test.js:1209
#[tokio::test(flavor = "local")]
async fn a_slot_missed_by_a_minute_is_skipped() {
    for (schedule, next) in
        [(daily(), "2026-09-02T07:30:00.000Z"), (rolling("2026-09-01T12:30:00.000Z"), "2026-09-01T12:30:00.000Z")]
    {
        let b = bench(named(&["a"]), schedule, "2026-09-01T06:00:00.000Z");
        b.clock.set(at("2026-09-01T07:31:00.000Z"));
        b.fire(0).await;
        assert_eq!((b.sent().len(), b.delays().len(), b.next().as_str()), (0, 2, next));
    }
}

// js: warmer.test.js:347
#[tokio::test(flavor = "local")]
async fn a_rolling_schedule_goes_on_every_five_hours() {
    let b = bench(named(&["a"]), rolling("2026-09-01T12:30:00.000Z"), "2026-09-01T06:00:00.000Z");
    assert_eq!(b.next(), "2026-09-01T07:30:00.000Z");
    b.clock.set(at("2026-09-01T07:30:00.001Z"));
    b.fire(0).await;
    assert_eq!((b.sent().len(), b.delays()[1]), (1, 5.0 * HOUR - 1.0));
    assert_eq!(b.next(), "2026-09-01T12:30:00.000Z");
    assert_eq!(b.warmer.get_status()["nextTargetResetAt"], "2026-09-01T17:30:00.000Z");
    assert_eq!(b.warmer.get_status()["mode"], "rolling");
}

// js: warmer.test.js:1239
#[tokio::test(flavor = "local")]
async fn a_restart_keeps_the_phase() {
    let schedule = rolling("2026-09-01T12:30:00.000Z");
    let first = bench(named(&["a"]), schedule.clone(), "2026-09-01T06:00:00.000Z");
    first.warmer.stop();
    let again = bench(named(&["a"]), schedule, "2026-09-01T08:00:00.000Z");
    assert_eq!((again.next().as_str(), again.delays()[0]), ("2026-09-01T12:30:00.000Z", 4.5 * HOUR));
}

// js: warmer.test.js:1277
// js: warmer.test.js:1301
#[tokio::test(flavor = "local")]
async fn a_replaced_schedule_neither_warms_nor_rearms() {
    let later = json!({"resetTime": "16:30", "timezone": "Europe/Moscow"});
    let b = bench(named(&["a"]), daily(), "2026-09-01T06:00:00.000Z");
    b.warmer.reschedule_schedule(Some(later.clone())).unwrap();
    b.fire(0).await;
    assert_eq!((b.sent().len(), b.delays().len()), (0, 2));
    assert_eq!(b.warmer.get_status()["resetTime"], "16:30");

    // Replaced while its warm-up runs: only the new schedule owns a timer.
    let gate = Gate::new();
    let held = gate.clone();
    let b = bench_with(named(&["a"]), Some(daily()), at("2026-09-01T06:00:00.000Z"), move |_| {
        let held = held.clone();
        Box::pin(async move {
            held.opened().await;
            Ok(0)
        })
    });
    b.warmer.start().unwrap();
    b.clock.set(at("2026-09-01T07:30:00.001Z"));
    let run = b.fire(0);
    b.warmer.reschedule_schedule(Some(later)).unwrap();
    gate.open();
    run.await;
    assert_eq!((b.sent().len(), b.delays().len()), (1, 2));
    assert_eq!(b.warmer.get_status()["resetTime"], "16:30");
}

#[tokio::test(flavor = "local")]
async fn a_schedule_turned_off_leaves_no_next_run() {
    let b = bench(named(&["a"]), daily(), "2026-09-01T06:00:00.000Z");
    b.warmer.reschedule(0.0);
    let status = b.warmer.get_status();
    assert_eq!(
        (&status["mode"], &status["nextRunAt"], status.get("nextWarmupAt")),
        (&json!("off"), &Value::Null, None)
    );
}

// ── A reload ─────────────────────────────────────────────────

const ANCHOR: &str = "2030-09-01T12:30:00.000Z";

/// The 07:30 slot over two idle accounts, held on its first run until the gate opens.
struct HeldSlot {
    b: Bench,
    gate: Gate,
    slot: Promise<()>,
}

fn held_slot(schedule: Value) -> HeldSlot {
    let gate = Gate::new();
    let held = gate.clone();
    let b = bench_with(named(&["first", "second"]), Some(schedule), at("2030-09-01T07:29:00.000Z"), move |nth| {
        let held = held.clone();
        Box::pin(async move {
            if nth == 1 {
                held.opened().await;
            }
            Ok(0)
        })
    });
    b.warmer.start().unwrap();
    b.clock.set(at("2030-09-01T07:30:00.001Z"));
    let slot = b.fire(0);
    assert_eq!(b.sent(), ["first"]);
    HeldSlot { b, gate, slot }
}

impl HeldSlot {
    fn aborted(&self) -> bool {
        self.b.calls.borrow()[0].signal.aborted()
    }

    /// Let the held run end; everything that was sent.
    async fn finish(self) -> Vec<String> {
        self.gate.open();
        self.slot.await;
        self.b.sent()
    }
}

fn over(mut schedule: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        schedule[key] = value.clone();
    }
    schedule
}

// js: warmer.test.js:1102
#[tokio::test(flavor = "local")]
async fn a_reload_of_the_same_schedule_leaves_the_sweep_alone() {
    for (schedule, reloaded) in
        [(rolling(ANCHOR), rolling(ANCHOR)), (daily(), daily()), (daily(), over(daily(), json!({"mode": null})))]
    {
        let s = held_slot(schedule);
        s.b.warmer.reload_schedule(reloaded).unwrap();
        assert!(!s.aborted());
        assert_eq!(s.finish().await, ["first", "second"]);
    }
}

// js: warmer.test.js:1121
#[tokio::test(flavor = "local")]
async fn a_reload_that_brings_a_schedule_arms_it() {
    let b = bench_with(named(&["a"]), None, at("2030-09-01T07:29:00.000Z"), |_| Box::pin(std::future::ready(Ok(0))));
    b.warmer.start().unwrap();
    b.warmer.reload_schedule(rolling(ANCHOR)).unwrap();
    assert_eq!(b.warmer.get_status()["mode"], "rolling");
    assert_eq!((b.next().as_str(), b.delays().len()), ("2030-09-01T07:30:00.000Z", 1));
}

// js: warmer.test.js:1149
#[tokio::test(flavor = "local")]
async fn a_reload_that_changes_any_field_reschedules() {
    let mut read_as_daily = rolling(ANCHOR);
    read_as_daily.as_object_mut().unwrap().shift_remove("mode");
    for (schedule, changed) in [
        (rolling(ANCHOR), read_as_daily),
        (rolling(ANCHOR), rolling("2030-09-02T12:30:00.000Z")),
        (daily(), over(daily(), json!({"resetTime": "16:30"}))),
        (daily(), over(daily(), json!({"timezone": "Europe/Istanbul"}))),
    ] {
        let s = held_slot(schedule);
        s.b.warmer.reload_schedule(changed.clone()).unwrap();
        assert!(s.aborted(), "{changed}");
        assert_eq!(*s.b.warmer.schedule.borrow(), Some(changed));
        assert_eq!(s.finish().await, ["first"]);
    }
}

// js: warmer.test.js:1200
#[tokio::test(flavor = "local")]
async fn a_reload_with_an_invalid_schedule_changes_nothing() {
    let s = held_slot(rolling(ANCHOR));
    let err = s.b.warmer.reload_schedule(over(rolling(ANCHOR), json!({"timezone": "Moscow"}))).unwrap_err();
    assert!(err.message.contains("invalid IANA timezone"), "{err}");
    assert!(!s.aborted());
    assert_eq!(*s.b.warmer.schedule.borrow(), Some(rolling(ANCHOR)));
    assert_eq!(s.finish().await, ["first", "second"]);
}

// js: warmer.test.js:1167
// js: warmer.test.js:1179
#[tokio::test(flavor = "local")]
async fn an_account_removed_before_its_turn_is_not_warmed_and_a_renumbered_one_is() {
    let _quiet = capture();
    for (removed, warmed) in [(1, vec!["first"]), (0, vec!["first", "second"])] {
        let s = held_slot(rolling(ANCHOR));
        s.b.am.remove_account(removed);
        assert_eq!(s.finish().await, warmed);
    }
}
