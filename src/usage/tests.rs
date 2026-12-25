//! `usage.test.js`, `usage-route-capped.test.js`, `usage-schema-v2.test.js`, and the interchange with the files
//! `node:sqlite` writes.

use std::os::unix::fs::PermissionsExt;

use rusqlite::types::ValueRef;

use super::*;
use crate::js::date;
use crate::support::TempDir;
use crate::usage::query::{HOURLY_SQL, MEMO_TTL_MS, RAW_SQL, usage_summary, window_bounds};
use crate::usage::record::{MAX_LABEL_LENGTH, dim_id, normalize_label, record_request};
use crate::usage::schema::{SCHEMA_VERSION, schema_version};

const HOUR: f64 = 3_600_000.0;
const DAY: f64 = 86_400_000.0;

fn t0() -> f64 {
    date::utc(2026, 8, 19, 12, 0, 0, 0)
}

fn open_at(path: &Path, at: f64) -> Rc<Store> {
    open_usage_store(StoreOptions { path: path.into(), now: Some(Rc::new(move || at)), ..StoreOptions::default() })
}

/// A store in its own directory, which lives as long as the store does.
struct Fresh {
    _dir: TempDir,
    store: Rc<Store>,
}

impl std::ops::Deref for Fresh {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.store
    }
}

impl Drop for Fresh {
    fn drop(&mut self) {
        close_usage_store(&self.store);
    }
}

fn fresh_at(at: f64) -> Fresh {
    let dir = TempDir::new();
    let store = open_at(&dir.join("usage.db"), at);
    Fresh { _dir: dir, store }
}

fn fresh() -> Fresh {
    fresh_at(t0())
}

/// Rows as objects keyed by column name.
fn query(db: &Connection, sql: &str, params: impl Params) -> Vec<Value> {
    let mut statement = db.prepare(sql).unwrap();
    let names: Vec<String> = statement.column_names().map(ToString::to_string).collect();
    let mut rows = statement.query(params).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let object: Map<String, Value> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let value = match row.get_ref(i).unwrap() {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(x) => json!(x),
                    ValueRef::Text(t) | ValueRef::Blob(t) => json!(String::from_utf8_lossy(t)),
                };
                (name.clone(), value)
            })
            .collect();
        out.push(Value::Object(object));
    }
    out
}

fn raw(store: &Store, sql: &str) -> Vec<Value> {
    query(store.db.borrow().as_ref().unwrap(), sql, [])
}

fn count(store: &Store, sql: &str) -> i64 {
    scalar(store.db.borrow().as_ref().unwrap(), sql).unwrap()
}

fn version(store: &Store) -> i64 {
    schema_version(store.db.borrow().as_ref().unwrap()).unwrap()
}

#[track_caller]
fn same(actual: &Value, expected: &Value) {
    assert!(
        js::value::deep_equal(actual, expected),
        "\n{}\n  is not\n{}",
        js::stringify(actual),
        js::stringify(expected)
    );
}

#[track_caller]
fn rows_are(store: &Store, sql: &str, expected: Value) {
    same(&Value::Array(raw(store, sql)), &expected);
}

fn record(store: &Store, entry: Value) -> bool {
    record_request(store, &entry)
}

/// One plain request.
fn request(store: &Store, ts: f64, caller: &str, model: &str, account: &str, input: u32) -> bool {
    record(store, json!({"ts": ts, "caller": caller, "model": model, "account": account, "input": input}))
}

fn summary(store: &Store, window: &str, at: f64) -> Rc<Value> {
    usage_summary(store, window, at).unwrap()
}

fn total(summary: &Value, name: &str) -> f64 {
    summary["totals"][name].as_f64().unwrap()
}

/// The named fields of every row of a list.
fn pick(summary: &Value, list: &str, fields: &[&str]) -> Value {
    summary[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| Value::Array(fields.iter().map(|f| row[*f].clone()).collect()))
        .collect()
}

/// `mulberry32`.
struct Rng(u32);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6D2B_79F5);
        let mut t = (self.0 ^ (self.0 >> 15)).wrapping_mul(1 | self.0);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() * n as f64) as usize
    }
}

fn seed(store: &Store, rows: u32, from: f64, to: f64) {
    let callers = ["laptop", "ci-runner", "sandbox", "build-box"];
    let models = ["claude-opus-4-5-20251101", "claude-sonnet-4-5-20250929", "claude-haiku-4-5-20251001"];
    let accounts = ["acct-a1b2c3d4", "acct-e5f6a7b8"];
    let mut rng = Rng(7);
    for i in 0..rows {
        let refused = rng.next() < 0.02;
        let ts = (from + (to - from) * (f64::from(i) / f64::from(rows))).floor();
        let caller = callers[rng.below(callers.len())];
        let model = models[rng.below(models.len())];
        let account = accounts[rng.below(accounts.len())];
        let mut amount = |max: usize| if refused { 0 } else { rng.below(max) };
        let entry = json!({
            "ts": ts, "caller": caller, "model": model, "account": account,
            "input": amount(900), "cacheRead": amount(260_000), "cacheWrite": amount(30_000), "output": amount(9000),
            "status": if refused { 429 } else { 200 },
        });
        record(store, entry);
    }
}

// ── schema ──

// js: usage.test.js:84
#[test]
fn a_fresh_database_is_created_at_the_current_version_in_wal() {
    let store = fresh();
    assert!(!store.disabled());
    assert_eq!(version(&store), SCHEMA_VERSION);
    rows_are(&store, "PRAGMA journal_mode", json!([{"journal_mode": "wal"}]));
    rows_are(
        &store,
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        json!([{"name": "dim"}, {"name": "usage"}, {"name": "usage_hourly"}]),
    );
    rows_are(
        &store,
        "SELECT name FROM sqlite_schema WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        json!([{"name": "usage_group"}, {"name": "usage_ts"}]),
    );
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// js: usage.test.js:99
#[test]
fn the_database_file_is_readable_by_its_owner_only() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    let first = open_at(&path, t0());
    request(&first, t0(), "laptop", "opus", "acct-a", 0);
    for file in [path.clone(), dir.join("usage.db-wal")] {
        assert_eq!(mode(&file), 0o600, "{}", file.display());
    }
    close_usage_store(&first);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let second = open_at(&path, t0());
    assert_eq!(mode(&path), 0o600);
    close_usage_store(&second);
}

