//! Seeded histories of a pool (`test-helpers/routing-model.js`, `generate` and its episodes): what each step does, and the
//! accounts it does it to. The sequence of random numbers is the sample's, so a seed names the same history in both.

use super::*;

pub(super) fn acct(id: Id, start: f64, r7d: f64) -> Acct {
    Acct {
        id,
        org: Some("org-1"),
        max_usage: Value::Null,
        u5h: 0.1,
        r5h: start + 4.0 * H,
        u7d: 0.2,
        r7d: start + r7d,
        ..Acct::default()
    }
}

/// An account of the pool as it truly is, whatever the manager has been told.
#[derive(Clone, Debug, Default)]
pub(super) struct Acct {
    pub id: Id,
    pub priority: f64,
    pub org: Option<&'static str>,
    pub max_usage: Value,
    pub ends_at: Option<f64>,
    /// Its week is not reported at the start.
    pub hidden7d: bool,
    pub clockless7d: bool,
    pub clockless_f: bool,
    pub u5h: f64,
    pub r5h: f64,
    pub u7d: f64,
    pub r7d: f64,
    /// Fable's own week, where the plan has one.
    pub f: Option<f64>,
    pub fr: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Op {
    #[default]
    Idle,
    /// A request of a conversation, one without a session, one that a 429 answers, one that a refusal answers.
    Request,
    Untagged,
    Throttle,
    /// A refusal of the account with `kind`; with an `id`, the operator's `disable` or `cordon` instead.
    Fault,
    Usage,
    Five,
    Roll,
    Late,
    SignIn,
    Remove,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Step {
    pub at: f64,
    pub op: Op,
    pub c: Option<&'static str>,
    pub model: Option<Model>,
    /// The request declares Fable as its advisor.
    pub advisor: bool,
    pub id: Option<Id>,
    /// The account by its part: `cursor`, `under-cursor`, `over-cursor`, or the state of its hold.
    pub who: Option<&'static str>,
    pub u7d: Option<f64>,
    pub f: Option<f64>,
    pub u5h: Option<f64>,
    pub fable: bool,
    pub kind: Option<&'static str>,
    pub reload: bool,
    pub restart: bool,
    /// The answer comes only once its account is removed.
    pub hold: bool,
    pub pin: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RouteDef {
    pub name: &'static str,
    pub globs: Vec<&'static str>,
    pub accounts: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct History {
    pub name: String,
    pub seed: u32,
    pub start: f64,
    pub accounts: Vec<Acct>,
    pub fable_route: Option<Vec<Id>>,
    pub steps: Vec<Step>,
    /// How many steps come before the episodes at the end.
    pub events: Option<usize>,
    /// The table of the `layered` rows, before and after the reload.
    pub tables: [Vec<RouteDef>; 2],
}

pub(super) struct Rand(u32);

impl Rand {
    pub fn new(seed: u32) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6D2B_79F5);
        let mut t = self.0;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }

    /// `Math.floor(rand() * n)`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() * n as f64).floor() as usize
    }

    fn int(&mut self, lo: i64, hi: i64) -> f64 {
        lo as f64 + (self.next() * (hi - lo + 1) as f64).floor()
    }

    fn pick<'a, T>(&mut self, list: &'a [T]) -> &'a T {
        &list[self.below(list.len())]
    }

    fn model(&mut self) -> Model {
        if self.next() < 0.7 { Model::Opus } else { Model::Fable }
    }
}

fn r2(x: f64) -> f64 {
    js::round(x * 100.0) / 100.0
}

const STEPS: usize = 40;
const ADVISED_RATE: f64 = 0.4;
const CONVERSATIONS: [&str; 5] = ["c0", "c1", "c2", "c3", "c4"];

/// Steps at growing times.
struct Script<'a> {
    steps: &'a mut Vec<Step>,
    at: f64,
    /// Every step comes this many seconds after the last, up to `spread` more.
    least: f64,
    spread: f64,
}

