//! Adaptive session distribution (`src/adaptive-distribution.js`), the third `distributeSessions` mode.
//!
//! It concentrates new sessions on the account with the least weekly credit left, to finish that window off, tapers
//! the share away towards the switch threshold and backs off when the account is congested. Plan size comes from
//! the OAuth profile; burn rate and tolerated concurrency are learned from traffic.

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::error::{Error, Result};
use crate::js;

fn ewma(prev: Option<f64>, sample: f64, alpha: f64) -> f64 {
    prev.map_or(sample, |prev| prev * (1.0 - alpha) + sample * alpha)
}

fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scoring {
    #[default]
    Burndown,
    /// A new session's score is P / (1 + load), P being the expiry pressure the band already computes.
    Pressure,
}

pub const SCORING_MODES: [&str; 2] = ["burndown", "pressure"];

/// `ADAPTIVE_DEFAULTS` with the fields of an `adaptiveDistribution` block over it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdaptiveOptions {
    /// A burn sample cannot span an idle gap or a window reset.
    pub max_sample_age_ms: f64,
    /// The reserve is what the account would spend over this long at its own observed rate.
    pub lookahead_ms: f64,
    pub burn_alpha: f64,
    /// The wall-clock window a burn-rate sample is measured over: readings arrive with responses, so the gap
    /// between two of them measures the arrival burst, not the rate.
    pub burn_window_ms: f64,
    pub min_reserve: f64,
    pub max_reserve: f64,
    /// Utilization per ms assumed before anything was observed, about 5% of a window an hour.
    pub initial_burn_rate: f64,
    pub initial_conc_cap: f64,
    pub min_conc_cap: f64,
    pub max_conc_cap: f64,
    /// Weight of the reduced load on a throttle.
    pub conc_backoff: f64,
    /// Fraction of the throttling load to retreat to.
    pub conc_backoff_to: f64,
    /// Weight of the +1 probe when running at the cap.
    pub conc_growth: f64,
    /// Ceiling on the burn-down preference, so the taper can win at the wall.
    pub max_burn_boost: f64,
    pub scoring: Scoring,
    /// Under "pressure": scale a placement's score by the room left in the 5-hour window.
    pub pressure_five_hour: bool,
    /// Under "pressure": how far below its 5-hour cap an account stops taking new sessions; 0 is off.
    pub five_hour_soft_margin: f64,
}

pub const ADAPTIVE_DEFAULTS: AdaptiveOptions = AdaptiveOptions {
    max_sample_age_ms: 15.0 * 60_000.0,
    lookahead_ms: 30.0 * 60_000.0,
    burn_alpha: 0.3,
    burn_window_ms: 5.0 * 60_000.0,
    min_reserve: 0.01,
    max_reserve: 0.20,
    initial_burn_rate: 0.05 / 3_600_000.0,
    initial_conc_cap: 6.0,
    min_conc_cap: 1.0,
    max_conc_cap: 64.0,
    conc_backoff: 0.5,
    conc_backoff_to: 0.75,
    conc_growth: 0.05,
    max_burn_boost: 4.0,
    scoring: Scoring::Burndown,
    pressure_five_hour: false,
    five_hour_soft_margin: 0.0,
};

impl Default for AdaptiveOptions {
    fn default() -> Self {
        ADAPTIVE_DEFAULTS
    }
}

const FIELDS: [&str; 17] = [
    "maxSampleAgeMs",
    "lookaheadMs",
    "burnAlpha",
    "burnWindowMs",
    "minReserve",
    "maxReserve",
    "initialBurnRate",
    "initialConcCap",
    "minConcCap",
    "maxConcCap",
    "concBackoff",
    "concBackoffTo",
    "concGrowth",
    "maxBurnBoost",
    "scoring",
    "pressureFiveHour",
    "fiveHourSoftMargin",
];
// Fractions of a window, or EWMA weights: the unit interval, and the alphas additionally non-zero.
const UNIT_FIELDS: [&str; 3] = ["minReserve", "maxReserve", "fiveHourSoftMargin"];
const ALPHA_FIELDS: [&str; 4] = ["burnAlpha", "concBackoff", "concGrowth", "concBackoffTo"];
const POSITIVE_FIELDS: [&str; 6] =
    ["maxSampleAgeMs", "lookaheadMs", "burnWindowMs", "initialConcCap", "minConcCap", "maxConcCap"];