// js: usage.test.js:111
#[test]
fn reopening_keeps_rows_version_and_interned_labels() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    let first = open_at(&path, t0());
    record(
        &first,
        json!({"ts": t0(), "caller": "ci-runner", "model": "opus", "account": "acct-a", "input": 10, "output": 5}),
    );
    let dims = raw(&first, "SELECT id, kind, label FROM dim ORDER BY id");
    close_usage_store(&first);

    let second = open_at(&path, t0());
    assert!(!second.disabled());
    assert_eq!(version(&second), SCHEMA_VERSION);
    assert_eq!(count(&second, "SELECT count(*) FROM usage"), 1);
    assert_eq!(raw(&second, "SELECT id, kind, label FROM dim ORDER BY id"), dims);
    let caller = dims.iter().find(|r| r["kind"] == "caller").unwrap();
    assert_eq!(dim_id(&second, DimKind::Caller, &json!("ci-runner")).unwrap(), caller["id"].as_i64().unwrap());
    assert_eq!(count(&second, "SELECT count(*) FROM dim"), dims.len() as i64);
    close_usage_store(&second);
}

fn set_version(path: &Path, version: i64) {
    let bare = Connection::open(path).unwrap();
    exec(&bare, &format!("PRAGMA user_version = {version}")).unwrap();
}

fn read_version(path: &Path) -> i64 {
    scalar(&Connection::open(path).unwrap(), "PRAGMA user_version").unwrap()
}

// js: usage.test.js:128
#[test]
fn a_database_of_a_newer_build_is_left_alone() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    close_usage_store(&open_at(&path, t0()));
    set_version(&path, SCHEMA_VERSION + 1);

    let store = open_at(&path, t0());
    assert!(store.disabled());
    assert_eq!(store.reason().as_deref(), Some("schema-newer"));
    assert_eq!(store.set_aside(), None);
    assert!(path.exists());
    assert_eq!(read_version(&path), SCHEMA_VERSION + 1);
}

// ── recording ──

// js: usage.test.js:145
#[test]
fn a_request_round_trips_through_both_tables() {
    let store = fresh();
    let ts = t0() + 1234.0;
    assert!(record(
        &store,
        json!({
            "ts": ts, "caller": "laptop", "model": "claude-opus-4-5-20251101", "account": "acct-a1b2c3d4",
            "input": 700, "cacheRead": 120_000, "cacheWrite": 4000, "output": 900, "status": 200,
        })
    ));
    rows_are(
        &store,
        "SELECT u.ts, u.tokens, u.input, u.cache_read, u.cache_write, u.output, u.status,
            c.label AS caller, m.label AS model, a.label AS account
          FROM usage u JOIN dim c ON c.id = u.caller_id JOIN dim m ON m.id = u.model_id JOIN dim a ON a.id = u.account_id",
        json!([{
            "ts": ts, "tokens": 125_600, "input": 700, "cache_read": 120_000, "cache_write": 4000, "output": 900,
            "status": 200, "caller": "laptop", "model": "claude-opus-4-5-20251101", "account": "acct-a1b2c3d4",
        }]),
    );
    rows_are(
        &store,
        "SELECT hour, req, tokens, input, cache_read, cache_write, output, refusals FROM usage_hourly",
        json!([{
            "hour": (ts / HOUR).floor(), "req": 1, "tokens": 125_600, "input": 700, "cache_read": 120_000,
            "cache_write": 4000, "output": 900, "refusals": 0,
        }]),
    );
    rows_are(
        &store,
        "SELECT kind, label FROM dim ORDER BY kind",
        json!([
            {"kind": "account", "label": "acct-a1b2c3d4"},
            {"kind": "caller", "label": "laptop"},
            {"kind": "model", "label": "claude-opus-4-5-20251101"},
        ]),
    );
}

// js: usage.test.js:173
#[test]
fn a_refusal_is_an_ordinary_row_with_no_tokens() {
    let store = fresh();
    let entry = |ts: f64, status: Value| json!({"ts": ts, "caller": "build-box", "model": "opus", "account": "acct-a", "status": status});
    record(&store, entry(t0(), json!(429)));
    rows_are(&store, "SELECT tokens, status FROM usage", json!([{"tokens": 0, "status": 429}]));
    rows_are(&store, "SELECT req, tokens, refusals FROM usage_hourly", json!([{"req": 1, "tokens": 0, "refusals": 1}]));
    record(&store, entry(t0() + 1.0, Value::Null));
    rows_are(&store, "SELECT status FROM usage ORDER BY ts", json!([{"status": 429}, {"status": 0}]));
}

// js: usage.test.js:183
#[test]
fn requests_in_one_hour_accumulate_into_one_rollup_row() {
    let store = fresh();
    for i in 0..5 {
        let ts = t0() + f64::from(i) * 1000.0;
        record(
            &store,
            json!({"ts": ts, "caller": "ci-runner", "model": "opus", "account": "acct-a", "input": 10, "output": 1}),
        );
    }
    rows_are(
        &store,
        "SELECT req, tokens, input, output FROM usage_hourly",
        json!([{"req": 5, "tokens": 55, "input": 50, "output": 5}]),
    );
}

