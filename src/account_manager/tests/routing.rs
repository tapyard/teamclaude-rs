//! Property tests of routing: seeded histories of a pool, played under many configurations, and after every request what
//! the documentation promises is checked against a simple model (`test/routing-config-model.test.js` with
//! `test-helpers/routing-*.js`, and `test/affinity-restart-model.test.js`).
//!
//! `ROUTING_MODEL_SEEDS`, `ROUTING_MODEL_SEED` and `ROUTING_MODEL_ROW` of the sample are read here too, past the overlay of
//! `env`: more seeds, one seed, the rows whose name holds a text.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use super::*;
use crate::adaptive_distribution::validate_adaptive_config;
use crate::clock::freeze;
use crate::console;
use crate::js::{self, date};

mod history;
mod invariants;
mod matrix;
mod model;
mod play;
mod restart;
mod rollover;
mod transitions;

use history::*;
use invariants::{Judge, View, catalog};
use matrix::*;
use model::*;
use play::*;

const DEFAULT_SEEDS: u32 = 16;

fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn seeds() -> Vec<u32> {
    if let Some(seed) = setting("ROUTING_MODEL_SEED") {
        return vec![seed.parse().unwrap()];
    }
    let count = setting("ROUTING_MODEL_SEEDS").and_then(|n| n.parse().ok()).unwrap_or(DEFAULT_SEEDS);
    (1..=count).collect()
}

/// Whether the run is narrowed, so that totals over all of it say nothing.
fn filtered() -> bool {
    setting("ROUTING_MODEL_SEED").is_some() || setting("ROUTING_MODEL_ROW").is_some()
}

fn played_rows() -> Vec<Row> {
    let only = setting("ROUTING_MODEL_ROW").unwrap_or_default();
    rows().into_iter().filter(|r| r.name.contains(&only)).collect()
}

/// What a set of runs came to.
#[derive(Clone, Debug, Default)]
struct Tally {
    applied: HashMap<&'static str, usize>,
    runs: usize,
    applied_runs: HashMap<&'static str, usize>,
    /// Known gaps met, with the first.
    gaps: HashMap<&'static str, (usize, String)>,
    taken: HashSet<String>,
    broken: Option<String>,
}

impl Tally {
    fn applied(&self, id: &str) -> usize {
        self.applied.get(id).copied().unwrap_or(0)
    }

    fn gap(&self, id: &str) -> usize {
        self.gaps.get(id).map_or(0, |(count, _)| *count)
    }

    fn add(&mut self, other: &Self) {
        for (id, n) in &other.applied {
            *self.applied.entry(id).or_default() += n;
        }
        for (id, (n, first)) in &other.gaps {
            self.gaps.entry(id).or_insert_with(|| (0, first.clone())).0 += n;
        }
        self.taken.extend(other.taken.iter().cloned());
        self.broken = self.broken.take().or(other.broken.clone());
    }
}

/// Play a history with every invariant of the row checked, or with `only` one of them.
fn run_checked(
    row: &Row,
    history: &History,
    restarts: &[usize],
    tally: &mut Tally,
    only: Option<&str>,
) -> Result<Vec<Decision>, Broken> {
    let invariants: Vec<_> =
        catalog().into_iter().filter(|i| (i.holds)(row) && only.is_none_or(|only| i.id == only)).collect();
    let mut judge = Judge::default();
    let mut marks = rollover::Marks::default();
    let mut marked = Vec::new();
    let mut hit: HashSet<&'static str> = HashSet::new();
    let mut check = |world: &World, event: &Event<'_>| {
        let view = match event {
            Event::Request(ctx) => Some(View::new(ctx, world, row)),
            _ => None,
        };
        let mut held = Held::new();
        for invariant in &invariants {
            let id = invariant.id;
            match judge.check(id, world, event, row, view.as_ref()) {
                None => {}
                Some(Ok(())) => {
                    *tally.applied.entry(id).or_default() += 1;
                    hit.insert(id);
                    held.insert(id);
                }
                Some(Err(why)) if invariant.gap => {
                    tally.gaps.entry(id).or_insert_with(|| (0, format!("{why}\n{}", row.name))).0 += 1;
                }
                Some(Err(why)) => {
                    let request = match event {
                        Event::Request(ctx) | Event::Hop(ctx, _) => format!(
                            "step {}: {:?} {:?} of {:?}, pins {:?} -> {:?}",
                            ctx.i,
                            ctx.op,
                            ctx.model,
                            ctx.c,
                            ctx.conv.as_ref().map(|conv| &conv.pins),
                            ctx.d
                        ),
                        _ => String::new(),
                    };
                    return Err(Broken { id, why: format!("{why}\n{request}\naccounts: {:?}", world.fed.values()) });
                }
            }
        }
        marked.extend(marks.take(event, view.as_ref(), &held, row));
        Ok(held)
    };
    let mut taken = HashSet::new();
    let played = play(row, history, restarts, &mut check, &mut taken);
    tally.taken.extend(taken);
    tally.taken.extend(marked);
    tally.runs += 1;
    for id in hit {
        *tally.applied_runs.entry(id).or_default() += 1;
    }
    played
}