impl AdaptiveOptions {
    fn number(&mut self, field: &str) -> Option<&mut f64> {
        Some(match field {
            "maxSampleAgeMs" => &mut self.max_sample_age_ms,
            "lookaheadMs" => &mut self.lookahead_ms,
            "burnAlpha" => &mut self.burn_alpha,
            "burnWindowMs" => &mut self.burn_window_ms,
            "minReserve" => &mut self.min_reserve,
            "maxReserve" => &mut self.max_reserve,
            "initialBurnRate" => &mut self.initial_burn_rate,
            "initialConcCap" => &mut self.initial_conc_cap,
            "minConcCap" => &mut self.min_conc_cap,
            "maxConcCap" => &mut self.max_conc_cap,
            "concBackoff" => &mut self.conc_backoff,
            "concBackoffTo" => &mut self.conc_backoff_to,
            "concGrowth" => &mut self.conc_growth,
            "maxBurnBoost" => &mut self.max_burn_boost,
            "fiveHourSoftMargin" => &mut self.five_hour_soft_margin,
            _ => return None,
        })
    }

    /// The defaults with the fields of a validated block (`validate_adaptive_config`) over them.
    pub fn from_validated(fields: &Value) -> Self {
        let mut out = ADAPTIVE_DEFAULTS;
        for (field, value) in fields.as_object().into_iter().flatten() {
            match field.as_str() {
                "scoring" if value == "pressure" => out.scoring = Scoring::Pressure,
                "scoring" => out.scoring = Scoring::Burndown,
                "pressureFiveHour" => out.pressure_five_hour = js::truthy(value),
                name => {
                    if let (Some(slot), Some(x)) = (out.number(name), value.as_f64()) {
                        *slot = x;
                    }
                }
            }
        }
        out
    }
}

/// Check an `adaptiveDistribution` block and return the fields to lay over the defaults. Strict on purpose: a bad
/// number makes every score NaN and the even walk quietly takes over, and a mistyped name keeps the default.
pub fn validate_adaptive_config(raw: &Value) -> Result<Value> {
    if raw.is_null() {
        return Ok(Value::Object(Map::new()));
    }
    let Some(raw) = raw.as_object() else {
        return Err(Error::new("adaptiveDistribution must be an object"));
    };
    let shown = |v: &Value| if v.is_string() { js::stringify(v) } else { js::string_of(v) };
    let mut out = Map::new();
    for (field, value) in js::json::js_order(raw) {
        if !FIELDS.contains(&field.as_str()) {
            return Err(Error::new(format!(
                "adaptiveDistribution.{field} is not a setting (known fields: {})",
                FIELDS.join(", ")
            )));
        }
        let wanted = match field.as_str() {
            "scoring" if !value.as_str().is_some_and(|s| SCORING_MODES.contains(&s)) => {
                Some(SCORING_MODES.map(|m| format!("\"{m}\"")).join(" or "))
            }
            "pressureFiveHour" if !value.is_boolean() => Some("true or false".into()),
            "scoring" | "pressureFiveHour" => None,
            _ if value.as_f64().is_none_or(|x| !x.is_finite()) => Some("a finite number".into()),
            _ => None,
        };
        if let Some(wanted) = wanted {
            return Err(Error::new(format!("adaptiveDistribution.{field} must be {wanted}, got {}", shown(value))));
        }
        out.insert(field.clone(), value.clone());
    }
    // Range checks run on the merged view, so a field left at its default is compared against a provided partner.
    let out = Value::Object(out);
    let mut merged = AdaptiveOptions::from_validated(&out);
    let mut number = |field: &str| merged.number(field).map_or(f64::NAN, |x| *x);
    let fail = |field: &str, x: f64, why: String| {
        Err(Error::new(format!("adaptiveDistribution.{field} {why}, got {}", js::to_string(x))))
    };
    for field in POSITIVE_FIELDS {
        let x = number(field);
        if x <= 0.0 {
            return fail(field, x, "must be > 0".into());
        }
    }
    for field in ALPHA_FIELDS {
        let x = number(field);
        if x <= 0.0 || x > 1.0 {
            return fail(field, x, "must be in (0, 1]".into());
        }
    }
    for field in UNIT_FIELDS {
        let x = number(field);
        if !(0.0..=1.0).contains(&x) {
            return fail(field, x, "must be a fraction in [0, 1]".into());
        }
    }
    let (min_reserve, max_reserve) = (number("minReserve"), number("maxReserve"));
    if min_reserve > max_reserve {
        let why = format!("must not exceed maxReserve ({})", js::to_string(max_reserve));
        return fail("minReserve", min_reserve, why);
    }
    let rate = number("initialBurnRate");
    if rate < 0.0 {
        return fail("initialBurnRate", rate, "must be >= 0".into());
    }
    let (min_cap, max_cap, initial) = (number("minConcCap"), number("maxConcCap"), number("initialConcCap"));
    if min_cap > max_cap {
        return fail("minConcCap", min_cap, format!("must not exceed maxConcCap ({})", js::to_string(max_cap)));
    }
    if initial < min_cap || initial > max_cap {
        let why = format!(
            "must lie within [minConcCap, maxConcCap] = [{}, {}]",
            js::to_string(min_cap),
            js::to_string(max_cap)
        );
        return fail("initialConcCap", initial, why);
    }
    let boost = number("maxBurnBoost");
    if boost < 1.0 {
        return fail("maxBurnBoost", boost, "must be >= 1".into());
    }
    Ok(out)
}