// js: usage.test.js:192
#[test]
fn labels_are_normalised_and_absent_ones_are_unknown() {
    assert_eq!(normalize_label(&Value::Null), "(unknown)");
    assert_eq!(normalize_label(&json!("   ")), "(unknown)");
    assert_eq!(normalize_label(&json!("  build-box  ")), "build-box");
    assert_eq!(normalize_label(&json!("x".repeat(500))).len(), MAX_LABEL_LENGTH);

    let store = fresh();
    record(&store, json!({"ts": t0(), "input": 1}));
    rows_are(&store, "SELECT DISTINCT label FROM dim", json!([{"label": "(unknown)"}]));
}

// js: usage.test.js:203
#[test]
fn a_client_inventing_labels_cannot_grow_the_dimension() {
    let store = fresh();
    let cap = DimKind::Model.max_dims();
    for i in 0..cap + 40 {
        request(&store, t0(), "build-box", &format!("model-{i}"), "acct-a", 1);
    }
    assert_eq!(count(&store, "SELECT count(*) FROM dim WHERE kind = 'model'"), cap as i64);
    assert_eq!(count(&store, "SELECT count(*) FROM dim WHERE kind = 'model' AND label = '(other)'"), 1);
    let models = summary(&store, "5h", t0() + 1.0);
    assert!(models["models"].as_array().unwrap().iter().any(|m| m["model"] == "(other)"));
}

fn spy(store: &Store, change: impl FnOnce(&mut Statements)) {
    let mut sql = store.sql.get();
    change(&mut sql);
    store.sql.set(sql);
}

// js: usage.test.js:214
#[test]
fn interning_a_known_label_never_reaches_the_database_again() {
    let store = fresh();
    request(&store, t0(), "build-box", "opus", "acct-a", 1);
    spy(&store, |sql| {
        sql.insert_dim = "SELECT explode";
        sql.select_dim = "SELECT explode";
    });
    for i in 0..5 {
        assert!(request(&store, t0() + f64::from(i), "build-box", "opus", "acct-a", 1));
    }
    assert_eq!(count(&store, "SELECT count(*) FROM usage"), 6);
    // The spy is live: an unseen label does reach it, and the failure is swallowed.
    assert!(!request(&store, t0(), "someone-new", "opus", "acct-a", 1));
    assert_eq!(store.error_count("record"), 1);
}

// js: usage.test.js:232
#[test]
fn a_write_failure_is_swallowed() {
    let store = fresh();
    spy(&store, |sql| sql.upsert_hourly = "SELECT explode");
    assert!(!request(&store, t0(), "build-box", "opus", "acct-a", 1));
    assert_eq!(store.error_count("record"), 1);
    // The transaction was rolled back, so the connection is still usable.
    store.sql.set(STATEMENTS);
    assert!(request(&store, t0(), "build-box", "opus", "acct-a", 1));
    assert_eq!(count(&store, "SELECT count(*) FROM usage"), 1);
}

// ── aggregates ──

