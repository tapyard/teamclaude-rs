//! The usage history in SQLite (`src/usage/db.js`): the same file, schema, pragmas and value types as the sample's
//! `node:sqlite` store.
//!
//! Serving the pool is the instance's job, so nothing here returns an error to the caller: every failure leaves a
//! store the recorder and the route can call.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use indexmap::IndexMap;
use rusqlite::{Connection, OpenFlags, Params, ffi};
use serde_json::{Map, Value, json};

use crate::clock::{self, Timer, now_ms};
use crate::error::{Error, Result, errno_code};
use crate::js;
use crate::usage::record::DimKind;
use crate::usage::schema::{SCHEMA_TOO_NEW, apply_schema};

pub const TICK_MS: f64 = 60_000.0;
pub const PRUNE_INTERVAL_MS: f64 = 86_400_000.0;
pub const RAW_RETENTION_MS: f64 = 90.0 * 86_400_000.0;
pub const ROLLUP_RETENTION_MS: f64 = 400.0 * 86_400_000.0;
/// Caps the rows ANALYZE samples per index: 5 ms instead of 54 ms on a full table, for the same plans.
const ANALYSIS_LIMIT: u32 = 400;

const SIDECARS: [&str; 2] = ["-wal", "-shm"];

/// `code` of every failure inside SQLite, as `node:sqlite` has it.
const SQLITE_ERROR: &str = "ERR_SQLITE_ERROR";

/// The statements of the store. Fields, so that a test can make one of them fail.
#[derive(Clone, Copy, Debug)]
pub struct Statements {
    pub insert_dim: &'static str,
    pub select_dim: &'static str,
    pub insert_usage: &'static str,
    pub upsert_hourly: &'static str,
    pub prune_usage: &'static str,
    pub prune_hourly: &'static str,
    pub week_spend: &'static str,
    pub summary_raw: &'static str,
    pub summary_hourly: &'static str,
}

pub const STATEMENTS: Statements = Statements {
    insert_dim: "INSERT OR IGNORE INTO dim (kind, label) VALUES (?, ?)",
    select_dim: "SELECT id FROM dim WHERE kind = ? AND label = ?",
    insert_usage: "INSERT INTO usage
      (ts, caller_id, model_id, account_id, tokens, input, cache_read, cache_write, output, status, cost_micro, capped, session_id, request_id)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    upsert_hourly: "INSERT INTO usage_hourly
      (caller_id, model_id, account_id, hour, req, tokens, input, cache_read, cache_write, output, refusals, capped)
    VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?)
    ON CONFLICT (caller_id, model_id, account_id, hour) DO UPDATE SET
      req         = req + 1,
      tokens      = tokens + excluded.tokens,
      input       = input + excluded.input,
      cache_read  = cache_read + excluded.cache_read,
      cache_write = cache_write + excluded.cache_write,
      output      = output + excluded.output,
      refusals    = refusals + excluded.refusals,
      capped      = capped + excluded.capped",
    prune_usage: "DELETE FROM usage WHERE ts < ?",
    prune_hourly: "DELETE FROM usage_hourly WHERE hour < ?",
    week_spend: "SELECT caller_id, SUM(cost_micro) AS micro FROM usage WHERE ts >= ? AND ts < ? GROUP BY caller_id",
    summary_raw: crate::usage::query::RAW_SQL,
    summary_hourly: crate::usage::query::HOURLY_SQL,
};

/// The labels of one dimension, both ways.
#[derive(Debug, Default)]
pub struct DimCache {
    pub by_label: HashMap<String, i64>,
    pub by_id: HashMap<i64, String>,
}

pub type NowFn = Rc<dyn Fn() -> f64>;
pub type ErrorHook = Rc<dyn Fn(&str, &Error)>;

/// The last failure, for status.
#[derive(Clone, Debug, PartialEq)]
pub struct LastError {
    pub label: String,
    pub message: String,
    pub at: f64,
}

/// The handle every usage function takes. `disabled` gates every operation.
pub struct Store {
    pub path: PathBuf,
    now: NowFn,
    on_error: Option<ErrorHook>,
    /// Whether raw rows carry the session and upstream request ids.
    pub sessions: bool,
    pub(crate) db: RefCell<Option<Connection>>,
    pub(crate) sql: Cell<Statements>,
    pub(crate) dims: RefCell<HashMap<DimKind, DimCache>>,
    /// Window to (computed at, summary).
    pub(crate) memo: RefCell<HashMap<&'static str, (f64, Rc<Value>)>>,
    errors: RefCell<IndexMap<String, u64>>,
    last_error: RefCell<Option<LastError>>,
    disabled: Cell<bool>,
    reason: RefCell<Option<String>>,
    set_aside: RefCell<Option<String>>,
    last_prune_at: Cell<f64>,
    timer: RefCell<Option<Timer>>,
}