/// One window has two sources, the response headers and the usage probe, each a whole percent, and they round
/// apart. A dip this small is the same level, not a reset.
pub const READING_JITTER: f64 = 0.015;

/// The level a reading stands for, given the level last held.
pub fn settle_reading(held: f64, reading: f64) -> f64 {
    if reading < held && held - reading <= READING_JITTER { held } else { reading }
}

/// What is known of one window's burn rate. `burn_anchor_*` is the open measurement window, which holds still
/// while `last_*` move on every reading.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BurnSlot {
    pub burn_rate: Option<f64>,
    pub last_u: Option<f64>,
    pub last_at: Option<f64>,
    pub burn_anchor_u: Option<f64>,
    pub burn_anchor_at: Option<f64>,
    /// Restored slots list their timestamps after the levels, as the sample rebuilds them.
    restored: bool,
}

impl BurnSlot {
    fn to_json(self) -> Value {
        let num = |v: Option<f64>| v.map_or(Value::Null, js::value::number);
        let order: [(&str, Option<f64>); 5] = [
            ("burnRate", self.burn_rate),
            ("lastU", self.last_u),
            ("lastAt", self.last_at),
            ("burnAnchorU", self.burn_anchor_u),
            ("burnAnchorAt", self.burn_anchor_at),
        ];
        let order = if self.restored { [0, 1, 3, 2, 4].map(|i| order[i]) } else { order };
        Value::Object(order.into_iter().map(|(k, v)| (k.to_string(), num(v))).collect())
    }
}

/// Learns how quickly each account consumes each weekly window.
#[derive(Debug)]
pub struct BurnRateLearner {
    pub opts: AdaptiveOptions,
    state: IndexMap<(i64, String), BurnSlot>,
}

impl BurnRateLearner {
    pub fn new(opts: AdaptiveOptions) -> Self {
        Self { opts, state: IndexMap::new() }
    }

    /// Replace the settings, keeping what has been learned.
    pub fn configure(&mut self, opts: AdaptiveOptions) {
        self.opts = opts;
    }

    pub fn slot(&self, index: i64, bucket: &str) -> Option<&BurnSlot> {
        self.state.get(&(index, bucket.to_string()))
    }

    /// Observe a fresh utilization reading of one quota window.
    pub fn observe_utilization(&mut self, index: i64, bucket: &str, utilization: f64, now: f64) {
        if !utilization.is_finite() {
            return;
        }
        let opts = self.opts;
        let s = self.state.entry((index, bucket.to_string())).or_default();
        // `restart` also reopens the burn window: measuring across a break in continuity would price a window's
        // drop, or an idle stretch, as this account's rate.
        let rebaseline = |s: &mut BurnSlot, utilization: f64, restart: bool| {
            s.last_u = Some(utilization);
            s.last_at = Some(now);
            if restart || s.burn_anchor_at.is_none() {
                s.burn_anchor_u = Some(utilization);
                s.burn_anchor_at = Some(now);
            }
        };
        let (Some(last_u), Some(last_at)) = (s.last_u, s.last_at) else {
            return rebaseline(s, utilization, true);
        };
        let utilization = settle_reading(last_u, utilization);
        // A drop is a window reset; after a long gap the move is not one interval. A flat reading is neither.
        if utilization - last_u < 0.0 || now - last_at > opts.max_sample_age_ms {
            return rebaseline(s, utilization, true);
        }
        let burn_elapsed = now - s.burn_anchor_at.unwrap_or(0.0);
        if burn_elapsed >= opts.burn_window_ms {
            let moved = utilization - s.burn_anchor_u.unwrap_or(0.0);
            if moved >= 0.0 {
                s.burn_rate = Some(ewma(s.burn_rate, moved / burn_elapsed, opts.burn_alpha));
            }
            s.burn_anchor_u = Some(utilization);
            s.burn_anchor_at = Some(now);
        }
        rebaseline(s, utilization, false);
    }