// js: usage.test.js:247
#[test]
fn the_rollup_agrees_with_a_raw_aggregate_over_the_same_span() {
    let store = fresh();
    seed(&store, 4000, t0() - 20.0 * DAY, t0());
    for window in ["24h", "7d", "30d"] {
        let summed = summary(&store, window, t0());
        assert_eq!(summed["source"], "hourly");
        let bound = window_bounds(window, t0()).unwrap().bound;
        let rows = query(store.db.borrow().as_ref().unwrap(), RAW_SQL, [bound * HOUR]);
        let column = |name: &str| rows.iter().map(|r| r[name].as_f64().unwrap()).sum::<f64>();
        assert!(column("requests") > 0.0, "{window} covered no rows");
        for (measure, name) in [
            ("requests", "requests"),
            ("tokens", "tokens"),
            ("input", "input"),
            ("cacheRead", "cache_read"),
            ("cacheWrite", "cache_write"),
            ("output", "output"),
            ("refusals", "refusals"),
            ("capped", "capped"),
        ] {
            assert_eq!(total(&summed, measure), column(name), "{window} {measure}");
        }
        let mut by_caller: HashMap<String, f64> = HashMap::new();
        for r in &rows {
            let label = store.dims.borrow()[&DimKind::Caller].by_id[&r["caller_id"].as_i64().unwrap()].clone();
            *by_caller.entry(label).or_default() += r["tokens"].as_f64().unwrap();
        }
        let served: HashMap<String, f64> = summed["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["caller"].as_str().unwrap().to_string(), c["tokens"].as_f64().unwrap()))
            .collect();
        assert_eq!(served, by_caller, "{window}");
    }
}

// js: usage.test.js:277
#[test]
fn the_5h_window_cuts_raw_rows_at_the_millisecond() {
    let store = fresh();
    request(&store, t0() - 5.0 * HOUR, "ci-runner", "opus", "acct-a", 100);
    request(&store, t0() - 5.0 * HOUR - 1.0, "ci-runner", "opus", "acct-a", 7);
    let s = summary(&store, "5h", t0());
    assert_eq!(s["source"], "raw");
    assert_eq!(s["since"].as_f64(), Some(t0() - 5.0 * HOUR));
    assert_eq!((total(&s, "requests"), total(&s, "tokens")), (1.0, 100.0));
}

// js: usage.test.js:288
#[test]
fn an_hour_boundary_splits_the_rollup_without_moving_the_total() {
    let store = fresh();
    let start = (t0() / HOUR).ceil() * HOUR;
    for (ts, input) in [(start - 1.0, 11), (start, 22), (start + 1.0, 33)] {
        request(&store, ts, "ci-runner", "opus", "acct-a", input);
    }
    rows_are(
        &store,
        "SELECT hour, req, tokens FROM usage_hourly ORDER BY hour",
        json!([
            {"hour": start / HOUR - 1.0, "req": 1, "tokens": 11},
            {"hour": start / HOUR, "req": 2, "tokens": 55},
        ]),
    );
    let at = start + 2.0;
    let s = summary(&store, "7d", at);
    assert_eq!((total(&s, "requests"), total(&s, "tokens")), (3.0, 66.0));
    let since = s["since"].as_f64().unwrap();
    assert_eq!(since % HOUR, 0.0);
    assert_eq!(since, ((at / HOUR).floor() - 167.0) * HOUR);
}

// js: usage.test.js:309
#[test]
fn the_summary_carries_the_shape_the_page_renders() {
    let store = fresh();
    record(
        &store,
        json!({"ts": t0(), "caller": "build-box", "model": "opus", "account": "acct-a", "input": 100, "cacheRead": 300, "output": 100}),
    );
    record(
        &store,
        json!({"ts": t0(), "caller": "ci-runner", "model": "sonnet", "account": "acct-b", "input": 400, "cacheWrite": 100}),
    );
    record(&store, json!({"ts": t0(), "caller": "ci-runner", "model": "opus", "account": "acct-a", "status": 429}));

    let s = summary(&store, "5h", t0() + 1.0);
    assert_eq!(s["available"], true);
    assert_eq!(s["until"].as_f64(), Some(t0() + 1.0));
    same(
        &s["totals"],
        &json!({
            "requests": 3, "tokens": 1000, "input": 500, "cacheRead": 300, "cacheWrite": 100, "output": 100,
            "refusals": 1, "capped": 0,
        }),
    );
    // Equal tokens, so the tie falls to the busier caller.
    same(
        &pick(&s, "callers", &["caller", "tokens", "requests", "refusals", "share"]),
        &json!([["ci-runner", 500, 2, 1, 0.5], ["build-box", 500, 1, 0, 0.5]]),
    );
    same(&pick(&s, "models", &["model", "tokens", "requests"]), &json!([["opus", 500, 2], ["sonnet", 500, 1]]));
    same(&pick(&s, "accounts", &["account", "tokens", "requests"]), &json!([["acct-a", 500, 2], ["acct-b", 500, 1]]));
}

fn spend(store: &Store, caller: &str, model: &str, input: u32, output: u32) {
    record(store, json!({"ts": t0(), "caller": caller, "model": model, "input": input, "output": output}));
}

// js: usage.test.js:330
#[test]
fn spend_splits_by_caller_and_model_together() {
    let store = fresh();
    spend(&store, "laptop", "opus", 100, 10);
    spend(&store, "laptop", "opus", 50, 5);
    spend(&store, "laptop", "haiku", 20, 2);
    spend(&store, "build-box", "opus", 7, 1);
    let s = summary(&store, "5h", t0() + 1.0);
    same(
        &pick(&s, "callerModels", &["caller", "model", "requests", "tokens"]),
        &json!([["laptop", "opus", 2, 165], ["laptop", "haiku", 1, 22], ["build-box", "opus", 1, 8]]),
    );
}

// js: usage.test.js:345
#[test]
fn a_caller_model_pair_sums_to_its_caller_row() {
    let store = fresh();
    spend(&store, "laptop", "opus", 100, 10);
    spend(&store, "laptop", "haiku", 20, 2);
    let s = summary(&store, "5h", t0() + 1.0);
    let mine: f64 = s["callerModels"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["caller"] == "laptop")
        .map(|r| r["tokens"].as_f64().unwrap())
        .sum();
    assert_eq!(Some(mine), s["callers"][0]["tokens"].as_f64());
}

// js: usage.test.js:356
#[test]
fn an_unavailable_window_carries_no_caller_model_rows() {
    let store = fresh();
    request(&store, t0(), "laptop", "opus", "", 10);
    summary(&store, "5h", t0());
    spy(&store, |sql| sql.summary_raw = "SELECT explode");
    assert_eq!(summary(&store, "5h", t0() + MEMO_TTL_MS)["callerModels"], json!([]));
}

// js: usage.test.js:367
#[test]
fn the_served_plans_reach_the_rows_through_an_index() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    let first = open_at(&path, t0());
    seed(&first, 3000, t0() - 20.0 * DAY, t0());
    close_usage_store(&first);

    // A real boot opens a database which already holds rows: that is when the statistics get written.
    let store = open_at(&path, t0());
    assert!(count(&store, "SELECT count(*) FROM sqlite_stat1 WHERE tbl = 'usage'") > 0);
    let explain = |sql: &str, window: &str| {
        let bound = window_bounds(window, t0()).unwrap().bound;
        query(store.db.borrow().as_ref().unwrap(), &format!("EXPLAIN QUERY PLAN {sql}"), [bound])
            .iter()
            .map(|r| r["detail"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let raw_plan = explain(RAW_SQL, "5h");
    let hourly_plan = explain(HOURLY_SQL, "30d");
    // The sample's wording is `USING INDEX usage_group`; the newer SQLite calls the same plan a covering index.
    assert!(
        raw_plan.contains("SEARCH usage USING INDEX usage_group")
            || raw_plan.contains("SEARCH usage USING COVERING INDEX usage_group"),
        "{raw_plan}"
    );
    assert!(hourly_plan.contains("SEARCH usage_hourly USING PRIMARY KEY"), "{hourly_plan}");
    for plan in [raw_plan, hourly_plan] {
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    }
    close_usage_store(&store);
}

// js: usage.test.js:388
#[test]
fn an_unrecognised_window_is_refused() {
    let store = fresh();
    for window in ["1h", "", "__proto__", "toString", "constructor", "hasOwnProperty"] {
        assert!(usage_summary(&store, window, t0()).is_none(), "{window}");
    }
}

// js: usage.test.js:398
#[test]
fn a_window_is_memoised_for_ten_seconds() {
    let store = fresh();
    request(&store, t0(), "build-box", "opus", "acct-a", 10);
    let first = summary(&store, "5h", t0());
    request(&store, t0(), "build-box", "opus", "acct-a", 90);
    assert!(Rc::ptr_eq(&summary(&store, "5h", t0() + MEMO_TTL_MS - 1.0), &first));
    assert_eq!(total(&summary(&store, "5h", t0() + MEMO_TTL_MS - 1.0), "tokens"), 10.0);
    assert_eq!(total(&summary(&store, "7d", t0() + 1.0), "tokens"), 100.0);
    assert_eq!(total(&summary(&store, "5h", t0() + MEMO_TTL_MS), "tokens"), 100.0);
}

// js: usage.test.js:411
#[test]
fn a_failed_read_reports_the_window_as_unavailable() {
    let store = fresh();
    request(&store, t0(), "build-box", "opus", "acct-a", 10);
    summary(&store, "5h", t0());
    spy(&store, |sql| sql.summary_raw = "SELECT explode");
    let s = summary(&store, "5h", t0() + MEMO_TTL_MS);
    assert_eq!(s["available"], false);
    assert_eq!(s["callers"], json!([]));
    assert_eq!(total(&s, "tokens"), 0.0);
    assert_eq!(store.error_count("query"), 1);
    // The failure is memoised too.
    assert_eq!(summary(&store, "5h", t0() + MEMO_TTL_MS + 1.0)["available"], false);
    assert_eq!(store.error_count("query"), 1);
}

// ── retention ──

// js: usage.test.js:429
#[test]
fn a_prune_drops_rows_past_retention_and_nothing_else() {
    let store = fresh();
    for age in [401.0 * DAY, 399.0 * DAY, 91.0 * DAY, 89.0 * DAY, HOUR] {
        request(&store, t0() - age, "ci-runner", "opus", "acct-a", 1);
    }
    assert_eq!(prune(&store, t0()), Some(Pruned { usage: 3, usage_hourly: 1 }));
    rows_are(&store, "SELECT ts FROM usage ORDER BY ts", json!([{"ts": t0() - 89.0 * DAY}, {"ts": t0() - HOUR}]));
    let hours: Vec<Value> = [399.0 * DAY, 91.0 * DAY, 89.0 * DAY, HOUR]
        .iter()
        .map(|age| json!({"hour": ((t0() - age) / HOUR).floor()}))
        .collect();
    rows_are(&store, "SELECT hour FROM usage_hourly ORDER BY hour", Value::Array(hours));
    assert_eq!(RAW_RETENTION_MS, 90.0 * DAY);
    assert_eq!(ROLLUP_RETENTION_MS, 400.0 * DAY);
}

// js: usage.test.js:448
#[test]
fn the_tick_checkpoints_every_time_and_prunes_once_a_day() {
    let store = fresh();
    let old = || request(&store, t0() - 200.0 * DAY, "ci-runner", "opus", "acct-a", 1);
    old();
    tick(&store, t0());
    assert_eq!(count(&store, "SELECT count(*) FROM usage"), 0);
    assert_eq!(store.last_prune_at(), t0());
    old();
    tick(&store, t0() + PRUNE_INTERVAL_MS - 1.0);
    assert_eq!(count(&store, "SELECT count(*) FROM usage"), 1);
    tick(&store, t0() + PRUNE_INTERVAL_MS);
    assert_eq!(count(&store, "SELECT count(*) FROM usage"), 0);
}

// ── failure isolation ──

// js: usage.test.js:466
#[test]
fn a_database_that_cannot_be_opened_leaves_a_usable_store() {
    let dir = TempDir::new();
    let blocker = dir.write("blocker", "not a directory");
    let store = open_at(&blocker.join("usage.db"), t0());
    assert!(store.disabled());
    let reason = store.reason().unwrap();
    assert!(["EEXIST", "ENOTDIR"].contains(&reason.as_str()), "{reason}");
    assert!(!request(&store, t0(), "build-box", "opus", "acct-a", 1));
    let s = summary(&store, "30d", t0());
    assert_eq!(s["available"], false);
    assert_eq!(s["models"], json!([]));
    assert_eq!(prune(&store, t0()), None);
    let never = || -> Result<&str> { panic!("never runs") };
    assert_eq!(guard(&store, "anything", never, "fallback"), "fallback");
    tick(&store, t0());
    close_usage_store(&store);
    assert_eq!(usage_stats(&store)["enabled"], false);
}

// js: usage.test.js:486
#[test]
fn a_corrupt_database_is_renamed_aside_and_recreated() {
    let dir = TempDir::new();
    let garbage = vec![0x5a; 8192];
    let path = dir.write("usage.db", &garbage);
    dir.write("usage.db-wal", "stale wal");

    let store = open_at(&path, t0());
    assert!(!store.disabled(), "{:?}", usage_stats(&store));
    let aside = format!("{}.corrupt-{}", path.display(), js::to_string(t0()));
    assert_eq!(store.set_aside().as_deref(), Some(aside.as_str()));
    assert_eq!(std::fs::read(&aside).unwrap(), garbage);
    // Whatever became of the stale sidecar, the fresh database did not adopt it.
    assert_ne!(std::fs::read(dir.join("usage.db-wal")).ok().as_deref(), Some(&b"stale wal"[..]));
    assert_eq!(usage_stats(&store)["errors"], json!({}));
    assert!(request(&store, t0(), "build-box", "opus", "acct-a", 42));
    assert_eq!(total(&summary(&store, "5h", t0() + 1.0), "tokens"), 42.0);
    assert_eq!(version(&store), SCHEMA_VERSION);
    close_usage_store(&store);
}

// js: usage.test.js:505
#[test]
fn a_truncated_database_is_corruption_too() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    let store = open_at(&path, t0());
    seed(&store, 200, t0() - DAY, t0());
    close_usage_store(&store);
    let whole = std::fs::read(&path).unwrap();
    std::fs::write(&path, &whole[..6000]).unwrap();

    let reopened = open_at(&path, t0());
    assert!(!reopened.disabled(), "{:?}", usage_stats(&reopened));
    assert!(reopened.set_aside().is_some());
    assert_eq!(count(&reopened, "SELECT count(*) FROM usage"), 0);
    close_usage_store(&reopened);
}

// ── capped (usage-route-capped.test.js) ──

fn capped_t0() -> f64 {
    date::utc(2026, 11, 17, 12, 0, 0, 0)
}

fn nightly(store: &Store, ts: f64, extra: Value) {
    let mut entry = json!({"ts": ts, "caller": "nightly-agent", "model": "m", "account": "a"});
    for (name, value) in extra.as_object().unwrap() {
        entry[name.as_str()] = value.clone();
    }
    record(store, entry);
}

fn row_of(summary: &Value, list: &str, field: &str, name: &str) -> Value {
    summary[list].as_array().unwrap().iter().find(|r| r[field] == name).unwrap().clone()
}

fn measure(row: &Value, name: &str) -> f64 {
    row[name].as_f64().unwrap()
}

// js: usage-route-capped.test.js:38
#[test]
fn the_5h_window_sums_capped_from_raw_rows() {
    let now = capped_t0();
    let store = fresh_at(now);
    nightly(&store, now - HOUR, json!({"status": 403, "capped": true}));
    nightly(&store, now - HOUR + 1.0, json!({"status": 403, "capped": true}));
    nightly(&store, now - HOUR + 2.0, json!({"input": 5, "costMicro": 10}));
    let s = summary(&store, "5h", now);
    assert_eq!(s["source"], "raw");
    assert_eq!(total(&s, "capped"), 2.0);
    for (list, field, name) in
        [("callers", "caller", "nightly-agent"), ("callerModels", "caller", "nightly-agent"), ("models", "model", "m")]
    {
        assert_eq!(measure(&row_of(&s, list, field, name), "capped"), 2.0, "{list}");
    }
}

// js: usage-route-capped.test.js:53
#[test]
fn the_7d_window_sums_capped_from_the_rollup() {
    let now = capped_t0();
    let store = fresh_at(now);
    nightly(&store, now - 48.0 * HOUR, json!({"status": 403, "capped": true}));
    nightly(&store, now - 24.0 * HOUR, json!({"status": 403, "capped": true}));
    let s = summary(&store, "7d", now);
    assert_eq!(s["source"], "hourly");
    assert_eq!(total(&s, "capped"), 2.0);
    assert_eq!(measure(&row_of(&s, "callers", "caller", "nightly-agent"), "capped"), 2.0);
}

// js: usage-route-capped.test.js:65
#[test]
fn capped_is_distinct_from_refusals() {
    let now = capped_t0();
    let store = fresh_at(now);
    nightly(&store, now - HOUR, json!({"status": 429}));
    nightly(&store, now - HOUR + 1.0, json!({"status": 403, "capped": true}));
    nightly(&store, now - HOUR + 2.0, json!({"status": 403}));
    let row = row_of(&summary(&store, "5h", now), "callers", "caller", "nightly-agent");
    assert_eq!(["refusals", "capped", "requests"].map(|m| measure(&row, m)), [1.0, 1.0, 3.0]);
}

// js: usage-route-capped.test.js:81
#[test]
fn a_caller_with_no_capped_rows_reports_zero() {
    let now = capped_t0();
    let store = fresh_at(now);
    record(
        &store,
        json!({"ts": now - HOUR, "caller": "vasilii", "model": "m", "account": "a", "input": 5, "costMicro": 10}),
    );
    let s = summary(&store, "5h", now);
    assert_eq!(measure(&row_of(&s, "callers", "caller", "vasilii"), "capped"), 0.0);
    assert_eq!(total(&s, "capped"), 0.0);
}

// js: usage-route-capped.test.js:91
#[test]
fn an_unavailable_window_reports_capped_too() {
    let now = capped_t0();
    let store = fresh_at(now);
    store.disable();
    let s = summary(&store, "5h", now);
    assert_eq!(s["available"], false);
    assert_eq!(total(&s, "capped"), 0.0);
}

// ── migrations (usage-schema-v2.test.js) ──

/// The schema as version 1 shipped it, copied on purpose: a file in this shape is one somebody still has.
const SHIPPED_V1: &str = "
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

fn write_v1_file(path: &Path, version: i64, rows: u32) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(SHIPPED_V1).unwrap();
    db.execute_batch("INSERT INTO dim (kind, label) VALUES ('caller', 'ci-agent'), ('model', 'claude-opus-5'), ('account', 'acct-a')")
        .unwrap();
    for i in 0..rows {
        let ts = capped_t0() + f64::from(i);
        db.execute(
            "INSERT INTO usage (ts, caller_id, model_id, account_id, tokens, input, cache_read, cache_write, output, status)
              VALUES (?, 1, 2, 3, 30, 10, 0, 0, 20, 200)",
            [ts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO usage_hourly (caller_id, model_id, account_id, hour, req, tokens, input, cache_read, cache_write, output, refusals)
              VALUES (1, 2, 3, ?, 1, 30, 10, 0, 0, 20, 0)
              ON CONFLICT (caller_id, model_id, account_id, hour) DO UPDATE SET req = req + 1",
            [(ts / HOUR).floor()],
        )
        .unwrap();
    }
    exec(&db, &format!("PRAGMA user_version = {version}")).unwrap();
}

// js: usage-schema-v2.test.js:105
#[test]
fn a_v1_file_gains_the_columns_and_keeps_its_rows() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    write_v1_file(&path, 1, 3);
    let store = open_at(&path, capped_t0());
    assert!(!store.disabled());
    assert_eq!(version(&store), SCHEMA_VERSION);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM usage"), 3);
    rows_are(
        &store,
        "SELECT cost_micro, capped FROM usage ORDER BY ts LIMIT 1",
        json!([{"cost_micro": 0, "capped": 0}]),
    );
    rows_are(&store, "SELECT capped FROM usage_hourly LIMIT 1", json!([{"capped": 0}]));
    close_usage_store(&store);
}

// js: usage-schema-v2.test.js:117
#[test]
fn a_file_of_the_next_version_is_left_alone_and_reported() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    write_v1_file(&path, SCHEMA_VERSION + 1, 1);
    let store = open_at(&path, capped_t0());
    assert!(store.disabled());
    assert_eq!(store.reason().as_deref(), Some("schema-newer"));
    assert_eq!(store.set_aside(), None);
    assert_eq!(read_version(&path), SCHEMA_VERSION + 1);
    assert_eq!(scalar(&Connection::open(&path).unwrap(), "SELECT COUNT(*) FROM usage").unwrap(), 1);
}

