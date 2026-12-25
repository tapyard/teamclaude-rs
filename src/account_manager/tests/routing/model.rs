//! A second, simple reading of the routing rules (`test-helpers/routing-model.js`): what the documentation lets a request
//! do, worked out from what the manager was told and nothing of its own.

use super::*;

pub(super) const SEC: f64 = 1000.0;
pub(super) const MIN: f64 = 60.0 * SEC;
pub(super) const H: f64 = 60.0 * MIN;
pub(super) const WEEK: f64 = 7.0 * 24.0 * H;
pub(super) const KNOWN_TTL: f64 = H;
const ACTIVE_TTL: f64 = 2.0 * MIN;
pub(super) const LOAD_WINDOW: f64 = 10.0 * MIN;
const ROLL_JUMP: f64 = H;
pub(super) const SOONER_MARGIN: f64 = MIN;

pub(super) type Id = char;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Model {
    Opus,
    Fable,
}

impl Model {
    pub const ALL: [Model; 2] = [Model::Opus, Model::Fable];

    pub fn name(self) -> &'static str {
        match self {
            Self::Opus => "claude-opus-5",
            Self::Fable => "claude-fable-5",
        }
    }

    pub fn bucket(self) -> &'static str {
        match self {
            Self::Opus => "unified7d",
            Self::Fable => "unified7dFable",
        }
    }
}

/// An account as the manager was told of it.
#[derive(Clone, Debug, Default)]
pub(super) struct Fed {
    pub id: Id,
    pub priority: f64,
    pub org: Option<&'static str>,
    pub max_usage: Value,
    pub ends_at: Option<f64>,
    /// The models a route keeps off it.
    pub barred: Vec<Model>,
    pub disabled: bool,
    pub cordoned: bool,
    pub billed_until: Option<f64>,
    pub denied_until: Option<f64>,
    pub denials: usize,
    pub refused: bool,
    pub u5h: Option<f64>,
    pub r5h: Option<f64>,
    pub u7d: Option<f64>,
    pub r7d: Option<f64>,
    pub f: Option<f64>,
    pub fr: Option<f64>,
}

pub(super) type Fleet = IndexMap<Id, Fed>;

/// The settings of `expiryRouting`, read from what is written.
#[derive(Clone, Copy, Debug)]
pub(super) struct Expiry {
    pub enabled: bool,
    pub tolerance: f64,
    pub preempt: bool,
    pub reclaim_hours: f64,
    pub across: bool,
}

pub(super) fn cap_of(max_usage: &Value, bucket: &str) -> Option<f64> {
    max_usage.as_f64().or_else(|| max_usage[bucket].as_f64()).or_else(|| max_usage["default"].as_f64())
}

pub(super) fn threshold_of(threshold: &Value, bucket: &str) -> f64 {
    threshold.as_f64().or(threshold[bucket].as_f64()).or(threshold["default"].as_f64()).unwrap()
}

pub(super) fn glob_matches(glob: &str, s: &str) -> bool {
    let parts: Vec<&str> = glob.split('*').collect();
    let [head, middle @ .., tail] = parts.as_slice() else { return glob == s };
    let Some(mut rest) = s.strip_prefix(head).and_then(|s| s.strip_suffix(tail)) else { return false };
    middle.iter().all(|part| {
        rest.find(part).is_some_and(|at| {
            rest = &rest[at + part.len()..];
            true
        })
    })
}

pub(super) fn route_of(table: &[RouteDef], model: Model) -> Option<&RouteDef> {
    table.iter().find(|r| r.globs.iter().any(|g| glob_matches(g, model.name())))
}

impl RouteDef {
    pub fn allows(&self, id: Id) -> bool {
        self.accounts.as_ref().is_none_or(|ids| ids.is_empty() || ids.contains(&id.to_string()))
    }
}

/// The weekly window that governs a model on an account.
pub(super) struct Governing {
    pub window: &'static str,
    pub used: Option<f64>,
    pub reset: Option<f64>,
}

impl Fed {
    pub fn governing(&self, model: Model) -> Governing {
        if model == Model::Fable && self.f.is_some() {
            return Governing { window: "unified7dFable", used: self.f, reset: self.fr };
        }
        Governing { window: "unified7d", used: self.u7d, reset: self.r7d }
    }

