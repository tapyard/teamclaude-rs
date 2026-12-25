//! Model families, quota buckets, and the byte scanners that read a request body (`src/model.js`).
//!
//! The scanners never parse the body: it can be many megabytes and they run on nearly every request.

use indexmap::IndexSet;
use serde_json::{Map, Value};

use crate::js;

/// A request targets the Fable family when its model id names it; Fable has a weekly bucket of its own.
pub fn is_fable_model(model: Option<&str>) -> bool {
    model.is_some_and(|m| m.to_ascii_lowercase().contains("fable"))
}

/// The family a request belongs to; unknown ids are `other`.
pub fn model_family(model: Option<&str>) -> &'static str {
    let Some(model) = model.filter(|m| !m.is_empty()) else { return "other" };
    let lower = model.to_ascii_lowercase();
    ["fable", "sonnet", "opus", "haiku"].into_iter().find(|f| lower.contains(f)).unwrap_or("other")
}

/// A family as the operator reads it.
pub fn family_label(family: &str) -> String {
    if family == "other" {
        return "other models".into();
    }
    let mut chars = family.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// The families an account sits out because its plan wants usage credits for them, as of `now`. Reads the live
/// records (by family, `until` in ms) and the status payload's (a list, `until` as an ISO string) alike.
pub fn held_family_refusals(refusals: &Value, now: f64) -> IndexSet<String> {
    let list: Vec<&Value> = match refusals {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => js::json::js_order(map).into_iter().map(|(_, v)| v).collect(),
        _ => Vec::new(),
    };
    let mut held = IndexSet::new();
    for r in list {
        let until = match &r["until"] {
            Value::String(s) => js::date::parse(s),
            other => other.as_f64().unwrap_or(f64::NAN),
        };
        if let Some(family) = r["family"].as_str()
            && until.is_finite()
            && until > now
        {
            held.insert(family.to_string());
        }
    }
    held
}

/// `maxUsage[bucket] ?? maxUsage.default`.
fn bucket_entry<'a>(table: &'a Value, bucket: &str) -> &'a Value {
    let own = &table[bucket];
    if own.is_null() { &table["default"] } else { own }
}

/// A per-account usage cap for one bucket: a bare number caps every bucket, a table those it lists.
pub fn resolve_max_usage(max_usage: &Value, bucket: &str) -> Option<f64> {
    match max_usage {
        Value::Number(n) => n.as_f64(),
        Value::Object(_) => bucket_entry(max_usage, bucket).as_f64(),
        _ => None,
    }
}

/// The money cap (`maxSpend`, written in major units) in minor units. `exponent` is the `spend` record's, so
/// that cap and month-to-date figure are compared in one unit.
pub fn resolve_max_spend_minor(max_spend: Option<f64>, exponent: Option<f64>) -> Option<f64> {
    let max_spend = max_spend.filter(|x| x.is_finite() && *x >= 0.0)?;
    let exponent = exponent.unwrap_or(2.0);
    if !js::is_integer(exponent) || !(0.0..=6.0).contains(&exponent) {
        return None;
    }
    Some(js::round(max_spend * 10f64.powf(exponent)))
}

/// Whether the month's money cap is spent. A cap of 0 means "not one cent": an account that billed nothing is
/// still under it. Only an account that can bill (`enabled`) is judged.
pub fn spend_cap_reached(
    max_spend: Option<f64>,
    enabled: bool,
    used_minor: Option<f64>,
    exponent: Option<f64>,
) -> bool {
    if !enabled {
        return false;
    }
    let Some(cap) = resolve_max_spend_minor(max_spend, exponent) else { return false };
    let used = used_minor.filter(|u| !u.is_nan()).unwrap_or(0.0);
    used > 0.0 && used >= cap
}

/// The switch threshold of one bucket on one account: its table's entry, its own default or bare number, then
/// the fleet's value, so an account listing one bucket still inherits the fleet's others.
pub fn resolve_switch_threshold(account_threshold: &Value, bucket: &str, fleet_value: f64) -> f64 {
    let own = match account_threshold {
        Value::Number(n) => n.as_f64(),
        Value::Object(_) => bucket_entry(account_threshold, bucket).as_f64(),
        _ => None,
    };
    own.unwrap_or(fleet_value)
}

/// Every bucket a `switchThreshold`/`maxUsage` table can be keyed by, apart from `default`.
pub const THRESHOLD_BUCKET_KEYS: [&str; 6] =
    ["unified5h", "unified7d", "unified7dSonnet", "unified7dFable", "tokens", "requests"];

