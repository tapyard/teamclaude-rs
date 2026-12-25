//! The rules behind the runtime-tunable settings, as changes to a config object (`src/config-ops.js`). The CLI and
//! the MCP tools share them. Nothing here reads or writes the file: the caller decides how the object is loaded and
//! persisted.

use serde_json::{Map, Value, json};

use crate::account_manager::{DEFAULT_SWITCH_THRESHOLD, DistributionMode, account_priority, distribution_mode};
use crate::adaptive_distribution::{SCORING_MODES, validate_adaptive_config};
use crate::clock::now_ms;
use crate::console_error;
use crate::ends_at::parse_ends_at;
use crate::error::{Error, Result};
use crate::identity::match_accounts;
use crate::js::{self, date};
use crate::model::{THRESHOLD_BUCKET_KEYS, WEEKLY_BUCKET_KEYS};
use crate::warmup_schedule::{create_rolling_warmup_schedule, resolve_warmup_schedule};

/// The `name` of a refused change. The message is written for whoever asked for the change.
pub const CONFIG_OP_ERROR: &str = "ConfigOpError";

fn refused(message: impl Into<String>) -> Error {
    Error::new(message).with_name(CONFIG_OP_ERROR)
}

/// A JS timer takes a 32-bit delay, so anything much past this overflows to 1 ms and turns the probe into a storm.
pub const MAX_PROBE_SECONDS: f64 = 7.0 * 24.0 * 3600.0;

pub const ROUTE_COLORS: [&str; 6] = ["red", "green", "yellow", "blue", "magenta", "cyan"];

/// The buckets a threshold can be keyed by. An unknown key would be stored and never consulted, so it is refused.
pub const QUOTA_BUCKETS: [&str; 6] = THRESHOLD_BUCKET_KEYS;

/// What one distribution mode writes to the config, and what to say once it is set.
pub struct DistributeMode {
    pub name: &'static str,
    pub mode: DistributionMode,
    pub said: &'static str,
}

impl DistributeMode {
    /// The value stored in `distributeSessions`.
    pub fn value(&self) -> Value {
        match self.mode {
            DistributionMode::Off => false.into(),
            DistributionMode::Even => true.into(),
            _ => self.name.into(),
        }
    }
}

pub const DISTRIBUTE_MODES: [DistributeMode; 4] = [
    DistributeMode {
        name: "off",
        mode: DistributionMode::Off,
        said: "Session distribution off — sessions already running keep their accounts and drain; new ones rotate by quota.",
    },
    DistributeMode {
        name: "even",
        mode: DistributionMode::Even,
        said: "Session distribution on — new sessions spread across equal-priority accounts, each pinned to its own for cache reuse.",
    },
    DistributeMode {
        name: "adaptive",
        mode: DistributionMode::Adaptive,
        said: "Session distribution adaptive — new sessions concentrate on the account with the least remaining weekly credit, tapering off as it nears the switch threshold and backing off when it is busy.",
    },
    DistributeMode {
        name: "load",
        mode: DistributionMode::Load,
        said: "Session distribution by load — new sessions go to the account that served the fewest requests in the last ten minutes, each pinned to its own for cache reuse.",
    },
];

const BAD_PERCENT: &str = "A threshold is a percentage from 1 to 100.";

/// The config as an object to change.
fn fields(config: &mut Value) -> Result<&mut Map<String, Value>> {
    config.as_object_mut().ok_or_else(|| refused("The config is not an object."))
}

/// `String(value)` in a message, an absent value included.
fn shown(value: Option<&Value>) -> String {
    value.map_or_else(|| "undefined".into(), js::string_of)
}

/// A whole number of seconds, zero included.
fn whole_seconds(seconds: &Value, what: &str) -> Result<f64> {
    seconds
        .as_f64()
        .filter(|n| js::is_integer(*n) && *n >= 0.0)
        .ok_or_else(|| refused(format!("{what} is a whole number of seconds, or 0 for off.")))
}

