//! Prepaid API credit on an Anthropic API-key account (`accounts[].credit`, `src/api-credit.js`).
//!
//! One of two sources, never summed, and every payload says which and as of when:
//!
//! - `admin`: `credit.adminKey` is set, and the organization's real spend of the cycle is read from the cost
//!   report. It spends nothing, so it runs for a disabled account too.
//! - `local`: every reply this proxy served on the account, priced from its `usage`. An estimate.
//!
//! The cycle is monthly from the day of month in `cycleStart`, at 00:00 UTC; an anchor past a month's last day
//! falls on that day for that month only.
//!
//! The setting (`account_credit`) and the state are JSON values, `Account::credit_config` and `credit_state`;
//! `Null` is "no setting". The admin key lives in the setting and nowhere else.

use std::cell::RefCell;
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, join_all};
use serde_json::{Map, Value, json};

use crate::account_manager::{AccountRef, AccountSet};
use crate::anthropic_cost_report::{SpendRequest, SpendResult, fetch_org_spend, scrub_secret};
use crate::anthropic_pricing::price_usage;
use crate::clock::{self, Timer};
use crate::console_log;
use crate::js::value::number;
use crate::js::{self, truthy};
use crate::provider::{Provider, provider_of};
use crate::safe_text::safe_line;

pub const DEFAULT_REFRESH_MINUTES: f64 = 15.0;
const MIN_REFRESH_MINUTES: f64 = 1.0;
const MAX_REFRESH_MINUTES: f64 = 24.0 * 60.0;
/// Consecutive failures double the wait from the refresh interval up to this.
pub const MAX_CREDIT_BACKOFF_MS: f64 = 6.0 * 60.0 * 60.0 * 1000.0;
/// The model string comes from the client's request body, so the names a ledger keeps are bounded.
const MAX_UNPRICED_MODELS: usize = 16;
const OTHER_MODELS: &str = "(other models)";

/// The state of an account nothing is known about yet.
pub fn empty_credit_state() -> Value {
    json!({"local": null, "admin": null})
}

/// Last day of a month (1 to 12).
fn days_in_month(year: i64, month: i64) -> i64 {
    js::date::utc_fields(js::date::utc(year, month + 1, 0, 0, 0, 0, 0)).map_or(28, |f| i64::from(f.day))
}

fn cycle_start_in(year: i64, month: i64, day: i64) -> f64 {
    js::date::utc(year, month, day.min(days_in_month(year, month)), 0, 0, 0, 0)
}

/// The billing cycle `now` falls in for a monthly anchor day (1 to 31): start inclusive, end exclusive, ms.
pub fn cycle_bounds(anchor_day: i64, now: f64) -> (f64, f64) {
    let Some(fields) = js::date::utc_fields(now) else { return (f64::NAN, f64::NAN) };
    let (mut year, mut month) = (fields.year, i64::from(fields.month));
    let mut start = cycle_start_in(year, month, anchor_day);
    if start > now {
        (year, month) = if month == 1 { (year - 1, 12) } else { (year, month - 1) };
        start = cycle_start_in(year, month, anchor_day);
    }
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    (start, cycle_start_in(next_year, next_month, anchor_day))
}

/// `YYYY-MM-DD` as a real date; returns its day.
fn anchor_day_of(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let shape = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
    if !shape {
        return None;
    }
    let part = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
    (day >= 1 && (1..=12).contains(&month) && day <= days_in_month(year, month)).then_some(day)
}