/// The fleet's threshold for one bucket, rebuilt from the split status payload. 0.98 mirrors
/// `DEFAULT_SWITCH_THRESHOLD` of the account manager.
pub fn resolve_fleet_threshold(switch_threshold: &Value, switch_thresholds: &Value, bucket: &str) -> f64 {
    if js::is_object(switch_thresholds)
        && let Some(v) = bucket_entry(switch_thresholds, bucket).as_f64()
    {
        return v;
    }
    switch_threshold.as_f64().unwrap_or(0.98)
}

/// One bucket an account's own threshold moves away from the fleet's.
#[derive(Clone, Debug, PartialEq)]
pub struct ThresholdDiff {
    /// `default` or one of `THRESHOLD_BUCKET_KEYS`.
    pub bucket: String,
    pub value: f64,
}

/// Which buckets an account's own `switchThreshold` moves away from what the fleet alone resolves them to.
pub fn switch_threshold_diffs(account_threshold: &Value, fleet_for: impl Fn(&str) -> f64) -> Vec<ThresholdDiff> {
    let table = account_threshold.as_object();
    if table.is_none() && account_threshold.as_f64().is_none() {
        return Vec::new();
    }
    let diff = |bucket: &str, value: f64| ThresholdDiff { bucket: bucket.into(), value };
    let mut out = Vec::new();
    match table {
        Some(table) => {
            for (key, v) in js::json::js_order(table) {
                let Some(v) = v.as_f64() else { continue };
                if key != "default" && !THRESHOLD_BUCKET_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if v != fleet_for(key) {
                    out.push(diff(key, v));
                }
            }
        }
        None => {
            if let Some(v) = account_threshold.as_f64().filter(|v| *v != fleet_for("default")) {
                out.push(diff("default", v));
            }
        }
    }
    // The account's default also governs the buckets its table does not list and outranks a fleet bucket entry,
    // so a default equal to the fleet's can still move a bucket. A differing default already says so.
    let own_default = match table {
        Some(table) => table.get("default").and_then(Value::as_f64),
        None => account_threshold.as_f64(),
    };
    if let Some(own) = own_default.filter(|d| *d == fleet_for("default")) {
        for key in THRESHOLD_BUCKET_KEYS {
            if table.is_some_and(|t| t.get(key).is_some_and(Value::is_number)) {
                continue;
            }
            if own != fleet_for(key) {
                out.push(diff(key, own));
            }
        }
    }
    out
}

/// `accounts[].switchThreshold` reduced to what can be honoured: numbers in (0, 1]. Returns the value (`Null`
/// for no override) and the names of the fields dropped, for the caller to report.
pub fn sanitize_switch_threshold(raw: &Value) -> (Value, Vec<String>) {
    let in_range = |v: &Value| v.as_f64().is_some_and(|v| v > 0.0 && v <= 1.0);
    let refused = || (Value::Null, vec!["switchThreshold".to_string()]);
    match raw {
        Value::Null => (Value::Null, Vec::new()),
        Value::Number(_) if in_range(raw) => (raw.clone(), Vec::new()),
        Value::Object(table) => {
            let mut value = Map::new();
            let mut rejected = Vec::new();
            for (key, v) in js::json::js_order(table) {
                if in_range(v) {
                    value.insert(key.clone(), v.clone());
                } else {
                    rejected.push(format!("switchThreshold.{key}"));
                }
            }
            (if value.is_empty() { Value::Null } else { Value::Object(value) }, rejected)
        }
        _ => refused(),
    }
}

/// The weekly bucket that governs a model; a family without its own falls back to the shared one.
pub fn weekly_bucket_for_model(model: Option<&str>) -> &'static str {
    match model_family(model) {
        "fable" => "unified7dFable",
        "sonnet" => "unified7dSonnet",
        _ => "unified7d",
    }
}

/// The weekly utilization that gates a request governed by `bucket_key`: the higher of that bucket and the
/// shared `unified7d`, because family spend meters in both. `None` is unreported and never zero.
pub fn gating_utilization(bucket_key: &str, quota: impl Fn(&str) -> Option<f64>) -> Option<f64> {
    let own = quota(bucket_key);
    if bucket_key == "unified7d" {
        return own;
    }
    match (own, quota("unified7d")) {
        (None, shared) => shared,
        (own, None) => own,
        (Some(own), Some(shared)) => Some(if own.is_nan() || shared.is_nan() { f64::NAN } else { own.max(shared) }),
    }
}