/// 0 switches the probe off.
pub fn set_probe_seconds(config: &mut Value, seconds: &Value) -> Result<()> {
    let value = whole_seconds(seconds, "The probe interval")?;
    if value > 0.0 && value < 30.0 {
        return Err(refused("Minimum probe interval is 30s (to avoid hammering the usage endpoint)."));
    }
    if value > MAX_PROBE_SECONDS {
        let max = js::to_string(MAX_PROBE_SECONDS);
        return Err(refused(format!("Maximum probe interval is {max}s (7 days).")));
    }
    fields(config)?.insert("quotaProbeSeconds".into(), js::value::number(value));
    Ok(())
}

/// Interval keep-warm, 0 for off. It and a schedule are alternatives, so setting one drops the other.
pub fn set_warmup_seconds(config: &mut Value, seconds: &Value) -> Result<()> {
    let value = whole_seconds(seconds, "The keep-warm interval")?;
    if value > 0.0 && value < 60.0 {
        return Err(refused("Minimum keep-warm interval is 60s."));
    }
    let config = fields(config)?;
    config.insert("warmupSeconds".into(), js::value::number(value));
    config.shift_remove("warmupSchedule");
    Ok(())
}

/// `mode` is `reset` (a daily target) or `rolling` (a five-hour cadence); `schedule` has `resetTime` and `timezone`.
pub fn set_warmup_schedule(config: &mut Value, mode: &str, schedule: &Value) -> Result<()> {
    if mode != "reset" && mode != "rolling" {
        return Err(refused("A warm-up schedule is reset or rolling."));
    }
    let mut target = Map::new();
    for key in ["resetTime", "timezone"] {
        if let Some(value) = schedule.get(key) {
            target.insert(key.into(), value.clone());
        }
    }
    let target = Value::Object(target);
    let stored = if mode == "rolling" {
        create_rolling_warmup_schedule(&target, now_ms())
    } else {
        resolve_warmup_schedule(&target, now_ms())
            .map(|resolved| json!({"resetTime": resolved["resetTime"], "timezone": resolved["timezone"]}))
    };
    let stored = stored.map_err(|err| refused(err.message.clone()))?;
    let config = fields(config)?;
    config.insert("warmupSchedule".into(), stored);
    config.insert("warmupSeconds".into(), 0.into());
    Ok(())
}

/// The stored form of a percentage: a 0 to 1 ratio quantised to tenths of a percent. `None` when the input is not a
/// percentage this setting accepts.
pub fn threshold_ratio(percent: &Value) -> Option<f64> {
    // Checked before the coercion, which makes 1 of `true` and 95 of `[95]`: a 1% threshold takes an account out of
    // rotation almost at once, and not every caller is a person typing digits.
    if !percent.is_number() && !percent.is_string() {
        return None;
    }
    let pct = js::number_of(percent);
    (pct.is_finite() && (1.0..=100.0).contains(&pct)).then(|| js::round(pct * 10.0) / 1000.0)
}

/// The threshold table as `{ default, ...buckets }`, whatever shape it is stored in.
pub fn threshold_table(value: &Value) -> Map<String, Value> {
    let mut table = Map::new();
    table.insert("default".into(), js::value::number(DEFAULT_SWITCH_THRESHOLD));
    match value {
        // Only a hand edit produces an array. Spread, it became a bucket named "0" that nothing asks about.
        Value::Array(_) => console_error!(
            "[TeamClaude] switchThreshold is an array in the config — expected a number or an object keyed by bucket; using the default"
        ),
        Value::Object(buckets) => {
            for (bucket, threshold) in buckets {
                table.insert(bucket.clone(), threshold.clone());
            }
        }
        Value::Number(_) => {
            table.insert("default".into(), value.clone());
        }
        _ => {}
    }
    table
}

fn current_thresholds(config: &Value) -> Map<String, Value> {
    threshold_table(&config["switchThreshold"])
}