    /// Learned utilization per ms, or the cold-start assumption.
    pub fn burn_rate(&self, index: i64, bucket: &str) -> f64 {
        self.slot(index, bucket).and_then(|s| s.burn_rate).unwrap_or(self.opts.initial_burn_rate)
    }

    /// The learned rate only: a read-out must not present the assumed one as something the account did.
    pub fn learned_rate(&self, index: i64, bucket: &str) -> Option<f64> {
        self.slot(index, bucket).and_then(|s| s.burn_rate).filter(|r| r.is_finite())
    }

    pub fn last_reading_at(&self, index: i64, bucket: &str) -> Option<f64> {
        self.slot(index, bucket).and_then(|s| s.last_at).filter(|t| t.is_finite())
    }

    /// The headroom to hold back below the threshold, as a fraction of the window.
    pub fn reserve(&self, index: i64, bucket: &str) -> f64 {
        let projected = self.burn_rate(index, bucket) * self.opts.lookahead_ms;
        clamp(projected, self.opts.min_reserve, self.opts.max_reserve)
    }

    pub fn forget(&mut self, index: i64) {
        self.state.retain(|(i, _), _| *i != index);
    }

    /// Follow an account-list reindexing; `remap` returns `None` for a removed account.
    pub fn remap_accounts(&mut self, remap: &dyn Fn(i64) -> Option<i64>) {
        self.state = std::mem::take(&mut self.state)
            .into_iter()
            .filter_map(|((index, bucket), slot)| Some(((remap(index)?, bucket), slot)))
            .collect();
    }

    /// The state-file form of one account's slots, by bucket.
    pub fn export(&self, index: i64) -> Value {
        Value::Object(
            self.state
                .iter()
                .filter(|((i, _), _)| *i == index)
                .map(|((_, bucket), slot)| (bucket.clone(), slot.to_json()))
                .collect(),
        )
    }

    pub fn restore(&mut self, index: i64, saved: &Value, now: f64) {
        let Some(saved) = saved.as_object() else { return };
        for (bucket, value) in saved {
            if bucket.is_empty() || !value.is_object() {
                continue;
            }
            let num = |name: &str| value[name].as_f64().filter(|x| x.is_finite());
            // Timestamps are clamped to now: a future anchor would hold the burn window open until the clock
            // caught up.
            let slot = BurnSlot {
                burn_rate: num("burnRate"),
                last_u: num("lastU"),
                burn_anchor_u: num("burnAnchorU"),
                last_at: num("lastAt").map(|t| t.min(now)),
                burn_anchor_at: num("burnAnchorAt").map(|t| t.min(now)),
                restored: true,
            };
            self.state.insert((index, bucket.clone()), slot);
        }
    }
}

/// Learns how much concurrency each account tolerates before upstream throttles it, the way a congestion
/// controller does: retreat sharply below the load that throttled, creep back up while running at the cap.
#[derive(Debug)]
pub struct ConcurrencyLearner {
    pub opts: AdaptiveOptions,
    caps: IndexMap<i64, f64>,
}

impl ConcurrencyLearner {
    pub fn new(opts: AdaptiveOptions) -> Self {
        Self { opts, caps: IndexMap::new() }
    }

    /// Replace the settings, keeping the learned caps inside the new bounds.
    pub fn configure(&mut self, opts: AdaptiveOptions) {
        self.opts = opts;
        for cap in self.caps.values_mut() {
            *cap = clamp(*cap, opts.min_conc_cap, opts.max_conc_cap);
        }
    }

    pub fn cap(&self, index: i64) -> f64 {
        self.caps.get(&index).copied().unwrap_or(self.opts.initial_conc_cap)
    }

    /// Upstream throttled the account while `load` requests were on it.
    pub fn note_throttled(&mut self, index: i64, load: f64) {
        if !(load.is_finite() && load > 0.0) {
            return;
        }
        let cap = self.cap(index);
        let target = load * self.opts.conc_backoff_to;
        // Never upward: the throttling load can exceed the cap, and easing towards it would read a refusal as
        // permission to send more.
        let next = cap.min(ewma(Some(cap), target, self.opts.conc_backoff));
        self.caps.insert(index, clamp(next, self.opts.min_conc_cap, self.opts.max_conc_cap));
    }

