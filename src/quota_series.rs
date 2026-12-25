//! The stored quota series behind the fleet forecast (`src/quota-series.js`): one sample per account every 15
//! minutes. Kept in a file of its own, since it is the one piece of state that grows with time, and bounded by age
//! and by count whatever the clock says. No sample costs an upstream call.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::config::write_json_atomic;
use crate::error::Result;
use crate::js;

const MINUTE_MS: f64 = 60.0 * 1000.0;
const DAY_MS: f64 = 24.0 * 60.0 * MINUTE_MS;

pub const SAMPLE_INTERVAL_MS: f64 = 15.0 * MINUTE_MS;
pub const SERIES_MAX_AGE_MS: f64 = 7.0 * DAY_MS;
/// Seven days at the interval is 672; the slack covers samples a restart put closer together.
pub const SERIES_MAX_SAMPLES: usize = 800;

/// A file with any other version reads as empty.
const FORMAT_VERSION: f64 = 1.0;

/// Utilization 0 to 1, times epoch ms; `None` where the account had no such reading.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuotaSample {
    pub t: f64,
    pub weekly: Option<f64>,
    pub weekly_reset_at: Option<f64>,
    pub five_hour: Option<f64>,
    pub five_hour_reset_at: Option<f64>,
}

/// The arguments of `record`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuotaReading {
    pub weekly: Option<f64>,
    pub weekly_reset_at: Option<f64>,
    pub five_hour: Option<f64>,
    pub five_hour_reset_at: Option<f64>,
}

/// From the on-disk row `[t, weekly, weeklyResetAt, fiveHour, fiveHourResetAt]`.
fn sample_from_row(row: &Value) -> Option<QuotaSample> {
    let [t, weekly, weekly_reset_at, five_hour, five_hour_reset_at] = row.as_array()?.as_slice() else {
        return None;
    };
    let num = |v: &Value| v.as_f64().filter(|x| x.is_finite());
    Some(QuotaSample {
        t: num(t)?,
        weekly: num(weekly),
        weekly_reset_at: num(weekly_reset_at),
        five_hour: num(five_hour),
        five_hour_reset_at: num(five_hour_reset_at),
    })
}

fn keep_newest(samples: &mut Vec<QuotaSample>) {
    let excess = samples.len().saturating_sub(SERIES_MAX_SAMPLES);
    samples.drain(..excess);
}

/// Samples by account, oldest first.
pub type Series = IndexMap<String, Vec<QuotaSample>>;

#[derive(Debug)]
pub struct QuotaSeries {
    by_account: Series,
    /// Bumped on every change, so a reader can cache what it derives.
    pub revision: u64,
    /// Tells this series from any other of the process: a loaded one can have the revision of the one it replaces.
    pub(crate) instance: u64,
}

thread_local! {
    static INSTANCES: Cell<u64> = const { Cell::new(0) };
}

impl Default for QuotaSeries {
    fn default() -> Self {
        let instance = INSTANCES.get() + 1;
        INSTANCES.set(instance);
        Self { by_account: Series::new(), revision: 0, instance }
    }
}

impl QuotaSeries {
    pub fn new() -> Self {
        Self::default()
    }

    /// From a parsed file. Anything not of the expected shape reads as empty history.
    pub fn from_json(value: &Value) -> Self {
        let mut series = Self::new();
        if value["version"].as_f64() != Some(FORMAT_VERSION) {
            return series;
        }
        let accounts: Vec<(String, &Value)> = match &value["accounts"] {
            Value::Object(map) => js::json::js_order(map).into_iter().map(|(id, rows)| (id.clone(), rows)).collect(),
            Value::Array(items) => items.iter().enumerate().map(|(i, rows)| (i.to_string(), rows)).collect(),
            _ => Vec::new(),
        };
        for (id, rows) in accounts {
            let Some(rows) = rows.as_array().filter(|_| !id.is_empty()) else { continue };
            let mut samples: Vec<QuotaSample> = rows.iter().filter_map(sample_from_row).collect();
            samples.sort_by(|a, b| a.t.total_cmp(&b.t));
            keep_newest(&mut samples);
            if !samples.is_empty() {
                series.by_account.insert(id, samples);
            }
        }
        series
    }

    /// The on-disk form: one compact row per sample.
    pub fn to_json(&self) -> Value {
        let num = |v: Option<f64>| v.map_or(Value::Null, js::value::number);
        let accounts: Map<String, Value> = self
            .by_account
            .iter()
            .map(|(id, samples)| {
                let rows = samples
                    .iter()
                    .map(|s| {
                        json!([
                            js::value::number(s.t),
                            num(s.weekly),
                            num(s.weekly_reset_at),
                            num(s.five_hour),
                            num(s.five_hour_reset_at)
                        ])
                    })
                    .collect();
                (id.clone(), Value::Array(rows))
            })
            .collect();
        json!({"version": 1, "accounts": accounts})
    }

    pub fn all(&self) -> &Series {
        &self.by_account
    }

    pub fn samples(&self, id: &str) -> &[QuotaSample] {
        self.by_account.get(id).map_or(&[], Vec::as_slice)
    }

    /// Record a sample for `id` at `now`, unless the last one is younger than the interval.
    pub fn record(&mut self, id: &str, reading: QuotaReading, now: f64) -> bool {
        if id.is_empty() || !now.is_finite() {
            return false;
        }
        // A last sample "in the future" is a clock that went back; it must not stop the sampling.
        if self.samples(id).last().is_some_and(|last| last.t <= now && now - last.t < SAMPLE_INTERVAL_MS) {
            return false;
        }
        let finite = |v: Option<f64>| v.filter(|x| x.is_finite());
        let samples = self.by_account.entry(id.to_string()).or_default();
        samples.push(QuotaSample {
            t: now,
            weekly: finite(reading.weekly),
            weekly_reset_at: finite(reading.weekly_reset_at),
            five_hour: finite(reading.five_hour),
            five_hour_reset_at: finite(reading.five_hour_reset_at),
        });
        keep_newest(samples);
        self.revision += 1;
        true
    }

    /// Drop the history of accounts not in `live_ids`, and samples too old, later than `now` or past the cap.
    pub fn prune<'a>(&mut self, live_ids: impl IntoIterator<Item = &'a str>, now: f64) -> bool {
        let live: HashSet<&str> = live_ids.into_iter().collect();
        let mut changed = false;
        self.by_account.retain(|id, samples| {
            if !live.contains(id.as_str()) {
                changed = true;
                return false;
            }
            let before = samples.len();
            samples.retain(|s| s.t <= now && now - s.t <= SERIES_MAX_AGE_MS);
            keep_newest(samples);
            changed |= samples.len() != before;
            !samples.is_empty()
        });
        if changed {
            self.revision += 1;
        }
        changed
    }
}

/// Read the series file. A missing, unreadable or corrupt file is empty history.
pub async fn load_quota_series(path: &Path) -> QuotaSeries {
    let Ok(bytes) = tokio::fs::read(path).await else { return QuotaSeries::new() };
    js::parse_bytes(&bytes).map_or_else(|_| QuotaSeries::new(), |value| QuotaSeries::from_json(&value))
}

/// Write the series file atomically and compact: a week of a fleet is thousands of rows. The series is read at the call.
pub fn save_quota_series(path: &Path, series: &QuotaSeries) -> impl Future<Output = Result<()>> + use<> {
    let (path, series) = (path.to_path_buf(), series.to_json());
    async move { write_json_atomic(&path, &series, 0).await }
}

#[cfg(test)]
#[path = "quota_series_tests.rs"]
mod tests;
