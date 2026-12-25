//! Short histories that take every row of the tables of holds and removals (`test-helpers/routing-transitions.js`). The
//! rows themselves are in `tests/fixtures/routing-tables.json`.

use super::*;

type Line = (f64, Step);

fn ask() -> Step {
    Step { op: Op::Request, ..Step::default() }
}

/// A request that the account it reaches refuses.
fn refuse(kind: &'static str) -> Step {
    Step { op: Op::Fault, kind: Some(kind), ..Step::default() }
}

fn advised(step: Step) -> Step {
    Step { advisor: true, ..step }
}

fn of(c: &'static str, step: Step) -> Step {
    Step { c: Some(c), ..step }
}

/// A millisecond before the end of a hold, and a millisecond after it with `last`.
fn around(end: f64, last: Step) -> [Line; 2] {
    [(end - 1.0, ask()), (end + 1.0, last)]
}

fn remove(id: Id) -> Step {
    Step { op: Op::Remove, id: Some(id), ..Step::default() }
}

fn who(op: Op, who: &'static str) -> Step {
    Step { op, who: Some(who), ..Step::default() }
}

fn untagged() -> Step {
    Step { op: Op::Untagged, ..Step::default() }
}

pub(super) fn transition_paths(start: f64) -> Vec<History> {
    const BILL: f64 = 5.0 * MIN;
    const D: [f64; 3] = [5.0 * MIN, 15.0 * MIN, 60.0 * MIN];
    let account =
        |id: Id, hours: f64| Acct { f: Some(0.1), fr: Some(start + 150.0 * H), ..history::acct(id, start, hours * H) };
    let capped = |id, hours, cap: Value| Acct { max_usage: cap, ..account(id, hours) };
    let mut out = Vec::new();
    let mut path = |name: String, accounts: Vec<Acct>, lines: Vec<Line>| {
        let steps = lines.into_iter().enumerate().map(|(k, (at, step))| Step {
            at: start + at,
            c: step.c.or(Some(["c0", "c1", "c2"][k % 3])),
            model: step.model.or(Some(Model::Opus)),
            ..step
        });
        out.push(History { name, start, accounts, steps: steps.collect(), ..History::default() });
    };
    let one = || vec![account('a', 50.0)];
    let two = || vec![account('a', 50.0), account('b', 60.0)];
    let first = |step: Step| (MIN, step);

    path("billing".into(), one(), [vec![first(refuse("billing"))], around(MIN + BILL, ask()).into()].concat());
    path(
        "billing-two".into(),
        two(),
        [
            vec![first(refuse("billing")), (2.0 * MIN, refuse("billing"))],
            around(MIN + BILL, refuse("refused")).into(),
            around(2.0 * MIN + BILL, ask()).into(),
        ]
        .concat(),
    );
    for kind in ["entitled", "refused"] {
        path(format!("failover-meets-{kind}"), two(), vec![first(refuse(kind)), (2.0 * MIN, refuse("billing"))]);
    }
    let ent = || refuse("entitled");
    let e1 = MIN + D[0] + 1.0;
    let e2 = e1 + D[1] + 1.0;
    let e3 = e2 + D[2] + 1.0;
    let e4 = e3 + D[2] + 1.0;
    let late = |at: f64| (at, who(Op::Late, "denied"));
    path(
        "entitlement".into(),
        one(),
        [
            vec![first(ent()), late(2.0 * MIN)],
            around(MIN + D[0], ent()).into(),
            vec![late(e1 + MIN)],
            around(e1 + D[1], ent()).into(),
            vec![late(e2 + MIN)],
            around(e2 + D[2], ent()).into(),
            around(e3 + D[2], ask()).into(),
            vec![(e4 + MIN, ent())],
            around(e4 + MIN + D[0], ask()).into(),
        ]
        .concat(),
    );
    path(
        "entitlement-cleared".into(),
        one(),
        [
            vec![first(ent())],
            around(MIN + D[0], ent()).into(),
            vec![(e1 + D[1] + 1.0, ask()), (e1 + D[1] + MIN, ent())],
            around(e1 + D[1] + MIN + D[0], ask()).into(),
        ]
        .concat(),
    );
    path("billing-end".into(), one(), vec![first(refuse("billing")), (MIN + BILL, ask())]);
    let ladder = [first(ent()), (e1, ent()), (e2, ent())];
    for (n, end) in [(1, MIN + D[0]), (2, e1 + D[1]), (3, e2 + D[2])] {
        path(format!("entitlement-end{n}"), one(), [ladder[..n].to_vec(), vec![(end, ask())]].concat());
    }
    path("error".into(), one(), vec![first(refuse("refused")), (2.0 * MIN, ask()), (8.0 * MIN, ask())]);
    let sign_in = who(Op::SignIn, "error");
    path(
        "error-sign-in".into(),
        one(),
        vec![first(refuse("refused")), (2.0 * MIN, ask()), (3.0 * MIN, sign_in), (4.0 * MIN, ask())],
    );
    for kind in ["billing", "entitled", "refused"] {
        let c = Acct { f: Some(0.6), ..capped('c', 30.0, json!({"unified7dFable": 0.5})) };
        let mut lines = vec![first(advised(refuse(kind))), (2.0 * MIN, advised(ask()))];
        if kind == "billing" {
            lines.push((3.0 * MIN, advised(ent())));
        }
        path(format!("failover-{kind}"), vec![account('x', 20.0), c, account('e', 100.0)], lines);
    }
    for (kind, state, end) in
        [("billing", "billed", BILL), ("entitled", "denied", D[0]), ("refused", "error", 2.0 * MIN)]
    {
        let begin = |state| vec![first(refuse(kind)), (MIN + 1000.0, who(Op::Remove, state))];
        path(format!("removal-keeps-{kind}"), two(), [begin("free"), around(MIN + end, ask()).into()].concat());
        path(format!("removal-of-{kind}"), two(), [begin(state), vec![(MIN + end + 1.0, ask())]].concat());
    }
    for (n, end, next) in [(1, MIN + D[0], D[1]), (2, e1 + D[1], D[2]), (3, e2 + D[2], D[2])] {
        let pool = || vec![account('a', 50.0), Acct { priority: 1.0, ..account('b', 60.0) }];
        let begin = |id| [ladder[..n].to_vec(), vec![(end + 1000.0, remove(id))]].concat();
        path(
            format!("removal-keeps-released{n}"),
            pool(),
            [begin('b'), vec![(end + 2000.0, ent())], around(end + 2000.0 + next, ask()).into()].concat(),
        );
        path(format!("removal-of-released{n}"), pool(), [begin('a'), vec![(end + 2000.0, ask())]].concat());
    }
    let lead = || vec![account('a', 40.0), account('b', 5.0), account('c', 25.0)];
    let c0 = || of("c0", ask());
    let minutes = |lines: Vec<(f64, Step)>| lines.into_iter().map(|(at, step)| (at * MIN, step)).collect::<Vec<_>>();
    path(
        "removal-under-rolled".into(),
        lead(),
        minutes(vec![(1.0, c0()), (2.0, c0()), (3.0, remove('a')), (4.0, roll('b', false)), (5.0, c0())]),
    );
    path(
        "removal-of-destination".into(),
        lead(),
        [
            vec![(1000.0, fault('a', "disable"))],
            minutes(vec![
                (1.0, c0()),
                (2.0, c0()),
                (3.0, roll('b', false)),
                (4.0, c0()),
                (5.0, c0()),
                (6.0, remove('c')),
                (7.0, c0()),
                (8.0, fault('a', "disable")),
                (9.0, c0()),
            ]),
        ]
        .concat(),
    );
    let holding = |step: Step| Step { hold: true, ..step };
    path(
        "removal-in-flight".into(),
        vec![
            capped('a', 50.0, json!({"unified7dFable": 0})),
            account('b', 60.0),
            capped('c', 70.0, json!({"unified5h": 0.5})),
        ],
        [
            vec![
                (500.0, five('c', 0.9)),
                (1000.0, fault('b', "disable")),
                (MIN, c0()),
                (MIN + 1000.0, five('c', 0.1)),
                (2.0 * MIN, Step { model: Some(Model::Fable), ..c0() }),
                (2.0 * MIN + 30_000.0, holding(c0())),
                (3.0 * MIN, remove('a')),
                (3.0 * MIN + 1000.0, fault('b', "disable")),
                (4.0 * MIN + 30_000.0, of("c1", ask())),
            ],
            minutes(vec![(5.0, c0()), (8.0, of("c2", ask())), (9.0, of("c3", ask()))]),
        ]
        .concat(),
    );
    path(
        "removal-in-flight-held".into(),
        vec![account('a', 40.0), capped('c', 25.0, json!({"unified5h": 0.5})), account('b', 5.0)],
        [
            vec![
                (500.0, five('c', 0.9)),
                (1000.0, fault('b', "disable")),
                (MIN, c0()),
                (MIN + 1000.0, fault('b', "disable")),
                (MIN + 2000.0, fault('a', "cordon")),
                (MIN + 3000.0, five('c', 0.1)),
                (2.0 * MIN, untagged()),
                (3.0 * MIN, roll('b', false)),
                (4.0 * MIN, untagged()),
                (4.0 * MIN + 30_000.0, holding(of("c1", ask()))),
            ],
            minutes(vec![
                (5.0, holding(c0())),
                (6.0, remove('a')),
                (7.0, fault('c', "disable")),
                (8.0, untagged()),
                (9.0, fault('c', "disable")),
                (10.0, untagged()),
            ]),
        ]
        .concat(),
    );
    for (place, whose) in [("remove-below", "under-cursor"), ("remove-at", "cursor"), ("remove-above", "over-cursor")] {
        let fable = || Step { model: Some(Model::Fable), ..ask() };
        let removal = Step { pin: Some(place), ..who(Op::Remove, whose) };
        let lines = minutes(vec![
            (1.0, ask()),
            (2.0, fable()),
            (3.0, advised(ask())),
            (4.0, removal),
            (5.0, ask()),
            (6.0, fable()),
            (7.0, who(Op::Roll, "cursor")),
            (8.0, ask()),
            (9.0, untagged()),
        ]);
        path(format!("removal-{place}"), vec![account('a', 60.0), account('b', 20.0), account('c', 70.0)], lines);
    }
    out
}