// js: usage-schema-v2.test.js:132
#[test]
fn a_recorded_row_carries_its_cost() {
    let store = fresh_at(capped_t0());
    record(
        &store,
        json!({"ts": capped_t0(), "caller": "ci-agent", "model": "claude-opus-5", "account": "acct-a", "input": 10, "output": 20, "costMicro": 4321}),
    );
    rows_are(&store, "SELECT cost_micro, capped FROM usage LIMIT 1", json!([{"cost_micro": 4321, "capped": 0}]));
}

// js: usage-schema-v2.test.js:140
#[test]
fn capped_is_stored_only_when_passed() {
    let now = capped_t0();
    let store = fresh_at(now);
    record(&store, json!({"ts": now, "caller": "a", "model": "m", "account": "acct-a", "status": 403}));
    record(
        &store,
        json!({"ts": now + 1.0, "caller": "b", "model": "m", "account": "acct-a", "status": 403, "capped": true}),
    );
    rows_are(&store, "SELECT capped FROM usage ORDER BY ts", json!([{"capped": 0}, {"capped": 1}]));
    assert_eq!(count(&store, "SELECT SUM(capped) FROM usage_hourly"), 1);
}

// js: usage-schema-v2.test.js:151
#[test]
fn a_cost_that_is_not_a_positive_number_is_zero() {
    let now = capped_t0();
    let store = fresh_at(now);
    // NaN, Infinity and undefined are all `null` or a missing key here.
    let costs = [Some(Value::Null), Some(Value::Null), Some(json!(-5)), Some(Value::Null), None, Some(json!("12"))];
    for (i, cost) in costs.into_iter().enumerate() {
        let mut entry = json!({"ts": now + i as f64, "caller": "a", "model": "m", "account": "acct-a", "input": 1});
        if let Some(cost) = cost {
            entry["costMicro"] = cost;
        }
        record(&store, entry);
    }
    let stored: Vec<i64> = raw(&store, "SELECT cost_micro FROM usage ORDER BY ts")
        .iter()
        .map(|r| r["cost_micro"].as_i64().unwrap())
        .collect();
    assert_eq!(stored, [0, 0, 0, 0, 0, 12]);
}