/// The arguments of `openUsageStore`.
#[derive(Clone, Default)]
pub struct StoreOptions {
    pub path: PathBuf,
    /// `Date.now` when absent.
    pub now: Option<NowFn>,
    pub on_error: Option<ErrorHook>,
    /// `proxy.usageHistorySessions`.
    pub sessions: bool,
}

impl Store {
    fn new(options: StoreOptions) -> Self {
        Self {
            path: options.path,
            now: options.now.unwrap_or_else(|| Rc::new(now_ms)),
            on_error: options.on_error,
            sessions: options.sessions,
            db: RefCell::new(None),
            sql: Cell::new(STATEMENTS),
            dims: RefCell::default(),
            memo: RefCell::default(),
            errors: RefCell::default(),
            last_error: RefCell::default(),
            disabled: Cell::new(true),
            reason: RefCell::default(),
            set_aside: RefCell::default(),
            last_prune_at: Cell::new(0.0),
            timer: RefCell::default(),
        }
    }

    pub fn now(&self) -> f64 {
        (self.now)()
    }

    pub fn disabled(&self) -> bool {
        self.disabled.get()
    }

    /// Turn every later call into a no-op, as writing `store.disabled` does in the sample.
    pub fn disable(&self) {
        self.disabled.set(true);
    }

    /// Why the store is off.
    pub fn reason(&self) -> Option<String> {
        self.reason.borrow().clone()
    }

    /// Where a corrupt database was renamed to.
    pub fn set_aside(&self) -> Option<String> {
        self.set_aside.borrow().clone()
    }

    pub fn error_count(&self, label: &str) -> u64 {
        self.errors.borrow().get(label).copied().unwrap_or(0)
    }

    pub fn last_prune_at(&self) -> f64 {
        self.last_prune_at.get()
    }

    /// Run `f` on the open database.
    pub(crate) fn with_db<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        match self.db.borrow().as_ref() {
            Some(db) => f(db),
            None => Err(Error::coded(SQLITE_ERROR, "database is not open")),
        }
    }
}

/// A rusqlite error as `node:sqlite` reports it: SQLite's own message, the extended result code on `errcode`.
pub(crate) fn sql_error(err: rusqlite::Error) -> Error {
    let (message, errcode) = match err {
        rusqlite::Error::SqliteFailure(failure, message) => {
            let message = message.unwrap_or_else(|| ffi::code_to_str(failure.extended_code.get()).to_string());
            (message, Some(failure.extended_code.get()))
        }
        rusqlite::Error::SqlInputError { error, msg, .. } => (msg, Some(error.extended_code.get())),
        other => (other.to_string(), None),
    };
    let mut out = Error::coded(SQLITE_ERROR, message);
    if let Some(code) = errcode {
        out.extra.insert("errcode".into(), json!(code));
    }
    out
}

/// Run one statement, discarding any rows it returns (a PRAGMA answers with one).
pub(crate) fn exec(db: &Connection, sql: &str) -> Result<()> {
    let mut statement = db.prepare(sql).map_err(sql_error)?;
    let mut rows = statement.raw_query();
    while rows.next().map_err(sql_error)?.is_some() {}
    Ok(())
}

/// Run a prepared statement that changes rows; how many.
pub(crate) fn run(db: &Connection, sql: &str, params: impl Params) -> Result<usize> {
    db.prepare_cached(sql).and_then(|mut s| s.execute(params)).map_err(sql_error)
}

/// The first column of the first row as an integer, 0 without one.
pub(crate) fn scalar(db: &Connection, sql: &str) -> Result<i64> {
    let mut statement = db.prepare(sql).map_err(sql_error)?;
    let mut rows = statement.raw_query();
    match rows.next().map_err(sql_error)? {
        Some(row) => row.get(0).map_err(sql_error),
        None => Ok(0),
    }
}

