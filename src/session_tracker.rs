//! Which conversations run where (`src/session-tracker.js`): what the fleet is carrying, and the pins that keep a
//! conversation on the account whose prompt cache it built (`distributeSessions`).
//!
//! The key is a pin key, not a bare session id: the client's session id narrowed to the conversation within it
//! (`conversation.js`), since one client session emits one id for itself and every subagent it launches. A pin is
//! held per weekly quota bucket, so a decision about one model family does not move the others. A record is known
//! until it idles past the longest prompt cache (1 h) and active while it made a request in the last 2 minutes.
//!
//! Every method that the sample gives a default `now` takes it as an argument here.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};

use crate::js::{self, utf16_len, utf16_slice};
pub use crate::rollover::{Hold, HoldKind, Observation, ObservationRef, Windows};
use crate::rollover::{new_observation, remap_held};

pub const SESSION_KNOWN_TTL_MS: f64 = 60.0 * 60.0 * 1000.0;
pub const SESSION_ACTIVE_TTL_MS: f64 = 2.0 * 60.0 * 1000.0;

const SWEEP_INTERVAL_MS: f64 = 60.0 * 1000.0;

/// Keys are client input, so the map is bounded: the idle go first, one with a request in flight never.
pub const MAX_SESSIONS: usize = 10_000;
/// The window `recent_requests_for` counts over.
pub const LOAD_WINDOW_MS: f64 = 10.0 * 60.0 * 1000.0;
/// Bound on the routed-request ring.
pub const MAX_ROUTED: usize = 50_000;
pub const MAX_SESSION_ID_LENGTH: usize = 128;
/// The session id, the separator and the digest.
pub const MAX_KEY_LENGTH: usize = MAX_SESSION_ID_LENGTH + 1 + 22;
/// Message ids of threads a continue may still name; the oldest go first.
pub const MAX_THREAD_MESSAGES: usize = 32;
const MAX_MESSAGE_ID_LENGTH: usize = 128;

const MAX_BUCKET_LENGTH: usize = 128;
pub const MAX_AFFINITY_PINS: usize = 64;
const MAX_READING_WINDOWS: usize = 64;

const MINUTE_MS: f64 = 60.0 * 1000.0;

fn is_message_id(id: &str) -> bool {
    !id.is_empty() && utf16_len(id) <= MAX_MESSAGE_ID_LENGTH
}

/// Bounded here so every entry point keys the same way.
fn key_of(key: &str) -> std::borrow::Cow<'_, str> {
    if utf16_len(key) <= MAX_KEY_LENGTH { key.into() } else { utf16_slice(key, 0, MAX_KEY_LENGTH).into() }
}

/// Token totals of one session in one weekly bucket. `context` is not a sum: it is the last context reported
/// read. `reports` tells "no tokens, idle" from "nothing was ever observed".
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tokens {
    pub cache_read: f64,
    pub cache_creation: f64,
    pub input: f64,
    pub output: f64,
    pub context: f64,
    pub reports: f64,
}

impl Tokens {
    pub fn to_json(&self) -> Value {
        json!({
            "cacheRead": js::value::number(self.cache_read),
            "cacheCreation": js::value::number(self.cache_creation),
            "input": js::value::number(self.input),
            "output": js::value::number(self.output),
            "context": js::value::number(self.context),
            "reports": js::value::number(self.reports),
        })
    }
}

/// Counters summed over known sessions; `active_context` only over active ones.
#[derive(Clone, Copy, Default)]
struct Aggregate {
    cache_read: f64,
    cache_creation: f64,
    input: f64,
    output: f64,
    reports: f64,
    active_context: f64,
}

impl Aggregate {
    fn add(&mut self, t: &Tokens) {
        self.cache_read += t.cache_read;
        self.cache_creation += t.cache_creation;
        self.input += t.input;
        self.output += t.output;
        self.reports += t.reports;
    }

    fn to_json(self) -> Map<String, Value> {
        [
            ("cacheRead", self.cache_read),
            ("cacheCreation", self.cache_creation),
            ("input", self.input),
            ("output", self.output),
            ("reports", self.reports),
            ("activeContext", self.active_context),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), js::value::number(v)))
        .collect()
    }
}

/// The pin of one weekly bucket.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pin {
    /// The account's place in the list.
    pub idx: i64,
    pub at: f64,
}

/// One conversation.
#[derive(Debug, Default)]
pub struct Session {
    pub pins: IndexMap<String, Pin>,
    pub refs: IndexMap<String, ObservationRef>,
    pub first_seen: f64,
    pub last_seen: f64,
    pub count: u64,
    pub in_flight: u64,
    pub tokens: IndexMap<String, Tokens>,
    /// Ids of the threaded messages a continue may name, oldest first.
    pub threads: IndexSet<String>,
    /// Consecutive client requests that ended without a usable answer.
    pub starved: u64,
    /// The client session this conversation is one of.
    pub session_id: Option<String>,
    pub conversation: Option<String>,
    pub client: Option<String>,
    pub dimensions: Option<Map<String, Value>>,
    /// The model of the last request routed for it.
    pub model: Option<String>,
}

/// The labels of the request that started (`beginRequest`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionMetadata<'a> {
    pub client: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub conversation: Option<&'a str>,
    pub dimensions: Option<&'a Map<String, Value>>,
}

