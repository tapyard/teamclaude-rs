//! Accounts signed in with `teamrouter login --long-lived` (`src/long-lived.js`).
//!
//! The token of such a sign-in lasts a year, is never refreshed and serves inference only: the profile and usage
//! endpoints answer it 403. So whatever would refresh it or read those leaves the account alone, and its quota is
//! what the answers to its own requests state.

use serde_json::Value;

/// How many days ahead of the token's expiry status and the log start to warn.
pub const LONG_LIVED_WARN_DAYS: f64 = 14.0;

/// Whether a config entry (or a status row) holds such a token. An `importFrom` entry takes its token from a
/// sign-in that is refreshed, so the mark means nothing there.
pub fn is_long_lived(entry: &Value) -> bool {
    entry["longLived"] == Value::Bool(true) && !crate::js::truthy(&entry["importFrom"])
}