/// Every bucket `weekly_bucket_for_model` can name.
pub const WEEKLY_BUCKET_KEYS: [&str; 3] = ["unified7dFable", "unified7dSonnet", "unified7d"];

/// The case folding of a JS regex with `i` and no `u`: upper case, unless that would turn a non-ASCII character
/// into an ASCII one, or more than one.
fn canonical(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_uppercase();
    }
    if u32::from(c) > 0xffff {
        return c;
    }
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) if !u.is_ascii() => u,
        _ => c,
    }
}

/// Match a shell-style glob against a model id, ignoring case; only `*` is special.
pub fn model_glob_matches(glob: &str, model: &str) -> bool {
    let fold = |s: &str| s.chars().map(canonical).collect::<Vec<_>>();
    let text = fold(model);
    let parts: Vec<Vec<char>> = glob.split('*').map(fold).collect();
    let [first, rest @ ..] = parts.as_slice() else { return false };
    let Some((last, middle)) = rest.split_last() else { return *first == text };
    let Some(inner) = text.strip_prefix(first.as_slice()).and_then(|t| t.strip_suffix(last.as_slice())) else {
        return false;
    };
    // `.` in the sample's pattern does not match a line terminator, so no `*` may cover one.
    let coverable = |gap: &[char]| !gap.iter().any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'));
    let mut at = inner;
    for part in middle {
        if part.is_empty() {
            continue;
        }
        let Some(found) = at.windows(part.len()).position(|w| w == part.as_slice()) else { return false };
        if !at.get(..found).is_some_and(coverable) {
            return false;
        }
        at = at.get(found + part.len()..).unwrap_or_default();
    }
    coverable(at)
}

/// Whether two globs describe a model in common, judged by their literal cores. For display only.
pub fn model_glob_overlaps(a: &str, b: &str) -> bool {
    let core = |s: &str| s.replace('*', "").to_lowercase();
    let (a, b) = (core(a), core(b));
    a.contains(&b) || b.contains(&a)
}

/// The `blockedModels` pattern that takes a model family out of service. Advisory: the gate matches the real id.
pub fn find_family_block(patterns: &Value, family: &str) -> Option<String> {
    if family.is_empty() {
        return None;
    }
    let key = family.to_lowercase();
    patterns
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|p| model_glob_matches(p, &key) || p.to_lowercase().contains(&key))
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

/// `buf.includes(needle)` without copying.
pub fn includes(buf: &[u8], needle: &str) -> bool {
    match std::str::from_utf8(buf) {
        Ok(text) => text.contains(needle),
        Err(_) => needle.is_empty() || buf.windows(needle.len()).any(|w| w == needle.as_bytes()),
    }
}

/// How far into a string nobody reads the next quote or backslash is.
fn skip_to_quote_or_escape(rest: &[u8]) -> usize {
    rest.iter().position(|&b| b == b'"' || b == b'\\').unwrap_or(rest.len())
}

fn text_of(buf: &[u8]) -> String {
    String::from_utf8_lossy(buf).into_owned()
}

/// Streaming, byte-exact locator for a top-level field of a JSON object. Only depth 1 of the root object
/// matches, so a `"model"` inside conversation text is never mistaken for the field.
#[derive(Debug)]
pub struct TopLevelFieldFinder {
    field: String,
    /// Container stack: `true` for an object.
    is_obj: Vec<bool>,
    awaiting_key: bool,
    in_str: bool,
    esc: bool,
    reading_key: bool,
    reading_value: bool,
    reading_scalar: bool,
    /// The last key seen in the current object is the field.
    at_field: bool,
    buf: Vec<u8>,
    value: Option<String>,
    /// The value was a bare scalar (`true`, `42`), not a quoted string.
    pub scalar: bool,
    /// Found, or the root object closed without it.
    pub done: bool,
}

