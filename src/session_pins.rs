//! Operator pins (`src/session-pins.js`): one client session held on one named account (`teamclaude switch`).
//!
//! Not the tracker's cache-affinity pins. The account is stored by name and resolved per request, since a reload
//! can renumber accounts. In memory only and bounded.

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::js::{self, utf16_slice};
use crate::session_tracker::SESSION_KNOWN_TTL_MS;

pub const MAX_SESSION_PINS: usize = 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct SessionPin {
    /// The account name the operator chose.
    pub account: String,
    pub since: f64,
    /// When it was set or last applied to a request.
    pub last_used: f64,
}

#[derive(Debug)]
pub struct SessionPins {
    /// Insertion order is use order, since `get` re-inserts what it touches.
    pub pins: IndexMap<String, SessionPin>,
    pub ttl_ms: f64,
}

impl Default for SessionPins {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionPins {
    pub fn new() -> Self {
        Self::with_ttl(SESSION_KNOWN_TTL_MS)
    }

    pub fn with_ttl(ttl_ms: f64) -> Self {
        Self { pins: IndexMap::new(), ttl_ms }
    }

    /// Pin `session_id` to `account`, or clear its pin with `None`. Whether a pin was there before.
    pub fn set(&mut self, session_id: &str, account: Option<&str>, now: f64) -> bool {
        self.sweep(now);
        let had = self.pins.shift_remove(session_id).is_some();
        let Some(account) = account else { return had };
        // At the cap the pin used longest ago goes.
        while self.pins.len() >= MAX_SESSION_PINS {
            self.pins.shift_remove_index(0);
        }
        self.pins.insert(session_id.into(), SessionPin { account: account.into(), since: now, last_used: now });
        had
    }

    /// The account name the session is pinned to. A hit counts as use.
    pub fn get(&mut self, session_id: Option<&str>, now: f64) -> Option<String> {
        let id = session_id.filter(|id| !id.is_empty())?;
        let mut pin = self.pins.shift_remove(id)?;
        if now - pin.last_used > self.ttl_ms {
            return None;
        }
        pin.last_used = now;
        let account = pin.account.clone();
        self.pins.insert(id.into(), pin);
        Some(account)
    }

    /// As `get` without counting as use: a reader that polls must not keep a pin alive.
    pub fn peek(&self, session_id: Option<&str>, now: f64) -> Option<String> {
        let pin = self.pins.get(session_id.filter(|id| !id.is_empty())?)?;
        (now - pin.last_used <= self.ttl_ms).then(|| pin.account.clone())
    }

    /// Follow an account rename.
    pub fn rename(&mut self, from: &str, to: &str) {
        if from.is_empty() || to.is_empty() || from == to {
            return;
        }
        for pin in self.pins.values_mut().filter(|pin| pin.account == from) {
            pin.account = to.into();
        }
    }

    /// Drop every pin idle past the window.
    pub fn sweep(&mut self, now: f64) {
        let ttl = self.ttl_ms;
        self.pins.retain(|_, pin| now - pin.last_used <= ttl);
    }

    /// The live pins for status, most recently used first. The id is shortened unless `detail`
    /// (`proxy.sessionDetail`): status is readable by every client key.
    pub fn list(&mut self, detail: bool, now: f64) -> Vec<Value> {
        self.sweep(now);
        self.pins
            .iter()
            .rev()
            .map(|(id, pin)| {
                let mut row = serde_json::Map::new();
                row.insert("session".into(), json!(utf16_slice(id, 0, 8)));
                if detail {
                    row.insert("id".into(), json!(id));
                }
                row.insert("account".into(), json!(pin.account));
                row.insert("since".into(), js::value::number(pin.since));
                row.insert("lastUsed".into(), js::value::number(pin.last_used));
                Value::Object(row)
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "session_pins_tests.rs"]
mod tests;