/// One number for every bucket, replacing a per-bucket table. Returns the buckets it dropped.
pub fn set_threshold(config: &mut Value, percent: &Value) -> Result<Vec<String>> {
    let ratio = threshold_ratio(percent).ok_or_else(|| refused(BAD_PERCENT))?;
    let dropped = current_thresholds(config).keys().filter(|b| *b != "default").cloned().collect();
    fields(config)?.insert("switchThreshold".into(), js::value::number(ratio));
    Ok(dropped)
}

/// Per-bucket thresholds. A null percentage drops that bucket's override.
pub fn set_bucket_thresholds(config: &mut Value, pairs: &[(String, Value)]) -> Result<()> {
    let mut table = current_thresholds(config);
    for (bucket, percent) in pairs {
        if bucket != "default" && !QUOTA_BUCKETS.contains(&bucket.as_str()) {
            return Err(refused(format!(
                "Unknown quota bucket \"{bucket}\" — expected one of: default, {}",
                QUOTA_BUCKETS.join(", ")
            )));
        }
        if percent.is_null() {
            if bucket == "default" {
                return Err(refused(
                    "The default threshold is the fallback — set it to a number instead of dropping it.",
                ));
            }
            table.shift_remove(bucket);
            continue;
        }
        let ratio = threshold_ratio(percent).ok_or_else(|| refused(BAD_PERCENT))?;
        table.insert(bucket.clone(), js::value::number(ratio));
    }
    // Back to the plain form once the last override is gone.
    let stored = if table.keys().any(|b| b != "default") {
        Value::Object(table)
    } else {
        table.remove("default").unwrap_or_default()
    };
    fields(config)?.insert("switchThreshold".into(), stored);
    Ok(())
}

/// `mode` is a name of `DISTRIBUTE_MODES`. Returns whether the stored value changed.
pub fn set_distribution(config: &mut Value, mode: &str) -> Result<bool> {
    let wanted = DISTRIBUTE_MODES
        .iter()
        .find(|m| m.name == mode)
        .ok_or_else(|| refused("Session distribution is off, even, adaptive or load."))?;
    // Compared as modes, not stored values: a hand-written `"on"` already means even.
    let changed = distribution_mode(&config["distributeSessions"]) != wanted.mode;
    if changed {
        fields(config)?.insert("distributeSessions".into(), wanted.value());
    }
    Ok(changed)
}

/// `adaptiveDistribution.scoring`, `burndown` or `pressure`; the rest of the block is kept. The block in the config is
/// checked as the server checks it, so a change here cannot leave one the server would refuse. Returns whether the
/// stored value changed.
pub fn set_adaptive_scoring(config: &mut Value, scoring: &Value) -> Result<bool> {
    let Some(scoring) = scoring.as_str().filter(|s| SCORING_MODES.contains(s)) else {
        return Err(refused(format!("Adaptive scoring is {}.", SCORING_MODES.join(" or "))));
    };
    let current = match &config["adaptiveDistribution"] {
        Value::Null => json!({}),
        block => block.clone(),
    };
    validate_adaptive_config(&current).map_err(|err| {
        refused(format!("The adaptiveDistribution block in the config is not valid; fix it first: {}", err.message))
    })?;
    // Compared as resolved modes: an absent key already means burndown.
    let held = match &current["scoring"] {
        Value::Null => "burndown",
        value => value.as_str().unwrap_or(""),
    };
    if held == scoring {
        return Ok(false);
    }
    let mut next = current.as_object().cloned().unwrap_or_default();
    next.insert("scoring".into(), scoring.into());
    fields(config)?.insert("adaptiveDistribution".into(), Value::Object(next));
    Ok(true)
}

