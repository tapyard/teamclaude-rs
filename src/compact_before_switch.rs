//! `compactBeforeSwitch` (`src/compact-before-switch.js`): have Claude Code compact a long conversation on the
//! account that still holds its prompt cache, shortly before rotation moves it away.
//!
//! Claude Code compacts and retries by itself on `400 prompt is too long`, so the proxy answers one request of
//! the conversation with that error. Here are the setting, the decision and the record of who was asked; no
//! threshold logic. The answer is the provider's wording for a request it never saw, so every doubt forwards.

use std::rc::Rc;

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::clock;
use crate::js;
use crate::js::value::number;

pub const DEFAULT_MARGIN: f64 = 0.04;
pub const DEFAULT_MIN_BODY_BYTES: f64 = 400_000.0;
pub const DEFAULT_COOLDOWN_SECONDS: f64 = 1800.0;

/// A client session is asked at most once in this long: the turn retried after compaction opens with the
/// summary and keys as a new conversation.
pub const SESSION_GAP_MS: f64 = 2.0 * 60.0 * 1000.0;

/// Bound on each map of the record; eviction can only make a conversation eligible earlier.
pub const MAX_COMPACT_ASKS: usize = 5000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactSettings {
    /// How far below a switch threshold the asking starts (0 to 1).
    pub margin: f64,
    pub min_body_bytes: f64,
    pub cooldown_ms: f64,
}

fn field(value: &Value, valid: impl Fn(f64) -> bool, fallback: f64) -> f64 {
    value.as_f64().filter(|n| valid(*n)).unwrap_or(fallback)
}

/// The setting as the decision reads it, `None` when off. `true` or an object is on; a field that is not a
/// usable number takes its default.
pub fn resolve_compact_before_switch(raw: &Value) -> Option<CompactSettings> {
    if *raw != Value::Bool(true) && !raw.is_object() {
        return None;
    }
    Some(CompactSettings {
        margin: field(&raw["margin"], |n| n > 0.0 && n < 1.0, DEFAULT_MARGIN),
        min_body_bytes: field(&raw["minBodyBytes"], |n| n > 0.0, DEFAULT_MIN_BODY_BYTES),
        cooldown_ms: field(&raw["cooldownSeconds"], |n| n > 0.0, DEFAULT_COOLDOWN_SECONDS) * 1000.0,
    })
}

/// When a request was answered and how large its body was.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AskRecord {
    pub at: f64,
    pub bytes: f64,
}

/// Who was already asked. One per fleet, in memory only. `conversations` is keyed by pin key, which is what
/// lets the compaction request itself through; `sessions` by client session id.
pub struct CompactAsks {
    pub conversations: IndexMap<String, AskRecord>,
    pub sessions: IndexMap<String, AskRecord>,
    max_entries: usize,
    now: Rc<dyn Fn() -> f64>,
    /// Requests answered this way since start, for status.
    pub asked: u64,
}

impl Default for CompactAsks {
    fn default() -> Self {
        Self::new(Rc::new(clock::now_ms), MAX_COMPACT_ASKS)
    }
}

/// Insertion order is recency, which is what the cap evicts by.
fn put(map: &mut IndexMap<String, AskRecord>, key: &str, record: AskRecord, max_entries: usize) {
    map.shift_remove(key);
    let excess = (map.len() + 1).saturating_sub(max_entries).min(map.len());
    map.drain(..excess);
    map.insert(key.to_string(), record);
}

impl CompactAsks {
    pub fn new(now: Rc<dyn Fn() -> f64>, max_entries: usize) -> Self {
        Self { conversations: IndexMap::new(), sessions: IndexMap::new(), max_entries, now, asked: 0 }
    }

    pub fn now(&self) -> f64 {
        (self.now)()
    }

    /// Why this request must not be asked (`conversation-cooldown`, `session-gap`, `session-smaller`), or
    /// `None`. A compacted conversation still above the minimum is asked again only once it has grown back.
    pub fn blocks(
        &self,
        pin_key: &str,
        session_id: &str,
        body_bytes: f64,
        cooldown_ms: f64,
        now: f64,
    ) -> Option<&'static str> {
        if self.conversations.get(pin_key).is_some_and(|c| now - c.at < cooldown_ms) {
            return Some("conversation-cooldown");
        }
        let session = self.sessions.get(session_id).filter(|s| now - s.at < cooldown_ms)?;
        if now - session.at < SESSION_GAP_MS {
            return Some("session-gap");
        }
        (body_bytes < session.bytes).then_some("session-smaller")
    }

    /// Record that a request was answered. The session entry keeps the largest body asked while its cooldown
    /// runs.
    pub fn record(&mut self, pin_key: &str, session_id: &str, body_bytes: f64, cooldown_ms: f64) {
        let now = self.now();
        self.sweep(cooldown_ms, now);
        let bytes = match self.sessions.get(session_id) {
            Some(prior) if now - prior.at < cooldown_ms => prior.bytes.max(body_bytes),
            _ => body_bytes,
        };
        put(&mut self.conversations, pin_key, AskRecord { at: now, bytes: body_bytes }, self.max_entries);
        put(&mut self.sessions, session_id, AskRecord { at: now, bytes }, self.max_entries);
        self.asked += 1;
    }

    /// Drop every entry older than the cooldown.
    pub fn sweep(&mut self, cooldown_ms: f64, now: f64) {
        for map in [&mut self.conversations, &mut self.sessions] {
            map.retain(|_, record| now - record.at < cooldown_ms);
        }
    }
}

