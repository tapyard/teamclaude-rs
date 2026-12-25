//! Writing one request into the history (`src/usage/record.js`).

use serde_json::Value;

use crate::error::Result;
use crate::js::{self, utf16_slice};
use crate::usage::db::{Store, exec, guard, run, sql_error};

pub const MAX_LABEL_LENGTH: usize = 128;
pub const UNKNOWN_LABEL: &str = "(unknown)";
pub const OVERFLOW_LABEL: &str = "(other)";

/// The three dimensions of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DimKind {
    Caller,
    Model,
    Account,
}

impl DimKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Caller => "caller",
            Self::Model => "model",
            Self::Account => "account",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Caller, Self::Model, Self::Account].into_iter().find(|k| k.as_str() == name)
    }

    /// `MAX_DIMS`: the model label is the client's own request body, so the dimension is bounded and everything
    /// past the cap folds into one row.
    pub fn max_dims(self) -> usize {
        match self {
            Self::Caller | Self::Account => 64,
            Self::Model => 256,
        }
    }
}

/// A label as it is stored; `Value::Null` stands for an absent one.
pub fn normalize_label(value: &Value) -> String {
    if value.is_null() {
        return UNKNOWN_LABEL.into();
    }
    let text = utf16_slice(js::trim(&js::string_of(value)), 0, MAX_LABEL_LENGTH);
    if text.is_empty() { UNKNOWN_LABEL.into() } else { text }
}

/// The shape a session or request id must have to be stored; anything else is stored as NULL.
fn id_or_null(value: &Value) -> Option<&str> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    value.as_str().filter(|id| (1..=128).contains(&id.len()) && id.bytes().all(allowed))
}

fn whole(value: &Value) -> f64 {
    let n = js::number_of(value);
    if n.is_finite() && n > 0.0 { n.trunc() } else { 0.0 }
}

/// The integer id of a label, interning it on first sight. The map is loaded whole at open, so SQLite is reached
/// only for a label that is new.
pub fn dim_id(store: &Store, kind: DimKind, value: &Value) -> Result<i64> {
    let label = normalize_label(value);
    let key = {
        let dims = store.dims.borrow();
        let dim = dims.get(&kind);
        if let Some(known) = dim.and_then(|d| d.by_label.get(&label)) {
            return Ok(*known);
        }
        // The last slot is the overflow label's, so the dimension holds `max_dims` rows and never one more.
        let key =
            if dim.map_or(0, |d| d.by_label.len()) < kind.max_dims() - 1 { label.as_str() } else { OVERFLOW_LABEL };
        if let Some(folded) = dim.and_then(|d| d.by_label.get(key)) {
            return Ok(*folded);
        }
        key.to_string()
    };
    let sql = store.sql.get();
    let id: i64 = store.with_db(|db| {
        run(db, sql.insert_dim, [kind.as_str(), &key])?;
        db.prepare_cached(sql.select_dim)
            .and_then(|mut s| s.query_row([kind.as_str(), &key], |row| row.get(0)))
            .map_err(sql_error)
    })?;
    let mut dims = store.dims.borrow_mut();
    let dim = dims.entry(kind).or_default();
    dim.by_label.insert(key.clone(), id);
    dim.by_id.insert(id, key);
    Ok(id)
}

/// Record one request, once, when its stream closes. `entry` is the sample's object: `ts`, `caller`, `model`,
/// `account`, `input`, `cacheRead`, `cacheWrite`, `output`, `status` (absent is 0: no answer is not a success),
/// `costMicro`, `capped`, `sessionId`, `requestId`; a missing key is `undefined`.
///
/// Numbers are bound as doubles, as `node:sqlite` binds them; the integer columns store the exact ones as integers.
pub fn record_request(store: &Store, entry: &Value) -> bool {
    let write = || {
        let ts = entry["ts"].as_f64().filter(|t| t.is_finite()).map_or_else(|| store.now(), f64::trunc);
        let input = whole(&entry["input"]);
        let cache_read = whole(&entry["cacheRead"]);
        let cache_write = whole(&entry["cacheWrite"]);
        let output = whole(&entry["output"]);
        let tokens = input + cache_read + cache_write + output;
        let status = entry["status"].as_f64().filter(|s| s.is_finite()).map_or(0.0, f64::trunc);
        let refusal = f64::from(u8::from(status == 429.0));
        let cost_micro = whole(&entry["costMicro"]);
        let capped = f64::from(u8::from(entry["capped"] == true));
        let id = |name: &str| id_or_null(&entry[name]).filter(|_| store.sessions);
        let session_id = id("sessionId");
        let request_id = id("requestId");

        let caller = dim_id(store, DimKind::Caller, &entry["caller"])? as f64;
        let model = dim_id(store, DimKind::Model, &entry["model"])? as f64;
        let account = dim_id(store, DimKind::Account, &entry["account"])? as f64;
        let hour = (ts / 3_600_000.0).floor();

        let sql = store.sql.get();
        store.with_db(|db| {
            exec(db, "BEGIN IMMEDIATE")?;
            let written = run(
                db,
                sql.insert_usage,
                rusqlite::params![
                    ts,
                    caller,
                    model,
                    account,
                    tokens,
                    input,
                    cache_read,
                    cache_write,
                    output,
                    status,
                    cost_micro,
                    capped,
                    session_id,
                    request_id
                ],
            )
            .and_then(|_| {
                run(
                    db,
                    sql.upsert_hourly,
                    rusqlite::params![
                        caller,
                        model,
                        account,
                        hour,
                        tokens,
                        input,
                        cache_read,
                        cache_write,
                        output,
                        refusal,
                        capped
                    ],
                )
            })
            .and_then(|_| exec(db, "COMMIT"));
            if written.is_err() {
                // The failure may already have ended the transaction.
                let _ = exec(db, "ROLLBACK");
            }
            written
        })?;
        Ok(true)
    };
    guard(store, "record", write, false)
}
