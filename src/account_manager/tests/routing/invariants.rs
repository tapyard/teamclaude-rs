//! What the documentation promises of every request (`test-helpers/routing-invariants.js`). The sentence behind each rule
//! is in `tests/fixtures/routing-tables.json`, under its id.
//!
//! A check answers `None` when it does not apply, `Some(Err(…))` when the promise is broken. Where a number is on the edge
//! of a band the model does not judge.

use super::*;

const EPS: f64 = 1e-9;
const SOFT_MARGIN: f64 = 0.15;

type Verdict = Option<Result<(), String>>;

fn holds() -> Verdict {
    Some(Ok(()))
}

fn broken(why: String) -> Verdict {
    Some(Err(why))
}

/// `Some(Ok)` or the reason.
fn judged(good: bool, why: impl FnOnce() -> String) -> Verdict {
    Some(if good { Ok(()) } else { Err(why()) })
}

pub(super) struct Invariant {
    pub id: &'static str,
    /// A known gap between the documentation and the sample: counted, not failed.
    pub gap: bool,
    /// It has to apply in at least this share of the runs.
    pub run_floor: Option<f64>,
    pub holds: fn(&Row) -> bool,
}

fn dist_on(row: &Row) -> bool {
    row.dist != "off"
}

fn preempts(row: &Row) -> bool {
    let ex = row.expiry();
    ex.enabled && ex.preempt
}

fn always(_: &Row) -> bool {
    true
}

pub(super) fn catalog() -> Vec<Invariant> {
    let rule = |id, holds: fn(&Row) -> bool| Invariant { id, gap: false, run_floor: None, holds };
    let floor = |id, run_floor, holds: fn(&Row) -> bool| Invariant { run_floor: Some(run_floor), ..rule(id, holds) };
    let gap = |id, holds: fn(&Row) -> bool| Invariant { gap: true, ..rule(id, holds) };
    let layered: fn(&Row) -> bool = |r| r.routes == Some("layered");
    let advising: fn(&Row) -> bool = |r| r.advisor_mode().is_some();
    let pins_preempt: fn(&Row) -> bool = |r| dist_on(r) && preempts(r);
    let reclaims: fn(&Row) -> bool = |r| r.expiry().enabled && r.expiry().reclaim_hours > 0.0;
    vec![
        rule("R1", always),
        rule("R2", always),
        rule("R3", always),
        rule("H1", always),
        rule("H2", always),
        rule("H3", always),
        rule("H4", always),
        rule("H5", always),
        rule("U1", always),
        rule("O19", layered),
        rule("O20", layered),
        rule("O21", layered),
        rule("O22", |r| r.advisor_mode() == Some("strict")),
        rule("O23", advising),
        rule("O24", advising),
        rule("U2", always),
        rule("O14", dist_on),
        rule("U3", always),
        rule("U5", |r| r.persist),
        rule("U6", |r| !r.persist),
        rule("O1", dist_on),
        rule("O28", pins_preempt),
        rule("O15", pins_preempt),
        rule("O25", |r| !dist_on(r) && preempts(r)),
        rule("O13", |r| !dist_on(r)),
        floor("O13b", 0.5, |r| !dist_on(r) && r.session_reset && !r.soonest && !r.expiry().enabled),
        rule("O2", |r| !dist_on(r)),
        rule("O3", |r| r.expiry().enabled),
        rule("O5", |r| r.dist == "even"),
        rule("O6", |r| r.dist == "load"),
        floor("O29", 0.2, |r| matches!(r.dist, "even" | "load") && preempts(r) && r.expiry().reclaim_hours <= 0.0),
        rule("O27", always),
        rule("O7", |r| r.dist == "adaptive"),
        rule("O8", |r| r.dist.starts_with("adaptive-pressure")),
        rule("O10", |r| r.dist == "adaptive-pressure-soft"),
        rule("O11", reclaims),
        rule("O12", |r| !dist_on(r) && r.soonest),
        rule("O16", |r| !dist_on(r) && !r.soonest && !r.expiry().enabled),
        rule("O17", always),
        rule("O18", dist_on),
        gap("G1", dist_on),
        rule("O26", pins_preempt),
        gap("G6", pins_preempt),
        gap("G7", |r| dist_on(r) && preempts(r) && r.expiry().reclaim_hours > 0.0),
        gap("G4", always),
    ]
}

/// How a conversation's request is placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// The model does not tell.
    None,
    Untagged,
    Placement,
    /// It is on a cordoned account.
    Cordon(Id),
    /// Its account's week rolled over.
    Rolled(Id),
    Pin(Id),
}

/// One request, seen against the pool as it is.
pub(super) struct View<'a> {
    pub ctx: &'a Request,
    pub world: &'a World,
    pub row: &'a Row,
    pub ex: Expiry,
    /// The accounts that can serve.
    pub av: Vec<&'a Fed>,
    pub top: f64,
    pub band: Band,
    /// Those near their 5-hour wall, and the rest with its band.
    pub soft: HashSet<Id>,
    pub av_soft: Vec<&'a Fed>,
    pub band_soft: Band,
    pub pins: Vec<Id>,
    pub p: Option<Id>,
    pub kind: Kind,
}

fn ids<'a>(accounts: impl IntoIterator<Item = &'a &'a Fed>) -> String {
    accounts.into_iter().map(|a| a.id).collect()
}

impl<'a> View<'a> {
    pub fn new(ctx: &'a Request, world: &'a World, row: &'a Row) -> Self {
        let mut v = Self {
            ctx,
            world,
            row,
            ex: row.expiry(),
            av: Vec::new(),
            top: f64::INFINITY,
            band: Band::default(),
            soft: HashSet::new(),
            av_soft: Vec::new(),
            band_soft: Band::default(),
            pins: ctx.conv.iter().flat_map(|conv| conv.pins.values().copied()).collect(),
            p: ctx.conv.as_ref().and_then(|conv| conv.pins.get(ctx.model.bucket())).copied(),
            kind: Kind::None,
        };
        v.av = world.fed.values().filter(|a| v.reason(a).is_none()).collect();
        v.top = top_of(&v.av);
        v.band = band(&v.av, ctx.model, ctx.now, &v.ex);
        v.soft = v.soft_of(&v.av);
        v.av_soft = v.av.iter().copied().filter(|a| !v.soft.contains(&a.id)).collect();
        v.band_soft = if v.soft.is_empty() { v.band.clone() } else { band(&v.av_soft, ctx.model, ctx.now, &v.ex) };
        v.kind = v.classify();
        v
    }

