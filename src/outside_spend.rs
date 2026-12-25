//! Outside spend (`src/outside-spend.js`): the share of a weekly window spent somewhere other than this proxy.
//!
//! Between two fresh readings of one window, a rise while the proxy served nothing on the account was spent
//! outside; an interval with any request served is unattributable and not counted. So the figure is a floor.

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::js::{self, date::iso_string};

/// A reset this far from the stored one starts a new window.
const WINDOW_RESET_TOLERANCE_MS: f64 = 60.0 * 60.0 * 1000.0;

/// A drop larger than this is a window reset even when no reset stamp moved; a smaller one is reading noise.
const RESET_DROP: f64 = 0.05;

/// How long after a request ends the account still counts as busy: the usage endpoint can trail a response.
pub const OUTSIDE_SPEND_SETTLE_MS: f64 = 2.0 * 60.0 * 1000.0;

/// One key per weekly window: a probe reports Fable and Sonnet both in a dedicated field and in `scopedWeekly`.
pub fn outside_spend_key(bucket: &str) -> &str {
    match bucket {
        "scoped:fable" => "unified7dFable",
        "scoped:sonnet" => "unified7dSonnet",
        _ => bucket,
    }
}

/// What a view says it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutsideSpendState {
    Measured,
    NotMeasurable,
    NotObserved,
}

impl OutsideSpendState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::NotMeasurable => "not_measurable",
            Self::NotObserved => "not_observed",
        }
    }
}

/// The public view of one window. `share` is `None` unless measured, so no answer never reads as zero.
#[derive(Clone, Debug, PartialEq)]
pub struct OutsideSpendView {
    pub share: Option<f64>,
    pub state: OutsideSpendState,
    pub since: Option<String>,
}