/// One row of the per-session readout.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub active: bool,
    pub in_flight: u64,
    pub requests: u64,
    pub starved: u64,
    pub first_seen: f64,
    pub last_seen: f64,
    pub session: Option<String>,
    pub conversation: Option<String>,
    pub client: Option<String>,
    pub dimensions: Option<Map<String, Value>>,
    pub pins: IndexMap<String, i64>,
    pub tokens: IndexMap<String, Tokens>,
}

impl SessionRow {
    pub fn to_json(&self) -> Value {
        let pins: Map<String, Value> = self.pins.iter().map(|(b, idx)| (b.clone(), json!(idx))).collect();
        let tokens: Map<String, Value> = self.tokens.iter().map(|(b, t)| (b.clone(), t.to_json())).collect();
        json!({
            "id": self.id,
            "active": self.active,
            "inFlight": self.in_flight,
            "requests": self.requests,
            "starved": self.starved,
            "firstSeen": js::value::number(self.first_seen),
            "lastSeen": js::value::number(self.last_seen),
            "session": self.session,
            "conversation": self.conversation,
            "client": self.client,
            "dimensions": self.dimensions,
            "pins": pins,
            "tokens": tokens,
        })
    }
}

/// A row of `conversations_of`: with the routed model and the bucket of the newest pin, which status leaves out.
#[derive(Clone, Debug, PartialEq)]
pub struct ConversationRow {
    pub row: SessionRow,
    pub model: Option<String>,
    pub pin_bucket: Option<String>,
}

/// An account as a saved pin names it, independent of its place in the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AffinityAccount {
    pub id: String,
    pub provider: String,
}

impl AffinityAccount {
    fn valid(&self) -> bool {
        !self.id.is_empty() && !self.provider.is_empty()
    }

    fn read(value: &Value) -> Option<Self> {
        let account = Self { id: value["id"].as_str()?.into(), provider: value["provider"].as_str()?.into() };
        account.valid().then_some(account)
    }

    fn to_json(&self) -> Value {
        json!({"id": self.id, "provider": self.provider})
    }
}

/// Why a saved request bucket is not restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutedDropReason {
    NotAnObject,
    AccountInvalid,
    MinuteNotInteger,
    MinuteNegative,
    CountNotInteger,
    CountNotPositive,
    OutsideWindow,
    AccountUnresolved,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RoutedBucket {
    Ok { at: f64, idx: i64, count: f64 },
    Dropped(RoutedDropReason),
}

/// One saved request bucket, read at `now`. Its requests are stamped at the end of their minute, so none leaves the
/// window early: understating an account's load would send it the next placement.
pub fn read_routed_bucket(raw: &Value, resolve: &dyn Fn(&AffinityAccount) -> Option<i64>, now: f64) -> RoutedBucket {
    use RoutedDropReason as R;
    let dropped = RoutedBucket::Dropped;
    if !raw.is_object() {
        return dropped(R::NotAnObject);
    }
    let Some(account) = AffinityAccount::read(&raw["account"]) else { return dropped(R::AccountInvalid) };
    let integer = |v: &Value| v.as_f64().filter(|x| js::is_integer(*x));
    let Some(minute) = integer(&raw["minute"]) else { return dropped(R::MinuteNotInteger) };
    if minute < 0.0 {
        return dropped(R::MinuteNegative);
    }
    let Some(count) = integer(&raw["count"]) else { return dropped(R::CountNotInteger) };
    if count <= 0.0 {
        return dropped(R::CountNotPositive);
    }
    // A minute after now means the clock stepped back since the save: counted from now.
    let at = ((minute + 1.0) * MINUTE_MS - 1.0).min(now);
    if at < now - LOAD_WINDOW_MS {
        return dropped(R::OutsideWindow);
    }
    match resolve(&account).filter(|idx| *idx >= 0) {
        Some(idx) => RoutedBucket::Ok { at, idx, count },
        None => dropped(R::AccountUnresolved),
    }
}

fn bounded_string(value: &Value, limit: usize) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty() && utf16_len(s) <= limit)
}

fn affinity_time(value: &Value) -> Option<f64> {
    value.as_f64().filter(|t| t.is_finite() && *t >= 0.0)
}

/// All or nothing: a reading missing one window would lose any roll of it since the reading was taken.
fn windows_in(raw: &Value) -> Option<Windows> {
    let raw = raw.as_object()?;
    if raw.len() > MAX_READING_WINDOWS {
        return None;
    }
    js::json::js_order(raw)
        .into_iter()
        .map(|(name, reset)| {
            let ok = !name.is_empty() && utf16_len(name) <= MAX_BUCKET_LENGTH;
            Some((name.clone(), affinity_time(reset).filter(|_| ok)?))
        })
        .collect()
}

fn windows_out(windows: &Windows) -> Value {
    Value::Object(windows.iter().map(|(name, reset)| (name.clone(), js::value::number(*reset))).collect())
}

fn reading_out(reading: &Observation) -> Value {
    let mut out = Map::new();
    out.insert("windows".into(), windows_out(&reading.windows));
    if let Some(handed_back) = &reading.handed_back {
        out.insert("handedBack".into(), windows_out(handed_back));
    }
    if let Some(provider) = &reading.provider {
        out.insert("provider".into(), json!(provider));
    }
    Value::Object(out)
}