    pub fn deadline(&self, reset: Option<f64>, now: f64) -> Option<f64> {
        match (reset, self.ends_at.filter(|end| *end > now)) {
            (reset, None) => reset,
            (Some(reset), Some(end)) => Some(reset.min(end)),
            (None, Some(end)) => (end < now + WEEK).then_some(end),
        }
    }

    pub fn held(&self) -> Option<&'static str> {
        if self.denied_until.is_some() {
            Some("entitlement")
        } else if self.billed_until.is_some() {
            Some("billing")
        } else {
            self.refused.then_some("error")
        }
    }

    pub fn at_cap(&self, model: Option<Model>) -> bool {
        hit(cap_of(&self.max_usage, "unified5h"), self.u5h)
            || hit(cap_of(&self.max_usage, "unified7d"), self.u7d)
            || self.family_capped(model)
    }

    /// The cap of the family itself, which binds the advisor too.
    pub fn family_capped(&self, model: Option<Model>) -> bool {
        model == Some(Model::Fable) && hit(cap_of(&self.max_usage, "unified7dFable"), self.f)
    }

    fn five_hour_spent(&self, threshold: &Value) -> bool {
        self.u5h.is_some_and(|used| used >= threshold_of(threshold, "unified5h"))
    }

    /// Why it cannot serve, `None` when it can.
    pub fn unavailable(&self, model: Option<Model>, threshold: &Value) -> Option<&'static str> {
        if self.disabled {
            return Some("disabled");
        }
        if self.at_cap(model) {
            return Some("capped");
        }
        if let Some(hold) = self.held() {
            return Some(hold);
        }
        if self.five_hour_spent(threshold) {
            return Some("quota");
        }
        let family = self.f.filter(|_| model == Some(Model::Fable));
        let weekly = [family, self.u7d].into_iter().flatten().reduce(f64::max);
        let bucket = model.map_or("unified7d", Model::bucket);
        if weekly.is_some_and(|used| used >= threshold_of(threshold, bucket)) {
            return Some("quota");
        }
        if model.is_some_and(|m| self.barred.contains(&m)) {
            return Some("route");
        }
        self.cordoned.then_some("cordoned")
    }

    /// Whether a manager that starts now could place its cursor here.
    pub fn startable(&self, threshold: &Value) -> bool {
        !(self.disabled
            || self.cordoned
            || self.held().is_some()
            || self.at_cap(Some(Model::Opus))
            || self.five_hour_spent(threshold)
            || self.u7d.is_some_and(|used| used >= threshold_of(threshold, "unified7d")))
    }

    /// Whether it can run the advisor's own call, which is always Fable's.
    pub fn serves_advisor(&self, threshold: &Value) -> bool {
        !self.family_capped(Some(Model::Fable))
            && !self.barred.contains(&Model::Fable)
            && !self.f.is_some_and(|used| used >= threshold_of(threshold, "unified7dFable"))
    }

    fn limit(&self, model: Model) -> f64 {
        if self.max_usage.is_null() {
            return 1.0;
        }
        let g = self.governing(model);
        let own = cap_of(&self.max_usage, g.window);
        if g.window != "unified7d"
            && let (Some(used), Some(weekly), Some(cap)) = (g.used, self.u7d, cap_of(&self.max_usage, "unified7d"))
        {
            return own.unwrap_or(1.0).min(used + (cap - weekly).max(0.0));
        }
        own.unwrap_or(1.0)
    }

    pub fn pressure(&self, model: Model, now: f64) -> ModelPressure {
        let g = self.governing(model);
        let Some(used) = g.used else { return ModelPressure::Absent(None) };
        let room = (self.limit(model).clamp(0.0, 1.0) - used.clamp(0.0, 1.0)).max(0.0);
        let Some(deadline) = self.deadline(g.reset, now) else {
            return ModelPressure::Absent(Some(room / (WEEK / SEC)));
        };
        let seconds = (deadline - now) / SEC;
        ModelPressure::Known(if seconds <= 0.0 { 0.0 } else { room / seconds })
    }

    /// The live 5-hour use: nothing once its reset has passed.
    pub fn live_five_hour(&self, now: f64) -> Option<f64> {
        self.u5h.filter(|_| self.r5h.is_some_and(|reset| reset > now))
    }

    pub fn windows(&self) -> IndexMap<&'static str, f64> {
        let fable = self.f.and(self.fr).map(|at| ("unified7dFable", at));
        self.r7d.map(|at| ("unified7d", at)).into_iter().chain(fable).collect()
    }

    /// The name its hold has in the tables of transitions.
    pub fn state(&self) -> String {
        if self.refused {
            "error".into()
        } else if self.denied_until.is_some() {
            format!("denied{}", self.denials.min(3))
        } else if self.billed_until.is_some() {
            "billed".into()
        } else if self.denials > 0 {
            format!("released{}", self.denials.min(3))
        } else {
            "free".into()
        }
    }
}