/// The decisions alone.
fn decisions(row: &Row, history: &History, restarts: &[usize]) -> Vec<Decision> {
    in_runtime(|| play(row, history, restarts, &mut |_, _| Ok(Held::new()), &mut HashSet::new()).unwrap())
}

/// `admit` makes a timer when it has to wait.
fn in_runtime<T>(f: impl FnOnce() -> T) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let _inside = runtime.enter();
    f()
}

/// Shorten a history for as long as it still breaks the invariant.
fn shrink(row: &Row, history: &History, restarts: &[usize], id: &str) -> History {
    let mut small = history.clone();
    for i in restarts {
        small.steps[*i].restart = true;
    }
    let breaks = |steps: &[Step]| {
        let history = History { steps: steps.to_vec(), ..history.clone() };
        run_checked(row, &history, &[], &mut Tally::default(), Some(id)).is_err()
    };
    let mut size = small.steps.len().div_ceil(2);
    let mut budget = 300;
    while size > 0 && budget > 0 {
        let mut at = 0;
        while at < small.steps.len() && budget > 0 {
            budget -= 1;
            let mut steps = small.steps.clone();
            steps.drain(at..(at + size).min(small.steps.len()));
            if !steps.is_empty() && breaks(&steps) {
                small.steps = steps;
            } else {
                at += size;
            }
        }
        size = if size == 1 { 0 } else { size.div_ceil(2) };
    }
    small
}

fn explain(broken: &Broken, row: &Row, history: &History, restarts: &[usize]) -> String {
    let small = shrink(row, history, restarts, broken.id);
    format!(
        "{} broken: {}\nrow: {}\nseed {} {}, restarts {restarts:?}\nshrunk to {} steps: {:?}\naccounts: {:?}",
        broken.id,
        broken.why,
        row.name,
        history.seed,
        history.name,
        small.steps.len(),
        small.steps,
        small.accounts
    )
}

/// Play one history that a test wrote, every invariant checked.
#[track_caller]
fn scenario(row: &Row, history: &History) -> (Vec<Decision>, Tally) {
    let mut tally = Tally::default();
    let played = in_runtime(|| run_checked(row, history, &[], &mut tally, None));
    (played.unwrap_or_else(|broken| panic!("{}", in_runtime(|| explain(&broken, row, history, &[])))), tally)
}

fn restart_points(history: &History) -> Vec<usize> {
    let rand = &mut Rand::new(history.seed ^ 0x5bd1_e995);
    let points = if seeds().len() > 32 { 5 } else { 2 };
    let steps = history.events.unwrap_or(history.steps.len());
    let mut at: Vec<usize> = (0..points).map(|_| rand.below(steps - 2)).collect();
    at.sort_unstable();
    at
}

/// Every seed under one row, once without a restart and once with some.
fn play_seeds(row: &Row) -> Tally {
    let mut tally = Tally::default();
    for seed in seeds() {
        let history = generate(seed);
        for restarts in [Vec::new(), restart_points(&history)] {
            if let Err(broken) = run_checked(row, &history, &restarts, &mut tally, None) {
                tally.broken = Some(explain(&broken, row, &history, &restarts));
                return tally;
            }
        }
    }
    tally
}