    fn fed(&self, id: Id) -> &'a Fed {
        &self.world.fed[&id]
    }

    fn advised_off(&self, id: Id) -> bool {
        self.ctx.adv.as_ref().is_some_and(|adv| adv.excluded.contains(&id))
    }

    pub fn reason(&self, a: &Fed) -> Option<&'static str> {
        let own = a.unavailable(Some(self.ctx.model), &self.row.threshold);
        own.or_else(|| self.advised_off(a.id).then_some("advisor-capped"))
    }

    pub fn outranked(&self, a: &Fed) -> bool {
        self.av.iter().any(|b| b.priority < a.priority)
    }

    fn soft_of(&self, av: &[&Fed]) -> HashSet<Id> {
        if self.row.dist != "adaptive-pressure-soft" {
            return HashSet::new();
        }
        let top = top_of(av);
        let tier: Vec<_> = av.iter().filter(|a| a.priority == top).collect();
        let over: HashSet<Id> = tier
            .iter()
            .filter(|a| {
                let limit = cap_of(&a.max_usage, "unified5h").unwrap_or(1.0).min(1.0) - SOFT_MARGIN;
                a.live_five_hour(self.ctx.now).is_some_and(|used| used >= limit)
            })
            .map(|a| a.id)
            .collect();
        if over.len() < tier.len() { over } else { HashSet::new() }
    }

    fn classify(&self) -> Kind {
        let ctx = self.ctx;
        if !dist_on(self.row) {
            return Kind::None;
        }
        if !ctx.tagged {
            return Kind::Untagged;
        }
        if ctx.conv.is_none() {
            return Kind::Placement;
        }
        let preempting = self.ex.enabled && self.ex.preempt;
        let mut others: Vec<Id> = Vec::new();
        for id in &self.pins {
            if Some(*id) != self.p && !others.contains(id) {
                others.push(*id);
            }
        }
        if self.world.fed.values().any(|a| a.cordoned) {
            let keeps = match self.p {
                Some(p) => vec![p],
                None if others.iter().any(|id| !self.fed(*id).cordoned) => Vec::new(),
                None => others.clone(),
            };
            for id in keeps {
                let a = self.fed(id);
                if !a.cordoned || self.reason(a) != Some("cordoned") {
                    continue;
                }
                if preempting && Some(id) == ctx.read_on && ctx.read_rolled {
                    return Kind::None;
                }
                if !self.outranked(a) {
                    return Kind::Cordon(id);
                }
            }
        }
        for id in self.p.into_iter().chain(others) {
            let a = self.fed(id);
            if self.reason(a).is_some() {
                continue;
            }
            if preempting && ctx.pin_uncertain && ctx.read_escaped.contains(&id) {
                return Kind::None;
            }
            if preempting && Some(id) == ctx.read_on && (ctx.read_rolled || ctx.pin_uncertain) {
                return if ctx.pin_uncertain { Kind::None } else { Kind::Rolled(id) };
            }
            if !self.outranked(a) {
                return Kind::Pin(id);
            }
        }
        Kind::Placement
    }

    fn ranking_deadline(&self, a: &Fed, model: Option<Model>) -> Option<f64> {
        let family = a.fr.filter(|_| model == Some(Model::Fable));
        let weekly = if self.ex.enabled { a.governing(model.unwrap_or(Model::Opus)).reset } else { family.or(a.r7d) };
        a.deadline(weekly, self.ctx.now)
    }

    /// The accounts whose 5-hour reset takes the traffic off `c`.
    fn switch_takers(&self, c: &Fed) -> Vec<&'a Fed> {
        let Some(mine) = self.ranking_deadline(c, None) else { return Vec::new() };
        let resets = self.ctx.session_resets.iter().map(|id| self.fed(*id));
        resets
            .filter(|a| {
                a.id != c.id
                    && a.unavailable(None, &self.row.threshold).is_none()
                    && a.priority <= c.priority
                    && self.ranking_deadline(a, None).unwrap_or(f64::INFINITY) < mine
            })
            .collect()
    }

    /// `None` on the edge of the band.
    pub fn in_band(&self, b: &Band, a: &Fed) -> Option<bool> {
        let Some(floor) = b.floor else { return Some(b.ids.contains(&a.id)) };
        let pressure = match a.pressure(self.ctx.model, self.ctx.now) {
            ModelPressure::Known(x) => Some(x),
            ModelPressure::Absent(_) => None,
        };
        if b.ids.contains(&a.id) {
            let clear = pressure.is_none_or(|p| p >= floor * (1.0 + EPS));
            let alone = || b.known.iter().filter(|x| **x > b.max * (1.0 - EPS)).count() == 1;
            return (clear || (pressure == Some(b.max) && alone())).then_some(true);
        }
        if pressure.is_some_and(|p| p > floor * (1.0 - EPS)) { None } else { Some(false) }
    }

    fn here(&self, a: &Fed) -> Option<bool> {
        self.in_band(&self.band, a)
    }

    fn band_edge(&self) -> bool {
        self.av.iter().any(|a| self.here(a).is_none())
    }

    fn banded(&self) -> Vec<&'a Fed> {
        self.av.iter().copied().filter(|a| self.band.ids.contains(&a.id)).collect()
    }

    fn load(&self, id: Id) -> f64 {
        active_on(&self.world.convs, id, self.ctx.now, self.ctx.c)
    }

    /// The key of even or load placement.
    fn placement_key(&self, a: &Fed) -> Vec<f64> {
        let load = self.load(a.id);
        if self.row.dist == "load" { vec![recent_on(&self.world.routed, a.id, self.ctx.now), load] } else { vec![load] }
    }

    /// Whether the request went to a least one by `key`, nearly spent accounts behind the others.
    fn least(&self, candidates: &[&Fed], key: impl Fn(&Fed) -> Vec<f64>) -> Verdict {
        if candidates.is_empty() {
            return None;
        }
        let top = top_of(candidates);
        let spent = held_off(candidates, self.ctx.model, self.ctx.now, &self.ex);
        let keys: Vec<(Id, Vec<f64>)> = candidates
            .iter()
            .filter(|a| a.priority == top)
            .map(|a| (a.id, [vec![f64::from(u8::from(spent.contains(&a.id)))], key(a)].concat()))
            .collect();
        let best = keys.iter().map(|(_, k)| k).min_by(|a, b| a.partial_cmp(b).unwrap()).unwrap();
        let mine = keys.iter().find(|(id, _)| Some(*id) == self.ctx.d).map(|(_, k)| k);
        judged(mine == Some(best), || format!("{:?} has key {mine:?}, best is {best:?} of {keys:?}", self.ctx.d))
    }

    fn adaptive_tier(&self, candidates: &[&'a Fed]) -> Vec<&'a Fed> {
        let top = top_of(candidates);
        let ranked: Vec<&Fed> = candidates.iter().copied().filter(|a| a.priority == top).collect();
        let spent = held_off(&ranked, self.ctx.model, self.ctx.now, &self.ex);
        let above: Vec<&Fed> = ranked.iter().copied().filter(|a| !spent.contains(&a.id)).collect();
        if above.is_empty() { ranked } else { above }
    }

    fn placement_pressure(&self, a: &Fed) -> f64 {
        let (model, now) = (self.ctx.model, self.ctx.now);
        let fresh = || {
            let cap = |bucket| cap_of(&a.max_usage, bucket).unwrap_or(1.0);
            let room = cap("unified7d").min(cap(model.bucket())).clamp(0.0, 1.0);
            room / ((a.deadline(Some(now + WEEK), now).unwrap() - now) / 1000.0)
        };
        match a.pressure(model, now) {
            ModelPressure::Known(x) => {
                let ahead = a.deadline(a.governing(model).reset, now).is_some_and(|at| at > now);
                if x > 0.0 || ahead { x } else { fresh() }
            }
            ModelPressure::Absent(bound) => bound.unwrap_or_else(fresh),
        }
    }

    fn five_hour_factor(&self, a: &Fed) -> f64 {
        let Some(used) = a.live_five_hour(self.ctx.now) else { return 1.0 };
        let cap = cap_of(&a.max_usage, "unified5h").unwrap_or(f64::INFINITY);
        let limit = cap.min(threshold_of(&self.row.threshold, "unified5h"));
        if limit > 0.0 { ((limit - used) / limit).clamp(0.0, 1.0) } else { 0.0 }
    }

    /// Why a pin on `q` may not be reclaimed onto `a`, empty when it may; `None` when the model cannot tell.
    pub fn reclaimable(&self, q: &Fed, a: &Fed) -> Option<&'static str> {
        let now = self.ctx.now;
        if !self.here(a)? {
            return Some("not in the band");
        }
        if matches!(a.pressure(self.ctx.model, now), ModelPressure::Absent(_)) {
            return Some("no measured pressure");
        }
        if a.priority != q.priority {
            return Some("another priority");
        }
        if self.soft.contains(&a.id) {
            return Some("held off by fiveHourSoftMargin");
        }
        let deadline = |a: &Fed| self.ranking_deadline(a, Some(self.ctx.model)).filter(|at| *at > now);
        let Some(at) = deadline(a) else { return Some("no deadline ahead") };
        if at - now > self.ex.reclaim_hours * H {
            return Some("deadline outside the window");
        }
        if deadline(q).is_some_and(|own| own <= at) {
            return Some("deadline not sooner than the pin's");
        }
        if !self.ex.across && (a.org.is_none() || a.org != q.org) {
            return Some("not known to share an organization");
        }
        Some("")
    }

    /// The chosen account is in the set, or keeps the conversation it has although it is cordoned.
    fn took_one_of(&self, set: &[Id], needs_advisor: bool) -> bool {
        let Some(d) = self.ctx.d else { return false };
        let a = self.fed(d);
        set.contains(&d)
            || (self.pins.contains(&d)
                && self.reason(a) == Some("cordoned")
                && (!needs_advisor || a.serves_advisor(&self.row.threshold)))
    }

    /// A pin that was available, and was left over a roll.
    fn roll_move(&self) -> Option<(Id, &'a Fed, String)> {
        let ctx = self.ctx;
        let p = self.p.filter(|p| ctx.op == Op::Request && ctx.d.is_some() && ctx.d != Some(*p))?;
        let a = self.fed(p);
        if self.reason(a).is_some() || self.outranked(a) || !(ctx.pin_rolled || ctx.pin_uncertain) {
            return None;
        }
        Some((p, a, format!("{}|{:?}|{:?}|{p}|{:?}", ctx.life, ctx.c, ctx.model, a.governing(ctx.model).reset)))
    }

    fn reclaim_shaped(&self, a: &Fed) -> bool {
        self.ex.reclaim_hours > 0.0
            && !self.ctx.pin_rolled
            && self.here(a) == Some(false)
            && self.reclaimable(a, self.fed(self.ctx.d.unwrap())) == Some("")
    }

    fn other_resets(&self, a: &Fed) -> String {
        let own = a.governing(self.ctx.model).window;
        let others = [("unified7d", a.r7d), ("unified7dFable", a.fr)];
        others.iter().filter(|(w, _)| *w != own).map(|(w, at)| format!("{w}={at:?}")).collect()
    }
}

