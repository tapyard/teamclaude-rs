//! Tokens per client key and per usage dimension (`src/client-usage.js`).
//!
//! Lifetime counters per name, plus a tally per 15-minute slot from which the `5h` and `24h` windows are summed.
//! A slot older than the longest window is deleted, so the cost is set by the window and not by uptime.

use std::cell::RefCell;
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value};

use crate::brand::header_names;
use crate::clock;
use crate::js::value::number;
use crate::js::{self, truthy};
use crate::safe_text::{csi_len, is_control_like};
use crate::transport::Headers;

pub const DEFAULT_USAGE_DIMENSION_MAX_KEYS: usize = 500;
pub const USAGE_DIMENSION_VALUE_MAX_LENGTH: usize = 200;

/// Where usage lands once a tracker is at its key cap. Counters are persisted and cumulative, so the cap folds
/// rather than evicts.
pub const OVERFLOW_KEY: &str = "(other)";

pub const USAGE_SLOT_MS: f64 = 15.0 * 60.0 * 1000.0;

/// The windows rolled up for readers, shortest first.
pub const USAGE_WINDOWS: [(&str, f64); 2] = [("5h", 5.0 * 60.0 * 60.0 * 1000.0), ("24h", 24.0 * 60.0 * 60.0 * 1000.0)];

/// The longest window plus one slot: a window starts inside a slot, and overstating it is the safer error.
const RETAINED_SLOTS: i64 = 24 * 4 + 1;

/// The counters of one record or slot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageCounters {
    pub requests: f64,
    pub connections: f64,
    pub input_tokens: f64,
    pub output_tokens: f64,
}

impl UsageCounters {
    fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.connections += other.connections;
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
    }

    fn is_zero(&self) -> bool {
        *self == Self::default()
    }

    /// `Number(s.x) || 0` of each counter of a saved record.
    fn restored(saved: &Value) -> Self {
        let field = |name| saved.get(name).map_or(0.0, js::number_of);
        let or_zero = |x: f64| if x.is_nan() { 0.0 } else { x };
        Self {
            requests: or_zero(field("requests")),
            connections: or_zero(field("connections")),
            input_tokens: or_zero(field("inputTokens")),
            output_tokens: or_zero(field("outputTokens")),
        }
    }

    fn to_map(self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("requests".into(), number(self.requests));
        map.insert("connections".into(), number(self.connections));
        map.insert("inputTokens".into(), number(self.input_tokens));
        map.insert("outputTokens".into(), number(self.output_tokens));
        map
    }
}

#[derive(Debug, Default)]
struct ClientRecord {
    total: UsageCounters,
    last_used: Option<f64>,
    slots: IndexMap<i64, UsageCounters>,
}

fn slot_of(at: f64) -> i64 {
    (at / USAGE_SLOT_MS).floor() as i64
}

impl ClientRecord {
    fn evict(&mut self, now: f64) {
        let cutoff = slot_of(now) - RETAINED_SLOTS;
        self.slots.retain(|slot, _| *slot > cutoff);
    }

    fn windows(&self, now: f64) -> [(&'static str, UsageCounters); 2] {
        USAGE_WINDOWS.map(|(label, span)| {
            let from = slot_of(now - span);
            let mut sum = UsageCounters::default();
            self.slots.iter().filter(|(slot, _)| **slot >= from).for_each(|(_, t)| sum.add(t));
            (label, sum)
        })
    }

    /// Slots of a saved record, bounded at both ends: an old one is outside every window, and one ahead of the
    /// clock would count in every window until the clock caught up.
    fn restore_slots(&mut self, saved: &Value, now: f64) {
        let current = slot_of(now);
        let oldest = current - RETAINED_SLOTS;
        for (key, t) in entries(saved) {
            let slot = js::parse_number(&key);
            if !js::is_integer(slot) || slot <= oldest as f64 || slot > current as f64 || !js::is_object(t) {
                continue;
            }
            self.slots.entry(slot as i64).or_default().add(&UsageCounters::restored(t));
        }
    }
}

/// `Object.entries(value)` of an object or array; nothing for anything else.
fn entries(value: &Value) -> Vec<(String, &Value)> {
    match value {
        Value::Object(map) => js::json::js_order(map).into_iter().map(|(k, v)| (k.clone(), v)).collect(),
        Value::Array(items) => items.iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect(),
        _ => Vec::new(),
    }
}

/// `now: () => Date.now()`.
pub type NowFn = Rc<dyn Fn() -> f64>;

pub struct ClientUsageTracker {
    clients: IndexMap<String, ClientRecord>,
    now: NowFn,
    /// Unbounded for clients, whose names come from the config; set for the header-derived dimensions.
    max_keys: usize,
}

impl Default for ClientUsageTracker {
    fn default() -> Self {
        Self::new(Rc::new(clock::now_ms), usize::MAX)
    }
}

impl ClientUsageTracker {
    pub fn new(now: NowFn, max_keys: usize) -> Self {
        Self { clients: IndexMap::new(), now, max_keys }
    }