/// Expiry-pressure routing (`expiryRouting`): `change` has any of `enabled`, `tolerance`, `reclaimHours`, `preempt`.
/// Only the fields given are written. Returns whether the stored value changed.
pub fn set_expiry_routing(config: &mut Value, change: &Value) -> Result<bool> {
    let current = config.get("expiryRouting");
    let mut next = current.and_then(Value::as_object).cloned().unwrap_or_default();
    let flag = |key: &str, message: &str| match change.get(key) {
        None => Ok(None),
        Some(value) => value.as_bool().map(Some).ok_or_else(|| refused(message)),
    };
    // A number, or a string that spells one.
    let number = |key: &str, least: f64, message: &str| {
        let Some(value) = change.get(key) else { return Ok(None) };
        let read = match value {
            Value::String(s) if !js::trim(s).is_empty() => Some(js::parse_number(s)),
            other => other.as_f64(),
        };
        read.filter(|n| n.is_finite() && *n >= least).map(Some).ok_or_else(|| refused(message))
    };
    if let Some(enabled) = flag("enabled", "Expiry routing is on or off.")? {
        next.insert("enabled".into(), enabled.into());
    }
    let ratio = "The expiry tolerance is a ratio of at least 1 (1 is strict highest-pressure-first).";
    if let Some(tolerance) = number("tolerance", 1.0, ratio)? {
        next.insert("tolerance".into(), js::value::number(tolerance));
    }
    if let Some(hours) = number("reclaimHours", 0.0, "The reclaim window is a number of hours, or 0 for off.")? {
        next.insert("reclaimHours".into(), js::value::number(hours));
    }
    if let Some(preempt) = flag("preempt", "Preemption is on or off.")? {
        next.insert("preempt".into(), preempt.into());
    }
    let next = Value::Object(next);
    let held = current.filter(|v| !v.is_null()).map_or_else(|| "{}".into(), js::stringify);
    let changed = js::stringify(&next) != held;
    if changed {
        fields(config)?.insert("expiryRouting".into(), next);
    }
    Ok(changed)
}

/// These values are drawn on a terminal as they are stored, so one that carries an escape sequence would let whoever
/// set it repaint the operator's screen. C0 and C1 both.
fn refuse_control_characters(value: &str, field: &str) -> Result<()> {
    let control = |c: char| c <= '\x1f' || ('\x7f'..='\u{9f}').contains(&c);
    if value.chars().any(control) {
        return Err(refused(format!("{field} must not contain control characters.")));
    }
    Ok(())
}

/// `None` when the value is not a list of non-empty strings.
fn string_list(list: &Value, field: &str) -> Result<Option<Vec<String>>> {
    let Some(list) = list.as_array() else { return Ok(None) };
    let mut out = Vec::new();
    for item in list {
        let Some(item) = item.as_str().filter(|s| !js::trim(s).is_empty()) else { return Ok(None) };
        // Before the trim: a stored value is never one the check did not see.
        refuse_control_characters(item, field)?;
        out.push(js::trim(item).to_string());
    }
    Ok(Some(out))
}