/// The pins of a saved state, by conversation.
fn pins_of(state: &Value) -> IndexMap<String, IndexMap<String, String>> {
    let text = |v: &Value| v.as_str().unwrap().to_string();
    let sessions = state["sessions"].as_array().into_iter().flatten();
    sessions
        .map(|s| {
            let pins = s["pins"].as_array().unwrap().iter();
            (text(&s["key"]), pins.map(|p| (text(&p["bucket"]), text(&p["account"]["id"]))).collect())
        })
        .collect()
}

/// What the rules remember between requests.
#[derive(Default)]
pub(super) struct Judge {
    removed: HashSet<Id>,
    hand_backs: HashMap<String, usize>,
    reheld: HashMap<String, usize>,
    reclaimed: HashMap<String, usize>,
    others_at_first: HashMap<String, String>,
}

fn count(times: &mut HashMap<String, usize>, key: &str) -> usize {
    let n = times.entry(key.into()).or_default();
    *n += 1;
    *n
}

impl Judge {
    /// Ask one rule about an event; `v` is the view of a request.
    pub fn check(&mut self, id: &str, world: &World, event: &Event<'_>, row: &Row, v: Option<&View<'_>>) -> Verdict {
        match event {
            Event::Removal(r) => match id {
                "R1" => {
                    self.removed.insert(r.removed);
                    None
                }
                "R2" => {
                    let moved: String =
                        r.after.iter().filter(|(id, q)| r.kept.get(*id) != Some(*q)).map(|(id, _)| *id).collect();
                    judged(moved.is_empty(), || {
                        format!("a response {} served before its removal changed the readings of {moved}", r.removed)
                    })
                }
                "R3" => Some(removal_keeps_pointers(r)),
                _ => None,
            },
            Event::Restart { before, after } => {
                let (before, after) = (pins_of(before), pins_of(after));
                match id {
                    "U5" if !before.is_empty() => {
                        let lost = before
                            .iter()
                            .find(|(c, pins)| !pins.is_empty() && after.get(*c).is_none_or(|kept| kept != *pins));
                        judged(lost.is_none(), || format!("{lost:?} is not what the restart kept: {after:?}"))
                    }
                    "U6" => {
                        if after.values().any(|pins| !pins.is_empty()) {
                            return broken(format!("pins were kept across a restart: {after:?}"));
                        }
                        if before.is_empty() { None } else { holds() }
                    }
                    _ => None,
                }
            }
            Event::Hop(ctx, hop) => match id {
                "R1" if !self.removed.is_empty() => {
                    let to = hop.to.filter(|to| self.removed.contains(to));
                    judged(to.is_none(), || format!("the request went to {to:?}, removed from the fleet"))
                }
                "O17" => Some(hop_goes_right(world, ctx, hop, row)),
                "O18" => Some(hop_moves_one_pin(ctx, hop)),
                "G4" if hop.to.is_none() => {
                    let open = hop_candidates(world, ctx, hop, row);
                    let open: String = open.iter().filter(|a| !hop.paused(a.id, ctx.now)).map(|a| a.id).collect();
                    judged(open.is_empty(), || {
                        format!("a 429 on {} took no hop while {open} were idle and unpaused", hop.from)
                    })
                }
                _ => None,
            },
            Event::Request(ctx) => self.request(id, ctx, v.unwrap()),
        }
    }

