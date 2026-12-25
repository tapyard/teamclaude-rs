//! The schema and its migrations (`src/usage/schema.js`). The SQL is the sample's byte for byte: SQLite keeps the
//! text of every definition in the file, and both programs read the same file.

use rusqlite::Connection;
use serde_json::json;

use crate::error::{Error, Result};
use crate::usage::db::{exec, scalar, sql_error};

pub const SCHEMA_VERSION: i64 = 3;

// Group keys precede ts in usage_group, so the 5h aggregate reads one index range per group instead of building a
// temporary B-tree. usage_ts is what the retention delete ranges over.
pub(crate) const V1: &str = r"
CREATE TABLE IF NOT EXISTS dim (
  id    INTEGER PRIMARY KEY,
  kind  TEXT NOT NULL,
  label TEXT NOT NULL,
  UNIQUE (kind, label)
);

CREATE TABLE IF NOT EXISTS usage (
  ts          INTEGER NOT NULL,
  caller_id   INTEGER NOT NULL,
  model_id    INTEGER NOT NULL,
  account_id  INTEGER NOT NULL,
  tokens      INTEGER NOT NULL,
  input       INTEGER NOT NULL,
  cache_read  INTEGER NOT NULL,
  cache_write INTEGER NOT NULL,
  output      INTEGER NOT NULL,
  status      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS usage_group ON usage (caller_id, model_id, account_id, ts, tokens);
CREATE INDEX IF NOT EXISTS usage_ts ON usage (ts);

CREATE TABLE IF NOT EXISTS usage_hourly (
  caller_id   INTEGER NOT NULL,
  model_id    INTEGER NOT NULL,
  account_id  INTEGER NOT NULL,
  hour        INTEGER NOT NULL,
  req         INTEGER NOT NULL,
  tokens      INTEGER NOT NULL,
  input       INTEGER NOT NULL,
  cache_read  INTEGER NOT NULL,
  cache_write INTEGER NOT NULL,
  output      INTEGER NOT NULL,
  refusals    INTEGER NOT NULL,
  PRIMARY KEY (caller_id, model_id, account_id, hour)
) WITHOUT ROWID;
";

// What a request cost against a weekly key limit, and whether it was refused for being over one. `capped` is its
// own column because an upstream 403 lands in `status` too.
pub(crate) const V2: &str = r"
ALTER TABLE usage ADD COLUMN cost_micro INTEGER NOT NULL DEFAULT 0;
ALTER TABLE usage ADD COLUMN capped INTEGER NOT NULL DEFAULT 0;
ALTER TABLE usage_hourly ADD COLUMN capped INTEGER NOT NULL DEFAULT 0;
";

// The client's session and the upstream's request id (proxy.usageHistorySessions). Raw rows only.
pub(crate) const V3: &str = r"
ALTER TABLE usage ADD COLUMN session_id TEXT;
ALTER TABLE usage ADD COLUMN request_id TEXT;
";

// Index i takes a database at user_version i to i+1. Append only: a shipped entry has run against a file somebody
// still has.
const MIGRATIONS: [&str; 3] = [V1, V2, V3];

/// `name` of the error for a file written by a newer build.
pub const SCHEMA_TOO_NEW: &str = "SchemaTooNewError";

pub fn schema_version(db: &Connection) -> Result<i64> {
    scalar(db, "PRAGMA user_version")
}

fn migrate(db: &Connection, from: i64) -> Result<()> {
    for migration in MIGRATIONS.iter().skip(usize::try_from(from).unwrap_or(0)) {
        db.execute_batch(migration).map_err(sql_error)?;
    }
    // user_version rolls back with the transaction, so a half-applied migration cannot claim to be complete.
    exec(db, &format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    exec(db, "COMMIT")
}

/// Bring an open database up to `SCHEMA_VERSION`. A file from a newer build is left untouched and reported: a
/// rollback to an older release is an ordinary event.
pub fn apply_schema(db: &Connection) -> Result<i64> {
    let from = schema_version(db)?;
    if from > SCHEMA_VERSION {
        let message = format!("usage schema version {from} is newer than {SCHEMA_VERSION}");
        let mut err = Error::new(message).with_name(SCHEMA_TOO_NEW);
        err.extra.insert("found".into(), json!(from));
        return Err(err);
    }
    if from == SCHEMA_VERSION {
        return Ok(from);
    }
    exec(db, "BEGIN IMMEDIATE")?;
    if let Err(err) = migrate(db, from) {
        // The failure may already have ended the transaction.
        let _ = exec(db, "ROLLBACK");
        return Err(err);
    }
    Ok(SCHEMA_VERSION)
}