fn reading_in(raw: &Value) -> Option<Observation> {
    let windows = windows_in(&raw["windows"])?;
    let handed_back = match &raw["handedBack"] {
        Value::Null => None,
        stated => Some(windows_in(stated)?),
    };
    let provider = match &raw["provider"] {
        Value::Null => None,
        stated => Some(bounded_string(stated, MAX_BUCKET_LENGTH)?.to_string()),
    };
    Some(Observation { windows, handed_back, provider, ..new_observation() })
}

/// A saved conversation whose own fields are well formed.
struct SavedRow<'a> {
    key: &'a str,
    session_id: Option<&'a str>,
    conversation: Option<&'a str>,
    last_seen: f64,
    pins: &'a [Value],
    threads: &'a [Value],
}

fn affinity_row(row: &Value) -> Option<SavedRow<'_>> {
    // Stated `null` or a bounded string; a missing key is neither.
    let nullable = |name: &str, limit| match row.get(name)? {
        Value::Null => Some(None),
        stated => bounded_string(stated, limit).map(Some),
    };
    Some(SavedRow {
        key: bounded_string(&row["key"], MAX_KEY_LENGTH)?,
        session_id: nullable("sessionId", MAX_SESSION_ID_LENGTH)?,
        conversation: nullable("conversation", 22)?,
        last_seen: affinity_time(&row["lastSeen"])?,
        pins: row["pins"].as_array()?,
        threads: row["threads"].as_array()?,
    })
}

#[derive(Debug)]
pub struct SessionTracker {
    /// Requests routed per account, oldest first: (time, account), with a running count per account.
    routed: VecDeque<(f64, i64)>,
    routed_counts: HashMap<i64, usize>,
    /// Pin key to conversation, in the order they were first seen.
    pub sessions: IndexMap<String, Session>,
    pub known_ttl_ms: f64,
    pub active_ttl_ms: f64,
    last_sweep: f64,
}

impl Default for SessionTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionTracker {
    pub fn new() -> Self {
        Self::with_ttls(SESSION_KNOWN_TTL_MS, SESSION_ACTIVE_TTL_MS)
    }

    pub fn with_ttls(known_ttl_ms: f64, active_ttl_ms: f64) -> Self {
        Self {
            routed: VecDeque::new(),
            routed_counts: HashMap::new(),
            sessions: IndexMap::new(),
            known_ttl_ms,
            active_ttl_ms,
            last_sweep: 0.0,
        }
    }

    /// Routing knowledge only, for the state file: pins with the rollover reading taken on their own account,
    /// thread ids, and the load window as counts per account and minute. Live requests, labels, spend and held
    /// rolls stay out.
    pub fn export_affinity(&self, identify: &dyn Fn(i64) -> Option<AffinityAccount>, now: f64) -> Value {
        let mut sessions: Vec<(f64, Value)> = Vec::new();
        for (key, s) in &self.sessions {
            if self.is_expired(s, now) {
                continue;
            }
            let mut pins = Vec::new();
            for (bucket, pin) in &s.pins {
                let Some(account) = identify(pin.idx).filter(AffinityAccount::valid) else { continue };
                let bucket_ok = !bucket.is_empty() && utf16_len(bucket) <= MAX_BUCKET_LENGTH;
                if pins.len() >= MAX_AFFINITY_PINS || !bucket_ok || !(pin.at.is_finite() && pin.at >= 0.0) {
                    continue;
                }
                let mut row = Map::new();
                row.insert("bucket".into(), json!(bucket));
                row.insert("account".into(), account.to_json());
                row.insert("at".into(), js::value::number(pin.at));
                if let Some(reading) = s.refs.get(bucket).map(|r| r.borrow()).filter(|r| r.idx == Some(pin.idx)) {
                    row.insert("reading".into(), reading_out(&reading));
                }
                pins.push(Value::Object(row));
            }
            let last_seen = if s.in_flight > 0 { s.last_seen.max(now) } else { s.last_seen };
            let has_content = !pins.is_empty() || !s.threads.is_empty();
            let row = json!({
                "key": key,
                "sessionId": s.session_id,
                "conversation": s.conversation,
                "lastSeen": js::value::number(last_seen),
                "pins": pins,
                "threads": s.threads.iter().collect::<Vec<_>>(),
            });
            if has_content && affinity_row(&row).is_some() {
                sessions.push((last_seen, row));
            }
        }
        sessions.sort_by(|a, b| b.0.total_cmp(&a.0));
        sessions.truncate(MAX_SESSIONS);
        let routed = self.export_routed(identify, now);
        let mut out = Map::new();
        out.insert("version".into(), json!(1));
        out.insert("sessions".into(), Value::Array(sessions.into_iter().map(|(_, row)| row).collect()));
        if !routed.is_empty() {
            out.insert("routed".into(), Value::Array(routed));
        }
        Value::Object(out)
    }

    /// One bucket per account and minute that carried a request.
    fn export_routed(&self, identify: &dyn Fn(i64) -> Option<AffinityAccount>, now: f64) -> Vec<Value> {
        let cutoff = now - LOAD_WINDOW_MS;
        let mut accounts: HashMap<i64, Option<AffinityAccount>> = HashMap::new();
        let mut buckets: IndexMap<(i64, i64), (AffinityAccount, f64, u64)> = IndexMap::new();
        for &(at, idx) in &self.routed {
            if at < cutoff {
                continue;
            }
            let account = accounts.entry(idx).or_insert_with(|| identify(idx).filter(AffinityAccount::valid));
            let Some(account) = account else { continue };
            let minute = (at / MINUTE_MS).floor();
            buckets.entry((idx, minute as i64)).or_insert_with(|| (account.clone(), minute, 0)).2 += 1;
        }
        buckets
            .into_values()
            .map(|(account, minute, count)| {
                json!({"account": account.to_json(), "minute": js::value::number(minute), "count": count})
            })
            .collect()
    }