    fn request(&mut self, id: &str, ctx: &Request, v: &View<'_>) -> Verdict {
        let row = v.row;
        let fed = |id: Id| v.fed(id);
        let d = ctx.d;
        // Rules that hold for a second selection too.
        match id {
            "R1" if !self.removed.is_empty() => {
                return judged(d.is_none_or(|d| !self.removed.contains(&d)), || {
                    format!("the request went to {d:?}, removed from the fleet")
                });
            }
            "H1" | "H2" | "H3" => {
                let hold = match id {
                    "H1" => "billing",
                    "H2" => "entitlement",
                    _ => "error",
                };
                let holding = v.world.fed.values().any(|a| a.held() == Some(hold));
                return holding
                    .then(|| {
                        judged(d.is_none_or(|d| fed(d).held() != Some(hold)), || {
                            format!("{d:?} is inside its {hold} hold")
                        })
                    })
                    .flatten();
            }
            "H4" | "H5" if ctx.failover.is_none() => {
                let hold = if id == "H4" { "billing" } else { "entitlement" };
                let serves = |id: &Id| fed(*id).unavailable(Some(ctx.model), &row.threshold).is_none();
                let back = ctx.released.iter().any(|(id, kind)| *kind == hold && serves(id));
                return back
                    .then(|| judged(d.is_some(), || format!("nothing served after a {hold} hold ended")))
                    .flatten();
            }
            "U1" => {
                let a = fed(d?);
                return judged(
                    !(a.disabled || a.at_cap(Some(ctx.model)) || a.barred.contains(&ctx.model))
                        && (!a.cordoned || v.pins.contains(&a.id)),
                    || format!("{} is disabled, capped, off the route or cordoned", a.id),
                );
            }
            "O24" => {
                let adv = ctx.adv.as_ref().filter(|adv| !adv.candidates.is_empty())?;
                let Some(d) = d else { return broken(format!("nothing routed while {:?} can serve", adv.candidates)) };
                return judged(!fed(d).family_capped(Some(Model::Fable)) || adv.excluded.is_empty(), || {
                    format!("{d} is at its Fable cap while {:?} can serve the request", adv.candidates)
                });
            }
            "U2" if ctx.failover.is_some() || ctx.plain() => {
                if v.av.is_empty() {
                    return None;
                }
                let Some(d) = d else { return broken(format!("nothing routed while {} are available", ids(&v.av))) };
                let reason = v.reason(fed(d));
                return judged(reason.is_none() || (reason == Some("cordoned") && v.pins.contains(&d)), || {
                    format!("{d} is unavailable ({reason:?}) while {} are available", ids(&v.av))
                });
            }
            _ => {}
        }
        if ctx.failover.is_some() {
            return None;
        }
        match id {
            "O22" => {
                let adv = ctx.adv.as_ref().filter(|adv| !adv.both.is_empty())?;
                return judged(v.took_one_of(&adv.both, true), || {
                    format!("{d:?} took the request, yet {:?} can serve both models", adv.both)
                });
            }
            "O23" => {
                let adv = ctx.adv.as_ref().filter(|adv| adv.both.is_empty() && !adv.candidates.is_empty())?;
                return judged(v.took_one_of(&adv.candidates, false), || {
                    format!("{d:?} took the request; {:?} can serve its model", adv.candidates)
                });
            }
            "O27" => return ramp_starts(ctx, v),
            _ => {}
        }
        // The rest does not judge a request that its advisor narrows.
        if !ctx.plain() {
            return None;
        }
        match id {
            "O19" | "O20" | "O21" => route_rules(id, ctx, v),
            "O14" => {
                if v.kind != Kind::Untagged || v.av.is_empty() {
                    return None;
                }
                let Some(a) = d.map(fed) else {
                    return broken(format!("nothing routed; {} are available", ids(&v.av)));
                };
                judged(a.priority == v.top && v.here(a) != Some(false), || {
                    format!("untagged request went to {}, outside the band or the top tier", a.id)
                })
            }
            "U3" => {
                let d = d.filter(|_| !v.av.is_empty())?;
                judged(fed(d).priority <= v.top, || format!("{d} is outranked by priority {}", v.top))
            }
            "O1" => {
                let Kind::Pin(q) = v.kind else { return None };
                if d == Some(q) {
                    return holds();
                }
                if v.ex.enabled && v.ex.reclaim_hours > 0.0 && v.here(fed(q)) != Some(true) {
                    return None;
                }
                broken(format!("pin {q} is available and not outranked, yet the request went to {d:?}"))
            }
            "O28" => roll_is_settled_or_held(ctx, v),
            "O15" => {
                let Kind::Rolled(q) = v.kind else { return None };
                if v.here(fed(q)) != Some(false) {
                    return None;
                }
                judged(d != Some(q), || format!("pin {q} rolled and is outside the band, yet it kept the request"))
            }
            "O25" => {
                let cur = ctx.cur.filter(|_| ctx.cur_rolled && !ctx.cur_uncertain)?;
                let c = fed(cur);
                if v.reason(c).is_some() || v.outranked(c) || v.here(c) != Some(false) {
                    return None;
                }
                judged(d != Some(cur), || format!("current account {cur} rolled outside the band and kept the request"))
            }
            "O13" | "O13b" => session_reset_rules(id, ctx, v),
            "O2" => current_is_kept(ctx, v),
            "O3" => stays_in_band(ctx, v),
            "O5" | "O6" => {
                let moved = matches!(v.kind, Kind::Rolled(q) if d != Some(q) && v.ex.reclaim_hours <= 0.0);
                if (v.kind != Kind::Placement && !moved) || v.band_edge() {
                    return None;
                }
                v.least(&v.banded(), |a| v.placement_key(a))
            }
            "O29" => {
                if v.kind != Kind::Rolled(d?) || v.band_edge() {
                    return None;
                }
                v.least(&v.banded(), |a| v.placement_key(a))
            }
            "O7" => least_credit_first(ctx, v),
            "O8" => pressure_over_load(ctx, v),
            "O10" => {
                let placed = v.kind == Kind::Placement || matches!(v.kind, Kind::Pin(q) if d != Some(q));
                if v.soft.is_empty() || !placed {
                    return None;
                }
                judged(d.is_none_or(|d| !v.soft.contains(&d)), || format!("{d:?} is near its 5h wall"))
            }
            "O11" => reclaim_rules(ctx, v),
            "O12" => {
                let d = d.filter(|d| Some(*d) == ctx.cur)?;
                let c = fed(d);
                if v.reason(c).is_some() || ctx.cur_rolled || ctx.cur_uncertain {
                    return None;
                }
                let mine = v.ranking_deadline(c, Some(ctx.model))?;
                let sooner = v.av.iter().filter(|a| {
                    let at = v.ranking_deadline(a, Some(ctx.model)).filter(|at| *at > ctx.now);
                    (!v.ex.enabled || v.here(a) != Some(false))
                        && a.id != c.id
                        && a.priority == c.priority
                        && at.is_some_and(|at| at < mine - SOONER_MARGIN)
                });
                let sooner: String = sooner.map(|a| a.id).collect();
                judged(sooner.is_empty(), || format!("stayed on {d} while {sooner} reset more than a minute sooner"))
            }
            "O16" => {
                let d = d.filter(|d| Some(*d) != ctx.cur && !v.av.is_empty())?;
                let a = fed(d);
                let diverted = ctx.fam_cur == Some(d) && ctx.cur.is_some_and(|cur| v.reason(fed(cur)).is_some());
                if v.reason(a).is_some()
                    || a.priority != v.top
                    || (row.session_reset && !ctx.session_resets.is_empty())
                    || diverted
                {
                    return None;
                }
                let key = |a: &Fed| v.ranking_deadline(a, Some(ctx.model)).unwrap_or(f64::NEG_INFINITY);
                let sooner: String =
                    v.av.iter().filter(|x| x.priority == v.top && key(x) < key(a)).map(|x| x.id).collect();
                judged(sooner.is_empty(), || format!("rotated to {d} while {sooner} reset sooner"))
            }
            "G1" => {
                let conv = ctx.conv.as_ref().filter(|_| ctx.tagged)?;
                judged(!ctx.revived || v.pins.is_empty(), || {
                    format!("{:?} idle since {} came back on its old pins and went to {d:?}", ctx.c, conv.last_seen)
                })
            }
            "O26" | "G6" | "G7" => self.rolls_handed_back(id, ctx, v),
            _ => None,
        }
    }