impl TopLevelFieldFinder {
    pub fn new(field: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            is_obj: Vec::new(),
            awaiting_key: false,
            in_str: false,
            esc: false,
            reading_key: false,
            reading_value: false,
            reading_scalar: false,
            at_field: false,
            buf: Vec::new(),
            value: None,
            scalar: false,
            done: false,
        }
    }

    pub fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }

    /// Feed a chunk; returns the value found so far.
    pub fn push(&mut self, chunk: &[u8]) -> Option<&str> {
        let mut i = 0;
        while !self.done {
            if self.in_str && !self.esc && !self.reading_key && !self.reading_value {
                i += skip_to_quote_or_escape(chunk.get(i..).unwrap_or_default());
            }
            let Some(&b) = chunk.get(i) else { break };
            self.byte(b);
            i += 1;
        }
        self.value()
    }

    fn at_root(&self) -> bool {
        self.is_obj.len() == 1 && self.is_obj.first() == Some(&true)
    }

    fn byte(&mut self, b: u8) {
        if self.reading_scalar {
            if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
                self.buf.push(b);
                return;
            }
            // A bare scalar ends at the first byte that cannot be part of it, which still counts as structure.
            self.value = Some(text_of(&std::mem::take(&mut self.buf)));
            self.reading_scalar = false;
            self.scalar = true;
            self.done = true;
        }
        if self.in_str {
            let keeping = self.reading_key || self.reading_value;
            if self.esc {
                self.esc = false;
            } else if b == b'\\' {
                self.esc = true;
            } else if b == b'"' {
                self.in_str = false;
                if self.reading_key {
                    self.at_field = self.buf == self.field.as_bytes();
                    self.buf.clear();
                    self.reading_key = false;
                } else if self.reading_value {
                    self.value = Some(text_of(&std::mem::take(&mut self.buf)));
                    self.reading_value = false;
                    self.done = true;
                }
                return;
            }
            if keeping {
                self.buf.push(b);
            }
            return;
        }
        match b {
            b'{' => {
                self.is_obj.push(true);
                self.awaiting_key = true;
                self.at_field = false;
            }
            b'[' => {
                self.is_obj.push(false);
                self.awaiting_key = false;
            }
            b'}' | b']' => {
                self.is_obj.pop();
                self.at_field = false;
                if self.is_obj.is_empty() {
                    self.done = true;
                }
            }
            b':' => self.awaiting_key = false,
            b',' => self.awaiting_key = self.is_obj.last() == Some(&true),
            b'"' => {
                if self.awaiting_key && self.is_obj.last() == Some(&true) {
                    self.reading_key = true;
                    self.buf.clear();
                } else if self.at_root() && self.at_field {
                    self.reading_value = true;
                    self.buf.clear();
                }
                self.in_str = true;
                self.esc = false;
            }
            _ => {
                if self.at_root() && self.at_field && !self.awaiting_key && !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                    self.reading_scalar = true;
                    self.buf.clear();
                    self.buf.push(b);
                }
            }
        }
    }
}

/// Whether a request body asks for a streamed reply: its top-level `stream` is the literal `true`.
pub fn parse_request_stream(body: &[u8]) -> bool {
    let mut finder = TopLevelFieldFinder::new("stream");
    finder.push(body) == Some("true") && finder.scalar
}

/// The requested model id of a JSON request body.
pub fn parse_request_model(body: &[u8]) -> Option<String> {
    let mut finder = TopLevelFieldFinder::new("model");
    finder.push(body);
    finder.value
}

/// A string's raw bytes as JSON reads them, or `None` for bytes no JSON string could hold.
fn unescape(raw: &str) -> Option<String> {
    match js::parse(&format!("\"{raw}\"")) {
        Ok(Value::String(s)) => Some(s),
        _ => None,
    }
}

#[derive(Debug)]
struct NestedFrame {
    is_obj: bool,
    key_is_parent: bool,
    key_is_child: bool,
    awaiting_key: bool,
}

