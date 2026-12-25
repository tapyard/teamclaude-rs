//! Plays a history against the manager and works out beside it what each request may do (`play` of
//! `test-helpers/routing-model.js`).

use futures_util::FutureExt;

use super::*;
use crate::account_refusal::AccountRefusal;
use crate::oauth::Usage;
use crate::refresh_token_expiry::Tokens;

const SERVE_BURN: f64 = 0.004;
const SERVE_BURN_5H: f64 = 0.02;
/// What the server does with a 429's Retry-After of 90 s that is about the rate.
const PAUSE_SECONDS: f64 = 60.0;
const BILLING_COOLDOWN: f64 = 5.0 * MIN;
const ENTITLEMENT_COOLDOWNS: [f64; 3] = [5.0 * MIN, 15.0 * MIN, H];
const DENIAL: &str = "OAuth authentication is currently not allowed for this organization.";

/// What a request did: where it went, and where a hop took it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Decision {
    pub i: i64,
    pub op: Op,
    pub model: Model,
    pub d: Option<Id>,
    pub to: Option<Id>,
    pub c: Option<&'static str>,
    pub pin: Option<Id>,
}

/// The model's side at the moment of a check.
#[derive(Default)]
pub(super) struct World {
    pub fed: Fleet,
    pub convs: Convs,
    pub routed: HashMap<Id, Vec<f64>>,
    pub routes: Vec<RouteDef>,
}

/// How many requests the chosen account admits at once, `None` while it is paused.
type Admits = Rc<dyn Fn(usize) -> Option<usize>>;

/// One request, and all that is known of it. Named as in the sample.
#[derive(Clone)]
pub(super) struct Request {
    pub i: i64,
    pub op: Op,
    pub now: f64,
    pub model: Model,
    pub tagged: bool,
    pub c: Option<&'static str>,
    /// The conversation was idle past the known window and its pins came back all the same.
    pub revived: bool,
    pub life: usize,
    pub cur: Option<Id>,
    pub cur_rolled: bool,
    pub cur_uncertain: bool,
    pub cur_obs_uncertain: bool,
    pub cur_before: Option<Id>,
    pub cur_after: Option<Id>,
    pub fam_cur: Option<Id>,
    pub pin_rolled: bool,
    pub pin_uncertain: bool,
    pub pin_returned: bool,
    pub pin_held: bool,
    pub read_on: Option<Id>,
    pub read_rolled: bool,
    pub read_escaped: HashSet<Id>,
    pub adv: Option<Advised>,
    pub conv: Option<Conv>,
    pub session_resets: IndexSet<Id>,
    pub requalify: HashSet<Id>,
    pub released: IndexMap<Id, &'static str>,
    pub reloaded: bool,
    pub d: Option<Id>,
    pub admits: Admits,
    pub ramp_from: Rc<dyn Fn() -> Option<f64>>,
    /// This is the second selection, after a refusal by this account.
    pub failover: Option<Id>,
}

pub(super) struct Hop {
    pub from: Id,
    pub to: Option<Id>,
    pub adv: Option<Advised>,
    pub paused_until: HashMap<Id, f64>,
    pub rolled_off: Option<Id>,
    pub cursor_before: Option<Id>,
    pub cursor_after: Option<Id>,
    pub pins_before: Value,
    pub pins_after: Value,
}

type Named = IndexMap<String, Id>;