fn hit(cap: Option<f64>, used: Option<f64>) -> bool {
    cap.is_some_and(|cap| cap <= 0.0 || used.is_some_and(|used| used >= cap))
}

/// Headroom per second to the deadline; without a deadline, the least it can be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ModelPressure {
    Known(f64),
    Absent(Option<f64>),
}

/// The accounts selection may choose from.
#[derive(Clone, Debug, Default)]
pub(super) struct Band {
    pub ids: HashSet<Id>,
    pub floor: Option<f64>,
    pub max: f64,
    pub known: Vec<f64>,
}

pub(super) fn top_of(accounts: &[&Fed]) -> f64 {
    accounts.iter().map(|a| a.priority).fold(f64::INFINITY, f64::min)
}

pub(super) fn band(candidates: &[&Fed], model: Model, now: f64, ex: &Expiry) -> Band {
    let all = || Band { ids: candidates.iter().map(|a| a.id).collect(), ..Band::default() };
    if !ex.enabled || candidates.len() <= 1 {
        return all();
    }
    let top = top_of(candidates);
    let pressures: Vec<(&Fed, ModelPressure)> =
        candidates.iter().filter(|a| a.priority == top).map(|a| (*a, a.pressure(model, now))).collect();
    let known: Vec<f64> =
        pressures.iter().filter_map(|(_, p)| if let ModelPressure::Known(x) = p { Some(*x) } else { None }).collect();
    let Some(max) = known.iter().copied().reduce(f64::max) else { return all() };
    let floor = max.min(max / ex.tolerance);
    let mut ids: HashSet<Id> = candidates.iter().filter(|a| a.priority != top).map(|a| a.id).collect();
    let admitted = |p: &ModelPressure| !matches!(p, ModelPressure::Known(x) if *x < floor);
    ids.extend(pressures.iter().filter(|(_, p)| admitted(p)).map(|(a, _)| a.id));
    Band { ids, floor: Some(floor), max, known }
}

/// The candidates known to be nearly spent although their reset is not.
pub(super) fn held_off(banded: &[&Fed], model: Model, now: f64, ex: &Expiry) -> HashSet<Id> {
    if !ex.enabled {
        return HashSet::new();
    }
    let bounds: Vec<(Id, f64)> = banded
        .iter()
        .filter_map(
            |a| if let ModelPressure::Absent(Some(x)) = a.pressure(model, now) { Some((a.id, x)) } else { None },
        )
        .collect();
    let floor = band(banded, model, now, ex).floor.or_else(|| bounds.iter().map(|(_, x)| *x).reduce(f64::max));
    let Some(floor) = floor else { return HashSet::new() };
    bounds.into_iter().filter(|(_, x)| *x < floor).map(|(id, _)| id).collect()
}

/// How the advisor a request declares bears on its choice.
#[derive(Clone, Debug)]
pub(super) struct Advised {
    /// Kept off: at the cap of the advisor's family while another can serve.
    pub excluded: HashSet<Id>,
    pub candidates: Vec<Id>,
    /// Those that can serve the advisor as well.
    pub both: Vec<Id>,
    /// The advisor still filters, rather than being set aside.
    pub routed: bool,
    /// It changes nothing: every account it could keep off is off already.
    pub plain: bool,
}

pub(super) fn advisor_routing(fed: &Fleet, model: Model, row: &Row) -> Advised {
    let reason = |a: &Fed| a.unavailable(Some(model), &row.threshold);
    let capped: HashSet<Id> = fed.values().filter(|a| a.family_capped(Some(Model::Fable))).map(|a| a.id).collect();
    let another = fed.values().any(|a| reason(a).is_none() && !capped.contains(&a.id));
    let excluded = if another { capped } else { HashSet::new() };
    let candidates: Vec<&Fed> = fed.values().filter(|a| reason(a).is_none() && !excluded.contains(&a.id)).collect();
    let both: Vec<Id> = candidates.iter().filter(|a| a.serves_advisor(&row.threshold)).map(|a| a.id).collect();
    let narrows = !both.is_empty() && both.len() < candidates.len();
    let routed = !(row.advisor == Some("prefer") && narrows);
    let plain = !routed
        || fed.values().all(|a| {
            excluded.contains(&a.id) || reason(a).is_some_and(|r| r != "cordoned") || a.serves_advisor(&row.threshold)
        });
    Advised { candidates: candidates.iter().map(|a| a.id).collect(), excluded, both, routed, plain }
}

