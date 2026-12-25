//! The aggregates `/teamclaude/usage` serves (`src/usage/query.js`).

use std::rc::Rc;

use indexmap::IndexMap;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value, json};

use crate::error::Result;
use crate::js;
use crate::usage::db::{Store, guard, sql_error};
use crate::usage::record::DimKind;

pub const MEMO_TTL_MS: f64 = 10_000.0;
const HOUR_MS: f64 = 3_600_000.0;

/// 5h comes from raw rows, since an hourly bucket cannot answer a five-hour boundary; the longer windows from the
/// rollup, which keeps a 30-day aggregate off the loop's back.
struct Window {
    name: &'static str,
    hours: f64,
    raw: bool,
}

const WINDOWS: [Window; 4] = [
    Window { name: "5h", hours: 5.0, raw: true },
    Window { name: "24h", hours: 24.0, raw: false },
    Window { name: "7d", hours: 168.0, raw: false },
    Window { name: "30d", hours: 720.0, raw: false },
];

pub const WINDOW_KEYS: [&str; 4] = ["5h", "24h", "7d", "30d"];

pub const RAW_SQL: &str = "SELECT caller_id, model_id, account_id,
    COUNT(*) AS requests,
    SUM(tokens) AS tokens,
    SUM(input) AS input,
    SUM(cache_read) AS cache_read,
    SUM(cache_write) AS cache_write,
    SUM(output) AS output,
    SUM(status = 429) AS refusals,
    SUM(capped) AS capped
  FROM usage WHERE ts >= ?
  GROUP BY caller_id, model_id, account_id";

pub const HOURLY_SQL: &str = "SELECT caller_id, model_id, account_id,
    SUM(req) AS requests,
    SUM(tokens) AS tokens,
    SUM(input) AS input,
    SUM(cache_read) AS cache_read,
    SUM(cache_write) AS cache_write,
    SUM(output) AS output,
    SUM(refusals) AS refusals,
    SUM(capped) AS capped
  FROM usage_hourly WHERE hour >= ?
  GROUP BY caller_id, model_id, account_id";

// `refusals` is the pool failing to serve (429); `capped` is a key refused for being over its own weekly figure.
const MEASURES: [&str; 8] = ["requests", "tokens", "input", "cacheRead", "cacheWrite", "output", "refusals", "capped"];

type Measures = [f64; 8];

fn find(window: &str) -> Option<&'static Window> {
    WINDOWS.iter().find(|w| w.name == window)
}

/// The span a window covers, and the bound its query takes. A rollup window is snapped to whole hours, so the
/// number served is exactly the sum of the buckets read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowBounds {
    pub since: f64,
    pub bound: f64,
}

pub fn window_bounds(window: &str, at: f64) -> Option<WindowBounds> {
    find(window).map(|spec| bounds(spec, at))
}

fn bounds(spec: &Window, at: f64) -> WindowBounds {
    if spec.raw {
        let since = at - spec.hours * HOUR_MS;
        return WindowBounds { since, bound: since };
    }
    let bound = (at / HOUR_MS).floor() - spec.hours + 1.0;
    WindowBounds { since: bound * HOUR_MS, bound }
}

fn measures_into(row: &mut Map<String, Value>, measures: &Measures) {
    for (name, value) in MEASURES.iter().zip(measures) {
        row.insert((*name).into(), js::value::number(*value));
    }
}

fn add(entry: &mut Measures, row: &Measures) {
    for (total, value) in entry.iter_mut().zip(row) {
        *total += value;
    }
}

const REQUESTS: usize = 0;
const TOKENS: usize = 1;

/// Most tokens first, then most requests.
fn by_tokens(a: &Measures, b: &Measures) -> std::cmp::Ordering {
    b[TOKENS].total_cmp(&a[TOKENS]).then(b[REQUESTS].total_cmp(&a[REQUESTS]))
}

/// The rows of one dimension, by tokens.
fn sorted(map: IndexMap<String, Measures>, field: &str) -> Vec<Value> {
    let mut entries: Vec<_> = map.into_iter().collect();
    entries.sort_by(|a, b| by_tokens(&a.1, &b.1));
    entries
        .into_iter()
        .map(|(name, measures)| {
            let mut row = Map::new();
            row.insert(field.into(), json!(name));
            measures_into(&mut row, &measures);
            Value::Object(row)
        })
        .collect()
}