/// Open the usage database, or return a disabled store. A database that will not open leaves the store disabled; a
/// corrupt one is renamed aside and recreated, since corruption does not heal and losing history beats refusing to
/// serve.
pub fn open_usage_store(options: StoreOptions) -> Rc<Store> {
    let store = Rc::new(Store::new(options));
    let path = store.path.clone();
    if path != Path::new(":memory:")
        && let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && let Err(err) = std::fs::create_dir_all(dir)
    {
        let failure = Error::coded(errno_code(&err), Error::fs("mkdir", dir, &err).message.clone());
        fail(&store, &failure);
        return store;
    }
    let db = match connect(&path) {
        Ok(db) => db,
        Err(err) if is_corruption(&err) => {
            let recreated = move_aside(&path, store.now()).and_then(|aside| {
                *store.set_aside.borrow_mut() = Some(aside);
                connect(&path)
            });
            match recreated {
                Ok(db) => db,
                Err(err) => {
                    fail(&store, &err);
                    return store;
                }
            }
        }
        Err(err) => {
            fail(&store, &err);
            return store;
        }
    };
    let sql = store.sql.get();
    let prepared = [
        sql.insert_dim,
        sql.select_dim,
        sql.insert_usage,
        sql.upsert_hourly,
        sql.prune_usage,
        sql.prune_hourly,
        sql.week_spend,
    ]
    .iter()
    .try_for_each(|statement| db.prepare_cached(statement).map(drop).map_err(sql_error));
    if let Err(err) = prepared {
        fail(&store, &err);
        return store;
    }
    *store.db.borrow_mut() = Some(db);
    store.disabled.set(false);
    load_dims(&store);
    store
}

/// A store that records nothing, for a server run without history.
pub fn no_usage_store() -> Rc<Store> {
    Rc::new(Store::new(StoreOptions::default()))
}

/// The file holds account names and client-key names, so it is the owner's alone; SQLite would create it under the
/// umask. The -wal and -shm files take its mode. Best effort: a filesystem without modes is no reason to stop.
fn restrict_to_owner(path: &Path) {
    if path == Path::new(":memory:") {
        return;
    }
    let opened = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path);
    if opened.is_ok() {
        // SQLite reports a path it cannot open.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn connect(path: &Path) -> Result<Connection> {
    restrict_to_owner(path);
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(path, flags).map_err(sql_error)?;
    // No busy wait: every call runs on the event loop, so a lock held by another process fails the write at once.
    db.busy_timeout(Duration::ZERO).map_err(sql_error)?;
    db.set_prepared_statement_cache_capacity(16);
    exec(&db, "PRAGMA journal_mode = WAL")?;
    exec(&db, "PRAGMA synchronous = NORMAL")?;
    exec(&db, "PRAGMA busy_timeout = 0")?;
    exec(&db, &format!("PRAGMA analysis_limit = {ANALYSIS_LIMIT}"))?;
    // A cheap read that faults in page 1 and the schema, where a truncated or overwritten file breaks.
    exec(&db, "SELECT count(*) AS n FROM sqlite_schema")?;
    apply_schema(&db)?;
    exec(&db, "SELECT ts FROM usage ORDER BY ts DESC LIMIT 1")?;
    ensure_statistics(&db)?;
    Ok(db)
}

/// Both served queries need the planner to know how few callers, models and accounts there are: without that the
/// index is scanned end to end, 5 to 12 times slower.
fn ensure_statistics(db: &Connection) -> Result<()> {
    let present = scalar(db, "SELECT count(*) AS n FROM sqlite_schema WHERE name = 'sqlite_stat1'")? != 0
        && scalar(db, "SELECT count(*) AS n FROM sqlite_stat1 WHERE tbl = 'usage'")? != 0;
    if !present {
        exec(db, "ANALYZE")?;
    }
    Ok(())
}

fn fail(store: &Store, err: &Error) {
    store.disabled.set(true);
    let reason = if err.name == SCHEMA_TOO_NEW {
        "schema-newer".to_string()
    } else {
        err.code().unwrap_or("open-failed").to_string()
    };
    *store.reason.borrow_mut() = Some(reason);
    note(store, "open", err);
}