    /// Newest buckets are kept first, as the ring's own cap keeps its newest.
    fn restore_routed(&mut self, raw: &Value, resolve: &dyn Fn(&AffinityAccount) -> Option<i64>, now: f64) {
        let Some(raw) = raw.as_array() else { return };
        let mut buckets: Vec<(f64, i64, f64)> = raw
            .iter()
            .take(MAX_ROUTED)
            .filter_map(|saved| match read_routed_bucket(saved, resolve, now) {
                RoutedBucket::Ok { at, idx, count } => Some((at, idx, count)),
                RoutedBucket::Dropped(_) => None,
            })
            .collect();
        buckets.sort_by(|x, y| y.0.total_cmp(&x.0));
        let mut restored = Vec::new();
        let mut room = MAX_ROUTED.saturating_sub(self.routed.len());
        for (at, idx, count) in buckets {
            if room == 0 {
                break;
            }
            let n = count.min(room as f64) as usize;
            restored.extend(std::iter::repeat_n((at, idx), n));
            room -= n;
        }
        if restored.is_empty() {
            return;
        }
        restored.extend(self.routed.drain(..));
        restored.sort_by(|x, y| x.0.total_cmp(&y.0));
        self.routed_counts.clear();
        for &(_, idx) in &restored {
            *self.routed_counts.entry(idx).or_default() += 1;
        }
        self.routed = restored.into();
    }

    /// Restore what `export_affinity` saved. No saved time is taken as later than `now`: one from a clock stepped
    /// back would never expire.
    pub fn restore_affinity(&mut self, snapshot: &Value, resolve: &dyn Fn(&AffinityAccount) -> Option<i64>, now: f64) {
        let Some(saved) = snapshot["sessions"].as_array() else { return };
        if snapshot["version"].as_f64() != Some(1.0) {
            return;
        }
        let mut rows: Vec<(f64, SavedRow<'_>)> = saved
            .iter()
            .filter_map(affinity_row)
            .map(|row| (row.last_seen.min(now), row))
            .filter(|(last_seen, _)| now - last_seen <= self.known_ttl_ms)
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (last_seen, row) in rows {
            if self.sessions.len() >= MAX_SESSIONS {
                break;
            }
            if self.sessions.contains_key(row.key) {
                continue;
            }
            let mut pins = IndexMap::new();
            let mut refs = IndexMap::new();
            for pin in row.pins {
                if pins.len() >= MAX_AFFINITY_PINS {
                    break;
                }
                let Some(bucket) = bounded_string(&pin["bucket"], MAX_BUCKET_LENGTH) else { continue };
                if pins.contains_key(bucket) {
                    continue;
                }
                let (Some(account), Some(at)) = (AffinityAccount::read(&pin["account"]), affinity_time(&pin["at"]))
                else {
                    continue;
                };
                let Some(idx) = resolve(&account).filter(|idx| *idx >= 0) else { continue };
                pins.insert(bucket.to_string(), Pin { idx, at: at.min(now) });
                if let Some(reading) = reading_in(&pin["reading"]) {
                    let reading = Observation { idx: Some(idx), ..reading };
                    refs.insert(bucket.to_string(), Rc::new(RefCell::new(reading)));
                }
            }
            // The newest ids are last, as `record_thread_message` leaves them.
            let ids: Vec<&str> = row.threads.iter().filter_map(Value::as_str).filter(|id| is_message_id(id)).collect();
            let threads: IndexSet<String> =
                ids[ids.len().saturating_sub(MAX_THREAD_MESSAGES)..].iter().map(|id| (*id).to_string()).collect();
            if pins.is_empty() && threads.is_empty() {
                continue;
            }
            let s = self.ensure(row.key, last_seen);
            s.session_id = row.session_id.map(str::to_string);
            s.conversation = row.conversation.map(str::to_string);
            s.pins = pins;
            s.refs = refs;
            s.threads = threads;
        }
        self.restore_routed(&snapshot["routed"], resolve, now);
    }

    /// Record that a session made a request served by `account_index`, spending the weekly quota `bucket`, and
    /// re-pin only that bucket. A call missing either records the visit and pins nothing.
    pub fn touch<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        account_index: impl Into<Option<i64>>,
        bucket: impl Into<Option<&'a str>>,
        now: f64,
    ) -> Option<&mut Session> {
        let session_id = session_id.into().filter(|id| !id.is_empty())?;
        let s = self.ensure(session_id, now);
        s.last_seen = now;
        s.count += 1;
        if let (Some(idx), Some(bucket)) = (account_index.into(), bucket.into().filter(|b| !b.is_empty())) {
            s.pins.insert(bucket.to_string(), Pin { idx, at: now });
        }
        self.sweep_if_due(now);
        self.sessions.get_mut(key_of(session_id).as_ref())
    }