    /// A roll is handed back once, so a pin moves twice over it at the most.
    fn rolls_handed_back(&mut self, id: &str, ctx: &Request, v: &View<'_>) -> Verdict {
        let (p, a, key) = v.roll_move()?;
        let others = v.other_resets(a);
        let times = match id {
            "O26" => &mut self.hand_backs,
            "G6" => &mut self.reheld,
            _ => &mut self.reclaimed,
        };
        let n = count(times, &key);
        if id == "O26" && n == 1 {
            self.others_at_first.insert(key.clone(), others.clone());
        }
        if n <= 2 {
            return holds();
        }
        let same = self.others_at_first.get(&key) == Some(&others);
        let why = || format!("pin {p} of {:?} moved {n} times on one roll", ctx.c);
        match id {
            "O26" if !same || v.reclaim_shaped(a) => None,
            "O26" => broken(why()),
            "G6" => judged(same, || format!("{} after another window rolled", why())),
            _ if !same || !v.reclaim_shaped(a) => None,
            _ => broken(format!("{}, by a move a reclaim could have made", why())),
        }
    }
}

impl Request {
    /// The advisor it declares, if any, narrows nothing.
    pub fn plain(&self) -> bool {
        self.adv.as_ref().is_none_or(|adv| adv.plain)
    }
}