impl<'a> Script<'a> {
    fn after(steps: &'a mut Vec<Step>, least: f64, spread: f64) -> Self {
        let at = steps.last().map_or(0.0, |s| s.at);
        Self { steps, at, least, spread }
    }

    fn push(&mut self, rand: &mut Rand, step: Step) {
        self.at += (self.least + (rand.next() * self.spread).floor()) * SEC;
        self.steps.push(Step { at: self.at, ..step });
    }

    fn ask(&mut self, rand: &mut Rand, c: &'static str, times: usize) {
        for _ in 0..times {
            self.push(rand, request(c, Model::Opus));
        }
    }

    /// Undo what the operator did to the account in the history so far.
    fn put_back(&mut self, rand: &mut Rand, facts: &Facts, id: Id) {
        if facts.disabled.contains(&id) {
            self.push(rand, fault(id, "disable"));
        }
        if facts.cordoned.contains(&id) {
            self.push(rand, fault(id, "cordon"));
        }
    }
}

pub(super) fn request(c: &'static str, model: Model) -> Step {
    Step { op: Op::Request, c: Some(c), model: Some(model), ..Step::default() }
}

pub(super) fn usage(id: Id, u7d: f64, f: Option<f64>) -> Step {
    Step { op: Op::Usage, id: Some(id), u7d: Some(u7d), f, ..Step::default() }
}

pub(super) fn five(id: Id, u5h: f64) -> Step {
    Step { op: Op::Five, id: Some(id), u5h: Some(u5h), ..Step::default() }
}

pub(super) fn roll(id: Id, fable: bool) -> Step {
    Step { op: Op::Roll, id: Some(id), fable, ..Step::default() }
}

/// The operator's `disable` or `cordon`, which a second one undoes.
pub(super) fn fault(id: Id, kind: &'static str) -> Step {
    Step { op: Op::Fault, id: Some(id), kind: Some(kind), ..Step::default() }
}