    /// A request completed at `load`. Only a load at or above the cap teaches anything.
    pub fn note_success(&mut self, index: i64, load: f64) {
        if !(load.is_finite() && load > 0.0) {
            return;
        }
        let cap = self.cap(index);
        if load < cap {
            return;
        }
        let next = ewma(Some(cap), load + 1.0, self.opts.conc_growth);
        self.caps.insert(index, clamp(next, self.opts.min_conc_cap, self.opts.max_conc_cap));
    }

    pub fn forget(&mut self, index: i64) {
        self.caps.shift_remove(&index);
    }

    pub fn remap_accounts(&mut self, remap: &dyn Fn(i64) -> Option<i64>) {
        self.caps = std::mem::take(&mut self.caps).into_iter().filter_map(|(i, cap)| Some((remap(i)?, cap))).collect();
    }

    pub fn export(&self, index: i64) -> Option<f64> {
        self.caps.get(&index).copied()
    }

    pub fn restore(&mut self, index: i64, cap: &Value) {
        if let Some(cap) = cap.as_f64().filter(|c| c.is_finite()) {
            self.caps.insert(index, clamp(cap, self.opts.min_conc_cap, self.opts.max_conc_cap));
        }
    }
}

/// The share of a 5-hour window's usable room still free: 1 untouched, 0 at or past `limit`.
pub fn five_hour_headroom_fraction(use_: f64, limit: f64) -> f64 {
    if limit > 0.0 { clamp((limit - use_) / limit, 0.0, 1.0) } else { 0.0 }
}

/// One candidate as `score_candidate` sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Candidate {
    pub utilization: Option<f64>,
    pub threshold: f64,
    /// Relative plan weight.
    pub capacity: Option<f64>,
    pub reserve: f64,
    /// Active sessions plus requests in flight.
    pub load: f64,
    pub conc_cap: f64,
    /// The largest `remaining` among the candidates.
    pub max_remaining: f64,
    /// Expiry pressure per second; read only under "pressure".
    pub pressure: Option<f64>,
    /// `five_hour_headroom_fraction`; absent counts as 1.
    pub five_hour_factor: Option<f64>,
}

/// The score with its components, so status and tests can state why an account was chosen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Score {
    pub score: f64,
    pub burn: f64,
    pub taper: f64,
    pub speed: f64,
    pub head: f64,
    pub remaining: f64,
}

impl Score {
    pub fn to_json(&self) -> Value {
        let n = js::value::number;
        json!({
            "score": n(self.score), "burn": n(self.burn), "taper": n(self.taper),
            "speed": n(self.speed), "head": n(self.head), "remaining": n(self.remaining),
        })
    }
}

/// Score one candidate. Higher wins.
pub fn score_candidate(c: &Candidate, opts: &AdaptiveOptions) -> Score {
    // Pressure: the caller priced the expiring quota, so the score is that over the load already there.
    if opts.scoring == Scoring::Pressure {
        let pressure = c.pressure.filter(|p| *p > 0.0 && p.is_finite()).unwrap_or(0.0);
        let speed = 1.0 / (1.0 + c.load.max(0.0));
        let factor = c.five_hour_factor.filter(|f| f.is_finite()).unwrap_or(1.0);
        let score = pressure * factor * speed;
        return Score { score, burn: 1.0, taper: 1.0, speed, head: pressure, remaining: pressure };
    }
    // An unknown utilization is an empty window, so it is not picked first under a rule preferring the most spent.
    let u = c.utilization.filter(|u| u.is_finite()).unwrap_or(0.0);
    let head = (c.threshold - u).max(0.0);
    let remaining = c.capacity.map_or(head, |capacity| capacity * head);
    // Burn-down: prefer the account with the least left, relative to the largest candidate, and capped.
    let max_remaining = if c.max_remaining > 0.0 { c.max_remaining } else { 0.0 };
    let burn = if max_remaining > 0.0 && remaining > 0.0 {
        opts.max_burn_boost.min(max_remaining / remaining)
    } else {
        opts.max_burn_boost
    };
    // The taper reaches 0 exactly at the threshold. Squared, so that it wins the race against the burn term.
    let ratio = if c.reserve > 0.0 {
        clamp(head / c.reserve, 0.0, 1.0)
    } else if head > 0.0 {
        1.0
    } else {
        0.0
    };
    let taper = ratio * ratio;
    // The share decays as the account fills with work.
    let conc_cap = if c.conc_cap > 0.0 { c.conc_cap } else { 1.0 };
    let speed = conc_cap / (conc_cap + c.load.max(0.0));
    Score { score: burn * taper * speed, burn, taper, speed, head, remaining }
}

#[cfg(test)]
#[path = "adaptive_distribution_tests.rs"]
mod tests;