    /// Mark a request as started: with one in flight a session is active and cannot expire, however long it
    /// streams. Labelled here, the one call that runs once per client request.
    pub fn begin_request<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        now: f64,
        metadata: Option<&SessionMetadata<'_>>,
    ) -> Option<&mut Session> {
        let session_id = session_id.into().filter(|id| !id.is_empty())?;
        let s = self.ensure(session_id, now);
        s.in_flight += 1;
        s.last_seen = now;
        if let Some(metadata) = metadata {
            apply_metadata(s, metadata);
        }
        self.sweep_if_due(now);
        self.sessions.get_mut(key_of(session_id).as_ref())
    }

    /// Mark a request as finished. Once nothing is left outstanding the newest pin is aged to now too: without
    /// that the account which did the work reads as idle the moment a long request ends.
    pub fn end_request<'a>(&mut self, session_id: impl Into<Option<&'a str>>, now: f64) {
        let Some(id) = session_id.into().filter(|id| !id.is_empty()) else { return };
        let Some(s) = self.sessions.get_mut(key_of(id).as_ref()) else { return };
        s.in_flight = s.in_flight.saturating_sub(1);
        if s.in_flight == 0 {
            let mut newest: Option<&mut Pin> = None;
            for pin in s.pins.values_mut() {
                if newest.as_ref().is_none_or(|n| pin.at > n.at) {
                    newest = Some(pin);
                }
            }
            if let Some(pin) = newest {
                pin.at = now;
            }
        }
        s.last_seen = now;
    }

    /// Add one upstream usage report to a session's totals. A forgotten session is not brought back: the id is
    /// client input and the idle window exists to drain the map.
    pub fn record_tokens<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        bucket: impl Into<Option<&'a str>>,
        usage: &Value,
        now: f64,
    ) -> Option<Tokens> {
        let s = self.live(session_id.into(), now)?;
        let bucket = bucket.into().filter(|b| !b.is_empty())?;
        if !js::truthy(usage) {
            return None;
        }
        // Upstream omits or nulls a field; anything that is not a number counts as zero.
        let num = |name: &str| usage[name].as_f64().filter(|x| x.is_finite()).unwrap_or(0.0);
        let t = s.tokens.entry(bucket.to_string()).or_default();
        let read = num("cache_read_input_tokens");
        let creation = num("cache_creation_input_tokens");
        let input = num("input_tokens");
        t.cache_read += read;
        t.cache_creation += creation;
        t.input += input;
        t.output += num("output_tokens");
        // Only the input side describes a context; a `message_delta` carries output alone.
        if read != 0.0 || creation != 0.0 || input != 0.0 {
            t.context = read + creation + input;
        }
        t.reports += 1.0;
        Some(*t)
    }

    /// Record how one client request ended; the streak of unusable answers.
    pub fn record_outcome<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        usable: bool,
        now: f64,
    ) -> Option<u64> {
        let s = self.live(session_id.into(), now)?;
        s.starved = if usable { 0 } else { s.starved + 1 };
        Some(s.starved)
    }

    /// The outcome of a request refused before its body named the conversation: every live conversation of the
    /// session takes it. Returns how many did.
    pub fn record_outcome_for_session<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        usable: bool,
        now: f64,
    ) -> usize {
        let Some(session_id) = session_id.into().filter(|id| !id.is_empty()) else { return 0 };
        let ttl = self.known_ttl_ms;
        let mut touched = 0;
        self.sessions.retain(|_, s| {
            if s.in_flight == 0 && now - s.last_seen > ttl {
                return false;
            }
            if s.session_id.as_deref() == Some(session_id) {
                s.starved = if usable { 0 } else { s.starved + 1 };
                touched += 1;
            }
            true
        });
        touched
    }

    /// Record that a threaded request filed under `key` was answered with `message_id`, after `previous_id` when it
    /// continued a thread.
    pub fn record_thread_message<'a>(
        &mut self,
        key: impl Into<Option<&'a str>>,
        message_id: &str,
        previous_id: Option<&str>,
        now: f64,
    ) {
        let Some(s) = self.live(key.into(), now) else { return };
        if !is_message_id(message_id) {
            return;
        }
        if let Some(previous) = previous_id.filter(|p| !p.is_empty()) {
            s.threads.shift_remove(previous);
        }
        s.threads.shift_remove(message_id);
        s.threads.insert(message_id.to_string());
        while s.threads.len() > MAX_THREAD_MESSAGES {
            s.threads.shift_remove_index(0);
        }
    }

    /// The conversation of a client session which produced the message a thread continue names. The id is client
    /// input, so the walk stays inside the session that sent it.
    pub fn thread_owner<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        message_id: impl Into<Option<&'a str>>,
        now: f64,
    ) -> Option<(String, Option<String>)> {
        let session_id = session_id.into().filter(|id| !id.is_empty())?;
        let message_id = message_id.into().filter(|id| is_message_id(id))?;
        let index = self
            .sessions
            .values()
            .position(|s| s.session_id.as_deref() == Some(session_id) && s.threads.contains(message_id))?;
        let (key, s) = self.sessions.get_index(index)?;
        if self.is_expired(s, now) {
            self.sessions.shift_remove_index(index);
            return None;
        }
        Some((key.clone(), s.conversation.clone()))
    }

    /// A known session's record, dropping an expired one on the way.
    fn live(&mut self, session_id: Option<&str>, now: f64) -> Option<&mut Session> {
        let key = key_of(session_id.filter(|id| !id.is_empty())?);
        let index = self.sessions.get_index_of(key.as_ref())?;
        if self.is_expired(&self.sessions[index], now) {
            self.sessions.shift_remove_index(index);
            return None;
        }
        Some(&mut self.sessions[index])
    }

    fn ensure(&mut self, session_id: &str, now: f64) -> &mut Session {
        let key = key_of(session_id);
        // A record idle past the known window is forgotten, so its own next request does not bring its pins back.
        if self.sessions.get(key.as_ref()).is_some_and(|s| self.is_expired(s, now)) {
            self.sessions.shift_remove(key.as_ref());
        }
        if !self.sessions.contains_key(key.as_ref()) {
            self.make_room(now);
        }
        self.sessions.entry(key.into_owned()).or_insert_with(|| Session {
            first_seen: now,
            last_seen: now,
            ..Session::default()
        })
    }

    /// Keep the map under `MAX_SESSIONS`: expired entries first, then the idle one seen longest ago.
    fn make_room(&mut self, now: f64) {
        if self.sessions.len() < MAX_SESSIONS {
            return;
        }
        self.sweep(now);
        while self.sessions.len() >= MAX_SESSIONS {
            let mut oldest: Option<(usize, f64)> = None;
            for (i, s) in self.sessions.values().enumerate() {
                if s.in_flight == 0 && s.last_seen < oldest.map_or(f64::INFINITY, |(_, seen)| seen) {
                    oldest = Some((i, s.last_seen));
                }
            }
            let Some((index, _)) = oldest else { return };
            self.sessions.shift_remove_index(index);
        }
    }

    fn is_active(&self, s: &Session, now: f64) -> bool {
        s.in_flight > 0 || now - s.last_seen <= self.active_ttl_ms
    }

    fn is_expired(&self, s: &Session, now: f64) -> bool {
        s.in_flight == 0 && now - s.last_seen > self.known_ttl_ms
    }

    /// The index of the known session under a key, dropping an expired one.
    fn known_index(&mut self, session_id: Option<&str>, now: f64) -> Option<usize> {
        let key = key_of(session_id.filter(|id| !id.is_empty())?);
        let index = self.sessions.get_index_of(key.as_ref())?;
        if self.is_expired(&self.sessions[index], now) {
            self.sessions.shift_remove_index(index);
            return None;
        }
        Some(index)
    }

    /// The account a known session is pinned to for the weekly bucket governing a request.
    pub fn pinned_account<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        bucket: &str,
        now: f64,
    ) -> Option<i64> {
        let index = self.known_index(session_id.into(), now)?;
        self.sessions[index].pins.get(bucket).map(|p| p.idx)
    }

    /// The rollover observation of this session for `bucket`. Kept beside the pin, since it outlives a relocation.
    pub fn refs_for<'a>(
        &mut self,
        session_id: impl Into<Option<&'a str>>,
        bucket: &str,
        create: bool,
        now: f64,
    ) -> Option<ObservationRef> {
        let index = self.known_index(session_id.into(), now)?;
        let refs = &mut self.sessions[index].refs;
        if create && !refs.contains_key(bucket) {
            refs.insert(bucket.to_string(), Rc::new(RefCell::new(new_observation())));
        }
        refs.get(bucket).cloned()
    }

    /// Every pin a live session holds, as (pin key, bucket, account).
    pub fn live_pins(&mut self, now: f64) -> Vec<(String, String, i64)> {
        self.drop_expired(now);
        self.sessions
            .iter()
            .flat_map(|(id, s)| s.pins.iter().map(move |(bucket, pin)| (id.clone(), bucket.clone(), pin.idx)))
            .collect()
    }

    /// Drop every session's rollover observations, leaving the pins: while preemption is off a pin can move to an
    /// account its reading was not taken on.
    pub fn clear_observations(&mut self) {
        for s in self.sessions.values_mut() {
            s.refs.clear();
        }
    }

    /// Every account a known session is pinned to, most recent pin first.
    pub fn pinned_accounts<'a>(&mut self, session_id: impl Into<Option<&'a str>>, now: f64) -> Vec<i64> {
        let Some(index) = self.known_index(session_id.into(), now) else { return Vec::new() };
        let mut pins: Vec<Pin> = self.sessions[index].pins.values().copied().collect();
        pins.sort_by(|a, b| b.at.total_cmp(&a.at));
        pins.into_iter().map(|p| p.idx).collect()
    }

    /// Delete every pin naming this account (`teamrouter release`). Returns how many live conversations held one.
    pub fn release_account(&mut self, account_index: i64, now: f64) -> usize {
        let ttl = self.known_ttl_ms;
        let mut released = 0;
        for s in self.sessions.values_mut() {
            if s.in_flight == 0 && now - s.last_seen > ttl {
                continue;
            }
            let before = s.pins.len();
            s.pins.retain(|_, pin| pin.idx != account_index);
            if s.pins.len() != before {
                released += 1;
            }
        }
        released
    }

    /// Re-point every pin, observation and routed request after the account list is renumbered; `map` returns
    /// `None` for a removed account.
    pub fn remap_accounts(&mut self, map: &dyn Fn(i64) -> Option<i64>) {
        for s in self.sessions.values_mut() {
            s.pins.retain(|_, pin| match map(pin.idx) {
                Some(moved) => {
                    pin.idx = moved;
                    true
                }
                None => false,
            });
            // An observation follows the same shift. One naming the removed account still carries the rolls it
            // holds for others, on a reading that names nobody.
            s.refs.retain(|_, reading| {
                let (moved, held) = {
                    let r = reading.borrow();
                    (r.idx.and_then(map), remap_held(r.unescaped.as_deref(), map))
                };
                match moved {
                    Some(idx) => {
                        let mut r = reading.borrow_mut();
                        r.idx = Some(idx);
                        r.unescaped = held;
                        true
                    }
                    None if held.is_some() => {
                        *reading = Rc::new(RefCell::new(Observation { unescaped: held, ..new_observation() }));
                        true
                    }
                    None => false,
                }
            });
        }
        self.routed_counts.clear();
        let routed = std::mem::take(&mut self.routed);
        for (at, idx) in routed {
            if let Some(moved) = map(idx) {
                self.routed.push_back((at, moved));
                *self.routed_counts.entry(moved).or_default() += 1;
            }
        }
    }

    /// Whether this pin is load right now: the pin's own freshness, or any request in flight.
    fn pin_counts(&self, s: &Session, pin: &Pin, now: f64) -> bool {
        now - pin.at <= self.active_ttl_ms || s.in_flight > 0
    }

    /// The accounts a session is load on, each once.
    fn loaded_accounts(&self, s: &Session, now: f64) -> IndexSet<i64> {
        s.pins.values().filter(|pin| self.pin_counts(s, pin, now)).map(|pin| pin.idx).collect()
    }

    /// Record that a request was routed to an account: the unit the account's rate limits are in.
    pub fn note_routed(&mut self, account_index: impl Into<Option<i64>>, now: f64) {
        let Some(idx) = account_index.into() else { return };
        self.routed.push_back((now, idx));
        *self.routed_counts.entry(idx).or_default() += 1;
        if self.routed.len() > MAX_ROUTED {
            self.drop_routed(self.routed.len() - MAX_ROUTED);
        }
    }

    /// Requests routed to the account within the last `LOAD_WINDOW_MS`.
    pub fn recent_requests_for(&mut self, account_index: i64, now: f64) -> usize {
        self.prune_routed(now);
        self.routed_counts.get(&account_index).copied().unwrap_or(0)
    }

    fn prune_routed(&mut self, now: f64) {
        let cutoff = now - LOAD_WINDOW_MS;
        let stale = self.routed.iter().take_while(|(at, _)| *at < cutoff).count();
        if stale > 0 {
            self.drop_routed(stale);
        }
    }

    /// The routed requests of the load window, for tests.
    #[cfg(test)]
    pub(crate) fn routed(&self) -> &VecDeque<(f64, i64)> {
        &self.routed
    }

    #[cfg(test)]
    pub(crate) fn set_routed(&mut self, routed: VecDeque<(f64, i64)>) {
        self.routed_counts.clear();
        for (_, idx) in &routed {
            *self.routed_counts.entry(*idx).or_default() += 1;
        }
        self.routed = routed;
    }

    fn drop_routed(&mut self, n: usize) {
        for (_, idx) in self.routed.drain(..n.min(self.routed.len())) {
            match self.routed_counts.get_mut(&idx) {
                Some(count) if *count > 1 => *count -= 1,
                _ => {
                    self.routed_counts.remove(&idx);
                }
            }
        }
    }

    /// Active sessions pinned to the account: the load that new sessions are spread by.
    pub fn active_count_for(&self, account_index: i64, now: f64) -> usize {
        self.sessions
            .values()
            .filter(|s| {
                self.is_active(s, now) && s.pins.values().any(|p| p.idx == account_index && self.pin_counts(s, p, now))
            })
            .count()
    }

    fn drop_expired(&mut self, now: f64) {
        let ttl = self.known_ttl_ms;
        self.sessions.retain(|_, s| s.in_flight > 0 || now - s.last_seen <= ttl);
    }

    /// Ids of every known session that carries a pin.
    pub fn pinned_session_ids(&mut self, now: f64) -> Vec<String> {
        self.drop_expired(now);
        self.sessions.iter().filter(|(_, s)| !s.pins.is_empty()).map(|(id, _)| id.clone()).collect()
    }

    /// Whether a client session with this id made a request within the known window.
    pub fn knows_session<'a>(&self, session_id: impl Into<Option<&'a str>>, now: f64) -> bool {
        let Some(session_id) = session_id.into().filter(|id| !id.is_empty()) else { return false };
        self.sessions.iter().any(|(id, s)| {
            !self.is_expired(s, now) && (id == session_id || s.session_id.as_deref() == Some(session_id))
        })
    }

    /// Every live conversation of a client session.
    pub fn conversations_of<'a>(&self, session_id: impl Into<Option<&'a str>>, now: f64) -> Vec<ConversationRow> {
        let Some(session_id) = session_id.into().filter(|id| !id.is_empty()) else { return Vec::new() };
        self.sessions
            .iter()
            .filter(|(id, s)| {
                !self.is_expired(s, now) && (*id == session_id || s.session_id.as_deref() == Some(session_id))
            })
            .map(|(id, s)| {
                let mut newest: Option<(&String, f64)> = None;
                for (bucket, pin) in &s.pins {
                    if pin.at > newest.map_or(f64::NEG_INFINITY, |(_, at)| at) {
                        newest = Some((bucket, pin.at));
                    }
                }
                ConversationRow {
                    row: session_item(id, s, self.is_active(s, now)),
                    model: s.model.clone(),
                    pin_bucket: newest.map(|(bucket, _)| bucket.clone()),
                }
            })
            .collect()
    }

    fn sweep_if_due(&mut self, now: f64) {
        if now - self.last_sweep > SWEEP_INTERVAL_MS {
            self.sweep(now);
        }
    }

    /// Drop sessions idle longer than the known window.
    pub fn sweep(&mut self, now: f64) {
        self.prune_routed(now);
        self.last_sweep = now;
        self.drop_expired(now);
    }

    /// `{known, active, perAccount, knownPerAccount, perAccountBucket, tokens, starvedMax, items?}` for status. The
    /// rows are only with `detail`, since they name every session, client and project to whoever reads status.
    pub fn stats(&mut self, now: f64, detail: bool) -> Value {
        self.last_sweep = now;
        self.drop_expired(now);
        let mut known = 0u64;
        let mut active = 0u64;
        let mut per_account: IndexMap<i64, u64> = IndexMap::new();
        let mut known_per_account: IndexMap<i64, u64> = IndexMap::new();
        // Per family too: a pin is per weekly bucket, so that is the grain the answer exists at.
        let mut per_account_bucket: IndexMap<i64, IndexMap<String, u64>> = IndexMap::new();
        let mut tokens = Aggregate::default();
        let mut by_bucket: IndexMap<String, Aggregate> = IndexMap::new();
        let mut items = Vec::new();
        // The worst streak among active sessions, so it clears once a session stops trying.
        let mut starved_max = 0;
        for (id, s) in &self.sessions {
            known += 1;
            if detail {
                items.push(session_item(id, s, self.is_active(s, now)));
            }
            let known_accounts: IndexSet<i64> = s.pins.values().map(|p| p.idx).collect();
            for idx in known_accounts {
                *known_per_account.entry(idx).or_default() += 1;
            }
            for (bucket, t) in &s.tokens {
                tokens.add(t);
                by_bucket.entry(bucket.clone()).or_default().add(t);
            }
            if !self.is_active(s, now) {
                continue;
            }
            active += 1;
            starved_max = starved_max.max(s.starved);
            for idx in self.loaded_accounts(s, now) {
                *per_account.entry(idx).or_default() += 1;
            }
            for (bucket, pin) in &s.pins {
                if self.pin_counts(s, pin, now) {
                    *per_account_bucket.entry(pin.idx).or_default().entry(bucket.clone()).or_default() += 1;
                }
            }
            for (bucket, t) in &s.tokens {
                by_bucket.entry(bucket.clone()).or_default().active_context += t.context;
                tokens.active_context += t.context;
            }
        }
        let counts = |map: &IndexMap<i64, u64>| -> Map<String, Value> {
            map.iter().map(|(idx, n)| (idx.to_string(), json!(n))).collect()
        };
        let mut token_totals = tokens.to_json();
        let buckets: Map<String, Value> = by_bucket.into_iter().map(|(b, a)| (b, Value::Object(a.to_json()))).collect();
        token_totals.insert("byBucket".into(), Value::Object(buckets));
        let per_account_bucket: Map<String, Value> = per_account_bucket
            .into_iter()
            .map(|(idx, families)| (idx.to_string(), families.into_iter().map(|(b, n)| (b, json!(n))).collect()))
            .collect();
        let mut out = json!({
            "known": known,
            "active": active,
            "perAccount": counts(&per_account),
            "knownPerAccount": counts(&known_per_account),
            "perAccountBucket": per_account_bucket,
            "tokens": token_totals,
            "starvedMax": starved_max,
        });
        if detail {
            items.sort_by(|a, b| b.last_seen.total_cmp(&a.last_seen));
            if let Some(out) = out.as_object_mut() {
                out.insert("items".into(), items.iter().map(SessionRow::to_json).collect());
            }
        }
        out
    }
}