fn list<'a>(config: &'a Value, key: &str) -> &'a [Value] {
    config[key].as_array().map_or(&[], Vec::as_slice)
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpsertedRoute {
    /// As stored.
    pub route: Value,
    pub updated: bool,
    /// Account names that match no configured account, which is allowed but worth telling the caller about.
    pub unknown_accounts: Vec<String>,
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Add a route, or replace the one holding its name. `spec` has `name`, `match`, `accounts`, `bucket`, `color`.
pub fn upsert_route(config: &mut Value, spec: &Value) -> Result<UpsertedRoute> {
    if let Some(name) = spec["name"].as_str() {
        refuse_control_characters(name, "A route name")?;
    }
    let name = spec["name"].as_str().map_or("", js::trim);
    let globs = string_list(&spec["match"], "A route match glob")?;
    let Some(globs) = globs.filter(|g| !g.is_empty() && !name.is_empty()) else {
        return Err(refused("A route needs a name and at least one match glob."));
    };
    let accounts = if spec["accounts"].is_null() {
        Vec::new()
    } else {
        string_list(&spec["accounts"], "A route account")?
            .ok_or_else(|| refused("Route accounts are a list of account names or indexes."))?
    };
    let color = spec["color"].as_str().filter(|c| !c.is_empty()).map(str::to_lowercase);
    if let Some(color) = &color
        && !ROUTE_COLORS.contains(&color.as_str())
    {
        return Err(refused(format!(
            "Unknown color \"{}\" — expected one of: {}",
            shown(spec.get("color")),
            ROUTE_COLORS.join(", ")
        )));
    }

    let mut route = Map::new();
    route.insert("name".into(), name.into());
    route.insert("match".into(), json!(globs));
    if !accounts.is_empty() {
        route.insert("accounts".into(), json!(accounts));
    }
    if let Some(bucket) = spec["bucket"].as_str().filter(|b| !b.is_empty()) {
        refuse_control_characters(bucket, "A route bucket")?;
        // Stored verbatim, this becomes the route's weekly gating key: a typo names a bucket no account carries, and
        // the route would silently never be gated.
        if !WEEKLY_BUCKET_KEYS.contains(&bucket) {
            return Err(refused(format!(
                "Unknown route bucket \"{bucket}\" — expected one of: {}",
                WEEKLY_BUCKET_KEYS.join(", ")
            )));
        }
        route.insert("bucket".into(), bucket.into());
    }
    if let Some(color) = color {
        route.insert("color".into(), color.into());
    }

    let known = |a: &str| list(config, "accounts").iter().any(|entry| entry["name"].as_str() == Some(a));
    let unknown_accounts = accounts.iter().filter(|a| !known(a) && !all_digits(a)).cloned().collect();

    let route = Value::Object(route);
    let routes = fields(config)?.entry("routes").or_insert(Value::Null);
    if !routes.is_array() {
        *routes = json!([]);
    }
    let mut updated = false;
    if let Value::Array(routes) = routes {
        match routes.iter_mut().find(|r| r["name"].as_str() == Some(name)) {
            Some(held) => {
                *held = route.clone();
                updated = true;
            }
            None => routes.push(route.clone()),
        }
    }
    Ok(UpsertedRoute { route, updated, unknown_accounts })
}

pub fn remove_route(config: &mut Value, name: &str) -> Result<()> {
    let routes = list(config, "routes");
    let kept: Vec<Value> = routes.iter().filter(|r| r["name"].as_str() != Some(name)).cloned().collect();
    if kept.len() == routes.len() {
        return Err(refused(format!("Route \"{name}\" not found")));
    }
    fields(config)?.insert("routes".into(), Value::Array(kept));
    Ok(())
}

/// Replace the model blocklist.
pub fn set_blocked_models(config: &mut Value, patterns: &Value) -> Result<()> {
    if !patterns.is_array() {
        return Err(refused("Blocked models are a list of model patterns."));
    }
    let given = string_list(patterns, "A blocked-model pattern")?
        .ok_or_else(|| refused("Each blocked-model pattern is a non-empty string."))?;
    let mut unique: Vec<String> = Vec::new();
    for pattern in given {
        if !unique.contains(&pattern) {
            unique.push(pattern);
        }
    }
    fields(config)?.insert("blockedModels".into(), json!(unique));
    Ok(())
}

pub fn set_default_client_mode(config: &mut Value, mode: &str) -> Result<()> {
    if mode != "mitm" && mode != "base-url" {
        return Err(refused("The default client mode is mitm or base-url."));
    }
    fields(config)?.insert("defaultClientMode".into(), mode.into());
    Ok(())
}

// ── Account controls ─────────────────────────────────────────

/// The place in `accounts` of the one account `query` names. Ambiguity is an error rather than a pick: an email shared
/// by two organizations names a different account in each.
fn account_position(accounts: &[Value], query: &str, org_filter: Option<&str>) -> Result<usize> {
    if js::trim(query).is_empty() {
        return Err(refused("name an account"));
    }
    let matches = match_accounts(accounts, query, org_filter);
    let found = match matches.as_slice() {
        [only] => accounts.iter().position(|a| std::ptr::eq(a, *only)),
        [] => None,
        several => {
            let org = |a: &&Value| {
                let named = [&a["orgName"], &a["orgUuid"]].into_iter().find(|v| js::truthy(v));
                named.map_or_else(|| "(no org)".into(), js::string_of)
            };
            let orgs: Vec<String> = several.iter().map(org).collect();
            return Err(refused(format!(
                "\"{query}\" matches {} accounts ({}) — name the org too",
                several.len(),
                orgs.join(", ")
            )));
        }
    };
    found.ok_or_else(|| refused(format!("no account matches \"{query}\"")))
}

/// The one account `query` (a name or the email portion of one) names; `org_filter` is an organization's name or UUID.
pub fn resolve_configured_account<'a>(config: &'a Value, query: &str, org_filter: Option<&str>) -> Result<&'a Value> {
    let accounts = list(config, "accounts");
    let at = account_position(accounts, query, org_filter)?;
    accounts.get(at).ok_or_else(|| refused(format!("no account matches \"{query}\"")))
}