/// What the model expects the manager to remember of one sticky choice (its cursor, or a pin).
#[derive(Clone, Debug, Default)]
pub(super) struct Obs {
    pub on: Option<Id>,
    pub windows: IndexMap<&'static str, f64>,
    /// Accounts it was pushed off by a roll that nothing has settled.
    pub escaped: HashSet<Id>,
    /// The model cannot tell what the manager holds.
    pub uncertain: bool,
    /// Windows known only from before they lapsed.
    pub stale: HashSet<&'static str>,
    /// Rolls a return would find again, with the step that owes them.
    pub owed: IndexMap<Id, (IndexMap<&'static str, f64>, i64)>,
    pub handed: Option<IndexMap<&'static str, f64>>,
    pub stamp: u64,
    pub stamps: IndexMap<Id, Option<u64>>,
    pub settled: HashSet<Id>,
    pub returned: bool,
    pub held: HashMap<Id, IndexMap<&'static str, f64>>,
    pub restored: Option<IndexMap<&'static str, f64>>,
}

pub(super) type ObsRef = Rc<RefCell<Obs>>;

fn rolls(seen: &IndexMap<&'static str, f64>, window: &str, reset: f64) -> bool {
    seen.get(window).is_some_and(|at| reset - at > ROLL_JUMP)
}

impl Obs {
    /// The move under this stamp was served: the rolls it escaped are settled.
    pub fn settle_move(&mut self, stamp: u64) {
        let ids: Vec<Id> = self.stamps.iter().filter(|(_, s)| **s == Some(stamp)).map(|(id, _)| *id).collect();
        for id in ids {
            self.escaped.remove(&id);
            self.stamps.shift_remove(&id);
            self.held.remove(&id);
            self.settled.insert(id);
        }
    }

    pub fn unsure(&mut self) {
        self.held.clear();
        self.restored = None;
    }

    fn any_rolled(&self, a: &Fed) -> bool {
        a.windows().iter().any(|(w, reset)| rolls(&self.windows, w, *reset))
    }

    fn new_roll(&self, a: &Fed) -> bool {
        let Some(handed) = &self.handed else { return self.any_rolled(a) };
        a.windows()
            .iter()
            .any(|(w, reset)| rolls(&self.windows, w, *reset) && handed.get(w).is_none_or(|at| reset - at > ROLL_JUMP))
    }