// A version this build cannot write is a decision, not damage, so it never takes the recreate path.
fn is_corruption(err: &Error) -> bool {
    if err.name == SCHEMA_TOO_NEW {
        return false;
    }
    if matches!(err.extra.get("errcode").and_then(Value::as_i64), Some(11 | 26)) {
        return true;
    }
    let message = err.message.to_lowercase();
    ["malformed", "not a database", "corrupt", "encrypted"].iter().any(|m| message.contains(m))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn move_aside(path: &Path, stamp: f64) -> Result<String> {
    let target = with_suffix(path, &format!(".corrupt-{}", js::to_string(stamp)));
    std::fs::rename(path, &target).map_err(|e| Error::fs("rename", path, &e))?;
    for suffix in SIDECARS {
        let sidecar = with_suffix(path, suffix);
        if sidecar.exists() {
            // The main file is what matters.
            let _ = std::fs::rename(&sidecar, with_suffix(&target, suffix));
        }
    }
    Ok(target.to_string_lossy().into_owned())
}

fn load_dims(store: &Store) {
    guard(
        store,
        "load-dims",
        || {
            store.with_db(|db| {
                let mut statement = db.prepare("SELECT id, kind, label FROM dim").map_err(sql_error)?;
                let mut rows = statement.raw_query();
                let mut dims = store.dims.borrow_mut();
                while let Some(row) = rows.next().map_err(sql_error)? {
                    let kind: String = row.get(1).map_err(sql_error)?;
                    let Some(kind) = DimKind::from_name(&kind) else { continue };
                    let id: i64 = row.get(0).map_err(sql_error)?;
                    let label: String = row.get(2).map_err(sql_error)?;
                    let dim = dims.entry(kind).or_default();
                    dim.by_label.insert(label.clone(), id);
                    dim.by_id.insert(id, label);
                }
                Ok(())
            })
        },
        (),
    );
}

fn note(store: &Store, label: &str, err: &Error) {
    *store.errors.borrow_mut().entry(label.to_string()).or_default() += 1;
    let at = store.now();
    *store.last_error.borrow_mut() = Some(LastError { label: label.into(), message: err.message.clone(), at });
    if let Some(hook) = &store.on_error {
        hook(label, err);
    }
}

/// Run a database call so that no failure of it can reach the proxy path. A disabled store answers the fallback.
pub fn guard<T>(store: &Store, label: &str, f: impl FnOnce() -> Result<T>, fallback: T) -> T {
    if store.disabled() {
        return fallback;
    }
    match f() {
        Ok(value) => value,
        Err(err) => {
            note(store, label, &err);
            fallback
        }
    }
}

pub fn checkpoint(store: &Store) -> bool {
    let run = || store.with_db(|db| exec(db, "PRAGMA wal_checkpoint(PASSIVE)")).map(|()| true);
    guard(store, "checkpoint", run, false)
}

/// Rows a prune dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pruned {
    pub usage: usize,
    pub usage_hourly: usize,
}

/// Drop rows past retention. Raw rows go at 90 days and rollup rows at 400, so the rollup, which serves the long
/// windows, can be rebuilt from nothing but itself.
pub fn prune(store: &Store, at: f64) -> Option<Pruned> {
    let sql = store.sql.get();
    let drop_rows = || {
        store.with_db(|db| {
            let usage = run(db, sql.prune_usage, [at - RAW_RETENTION_MS])?;
            let hour = ((at - ROLLUP_RETENTION_MS) / 3_600_000.0).floor();
            let usage_hourly = run(db, sql.prune_hourly, [hour])?;
            store.last_prune_at.set(at);
            Ok(Some(Pruned { usage, usage_hourly }))
        })
    };
    guard(store, "prune", drop_rows, None)
}

pub fn tick(store: &Store, at: f64) {
    checkpoint(store);
    if at - store.last_prune_at.get() < PRUNE_INTERVAL_MS {
        return;
    }
    prune(store, at);
    // Re-runs the bounded ANALYZE only once the statistics stop describing the tables.
    guard(store, "optimize", || store.with_db(|db| exec(db, "PRAGMA optimize")), ());
}

/// Start the background tick: the checkpoint that bounds what a host crash loses, and the retention sweep, driven
/// by elapsed time so that a box rebooted daily still prunes.
pub fn start_ticks(store: &Rc<Store>, interval_ms: f64) {
    if store.disabled() || store.timer.borrow().is_some() {
        return;
    }
    let ticking = store.clone();
    let timer = clock::set_interval(interval_ms, move || tick(&ticking, ticking.now()));
    *store.timer.borrow_mut() = Some(timer);
}

pub fn close_usage_store(store: &Store) {
    if let Some(timer) = store.timer.borrow_mut().take() {
        timer.clear();
    }
    let close = || {
        store.with_db(|db| exec(db, "PRAGMA wal_checkpoint(TRUNCATE)"))?;
        match store.db.borrow_mut().take() {
            Some(db) => db.close().map_err(|(_, err)| sql_error(err)),
            None => Ok(()),
        }
    };
    guard(store, "close", close, ());
    store.disabled.set(true);
    store.memo.borrow_mut().clear();
}

/// `{enabled, reason, setAside, errors, lastError}`.
pub fn usage_stats(store: &Store) -> Value {
    let errors: Map<String, Value> = store.errors.borrow().iter().map(|(k, n)| (k.clone(), json!(n))).collect();
    let last_error = store
        .last_error
        .borrow()
        .as_ref()
        .map(|e| json!({"label": e.label, "message": e.message, "at": js::value::number(e.at)}));
    json!({
        "enabled": !store.disabled(),
        "reason": store.reason(),
        "setAside": store.set_aside(),
        "errors": errors,
        "lastError": last_error,
    })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