// ── the same file as node:sqlite writes (tests/fixtures/make-usage-db.mjs) ──

fn node_description() -> Value {
    js::parse(include_str!("../../tests/fixtures/usage-node.json")).unwrap()
}

/// What the generator's `describe` reports, read from a store here.
fn describe(store: &Store, at: f64) -> Value {
    let typed = |table: &str| {
        let columns: Vec<String> = raw(store, &format!("SELECT name FROM pragma_table_info('{table}')"))
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect();
        let list: Vec<String> = columns.iter().map(|c| format!("{c}, typeof({c}) AS {c}_type")).collect();
        raw(store, &format!("SELECT {} FROM {table} ORDER BY {}, {}", list.join(", "), columns[0], columns[1]))
    };
    let stat_tables: Vec<Value> =
        raw(store, "SELECT DISTINCT tbl FROM sqlite_stat1 ORDER BY tbl").iter().map(|r| r["tbl"].clone()).collect();
    json!({
        "stats": usage_stats(store),
        "version": version(store),
        "journalMode": raw(store, "PRAGMA journal_mode")[0]["journal_mode"],
        "schema": raw(store, "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_stat%' ORDER BY name"),
        "statTables": stat_tables,
        "dim": typed("dim"),
        "usage": typed("usage"),
        "usageHourly": typed("usage_hourly"),
        "summaries": {"5h": *summary(store, "5h", at + 1000.0), "7d": *summary(store, "7d", at + 1000.0)},
    })
}