/// The dimension ids and measures of every group.
fn read_rows(store: &Store, spec: &Window, bound: f64) -> Result<Vec<([i64; 3], Measures)>> {
    let sql = store.sql.get();
    let sql = if spec.raw { sql.summary_raw } else { sql.summary_hourly };
    store.with_db(|db| {
        let mut statement = db.prepare_cached(sql).map_err(sql_error)?;
        let mut rows = statement.query([bound]).map_err(sql_error)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            let mut ids = [0; 3];
            for (i, id) in ids.iter_mut().enumerate() {
                *id = row.get(i).map_err(sql_error)?;
            }
            let mut measures = [0.0; 8];
            for (i, measure) in measures.iter_mut().enumerate() {
                *measure = match row.get_ref(i + 3).map_err(sql_error)? {
                    ValueRef::Integer(n) => n as f64,
                    ValueRef::Real(x) => x,
                    _ => 0.0,
                };
            }
            out.push((ids, measures));
        }
        Ok(out)
    })
}

fn label_of(store: &Store, kind: DimKind, id: i64) -> String {
    let dims = store.dims.borrow();
    dims.get(&kind).and_then(|d| d.by_id.get(&id)).cloned().unwrap_or_else(|| format!("#{id}"))
}

fn summary(spec: &Window, available: bool, at: f64, totals: &Measures, lists: [Vec<Value>; 4]) -> Value {
    let [callers, caller_models, models, accounts] = lists;
    let mut total_row = Map::new();
    measures_into(&mut total_row, totals);
    json!({
        "window": spec.name,
        "available": available,
        "source": if spec.raw { "raw" } else { "hourly" },
        "since": js::value::number(bounds(spec, at).since),
        "until": js::value::number(at),
        "totals": total_row,
        "callers": callers,
        "callerModels": caller_models,
        "models": models,
        "accounts": accounts,
    })
}

fn compute(store: &Store, spec: &Window, at: f64) -> Result<Value> {
    let rows = read_rows(store, spec, bounds(spec, at).bound)?;
    let mut callers: IndexMap<String, Measures> = IndexMap::new();
    let mut models: IndexMap<String, Measures> = IndexMap::new();
    let mut accounts: IndexMap<String, Measures> = IndexMap::new();
    let mut caller_models: IndexMap<(String, String), Measures> = IndexMap::new();
    let mut totals = [0.0; 8];
    for ([caller_id, model_id, account_id], row) in rows {
        let caller = label_of(store, DimKind::Caller, caller_id);
        let model = label_of(store, DimKind::Model, model_id);
        add(callers.entry(caller.clone()).or_default(), &row);
        add(models.entry(model.clone()).or_default(), &row);
        add(accounts.entry(label_of(store, DimKind::Account, account_id)).or_default(), &row);
        add(caller_models.entry((caller, model)).or_default(), &row);
        add(&mut totals, &row);
    }
    let mut caller_list: Vec<_> = callers.into_iter().collect();
    caller_list.sort_by(|a, b| by_tokens(&a.1, &b.1));
    let rank: IndexMap<String, usize> =
        caller_list.iter().enumerate().map(|(i, (name, _))| (name.clone(), i)).collect();
    let callers = caller_list
        .into_iter()
        .map(|(name, measures)| {
            let mut row = Map::new();
            row.insert("caller".into(), json!(name));
            measures_into(&mut row, &measures);
            let share = if totals[TOKENS] != 0.0 { measures[TOKENS] / totals[TOKENS] } else { 0.0 };
            row.insert("share".into(), js::value::number(share));
            Value::Object(row)
        })
        .collect();
    let mut pairs: Vec<_> = caller_models.into_iter().collect();
    pairs.sort_by(|a, b| {
        let of = |pair: &(String, String)| rank.get(&pair.0).copied().unwrap_or(0);
        of(&a.0).cmp(&of(&b.0)).then_with(|| by_tokens(&a.1, &b.1))
    });
    let pairs = pairs
        .into_iter()
        .map(|((caller, model), measures)| {
            let mut row = Map::new();
            row.insert("caller".into(), json!(caller));
            row.insert("model".into(), json!(model));
            measures_into(&mut row, &measures);
            Value::Object(row)
        })
        .collect();
    let lists = [callers, pairs, sorted(models, "model"), sorted(accounts, "account")];
    Ok(summary(spec, true, at, &totals, lists))
}

/// Aggregate one window per caller, model and account; `None` for an unknown window, so the route answers 400.
///
/// The memo bounds what viewers on a refresh loop can cost the loop that forwards streams; a failed read is
/// memoised too.
pub fn usage_summary(store: &Store, window: &str, at: f64) -> Option<Rc<Value>> {
    let spec = find(window)?;
    if let Some((computed, value)) = store.memo.borrow().get(spec.name)
        && at >= *computed
        && at - computed < MEMO_TTL_MS
    {
        return Some(value.clone());
    }
    let value = guard(store, "query", || compute(store, spec, at).map(Some), None)
        // Absent data, not an idle pool.
        .unwrap_or_else(|| summary(spec, false, at, &[0.0; 8], Default::default()));
    let value = Rc::new(value);
    store.memo.borrow_mut().insert(spec.name, (at, value.clone()));
    Some(value)
}