/// The entry `query` names, to change.
fn account_mut<'a>(config: &'a mut Value, query: &str, org_filter: Option<&str>) -> Result<&'a mut Map<String, Value>> {
    let at = account_position(list(config, "accounts"), query, org_filter)?;
    let entry = config.get_mut("accounts").and_then(|a| a.get_mut(at)).and_then(Value::as_object_mut);
    entry.ok_or_else(|| refused(format!("no account matches \"{query}\"")))
}

fn name_of(account: &Map<String, Value>) -> String {
    account.get("name").and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Where `set_account_priority` puts an account.
#[derive(Clone, Copy, Debug)]
pub enum Priority<'a> {
    /// One below the lowest.
    First,
    /// One above the highest.
    Last,
    /// The number itself; anything but an integer is refused.
    At(&'a Value),
}

/// Set an account's rotation priority (lower is preferred). Returns its name and the priority stored.
pub fn set_account_priority(
    config: &mut Value,
    query: &str,
    place: Priority<'_>,
    org_filter: Option<&str>,
) -> Result<(String, f64)> {
    let priorities: Vec<f64> = list(config, "accounts").iter().map(account_priority).collect();
    // `Math.min`/`Math.max` over 0 and the list: one value that is no number makes the whole result none.
    let extreme = |pick: fn(f64, f64) -> f64| {
        priorities.iter().fold(0.0, |acc: f64, p| if p.is_nan() || acc.is_nan() { f64::NAN } else { pick(acc, *p) })
    };
    let priority = match place {
        Priority::First => Some(extreme(f64::min) - 1.0),
        Priority::Last => Some(extreme(f64::max) + 1.0),
        Priority::At(value) => value.as_f64(),
    };
    let account = account_mut(config, query, org_filter)?;
    let Some(priority) = priority.filter(|p| js::is_safe_integer(*p)) else {
        return Err(refused("priority must be an integer, or place must be \"first\" or \"last\""));
    };
    account.insert("priority".into(), js::value::number(priority));
    Ok((name_of(account), priority))
}

/// Cordon an account, or put it back: a cordoned account takes no new conversation, while one already on it keeps
/// being served there. Uncordoning deletes the key. Returns the name and whether it is cordoned.
pub fn set_account_cordoned(
    config: &mut Value,
    query: &str,
    cordoned: &Value,
    org_filter: Option<&str>,
) -> Result<(String, bool)> {
    let cordoned = cordoned.as_bool().ok_or_else(|| refused("cordoned must be true or false"))?;
    set_flag(config, query, "cordoned", cordoned, org_filter)
}

/// Take an account out of rotation, or put it back. Enabling deletes the key rather than writing `false`. Returns the
/// name and whether it is disabled.
pub fn set_account_disabled(
    config: &mut Value,
    query: &str,
    disabled: &Value,
    org_filter: Option<&str>,
) -> Result<(String, bool)> {
    let disabled = disabled.as_bool().ok_or_else(|| refused("disabled must be true or false"))?;
    set_flag(config, query, "disabled", disabled, org_filter)
}

fn set_flag(config: &mut Value, query: &str, key: &str, on: bool, org_filter: Option<&str>) -> Result<(String, bool)> {
    let account = account_mut(config, query, org_filter)?;
    if on {
        account.insert(key.into(), true.into());
    } else {
        account.shift_remove(key);
    }
    Ok((name_of(account), on))
}

/// Set or clear an account's end time (`accounts[].endsAt`). `value` is epoch milliseconds or an ISO 8601 date or
/// date-time, a bare date being the start of that day in local time; `null` clears. Epoch milliseconds are stored as
/// the number, a date as the UTC instant it named. Returns the name and the end time as epoch ms.
pub fn set_account_ends_at(
    config: &mut Value,
    query: &str,
    value: &Value,
    org_filter: Option<&str>,
) -> Result<(String, Option<f64>)> {
    let account = account_mut(config, query, org_filter)?;
    if value.is_null() {
        account.shift_remove("endsAt");
        return Ok((name_of(account), None));
    }
    let ends_at = parse_ends_at(value).ok_or_else(|| {
        refused("the end time must be an ISO 8601 date or date-time (2026-12-01, 2026-12-01T09:00:00Z) or epoch milliseconds")
    })?;
    let as_epoch = value.is_number() || all_digits(js::trim(&js::string_of(value)));
    let stored = if as_epoch { js::value::number(ends_at) } else { date::iso_string(ends_at).into() };
    account.insert("endsAt".into(), stored);
    Ok((name_of(account), Some(ends_at)))
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenamedAccount {
    pub from: String,
    pub name: String,
    /// The routes that were updated.
    pub routes: Vec<String>,
}

/// Give an account a new name, and carry it into every route that lists the old one. The new name is refused when it
/// would resolve to another account, and when it is all digits, which a route reads as an account index.
pub fn rename_account(
    config: &mut Value,
    query: &str,
    new_name: &Value,
    org_filter: Option<&str>,
) -> Result<RenamedAccount> {
    let accounts = list(config, "accounts");
    let at = account_position(accounts, query, org_filter)?;
    if let Some(name) = new_name.as_str() {
        refuse_control_characters(name, "An account name")?;
    }
    let name = new_name.as_str().map_or("", js::trim).to_string();
    if name.is_empty() {
        return Err(refused("name the new account name"));
    }
    if all_digits(&name) {
        return Err(refused(format!("\"{name}\" is all digits, which a route reads as an account index")));
    }
    let others: Vec<Value> = accounts.iter().enumerate().filter(|(i, _)| *i != at).map(|(_, a)| a.clone()).collect();
    if !match_accounts(&others, &name, None).is_empty() {
        return Err(refused(format!("\"{name}\" already names another account")));
    }

    let account = account_mut(config, query, org_filter)?;
    let from = name_of(account);
    account.insert("name".into(), name.clone().into());
    let mut routes = Vec::new();
    let held = config.get_mut("routes").and_then(Value::as_array_mut);
    for route in held.into_iter().flatten() {
        let Some(listed) = route.get_mut("accounts").and_then(Value::as_array_mut) else { continue };
        if !listed.iter().any(|a| a.as_str() == Some(&from)) {
            continue;
        }
        let mut renamed: Vec<Value> = Vec::new();
        for entry in listed.drain(..) {
            let entry = if entry.as_str() == Some(&from) { Value::from(name.clone()) } else { entry };
            if !renamed.contains(&entry) {
                renamed.push(entry);
            }
        }
        *listed = renamed;
        routes.push(shown(route.get("name")));
    }
    Ok(RenamedAccount { from, name, routes })
}

/// Remove an account from the configured list, credentials included. Returns its name.
pub fn remove_account(config: &mut Value, query: &str, org_filter: Option<&str>) -> Result<String> {
    let at = account_position(list(config, "accounts"), query, org_filter)?;
    let Some(accounts) = config.get_mut("accounts").and_then(Value::as_array_mut).filter(|a| at < a.len()) else {
        return Err(refused(format!("no account matches \"{query}\"")));
    };
    let removed = accounts.remove(at);
    Ok(removed["name"].as_str().unwrap_or_default().to_string())
}

#[cfg(test)]
mod tests;