fn session_item(id: &str, s: &Session, active: bool) -> SessionRow {
    SessionRow {
        id: id.to_string(),
        active,
        in_flight: s.in_flight,
        requests: s.count,
        starved: s.starved,
        first_seen: s.first_seen,
        last_seen: s.last_seen,
        session: s.session_id.clone(),
        conversation: s.conversation.clone(),
        client: s.client.clone(),
        dimensions: s.dimensions.clone(),
        pins: s.pins.iter().map(|(bucket, p)| (bucket.clone(), p.idx)).collect(),
        tokens: s.tokens.clone(),
    }
}

/// Labels are last-write-wins; an absent one leaves the existing label alone.
fn apply_metadata(s: &mut Session, metadata: &SessionMetadata<'_>) {
    let set = |field: &mut Option<String>, value: Option<&str>| {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            *field = Some(value.to_string());
        }
    };
    set(&mut s.client, metadata.client);
    set(&mut s.session_id, metadata.session_id);
    set(&mut s.conversation, metadata.conversation);
    if let Some(dimensions) = metadata.dimensions.filter(|d| !d.is_empty()) {
        s.dimensions.get_or_insert_default().extend(dimensions.clone());
    }
}

#[cfg(test)]
#[path = "session_tracker_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "session_tracker_affinity_tests.rs"]
mod affinity_tests;