pub(super) fn generate(seed: u32) -> History {
    let mut rand = Rand::new(seed);
    let r = &mut rand;
    let n = r.int(2, 6) as usize;
    let start = date::utc(2030, 3, 10, 12, 0, 0, 0) + r.int(0, 59) * SEC;
    let lower_tier = n > 2 && r.next() < 0.3;
    let org_shape = r.int(0, 2) as i64;
    let mut accounts: Vec<Acct> = Vec::new();
    for i in 0..n {
        let mut max_usage = Value::Null;
        if r.next() < 0.3 {
            let form = r.int(0, 3) as i64;
            let c = r2(0.4 + r.next() * 0.5);
            max_usage = match form {
                0 => json!(c),
                1 => json!({"unified7d": c}),
                2 => json!({"unified7d": c, "unified7dFable": r2(0.4 + r.next() * 0.5)}),
                _ => json!({"unified5h": r2(0.5 + r.next() * 0.4)}),
            };
        }
        let has_fable = r.next() < 0.5;
        let ends_at = (r.next() < 0.15).then(|| start + r.int(1, 100) * H);
        let (hidden7d, clockless7d, clockless_f) = (r.next() < 0.15, r.next() < 0.12, r.next() < 0.15);
        let u5h = r2(r.next() * 0.9);
        let r5h = start + r.int(0, 240) * MIN + r.int(0, 59) * SEC;
        let u7d = r2(r.next() * 0.9);
        let r7d = start + r.int(2, 160) * H + r.int(0, 3599) * SEC;
        let f = has_fable.then(|| r2(r.next() * 0.9));
        let fr = has_fable.then(|| start + r.int(2, 160) * H + r.int(0, 3599) * SEC);
        accounts.push(Acct {
            id: b"abcdef"[i] as char,
            priority: if lower_tier && i == n - 1 { 10.0 } else { 0.0 },
            org: match org_shape {
                0 => Some("org-1"),
                1 => Some(if i % 2 == 1 { "org-2" } else { "org-1" }),
                _ => (i > 0).then_some("org-1"),
            },
            max_usage,
            ends_at,
            hidden7d,
            clockless7d,
            clockless_f,
            u5h,
            r5h,
            u7d,
            r7d,
            f,
            fr,
        });
    }
    let ids: Vec<Id> = accounts.iter().map(|a| a.id).collect();
    let fable_route = (r.next() < 0.25)
        .then(|| ids.iter().enumerate().filter(|(i, _)| *i == 0 || r.next() < 0.5).map(|(_, id)| *id).collect());
    let convs = &CONVERSATIONS[..r.int(3, 5) as usize];
    let mut steps: Vec<Step> = Vec::new();
    let mut at = start;
    let extra = &mut Rand::new(seed ^ 0x2545_f491);
    let episode_at = (n > 2 && extra.next() < 0.35).then(|| extra.below(STEPS));
    if episode_at.is_some() {
        accounts[n - 1].priority = 10.0;
    }
    let extra2 = &mut Rand::new(seed ^ 0x6c8e_9cf5);
    let advised = &mut Rand::new(seed ^ 0x2f2b_8a17);
    let rolls = extra2.next() < 0.3;
    for i in 0..STEPS {
        if Some(i) == episode_at {
            at = priority_episode(&mut steps, &accounts, convs, at, extra);
        }
        if rolls && i == 0 {
            at = roll_episode(&mut steps, &mut accounts, convs, at, extra2);
        }
        at += r.int(1, 30) * SEC;
        let kind = r.next();
        let id = |r: &mut Rand| ids[r.int(0, n as i64 - 1) as usize];
        let step = if kind < 0.5 {
            let c = convs[r.int(0, convs.len() as i64 - 1) as usize];
            let mut step = request(c, r.model());
            step.advisor = step.model == Some(Model::Opus) && advised.next() < ADVISED_RATE;
            step
        } else if kind < 0.56 {
            Step { op: Op::Untagged, model: Some(r.model()), ..Step::default() }
        } else if kind < 0.66 {
            let (id, u7d) = (id(r), r2(r.next() * 0.99));
            usage(id, u7d, (r.next() < 0.5).then(|| r2(r.next() * 0.99)))
        } else if kind < 0.72 {
            five(id(r), r2(0.6 + r.next() * 0.39))
        } else if kind < 0.8 {
            roll(id(r), r.next() < 0.35)
        } else if kind < 0.93 {
            let u = r.next();
            at += if u < 0.12 {
                r.int(61, 70)
            } else if u < 0.2 {
                r.int(100, 300)
            } else {
                r.int(1, 20)
            } * MIN;
            Step::default()
        } else {
            fault(id(r), if r.next() < 0.6 { "disable" } else { "cordon" })
        };
        steps.push(Step { at, ..step });
    }
    let events = steps.len();
    throttle_episode(&mut steps, convs, seed);
    session_reset_episode(&mut steps, &accounts, convs, &mut Rand::new(seed ^ 0x1b87_3593));
    advisor_cap_episode(&mut steps, &accounts, convs, &mut Rand::new(seed ^ 0x4cf5_ad43));
    return_episode(&mut steps, &accounts, convs, &mut Rand::new(seed ^ 0x1d87_2b41));
    let extra3 = &mut Rand::new(seed ^ 0x3c6e_f372);
    let shape = extra3.below(3);
    let first = route_table(&ids, extra3, shape);
    let next_shape = (shape + 1 + extra3.below(2)) % 3;
    let next = route_table(&ids, extra3, next_shape);
    let reload = extra3.below(events - 1);
    steps[reload].reload = true;
    History {
        name: String::new(),
        seed,
        start,
        accounts,
        fable_route,
        steps,
        events: Some(events),
        tables: [first, next],
    }
}