pub(super) struct Removal {
    pub removed: Id,
    pub cursor_before: Option<Id>,
    pub cursor_after: Option<Id>,
    pub kept: IndexMap<Id, Quota>,
    pub after: IndexMap<Id, Quota>,
    pub cursors: [(&'static str, Named, Named); 2],
    pub pinned: Option<Id>,
    pub pin_after: Option<Id>,
    pub pins_before: Value,
    pub pins_after: Value,
    pub left: usize,
}

/// What a check is asked about.
pub(super) enum Event<'a> {
    Request(&'a Request),
    Hop(&'a Request, &'a Hop),
    Removal(&'a Removal),
    Restart { before: &'a Value, after: &'a Value },
}

/// The invariants that applied and held.
pub(super) type Held = HashSet<&'static str>;

/// An invariant that did not hold.
#[derive(Clone, Debug)]
pub(super) struct Broken {
    pub id: &'static str,
    pub why: String,
}

pub(super) type Check<'a> = &'a mut dyn FnMut(&World, &Event<'_>) -> Result<Held, Broken>;

/// When a transition counts as taken: only once a later request shows it.
enum Shown {
    /// The hold of this account still holds, or is over, at a request that `by` judged.
    Hold {
        by: &'static str,
        id: Id,
        at_probe: bool,
    },
    CursorRolls(Id),
    CursorOn(Vec<Id>),
    PinRolls(&'static str, &'static str),
    Returned(&'static str, &'static str),
    HeldOnReturn(&'static str, &'static str),
}

struct InFlight {
    c: &'static str,
    account: AccountRef,
    carried: Option<ObservedGeneration>,
    model: Model,
}

struct Play<'a> {
    row: &'a Row,
    ex: Expiry,
    history: &'a History,
    clock: &'a crate::clock::ClockGuard,
    m: Rc<AccountManager>,
    check: Check<'a>,
    taken: &'a mut HashSet<String>,
    world: World,
    truth: IndexMap<Id, Acct>,
    lapsed: HashMap<Id, Lapsed>,
    gone: HashSet<Id>,
    life: usize,
    reloaded: bool,
    cur: Option<Id>,
    cur_obs: ObsRef,
    session_resets: IndexSet<Id>,
    released: IndexMap<Id, &'static str>,
    paused_until: HashMap<Id, f64>,
    holding: Vec<InFlight>,
    requalify: HashSet<Id>,
    probing: HashSet<Id>,
    last_routed: HashMap<(Model, bool), Id>,
    pending: Vec<(String, Shown)>,
    sent_under: HashMap<Id, u64>,
    step: i64,
    out: Vec<Decision>,
}

fn note_key(machine: &str, state: &str, event: &str, advised: Option<bool>) -> String {
    let shape = advised.map_or("", |advised| if advised { "advisor" } else { "plain" });
    format!("{machine}|{state}|{event}|{shape}")
}

fn r3(x: f64) -> f64 {
    js::round(x * 1000.0) / 1000.0
}

/// Whole seconds, as a header states a reset.
fn whole(ms: f64) -> f64 {
    (ms / SEC).floor() * SEC
}

/// Play `history` under `row`, with a restart after each of the steps `restarts`.
pub(super) fn play(
    row: &Row,
    history: &History,
    restarts: &[usize],
    check: Check<'_>,
    taken: &mut HashSet<String>,
) -> Result<Vec<Decision>, Broken> {
    let _quiet = console::capture();
    let clock = freeze(history.start);
    let fed = |a: &Acct| Fed {
        id: a.id,
        priority: a.priority,
        org: a.org,
        max_usage: a.max_usage.clone(),
        ends_at: a.ends_at,
        ..Fed::default()
    };
    let ids = || history.accounts.iter().map(|a| a.id);
    let world = World {
        fed: history.accounts.iter().map(|a| (a.id, fed(a))).collect(),
        routed: ids().map(|id| (id, Vec::new())).collect(),
        routes: row.routes_of(history),
        convs: Convs::new(),
    };
    let mut p = Play {
        row,
        ex: row.expiry(),
        history,
        clock: &clock,
        m: manager(json!([])),
        check,
        taken,
        world,
        truth: history.accounts.iter().map(|a| (a.id, a.clone())).collect(),
        lapsed: ids().map(|id| (id, Lapsed::new())).collect(),
        gone: HashSet::new(),
        life: 0,
        reloaded: false,
        cur: None,
        cur_obs: ObsRef::default(),
        session_resets: IndexSet::new(),
        released: IndexMap::new(),
        paused_until: HashMap::new(),
        holding: Vec::new(),
        requalify: HashSet::new(),
        probing: ids().collect(),
        last_routed: HashMap::new(),
        pending: Vec::new(),
        sent_under: HashMap::new(),
        step: -1,
        out: Vec::new(),
    };
    p.bar();
    p.m = p.manager(false);
    for id in ids() {
        if !p.truth[&id].hidden7d {
            p.feed(id, true, true);
        }
    }
    p.cur = p.cursor();
    for (i, step) in history.steps.iter().enumerate() {
        p.step = i as i64;
        p.play_step(step)?;
        if step.restart || restarts.contains(&i) {
            p.restart()?;
        }
    }
    Ok(p.out)
}

impl Play<'_> {
    fn now(&self) -> f64 {
        now_ms()
    }

    fn preempting(&self) -> bool {
        self.ex.enabled && self.ex.preempt
    }

    /// Which accounts the routes keep each model off.
    fn bar(&mut self) {
        for a in self.world.fed.values_mut() {
            let barred = |m: &Model| route_of(&self.world.routes, *m).is_some_and(|r| !r.allows(a.id));
            a.barred = Model::ALL.into_iter().filter(barred).collect();
        }
    }

    /// A manager for the accounts still there, in the other order after a restart.
    fn manager(&self, restarted: bool) -> Rc<AccountManager> {
        let mut entries: Vec<Value> = self
            .history
            .accounts
            .iter()
            .filter(|a| !self.gone.contains(&a.id))
            .map(|a| {
                let fed = &self.world.fed[&a.id];
                json!({
                    "id": a.id, "name": a.id, "type": "oauth", "accessToken": format!("synthetic-{}", a.id),
                    "refreshToken": format!("synthetic-r-{}", a.id), "expiresAt": self.history.start + 30.0 * 24.0 * H,
                    "accountUuid": format!("uuid-{}", a.id), "orgUuid": a.org, "priority": a.priority,
                    "maxUsage": a.max_usage, "endsAt": a.ends_at, "disabled": fed.disabled, "cordoned": fed.cordoned,
                })
            })
            .collect();
        if restarted {
            entries.reverse();
        }
        manager_with(entries.into(), self.row.threshold.clone(), self.row.options(&self.world.routes))
    }

    fn by_id(&self, id: Id) -> AccountRef {
        self.m.list().into_iter().find(|a| id_of(a) == Some(id)).unwrap()
    }

    fn cursor(&self) -> Option<Id> {
        self.m.account(self.m.current_index.get()).as_ref().and_then(id_of)
    }

    fn note(&mut self, state: &str, event: &str, advised: Option<bool>) {
        self.taken.insert(note_key("hold", state, event, advised));
    }

    // ── What the manager is told ─────────────────────────────

    /// A reading of the usage endpoint.
    fn feed(&mut self, id: Id, weekly: bool, fable: bool) {
        let x = &self.truth[&id];
        let f = self.world.fed.get_mut(&id).unwrap();
        let lapsed = self.lapsed.get_mut(&id).unwrap();
        let window = |used: f64, reset: Option<f64>| Some(WindowReading { utilization: Some(used), reset_at: reset });
        let mut usage = Usage { five_hour: window(x.u5h, Some(x.r5h)), ..Usage::default() };
        (f.u5h, f.r5h) = (Some(x.u5h), Some(x.r5h));
        if weekly {
            let reset = (!x.clockless7d).then_some(x.r7d);
            usage.seven_day = window(x.u7d, reset);
            f.u7d = Some(x.u7d);
            if reset.is_some() {
                f.r7d = reset;
                lapsed.shift_remove("unified7d");
            }
        }
        if let (true, Some(used)) = (fable, x.f) {
            let reset = x.fr.filter(|_| !x.clockless_f);
            usage.seven_day_fable = window(used, reset);
            (f.f, f.fr) = (Some(used), reset);
            lapsed.shift_remove("unified7dFable");
        }
        self.m.apply_usage_data(self.by_id(id).index(), &usage);
        self.note_reading(id);
    }

    /// The headers of an answer for `model`.
    fn headers_of(&mut self, id: Id, model: Model) -> Headers {
        let x = &self.truth[&id];
        let f = self.world.fed.get_mut(&id).unwrap();
        let mut out = unified(&[]);
        let mut put = |name: &str, value: String| out.set(&format!("{UNIFIED}{name}"), value);
        put("5h-utilization", js::to_string(x.u5h));
        put("5h-reset", seconds(x.r5h));
        put("7d-utilization", js::to_string(x.u7d));
        (f.u5h, f.r5h, f.u7d) = (Some(x.u5h), Some(whole(x.r5h)), Some(x.u7d));
        if !x.clockless7d {
            put("7d-reset", seconds(x.r7d));
            f.r7d = Some(whole(x.r7d));
        }
        if let (Model::Fable, Some(used)) = (model, x.f) {
            put("7d_oi-utilization", js::to_string(used));
            f.f = Some(used);
            if let Some(reset) = x.fr.filter(|_| !x.clockless_f) {
                put("7d_oi-reset", seconds(reset));
                f.fr = Some(whole(reset));
            }
        }
        out
    }

    /// The week of an account is known for the first time: the manager will weigh all of them again.
    fn note_reading(&mut self, id: Id) {
        if self.world.fed[&id].r7d.is_some() && self.probing.remove(&id) {
            self.requalify.insert(id);
        }
    }

    fn notice_resets(&mut self) {
        let now = self.now();
        for f in self.world.fed.values_mut() {
            if f.r5h.is_some_and(|at| now >= at) {
                if f.u5h.is_some() {
                    self.session_resets.insert(f.id);
                }
                (f.u5h, f.r5h) = (None, None);
            }
        }
    }

    // ── What answers do ──────────────────────────────────────

    /// Rolls that another step owed are found no more once something was served.
    fn settle(&mut self, c: Option<&'static str>, bucket: &str) {
        let pin = c.and_then(|c| self.world.convs.get(c)).and_then(|conv| conv.obs.get(bucket));
        for obs in [Some(&self.cur_obs), pin].into_iter().flatten() {
            obs.borrow_mut().owed.retain(|_, (_, step)| *step == self.step);
        }
    }

    fn serve(&mut self, account: &AccountRef, model: Model, burn: bool, c: Option<&'static str>) {
        self.settle(c, model.bucket());
        let id = id_of(account).unwrap();
        let state = self.world.fed[&id].state();
        self.note(&state, "success", None);
        if burn {
            let x = self.truth.get_mut(&id).unwrap();
            x.u7d = r3(x.u7d + SERVE_BURN);
            x.u5h = r3(x.u5h + SERVE_BURN_5H);
            if model == Model::Fable {
                x.f = x.f.map(|used| r3(used + SERVE_BURN));
            }
        }
        let headers = self.headers_of(id, model);
        self.m.update_quota(account.index(), &headers, Some(model.name()), Some(200));
        self.note_reading(id);
        self.m.clear_billing_rejected(account.index());
        let epoch = account.borrow().entitlement_epoch;
        self.m.clear_entitlement_denied(account, epoch);
        let f = self.world.fed.get_mut(&id).unwrap();
        f.billed_until = None;
        f.denials = 0;
    }

    fn selection(&self, tried: &AccountRef, model: Model, adv: Option<&Advised>) -> SelectionRequest {
        SelectionRequest {
            exclude: [tried.index()].into(),
            model: Some(model.name().into()),
            advisor_model: adv.map(|_| Model::Fable.name().into()),
            ..SelectionRequest::default()
        }
    }

    /// The account refuses, and the request goes to another.
    fn refuse(
        &mut self,
        account: &AccountRef,
        kind: &'static str,
        ctx: &Request,
        sighted: Option<&ObsRef>,
        edge: bool,
    ) -> Result<Option<Id>, Broken> {
        let id = id_of(account).unwrap();
        let state = self.world.fed[&id].state();
        self.note(&state, kind, Some(ctx.adv.is_some()));
        let index = account.index();
        let f = self.world.fed.get_mut(&id).unwrap();
        match kind {
            "billing" => {
                self.m.mark_billing_rejected(index, ctx.now);
                f.billed_until = Some(ctx.now + BILLING_COOLDOWN);
            }
            "entitled" => {
                let epoch = account.borrow().entitlement_epoch;
                self.m.mark_entitlement_denied(index, denial(Some(epoch)));
                self.sent_under.insert(id, epoch);
                f.denials += 1;
                let until = ctx.now + ENTITLEMENT_COOLDOWNS[f.denials.min(3) - 1];
                f.denied_until = Some(until.max(f.denied_until.unwrap_or(0.0)));
            }
            _ => {
                let refusal = AccountRefusal {
                    code: "verification_required".into(),
                    message: "Identity verification is required.".into(),
                    link: None,
                };
                self.m.mark_refused(account, &refusal);
                f.refused = true;
            }
        }
        let model = ctx.model;
        let carried = self.m.observed_generation(ctx.c, Some(model.name()));
        let adv = ctx.adv.as_ref().map(|_| advisor_routing(&self.world.fed, model, self.row));
        let mut request = self.selection(account, model, adv.as_ref());
        request.session_id = ctx.c.map(str::to_string);
        let other = self.m.get_active_account(&request);
        let to = other.as_ref().and_then(id_of);
        if !edge {
            let failover = Request { failover: Some(id), d: to, adv, ..ctx.clone() };
            (self.check)(&self.world, &Event::Request(&failover))?;
        }
        let was = self.cur;
        self.cur = self.cursor();
        if let Some(cur) = self.cur.filter(|cur| Some(*cur) != was) {
            if self.preempting() {
                self.sight(&self.cur_obs.clone(), cur);
            }
            if self.row.dist == "off" {
                if let Some(was) = was {
                    self.requalify.remove(&was);
                }
                self.probe_if_unknown(cur);
            }
        }
        if let Some(sighted) = sighted {
            sighted.borrow_mut().unsure();
        }
        if let Some(other) = &other {
            self.m.record_session(ctx.c, other.index(), Some(model.name()));
            if let Some(sighted) = sighted {
                self.sight(sighted, to.unwrap());
            }
            self.serve(other, model, true, ctx.c.filter(|_| ctx.tagged));
            self.m.confirm_stay(other, carried.as_ref(), ctx.c, Some(Provider::Anthropic));
        }
        Ok(to)
    }

    /// The choice is aimed at the account.
    fn sight(&self, obs: &ObsRef, id: Id) {
        obs.borrow_mut().first_sight(&self.world.fed[&id], &self.world.fed, self.step);
    }

    /// The manager moved to an account whose week it does not know yet.
    fn probe_if_unknown(&mut self, id: Id) {
        if self.world.fed[&id].r7d.is_none() {
            self.probing.insert(id);
        } else {
            self.probing.remove(&id);
        }
    }

    /// A 429 about the rate: the account pauses, and the request hops once.
    fn throttle(
        &mut self,
        account: &AccountRef,
        rolled_off: Option<&AccountRef>,
        ctx: &Request,
        sighted: Option<&ObsRef>,
        edge: bool,
    ) -> Result<Option<Id>, Broken> {
        let (id, model) = (id_of(account).unwrap(), ctx.model);
        let headers = self.headers_of(id, model);
        self.m.update_quota(account.index(), &headers, Some(model.name()), Some(429));
        self.note_reading(id);
        self.m.pause_account(account.index(), PAUSE_SECONDS, Some(0.0));
        self.paused_until.insert(id, ctx.now + PAUSE_SECONDS * SEC);
        let pins_before = self.m.export_affinity_state();
        let cursor_before = self.cursor();
        let adv = ctx.adv.as_ref().map(|_| advisor_routing(&self.world.fed, model, self.row));
        let mut request = self.selection(account, model, adv.as_ref());
        request.exclude.extend(rolled_off.map(AccountRef::index));
        let other = self.m.pick_alternate(&request).filter(|a| !self.m.is_paused(a.index(), ctx.now));
        let to = other.as_ref().and_then(id_of);
        if let Some(sighted) = sighted {
            sighted.borrow_mut().unsure();
        }
        if let Some(other) = &other {
            self.m.record_session(ctx.c, other.index(), Some(model.name()));
            if let Some(sighted) = sighted {
                self.sight(sighted, to.unwrap());
            }
        }
        if !edge {
            let hop = Hop {
                from: id,
                to,
                adv,
                paused_until: self.paused_until.clone(),
                rolled_off: rolled_off.and_then(id_of),
                cursor_before,
                cursor_after: self.cursor(),
                pins_before,
                pins_after: self.m.export_affinity_state(),
            };
            (self.check)(&self.world, &Event::Hop(ctx, &hop))?;
        }
        if let Some(other) = &other {
            self.serve(other, model, true, ctx.c.filter(|_| ctx.tagged));
        }
        Ok(to)
    }

    // ── Steps ────────────────────────────────────────────────

    fn who_is(&self, who: &str) -> Option<Id> {
        let current = self.m.current_index.get();
        let at = |index: i64| self.m.account(index).as_ref().and_then(id_of);
        match who {
            "cursor" => at(current),
            "under-cursor" => at(current - 1),
            "over-cursor" => at(current + 1),
            state => self.world.fed.values().find(|f| f.state().starts_with(state)).map(|f| f.id),
        }
    }

    fn play_step(&mut self, s: &Step) -> Result<(), Broken> {
        self.clock.set(s.at);
        let now = s.at;
        let id = s.who.map_or(s.id, |who| self.who_is(who));
        let asks = matches!(s.op, Op::Request | Op::Untagged | Op::Throttle | Op::Fault);
        // At the very instant a cooldown ends no rule says which side of it a request is on.
        let mut edge = false;
        let mut probed: HashMap<Id, &'static str> = HashMap::new();
        if asks {
            let fed: Vec<(Id, String, Option<f64>, bool)> = self
                .world
                .fed
                .values()
                .map(|f| (f.id, f.state(), f.denied_until.or(f.billed_until), f.refused))
                .collect();
            for (id, state, end, refused) in fed {
                let probe = match end.map(|end| now - end) {
                    Some(-1.0) => Some("end-1ms"),
                    Some(0.0) => Some("end"),
                    Some(1.0) => Some("end+1ms"),
                    _ => None,
                };
                if let Some(probe) = probe {
                    self.note(&state, &format!("request@{probe}"), None);
                    probed.insert(id, probe);
                }
                edge |= end == Some(now);
                if refused {
                    self.note("error", "request", None);
                }
            }
        }
        self.pass_time(now);
        match (s.op, id) {
            (Op::Usage, Some(id)) => {
                let x = self.truth.get_mut(&id).unwrap();
                x.u7d = s.u7d.unwrap();
                if s.f.is_some() && x.f.is_some() {
                    x.f = s.f;
                }
                let fable = self.world.fed[&id].f.is_some() || s.f.is_some();
                self.feed(id, true, fable);
            }
            (Op::Five, Some(id)) => {
                self.truth.get_mut(&id).unwrap().u5h = s.u5h.unwrap();
                self.feed(id, false, false);
            }
            (Op::Roll, Some(id)) => {
                let x = self.truth.get_mut(&id).unwrap();
                match (x.fr, s.fable && x.f.is_some()) {
                    (Some(reset), true) => (x.fr, x.f) = (Some(reset + WEEK), Some(0.0)),
                    _ => (x.r7d, x.u7d) = (x.r7d + WEEK, 0.0),
                }
                let (weekly, fable) = (self.world.fed[&id].u7d.is_some(), self.world.fed[&id].f.is_some());
                if weekly || fable {
                    self.feed(id, weekly, fable);
                }
            }
            (Op::Fault, Some(id)) => self.operator_acts(id, s.kind.unwrap()),
            (Op::Late, Some(id)) => {
                let state = self.world.fed[&id].state();
                self.note(&state, "entitled-in-flight", None);
                let epoch = self.sent_under.get(&id).copied();
                self.m.mark_entitlement_denied(self.by_id(id).index(), denial(epoch));
            }
            (Op::SignIn, Some(id)) => {
                let state = self.world.fed[&id].state();
                self.note(&state, "sign-in", None);
                let tokens = Tokens {
                    access_token: Some(format!("synthetic-{id}-{}", self.step)),
                    refresh_token: Some(format!("synthetic-r-{id}-{}", self.step)),
                    expires_at: Some(self.history.start + 30.0 * 24.0 * H),
                    ..Tokens::default()
                };
                self.m.update_account_tokens(self.by_id(id).index(), &tokens);
                self.world.fed.get_mut(&id).unwrap().refused = false;
            }
            (Op::Remove, Some(id)) => self.remove(id, s)?,
            _ if asks => self.ask(s, now, edge, &probed)?,
            _ => {}
        }
        if s.reload && self.row.routes == Some("layered") {
            self.world.routes.clone_from(&self.history.tables[1]);
            self.reloaded = true;
            self.m.set_routes(&route_table(&self.world.routes));
            self.bar();
        }
        Ok(())
    }

    /// Windows run out on their own, and what the manager was told of them with them.
    fn pass_time(&mut self, now: f64) {
        for id in self.truth.keys().copied().collect::<Vec<_>>() {
            let x = self.truth.get_mut(&id).unwrap();
            let (mut weekly, mut fable) = (false, false);
            while x.r7d <= now {
                (x.r7d, x.u7d, weekly) = (x.r7d + WEEK, 0.0, true);
            }
            while x.fr.is_some_and(|at| at <= now) {
                (x.fr, x.f, fable) = (x.fr.map(|at| at + WEEK), Some(0.0), true);
            }
            while x.r5h <= now {
                (x.r5h, x.u5h) = (x.r5h + 5.0 * H, 0.0);
            }
            let hidden = x.hidden7d;
            let f = self.world.fed.get_mut(&id).unwrap();
            let lapsed = self.lapsed.get_mut(&id).unwrap();
            let past = |at: Option<f64>| at.is_some_and(|at| now >= at);
            if past(f.billed_until) {
                f.billed_until = None;
                self.released.insert(id, "billing");
            }
            if past(f.denied_until) {
                f.denied_until = None;
                self.released.insert(id, "entitlement");
            }
            if past(f.r7d) {
                lapsed.insert("unified7d", f.r7d.unwrap());
                (f.u7d, f.r7d) = (None, None);
            }
            if past(f.fr) {
                lapsed.insert("unified7dFable", f.fr.unwrap());
                (f.f, f.fr) = (None, None);
            }
            let weekly = weekly && (f.u7d.is_some() || !hidden);
            let fable = fable && f.f.is_some();
            if weekly || fable {
                self.feed(id, weekly, fable);
            }
        }
    }

    /// Never more than half of the pool out at once.
    fn operator_acts(&mut self, id: Id, kind: &str) {
        let fed = &mut self.world.fed;
        let room = fed.values().filter(|a| a.disabled || a.cordoned).count() < fed.len() / 2;
        let index = self.m.list().iter().find(|a| id_of(a) == Some(id)).unwrap().index();
        let f = fed.get_mut(&id).unwrap();
        if kind == "disable" && (f.disabled || room) {
            f.disabled = !f.disabled;
            self.m.set_disabled(index, f.disabled);
        } else if kind == "cordon" && (f.cordoned || room) {
            f.cordoned = !f.cordoned;
            self.m.set_cordoned(index, f.cordoned);
        }
    }

    /// A request, from its selection to its answer.
    fn ask(&mut self, s: &Step, now: f64, edge: bool, probed: &HashMap<Id, &'static str>) -> Result<(), Broken> {
        let i = self.step;
        let model = s.model.unwrap();
        let bucket = model.bucket();
        let tagged = s.op != Op::Untagged;
        let c = s.c.filter(|_| tagged);
        if tagged {
            self.m.begin_session(c, None);
        }
        let mut revived = false;
        if let Some(c) = c
            && self.world.convs.get(c).is_some_and(|conv| now - conv.last_seen > KNOWN_TTL)
        {
            if self.m.session_tracker.borrow_mut().pinned_accounts(c, now).is_empty() {
                self.world.convs.shift_remove(c);
            } else {
                revived = true;
            }
        }
        self.notice_resets();
        let adv = (s.advisor && tagged && self.row.advisor_mode().is_some())
            .then(|| advisor_routing(&self.world.fed, model, self.row));
        let key = (model, adv.as_ref().is_some_and(|a| a.routed) && model != Model::Fable);
        let preempting = self.preempting();
        let none = Lapsed::new();
        let mut cur_rolled = false;
        if let Some(cur) = self.cur.filter(|_| preempting) {
            let lapsed = self.lapsed.get(&cur).unwrap_or(&none);
            let fed = &self.world.fed;
            cur_rolled = self.cur_obs.borrow_mut().rest_on(&fed[&cur], model, fed, lapsed, i);
        }
        let mut read = Reading::default();
        let mut carried_stamp = None;
        if let Some(c) = c.filter(|_| preempting)
            && let Some(conv) = self.world.convs.get_mut(c)
        {
            carried_stamp = conv.obs.get(bucket).map(|o| o.borrow().stamp);
            let pin = conv.pins.get(bucket).copied();
            if pin.is_some() {
                conv.obs.entry(bucket).or_default();
            }
            if let Some(obs) = conv.obs.get(bucket) {
                let excluded = adv.as_ref().is_some_and(|a| pin.is_some_and(|pin| a.excluded.contains(&pin)));
                let lapsed = |id: &Id| self.lapsed.get(id).unwrap_or(&none);
                read = Reading::take(&mut obs.borrow_mut(), pin, excluded, model, &self.world.fed, &lapsed, i);
            }
        }
        let uncertain = self.cur_obs.borrow().uncertain;
        let nobody: Admits = Rc::new(|_| None);
        let mut ctx = Request {
            i,
            op: s.op,
            now,
            model,
            tagged,
            c,
            revived,
            life: self.life,
            cur: self.cur,
            cur_rolled,
            cur_uncertain: uncertain || (self.row.session_reset && !self.session_resets.is_empty()),
            cur_obs_uncertain: uncertain,
            cur_before: None,
            cur_after: None,
            fam_cur: self.last_routed.get(&key).copied(),
            pin_rolled: read.rolled,
            pin_uncertain: read.uncertain,
            pin_returned: read.returned,
            pin_held: read.held,
            read_on: read.on,
            read_rolled: read.on_rolled,
            read_escaped: read.escaped,
            conv: c.and_then(|c| self.world.convs.get(c)).cloned(),
            session_resets: self.session_resets.clone(),
            requalify: self.requalify.clone(),
            released: self.released.clone(),
            reloaded: self.reloaded,
            adv,
            d: None,
            admits: nobody,
            ramp_from: Rc::new(|| None),
            failover: None,
        };
        if !edge {
            self.released.clear();
        }
        let carried = c.and_then(|c| self.m.observed_generation(Some(c), Some(model.name())));
        ctx.cur_before = self.cursor();
        let request = SelectionRequest {
            model: Some(model.name().into()),
            advisor_model: ctx.adv.as_ref().map(|_| Model::Fable.name().into()),
            session_id: c.map(str::to_string),
            ..SelectionRequest::default()
        };
        let selection = self.m.select(&request);
        self.lapsed.values_mut().for_each(Lapsed::clear);
        let account = selection.account;
        let d = account.as_ref().and_then(id_of);
        ctx.d = d;
        ctx.cur_after = self.cursor();
        if let Some(account) = &account {
            let paused = self.paused_until.get(&d.unwrap()).is_some_and(|until| *until > now);
            let (m, a) = (self.m.clone(), account.clone());
            ctx.admits = Rc::new(move |limit| (!paused).then(|| admitted(&m, &a, limit)));
            let a = account.clone();
            ctx.ramp_from = Rc::new(move || a.borrow().ramp_started_at);
        }
        if !edge {
            let held = (self.check)(&self.world, &Event::Request(&ctx))?;
            self.judge(&ctx, &held, probed);
        }
        if let Some(d) = d {
            self.last_routed.insert(key, d);
        }
        self.cur = self.cursor();
        if let Some(cur) = self.cur.filter(|cur| preempting && Some(*cur) != ctx.cur) {
            self.sight(&self.cur_obs.clone(), cur);
        }
        self.spend_resets(&ctx);

        let mut sighted = None;
        let mut to = None;
        let holds = s.hold && s.op == Op::Request && account.is_some();
        if let (Some(account), Some(d)) = (&account, d) {
            if tagged {
                self.m.record_session(c, account.index(), Some(model.name()));
            }
            let kept = ctx.conv.as_ref().is_some_and(|conv| conv.pins.values().any(|on| *on == d))
                && self.world.fed[&d].cordoned;
            if self.row.dist == "off" && !kept {
                let may_have_switched =
                    self.row.session_reset && ctx.session_resets.iter().any(|id| Some(*id) != ctx.cur);
                if let Some(cur) = ctx.cur.filter(|_| !may_have_switched) {
                    self.requalify.remove(&cur);
                }
                if Some(d) != ctx.cur || ctx.requalify.contains(&d) {
                    self.probe_if_unknown(d);
                }
            }
            if let Some(c) = c.filter(|_| preempting) {
                let known = self.world.convs.get(c).and_then(|conv| conv.obs.get(bucket)).cloned();
                let obs = known.unwrap_or_default();
                self.sight(&obs, d);
                sighted = Some(obs);
            }
            match s.op {
                Op::Throttle => {
                    to = self.throttle(account, selection.rolled_off.as_ref(), &ctx, sighted.as_ref(), edge)?;
                }
                Op::Fault => {
                    to = self.refuse(account, s.kind.unwrap(), &ctx, sighted.as_ref(), edge)?;
                    if let Some(to) = to {
                        self.last_routed.insert(key, to);
                    }
                }
                _ if holds => {
                    self.holding.push(InFlight { c: c.unwrap(), account: account.clone(), carried, model });
                }
                _ => {
                    self.serve(account, model, tagged, c);
                    if tagged {
                        self.m.confirm_stay(account, carried.as_ref(), c, Some(Provider::Anthropic));
                    }
                    if let (Some(obs), Some(stamp), Some(c)) = (&sighted, carried_stamp, c) {
                        self.stay_served(obs, d, stamp, c, bucket);
                    }
                }
            }
        }
        if tagged && !holds {
            self.m.end_session(c, None);
        }
        let pin = ctx.conv.as_ref().and_then(|conv| conv.pins.get(bucket)).copied();
        if let Some(c) = c {
            let conv = self.world.convs.entry(c).or_default();
            if let Some(d) = d {
                conv.pins.insert(bucket, to.unwrap_or(d));
                conv.pin_at.insert(bucket, now);
                if let Some(obs) = sighted {
                    conv.obs.insert(bucket, obs);
                }
                self.world.routed.get_mut(&d).unwrap().push(now);
                if let Some(to) = to {
                    self.world.routed.get_mut(&to).unwrap().push(now);
                }
            } else {
                conv.ended(now);
            }
            conv.last_seen = now;
        }
        self.out.push(Decision { i, op: s.op, model, d, to, c, pin });
        Ok(())
    }

    /// Served under the stamp it selected with: the move there is settled.
    fn stay_served(&mut self, obs: &ObsRef, d: Id, stamp: u64, c: &'static str, bucket: &'static str) {
        let mut obs = obs.borrow_mut();
        if obs.on != Some(d) || obs.stamp != stamp {
            return;
        }
        if obs.stamps.values().any(|s| *s == Some(stamp)) {
            self.pending.push(("RO-settle".into(), Shown::Returned(c, bucket)));
        }
        if obs.stamps.values().any(|s| s.is_some_and(|s| s < stamp)) {
            self.pending.push(("RO-later-stamp".into(), Shown::HeldOnReturn(c, bucket)));
        }
        obs.settle_move(stamp);
    }

    /// The 5-hour resets this request could act on are spent.
    fn spend_resets(&mut self, ctx: &Request) {
        if !self.ex.enabled {
            self.session_resets.clear();
            return;
        }
        let both = ctx.adv.as_ref().is_some_and(|adv| adv.routed && !adv.both.is_empty());
        let usable = |id: &Id| {
            let a = &self.world.fed[id];
            a.unavailable(Some(ctx.model), &self.row.threshold).is_none()
                && !ctx.adv.as_ref().is_some_and(|adv| adv.excluded.contains(id))
                && (!both || a.serves_advisor(&self.row.threshold))
        };
        if ctx.cur.as_ref().is_some_and(usable) {
            self.session_resets.retain(|id| !usable(id));
        }
    }

    /// Transitions this request shows to have been taken.
    fn judge(&mut self, ctx: &Request, held: &Held, probed: &HashMap<Id, &'static str>) {
        let here = |c: &str, bucket: &str| ctx.c == Some(c) && ctx.model.bucket() == bucket;
        let taken = &mut *self.taken;
        self.pending.retain(|(key, shown)| {
            let done = match shown {
                Shown::Hold { by, id, at_probe } => {
                    held.contains(by) && (!at_probe || probed.get(id) == Some(&"end-1ms"))
                }
                Shown::CursorRolls(on) => held.contains("O25") && ctx.cur == Some(*on) && ctx.cur_rolled,
                Shown::CursorOn(owed) => held.contains("O25") && ctx.cur.is_some_and(|cur| owed.contains(&cur)),
                Shown::PinRolls(c, bucket) => held.contains("O15") && here(c, bucket),
                Shown::Returned(c, bucket) => held.contains("O28") && ctx.pin_returned && here(c, bucket),
                Shown::HeldOnReturn(c, bucket) => held.contains("O28") && ctx.pin_held && here(c, bucket),
            };
            if done {
                taken.insert(key.clone());
            }
            !done
        });
    }

    // ── A removal ────────────────────────────────────────────

    fn named(&self, cursors: impl IntoIterator<Item = (String, i64)>) -> Named {
        let name = |index: i64| self.m.account(index).as_ref().and_then(id_of);
        cursors.into_iter().filter_map(|(key, index)| Some((key, name(index)?))).collect()
    }

    fn cursors(&self) -> [Named; 2] {
        let providers = self.m.provider_cursors.borrow().iter().map(|(p, i)| (p.to_string(), *i)).collect::<Vec<_>>();
        [self.named(self.m.route_cursors.borrow().clone()), self.named(providers)]
    }

    fn quotas(&self) -> IndexMap<Id, Quota> {
        self.m.list().iter().map(|a| (id_of(a).unwrap(), a.borrow().quota.clone())).collect()
    }

    fn remove(&mut self, id: Id, s: &Step) -> Result<(), Broken> {
        let account = self.by_id(id);
        let index = account.index();
        let before = self.cur;
        let headers = self.headers_of(id, s.model.unwrap_or(Model::Opus));
        let pin_on = self.m.list().into_iter().filter(|a| match s.pin {
            Some("remove-at") => *a == account,
            Some("remove-above") => a.index() < index,
            _ => a.index() > index,
        });
        let pinned = pin_on.into_iter().find(|a| self.m.set_route_pin("fable", a.index()).is_ok());
        let pinned = pinned.as_ref().and_then(id_of);
        let [routes, providers] = self.cursors();
        let pins_before = self.m.export_affinity_state();
        self.note_removal(id, index, pinned);

        self.m.remove_account(index);
        let kept = self.quotas();
        let (answered, holding) =
            std::mem::take(&mut self.holding).into_iter().partition::<Vec<_>, _>(|r| r.account == account);
        self.holding = holding;
        // The answers of requests that were on their way to it reach nobody.
        let gone = account.index();
        for _ in &answered {
            self.m.release(gone, true);
            self.m.clear_billing_rejected(gone);
        }
        self.m.update_quota(gone, &headers, s.model.map(Model::name), Some(200));
        for r in &answered {
            self.m.clear_routing_failed(gone);
            self.m.clear_credential_rejected(gone);
            self.m.clear_rate_limited(gone);
            self.m.confirm_stay(&r.account, r.carried.as_ref(), Some(r.c), Some(Provider::Anthropic));
            self.m.update_usage(gone, 1.0, 1.0);
            let usage = json!({"input_tokens": 1, "output_tokens": 1});
            self.m.record_token_usage(gone, Some(r.c), Some(r.model.name()), &usage);
            self.m.end_activity(gone);
            self.m.end_session(Some(r.c), None);
            self.taken.insert(note_key("removal", "in-flight", "remove-at", None));
        }
        self.forget(id, &answered);
        self.cur = if before == Some(id) { self.cursor() } else { before };
        let held = unnamed(&self.cur_obs, id);
        self.cur_obs = held.clone().unwrap_or_default();
        if self.preempting() && before == Some(id) {
            let nameless = held.is_some_and(|obs| obs.borrow().on.is_none());
            let mut obs = self.cur_obs.borrow_mut();
            let mut back = false;
            if let Some(cur) = self.cur.filter(|_| nameless) {
                let fed = &self.world.fed;
                back = obs.hand_back(&fed[&cur], fed, self.step);
                if !back {
                    obs.first_sight(&fed[&cur], fed, self.step);
                }
            }
            obs.uncertain |= !back;
        }
        let [routes_after, providers_after] = self.cursors();
        let removal = Removal {
            removed: id,
            cursor_before: before,
            cursor_after: self.cursor(),
            kept,
            after: self.quotas(),
            cursors: [("route", routes, routes_after), ("provider", providers, providers_after)],
            pinned,
            pin_after: self.m.get_route_pin("fable").filter(|_| pinned.is_some()).as_ref().and_then(id_of),
            pins_before,
            pins_after: self.m.export_affinity_state(),
            left: self.m.list().len(),
        };
        (self.check)(&self.world, &Event::Removal(&removal))?;
        if pinned.is_some() {
            self.m.clear_route_pin("fable");
        }
        Ok(())
    }

    /// Which rows of the removal table this one takes, now or once a later request shows it.
    fn note_removal(&mut self, id: Id, index: i64, pinned: Option<Id>) {
        let at = |i: i64| match index.cmp(&i) {
            std::cmp::Ordering::Less => "remove-below",
            std::cmp::Ordering::Equal => "remove-at",
            std::cmp::Ordering::Greater => "remove-above",
        };
        let index_of = |id: Id| self.by_id(id).index();
        let mut notes = vec![("cursor", at(self.m.current_index.get()))];
        notes.extend(self.m.route_cursors.borrow().values().map(|i| ("route-cursor", at(*i))));
        notes.extend(self.m.provider_cursors.borrow().values().map(|i| ("provider-cursor", at(*i))));
        notes.extend(pinned.map(|id| ("route-pin", at(index_of(id)))));
        let pins = self.world.convs.values().flat_map(|conv| conv.pins.values());
        notes.extend(pins.map(|id| ("session-pin", at(index_of(*id)))));
        let read = |f: &&Fed| f.u7d.is_some() || f.u5h.is_some() || f.f.is_some() || f.id == id;
        notes.extend(self.world.fed.values().filter(read).map(|f| ("quota-reading", at(index_of(f.id)))));

        let mut pending = Vec::new();
        for f in self.world.fed.values() {
            let state = f.state();
            let by = match state.as_str() {
                _ if f.id == id => "R1",
                "free" => "R1",
                "error" => "H3",
                "billed" => "H1",
                _ => "H2",
            };
            let event = if f.id == id { "remove-self" } else { "remove-other" };
            let at_probe = by == "H1" || by == "H2";
            pending.push((note_key("hold", &state, event, None), Shown::Hold { by, id: f.id, at_probe }));
        }
        let obs = self.cur_obs.borrow();
        if let Some(on) = obs.on.filter(|_| self.preempting()) {
            match at(index_of(on)) {
                "remove-at" => notes.push(("rollover-reading", "remove-at")),
                at => pending.push((note_key("removal", "rollover-reading", at, None), Shown::CursorRolls(on))),
            }
        }
        if obs.on == Some(id) && !obs.owed.is_empty() {
            let owed = obs.owed.keys().copied().collect();
            pending.push((note_key("removal", "held-roll", "remove-at", None), Shown::CursorOn(owed)));
        }
        for (c, conv) in &self.world.convs {
            for (bucket, obs) in &conv.obs {
                if obs.borrow().on == Some(id) && !obs.borrow().owed.is_empty() {
                    let key = note_key("removal", "pin-held-roll", "remove-at", None);
                    pending.push((key, Shown::PinRolls(c, bucket)));
                }
            }
        }
        drop(obs);
        self.pending.extend(pending);
        self.taken.extend(notes.into_iter().map(|(state, event)| note_key("removal", state, event, None)));
    }

    /// The account is gone from everything the model remembers.
    fn forget(&mut self, id: Id, answered: &[InFlight]) {
        let now = self.now();
        self.gone.insert(id);
        self.truth.shift_remove(&id);
        self.world.fed.shift_remove(&id);
        self.lapsed.remove(&id);
        self.paused_until.remove(&id);
        self.released.shift_remove(&id);
        self.session_resets.shift_remove(&id);
        self.requalify.remove(&id);
        self.probing.remove(&id);
        self.last_routed.retain(|_, on| *on != id);
        self.bar();
        for conv in self.world.convs.values_mut() {
            let lost: Vec<&str> = conv.pins.iter().filter(|(_, on)| **on == id).map(|(b, _)| *b).collect();
            for bucket in lost {
                conv.pins.shift_remove(bucket);
                conv.pin_at.shift_remove(bucket);
            }
            conv.obs = std::mem::take(&mut conv.obs)
                .into_iter()
                .filter_map(|(bucket, obs)| Some((bucket, unnamed(&obs, id)?)))
                .collect();
        }
        for r in answered {
            self.world.convs[r.c].ended(now);
        }
    }

    // ── A restart ────────────────────────────────────────────

    fn restart(&mut self) -> Result<(), Broken> {
        let now = self.now();
        let round_trip = |v: Value| js::parse(&js::stringify(&v)).unwrap();
        let quota = round_trip(self.m.export_quota_state());
        let before = round_trip(self.m.export_affinity_state());
        let next = self.manager(true);
        next.restore_quota_state(&quota);
        self.notice_resets();
        if !self.ex.enabled {
            self.session_resets.clear();
        }
        if self.row.persist {
            next.restore_affinity_state(&before);
        }
        next.select_active_account();
        self.lapsed.values_mut().for_each(Lapsed::clear);
        self.m = next;
        let first = self.cursor();
        let mut obs = Obs { on: first, ..Obs::default() };
        if let Some(first) = first
            && self.world.fed.values().any(|a| a.startable(&self.row.threshold))
        {
            obs.windows = self.world.fed[&first].windows();
        }
        self.cur_obs = Rc::new(RefCell::new(obs));
        let after = self.m.export_affinity_state();
        (self.check)(&self.world, &Event::Restart { before: &before, after: &after })?;
        self.life += 1;
        self.pending.clear();
        self.cur = first;
        self.last_routed.clear();
        self.paused_until.clear();
        self.requalify.clear();
        self.probing = self.world.fed.keys().copied().collect();
        // Load is saved by the minute, stamped at its end.
        let persist = self.row.persist;
        for (id, times) in &mut self.world.routed {
            times.retain(|at| persist && self.world.fed.contains_key(id) && now - at <= LOAD_WINDOW);
            times.iter_mut().for_each(|at| *at = (((*at / MIN).floor() + 1.0) * MIN - 1.0).min(now));
        }
        if !persist {
            self.world.convs.clear();
        }
        self.world.convs.retain(|_, conv| now - conv.last_seen <= KNOWN_TTL);
        let preempting = self.preempting();
        for conv in self.world.convs.values_mut() {
            // Only the reading of the pin's own account is saved, and no roll held for another.
            let pins = &conv.pins;
            conv.obs = std::mem::take(&mut conv.obs)
                .into_iter()
                .filter(|(bucket, obs)| {
                    preempting && obs.borrow().on.is_some() && obs.borrow().on.as_ref() == pins.get(bucket)
                })
                .map(|(bucket, obs)| {
                    let o = obs.borrow();
                    let kept = Obs {
                        on: o.on,
                        windows: o.windows.clone(),
                        stale: o.stale.clone(),
                        uncertain: o.uncertain,
                        handed: o.handed.clone(),
                        ..Obs::default()
                    };
                    (bucket, Rc::new(RefCell::new(kept)))
                })
                .collect();
        }
        Ok(())
    }
}

impl Conv {
    /// Its last request ended: the newest pin is as fresh as the end.
    fn ended(&mut self, now: f64) {
        let mut newest: Option<(&'static str, f64)> = None;
        for (bucket, at) in &self.pin_at {
            if newest.is_none_or(|(_, last)| *at > last) {
                newest = Some((bucket, *at));
            }
        }
        if let Some((bucket, _)) = newest {
            self.pin_at.insert(bucket, now);
        }
        self.last_seen = now;
    }
}

/// The reading of a pin as a request finds it.
#[derive(Default)]
struct Reading {
    rolled: bool,
    uncertain: bool,
    returned: bool,
    held: bool,
    on: Option<Id>,
    on_rolled: bool,
    escaped: HashSet<Id>,
}

impl Reading {
    fn take<'a>(
        obs: &mut Obs,
        pin: Option<Id>,
        excluded: bool,
        model: Model,
        fed: &Fleet,
        lapsed: &dyn Fn(&Id) -> &'a Lapsed,
        step: i64,
    ) -> Self {
        let mut read = Self::default();
        if let Some(pin) = pin {
            if !excluded {
                read.rolled = obs.rest_on(&fed[&pin], model, fed, lapsed(&pin), step);
            }
            read.returned = obs.returned && obs.on == Some(pin);
            read.held = obs.restored_rolled(&fed[&pin], model);
        }
        read.uncertain = obs.uncertain;
        read.on = obs.on;
        read.escaped.clone_from(&obs.escaped);
        if let Some(on) = obs.on.map(|id| &fed[&id])
            && obs.rolled_since(on, model)
        {
            if obs.stale.contains(on.governing(model).window) {
                read.uncertain = true;
            } else {
                read.on_rolled = true;
            }
        }
        read
    }
}

/// The reading without the removed account; `None` when nothing is left of it.
fn unnamed(obs: &ObsRef, id: Id) -> Option<ObsRef> {
    let mut o = obs.borrow_mut();
    o.unsure();
    o.escaped.remove(&id);
    o.owed.shift_remove(&id);
    o.stamps.shift_remove(&id);
    if o.on != Some(id) {
        return Some(obs.clone());
    }
    let left = !o.escaped.is_empty() || o.uncertain;
    left.then(|| {
        Rc::new(RefCell::new(Obs {
            escaped: o.escaped.clone(),
            uncertain: o.uncertain,
            owed: o.owed.clone(),
            stamps: o.stamps.clone(),
            stamp: o.stamp,
            ..Obs::default()
        }))
    })
}

fn denial(epoch: Option<u64>) -> EntitlementRefusal {
    EntitlementRefusal { detail: Some(DENIAL.into()), epoch, seconds: None }
}

pub(super) fn id_of(account: &AccountRef) -> Option<Id> {
    account.borrow().id.as_deref().and_then(|id| id.chars().next())
}

/// How many requests the account takes at once, up to `limit`; they are given back.
fn admitted(m: &AccountManager, account: &AccountRef, limit: usize) -> usize {
    let index = account.index();
    let taken = (0..limit).take_while(|_| m.admit(index, || false).now_or_never() == Some(true)).count();
    for _ in 0..taken {
        m.release(index, false);
    }
    taken
}