/// Work on every row, on as many threads as there are cores: each has a clock and a console of its own.
fn over_rows<T: Send>(rows: &[Row], work: impl Fn(&Row) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(rows.len().max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut done: Vec<(usize, T)> = std::thread::scope(|scope| {
        let worker = || {
            in_runtime(|| {
                let mut mine = Vec::new();
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(row) = rows.get(i) else { return mine };
                    mine.push((i, work(row)));
                }
            })
        };
        let running: Vec<_> = (0..threads).map(|_| scope.spawn(worker)).collect();
        running.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, result)| result).collect()
}

/// The matrix is played once for all the tests that read its totals.
fn played() -> &'static [(Row, Tally)] {
    static PLAYED: OnceLock<Vec<(Row, Tally)>> = OnceLock::new();
    PLAYED.get_or_init(|| {
        let rows = played_rows();
        let tallies = over_rows(&rows, play_seeds);
        rows.into_iter().zip(tallies).collect()
    })
}

/// The histories of `transitions.rs`, under every row.
fn paths_played() -> &'static Tally {
    static PLAYED: OnceLock<Tally> = OnceLock::new();
    PLAYED.get_or_init(|| {
        let mut rows = played_rows();
        rows.push(to_row(cell(&[("advisorEligibility", "default")]), Some("defaults")));
        let paths = transitions::transition_paths(start());
        let tallies = over_rows(&rows, |row| {
            let mut tally = Tally::default();
            for history in &paths {
                if let Err(broken) = run_checked(row, history, &[], &mut tally, None) {
                    tally.broken = Some(explain(&broken, row, history, &[]));
                    return tally;
                }
            }
            tally
        });
        let mut sum = Tally::default();
        tallies.iter().for_each(|tally| sum.add(tally));
        sum
    })
}

fn total(with_paths: bool) -> Tally {
    let mut sum = Tally::default();
    played().iter().for_each(|(_, tally)| sum.add(tally));
    if with_paths {
        sum.add(paths_played());
    }
    assert!(sum.broken.is_none(), "the totals are partial: {}", sum.broken.unwrap());
    sum
}