impl Hop {
    fn paused(&self, id: Id, now: f64) -> bool {
        self.paused_until.get(&id).is_some_and(|until| *until > now)
    }
}

/// The accounts a 429's hop may go to, paused ones among them.
fn hop_candidates<'a>(world: &'a World, ctx: &Request, hop: &Hop, row: &Row) -> Vec<&'a Fed> {
    let serves = |a: &&Fed| {
        a.id != hop.from && hop.rolled_off != Some(a.id) && a.unavailable(Some(ctx.model), &row.threshold).is_none()
    };
    let mut idle: Vec<&Fed> = world.fed.values().filter(serves).collect();
    if let Some(adv) = &hop.adv {
        let strict = row.advisor_mode() == Some("strict");
        let capped = |a: &&Fed| a.family_capped(Some(Model::Fable));
        if strict || idle.iter().any(|a| !capped(a)) {
            idle.retain(|a| !capped(a));
        }
        if strict && !adv.both.is_empty() {
            idle.retain(|a| a.serves_advisor(&row.threshold));
        }
    }
    idle
}

fn hop_goes_right(world: &World, ctx: &Request, hop: &Hop, row: &Row) -> Result<(), String> {
    let idle = hop_candidates(world, ctx, hop, row);
    let paused = |a: &Fed| hop.paused(a.id, ctx.now);
    if hop.cursor_after != hop.cursor_before {
        return Err(format!("the hop moved the cursor from {:?} to {:?}", hop.cursor_before, hop.cursor_after));
    }
    let Some(to) = hop.to else {
        if !idle.is_empty() && !idle.iter().any(|a| paused(a)) {
            return Err(format!("a 429 on {} took no hop while {} were idle and none paused", hop.from, ids(&idle)));
        }
        return Ok(());
    };
    let Some(a) = idle.iter().find(|a| a.id == to) else {
        return Err(format!("the hop went to {to}, which is the 429's account, rolled off or unavailable"));
    };
    if paused(a) {
        return Err(format!("the hop went to {to}, inside its own 429 pause"));
    }
    let open: Vec<&Fed> = idle.iter().copied().filter(|a| !paused(a)).collect();
    if a.priority == top_of(&open) { Ok(()) } else { Err(format!("the hop went to {to}, which is outranked")) }
}

fn hop_moves_one_pin(ctx: &Request, hop: &Hop) -> Result<(), String> {
    let (before, after) = (pins_of(&hop.pins_before), pins_of(&hop.pins_after));
    let own = ctx.c.unwrap();
    if let Some((c, pins)) = before.iter().find(|(c, pins)| *c != own && after.get(*c) != Some(*pins)) {
        return Err(format!("the 429 on {} moved conversation {c} from {pins:?}", hop.from));
    }
    let pin = after.get(own).and_then(|pins| pins.get(ctx.model.bucket()));
    let want = hop.to.unwrap_or(hop.from).to_string();
    if pin == Some(&want) { Ok(()) } else { Err(format!("{own} is pinned to {pin:?} after the 429, not to {want}")) }
}

/// A removal moves nothing that names another account.
fn removal_keeps_pointers(r: &Removal) -> Result<(), String> {
    let gone = r.removed;
    if r.cursor_before.is_some_and(|c| c != gone) && r.cursor_after != r.cursor_before {
        return Err(format!("removing {gone} moved the cursor from {:?} to {:?}", r.cursor_before, r.cursor_after));
    }
    if r.left > 0 && r.cursor_after.is_none_or(|c| c == gone) {
        return Err(format!("removing {gone} left the cursor on {:?}", r.cursor_after));
    }
    for (what, before, after) in &r.cursors {
        for (key, id) in before {
            let now = after.get(key).copied();
            if now != Some(*id).filter(|id| *id != gone) {
                return Err(format!("removing {gone} moved the {key} {what} cursor from {id} to {now:?}"));
            }
        }
    }
    if r.pinned.is_some() && r.pin_after != r.pinned.filter(|id| *id != gone) {
        return Err(format!("removing {gone} moved the route pin from {:?} to {:?}", r.pinned, r.pin_after));
    }
    let (before, after) = (pins_of(&r.pins_before), pins_of(&r.pins_after));
    for (c, pins) in &before {
        for (bucket, id) in pins {
            let now = after.get(c).and_then(|pins| pins.get(bucket));
            if now != Some(id).filter(|id| **id != gone.to_string()) {
                return Err(format!("removing {gone} moved the {bucket} pin of {c} from {id} to {now:?}"));
            }
        }
    }
    Ok(())
}