impl NestedFrame {
    fn new(is_obj: bool) -> Self {
        Self { is_obj, key_is_parent: false, key_is_child: false, awaiting_key: is_obj }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum NestedReading {
    Nothing,
    Key,
    Value,
}

/// Byte-exact locator for a string field exactly one level under the root: `root[parentKey][childKey]`. The
/// scan stops when the parent object closes.
#[derive(Debug)]
pub struct NestedFieldFinder {
    parent_key: String,
    child_key: String,
    stack: Vec<NestedFrame>,
    in_str: bool,
    esc: bool,
    reading: NestedReading,
    buf: Vec<u8>,
    value: Option<String>,
    pub done: bool,
}

impl NestedFieldFinder {
    pub fn new(parent_key: impl Into<String>, child_key: impl Into<String>) -> Self {
        Self {
            parent_key: parent_key.into(),
            child_key: child_key.into(),
            stack: Vec::new(),
            in_str: false,
            esc: false,
            reading: NestedReading::Nothing,
            buf: Vec::new(),
            value: None,
            done: false,
        }
    }

    pub fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Option<&str> {
        let mut i = 0;
        while !self.done {
            if self.in_str && !self.esc && self.reading == NestedReading::Nothing {
                i += skip_to_quote_or_escape(chunk.get(i..).unwrap_or_default());
            }
            let Some(&b) = chunk.get(i) else { break };
            self.byte(b);
            i += 1;
        }
        self.value()
    }

    /// The stack is exactly the root object, last key `parentKey`, and the parent object.
    fn in_parent(&self) -> bool {
        matches!(self.stack.as_slice(), [root, parent] if root.is_obj && root.key_is_parent && parent.is_obj)
    }

    fn byte(&mut self, b: u8) {
        if self.in_str {
            let keeping = self.reading != NestedReading::Nothing;
            if self.esc {
                self.esc = false;
            } else if b == b'\\' {
                self.esc = true;
            } else if b == b'"' {
                self.close_string();
                return;
            }
            if keeping {
                self.buf.push(b);
            }
            return;
        }
        match b {
            b'{' => self.stack.push(NestedFrame::new(true)),
            b'[' => self.stack.push(NestedFrame::new(false)),
            b'}' | b']' => {
                if self.in_parent() {
                    self.done = true;
                }
                self.stack.pop();
                if self.stack.is_empty() {
                    self.done = true;
                }
            }
            b':' | b',' => {
                if let Some(top) = self.stack.last_mut().filter(|t| t.is_obj) {
                    top.awaiting_key = b == b',';
                }
            }
            b'"' => {
                self.reading = match self.stack.last() {
                    Some(t) if t.is_obj && t.awaiting_key => NestedReading::Key,
                    Some(t) if self.in_parent() && t.key_is_child => NestedReading::Value,
                    _ => NestedReading::Nothing,
                };
                self.buf.clear();
                self.in_str = true;
                self.esc = false;
            }
            _ => {}
        }
    }

    fn close_string(&mut self) {
        self.in_str = false;
        match self.reading {
            NestedReading::Key => {
                let raw = String::from_utf8_lossy(&self.buf);
                let decoded = if raw.contains('\\') { unescape(&raw) } else { None };
                let key = decoded.as_deref().unwrap_or(&raw);
                if let Some(top) = self.stack.last_mut() {
                    top.key_is_parent = key == self.parent_key;
                    top.key_is_child = key == self.child_key;
                }
            }
            NestedReading::Value => {
                self.value = unescape(&String::from_utf8_lossy(&self.buf));
                self.done = true;
            }
            NestedReading::Nothing => {}
        }
        self.reading = NestedReading::Nothing;
        self.buf.clear();
    }
}

/// The reasoning effort a request body asks for, for display only and as the client sent it.
/// `provider` is the id the request path belongs to (`anthropic` when in doubt).
pub fn parse_request_effort(body: &[u8], provider: &str) -> Option<String> {
    let parent = match provider {
        "anthropic" => "output_config",
        "codex" => "reasoning",
        _ => return None,
    };
    if !includes(body, "\"effort\"") {
        return None;
    }
    let mut finder = NestedFieldFinder::new(parent, "effort");
    finder.push(body);
    finder.value.filter(|v| !v.is_empty())
}

/// Between model and effort in the activity view.
pub const EFFORT_SEP: &str = "·";

/// `model·effort`, or the model alone; empty without a model.
pub fn model_label(model: Option<&str>, effort: Option<&str>) -> String {
    let Some(model) = model.filter(|m| !m.is_empty()) else { return String::new() };
    match effort.filter(|e| !e.is_empty()) {
        Some(effort) => format!("{model}{EFFORT_SEP}{effort}"),
        None => model.to_string(),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum AdvisorKey {
    #[default]
    Other,
    Tools,
    Type,
    Model,
}

#[derive(Debug)]
struct AdvisorFrame {
    is_obj: bool,
    key: AdvisorKey,
    awaiting_key: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum AdvisorReading {
    Nothing,
    Key,
    Type,
    Model,
}

/// Byte-exact locator for the advisor's model, `tools: [{ type: "advisor_…", model }]`: the advisor runs on the
/// same account and spends that model's bucket. Elements are judged when they close, so field order is free.
#[derive(Debug)]
pub struct AdvisorModelFinder {
    stack: Vec<AdvisorFrame>,
    in_str: bool,
    esc: bool,
    reading: AdvisorReading,
    buf: Vec<u8>,
    tool_is_advisor: bool,
    tool_model: Option<String>,
    value: Option<String>,
    pub done: bool,
}

impl Default for AdvisorModelFinder {
    fn default() -> Self {
        Self {
            stack: Vec::new(),
            in_str: false,
            esc: false,
            reading: AdvisorReading::Nothing,
            buf: Vec::new(),
            tool_is_advisor: false,
            tool_model: None,
            value: None,
            done: false,
        }
    }
}

impl AdvisorModelFinder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Option<&str> {
        let mut i = 0;
        while !self.done {
            if self.in_str && !self.esc && self.reading == AdvisorReading::Nothing {
                i += skip_to_quote_or_escape(chunk.get(i..).unwrap_or_default());
            }
            let Some(&b) = chunk.get(i) else { break };
            self.byte(b);
            i += 1;
        }
        self.value()
    }

    /// The stack is exactly the root object (last key `tools`), the array and the element object.
    fn in_tool_element(&self) -> bool {
        matches!(self.stack.as_slice(), [root, array, element]
            if root.is_obj && root.key == AdvisorKey::Tools && !array.is_obj && element.is_obj)
    }

    fn byte(&mut self, b: u8) {
        if self.in_str {
            let keeping = self.reading != AdvisorReading::Nothing;
            if self.esc {
                self.esc = false;
            } else if b == b'\\' {
                self.esc = true;
            } else if b == b'"' {
                self.close_string();
                return;
            }
            if keeping {
                self.buf.push(b);
            }
            return;
        }
        match b {
            b'{' => {
                self.stack.push(AdvisorFrame { is_obj: true, key: AdvisorKey::Other, awaiting_key: true });
                if self.in_tool_element() {
                    self.tool_is_advisor = false;
                    self.tool_model = None;
                }
            }
            b'[' => self.stack.push(AdvisorFrame { is_obj: false, key: AdvisorKey::Other, awaiting_key: false }),
            b'}' | b']' => {
                if b == b'}'
                    && self.in_tool_element()
                    && self.tool_is_advisor
                    && let Some(model) = self.tool_model.as_ref().filter(|m| !m.is_empty())
                {
                    self.value = Some(model.clone());
                    self.done = true;
                }
                self.stack.pop();
                if self.stack.is_empty() {
                    self.done = true;
                }
            }
            b':' | b',' => {
                if let Some(top) = self.stack.last_mut().filter(|t| t.is_obj) {
                    top.awaiting_key = b == b',';
                }
            }
            b'"' => {
                self.reading = match self.stack.last() {
                    Some(t) if t.is_obj && t.awaiting_key => AdvisorReading::Key,
                    Some(t) if self.in_tool_element() && t.key == AdvisorKey::Type => AdvisorReading::Type,
                    Some(t) if self.in_tool_element() && t.key == AdvisorKey::Model => AdvisorReading::Model,
                    _ => AdvisorReading::Nothing,
                };
                self.buf.clear();
                self.in_str = true;
                self.esc = false;
            }
            _ => {}
        }
    }

    fn close_string(&mut self) {
        self.in_str = false;
        match self.reading {
            AdvisorReading::Key => {
                let key = match self.buf.as_slice() {
                    b"tools" => AdvisorKey::Tools,
                    b"type" => AdvisorKey::Type,
                    b"model" => AdvisorKey::Model,
                    _ => AdvisorKey::Other,
                };
                if let Some(top) = self.stack.last_mut() {
                    top.key = key;
                }
            }
            AdvisorReading::Type => {
                self.tool_is_advisor = self.buf.get(..7).is_some_and(|p| p.eq_ignore_ascii_case(b"advisor"));
            }
            AdvisorReading::Model => self.tool_model = Some(text_of(&self.buf)),
            AdvisorReading::Nothing => {}
        }
        self.reading = AdvisorReading::Nothing;
        self.buf.clear();
    }
}

/// The advisor model of a request body, scanned for only when the body mentions an advisor at all.
pub fn parse_advisor_model(body: &[u8]) -> Option<String> {
    if !includes(body, "advisor") {
        return None;
    }
    let mut finder = AdvisorModelFinder::new();
    finder.push(body);
    finder.value
}

#[cfg(test)]
mod tests;