impl OutsideSpendView {
    pub fn to_json(&self) -> Value {
        json!({
            "share": self.share.map_or(Value::Null, js::value::number),
            "state": self.state.as_str(),
            "since": self.since,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Slot {
    last_u: f64,
    /// The highest reading of the window so far.
    peak_u: f64,
    last_at: f64,
    last_activity: String,
    reset_at: Option<f64>,
    share: f64,
    idle_intervals: f64,
    intervals: f64,
    since: f64,
}

fn fresh_slot(utilization: f64, reset_at: Option<f64>, activity: &str, now: f64) -> Slot {
    Slot {
        last_u: utilization,
        peak_u: utilization,
        last_at: now,
        last_activity: activity.into(),
        reset_at,
        share: 0.0,
        idle_intervals: 0.0,
        intervals: 0.0,
        since: now,
    }
}

#[derive(Debug, Default)]
pub struct OutsideSpendTracker {
    /// (account index, bucket) to its window.
    state: IndexMap<(i64, String), Slot>,
}

impl OutsideSpendTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a fresh reading of one weekly window. `activity` changes whenever a request is dispatched to the
    /// account, so equal stamps at both ends of an interval mean the proxy served nothing on it in between.
    pub fn observe(
        &mut self,
        index: i64,
        bucket: &str,
        utilization: f64,
        reset_at: Option<f64>,
        activity: &str,
        now: f64,
    ) {
        if !utilization.is_finite() {
            return;
        }
        let key = (index, bucket.to_string());
        let Some(s) = self.state.get_mut(&key) else {
            self.state.insert(key, fresh_slot(utilization, reset_at, activity, now));
            return;
        };
        // Windows only move forward: an earlier reset is a disagreeing source and is ignored.
        let reset_moved =
            matches!((reset_at, s.reset_at), (Some(new), Some(old)) if new - old > WINDOW_RESET_TOLERANCE_MS);
        let reset_passed = s.reset_at.is_some_and(|at| now >= at);
        let dropped = utilization < s.last_u - RESET_DROP;
        if reset_moved || reset_passed || dropped {
            *s = fresh_slot(utilization, reset_at, activity, now);
            return;
        }
        s.intervals += 1.0;
        if activity == s.last_activity {
            s.idle_intervals += 1.0;
            // Only a rise above the window's highest reading is new spend, or a wobble would count twice.
            let rise = utilization - s.peak_u;
            if rise > 0.0 {
                s.share += rise;
            }
        }
        // Every reading raises the mark, served or not.
        if utilization > s.peak_u {
            s.peak_u = utilization;
        }
        s.last_u = utilization;
        s.last_at = now;
        s.last_activity = activity.into();
        if let Some(new) = reset_at
            && s.reset_at.is_none_or(|old| new > old)
        {
            s.reset_at = Some(new);
        }
    }

    /// A window whose reset has passed with no new reading reads as not observed.
    pub fn view(&self, index: i64, bucket: &str, now: f64) -> OutsideSpendView {
        match self.state.get(&(index, bucket.to_string())) {
            Some(s) if s.reset_at.is_none_or(|at| now < at) => view_of(s),
            _ => OutsideSpendView { share: None, state: OutsideSpendState::NotObserved, since: None },
        }
    }

    /// Every window tracked for an account, by bucket.
    pub fn view_all(&self, index: i64, now: f64) -> IndexMap<String, OutsideSpendView> {
        self.state
            .keys()
            .filter(|(i, _)| *i == index)
            .map(|(_, bucket)| (bucket.clone(), self.view(index, bucket, now)))
            .collect()
    }

    /// Forget an account's windows.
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

    /// The state-file form. The activity stamp is process-local, so it is not saved.
    pub fn export(&self, index: i64) -> Value {
        let mut out = Map::new();
        for ((i, bucket), s) in &self.state {
            if *i != index {
                continue;
            }
            out.insert(
                bucket.clone(),
                json!({
                    "lastU": js::value::number(s.last_u),
                    "peakU": js::value::number(s.peak_u),
                    "lastAt": js::value::number(s.last_at),
                    "resetAt": s.reset_at.map_or(Value::Null, js::value::number),
                    "share": js::value::number(s.share),
                    "idleIntervals": js::value::number(s.idle_intervals),
                    "intervals": js::value::number(s.intervals),
                    "since": js::value::number(s.since),
                }),
            );
        }
        Value::Object(out)
    }

    /// Restore saved windows. The interval spanning the restart counts as served: the proxy cannot know what it
    /// did while it was down.
    pub fn restore(&mut self, index: i64, saved: &Value, now: f64) {
        let Some(saved) = saved.as_object() else { return };
        for (bucket, v) in saved {
            if bucket.is_empty() || !v.is_object() {
                continue;
            }
            let num = |name: &str| v[name].as_f64().filter(|x| x.is_finite());
            let (Some(last_u), Some(last_at), Some(since)) = (num("lastU"), num("lastAt"), num("since")) else {
                continue;
            };
            let reset_at = num("resetAt");
            if reset_at.is_some_and(|at| now >= at) {
                continue;
            }
            let count = |name: &str| num(name).map_or(0.0, |x| x.trunc().max(0.0));
            self.state.insert(
                (index, bucket.clone()),
                Slot {
                    last_u,
                    peak_u: num("peakU").filter(|peak| *peak >= last_u).unwrap_or(last_u),
                    last_at,
                    last_activity: "restored".into(),
                    reset_at,
                    share: num("share").map_or(0.0, |x| x.max(0.0)),
                    idle_intervals: count("idleIntervals"),
                    intervals: count("intervals"),
                    since,
                },
            );
        }
    }
}

fn view_of(s: &Slot) -> OutsideSpendView {
    let since = Some(iso_string(s.since));
    let (share, state) = if s.idle_intervals > 0.0 {
        (Some(s.share), OutsideSpendState::Measured)
    } else if s.intervals > 0.0 {
        (None, OutsideSpendState::NotMeasurable)
    } else {
        (None, OutsideSpendState::NotObserved)
    };
    OutsideSpendView { share, state, since }
}

#[cfg(test)]
#[path = "outside_spend_tests.rs"]
mod tests;
