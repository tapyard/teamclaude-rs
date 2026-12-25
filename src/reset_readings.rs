//! The last reading of each account's reset grants (`src/reset-readings.js`).
//!
//! Spend handles belong only in memory, keyed by the exact live account. Never attach them to accounts, normalized
//! usage or saved quota.

use std::cell::RefCell;
use std::rc::Weak;

use serde_json::Value;

use crate::account_manager::{AccountRef, WeakAccount};
use crate::js;
use crate::provider::Provider;
use crate::safe_text::safe_line;
use crate::transport::Headers;

pub const RESET_OPEN_TTL_MS: f64 = 5.0 * 60_000.0;
pub const RESET_CLAIM_TTL_MS: f64 = 15.0 * 60_000.0;
pub const RESET_READ_FLOOR_MS: f64 = 2.0 * 60_000.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResetReading {
    /// A Claude reset status (`claude_resets`).
    pub reset: Option<Value>,
    /// Codex reset credits (`codex_reset_credits`).
    pub credits: Option<Value>,
    pub seen_at: Option<f64>,
    /// Last success or HTTP 429, for the panel's floor.
    pub read_at: Option<f64>,
    pub error: Option<String>,
    pub retry_at: Option<f64>,
}

thread_local! {
    /// The sample's `WeakMap`: entries of accounts that are gone are dropped at the next write.
    static READINGS: RefCell<Vec<(WeakAccount, ResetReading)>> = RefCell::default();
}

pub fn reset_reading(account: &AccountRef) -> Option<ResetReading> {
    let key = account.downgrade();
    READINGS.with_borrow(|all| all.iter().find(|(a, _)| Weak::ptr_eq(a, &key)).map(|(_, r)| r.clone()))
}

/// Record an actual read, not a cache hit. A failed one keeps the last grants. `read` is the reader's result:
/// `reset` or `credits`, `error`, `status`, `retryAt`.
pub fn remember_reset_reading(account: &AccountRef, provider: Provider, read: &Value, at: f64) {
    let previous = reset_reading(account).unwrap_or_default();
    let claude = provider == Provider::Anthropic;
    let valid = if claude { js::truthy(&read["reset"]) } else { read["credits"].is_array() };
    let error = Some(&read["error"]).filter(|e| js::truthy(e)).map(js::string_of).or_else(|| {
        let what = if claude { "status" } else { "credits" };
        (!valid).then(|| format!("could not read reset {what}"))
    });
    let reading = match error {
        Some(error) => ResetReading {
            read_at: if read["status"].as_f64() == Some(429.0) { Some(at) } else { previous.read_at },
            error: Some(safe_line(&error, 120)),
            retry_at: read["retryAt"].as_f64().filter(|t| t.is_finite()),
            ..previous
        },
        None => ResetReading {
            reset: claude.then(|| read["reset"].clone()),
            credits: (!claude).then(|| read["credits"].clone()),
            seen_at: Some(at),
            read_at: Some(at),
            error: None,
            retry_at: None,
        },
    };
    let key = account.downgrade();
    READINGS.with_borrow_mut(|all| {
        all.retain(|(a, _)| a.strong_count() > 0 && !Weak::ptr_eq(a, &key));
        all.push((key, reading));
    });
}

/// The time a response's `Retry-After` names: delay seconds or an HTTP date.
pub fn reset_retry_at(headers: &Headers, now: f64) -> Option<f64> {
    let value = headers.get("retry-after").filter(|v| !js::trim(v).is_empty())?;
    let seconds = js::parse_number(value);
    let at = if seconds.is_finite() { now + seconds.max(0.0) * 1000.0 } else { js::date::parse(value) };
    at.is_finite().then(|| now.max(at))
}

#[cfg(test)]
#[path = "reset_readings_tests.rs"]
mod tests;