/// Compare with the sample's description, all but `skip`.
#[track_caller]
fn described_alike(store: &Store, node: &Value, skip: &str) {
    let here = describe(store, node["t0"].as_f64().unwrap());
    for (name, expected) in node["described"].as_object().unwrap().iter().filter(|(name, _)| *name != skip) {
        same(&here[name.as_str()], expected);
    }
}

fn open_like_node(path: &Path, at: f64) -> Rc<Store> {
    let now: NowFn = Rc::new(move || at);
    open_usage_store(StoreOptions { path: path.into(), now: Some(now), sessions: true, ..StoreOptions::default() })
}

#[test]
fn the_same_requests_make_the_same_database_as_the_samples() {
    let node = node_description();
    let dir = TempDir::new();
    let store = open_like_node(&dir.join("usage.db"), node["t0"].as_f64().unwrap());
    for entry in node["entries"].as_array().unwrap() {
        assert!(record_request(&store, entry));
    }
    described_alike(&store, &node, "");
    close_usage_store(&store);
}

#[test]
fn a_database_written_by_the_sample_is_read_and_continued() {
    let node = node_description();
    let at = node["t0"].as_f64().unwrap();
    let dir = TempDir::new();
    let path = dir.write("usage.db", include_bytes!("../../tests/fixtures/usage-node.db"));
    let store = open_like_node(&path, at);
    // Opening a file which holds rows writes the planner statistics, in either program.
    described_alike(&store, &node, "statTables");
    assert!(count(&store, "SELECT count(*) FROM sqlite_stat1 WHERE tbl = 'usage'") > 0);
    let rows = count(&store, "SELECT count(*) FROM usage");
    let dims = count(&store, "SELECT count(*) FROM dim");
    assert!(request(&store, at, "laptop", "claude-opus-4-5", "acct-a", 1));
    assert_eq!(count(&store, "SELECT count(*) FROM usage"), rows + 1);
    assert_eq!(count(&store, "SELECT count(*) FROM dim"), dims, "the labels are the same ones");
    close_usage_store(&store);
}