/// The setting as status reports it, read from the live config.
pub fn compact_before_switch_status(raw: &Value, asks: Option<&CompactAsks>) -> Value {
    let asked = asks.map_or(0, |a| a.asked);
    match resolve_compact_before_switch(raw) {
        None => json!({"enabled": false, "asked": asked}),
        Some(s) => json!({
            "enabled": true,
            "margin": number(s.margin),
            "minBodyBytes": number(s.min_body_bytes),
            "cooldownSeconds": number(s.cooldown_ms / 1000.0),
            "asked": asked,
        }),
    }
}

/// One quota window of the account holding a conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct SwitchWindow {
    /// `unified5h`, `unified7d`, `unified7dFable`, …
    pub bucket: String,
    /// For this request's model, 0 to 1.
    pub utilization: Option<f64>,
    pub threshold: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactDecision {
    pub ask: bool,
    /// Why not, or `near-threshold` when asking.
    pub reason: &'static str,
    /// The window inside the margin, when asking.
    pub window: Option<SwitchWindow>,
}

/// What the server knows of a request: the feature's setting, the body size and the conversation's account.
#[derive(Clone, Copy)]
pub struct CompactFacts<'a> {
    pub settings: Option<CompactSettings>,
    pub body_bytes: f64,
    pub pin_key: Option<&'a str>,
    pub session_id: Option<&'a str>,
    /// Empty or `None`: no account holds the conversation.
    pub windows: Option<&'a [SwitchWindow]>,
    pub asks: &'a CompactAsks,
}

/// Whether this request is answered with the compaction error. Asked only when some window is inside the margin
/// and none is at its threshold: an account at a threshold cannot serve the compaction request. Reads only.
pub fn decide_compact_before_switch(facts: CompactFacts<'_>) -> CompactDecision {
    let no = |reason| CompactDecision { ask: false, reason, window: None };
    let Some(settings) = facts.settings else { return no("off") };
    let (Some(session_id), Some(pin_key)) =
        (facts.session_id.filter(|s| !s.is_empty()), facts.pin_key.filter(|k| !k.is_empty()))
    else {
        return no("no-session");
    };
    if facts.body_bytes.is_nan() || facts.body_bytes < settings.min_body_bytes {
        return no("small-body");
    }
    let Some(windows) = facts.windows.filter(|w| !w.is_empty()) else { return no("no-account") };
    let known = || windows.iter().filter_map(|w| Some((w, w.utilization.filter(|u| u.is_finite())?)));
    if known().any(|(w, u)| u >= w.threshold) {
        return no("at-threshold");
    }
    let Some((near, _)) = known().find(|(w, u)| *u >= w.threshold - settings.margin) else { return no("not-near") };
    let now = facts.asks.now();
    if let Some(blocked) = facts.asks.blocks(pin_key, session_id, facts.body_bytes, settings.cooldown_ms, now) {
        return no(blocked);
    }
    CompactDecision { ask: true, reason: "near-threshold", window: Some(near.clone()) }
}

/// The two numbers of the error message, from the body size alone: `tokens` is bytes / 4, `maximum` the largest
/// multiple of 1000 strictly below it. It is not a model's context limit.
pub fn prompt_too_long_counts(body_bytes: f64) -> (f64, f64) {
    let tokens = (body_bytes / 4.0).ceil().max(2.0);
    let maximum = (((tokens - 1.0) / 1000.0).floor() * 1000.0).max(1.0);
    (tokens, maximum)
}

/// The API's own error body for a prompt over the context limit.
pub fn prompt_too_long_body(body_bytes: f64) -> String {
    let (tokens, maximum) = prompt_too_long_counts(body_bytes);
    let message = format!("prompt is too long: {} tokens > {} maximum", js::to_string(tokens), js::to_string(maximum));
    js::stringify(&json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}))
}

#[cfg(test)]
mod tests;
