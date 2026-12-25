//! Fleet forecast (`src/fleet-forecast.js`): when is every account out at once, and when does the first come back?
//!
//! A forward simulation over the stored quota series. Each bucket has its own measured rate: the weekly one from
//! the last 24 hours (7 days once covered), shaped by hour of day; the 5-hour one from the last 6 hours, flat.
//! Spend is in units of plan size and shared among the open accounts by size. The simulation steps from event to
//! event, so every time it reports is exact. Pure: the clock comes in through the arguments.

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::forecast::FORECAST_HORIZON_MS;
use crate::js;
use crate::quota_series::{QuotaSample, SAMPLE_INTERVAL_MS, Series};

const MINUTE_MS: f64 = 60.0 * 1000.0;
const HOUR_MS: f64 = 60.0 * MINUTE_MS;
const DAY_MS: f64 = 24.0 * HOUR_MS;

pub const WEEKLY_PERIOD_MS: f64 = 7.0 * DAY_MS;
pub const FIVE_HOUR_PERIOD_MS: f64 = 5.0 * HOUR_MS;

/// History the series must span before the forecast says anything.
pub const MIN_HISTORY_MS: f64 = 48.0 * HOUR_MS;
/// Trailing window of the 5-hour rate.
pub const FIVE_HOUR_RATE_WINDOW_MS: f64 = 6.0 * HOUR_MS;
/// Two samples further apart than this are a gap: the proxy was not running, or not reading.
pub const MAX_SAMPLE_GAP_MS: f64 = 2.0 * SAMPLE_INTERVAL_MS;
pub const MIN_WEEKLY_COVERAGE_MS: f64 = 6.0 * HOUR_MS;
pub const MIN_FIVE_HOUR_COVERAGE_MS: f64 = HOUR_MS;
/// Coverage of the last 7 days from which the weekly rate is taken over all 7.
pub const MIN_WEEK_WINDOW_COVERAGE_MS: f64 = 6.0 * DAY_MS;
pub const TIMELINE_MS: f64 = WEEKLY_PERIOD_MS;
/// The load of the busier scenario, against the measured one.
pub const BUSIER_LOAD_FACTOR: f64 = 1.25;

/// An account's current readings and its plan's size against the others.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FleetAccount {
    pub id: String,
    pub weekly: Option<f64>,
    pub weekly_reset_at: Option<f64>,
    pub five_hour: Option<f64>,
    pub five_hour_reset_at: Option<f64>,
    pub weight: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BucketThresholds {
    pub weekly: f64,
    pub five_hour: f64,
}

/// The arguments of both forecasts.
#[derive(Clone, Copy, Debug)]
pub struct FleetInput<'a> {
    pub series: &'a Series,
    pub accounts: &'a [FleetAccount],
    pub thresholds: &'a IndexMap<String, BucketThresholds>,
    pub now: f64,
    /// Scales the measured rates in `fleet_timeline`.
    pub load_factor: f64,
}

/// The bucket that blocks an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    Weekly,
    FiveHour,
}