    fn ensure(&mut self, name: &str) -> &mut ClientRecord {
        let full = !self.clients.contains_key(name) && self.clients.len() >= self.max_keys;
        let name = if full { OVERFLOW_KEY } else { name };
        self.clients.entry(name.to_string()).or_default()
    }

    /// Book usage against a name; an empty name is dropped.
    pub fn record(&mut self, name: &str, usage: UsageCounters) {
        if name.is_empty() {
            return;
        }
        let now = (self.now)();
        let record = self.ensure(name);
        record.total.add(&usage);
        record.last_used = Some(now);
        // Eviction runs when this write opens a slot, against the same reading of the clock.
        let slot = slot_of(now);
        if !record.slots.contains_key(&slot) {
            record.slots.insert(slot, UsageCounters::default());
            record.evict(now);
        }
        record.slots.entry(slot).or_default().add(&usage);
    }

    fn snapshot(&mut self, now: f64, extra: impl Fn(&ClientRecord, &mut Map<String, Value>)) -> Value {
        let mut out = Map::new();
        for (name, record) in &mut self.clients {
            record.evict(now);
            let mut row = record.total.to_map();
            let last_used = record.last_used.filter(|t| *t != 0.0).and_then(js::date::iso);
            row.insert("lastUsed".into(), last_used.map_or(Value::Null, Value::String));
            extra(record, &mut row);
            out.insert(name.clone(), Value::Object(row));
        }
        Value::Object(out)
    }

    /// The status snapshot: rolled-up windows, left out for a name with nothing in any of them.
    pub fn export(&mut self) -> Value {
        let now = (self.now)();
        self.snapshot(now, |record, row| {
            let windows = record.windows(now);
            if windows.iter().all(|(_, sum)| sum.is_zero()) {
                return;
            }
            let windows: Map<String, Value> =
                windows.into_iter().map(|(label, sum)| (label.to_string(), Value::Object(sum.to_map()))).collect();
            row.insert("windows".into(), Value::Object(windows));
        })
    }

    /// The state-file snapshot: the slots, so that a restart resumes the windows.
    pub fn export_state(&mut self) -> Value {
        let now = (self.now)();
        self.snapshot(now, |record, row| {
            if record.slots.is_empty() {
                return;
            }
            let slots: Map<String, Value> =
                record.slots.iter().map(|(slot, t)| (slot.to_string(), Value::Object(t.to_map()))).collect();
            row.insert("slots".into(), Value::Object(slots));
        })
    }

    /// Restore a saved snapshot, adding to what is already recorded. Malformed entries are skipped.
    pub fn restore(&mut self, saved: &Value) {
        let now = (self.now)();
        for (name, s) in entries(saved) {
            if name.is_empty() || !js::is_object(s) {
                continue;
            }
            let record = self.ensure(&name);
            record.total.add(&UsageCounters::restored(s));
            let t = s.get("lastUsed").filter(|v| truthy(v)).map_or(f64::NAN, |v| js::date::parse(&js::string_of(v)));
            if !t.is_nan() && record.last_used.is_none_or(|last| t > last) {
                record.last_used = Some(t);
            }
            record.restore_slots(&s["slots"], now);
        }
    }
}

/// The same accounting, one tracker per configured dimension (a request header such as a project or a ref).
pub struct UsageDimensionTracker {
    dimensions: IndexMap<String, ClientUsageTracker>,
    now: NowFn,
    max_keys: usize,
}

impl Default for UsageDimensionTracker {
    fn default() -> Self {
        Self::new(Rc::new(clock::now_ms), DEFAULT_USAGE_DIMENSION_MAX_KEYS)
    }
}

impl UsageDimensionTracker {
    pub fn new(now: NowFn, max_keys: usize) -> Self {
        Self { dimensions: IndexMap::new(), now, max_keys }
    }

    fn tracker(&mut self, name: &str) -> Option<&mut ClientUsageTracker> {
        let key = normalize_dimension_name(name)?;
        let (now, max_keys) = (&self.now, self.max_keys);
        Some(self.dimensions.entry(key.to_string()).or_insert_with(|| ClientUsageTracker::new(now.clone(), max_keys)))
    }

    pub fn record(&mut self, dimension: &str, key: &str, usage: UsageCounters) {
        if let Some(tracker) = self.tracker(dimension) {
            tracker.record(key, usage);
        }
    }

    fn snapshot(&mut self, pick: impl Fn(&mut ClientUsageTracker) -> Value) -> Value {
        let mut out = Map::new();
        for (name, tracker) in &mut self.dimensions {
            let rows = pick(tracker);
            if rows.as_object().is_some_and(|r| !r.is_empty()) {
                out.insert(name.clone(), rows);
            }
        }
        Value::Object(out)
    }

    pub fn export(&mut self) -> Value {
        self.snapshot(ClientUsageTracker::export)
    }

    pub fn export_state(&mut self) -> Value {
        self.snapshot(ClientUsageTracker::export_state)
    }