    fn leaving<'a>(&self, fed: &'a Fleet) -> Option<&'a Fed> {
        self.on.and_then(|id| fed.get(&id))
    }

    fn move_to(&mut self, a: &Fed, fed: &Fleet, step: Option<i64>) {
        let back = self.escaped.contains(&a.id);
        self.stamp += 1;
        if let Some(leaving) = self.leaving(fed).filter(|l| self.any_rolled(l)) {
            let id = leaving.id;
            self.escaped.insert(id);
            let fresh = self.new_roll(leaving);
            if let Some(step) = step.filter(|_| fresh && !self.uncertain) {
                self.owed.insert(id, (self.windows.clone(), step));
            }
            self.stamps.insert(id, (!back).then_some(self.stamp));
            self.settled.remove(&id);
            if !back && fresh && !self.uncertain && self.stale.is_empty() {
                self.held.insert(id, self.windows.clone());
            } else {
                self.held.remove(&id);
            }
        }
        self.owed.shift_remove(&a.id);
        self.returned = !back && self.settled.remove(&a.id);
        let held = self.held.remove(&a.id);
        self.restored = held.filter(|_| back);
        self.on = Some(a.id);
        self.windows = a.windows();
        self.stale.clear();
        self.uncertain = self.escaped.contains(&a.id);
        self.handed = None;
    }

    /// Traffic is back on an account that owes a roll: the reading from before the roll is restored.
    pub fn hand_back(&mut self, a: &Fed, fed: &Fleet, step: i64) -> bool {
        if self.uncertain || self.on == Some(a.id) {
            return false;
        }
        let Some((windows, _)) = self.owed.get(&a.id).cloned() else { return false };
        self.stamp += 1;
        if let Some(leaving) = self.leaving(fed).filter(|l| self.any_rolled(l)) {
            let id = leaving.id;
            self.escaped.insert(id);
            self.stamps.insert(id, None);
            self.held.remove(&id);
            if self.new_roll(leaving) {
                self.owed.insert(id, (self.windows.clone(), step));
            }
        }
        self.on = Some(a.id);
        self.windows = windows;
        self.stale.clear();
        self.escaped.remove(&a.id);
        self.stamps.shift_remove(&a.id);
        self.held.remove(&a.id);
        self.returned = false;
        self.restored = None;
        self.owed.shift_remove(&a.id);
        self.handed = Some(a.windows());
        true
    }

    /// The choice is aimed at the account.
    pub fn first_sight(&mut self, a: &Fed, fed: &Fleet, step: i64) {
        if self.on == Some(a.id) || self.hand_back(a, fed, step) {
            return;
        }
        if let Some(leaving) = self.leaving(fed).filter(|l| self.any_rolled(l)) {
            self.escaped.insert(leaving.id);
            return;
        }
        let doubt = self.uncertain;
        self.move_to(a, fed, None);
        self.uncertain |= doubt;
    }

    /// The account came back with a roll still held, and that roll governs the request.
    pub fn restored_rolled(&self, a: &Fed, model: Model) -> bool {
        let g = a.governing(model);
        self.on == Some(a.id)
            && self.restored.as_ref().is_some_and(|seen| g.reset.is_some_and(|reset| rolls(seen, g.window, reset)))
    }

    pub fn rolled_since(&self, a: &Fed, model: Model) -> bool {
        let g = a.governing(model);
        self.on == Some(a.id) && g.reset.is_some_and(|reset| rolls(&self.windows, g.window, reset))
    }

    /// A request finds the choice resting on the account; whether its window has rolled since.
    pub fn rest_on(&mut self, a: &Fed, model: Model, fed: &Fleet, lapsed: &Lapsed, step: i64) -> bool {
        if self.on != Some(a.id) {
            if self.on.is_none() && self.hand_back(a, fed, step) {
                return false;
            }
            self.move_to(a, fed, Some(step));
            self.take_lapsed(lapsed);
            return false;
        }
        let g = a.governing(model);
        let Some(reset) = g.reset else {
            self.take_lapsed(lapsed);
            return false;
        };
        if self.rolled_since(a, model) {
            if !self.stale.contains(g.window) {
                return true;
            }
            self.uncertain = true;
            return false;
        }
        self.windows.insert(g.window, reset);
        self.stale.remove(g.window);
        for (w, reset) in a.windows() {
            self.windows.entry(w).or_insert(reset);
        }
        self.take_lapsed(lapsed);
        if self.uncertain && !self.escaped.contains(&a.id) && !self.any_rolled(a) {
            self.uncertain = false;
        }
        false
    }

    fn take_lapsed(&mut self, lapsed: &Lapsed) {
        for (w, reset) in lapsed {
            if !self.windows.contains_key(w) {
                self.windows.insert(w, *reset);
                self.stale.insert(w);
            }
        }
    }
}

/// Windows of an account that ran out since the last selection.
pub(super) type Lapsed = IndexMap<&'static str, f64>;

/// One conversation as the model remembers it.
#[derive(Clone, Debug, Default)]
pub(super) struct Conv {
    pub pins: IndexMap<&'static str, Id>,
    pub pin_at: IndexMap<&'static str, f64>,
    pub last_seen: f64,
    pub obs: IndexMap<&'static str, ObsRef>,
}

pub(super) type Convs = IndexMap<&'static str, Conv>;

/// The conversations active on an account; that of the running request counts whatever its age.
pub(super) fn active_on(convs: &Convs, id: Id, now: f64, in_flight: Option<&str>) -> f64 {
    let live = |(name, conv): &(&&str, &Conv)| {
        conv.pins
            .iter()
            .any(|(bucket, on)| *on == id && (Some(**name) == in_flight || now - conv.pin_at[bucket] <= ACTIVE_TTL))
    };
    convs.iter().filter(live).count() as f64
}

pub(super) fn recent_on(routed: &HashMap<Id, Vec<f64>>, id: Id, now: f64) -> f64 {
    routed.get(&id).map_or(0, |times| times.iter().filter(|at| now - **at <= LOAD_WINDOW).count()) as f64
}