impl Bound {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::FiveHour => "5h",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FleetForecast {
    /// The first moment every account is blocked.
    pub all_out_at: f64,
    pub first_back_at: Option<f64>,
    pub bound_by: Bound,
    /// The measured weekly rate, in shares of an average account's week per day.
    pub rate_per_day: f64,
}

impl FleetForecast {
    pub fn to_json(&self) -> Value {
        json!({
            "allOutAt": js::value::number(self.all_out_at),
            "firstBackAt": self.first_back_at.map_or(Value::Null, js::value::number),
            "boundBy": self.bound_by.as_str(),
            "ratePerDay": js::value::number(self.rate_per_day),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AccountState {
    pub at: f64,
    pub usable: bool,
    pub bucket: Option<Bound>,
}

impl AccountState {
    pub fn to_json(&self) -> Value {
        json!({"at": js::value::number(self.at), "usable": self.usable, "bucket": self.bucket.map(Bound::as_str)})
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Outage {
    pub from: f64,
    /// `None` while it runs past the end of the timeline.
    pub to: Option<f64>,
}

impl Outage {
    pub fn to_json(&self) -> Value {
        json!({"from": js::value::number(self.from), "to": self.to.map_or(Value::Null, js::value::number)})
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FleetTimeline {
    pub from: f64,
    pub to: f64,
    /// Each account's state changes, by entry id.
    pub accounts: IndexMap<String, Vec<AccountState>>,
    pub outages: Vec<Outage>,
}

impl FleetTimeline {
    pub fn to_json(&self) -> Value {
        let accounts: Map<String, Value> = self
            .accounts
            .iter()
            .map(|(id, states)| (id.clone(), states.iter().map(AccountState::to_json).collect()))
            .collect();
        json!({
            "from": js::value::number(self.from),
            "to": js::value::number(self.to),
            "accounts": accounts,
            "outages": self.outages.iter().map(Outage::to_json).collect::<Vec<_>>(),
        })
    }
}

#[derive(Clone, Copy)]
enum Window {
    Weekly,
    FiveHour,
}

impl Window {
    fn read(self, s: &QuotaSample) -> (Option<f64>, Option<f64>) {
        match self {
            Self::Weekly => (s.weekly, s.weekly_reset_at),
            Self::FiveHour => (s.five_hour, s.five_hour_reset_at),
        }
    }

    fn period(self) -> f64 {
        match self {
            Self::Weekly => WEEKLY_PERIOD_MS,
            Self::FiveHour => FIVE_HOUR_PERIOD_MS,
        }
    }
}

/// The increase between two readings. A window that started after the earlier one began again from zero; any
/// other drop counts as no spend.
fn increase(
    (prev_u, prev_reset, prev_t): (f64, Option<f64>, f64),
    (cur_u, cur_reset, cur_t): (f64, Option<f64>, f64),
    period: f64,
) -> f64 {
    // A window ends at its reset and lasts a period.
    let new_window = match cur_reset {
        Some(reset) => reset - period >= prev_t,
        None => prev_reset.is_some_and(|prev| prev < cur_t) && cur_u < prev_u,
    };
    if new_window { cur_u.max(0.0) } else { (cur_u - prev_u).max(0.0) }
}

/// The stretches of time the samples of any account cover, sorted and disjoint.
pub fn covered_spans(series: &Series) -> Vec<(f64, f64)> {
    let mut times: Vec<f64> = series.values().flatten().map(|s| s.t).collect();
    times.sort_by(f64::total_cmp);
    times.dedup();
    let mut spans: Vec<(f64, f64)> = Vec::new();
    for pair in times.windows(2) {
        let &[a, b] = pair else { continue };
        if b - a > MAX_SAMPLE_GAP_MS {
            continue;
        }
        match spans.last_mut() {
            Some(last) if last.1 == a => last.1 = b,
            _ => spans.push((a, b)),
        }
    }
    spans
}

fn covered_within(spans: &[(f64, f64)], from: f64, to: f64) -> f64 {
    spans.iter().map(|&(a, b)| (b.min(to) - a.max(from)).max(0.0)).sum()
}

/// Summed increase of one bucket over `[start, end]`, each pair counting for the part of it the samples cover.
fn summed_increase(
    series: &Series,
    spans: &[(f64, f64)],
    window: Window,
    (start, end): (f64, f64),
    weight_of: &dyn Fn(&str) -> f64,
    mut on_pair: impl FnMut(f64, f64),
) -> f64 {
    let mut total = 0.0;
    for (id, samples) in series {
        let weight = weight_of(id);
        let mut prev: Option<(f64, Option<f64>, f64)> = None;
        for sample in samples {
            let (u, reset) = window.read(sample);
            // A bucket is empty where the server had cleared the window at its reset.
            let Some(u) = u else { continue };
            let cur = (u, reset, sample.t);
            let Some(p) = prev.replace(cur) else { continue };
            if cur.2 <= p.2 || cur.2 <= start || p.2 >= end {
                continue;
            }
            let inc = increase(p, cur, window.period());
            if inc <= 0.0 {
                continue;
            }
            let from = p.2.max(start);
            let to = cur.2.min(end);
            let amount = weight * inc * covered_within(spans, from, to) / (cur.2 - p.2);
            if amount <= 0.0 {
                continue;
            }
            total += amount;
            on_pair(amount, (from + to) / 2.0);
        }
    }
    total
}

/// `new Date(t).getUTCHours()`.
fn utc_hour(t: f64) -> usize {
    (t / HOUR_MS).floor().rem_euclid(24.0) as usize
}

/// The measured rates.
#[derive(Clone, Debug, PartialEq)]
pub struct Rates {
    pub weekly_per_ms: f64,
    /// 24 factors by UTC hour, averaging 1.
    pub shape: [f64; 24],
    pub five_hour_per_ms: f64,
}

/// The rates over the time the samples cover inside each window, so a downtime does not read as a quiet fleet.
/// `None` when a window is covered too thinly to trust.
pub fn measure_rates(series: &Series, now: f64, weight_of: &dyn Fn(&str) -> f64) -> Option<Rates> {
    let spans = covered_spans(series);
    let week_coverage = covered_within(&spans, now - WEEKLY_PERIOD_MS, now);
    let whole_week = week_coverage >= MIN_WEEK_WINDOW_COVERAGE_MS;
    let weekly_window = if whole_week { WEEKLY_PERIOD_MS } else { DAY_MS };
    let weekly_coverage = if whole_week { week_coverage } else { covered_within(&spans, now - DAY_MS, now) };
    let five_hour_coverage = covered_within(&spans, now - FIVE_HOUR_RATE_WINDOW_MS, now);
    if weekly_coverage < MIN_WEEKLY_COVERAGE_MS || five_hour_coverage < MIN_FIVE_HOUR_COVERAGE_MS {
        return None;
    }
    let mut hours = [0.0; 24];
    let weekly_total =
        summed_increase(series, &spans, Window::Weekly, (now - weekly_window, now), weight_of, |amount, at| {
            if let Some(hour) = hours.get_mut(utc_hour(at)) {
                *hour += amount;
            }
        });
    let weekly_per_ms = weekly_total / weekly_coverage;
    // Smoothed with both neighbours: one quiet hour would otherwise forecast that hour as free tomorrow.
    let mut shape = [1.0; 24];
    if weekly_total > 0.0 {
        let smooth: [f64; 24] =
            std::array::from_fn(|h| (hours[(h + 23) % 24] + 2.0 * hours[h % 24] + hours[(h + 1) % 24]) / 4.0);
        let mean = smooth.iter().sum::<f64>() / 24.0;
        shape = smooth.map(|v| v / mean);
    }
    let five_hour_total =
        summed_increase(series, &spans, Window::FiveHour, (now - FIVE_HOUR_RATE_WINDOW_MS, now), weight_of, |_, _| {});
    Some(Rates { weekly_per_ms, shape, five_hour_per_ms: five_hour_total / five_hour_coverage })
}

/// A bucket's state at `now`. A passed reset rolls the window forward by whole periods; an unknown one stays so
/// until the simulation first spends on the bucket.
fn start_state(u: Option<f64>, reset: Option<f64>, period: f64, now: f64) -> (f64, Option<f64>) {
    let util = u.filter(|u| u.is_finite()).unwrap_or(0.0);
    match reset.filter(|r| r.is_finite()) {
        Some(at) if at <= now => (0.0, Some(at + ((now - at + 1.0) / period).ceil() * period)),
        at => (util, at),
    }
}

#[derive(Clone)]
struct SimAccount {
    id: String,
    th: BucketThresholds,
    weight: f64,
    w: f64,
    w_at: Option<f64>,
    f: f64,
    f_at: Option<f64>,
}

impl SimAccount {
    fn usable(&self) -> bool {
        self.w < self.th.weekly && self.f < self.th.five_hour
    }
}

struct Prepared {
    fleet: Vec<SimAccount>,
    rates: Rates,
    mean_weight: f64,
}

/// The fleet at `now` with its measured rates, or `None` when there is no answer.
fn prepare(input: &FleetInput<'_>) -> Option<Prepared> {
    let FleetInput { series, accounts, thresholds, now, .. } = *input;
    if !now.is_finite() || accounts.is_empty() {
        return None;
    }
    let earliest = series.values().flatten().map(|s| s.t).filter(|t| *t <= now).fold(f64::INFINITY, f64::min);
    if now - earliest < MIN_HISTORY_MS {
        return None;
    }
    // Weights count only when every account has one: an unknown plan would be read as a size it may not have.
    let weighted = accounts.iter().all(|a| a.weight.is_some_and(|w| w > 0.0));
    let weights: IndexMap<&str, f64> =
        accounts.iter().map(|a| (a.id.as_str(), a.weight.filter(|_| weighted).unwrap_or(1.0))).collect();
    let mean_weight = weights.values().sum::<f64>() / weights.len() as f64;
    // An id in the series but not in the fleet spent at a size nobody reports now: the average stands in.
    let rates = measure_rates(series, now, &|id| weights.get(id).copied().unwrap_or(mean_weight))?;
    let fleet = accounts
        .iter()
        .map(|a| {
            let samples = series.get(&a.id).map_or(&[][..], Vec::as_slice);
            let th = thresholds.get(&a.id).copied().unwrap_or(BucketThresholds { weekly: 1.0, five_hour: 1.0 });
            // The current reading, else the last sample that held one, reading and reset together.
            let latest = |window: Window, current: Option<f64>, reset: Option<f64>| match current {
                Some(u) => (Some(u), reset),
                None => samples.iter().rev().map(|s| window.read(s)).find(|(u, _)| u.is_some()).unwrap_or((None, None)),
            };
            let (wu, wr) = latest(Window::Weekly, a.weekly, a.weekly_reset_at);
            let (fu, fr) = latest(Window::FiveHour, a.five_hour, a.five_hour_reset_at);
            let (w, w_at) = start_state(wu, wr, WEEKLY_PERIOD_MS, now);
            let (f, f_at) = start_state(fu, fr, FIVE_HOUR_PERIOD_MS, now);
            let weight = weights.get(a.id.as_str()).copied().unwrap_or(1.0);
            SimAccount { id: a.id.clone(), th, weight, w, w_at, f, f_at }
        })
        .collect();
    Some(Prepared { fleet, rates, mean_weight })
}

/// Run the fleet from `now` to `end`, calling `visit` at every event with the time, the fleet and the number of
/// open accounts; `true` stops. Each event comes after the resets due at it.
fn simulate(
    prepared: &Prepared,
    now: f64,
    end: f64,
    load_factor: f64,
    mut visit: impl FnMut(f64, &[SimAccount], usize) -> bool,
) {
    let mut fleet = prepared.fleet.clone();
    let Rates { weekly_per_ms, shape, five_hour_per_ms } = prepared.rates;
    let mut t = now;
    // A guard, not a limit the fleet reaches.
    let mut guard = 0;
    while t <= end && guard < 100_000 {
        guard += 1;
        for acc in &mut fleet {
            if let Some(at) = acc.w_at.filter(|at| *at <= t) {
                acc.w = 0.0;
                acc.w_at = Some(at + ((t - at + 1.0) / WEEKLY_PERIOD_MS).ceil() * WEEKLY_PERIOD_MS);
            }
            if let Some(at) = acc.f_at.filter(|at| *at <= t) {
                acc.f = 0.0;
                acc.f_at = Some(at + ((t - at + 1.0) / FIVE_HOUR_PERIOD_MS).ceil() * FIVE_HOUR_PERIOD_MS);
            }
        }
        let open = fleet.iter().filter(|a| a.usable()).count();
        if visit(t, &fleet, open) {
            return;
        }
        // The next moment anything changes without spend: a reset, or the hour's rate.
        let mut next = (end + 1.0).min(((t / HOUR_MS).floor() + 1.0) * HOUR_MS);
        for at in fleet.iter().flat_map(|a| [a.w_at, a.f_at]).flatten() {
            next = next.min(at);
        }
        if open == 0 {
            t = next;
            continue;
        }
        let hour_shape = shape.get(utc_hour(t)).copied().unwrap_or(1.0);
        let weekly_rate = weekly_per_ms * hour_shape * load_factor;
        let five_hour_rate = five_hour_per_ms * load_factor;
        // Shared by size, every open account's utilization rises at the same pace.
        let capacity: f64 = fleet.iter().filter(|a| a.usable()).map(|a| a.weight).sum();
        let weekly_pace = weekly_rate / capacity;
        let five_hour_pace = five_hour_rate / capacity;
        let open_now: Vec<usize> = fleet.iter().enumerate().filter(|(_, a)| a.usable()).map(|(i, _)| i).collect();
        let mut dt = next - t;
        for &i in &open_now {
            let Some(acc) = fleet.get_mut(i) else { continue };
            if acc.w_at.is_none() && weekly_pace > 0.0 {
                acc.w_at = Some(t + WEEKLY_PERIOD_MS);
            }
            if acc.f_at.is_none() && five_hour_pace > 0.0 {
                acc.f_at = Some(t + FIVE_HOUR_PERIOD_MS);
            }
            if weekly_pace > 0.0 {
                dt = dt.min((acc.th.weekly - acc.w) / weekly_pace);
            }
            if five_hour_pace > 0.0 {
                dt = dt.min((acc.th.five_hour - acc.f) / five_hour_pace);
            }
        }
        for &i in &open_now {
            let Some(acc) = fleet.get_mut(i) else { continue };
            acc.w += weekly_pace * dt;
            acc.f += five_hour_pace * dt;
            // A rounding error under the threshold would leave it open forever on a spend too small to matter.
            if acc.th.weekly - acc.w < 1e-9 {
                acc.w = acc.w.max(acc.th.weekly);
            }
            if acc.th.five_hour - acc.f < 1e-9 {
                acc.f = acc.f.max(acc.th.five_hour);
            }
        }
        t += dt;
    }
}

/// `None` when there is no fleet to simulate, or nothing runs out within the forecast horizon.
pub fn forecast_fleet(input: &FleetInput<'_>) -> Option<FleetForecast> {
    let prepared = prepare(input)?;
    let now = input.now;
    let rate_per_day = prepared.rates.weekly_per_ms * DAY_MS / prepared.mean_weight;
    let mut all_out_at = None;
    let mut first_back_at = None;
    let mut bound_by = Bound::Weekly;
    let mut past = false;
    // Past the horizon only to find the way back.
    simulate(&prepared, now, now + FORECAST_HORIZON_MS + WEEKLY_PERIOD_MS, 1.0, |t, fleet, open| {
        if all_out_at.is_some() {
            if open == 0 {
                return false;
            }
            first_back_at = Some(js::round(t));
            return true;
        }
        if t - now > FORECAST_HORIZON_MS {
            past = true;
            return true;
        }
        if open > 0 {
            return false;
        }
        all_out_at = Some(js::round(t));
        let weekly_blocked = fleet.iter().filter(|a| a.w >= a.th.weekly).count();
        bound_by = if weekly_blocked * 2 >= fleet.len() { Bound::Weekly } else { Bound::FiveHour };
        false
    });
    let all_out_at = all_out_at.filter(|_| !past)?;
    Some(FleetForecast { all_out_at, first_back_at, bound_by, rate_per_day })
}

/// The week ahead from the same simulation. Unlike `forecast_fleet` it answers when nothing runs out.
pub fn fleet_timeline(input: &FleetInput<'_>) -> Option<FleetTimeline> {
    let prepared = prepare(input)?;
    let now = input.now;
    let end = now + TIMELINE_MS;
    let mut accounts: IndexMap<String, Vec<AccountState>> = IndexMap::new();
    let mut outages: Vec<Outage> = Vec::new();
    simulate(&prepared, now, end, input.load_factor, |t, fleet, open| {
        for acc in fleet {
            let states = accounts.entry(acc.id.clone()).or_default();
            let usable = acc.usable();
            // A change of what blocks it is a change too.
            let bucket = if usable {
                None
            } else if acc.w >= acc.th.weekly {
                Some(Bound::Weekly)
            } else {
                Some(Bound::FiveHour)
            };
            if states.last().is_some_and(|prev| prev.usable == usable && prev.bucket == bucket) {
                continue;
            }
            states.push(AccountState { at: js::round(t), usable, bucket });
        }
        let running = outages.last().is_some_and(|o| o.to.is_none());
        if open == 0 && !running {
            outages.push(Outage { from: js::round(t), to: None });
        }
        if open > 0
            && let Some(last) = outages.last_mut()
            && last.to.is_none()
        {
            last.to = Some(js::round(t));
        }
        false
    });
    Some(FleetTimeline { from: now, to: end, accounts, outages })
}

#[cfg(test)]
#[path = "fleet_forecast_tests.rs"]
mod tests;