#[test]
fn a_v1_database_of_the_sample_migrates_to_the_samples_schema() {
    let node = node_description();
    let dir = TempDir::new();
    let path = dir.write("usage.db", include_bytes!("../../tests/fixtures/usage-node-v1.db"));
    let store = open_like_node(&path, node["t0"].as_f64().unwrap());
    let here = describe(&store, node["t0"].as_f64().unwrap());
    same(&here["schema"], &node["described"]["schema"]);
    same(&here["version"], &node["described"]["version"]);
    assert_eq!(count(&store, "SELECT count(*) FROM usage WHERE session_id IS NULL AND cost_micro = 0"), 1);
    close_usage_store(&store);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_timer_ticks_until_the_store_is_closed() {
    let _clock = crate::clock::follow_tokio(t0());
    let dir = TempDir::new();
    let store = open_usage_store(StoreOptions { path: dir.join("usage.db"), ..StoreOptions::default() });
    request(&store, t0() - 200.0 * DAY, "ci-runner", "opus", "acct-a", 1);
    start_ticks(&store, TICK_MS);
    crate::clock::sleep(TICK_MS + 1.0).await;
    assert_eq!(count(&store, "SELECT count(*) FROM usage"), 0);
    close_usage_store(&store);
    assert!(store.disabled());
}

// ── Session and request ids ──────────────────────────────────

const SESSION: &str = "3f6b2a4e-1c9d-4e8a-9b7f-0a1b2c3d4e5f";
const REQUEST: &str = "req_011CAbcDefGhiJklMnoPqr";
const IDS: &str = "SELECT session_id, request_id FROM usage ORDER BY ts";

fn with_sessions(path: &Path, sessions: bool) -> Rc<Store> {
    let now = capped_t0();
    let now: crate::usage::db::NowFn = Rc::new(move || now);
    open_usage_store(StoreOptions { path: path.into(), now: Some(now), sessions, ..StoreOptions::default() })
}

/// A file as version 2 left it: the tables of version 1 and the columns of the weekly limits.
fn write_v2_file(path: &Path, rows: u32) {
    write_v1_file(path, 1, rows);
    let db = Connection::open(path).unwrap();
    for sql in [
        "ALTER TABLE usage ADD COLUMN cost_micro INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE usage ADD COLUMN capped INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE usage_hourly ADD COLUMN capped INTEGER NOT NULL DEFAULT 0",
        "PRAGMA user_version = 2",
    ] {
        exec(&db, sql).unwrap();
    }
}

fn ids(session: Value, request: Value) -> Value {
    json!({"session_id": session, "request_id": request})
}

// js: usage-sessions.test.js:119
// js: usage-sessions.test.js:137
#[test]
fn a_v2_file_gains_the_id_columns_and_the_rollup_does_not() {
    let dir = TempDir::new();
    let path = dir.join("usage.db");
    write_v2_file(&path, 2);
    let store = with_sessions(&path, true);
    assert!(!store.disabled());
    assert_eq!(version(&store), SCHEMA_VERSION);
    let none = || ids(Value::Null, Value::Null);
    rows_are(&store, IDS, json!([none(), none()]));
    record(
        &store,
        json!({"ts": capped_t0() + 10.0, "caller": "ci-agent", "model": "claude-opus-5", "account": "acct-a",
            "sessionId": SESSION, "requestId": REQUEST}),
    );
    rows_are(&store, IDS, json!([none(), none(), ids(json!(SESSION), json!(REQUEST))]));
    let columns = raw(&store, "PRAGMA table_info(usage_hourly)");
    assert!(columns.iter().all(|c| c["name"] != "request_id" && c["name"] != "session_id"));
    close_usage_store(&store);
}

// js: usage-sessions.test.js:143
// js: usage-sessions.test.js:152
#[test]
fn only_well_formed_ids_are_stored_and_only_when_asked_for() {
    let cases = [
        (json!(SESSION), json!(REQUEST)),
        (Value::Null, Value::Null),
        (json!(""), json!("")),
        (json!("has space"), json!("req\n1")),
        (json!("x".repeat(129)), json!(42)),
    ];
    for sessions in [false, true] {
        let dir = TempDir::new();
        let store = with_sessions(&dir.join("usage.db"), sessions);
        for (i, (session, request)) in cases.iter().enumerate() {
            let ts = capped_t0() + i as f64;
            record(
                &store,
                json!({"ts": ts, "caller": "a", "model": "m", "account": "acct-a", "sessionId": session, "requestId": request}),
            );
        }
        let mut expected = vec![ids(Value::Null, Value::Null); cases.len()];
        if sessions {
            expected[0] = ids(json!(SESSION), json!(REQUEST));
        }
        rows_are(&store, IDS, json!(expected));
        close_usage_store(&store);
    }
}

// js: usage-sessions.test.js:173
#[test]
fn two_sessions_of_one_hour_fold_into_one_rollup_row() {
    let dir = TempDir::new();
    let store = with_sessions(&dir.join("usage.db"), true);
    for (i, session) in ["session-one", "session-two"].iter().enumerate() {
        let ts = capped_t0() + i as f64;
        record(
            &store,
            json!({"ts": ts, "caller": "a", "model": "m", "account": "acct-a", "input": i + 1, "sessionId": session}),
        );
    }
    rows_are(&store, "SELECT req, input FROM usage_hourly", json!([{"req": 2, "input": 3}]));
    close_usage_store(&store);
}