fn route_rules(id: &str, ctx: &Request, v: &View<'_>) -> Verdict {
    let table = &v.world.routes;
    let matching: Vec<&RouteDef> =
        table.iter().filter(|r| r.globs.iter().any(|g| glob_matches(g, ctx.model.name()))).collect();
    let applies = match id {
        "O19" => matching.len() >= 2,
        "O20" => matching.is_empty(),
        _ => ctx.reloaded,
    };
    if !applies {
        return None;
    }
    let allowed = match (id, ctx.d) {
        (_, None) => v.av.is_empty(),
        ("O19", Some(d)) => matching[0].allows(d),
        ("O20", Some(_)) => true,
        (_, Some(d)) => !v.fed(d).barred.contains(&ctx.model),
    };
    judged(allowed, || format!("{:?} went to {:?} under {table:?}; {} are available", ctx.model, ctx.d, ids(&v.av)))
}

fn roll_is_settled_or_held(ctx: &Request, v: &View<'_>) -> Verdict {
    if ctx.pin_held {
        let ranked = matches!(v.row.dist, "even" | "load") && v.ex.reclaim_hours <= 0.0;
        let a = v.fed(v.p.filter(|_| ranked && !v.band_edge())?);
        if v.reason(a).is_some() || v.outranked(a) || v.world.fed.values().any(|x| x.cordoned) {
            return None;
        }
        return v.least(&v.banded(), |a| v.placement_key(a));
    }
    let q = v.p.filter(|p| ctx.pin_returned && v.kind == Kind::Pin(*p))?;
    if ctx.d == Some(q) {
        return holds();
    }
    if v.ex.reclaim_hours > 0.0 && v.here(v.fed(q)) != Some(true) {
        return None;
    }
    broken(format!("pin {q} was returned to after its roll was settled, yet the request went to {:?}", ctx.d))
}

/// The chosen account keeps a conversation although it is cordoned.
fn kept_on_cordon(ctx: &Request, v: &View<'_>) -> bool {
    ctx.tagged && ctx.d.is_some_and(|d| v.pins.contains(&d) && v.fed(d).cordoned)
}

fn session_reset_rules(id: &str, ctx: &Request, v: &View<'_>) -> Verdict {
    let cur = ctx.cur.filter(|_| !ctx.session_resets.is_empty())?;
    let c = v.fed(cur);
    if v.reason(c).is_some() || v.outranked(c) || ctx.requalify.contains(&cur) {
        return None;
    }
    let takers = v.switch_takers(c);
    let unsure = takers.iter().any(|a| v.reason(a).is_some() || ctx.requalify.contains(&a.id));
    if id == "O13b" {
        let d = ctx.d.filter(|d| *d != cur && !kept_on_cordon(ctx, v) && !unsure)?;
        return judged(takers.iter().any(|a| a.id == d), || {
            format!("a 5h reset moved the current account {cur} to {d}, not one with a sooner deadline")
        });
    }
    if ctx.cur_rolled || ctx.cur_obs_uncertain {
        return None;
    }
    if !v.row.session_reset {
        if ctx.d == Some(cur) {
            return holds();
        }
        if v.row.soonest || kept_on_cordon(ctx, v) {
            return None;
        }
        return broken(format!("a 5h reset moved {cur} to {:?} with switchOnSessionReset off", ctx.d));
    }
    if v.ex.enabled || v.row.soonest || ctx.d != Some(cur) || v.ranking_deadline(c, None).is_none() || unsure {
        return None;
    }
    judged(takers.is_empty(), || format!("{} reset with a sooner deadline, yet {cur} kept the request", ids(&takers)))
}

fn current_is_kept(ctx: &Request, v: &View<'_>) -> Verdict {
    let cur = ctx.cur?;
    if ctx.d == Some(cur) {
        return holds();
    }
    let c = v.fed(cur);
    if v.reason(c).is_some()
        || v.outranked(c)
        || ctx.cur_rolled
        || ctx.cur_uncertain
        || ctx.requalify.contains(&cur)
        || (v.row.session_reset && !ctx.session_resets.is_empty())
        || kept_on_cordon(ctx, v)
    {
        return None;
    }
    if v.row.soonest
        && let Some(mine) = v.ranking_deadline(c, Some(ctx.model))
        && v.av.iter().any(|a| {
            let at = v.ranking_deadline(a, Some(ctx.model)).filter(|at| *at > ctx.now);
            a.priority == c.priority && at.is_some_and(|at| at < mine - SOONER_MARGIN)
        })
    {
        return None;
    }
    broken(format!("current account {cur} is available and not rolled, yet the request went to {:?}", ctx.d))
}

fn stays_in_band(ctx: &Request, v: &View<'_>) -> Verdict {
    let d = ctx.d.filter(|_| !v.av.is_empty())?;
    let a = v.fed(d);
    let off = v.row.dist == "off";
    let current_out = ctx.cur.is_some_and(|cur| v.reason(v.fed(cur)).is_some());
    if v.reason(a).is_some()
        || v.pins.contains(&d)
        || (off && (Some(d) == ctx.cur || (Some(d) == ctx.fam_cur && current_out)))
        || (!off && v.kind == Kind::None)
    {
        return None;
    }
    let mut bands = vec![v.band.clone(), v.band_soft.clone()];
    if let Kind::Rolled(q) = v.kind {
        let mut rest: Vec<&Fed> = v.av.iter().copied().filter(|x| x.id != q).collect();
        bands.push(band(&rest, ctx.model, ctx.now, &v.ex));
        let soft = v.soft_of(&rest);
        rest.retain(|x| !soft.contains(&x.id));
        bands.push(band(&rest, ctx.model, ctx.now, &v.ex));
    }
    let verdicts: Vec<Option<bool>> = bands.iter().map(|b| v.in_band(b, a)).collect();
    if verdicts.contains(&Some(true)) {
        return holds();
    }
    if verdicts.contains(&None) {
        return None;
    }
    broken(format!("{d} is outside the top pressure band {:?}", v.band))
}