/// Two tables of overlapping globs: which one wins depends on the order.
fn route_table(ids: &[Id], rand: &mut Rand, shape: usize) -> Vec<RouteDef> {
    let mut ids: Vec<String> = ids.iter().map(Id::to_string).collect();
    for i in (1..ids.len()).rev() {
        ids.swap(i, rand.below(i + 1));
    }
    let two = ids.split_off(1 + rand.below(ids.len() - 1));
    let route = |name, glob, accounts: Option<Vec<String>>| RouteDef { name, globs: vec![glob], accounts };
    let gone = || Some(vec!["gone".to_string()]);
    match shape {
        0 => vec![
            route("idle", "*sonnet*", gone()),
            route("fable", "claude-fable-*", Some(ids)),
            route("claude", "*fable*", Some(two)),
        ],
        1 => vec![
            route("idle", "*sonnet*", gone()),
            route("open", "*fable*", None),
            route("fable", "claude-fable-5", gone()),
        ],
        _ => vec![route("fable", "*fable*", Some(ids)), route("old", "claude-opus-4*", gone())],
    }
}

/// Two conversations whose accounts answer 429 in turn.
fn throttle_episode(steps: &mut Vec<Step>, convs: &[&'static str], seed: u32) {
    let rand = &mut Rand::new(seed ^ 0x7feb_352d);
    let advised = &mut Rand::new(seed ^ 0x2f2b_8a17 ^ 0x7feb_352d);
    let x = *rand.pick(convs);
    let others: Vec<&str> = convs.iter().copied().filter(|c| *c != x).collect();
    let y = *rand.pick(&others);
    let mut script = Script::after(steps, 2.0, 19.0);
    use Op::{Request, Throttle};
    for (op, c) in [(Throttle, x), (Request, y), (Request, x), (Throttle, y), (Throttle, x), (Request, y), (Request, x)]
    {
        script.push(rand, Step { op, c: Some(c), ..Step::default() });
        let model = rand.model();
        let advisor = op == Throttle && model == Model::Opus && advised.next() < ADVISED_RATE;
        let step = script.steps.last_mut().unwrap();
        (step.model, step.advisor) = (Some(model), advisor);
    }
}

fn top_of(accounts: &[Acct]) -> f64 {
    accounts.iter().map(|a| a.priority).fold(f64::INFINITY, f64::min)
}

/// Traffic is pushed off a rolled account and returns, in every order that settles or keeps the roll.
fn return_episode(steps: &mut Vec<Step>, accounts: &[Acct], convs: &[&'static str], rand: &mut Rand) {
    let top = top_of(accounts);
    let pool: Vec<&Acct> =
        accounts.iter().filter(|a| a.priority == top && a.max_usage.is_null() && !a.clockless7d).collect();
    if pool.len() < 2 {
        return;
    }
    let facts = Facts::after(steps, accounts);
    let p = *rand.pick(&pool);
    let rest: Vec<&Acct> = pool.into_iter().filter(|a| a.id != p.id).collect();
    let x = *rand.pick(&rest);
    let c = *rand.pick(convs);
    let mut s = Script::after(steps, 2.0, 9.0);
    s.at += 20.0 * MIN;
    s.steps.push(Step { at: s.at, ..Step::default() });
    // The number is drawn before the time of its step.
    let spent = |s: &mut Script<'_>, rand: &mut Rand, id| s.push(rand, usage(id, 0.99, None));
    let fresh = |s: &mut Script<'_>, rand: &mut Rand, id| {
        let used = r2(0.05 + rand.next() * 0.2);
        s.push(rand, usage(id, used, None));
    };
    for id in [p.id, x.id] {
        s.put_back(rand, &facts, id);
    }
    for a in accounts.iter().filter(|a| a.id != p.id) {
        spent(&mut s, rand, a.id);
    }
    s.push(rand, usage(p.id, 0.1, None));
    s.push(rand, five(p.id, 0.1));
    s.ask(rand, c, 2);
    s.push(rand, roll(p.id, false));
    fresh(&mut s, rand, x.id);
    s.push(rand, five(x.id, 0.1));
    s.ask(rand, c, 3);
    spent(&mut s, rand, x.id);
    s.ask(rand, c, 2);
    fresh(&mut s, rand, x.id);
    s.ask(rand, c, 2);
    spent(&mut s, rand, x.id);
    s.ask(rand, c, 2);
    s.push(rand, roll(p.id, false));
    fresh(&mut s, rand, x.id);
    s.ask(rand, c, 2);
    let others: Vec<&Acct> = accounts.iter().filter(|a| a.id != p.id && a.id != x.id).collect();
    if !others.is_empty() {
        let y = rand.pick(&others).id;
        s.put_back(rand, &facts, y);
        s.push(rand, five(p.id, 0.99));
        s.push(rand, roll(x.id, false));
        spent(&mut s, rand, x.id);
        s.push(rand, usage(y, 0.1, None));
        s.push(rand, five(y, 0.1));
        s.ask(rand, c, 1);
        fresh(&mut s, rand, x.id);
        spent(&mut s, rand, y);
        s.ask(rand, c, 2);
        s.push(rand, five(p.id, 0.1));
    }
    spent(&mut s, rand, x.id);
    s.ask(rand, c, 1);
    s.at += LOAD_WINDOW;
    s.steps.push(Step { at: s.at, ..Step::default() });
    fresh(&mut s, rand, x.id);
    s.ask(rand, c, 2);
    spent(&mut s, rand, x.id);
    s.ask(rand, c, 1);
    fresh(&mut s, rand, x.id);
    s.ask(rand, c, 2);
    if p.f.is_none() || p.clockless_f {
        return;
    }
    spent(&mut s, rand, x.id);
    s.push(rand, usage(p.id, 0.1, Some(0.1)));
    s.ask(rand, c, 2);
    s.push(rand, roll(p.id, false));
    for last in [false, true] {
        fresh(&mut s, rand, x.id);
        s.ask(rand, c, 2);
        spent(&mut s, rand, x.id);
        s.ask(rand, c, 1);
        if !last {
            s.push(rand, roll(p.id, true));
        }
    }
    fresh(&mut s, rand, x.id);
    s.ask(rand, c, 2);
}

/// What a history leaves behind: when each week resets, and what the operator took out.
struct Facts {
    r7d: HashMap<Id, f64>,
    disabled: HashSet<Id>,
    cordoned: HashSet<Id>,
}

impl Facts {
    fn after(steps: &[Step], accounts: &[Acct]) -> Self {
        let mut facts = Self {
            r7d: accounts.iter().map(|a| (a.id, a.r7d)).collect(),
            disabled: HashSet::new(),
            cordoned: HashSet::new(),
        };
        for s in steps {
            for reset in facts.r7d.values_mut() {
                while *reset <= s.at {
                    *reset += WEEK;
                }
            }
            let Some(a) = accounts.iter().find(|a| Some(a.id) == s.id) else { continue };
            if s.op == Op::Roll && !(s.fable && a.f.is_some()) {
                *facts.r7d.get_mut(&a.id).unwrap() += WEEK;
            }
            if s.op == Op::Fault {
                let down = facts.disabled.union(&facts.cordoned).count();
                let room = down < accounts.len() / 2;
                let set = if s.kind == Some("disable") { &mut facts.disabled } else { &mut facts.cordoned };
                if !set.remove(&a.id) && room {
                    set.insert(a.id);
                }
            }
        }
        facts
    }
}

/// The advisor's family reaches its cap on the account that serves.
fn advisor_cap_episode(steps: &mut Vec<Step>, accounts: &[Acct], convs: &[&'static str], rand: &mut Rand) {
    let top = top_of(accounts);
    let cap_of_fable = |a: &Acct| cap_of(&a.max_usage, "unified7dFable");
    let pool: Vec<&Acct> =
        accounts.iter().filter(|a| a.priority == top && a.f.is_some() && cap_of_fable(a).is_some()).collect();
    if pool.is_empty() {
        return;
    }
    let p = *rand.pick(&pool);
    let facts = Facts::after(steps, accounts);
    let cap = cap_of_fable(p).unwrap();
    let c = *rand.pick(convs);
    let k = *rand.pick(convs);
    let mut s = Script::after(steps, 1.0, 10.0);
    s.put_back(rand, &facts, p.id);
    s.push(rand, usage(p.id, 0.1, Some(r2(cap - 0.2).max(0.0))));
    s.push(rand, five(p.id, 0.1));
    for a in accounts.iter().filter(|a| a.id != p.id) {
        s.push(rand, usage(a.id, 0.99, None));
    }
    s.ask(rand, c, 1);
    s.push(rand, usage(p.id, 0.1, Some(r2(cap + 0.05).min(0.99))));
    for a in accounts.iter().filter(|a| a.id != p.id) {
        let used = r2(rand.next() * 0.35);
        s.push(rand, usage(a.id, used, None));
    }
    for x in [c, k, c] {
        s.push(rand, Step { advisor: true, ..request(x, Model::Opus) });
    }
    s.push(rand, Step { op: Op::Throttle, advisor: true, ..request(k, Model::Opus) });
}

fn next_reset(reset: f64, at: f64, period: f64) -> f64 {
    if reset > at { reset } else { reset + period * (((at - reset) / period).floor() + 1.0) }
}

/// The account that serves is spent for its 5 hours, traffic moves, and then the window comes back.
fn session_reset_episode(steps: &mut Vec<Step>, accounts: &[Acct], convs: &[&'static str], rand: &mut Rand) {
    let facts = Facts::after(steps, accounts);
    let top = top_of(accounts);
    let pool: Vec<&Acct> = accounts.iter().filter(|a| a.priority == top && !a.clockless7d).collect();
    if pool.len() < 2 {
        return;
    }
    let sooner = rand.next() < 0.75;
    let c = *rand.pick(convs);
    let t0 = steps.last().map_or(0.0, |s| s.at);
    let deadline_at = |a: &Acct, at: f64| {
        let reset = next_reset(facts.r7d[&a.id], at, WEEK);
        a.ends_at.filter(|end| *end > at).map_or(reset, |end| reset.min(end))
    };
    let build = |p: &Acct, q: &Acct, r: Option<&Acct>| {
        let mut out: Vec<Step> = Vec::new();
        let mut at = t0;
        let mut push = |step: Step, gap: f64| {
            at += gap;
            out.push(Step { at, ..step });
            at
        };
        let gap = 5.0 * SEC;
        for a in [Some(p), Some(q), r].into_iter().flatten() {
            if facts.disabled.contains(&a.id) {
                push(fault(a.id, "disable"), gap);
            }
            if facts.cordoned.contains(&a.id) {
                push(fault(a.id, "cordon"), gap);
            }
        }
        let mut now = 0.0;
        let recover = |a: &Acct| [usage(a.id, 0.1, None), five(a.id, 0.1)];
        let ask = || request(c, Model::Opus);
        let spent = accounts.iter().filter(|a| a.id != p.id).map(|a| usage(a.id, 0.99, None));
        for step in recover(p).into_iter().chain(spent).chain([ask(), ask()]).chain(recover(q)) {
            now = push(step, gap);
        }
        let wall = next_reset(p.r5h, now, 5.0 * H);
        if wall - now < 2.0 * MIN {
            push(Step::default(), wall - now + SEC);
        }
        now = push(five(p.id, 0.99), gap);
        let wall = next_reset(p.r5h, now, 5.0 * H);
        push(ask(), gap);
        now = push(ask(), gap);
        push(Step::default(), SEC.max(wall - now + 10.0 * SEC));
        for step in r.into_iter().flat_map(recover) {
            push(step, gap);
        }
        now = push(ask(), gap);
        (out, now)
    };
    let mut pairs: Vec<(&Acct, &Acct)> =
        pool.iter().flat_map(|p| pool.iter().filter(|q| q.id != p.id).map(|q| (*p, *q))).collect();
    for i in (1..pairs.len()).rev() {
        pairs.swap(i, rand.below(i + 1));
    }
    let fits = |(p, q): &&(&Acct, &Acct)| {
        let (_, end) = build(p, q, None);
        let (dp, dq) = (deadline_at(p, end), deadline_at(q, end));
        if sooner { dp < dq } else { dp > dq }
    };
    let (p, q) = *pairs.iter().find(fits).unwrap_or(&pairs[0]);
    let (_, end) = build(p, q, None);
    let mut rest: Vec<&Acct> = pool.iter().copied().filter(|a| a.id != p.id && a.id != q.id).collect();
    rest.sort_by(|x, y| deadline_at(x, end).total_cmp(&deadline_at(y, end)));
    steps.extend(build(p, q, rest.first().copied()).0);
}

/// The top tier is spent, a lower one takes the traffic, and the top comes back.
fn priority_episode(steps: &mut Vec<Step>, accounts: &[Acct], convs: &[&'static str], at: f64, rand: &mut Rand) -> f64 {
    let top: Vec<Id> = accounts.iter().filter(|a| a.priority == 0.0).map(|a| a.id).collect();
    let c = *rand.pick(convs);
    let mut s = Script { steps, at, least: 1.0, spread: 10.0 };
    for id in &top {
        s.push(rand, usage(*id, 0.99, None));
    }
    s.ask(rand, c, 1);
    for id in &top {
        if rand.next() < 0.5 {
            s.push(rand, roll(*id, false));
        } else {
            // Here the time is drawn before the number.
            s.push(rand, usage(*id, 0.0, None));
            s.steps.last_mut().unwrap().u7d = Some(r2(rand.next() * 0.35));
        }
    }
    s.ask(rand, c, 1);
    s.at
}

/// The week of a pin rolls over while another account is the sooner to end.
fn roll_episode(steps: &mut Vec<Step>, accounts: &mut [Acct], convs: &[&'static str], at: f64, rand: &mut Rand) -> f64 {
    let top: Vec<&Acct> = accounts.iter().filter(|a| a.priority == 0.0).collect();
    let plain: Vec<&Acct> =
        top.iter().copied().filter(|a| a.max_usage.is_null() && a.ends_at.is_none() && !a.clockless7d).collect();
    let pin = rand.pick(if plain.is_empty() { &top } else { &plain }).id;
    let others: Vec<Acct> = accounts.iter().filter(|a| a.id != pin).cloned().collect();
    let c = *rand.pick(convs);
    let mut s = Script { steps, at, least: 1.0, spread: 10.0 };
    for a in &others {
        s.push(rand, usage(a.id, 0.99, None));
    }
    s.ask(rand, c, 1);
    s.push(rand, roll(pin, false));
    let mut soonest = f64::INFINITY;
    for a in &others {
        let used = r2(0.05 + rand.next() * 0.2);
        if used >= cap_of(&a.max_usage, "unified7d").unwrap_or(1.0) {
            continue;
        }
        s.push(rand, usage(a.id, used, None));
        if a.priority == 0.0 {
            soonest = soonest.min(a.ends_at.filter(|end| *end > s.at).map_or(a.r7d, |end| a.r7d.min(end)));
        }
    }
    s.ask(rand, c, 1);
    let end = s.at;
    if soonest.is_finite() {
        let pin = accounts.iter_mut().find(|a| a.id == pin).unwrap();
        pin.ends_at = Some(end + js::round(0.45 * (soonest - end) / MIN) * MIN);
    }
    end
}
