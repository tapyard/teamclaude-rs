//! A weekly spending limit per client key (`src/usage/limits.js`, `proxy.clientKeys[].weeklyUsd`).
//!
//! The gate reads an in-memory counter, never the database. A request's cost is known only when its stream closes,
//! so those already in flight when a key crosses its figure are served.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::js::{self, date::iso_string};
use crate::usage::db::{Store, guard, sql_error};
use crate::usage::record::DimKind;

const WEEK_MS: f64 = 604_800_000.0;
// 1 January 1970 was a Thursday; weeks run from Monday 00:00 UTC.
const WEEK_ANCHOR_MS: f64 = 259_200_000.0;
const MICRO_PER_USD: f64 = 1_000_000.0;
// Below a cent the figures in status and in the refusal would read $0.00.
const MIN_USD: f64 = 0.01;

pub fn week_index(ts: f64) -> f64 {
    ((ts + WEEK_ANCHOR_MS) / WEEK_MS).floor()
}

pub fn week_start(index: f64) -> f64 {
    index * WEEK_MS - WEEK_ANCHOR_MS
}

/// The limit of a `clientKeys` entry that states one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WeeklyLimit {
    /// Micro-dollars.
    Micro(f64),
    /// An unreadable figure refuses the key rather than leaving it unlimited.
    Invalid,
}

/// `None` when the entry sets no limit.
pub fn weekly_limit_for(entry: &Value) -> Option<WeeklyLimit> {
    let figure = entry.get("weeklyUsd")?;
    let micro = figure.as_f64().filter(|f| *f >= MIN_USD).map(|f| js::round(f * MICRO_PER_USD));
    Some(micro.filter(|m| js::is_safe_integer(*m)).map_or(WeeklyLimit::Invalid, WeeklyLimit::Micro))
}

#[derive(Debug, Default)]
pub struct WeeklyLimiter {
    /// Week to client to micro-dollars. Two weeks are kept, so a clock stepping across a boundary and back does not
    /// lose the week in progress.
    weeks: HashMap<i64, HashMap<String, f64>>,
}

impl WeeklyLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a request's cost to its client's week. Every named client is counted, so a limit added by a reload
    /// starts from the week's real spend.
    pub fn book(&mut self, client: &str, micro: f64, ts: f64) {
        if client.is_empty() || micro.is_nan() || micro <= 0.0 {
            return;
        }
        let week = week_index(ts) as i64;
        let known = self.weeks.contains_key(&week);
        *self.weeks.entry(week).or_default().entry(client.to_string()).or_default() += micro;
        // The oldest week other than the one being booked: after a clock that ran ahead and came back, this week is
        // the oldest of the three.
        if !known
            && self.weeks.len() > 2
            && let Some(oldest) = self.weeks.keys().copied().filter(|k| *k != week).min()
        {
            self.weeks.remove(&oldest);
        }
    }

    pub fn spent(&self, client: &str, ts: f64) -> f64 {
        self.weeks.get(&(week_index(ts) as i64)).and_then(|w| w.get(client)).copied().unwrap_or(0.0)
    }

    /// Read the current week's spend back from the history, so a restart continues the week. A store that is off or
    /// fails leaves the counters at zero.
    pub fn seed(&mut self, store: &Store, ts: f64) {
        let week = week_index(ts);
        let sql = store.sql.get();
        let read = || {
            store.with_db(|db| {
                let mut statement = db.prepare_cached(sql.week_spend).map_err(sql_error)?;
                let bounds = [week_start(week), week_start(week + 1.0)];
                let mut rows = statement.query(bounds).map_err(sql_error)?;
                let dims = store.dims.borrow();
                let mut spend = HashMap::new();
                while let Some(row) = rows.next().map_err(sql_error)? {
                    let id: i64 = row.get(0).map_err(sql_error)?;
                    let micro: f64 = row.get::<_, Option<f64>>(1).map_err(sql_error)?.unwrap_or(0.0);
                    let caller = dims.get(&DimKind::Caller).and_then(|d| d.by_id.get(&id));
                    if let Some(caller) = caller.filter(|c| !c.is_empty() && micro > 0.0) {
                        spend.insert(caller.clone(), micro);
                    }
                }
                Ok(Some(spend))
            })
        };
        if let Some(spend) = guard(store, "limit-seed", read, None) {
            self.weeks.insert(week as i64, spend);
        }
    }
}

fn usd(micro: f64) -> String {
    format!("${}", js::to_fixed(micro / MICRO_PER_USD, 2))
}

fn dollars(micro: f64) -> Value {
    js::value::number(js::round(micro / 10_000.0) / 100.0)
}

fn resets_at(ts: f64) -> String {
    iso_string(week_start(week_index(ts) + 1.0))
}

fn limited_keys(proxy_config: &Value) -> Vec<(&str, WeeklyLimit)> {
    let keys = proxy_config["clientKeys"].as_array().map_or(&[][..], Vec::as_slice);
    keys.iter()
        .filter_map(|entry| {
            let limit = weekly_limit_for(entry)?;
            // Trimmed, as the key gate names the client it authenticates.
            let name = js::trim(entry["name"].as_str()?);
            (!name.is_empty()).then_some((name, limit))
        })
        .collect()
}

/// Every client key with a limit and what it has spent against it, for `/teamclaude/status`.
pub fn client_limit_status(limiter: &WeeklyLimiter, proxy_config: &Value, ts: f64) -> Vec<Value> {
    limited_keys(proxy_config)
        .into_iter()
        .map(|(name, limit)| {
            let WeeklyLimit::Micro(limit) = limit else { return json!({"name": name, "invalid": true}) };
            let spent = limiter.spent(name, ts);
            json!({
                "name": name,
                "weeklyUsd": dollars(limit),
                "spentUsd": dollars(spent),
                "remainingUsd": dollars((limit - spent).max(0.0)),
                "resetsAt": resets_at(ts),
            })
        })
        .collect()
}

/// The refusal for a client key at or over its limit. A request without a named key cannot be limited.
pub fn limit_refusal(limiter: &WeeklyLimiter, proxy_config: &Value, client: Option<&str>, ts: f64) -> Option<String> {
    let client = client.filter(|c| !c.is_empty())?;
    let (_, limit) = limited_keys(proxy_config).into_iter().find(|(name, _)| *name == client)?;
    let WeeklyLimit::Micro(limit) = limit else {
        return Some("this key's weeklyUsd is not a number of at least 0.01, so the key is refused".into());
    };
    let spent = limiter.spent(client, ts);
    (spent >= limit).then(|| {
        format!(
            "weekly spending limit of {} reached (spent {}); it resets at {}",
            usd(limit),
            usd(spent),
            resets_at(ts)
        )
    })
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