/// Traffic that has just switched is paced from the switch on.
fn ramp_starts(ctx: &Request, v: &View<'_>) -> Verdict {
    const BURST: usize = 8;
    let d = ctx.d?;
    let off = v.row.dist == "off";
    if !ctx.plain() && !off {
        return None;
    }
    let (enabled, start) = v.row.ramp();
    if !enabled {
        let n = (ctx.admits)(BURST)?;
        return judged(n >= BURST, || format!("storm control is off, yet {d} admitted {n} of {BURST} at once"));
    }
    let was = ctx.cur_before.map(|id| v.fed(id));
    let moved = if off {
        let barred = was.is_some_and(|was| was.barred.contains(&ctx.model));
        let switched = ctx.plain()
            && ctx.cur_after == Some(d)
            && ctx.cur_before != Some(d)
            && ctx.cur != Some(d)
            && ctx.fam_cur != Some(d);
        let adv = ctx.adv.as_ref().filter(|adv| adv.routed && !adv.both.is_empty());
        let adv_spent = |was: &Fed| {
            adv.is_some()
                && !was.family_capped(Some(Model::Fable))
                && !was.barred.contains(&Model::Fable)
                && !was.serves_advisor(&v.row.threshold)
        };
        let diverted = was.is_some_and(|was| {
            let reason = v.reason(was);
            ctx.cur_after == ctx.cur_before
                && d != was.id
                && ctx.fam_cur.is_some_and(|fam| fam != d)
                && !v.fed(d).cordoned
                && was.startable(&v.row.threshold)
                && (matches!(reason, Some("quota" | "capped" | "advisor-capped"))
                    || (reason.is_none() && adv_spent(was)))
        });
        !barred && (switched || diverted)
    } else {
        match v.kind {
            Kind::Rolled(q) => ctx.tagged && d != q,
            Kind::Pin(q) => ctx.tagged && d != q && v.ex.reclaim_hours > 0.0 && v.here(v.fed(q)) == Some(false),
            _ => false,
        }
    };
    if !moved {
        return None;
    }
    let n = (ctx.admits)(start + 1)?;
    judged(n == start && (ctx.ramp_from)() == Some(ctx.now), || {
        format!("traffic switched to {d}, which admitted {n} at once; the ramp starts at {start}, at the switch")
    })
}

fn least_credit_first(ctx: &Request, v: &View<'_>) -> Verdict {
    if v.kind != Kind::Placement || v.band_edge() {
        return None;
    }
    let tier = v.adaptive_tier(&v.banded());
    if tier.len() < 2 {
        return None;
    }
    let threshold = threshold_of(&v.row.threshold, ctx.model.bucket());
    let heads: Vec<(Id, f64)> = tier
        .iter()
        .map(|a| {
            let family = a.f.filter(|_| ctx.model == Model::Fable);
            let used = [a.u7d, family].into_iter().flatten().reduce(f64::max).unwrap_or(0.0);
            (a.id, (threshold - used).max(0.0))
        })
        .collect();
    // Load and the reserve before the threshold bear on the score too, by amounts the model does not know.
    if heads.iter().any(|(id, head)| v.load(*id) > 0.0 || *head <= 0.20) {
        return None;
    }
    let most = heads.iter().map(|(_, head)| *head).fold(0.0, f64::max);
    let scores: Vec<(Id, f64)> = heads.iter().map(|(id, head)| (*id, (most / head).min(4.0))).collect();
    took_best(ctx, &scores)
}

fn took_best(ctx: &Request, scores: &[(Id, f64)]) -> Verdict {
    let best = scores.iter().map(|(_, score)| *score).fold(f64::NEG_INFINITY, f64::max);
    let mine = scores.iter().find(|(id, _)| Some(*id) == ctx.d).map(|(_, score)| *score);
    judged(mine.is_some_and(|mine| mine >= best * (1.0 - EPS)), || format!("{:?} of {scores:?}", ctx.d))
}

fn pressure_over_load(ctx: &Request, v: &View<'_>) -> Verdict {
    if v.kind != Kind::Placement || v.band_edge() {
        return None;
    }
    let candidates: Vec<&Fed> = v.av_soft.iter().copied().filter(|a| v.band_soft.ids.contains(&a.id)).collect();
    if candidates.is_empty() {
        return None;
    }
    let tier = v.adaptive_tier(&candidates);
    let scores: Vec<(Id, f64)> = tier
        .iter()
        .map(|a| {
            let pressure = Some(v.placement_pressure(a)).filter(|p| *p > 0.0 && p.is_finite()).unwrap_or(0.0);
            let factor = if v.row.dist == "adaptive-pressure-5h" { v.five_hour_factor(a) } else { 1.0 };
            (a.id, pressure * factor / (1.0 + v.load(a.id)))
        })
        .collect();
    if scores.len() > 1 && scores.iter().all(|(_, score)| *score <= 0.0) {
        return v.least(&candidates, |a| vec![v.load(a.id)]);
    }
    took_best(ctx, &scores)
}

fn reclaim_rules(ctx: &Request, v: &View<'_>) -> Verdict {
    let Kind::Pin(pin) = v.kind else { return None };
    let q = v.fed(pin);
    let inside = v.here(q);
    if ctx.d != Some(pin) {
        let Some(d) = ctx.d else { return broken(format!("pin {pin} is available, yet nothing was routed")) };
        return match inside {
            Some(true) => broken(format!("pin {pin} is in the band, yet it was moved to {d}")),
            None => None,
            Some(false) => {
                let why = v.reclaimable(q, v.fed(d))?;
                judged(why.is_empty(), || format!("pin {pin} reclaimed to {d}, which is {why}"))
            }
        };
    }
    if inside != Some(false) {
        return None;
    }
    let mut movable = String::new();
    for a in v.av.iter().filter(|a| a.id != pin) {
        if v.reclaimable(q, a)?.is_empty() {
            movable.push(a.id);
        }
    }
    judged(movable.is_empty(), || format!("pin {pin} is outside the band and {movable} may take it, yet it stayed"))
}