fn tables() -> Value {
    js::parse(&crate::support::renamed(include_str!("../../../tests/fixtures/routing-tables.json"))).unwrap()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn start() -> f64 {
    date::utc(2030, 3, 10, 12, 0, 0, 0)
}

// ── The matrix ───────────────────────────────────────────────

// js: routing-config-model.test.js:242
#[test]
fn every_row_keeps_the_promises_of_the_documentation() {
    for (row, tally) in played() {
        assert!(tally.broken.is_none(), "{}: {}", row.name, tally.broken.clone().unwrap());
    }
}

/// Two settings meet at every two of their values, so a rule that breaks under a pair is met.
#[test]
fn the_rows_are_the_samples() {
    let rows = rows();
    assert_eq!(rows.len(), 43, "{:?}", rows.iter().map(|r| &r.name).collect::<Vec<_>>());
    assert!(rows[0].name.starts_with("[defaults] dist=off") && rows[4].name.starts_with("[expiry-preempt]"));
    let distinct: HashSet<&String> = rows.iter().map(|r| &r.name).collect();
    assert_eq!(distinct.len(), rows.len());
}

// js: routing-config-model.test.js:249
#[test]
fn the_same_seed_decides_the_same_twice() {
    for row in rows() {
        let history = generate(1);
        let restarts = &restart_points(&history)[..1];
        assert_eq!(decisions(&row, &history, restarts), decisions(&row, &history, restarts), "{}", row.name);
    }
}

/// The rows changed by `partner` decide as those that are not, as far as `judge` asks.
fn compare_rows(partner: impl Fn(&Row) -> Option<Row>, judge: impl Fn(&Decision, &Decision) -> Option<String> + Sync) {
    let pairs: Vec<(Row, Row)> = played_rows().into_iter().filter_map(|r| Some((r.clone(), partner(&r)?))).collect();
    assert!(!pairs.is_empty() || filtered(), "no row has a partner");
    let rows: Vec<Row> = pairs.iter().map(|(row, _)| row.clone()).collect();
    over_rows(&rows, |row| {
        let (_, other) = pairs.iter().find(|(r, _)| r.name == row.name).unwrap();
        for seed in seeds() {
            let history = generate(seed);
            let restarts = &restart_points(&history)[..1];
            let (a, b) = (decisions(row, &history, restarts), decisions(other, &history, restarts));
            let why = a.iter().zip(&b).find(|(x, y)| x != y).and_then(|(x, y)| judge(x, y));
            assert!(why.is_none(), "{}, seed {seed}: {}", row.name, why.unwrap());
        }
    });
}

fn alike(a: &Decision, b: &Decision) -> Option<String> {
    Some(format!("{a:?} vs {b:?}"))
}

// js: routing-config-model.test.js:268
#[test]
fn what_is_written_but_off_changes_nothing() {
    let off = json!({"enabled": false, "tolerance": 3, "preempt": false, "reclaimHours": 24});
    compare_rows(|r| r.expiry.is_null().then(|| Row { expiry: off.clone(), ..r.clone() }), alike);
    let unset = |r: &Row| {
        let on = r.expiry["enabled"] == true && r.expiry["reclaimHours"] == 0;
        on.then(|| {
            let mut row = r.clone();
            row.expiry.as_object_mut().unwrap().shift_remove("reclaimHours");
            row
        })
    };
    compare_rows(unset, alike);
    // Pressure scoring decides where a conversation goes, never whether it moves.
    let pressure = |r: &Row| (r.dist == "adaptive").then(|| Row { dist: "adaptive-pressure", ..r.clone() });
    compare_rows(pressure, |x, y| {
        let placed = x.pin.is_none() || (x.d != x.pin && y.d != y.pin);
        let hops = matches!(x.op, Op::Throttle | Op::Fault) && x.d == y.d && x.to.is_some() && y.to.is_some();
        if (x.op != Op::Untagged && placed) || hops { None } else { alike(x, y) }
    });
}

// ── Written histories ────────────────────────────────────────

fn after(minutes: f64, step: Step) -> Step {
    Step { at: start() + minutes * MIN, ..step }
}

fn written(accounts: Vec<Acct>, steps: Vec<Step>) -> History {
    History { start: start(), accounts, steps, ..History::default() }
}

/// An account 0.2 into a week that ends in so many hours.
fn acct(id: Id, hours: f64) -> Acct {
    history::acct(id, start(), hours * H)
}

/// The same with a week of its own for Fable.
fn with_fable(id: Id, hours: f64) -> Acct {
    Acct { f: Some(0.1), fr: Some(start() + 150.0 * H), ..acct(id, hours) }
}

fn opus(c: &'static str) -> Step {
    request(c, Model::Opus)
}

fn fable(c: &'static str) -> Step {
    request(c, Model::Fable)
}

fn advised(step: Step) -> Step {
    Step { advisor: true, ..step }
}

fn went(played: &[Decision]) -> String {
    played.iter().map(|d| d.d.unwrap_or('-')).collect()
}

// js: routing-config-model.test.js:326
#[test]
fn a_session_reset_moves_traffic_to_the_account_that_reset() {
    let mut accounts = vec![acct('a', 50.0), acct('b', 100.0), acct('c', 20.0)];
    accounts[0].r5h = start() + 30.0 * MIN;
    let steps = vec![
        after(1.0, fault('c', "disable")),
        after(2.0, opus("c0")),
        after(3.0, five('a', 0.99)),
        after(4.0, opus("c0")),
        after(5.0, opus("c0")),
        after(6.0, fault('c', "disable")),
        after(31.0, opus("c0")),
    ];
    let (played, tally) = scenario(&to_row(cell(&[]), None), &written(accounts, steps));
    assert_eq!((went(&played).as_str(), tally.applied("O13b")), ("abba", 1));
}

// js: routing-config-model.test.js:367
#[test]
fn a_roll_after_a_restart_is_read_on_the_account_the_start_picked() {
    let capped = Acct { max_usage: json!({"unified7dFable": 0.5}), f: Some(0.6), u7d: 0.3, ..with_fable('a', 100.0) };
    let steps = vec![
        Step { restart: true, ..after(1.0, opus("c0")) },
        after(2.0, roll('d', false)),
        after(3.0, advised(opus("c1"))),
        after(4.0, opus("c2")),
    ];
    let row = to_row(cell_on(&[("advisorEligibility", "strict")], "1", "true", "0"), None);
    let history = written(vec![capped, Acct { u7d: 0.3, ..with_fable('d', 20.0) }], steps);
    let mut tally = Tally::default();
    let played = in_runtime(|| run_checked(&row, &history, &[], &mut tally, Some("O2"))).unwrap();
    assert_eq!(went(&played), "dda");
}

// js: routing-config-model.test.js:401
#[test]
fn a_removal_keeps_the_roll_held_for_another_pin() {
    let accounts = vec![acct('a', 30.0), acct('b', 40.0), acct('c', 45.0), Acct { u7d: 0.9, ..acct('x', 160.0) }];
    let refused = Step { op: Op::Fault, kind: Some("billing"), ..opus("c0") };
    let removal = Step { op: Op::Remove, id: Some('x'), model: Some(Model::Opus), ..Step::default() };
    let steps = vec![
        after(1.0, opus("c0")),
        after(2.0, fable("c0")),
        after(3.0, fault('b', "disable")),
        after(4.0, fault('c', "disable")),
        after(5.0, roll('a', false)),
        after(6.0, refused),
        after(7.0, removal),
        after(8.0, fault('b', "disable")),
        after(20.0, opus("c0")),
    ];
    let row = to_row(profiles()[4].1, Some("expiry-preempt"));
    let (played, _) = scenario(&row, &written(accounts, steps));
    assert_eq!((went(&played[..3]).as_str(), played[2].to), ("aaa", Some('x')));
    assert_ne!(played[3].d, Some('a'), "its roll is not settled");
}

// js: routing-config-model.test.js:447
#[test]
fn a_serve_in_one_bucket_keeps_the_roll_held_in_the_other() {
    let accounts = vec![acct('a', 30.0), acct('x', 40.0), Acct { u7d: 0.99, ..acct('z', 160.0) }];
    let steps = vec![
        after(1.0, fault('x', "disable")),
        after(2.0, opus("c0")),
        after(3.0, fable("c0")),
        after(4.0, roll('a', false)),
        after(5.0, fault('x', "disable")),
        after(6.0, opus("c0")),
        after(7.0, opus("c0")),
        after(8.0, fable("c0")),
        after(9.0, usage('x', 0.99, None)),
        after(10.0, opus("c0")),
        after(11.0, usage('x', 0.2, None)),
        after(12.0, opus("c0")),
    ];
    let row = to_row(cell_on(&[("dist", "adaptive-pressure")], "1.5", "true", "0"), None);
    let mut history = written(accounts, steps);
    let (played, all) = scenario(&row, &history);
    assert_eq!(went(&played[..6]), "aaxxxa");
    history.steps.pop();
    let (_, head) = scenario(&row, &history);
    assert_eq!(all.applied("O15") - head.applied("O15"), 1, "the last request is judged");
}

// js: routing-config-model.test.js:494
#[test]
fn the_load_rank_counts_a_request_inside_its_window_only() {
    for (late, to) in [(-1.0, "axa"), (1.0, "axx")] {
        let mut steps = vec![
            after(1.0, fault('x', "disable")),
            after(2.0, opus("c0")),
            after(3.0, fault('x', "disable")),
            after(3.0, fault('a', "disable")),
            after(4.0, opus("c1")),
            after(5.0, fault('a', "disable")),
            after(5.0, roll('a', false)),
            after(4.0, opus("c0")),
        ];
        steps[7].at += LOAD_WINDOW + late;
        let row = to_row(cell_on(&[("dist", "load")], "1.5", "true", "0"), None);
        let (played, _) = scenario(&row, &written(vec![acct('a', 30.0), acct('x', 190.0)], steps));
        assert_eq!(went(&played), to, "{late}");
    }
}

// js: routing-config-model.test.js:536
#[test]
fn a_request_diverted_for_its_model_ramps_its_destination() {
    let table = |ids: &[&str]| {
        let accounts = Some(ids.iter().map(ToString::to_string).collect());
        vec![RouteDef { name: "fable", globs: vec!["*fable*"], accounts }]
    };
    let none = [Vec::new(), Vec::new()];
    for (cell, asked, tables, judged) in [
        (cell(&[]), fable("c1"), none.clone(), 1),
        (cell(&[("advisorEligibility", "strict")]), advised(opus("c1")), none, 1),
        (cell(&[("routes", "layered")]), fable("c1"), [table(&["a", "b"]), table(&["b"])], 0),
    ] {
        let reload = !tables[0].is_empty();
        let steps = vec![
            after(1.0, opus("c0")),
            after(2.0, asked.clone()),
            Step { reload, ..after(3.0, usage('a', 0.2, Some(0.99))) },
            after(4.0, asked),
            after(5.0, opus("c0")),
        ];
        let history = History { tables, ..written(vec![with_fable('a', 50.0), with_fable('b', 100.0)], steps) };
        let row = to_row(cell, None);
        let (played, tally) = scenario(&row, &history);
        assert_eq!((went(&played).as_str(), tally.applied("O27")), ("aaba", judged), "{}", row.name);
    }
}

// js: routing-config-model.test.js:581
#[test]
fn a_request_diverted_onto_its_pin_ramps_the_destination() {
    let steps = vec![
        after(1.0, opus("c0")),
        after(2.0, usage('a', 0.2, Some(0.99))),
        after(3.0, fable("c1")),
        after(4.0, usage('a', 0.2, Some(0.1))),
        after(5.0, fable("c2")),
        after(6.0, usage('a', 0.2, Some(0.99))),
        after(7.0, fable("c1")),
        after(8.0, opus("c0")),
    ];
    let history = written(vec![with_fable('a', 50.0), with_fable('b', 100.0)], steps);
    let (played, tally) = scenario(&to_row(cell(&[]), None), &history);
    assert_eq!((went(&played).as_str(), tally.applied("O27")), ("ababa", 1));
}

// js: routing-config-model.test.js:619
#[test]
fn a_request_kept_on_a_cordoned_account_is_no_switch() {
    let steps = vec![
        after(1.0, opus("c")),
        after(2.0, fault('d', "cordon")),
        after(3.0, opus("c2")),
        after(4.0, fable("c3")),
        after(5.0, usage('a', 0.2, Some(0.99))),
        after(6.0, fable("c3")),
        after(7.0, fable("c")),
    ];
    let accounts = [('d', 30.0), ('a', 50.0), ('b', 100.0), ('e', 160.0)];
    let accounts = accounts.map(|(id, hours)| with_fable(id, hours)).to_vec();
    let (played, _) = scenario(&to_row(cell(&[]), None), &written(accounts, steps));
    assert_eq!(went(&played), "daabd");
}

/// One 429 of a request that declares an advisor.
fn hop_under(mode: &'static str, accounts: Vec<Acct>, route: Option<Vec<Id>>) -> (Vec<Decision>, Tally) {
    let step = Step { op: Op::Throttle, ..advised(after(1.0, opus("c1"))) };
    let history = History { fable_route: route, ..written(accounts, vec![step]) };
    scenario(&to_row(cell(&[("advisorEligibility", mode)]), None), &history)
}

fn hopping(id: Id, priority: f64) -> Acct {
    Acct { priority, fr: Some(start() + 90.0 * H), ..with_fable(id, 100.0) }
}

fn at_advisor_cap(id: Id, priority: f64) -> Acct {
    Acct { max_usage: json!({"unified7dFable": 0.5}), f: Some(0.6), ..hopping(id, priority) }
}

// js: routing-config-model.test.js:656
#[test]
fn under_prefer_a_hop_keeps_off_the_advisors_cap_unless_nothing_else_is_left() {
    let three = || vec![hopping('a', 0.0), at_advisor_cap('b', 0.0), hopping('c', 10.0)];
    for (accounts, route, to) in [
        (vec![hopping('a', 0.0), at_advisor_cap('b', 0.0)], None, 'b'),
        (three(), None, 'c'),
        (three(), Some(vec!['a']), 'c'),
    ] {
        let (played, tally) = hop_under("prefer", accounts, route);
        assert_eq!((went(&played).as_str(), played[0].to, tally.applied("O17")), ("a", Some(to), 1));
    }
}

// js: routing-config-model.test.js:694
#[test]
fn under_strict_a_hop_never_goes_to_the_advisors_cap() {
    for used in [0.1, 0.99] {
        let accounts = vec![Acct { f: Some(used), ..hopping('a', 0.0) }, at_advisor_cap('b', 0.0)];
        let (played, tally) = hop_under("strict", accounts, None);
        assert_eq!((went(&played).as_str(), played[0].to, tally.applied("O17")), ("a", None, 1), "{used}");
    }
}

// ── The tables of transitions ────────────────────────────────

// js: routing-config-model.test.js:779
// js: routing-config-model.test.js:787
#[test]
fn every_row_of_the_hold_and_removal_tables_is_taken() {
    let tally = paths_played();
    assert!(tally.broken.is_none(), "{}", tally.broken.clone().unwrap());
    if filtered() {
        return;
    }
    let tables = tables();
    let rows = tables["transitions"].as_array().unwrap();
    let taken = |row: &&Value| {
        let shape = row["advisor"].as_bool().map_or("", |advisor| if advisor { "advisor" } else { "plain" });
        tally.taken.iter().any(|key| key.starts_with(text(&row["key"])) && key.ends_with(shape))
    };
    let missed: Vec<&str> = rows.iter().filter(|row| !taken(row)).map(|row| text(&row["id"])).collect();
    assert!(rows.len() > 60 && missed.is_empty(), "no path took {missed:?}");
}

/// Rows that the sample's histories do not take either (its `todo`).
const UNTAKEN: [&str; 31] = [
    "RO-unread",
    "RO-body-fail",
    "RO-retry-same",
    "RO-retry-confirms",
    "RO-inflight",
    "RO-scoped-family",
    "RO-knob-off",
    "RO-knob-on",
    "RO-route-pin",
    "RO-extra-usage",
    "PIN-remove-held",
    "PIN-release",
    "DR-keep",
    "DR-roll-preempt",
    "DR-roll-nopreempt",
    "CU-borrow",
    "RC-sooner",
    "RC-several",
    "RC-third-move",
    "RC-fivehour",
    "PIN-restart-persist",
    "RO-pressure-dest",
    "RO-two-preempts",
    "RO-left-by-handback",
    "RO-stay-on-owed",
    "RO-first-arrival",
    "PIN-restart-idle",
    "RA-window",
    "RO-other-window",
    "RO-handback-once",
    "PIN-idle",
];

// js: routing-config-model.test.js:818
// js: routing-config-model.test.js:825
// js: routing-config-model.test.js:831
#[test]
fn every_rollover_row_but_the_listed_ones_is_taken() {
    if filtered() {
        return;
    }
    let tally = total(false);
    let tables = tables();
    let rows = tables["rollover"].as_array().unwrap();
    let reachable: Vec<&str> = rows.iter().filter(|r| r["reachable"] == true).map(|r| text(&r["id"])).collect();
    let missed: Vec<_> = reachable.iter().filter(|id| !tally.taken.contains(**id) && !UNTAKEN.contains(id)).collect();
    assert!(missed.is_empty(), "no history took {missed:?}");
    assert!(UNTAKEN.iter().all(|id| reachable.contains(id)));
}

// js: routing-config-model.test.js:840
#[test]
fn every_sentence_a_rule_rests_on_is_still_in_the_documentation() {
    let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let docs: HashMap<&str, String> = [
        ("docs/routing.md", include_str!("../../../docs/routing.md")),
        ("docs/accounts.md", include_str!("../../../docs/accounts.md")),
        ("docs/quota.md", include_str!("../../../docs/quota.md")),
    ]
    .map(|(file, text)| (file, words(text)))
    .into();
    let tables = tables();
    let mut gone = Vec::new();
    for row in ["transitions", "rollover", "invariants"].iter().flat_map(|t| tables[*t].as_array().unwrap()) {
        let quotes = row["quotes"].as_array().into_iter().flatten();
        for quote in quotes.filter(|quote| !docs[text(&row["file"])].contains(&words(text(quote)))) {
            gone.push(format!("{}: {quote}", row["id"]));
        }
        assert!(row.get("inferred").is_some() || !row["quotes"][0].is_null(), "{row}");
    }
    assert!(gone.is_empty(), "{}", gone.join("\n"));
    let ids: Vec<&str> = tables["invariants"].as_array().unwrap().iter().map(|i| text(&i["id"])).collect();
    assert_eq!(catalog().iter().map(|i| i.id).collect::<Vec<_>>(), ids);
}

/// How often each rule judged a request, as the sample's run prints it (`checks applied`), and the gaps it counts: the
/// histories, the rows and the rules are the same in both.
#[test]
fn the_rules_judge_as_often_as_the_samples() {
    if filtered() || seeds().len() != DEFAULT_SEEDS as usize {
        return;
    }
    let expected = "U1=80590 U2=79628 U3=78528 O27=14634 O16=680 O2=11718 O13=571 O17=4226 O13b=44 U6=1044 G4=1276 O5=4131 \
        O1=33339 G1=45445 O14=3593 O18=3436 O7=453 U5=203 O3=17125 O8=9199 O15=565 O26=1131 G6=1131 O28=1292 O29=220 \
        O11=1172 G7=817 O6=3569 O12=2191 O20=10593 O22=1628 O24=3788 O21=9282 O23=168 O19=812 O10=247 O25=29 H1=836 \
        H4=176 H3=748 H2=2112 H5=1056 R2=794 R3=794 R1=1812";
    let sum = total(true);
    let sorted = |all: Vec<(String, usize)>| all.into_iter().collect::<std::collections::BTreeMap<_, _>>();
    let read = |pair: &str| pair.split_once('=').map(|(id, n)| (id.to_string(), n.parse().unwrap())).unwrap();
    let applied = sum.applied.iter().map(|(id, n)| ((*id).to_string(), *n)).collect();
    assert_eq!(sorted(applied), sorted(expected.split_whitespace().map(read).collect()));
    assert_eq!((sum.gap("G6"), sum.gap("G4")), (90, 585));
}

// js: routing-config-model.test.js:888
#[test]
fn every_invariant_applies() {
    if filtered() {
        return;
    }
    let sum = total(true);
    for invariant in catalog().iter().filter(|i| !i.gap) {
        let id = invariant.id;
        assert!(played().iter().any(|(row, _)| (invariant.holds)(row)), "{id} holds in no row");
        assert!(sum.applied(id) > 0, "{id} never applied: {:?}", sum.applied);
        let Some(floor) = invariant.run_floor.filter(|_| seeds().len() >= DEFAULT_SEEDS as usize) else { continue };
        for (row, tally) in played().iter().filter(|(row, _)| (invariant.holds)(row)) {
            let hits = tally.applied_runs.get(id).copied().unwrap_or(0);
            assert!(hits as f64 >= floor * tally.runs as f64, "{id} in {hits} of {} runs: {}", tally.runs, row.name);
        }
    }
}

// ── Gaps between the documentation and the program ───────────

// js: routing-config-model.test.js:913
// js: routing-config-model.test.js:918
#[test]
fn a_conversation_idle_for_an_hour_is_forgotten() {
    let sum = total(true);
    assert_eq!(sum.gap("G1"), 0, "{:?}", sum.gaps.get("G1"));
    let steps = vec![after(1.0, opus("c")), after(2.0, fault('a', "cordon")), after(62.0, opus("c"))];
    let history = written(vec![acct('a', 50.0), acct('b', 100.0)], steps);
    assert_eq!(went(&decisions(&to_row(cell(&[("dist", "even")]), None), &history, &[])), "ab");
}

/// Gaps that the sample marks `todo`. They are ours as well, since the decisions are the same: a change of any of them is a
/// change of routing.
// js: routing-config-model.test.js:947
// js: routing-config-model.test.js:953
// js: routing-config-model.test.js:959
// js: routing-config-model.test.js:967
#[test]
fn the_known_gaps_are_the_samples() {
    let sum = total(true);
    if !filtered() {
        // A roll handed back a second time after another window rolled; a hop that takes the best pick only, and none when
        // that one is paused. By a reclaim no roll is handed back more than once.
        assert!(sum.gap("G6") > 0 && sum.gap("G4") > 0, "{:?}", sum.gaps);
        assert_eq!(sum.gap("G7"), 0, "{:?}", sum.gaps.get("G7"));
    }
    // The probe of an exhausted pool runs in the pass that has dropped the advisor, past the cap of its family.
    let capped = Acct { u7d: 0.985, ..at_advisor_cap('a', 0.0) };
    let history = written(vec![capped, Acct { u7d: 0.995, ..hopping('b', 0.0) }], vec![after(1.0, advised(opus("c")))]);
    let row = to_row(cell(&[("advisorEligibility", "strict")]), None);
    assert_eq!(went(&decisions(&row, &history, &[])), "a");
}