/// The account's `credit` setting, validated and normalized, or `Null`. A value that cannot be used is dropped
/// with one line saying why. Never prints the admin key.
pub fn account_credit(acct: &Value) -> Value {
    let raw = &acct["credit"];
    if raw.is_null() {
        return Value::Null;
    }
    let name = &acct["name"];
    let name = safe_line(&if name.is_null() { String::new() } else { js::string_of(name) }, 64);
    let say = |why: &str| {
        console_log!("[TeamClaude] Account \"{name}\": ignoring credit — {why}");
        Value::Null
    };
    if !raw.is_object() {
        return say(r#"it must be an object like { "amount": 200, "currency": "USD", "cycleStart": "2026-11-02" }"#);
    }
    if acct["type"] != "apikey" || provider_of(acct) != Provider::Anthropic || truthy(&acct["upstream"]) {
        return say(
            "it applies to Anthropic API-key accounts only (no `upstream`): the price table and the Admin API are Anthropic's",
        );
    }
    let Some(amount) = raw["amount"].as_f64().filter(|a| *a > 0.0) else {
        return say("`amount` must be a positive number in the currency (200 is $200.00)");
    };
    let currency = &raw["currency"];
    if !currency.is_null() && js::string_of(currency).to_uppercase() != "USD" {
        return say(r#"only `"currency": "USD"` is supported — Anthropic prices and reports cost in USD"#);
    }
    let text = raw["cycleStart"].as_str().map_or("", js::trim);
    let Some(day) = anchor_day_of(text) else {
        return say(
            r#"`cycleStart` must be a date like "2026-11-02" (its day of the month is when the credit renews)"#,
        );
    };
    let mut admin_key = Value::Null;
    let raw_key = &raw["adminKey"];
    if !raw_key.is_null() && *raw_key != "" {
        let Some(key) = raw_key.as_str() else { return say("`adminKey` must be a string") };
        let key = js::trim(key);
        if !key.starts_with("sk-ant-admin") {
            console_log!(
                "[TeamClaude] Account \"{name}\": credit.adminKey does not look like an Admin API key (sk-ant-admin…); the cost report will say whether it is one"
            );
        }
        admin_key = key.into();
    }
    let mut minutes = DEFAULT_REFRESH_MINUTES;
    if !raw["refreshMinutes"].is_null() {
        let n = js::number_of(&raw["refreshMinutes"]);
        if !n.is_finite() || n <= 0.0 {
            console_log!(
                "[TeamClaude] Account \"{name}\": credit.refreshMinutes must be a positive number of minutes; using {}",
                js::to_string(DEFAULT_REFRESH_MINUTES)
            );
        } else {
            minutes = n.clamp(MIN_REFRESH_MINUTES, MAX_REFRESH_MINUTES);
        }
    }
    json!({
        "amountMinor": number(js::round(amount * 100.0)),
        "currency": "USD",
        "exponent": 2,
        "anchorDay": day,
        "cycleStart": text,
        "adminKey": admin_key,
        "refreshMs": number(js::round(minutes * 60_000.0)),
    })
}

fn admin_key_of(config: &Value) -> Option<&str> {
    config["adminKey"].as_str().filter(|k| !k.is_empty())
}

fn anchor_of(config: &Value) -> i64 {
    config["anchorDay"].as_i64().unwrap_or(1)
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

/// `state` as an object with its two halves.
fn state_object(state: &mut Value) -> &mut Value {
    if !state.is_object() {
        *state = empty_credit_state();
    }
    state
}

/// Point the local ledger at the cycle `now` falls in, starting a fresh one when the cycle has turned over.
pub fn roll_credit_cycle(config: &Value, state: &mut Value, now: f64) {
    if config.is_null() {
        return;
    }
    let state = state_object(state);
    let (start, end) = cycle_bounds(anchor_of(config), now);
    let prev = &state["local"];
    let same = |v: &Value, t: f64| v.as_f64() == Some(t);
    if !prev.is_null() && same(&prev["cycleStart"], start) && same(&prev["cycleEnd"], end) {
        return;
    }
    // `since`: the cycle's start when it carries straight on from the previous ledger, else now.
    let since = if !prev.is_null() && same(&prev["cycleEnd"], start) { start } else { now };
    state["local"] = json!({
        "cycleStart": number(start),
        "cycleEnd": number(end),
        "since": number(since),
        "spentMinor": 0,
        "replies": 0,
        "unpricedReplies": 0,
        "unpriced": {},
        "lastAt": null,
    });
}

/// Book one served reply against the local ledger. A reply the price table cannot price is counted, under the
/// model it named, and adds nothing to the spend.
pub fn record_credit_usage(config: &Value, state: &mut Value, model: Option<&str>, usage: &Value, now: f64) {
    if config.is_null() || !truthy(usage) {
        return;
    }
    roll_credit_cycle(config, state, now);
    let ledger = &mut state["local"];
    if !ledger.is_object() {
        return;
    }
    ledger["replies"] = number(num(&ledger["replies"]) + 1.0);
    ledger["lastAt"] = number(now);
    let miss = match price_usage(model, usage) {
        Ok(cents) => {
            ledger["spentMinor"] = number(num(&ledger["spentMinor"]) + cents);
            return;
        }
        Err(miss) => miss,
    };
    ledger["unpricedReplies"] = number(num(&ledger["unpricedReplies"]) + 1.0);
    let Some(unpriced) = ledger["unpriced"].as_object_mut() else { return };
    let mut key = safe_line(&miss.model, 64);
    if key.is_empty() {
        key = "(no model)".into();
    }
    if !unpriced.contains_key(&key) && unpriced.len() >= MAX_UNPRICED_MODELS {
        key = OTHER_MODELS.into();
    }
    let entry = unpriced.entry(key).or_insert_with(|| json!({"replies": 0, "reason": miss.reason}));
    entry["replies"] = number(num(&entry["replies"]) + 1.0);
}

/// Store the outcome of one cost-report read. A failure keeps the last good reading, says what failed, and waits
/// the interval doubled per consecutive failure.
pub fn apply_credit_report(
    config: &Value,
    state: &mut Value,
    result: &SpendResult,
    cycle_start: f64,
    refresh_ms: f64,
    now: f64,
) {
    let state = state_object(state);
    let prev = &state["admin"];
    state["admin"] = match result {
        Ok(reading) => json!({
            "cycleStart": number(cycle_start),
            "reading": {"spentMinor": number(reading.spent_minor), "at": number(now), "cycleStart": number(cycle_start)},
            "error": null,
            "failures": 0,
            "nextAt": number(now + refresh_ms),
        }),
        Err(failure) => {
            let failures = num(&prev["failures"]) + 1.0;
            let wait = (refresh_ms * 2f64.powf(failures - 1.0)).min(MAX_CREDIT_BACKOFF_MS);
            // Scrubbed here as well as by the fetcher: every failure passes through on its way to a payload.
            let message = scrub_secret(&failure.message, admin_key_of(config).unwrap_or(""));
            json!({
                // The current cycle, whatever the reading's: a failure at a cycle's turn must not read as
                // "new cycle, read now" on every tick.
                "cycleStart": number(cycle_start),
                "reading": prev["reading"],
                "error": {
                    "kind": failure.kind.as_str(),
                    "status": failure.status,
                    "message": safe_line(&message, 200),
                    "at": number(now),
                },
                "failures": number(failures),
                "nextAt": number(now + wait),
            })
        }
    };
}

fn iso(ms: &Value) -> Value {
    ms.as_f64().and_then(js::date::iso).map_or(Value::Null, Value::String)
}

/// The credit as status, quota and MCP payloads carry it, or `None` without a setting. Amounts in cents;
/// `spentMinor` is null while the admin source has no reading of the current cycle. Never carries the admin key.
pub fn credit_view(config: &Value, state: &Value, now: f64) -> Option<Value> {
    if config.is_null() {
        return None;
    }
    let (start, end) = cycle_bounds(anchor_of(config), now);
    let source = if admin_key_of(config).is_some() { "admin" } else { "local" };
    let current = |v: &Value| v.as_f64() == Some(start);
    let mut spent = None;
    let mut as_of = Value::Null;
    let mut incomplete = Value::Null;
    let mut error = Value::Null;
    let mut tracked_since = Value::Null;
    let mut last_reply_at = Value::Null;
    let mut replies = Value::Null;
    let mut next_refresh_at = Value::Null;
    if source == "admin" {
        let admin = &state["admin"];
        let reading = &admin["reading"];
        if !reading.is_null() && current(&reading["cycleStart"]) {
            spent = reading["spentMinor"].as_f64();
            as_of = iso(&reading["at"]);
        }
        let failed = &admin["error"];
        if truthy(failed) {
            error = json!({
                "kind": failed["kind"], "status": failed["status"], "message": failed["message"], "at": iso(&failed["at"]),
            });
        }
        next_refresh_at = iso(&admin["nextAt"]);
    } else {
        let ledger = Some(&state["local"]).filter(|l| !l.is_null() && current(&l["cycleStart"]));
        spent = Some(ledger.map_or(0.0, |l| num(&l["spentMinor"])));
        as_of = iso(&number(now));
        tracked_since = ledger.map_or_else(|| iso(&number(now)), |l| iso(&l["since"]));
        last_reply_at = ledger.map_or(Value::Null, |l| iso(&l["lastAt"]));
        replies = ledger.map_or_else(|| json!(0), |l| l["replies"].clone());
        if let Some(ledger) = ledger.filter(|l| num(&l["unpricedReplies"]) > 0.0) {
            let models: Vec<Value> = ledger["unpriced"]
                .as_object()
                .map(js::json::js_order)
                .unwrap_or_default()
                .into_iter()
                .map(|(model, v)| json!({"model": model, "replies": v["replies"], "reason": v["reason"]}))
                .collect();
            incomplete = json!({"replies": ledger["unpricedReplies"], "models": models});
        }
    }
    let amount = num(&config["amountMinor"]);
    let spent_minor = spent.map(js::round);
    let of_spent = |f: &dyn Fn(f64) -> f64| spent_minor.map_or(Value::Null, |s| number(f(s)));
    Some(json!({
        "source": source,
        // The local figure counts only what this proxy served, so the money left is the most that can be.
        "estimate": source == "local",
        "upperBound": source == "local",
        "currency": config["currency"],
        "exponent": config["exponent"],
        "amountMinor": config["amountMinor"],
        "spentMinor": of_spent(&|s| s),
        "remainingMinor": of_spent(&|s| (amount - s).max(0.0)),
        "exceededMinor": of_spent(&|s| (s - amount).max(0.0)),
        "usedFraction": of_spent(&|s| s / amount),
        "cycleStart": iso(&number(start)),
        "cycleEnd": iso(&number(end)),
        "asOf": as_of,
        "trackedSince": tracked_since,
        "lastReplyAt": last_reply_at,
        "replies": replies,
        "nextRefreshAt": next_refresh_at,
        "incomplete": incomplete,
        "error": error,
    }))
}

/// What survives a restart: the local ledger. The admin reading is read again at start.
pub fn export_credit_state(config: &Value, state: &Value) -> Value {
    let ledger = &state["local"];
    if config.is_null() || ledger.is_null() { Value::Null } else { json!({"local": ledger}) }
}

/// Restore a ledger saved by `export_credit_state`; anything malformed is dropped whole.
pub fn restore_credit_state(config: &Value, state: &mut Value, saved: &Value) {
    let l = &saved["local"];
    if config.is_null() || !l.is_object() {
        return;
    }
    let fields = ["cycleStart", "cycleEnd", "since", "spentMinor", "replies", "unpricedReplies"];
    if !fields.iter().all(|f| l[f].is_number()) {
        return;
    }
    if num(&l["spentMinor"]) < 0.0 || num(&l["cycleEnd"]) <= num(&l["cycleStart"]) {
        return;
    }
    let mut unpriced = Map::new();
    let listed = l["unpriced"].as_object().map(js::json::js_order).unwrap_or_default();
    for (model, v) in listed.into_iter().take(MAX_UNPRICED_MODELS + 1) {
        if !v["replies"].is_number() {
            continue;
        }
        let reason = if v["reason"].is_null() { String::new() } else { js::string_of(&v["reason"]) };
        unpriced.insert(safe_line(model, 64), json!({"replies": v["replies"], "reason": safe_line(&reason, 80)}));
    }
    state_object(state)["local"] = json!({
        "cycleStart": l["cycleStart"],
        "cycleEnd": l["cycleEnd"],
        "since": l["since"],
        "spentMinor": l["spentMinor"],
        "replies": l["replies"],
        "unpricedReplies": l["unpricedReplies"],
        "unpriced": unpriced,
        "lastAt": if l["lastAt"].is_number() { l["lastAt"].clone() } else { Value::Null },
    });
}

/// A credit view that crossed a process boundary (the attach-mode TUI), made fit to draw.
pub fn sanitize_credit_view(raw: &Value) -> Value {
    if !js::is_object(raw) {
        return Value::Null;
    }
    let number = |v: &Value| if v.is_number() { v.clone() } else { Value::Null };
    let text = |v: &Value, max| v.as_str().map(|s| safe_line(s, max));
    let source = raw["source"].as_str().filter(|s| matches!(*s, "admin" | "local"));
    let incomplete = if js::is_object(&raw["incomplete"]) {
        let inc = &raw["incomplete"];
        let models: Vec<Value> = inc["models"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MAX_UNPRICED_MODELS + 1)
            .map(|m| {
                json!({
                    "model": text(&m["model"], 64).unwrap_or_else(|| "?".into()),
                    "replies": if m["replies"].is_number() { m["replies"].clone() } else { json!(0) },
                    "reason": text(&m["reason"], 80).unwrap_or_default(),
                })
            })
            .collect();
        let replies = if inc["replies"].is_number() { inc["replies"].clone() } else { json!(0) };
        json!({"replies": replies, "models": models})
    } else {
        Value::Null
    };
    let err = &raw["error"];
    let error = if js::is_object(err) {
        json!({
            "kind": text(&err["kind"], 16).unwrap_or_else(|| "error".into()),
            "status": number(&err["status"]),
            "message": text(&err["message"], 200).unwrap_or_default(),
            "at": text(&err["at"], 40),
        })
    } else {
        Value::Null
    };
    json!({
        "source": source,
        "estimate": raw["estimate"] == true,
        "upperBound": raw["upperBound"] == true,
        "currency": text(&raw["currency"], 8),
        // Prepaid credit is dollars and cents only, so the payload's own exponent is never trusted.
        "exponent": 2,
        "amountMinor": number(&raw["amountMinor"]),
        "spentMinor": number(&raw["spentMinor"]),
        "remainingMinor": number(&raw["remainingMinor"]),
        "exceededMinor": number(&raw["exceededMinor"]),
        "usedFraction": number(&raw["usedFraction"]),
        "cycleStart": text(&raw["cycleStart"], 40),
        "cycleEnd": text(&raw["cycleEnd"], 40),
        "asOf": text(&raw["asOf"], 40),
        "trackedSince": text(&raw["trackedSince"], 40),
        "lastReplyAt": text(&raw["lastReplyAt"], 40),
        "replies": number(&raw["replies"]),
        "nextRefreshAt": text(&raw["nextRefreshAt"], 40),
        "incomplete": incomplete,
        "error": error,
    })
}

/// `fetchSpend`.
pub type SpendFetch = Rc<dyn Fn(SpendRequest) -> LocalBoxFuture<'static, SpendResult>>;

/// Where the monitor finds the accounts, `accountManager.accounts`.
pub type AccountList = Rc<dyn Fn() -> Vec<AccountRef>>;

pub struct CreditMonitorOptions {
    pub fetch_spend: SpendFetch,
    pub tick_ms: f64,
    pub timeout_ms: f64,
    pub log: Rc<dyn Fn(&str)>,
}

impl Default for CreditMonitorOptions {
    fn default() -> Self {
        Self {
            fetch_spend: Rc::new(|request| fetch_org_spend(request).boxed_local()),
            tick_ms: 60_000.0,
            timeout_ms: 15_000.0,
            log: Rc::new(|line| console_log!("{line}")),
        }
    }
}

/// Reads the cost report for every account with `credit.adminKey`, each on its own `refreshMinutes`, with backoff
/// on failure. Disabled accounts included: the read spends nothing.
pub struct CreditMonitor {
    accounts: AccountList,
    options: CreditMonitorOptions,
    timer: RefCell<Option<Timer>>,
    in_flight: RefCell<AccountSet>,
}

impl CreditMonitor {
    pub fn new(accounts: AccountList, options: CreditMonitorOptions) -> Rc<Self> {
        Rc::new(Self { accounts, options, timer: RefCell::default(), in_flight: RefCell::default() })
    }

    pub fn start(self: &Rc<Self>) {
        if self.timer.borrow().is_some() {
            return;
        }
        let spawn_tick = |monitor: Rc<Self>| {
            tokio::task::spawn_local(async move { monitor.tick(clock::now_ms()).await });
        };
        let weak = Rc::downgrade(self);
        let timer = clock::set_interval(self.options.tick_ms, move || {
            if let Some(monitor) = weak.upgrade() {
                spawn_tick(monitor);
            }
        });
        *self.timer.borrow_mut() = Some(timer);
        spawn_tick(self.clone());
    }

    pub fn stop(&self) {
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.clear();
        }
    }

    pub fn due(&self, account: &AccountRef, now: f64) -> bool {
        account.with(|a| {
            if admin_key_of(&a.credit_config).is_none() {
                return false;
            }
            let admin = &a.credit_state["admin"];
            if admin.is_null() {
                return true;
            }
            // A new cycle is read at once rather than at the next interval.
            if admin["cycleStart"].as_f64() != Some(cycle_bounds(anchor_of(&a.credit_config), now).0) {
                return true;
            }
            admin["nextAt"].as_f64().is_none_or(|at| now >= at)
        })
    }

    /// Read every account that is due.
    pub async fn tick(&self, now: f64) {
        let due: Vec<AccountRef> = (self.accounts)().into_iter().filter(|a| self.due(a, now)).collect();
        join_all(due.iter().map(|a| self.poll(a))).await;
    }

    /// Read one account's organization spend now.
    pub async fn poll(&self, account: &AccountRef) {
        let (config, routing) = account.with(|a| (a.credit_config.clone(), a.routing.clone()));
        let Some(admin_key) = admin_key_of(&config) else { return };
        if self.in_flight.borrow().contains(account) {
            return;
        }
        self.in_flight.borrow_mut().insert(account);
        let _done = InFlight { set: &self.in_flight, account };
        let (start, end) = cycle_bounds(anchor_of(&config), clock::now_ms());
        let request = SpendRequest {
            admin_key: admin_key.to_string(),
            start_ms: start,
            end_ms: Some(end),
            routing,
            timeout_ms: self.options.timeout_ms,
            ..SpendRequest::default()
        };
        let result = (self.options.fetch_spend)(request).await;
        // A reload that replaced the key (or removed the setting) while this read was out owns the state now.
        if account.with(|a| a.credit_config["adminKey"].as_str() != Some(admin_key)) {
            return;
        }
        let refresh_ms = num(&config["refreshMs"]);
        let (had_error, admin) = account.update(|a| {
            let had_error = truthy(&a.credit_state["admin"]["error"]);
            apply_credit_report(&a.credit_config, &mut a.credit_state, &result, start, refresh_ms, clock::now_ms());
            (had_error, a.credit_state["admin"].clone())
        });
        let name = safe_line(&account.name(), 64);
        if result.is_err() && !had_error {
            let wait = js::round((admin["nextAt"].as_f64().unwrap_or_else(clock::now_ms) - clock::now_ms()) / 60_000.0);
            let message = admin["error"]["message"].as_str().unwrap_or("unknown error");
            (self.options.log)(&format!(
                "[TeamClaude] Account \"{name}\": credit cost report failed — {message}; next try in {}m",
                js::to_string(wait)
            ));
        } else if result.is_ok() && had_error {
            (self.options.log)(&format!("[TeamClaude] Account \"{name}\": credit cost report read again"));
        }
    }
}

/// Takes the account out of the in-flight set however the read ends.
struct InFlight<'a> {
    set: &'a RefCell<AccountSet>,
    account: &'a AccountRef,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.set.borrow_mut().retain(|a| a != self.account);
    }
}

#[cfg(test)]
mod tests;
