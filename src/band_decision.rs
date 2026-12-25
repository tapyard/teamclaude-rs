//! The band decision (`src/band-decision.js`): which accounts of the best priority tier are worth spending, as a
//! pure function of a snapshot. An account whose window is unreported is its own variant, never a coerced zero.
//!
//! `assertNever` has no counterpart: the compiler checks that every variant is handled.

/// The longest a weekly window can be, so scoring a clockless account by it gives a lower bound on its pressure.
pub const WEEKLY_WINDOW_SECONDS: f64 = 7.0 * 24.0 * 3600.0;

/// Why an account has no comparable pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbsentReason {
    NoUtilization,
    NoReset,
    UtilizationNotFinite,
    ExpiryRoutingOff,
}

impl AbsentReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoUtilization => "no-utilization",
            Self::NoReset => "no-reset",
            Self::UtilizationNotFinite => "utilization-not-finite",
            Self::ExpiryRoutingOff => "expiry-routing-off",
        }
    }
}

/// Headroom per second left in the governing window, or why there is none. `lower_bound` comes with `NoReset`
/// only: the other reasons have no utilization to bound anything with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pressure {
    Known { value: f64 },
    Absent { reason: AbsentReason, lower_bound: Option<f64> },
}

/// One account as the decision sees it. `limit` is how far the window may be spent (`maxUsage`), 1 when absent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BandAccount {
    pub index: i64,
    pub priority: f64,
    pub utilization: Option<f64>,
    pub reset_at: Option<f64>,
    pub limit: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BandSnapshot {
    pub now: f64,
    pub enabled: bool,
    pub tolerance: f64,
    pub accounts: Vec<BandAccount>,
}

/// Why the band kept everything it was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassthroughReason {
    Disabled,
    SingleCandidate,
    NoKnownPressure,
}

impl PassthroughReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::SingleCandidate => "single-candidate",
            Self::NoKnownPressure => "no-known-pressure",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum BandDecision {
    Passthrough { reason: PassthroughReason },
    Banded { keep: Vec<i64>, floor: f64 },
}

/// The expiring-quota pressure of one account: higher means more quota closer to expiring.
pub fn pressure_of(account: &BandAccount, now: f64) -> Pressure {
    let absent = |reason| Pressure::Absent { reason, lower_bound: None };
    let Some(utilization) = account.utilization else { return absent(AbsentReason::NoUtilization) };
    // Ahead of the reset check: clamping a non-finite utilization would read as an unspent window, the strongest
    // score there is out of a malformed value.
    if !utilization.is_finite() {
        return absent(AbsentReason::UtilizationNotFinite);
    }
    let spendable = spendable_fraction(utilization, account.limit.unwrap_or(1.0));
    let Some(reset_at) = account.reset_at.filter(|r| *r != 0.0 && !r.is_nan()) else {
        return Pressure::Absent {
            reason: AbsentReason::NoReset,
            lower_bound: Some(spendable / WEEKLY_WINDOW_SECONDS),
        };
    };
    let seconds = (reset_at - now) / 1000.0;
    // A passed reset is a known pressure of zero, not an absence.
    if seconds <= 0.0 {
        return Pressure::Known { value: 0.0 };
    }
    let value = spendable / seconds;
    if value.is_finite() { Pressure::Known { value } } else { absent(AbsentReason::UtilizationNotFinite) }
}

/// How much of a window is left to spend up to `limit`, clamped at both ends. A NaN limit stays NaN, as `Math.min`
/// keeps it.
fn spendable_fraction(utilization: f64, limit: f64) -> f64 {
    if limit.is_nan() {
        return f64::NAN;
    }
    let cap = limit.clamp(0.0, 1.0);
    (cap - utilization.clamp(0.0, 1.0)).max(0.0)
}

/// A pressure as an ascending sort key. Discovery sorts first, at `-Infinity`; a bounded absence by its bound.
pub fn pressure_rank(pressure: &Pressure) -> f64 {
    match pressure {
        Pressure::Known { value } => -value,
        Pressure::Absent { lower_bound, .. } => lower_bound.map_or(f64::NEG_INFINITY, |bound| -bound),
    }
}

/// The accounts worth spending. Only the best priority tier is banded: a high-pressure low-priority fallback must
/// not band out the tier the operator preferred, so lower tiers pass through behind it.
pub fn decide_band(snapshot: &BandSnapshot) -> BandDecision {
    let BandSnapshot { accounts, now, tolerance, enabled } = snapshot;
    let passthrough = |reason| BandDecision::Passthrough { reason };
    if !enabled {
        return passthrough(PassthroughReason::Disabled);
    }
    if accounts.len() <= 1 {
        return passthrough(PassthroughReason::SingleCandidate);
    }
    // `Math.min` answers NaN for a NaN priority, and then nothing is in the tier.
    let top = accounts
        .iter()
        .fold(f64::INFINITY, |top, a| if top.is_nan() || a.priority.is_nan() { f64::NAN } else { top.min(a.priority) });
    let tier: Vec<(&BandAccount, Pressure)> =
        accounts.iter().filter(|a| a.priority == top).map(|a| (a, pressure_of(a, *now))).collect();
    let max_known = tier.iter().filter_map(|(_, p)| match p {
        Pressure::Known { value } => Some(*value),
        Pressure::Absent { .. } => None,
    });
    let Some(max_known) = max_known.reduce(f64::max) else {
        return passthrough(PassthroughReason::NoKnownPressure);
    };
    // A tolerance below 1 or a non-finite one would empty the tier; clamped, the maximum always qualifies.
    let ratio = if tolerance.is_finite() && *tolerance > 0.0 { *tolerance } else { 1.0 };
    let floor = max_known.min(max_known / ratio);

    let mut keep = Vec::new();
    for (account, pressure) in &tier {
        match pressure {
            // An unknown account stays in: using it is how its quota is discovered.
            Pressure::Absent { .. } => keep.push(account.index),
            Pressure::Known { value } => {
                if *value >= floor {
                    keep.push(account.index);
                }
            }
        }
    }
    // Top tier first: callers break ties by taking the first acceptable candidate.
    keep.extend(accounts.iter().filter(|a| a.priority != top).map(|a| a.index));
    BandDecision::Banded { keep, floor }
}

#[cfg(test)]
#[path = "band_decision_tests.rs"]
mod tests;