    pub fn restore(&mut self, saved: &Value) {
        for (name, rows) in entries(saved) {
            if let Some(tracker) = self.tracker(&name) {
                tracker.restore(rows);
            }
        }
    }
}

/// One dimension a request contributes to.
#[derive(Clone, Debug, PartialEq)]
pub struct Dimension {
    pub name: String,
    pub key: String,
}

fn configured_dimensions(proxy_config: &Value) -> impl Iterator<Item = (&str, String)> {
    proxy_config["usageDimensions"].as_array().into_iter().flatten().filter_map(|entry| {
        let name = entry["name"].as_str().and_then(normalize_dimension_name)?;
        let header = entry["header"].as_str().and_then(normalize_usage_header_name)?;
        Some((name, header))
    })
}

/// The dimensions one request contributes to, from `proxy.usageDimensions` read per request.
pub fn resolve_usage_dimensions(proxy_config: &Value, headers: &Headers) -> Vec<Dimension> {
    configured_dimensions(proxy_config)
        .filter_map(|(name, header)| {
            // A header of ours may come under either name, whichever the config has.
            let received = header_names(&header).into_iter().find(|header| headers.contains(header)).unwrap_or(header);
            let value = sanitize_usage_dimension_value(&headers.get_all(&received).join(", "))?;
            Some(Dimension { name: name.to_string(), key: value })
        })
        .collect()
}

/// The header names configured as dimensions, lowercased: stripped before forwarding upstream.
pub fn usage_dimension_header_names(proxy_config: &Value) -> IndexSet<String> {
    configured_dimensions(proxy_config).flat_map(|(_, header)| header_names(&header)).collect()
}

/// Where one request's usage is booked: its client and its dimensions.
#[derive(Default)]
pub struct UsageRecorder {
    client: Option<(Rc<RefCell<ClientUsageTracker>>, String)>,
    dimensions: Option<(Rc<RefCell<UsageDimensionTracker>>, Vec<Dimension>)>,
}

impl UsageRecorder {
    /// Nothing to attribute: the sample's `onUsage: null`.
    pub fn is_empty(&self) -> bool {
        self.client.is_none() && self.dimensions.is_none()
    }

    fn book(&self, usage: UsageCounters) {
        if let Some((tracker, key)) = &self.client {
            tracker.borrow_mut().record(key, usage);
        }
        if let Some((tracker, dimensions)) = &self.dimensions {
            let mut tracker = tracker.borrow_mut();
            for dimension in dimensions {
                tracker.record(&dimension.name, &dimension.key, usage);
            }
        }
    }

    pub fn record_request(&self) {
        self.book(UsageCounters { requests: 1.0, ..UsageCounters::default() });
    }

    pub fn on_usage(&self, input_tokens: f64, output_tokens: f64) {
        self.book(UsageCounters { input_tokens, output_tokens, ..UsageCounters::default() });
    }
}

pub fn create_usage_recorder(
    client: Option<&str>,
    client_usage: Option<Rc<RefCell<ClientUsageTracker>>>,
    dimensions: Vec<Dimension>,
    dimension_usage: Option<Rc<RefCell<UsageDimensionTracker>>>,
) -> UsageRecorder {
    UsageRecorder {
        client: client.filter(|c| !c.is_empty()).zip(client_usage).map(|(c, t)| (t, c.to_string())),
        dimensions: dimension_usage.filter(|_| !dimensions.is_empty()).map(|t| (t, dimensions)),
    }
}

/// `^[A-Za-z][A-Za-z0-9_-]{0,63}$` after trimming.
fn normalize_dimension_name(value: &str) -> Option<&str> {
    let name = js::trim(value);
    let valid = name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then_some(name)
}

/// Headers the proxy or the client relies on: a dimension pointed at one would copy a credential into a
/// persisted, status-visible counter name.
const RESERVED_CUSTOM_HEADER_NAMES: [&str; 9] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
    "x-app",
    "x-claude-code-session-id",
    "x-claude-code-agent-id",
    "x-claude-code-parent-agent-id",
    "x-anthropic-additional-protection",
];

fn normalize_usage_header_name(value: &str) -> Option<String> {
    let header = js::trim(value).to_lowercase();
    let token =
        !header.is_empty() && header.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    (token && !RESERVED_CUSTOM_HEADER_NAMES.contains(&header.as_str())).then_some(header)
}

/// A header value made fit for a terminal and a status payload: no escapes or controls, single spaces, capped.
pub fn sanitize_usage_dimension_value(value: &str) -> Option<String> {
    let mut blanked = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        let (len, c) = match csi_len(rest) {
            Some(len) => (len, ' '),
            None => (c.len_utf8(), if is_control_like(c) || js::string::is_space(c) { ' ' } else { c }),
        };
        rest = rest.get(len..).unwrap_or("");
        if c != ' ' || !blanked.ends_with(' ') {
            blanked.push(c);
        }
    }
    let trimmed = js::trim(&blanked);
    if trimmed.is_empty() {
        return None;
    }
    Some(js::utf16_slice(trimmed, 0, USAGE_DIMENSION_VALUE_MAX_LENGTH))
}

#[cfg(test)]
mod tests;
