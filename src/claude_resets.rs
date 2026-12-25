//! Banked Claude usage-limit resets: read the grants, spend a chosen one by hand, or spend one at the pool-dry
//! refusal when the operator has armed `autoRedeemResets` (`src/claude-resets.js`).
//!
//! A claim cannot be undone. A non-2xx answer or a lost connection is no verdict at all, over a POST that may have
//! spent the grant: the request id is kept and replayed, and the fleet holds off. Everything from the POST to the
//! record of its outcome runs in a task of its own, so that a caller that gives up never takes the record along.
//!
//! The manager is seen through `RedeemPool`, which the Codex redeemer and the reset actions share.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::{Rc, Weak};

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::abort::AbortSignal;
use crate::account_manager::{Account, AccountManager, AccountRef, WeakAccount};
use crate::account_routing::RoutingProxy;
use crate::clock::{self, now_ms};
use crate::codex_usage::CodexUsage;
use crate::config::LiveConfig;
use crate::error::{Error, Result};
use crate::js::{self, date, utf16_len};
use crate::model::model_family;
use crate::oauth::{OAUTH_USAGE_BETA, USAGE_URL, USAGE_USER_AGENT, Usage, UsageError, normalize_usage_payload};
use crate::provider::{Provider, provider_of};
use crate::reset_readings::{remember_reset_reading, reset_retry_at};
use crate::safe_text::safe_line;
use crate::transport::Headers;
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};
use crate::{console, crypto};

pub const CLAUDE_RESET_PROGRAM: &str = "cedar_ember";
const RESET_HOST: &str = "https://api.anthropic.com";

/// After a spend that worked: long enough that one dry pool costs one reset, short enough that a pool dry again
/// tomorrow is asked again.
const SUCCESS_HOLD_MS: f64 = 60.0 * 60.0 * 1000.0;
/// After a verdict we never read: the grant may be spent, so nothing else is.
const UNKNOWN_HOLD_MS: f64 = 30.0 * 60.0 * 1000.0;
/// After upstream said "nothing to do here" for this account.
const DECLINED_COOLDOWN_MS: f64 = 30.0 * 60.0 * 1000.0;
/// After an account turned out to hold nothing usable.
const NOTHING_COOLDOWN_MS: f64 = 6.0 * 60.0 * 60.0 * 1000.0;
pub const CLAUDE_REDEEM_BUDGET_MS: f64 = 15_000.0;

/// The upstream limit behind each quota reading, in the names a grant's `clears` uses, where a live redemption has
/// shown it. A reading with no entry has no established name, so no grant can be shown to clear it.
fn limit_for_bucket(bucket: &str) -> Option<&'static str> {
    match bucket {
        "unified5h" => Some("five_hour"),
        "unified7d" => Some("seven_day"),
        "unified7dFable" => Some("seven_day_overage_included"),
        _ => None,
    }
}

// ── What the redeemers ask of the pool ───────────────────────

/// The operations of the account manager that spending a reset needs.
pub trait RedeemPool {
    fn accounts(&self) -> Vec<AccountRef>;

    /// Whether the account is still in the list. A removed one must not be claimed on.
    fn is_listed(&self, account: &AccountRef) -> bool {
        self.accounts().contains(account)
    }

    fn ensure_token_fresh(self: Rc<Self>, index: i64) -> LocalBoxFuture<'static, Result<()>>;

    fn unavailable_reason(&self, account: &AccountRef, model: Option<&str>) -> Option<&'static str>;

    fn weekly_bucket_for(&self, model: Option<&str>) -> String;

    fn threshold_for(&self, bucket: &str, account: &AccountRef) -> f64;

    /// The readings that park the account at its weekly switch threshold, `None` when none does. An error means that
    /// the pool cannot tell, and then nothing is spent automatically.
    fn weekly_parked_buckets(&self, account: &AccountRef, model: Option<&str>) -> Result<Option<Vec<String>>>;

    fn apply_usage_data(&self, index: i64, usage: &Usage) -> Result<()>;

    fn apply_codex_usage_data(&self, index: i64, usage: &CodexUsage) -> Result<()>;

    fn clear_rate_limited(&self, index: i64);

    fn clear_upstream_rejected(&self, index: i64);
}

impl RedeemPool for AccountManager {
    fn accounts(&self) -> Vec<AccountRef> {
        self.list()
    }

    fn ensure_token_fresh(self: Rc<Self>, index: i64) -> LocalBoxFuture<'static, Result<()>> {
        AccountManager::ensure_token_fresh(&self, index, false).map(Ok).boxed_local()
    }

    fn unavailable_reason(&self, account: &AccountRef, model: Option<&str>) -> Option<&'static str> {
        AccountManager::unavailable_reason(self, account, model, None)
    }

    fn weekly_bucket_for(&self, model: Option<&str>) -> String {
        AccountManager::weekly_bucket_for(self, model)
    }

    fn threshold_for(&self, bucket: &str, account: &AccountRef) -> f64 {
        AccountManager::threshold_for(self, bucket, Some(&account.borrow()))
    }

    fn weekly_parked_buckets(&self, account: &AccountRef, model: Option<&str>) -> Result<Option<Vec<String>>> {
        Ok(AccountManager::weekly_parked_buckets(self, account, model))
    }

    fn apply_usage_data(&self, index: i64, usage: &Usage) -> Result<()> {
        AccountManager::apply_usage_data(self, index, usage);
        Ok(())
    }

    fn apply_codex_usage_data(&self, index: i64, usage: &CodexUsage) -> Result<()> {
        AccountManager::apply_codex_usage_data(self, index, usage);
        Ok(())
    }

    fn clear_rate_limited(&self, index: i64) {
        AccountManager::clear_rate_limited(self, index);
    }

    fn clear_upstream_rejected(&self, index: i64) {
        AccountManager::clear_upstream_rejected(self, index);
    }
}

/// The sample's `WeakMap` keyed by the account object: indices are renumbered when an account is removed and names
/// are not unique, so what was learned about an account belongs to that object alone.
pub(crate) struct AccountMap<V>(RefCell<Vec<(WeakAccount, V)>>);

impl<V> Default for AccountMap<V> {
    fn default() -> Self {
        Self(RefCell::new(Vec::new()))
    }
}

impl<V> AccountMap<V> {
    /// Change the account's entry, made by `new` when there is none. `f` must not come back to the map.
    pub fn entry<T>(&self, account: &AccountRef, new: impl FnOnce() -> V, f: impl FnOnce(&mut V) -> T) -> T {
        let key = account.downgrade();
        let mut all = self.0.borrow_mut();
        all.retain(|(a, _)| a.strong_count() > 0);
        let at = all.iter().position(|(a, _)| Weak::ptr_eq(a, &key)).unwrap_or_else(|| {
            all.push((key, new()));
            all.len() - 1
        });
        f(&mut all[at].1)
    }

    pub fn get(&self, account: &AccountRef) -> Option<V>
    where
        V: Clone,
    {
        let key = account.downgrade();
        self.0.borrow().iter().find(|(a, _)| Weak::ptr_eq(a, &key)).map(|(_, v)| v.clone())
    }

    pub fn remove(&self, account: &AccountRef) {
        let key = account.downgrade();
        self.0.borrow_mut().retain(|(a, _)| !Weak::ptr_eq(a, &key));
    }
}

/// Run `work` in a task of its own, at once: it goes on when the returned future is dropped, as a JS promise does.
pub(crate) fn run_detached<T: 'static>(
    work: impl Future<Output = T> + 'static,
    lost: impl FnOnce() -> T + 'static,
) -> LocalBoxFuture<'static, T> {
    let task = tokio::task::spawn_local(work);
    async move { task.await.unwrap_or_else(|_| lost()) }.boxed_local()
}

/// `Date.now` as a redeemer takes it.
pub type NowFn = Rc<dyn Fn() -> f64>;
pub type LogFn = Rc<dyn Fn(&str)>;

pub(crate) fn default_now() -> NowFn {
    Rc::new(now_ms)
}

/// `console.log`, looked up at each line: a TUI or an activity log may replace it after the redeemer was built.
pub(crate) fn default_log() -> LogFn {
    Rc::new(|line| console::log(line))
}

/// The fleet switch, read off the shared config at each use.
pub(crate) fn armed(config: Option<&LiveConfig>) -> bool {
    config.is_some_and(|config| config.borrow()["autoRedeemResets"] == Value::Bool(true))
}

// ── The wire ─────────────────────────────────────────────────

fn is_grant_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

fn is_request_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn iso_ms(v: &Value) -> Option<f64> {
    v.as_str().map(date::parse).filter(|t| t.is_finite())
}

fn names(v: &Value) -> Vec<String> {
    let strings = v.as_array().into_iter().flatten().filter_map(Value::as_str);
    strings.filter(|s| utf16_len(s) <= 64).map(str::to_string).collect()
}

fn number_field(object: &Value, key: &str) -> f64 {
    object.get(key).map_or(f64::NAN, js::number_of)
}

fn line(v: &Value, max: usize) -> Option<String> {
    v.as_str().map(|s| safe_line(s, max))
}

fn optional(v: Option<f64>) -> Value {
    v.map_or(Value::Null, js::value::number)
}

fn percent_used(value: &Value) -> Option<Map<String, Value>> {
    let percent = |n: &Value| n.as_f64().is_some_and(|n| js::is_integer(n) && (0.0..=100.0).contains(&n));
    let entries = value.as_object()?.iter().filter(|(key, n)| utf16_len(key) <= 64 && percent(n));
    Some(entries.map(|(k, n)| (k.clone(), n.clone())).collect())
}

/// One banked reset of a Claude account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResetGrant {
    pub id: String,
    pub label: Option<String>,
    pub resets_left: f64,
    pub resets_total: Option<f64>,
    pub clears: Vec<String>,
    pub usable_now: bool,
    pub paused: bool,
    pub starts_at: Option<f64>,
    pub ends_at: Option<f64>,
    /// `session`, `weekly` or `full`.
    pub grant_type: Option<String>,
    pub gives_back_weekly: bool,
    pub use_requires_limit: Option<bool>,
    pub percent_used: Option<Map<String, Value>>,
    pub blocking: Vec<String>,
    pub unavailable_reason: Option<String>,
}

impl ResetGrant {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "resetsLeft": js::value::number(self.resets_left),
            "resetsTotal": optional(self.resets_total),
            "clears": self.clears,
            "usableNow": self.usable_now,
            "paused": self.paused,
            "startsAt": optional(self.starts_at),
            "endsAt": optional(self.ends_at),
            "type": self.grant_type,
            "givesBackWeekly": self.gives_back_weekly,
            "useRequiresLimit": self.use_requires_limit,
            "percentUsed": self.percent_used,
            "blocking": self.blocking,
            "unavailableReason": self.unavailable_reason,
        })
    }

    fn from_json(v: &Value) -> Self {
        let text = |key: &str| v[key].as_str().map(str::to_string);
        Self {
            id: text("id").unwrap_or_default(),
            label: text("label"),
            resets_left: v["resetsLeft"].as_f64().unwrap_or(0.0),
            resets_total: v["resetsTotal"].as_f64(),
            clears: names(&v["clears"]),
            usable_now: v["usableNow"] == true,
            paused: v["paused"] == true,
            starts_at: v["startsAt"].as_f64(),
            ends_at: v["endsAt"].as_f64(),
            grant_type: text("type"),
            gives_back_weekly: v["givesBackWeekly"] == true,
            use_requires_limit: v["useRequiresLimit"].as_bool(),
            percent_used: v["percentUsed"].as_object().cloned(),
            blocking: names(&v["blocking"]),
            unavailable_reason: text("unavailableReason"),
        }
    }
}

/// The `cedar_ember` block as the redeemer reasons about it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResetStatus {
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
    pub at_limit: bool,
    pub exhausted: Vec<String>,
    pub next_grant_id: Option<String>,
    pub cooldown_until: Option<f64>,
    pub weekly_resets_at: Option<f64>,
    pub grants: Vec<ResetGrant>,
}

impl ResetStatus {
    /// The object the sample keeps, as a reading is remembered (`reset_readings`).
    pub fn to_json(&self) -> Value {
        json!({
            "eligible": self.eligible,
            "ineligibleReason": self.ineligible_reason,
            "atLimit": self.at_limit,
            "exhausted": self.exhausted,
            "nextGrantId": self.next_grant_id,
            "cooldownUntil": optional(self.cooldown_until),
            "weeklyResetsAt": optional(self.weekly_resets_at),
            "grants": self.grants.iter().map(ResetGrant::to_json).collect::<Vec<_>>(),
        })
    }

    /// Back from `to_json`.
    pub fn from_json(v: &Value) -> Option<Self> {
        let text = |key: &str| v[key].as_str().map(str::to_string);
        Some(Self {
            eligible: v["eligible"].as_bool()?,
            ineligible_reason: text("ineligibleReason"),
            at_limit: v["atLimit"] == true,
            exhausted: names(&v["exhausted"]),
            next_grant_id: text("nextGrantId"),
            cooldown_until: v["cooldownUntil"].as_f64(),
            weekly_resets_at: v["weeklyResetsAt"].as_f64(),
            grants: v["grants"].as_array().into_iter().flatten().map(ResetGrant::from_json).collect(),
        })
    }
}

/// What a grant is called: a Fable reset by what it clears, else a session one by its type.
pub fn claude_grant_kind(grant: &ResetGrant) -> &'static str {
    if crate::oauth::is_fable_reset(&json!(grant.clears)) {
        "fable"
    } else if grant.grant_type.as_deref() == Some("session") {
        "session"
    } else {
        "weekly"
    }
}

/// The `cedar_ember` block, `None` when the payload says nothing usable. Unlike `oauth::banked_resets`, this keeps the
/// grant ids: it exists to spend one.
pub fn parse_reset_status(block: &Value) -> Option<ResetStatus> {
    let eligible = block.get("eligible")?.as_bool()?;
    let grant = |g: &Value| {
        let id = g["id"].as_str().filter(|id| is_grant_id(id))?;
        let left = number_field(g, "resets_left");
        Some(ResetGrant {
            id: id.to_string(),
            label: line(&g["label"], 64),
            resets_left: if js::is_integer(left) && left > 0.0 { left } else { 0.0 },
            resets_total: g["resets_total"].as_f64().filter(|n| js::is_integer(*n) && *n >= 0.0),
            clears: names(&g["clears"]),
            usable_now: g["usable_now"] == true,
            paused: g["paused"] == true,
            starts_at: iso_ms(&g["starts_at"]),
            ends_at: iso_ms(&g["ends_at"]),
            grant_type: g["type"].as_str().filter(|t| ["session", "weekly", "full"].contains(t)).map(str::to_string),
            gives_back_weekly: g["gives_back_weekly"] == true,
            use_requires_limit: g["use_requires_limit"].as_bool(),
            percent_used: percent_used(&g["percent_used"]),
            blocking: names(&g["blocking"]),
            unavailable_reason: line(&g["unavailable_reason"], 32),
        })
    };
    let grants: Vec<ResetGrant> = block["grants"].as_array().into_iter().flatten().filter_map(grant).collect();
    let next_grant_id =
        block["next_grant_id"].as_str().filter(|next| grants.iter().any(|g| g.id == *next)).map(str::to_string);
    Some(ResetStatus {
        eligible,
        ineligible_reason: line(&block["ineligible_reason"], 32),
        at_limit: block["at_limit"] == true,
        exhausted: names(&block["exhausted"]),
        next_grant_id,
        cooldown_until: iso_ms(&block["cooldown_until"]),
        weekly_resets_at: iso_ms(&block["weekly_resets_at"]),
        grants,
    })
}

fn usable_grant(grant: &ResetGrant, now: f64) -> bool {
    grant.resets_left >= 1.0 && grant.usable_now && !grant.paused && grant.ends_at.is_none_or(|ends| ends > now)
}

/// The cheapest usable grant that clears every exhausted limit. Broader resets are kept for walls that need them;
/// within a kind the soonest expiry is spent (no expiry last), then upstream's `next_grant_id`.
pub fn choose_auto_grant(status: Option<&ResetStatus>, now: f64) -> Option<ResetGrant> {
    let status = status.filter(|s| s.eligible)?;
    let cost = |g: &ResetGrant| match claude_grant_kind(g) {
        "fable" => 0,
        "session" => 1,
        _ => 2,
    };
    let is_next = |g: &ResetGrant| status.next_grant_id.as_deref() == Some(g.id.as_str());
    let covering = |g: &&ResetGrant| usable_grant(g, now) && status.exhausted.iter().all(|l| g.clears.contains(l));
    let best = status.grants.iter().filter(covering).min_by(|a, b| {
        cost(a)
            .cmp(&cost(b))
            .then_with(|| a.ends_at.unwrap_or(f64::INFINITY).total_cmp(&b.ends_at.unwrap_or(f64::INFINITY)))
            .then_with(|| is_next(b).cmp(&is_next(a)))
    });
    best.cloned()
}

/// What a status read says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatusRead {
    pub reset: Option<ResetStatus>,
    pub usage: Option<Usage>,
}

/// The answer to a claim.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaimVerdict {
    pub result: Option<String>,
    pub reason: Option<String>,
    pub resets_left: Option<i64>,
    pub cleared: Vec<String>,
    pub cooldown_until: Option<f64>,
    pub weekly_resets_at: Option<f64>,
}

fn claude_headers(credential: &str) -> Headers {
    let mut headers = Headers::new();
    headers.set("authorization", format!("Bearer {credential}"));
    headers.set("anthropic-beta", OAUTH_USAGE_BETA);
    headers.set("user-agent", USAGE_USER_AGENT);
    headers.set("accept", "application/json");
    headers
}

fn copied(account: &AccountRef) -> (String, Option<String>, Option<RoutingProxy>) {
    account.with(|a| (a.credential.clone(), a.org_uuid.clone(), a.routing.clone()))
}

fn thrown(err: &Error) -> String {
    safe_line(if err.message.is_empty() { &err.name } else { &err.message }, 120)
}

/// Read one account's reset status and quota, without spend. Claude Code uses `skip_spend=1` for these reads. Its
/// payload may omit any spend or extra-usage fields, so its spend portion is never applied, even a partial one: the
/// full quota probe remains the authority on paid-overage readings.
pub fn fetch_claude_reset_status(
    account: &AccountRef,
    timeout_ms: Option<f64>,
) -> LocalBoxFuture<'static, Result<StatusRead, UsageError>> {
    let (credential, _, routing) = copied(account);
    async move {
        let failed = |error: String| UsageError { error, status: None, retry_at: None };
        if credential.is_empty() {
            return Err(failed("no credential".into()));
        }
        let options = UpstreamOptions {
            headers: claude_headers(&credential),
            signal: Some(AbortSignal::timeout(timeout_ms.unwrap_or(10_000.0))),
            routing,
            ..UpstreamOptions::default()
        };
        let res = proxy_fetch(&format!("{USAGE_URL}&skip_spend=1"), options).await.map_err(|e| failed(thrown(&e)))?;
        if !res.ok() {
            let retry_at = reset_retry_at(&res.headers, now_ms());
            return Err(UsageError { error: format!("HTTP {}", res.status), status: Some(res.status), retry_at });
        }
        let data = res.json().await.map_err(|e| failed(thrown(&e)))?;
        if data.is_null() {
            return Err(failed("the usage payload is empty".into()));
        }
        let usage = Usage { spend: None, ..normalize_usage_payload(&data, now_ms()) };
        Ok(StatusRead { reset: parse_reset_status(&data["cedar_ember"]), usage: Some(usage) })
    }
    .boxed_local()
}

/// Spend one grant. The single irreversible call in this file. `request_id` must be replayed after an unread answer,
/// never re-minted. An error is no verdict: the grant may have been spent.
pub fn claim_claude_reset(
    account: &AccountRef,
    grant_id: &str,
    request_id: &str,
    timeout_ms: Option<f64>,
) -> LocalBoxFuture<'static, Result<ClaimVerdict>> {
    let (credential, org_uuid, routing) = copied(account);
    let (grant_id, request_id) = (grant_id.to_string(), request_id.to_string());
    async move {
        let Some(org_uuid) = org_uuid.filter(|o| !o.is_empty() && !credential.is_empty()) else {
            return Err(Error::new("missing Claude account identity"));
        };
        if !is_grant_id(&grant_id) || !is_request_id(&request_id) {
            return Err(Error::new("malformed grant or request id"));
        }
        let mut headers = claude_headers(&credential);
        headers.set("content-type", "application/json");
        let body = json!({"program": CLAUDE_RESET_PROGRAM, "grant_id": grant_id, "request_id": request_id});
        let options = UpstreamOptions {
            method: "POST".into(),
            headers,
            body: Some(js::stringify(&body).into()),
            signal: Some(AbortSignal::timeout(timeout_ms.unwrap_or(20_000.0))),
            routing,
            ..UpstreamOptions::default()
        };
        let url = format!("{RESET_HOST}/api/organizations/{}/reset_rate_limits", js::encode_uri_component(&org_uuid));
        let res = proxy_fetch(&url, options).await.map_err(|e| Error::new(thrown(&e)))?;
        if !res.ok() {
            return Err(Error::new(format!("HTTP {}", res.status)).with_status(res.status));
        }
        let data = res.json().await.map_err(|e| Error::new(thrown(&e)))?;
        let left = number_field(&data, "resets_left");
        Ok(ClaimVerdict {
            result: line(&data["result"], 32),
            reason: line(&data["reason"], 32),
            resets_left: js::is_integer(left).then_some(left as i64),
            cleared: names(&data["cleared"]),
            cooldown_until: iso_ms(&data["cooldown_until"]),
            weekly_resets_at: iso_ms(&data["weekly_resets_at"]),
        })
    }
    .boxed_local()
}

/// When this account would come back on its own: the latest reset among the windows it has spent. A window counts as
/// spent at `spent_at(bucket)`, and never where that is infinite.
pub fn blocked_until(account: &Account, now: f64, spent_at: impl Fn(&str) -> f64) -> f64 {
    let q = &account.quota;
    let windows = [
        ("unified5h", q.unified_5h, q.unified_5h_reset),
        ("unified7d", q.unified_7d, q.unified_7d_reset),
        ("unified7dFable", q.unified_7d_fable, q.unified_7d_fable_reset),
        ("unified7dSonnet", q.unified_7d_sonnet, q.unified_7d_sonnet_reset),
    ];
    windows.into_iter().fold(0.0, |until, (bucket, used, reset)| match (used, reset) {
        (Some(used), Some(reset)) if used >= spent_at(bucket) && reset > now => f64::max(until, reset),
        _ => until,
    })
}

// ── The redeemer ─────────────────────────────────────────────

pub type StatusFn = Rc<dyn Fn(&AccountRef, Option<f64>) -> LocalBoxFuture<'static, Result<StatusRead, UsageError>>>;
/// Arguments: the account, the grant id, the request id, the timeout.
pub type ClaimFn = Rc<dyn Fn(&AccountRef, &str, &str, Option<f64>) -> LocalBoxFuture<'static, Result<ClaimVerdict>>>;

#[derive(Default)]
pub struct ClaudeRedeemerOptions {
    /// The shared config object: the fleet switch is read off it per refusal, so a toggle applies at once.
    pub config: Option<LiveConfig>,
    pub status_fn: Option<StatusFn>,
    pub claim_fn: Option<ClaimFn>,
    pub now: Option<NowFn>,
    pub log: Option<LogFn>,
    /// The total budget of one attempt.
    pub timeout_ms: Option<f64>,
}

/// What an attempt answers. `redeemed` is the one field a caller must read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeRedeemResult {
    pub redeemed: bool,
    pub reason: String,
    /// No verdict was read: the grant may have been spent.
    pub uncertain: bool,
    /// Nothing was spent because an account can serve after all.
    pub available: bool,
    pub account: Option<String>,
    /// Upstream's verdict; the outer `None` when the claim was not answered or not sent.
    pub result: Option<Option<String>>,
    pub resets_left: Option<Option<i64>>,
    pub cleared: Option<Vec<String>>,
}

impl ClaudeRedeemResult {
    fn no(reason: impl Into<String>) -> Self {
        Self { reason: reason.into(), ..Self::default() }
    }

    fn not(name: &str, reason: impl Into<String>) -> Self {
        Self { account: Some(name.to_string()), ..Self::no(reason) }
    }
}

#[derive(Clone, Default)]
struct RedeemState {
    cooldown_until: f64,
    /// The passes that depend on the refused request's model, by `model_key`: when the account may be asked again for
    /// such a request.
    declined: IndexMap<String, f64>,
    request_ids: IndexMap<String, String>,
}

/// An attempt's answer, and the account it is about when it is about one.
type Outcome = (ClaudeRedeemResult, Option<AccountRef>);

#[derive(Clone)]
struct Flight {
    done: Shared<LocalBoxFuture<'static, Outcome>>,
    model: Option<String>,
    key: String,
}

struct ClearFlight(Rc<ClaudeResetRedeemer>);

impl Drop for ClearFlight {
    fn drop(&mut self) {
        self.0.in_flight.replace(None);
    }
}

pub struct ClaudeResetRedeemer {
    pool: Rc<dyn RedeemPool>,
    config: Option<LiveConfig>,
    pub status_fn: RefCell<StatusFn>,
    pub claim_fn: RefCell<ClaimFn>,
    pub now: RefCell<NowFn>,
    pub log: LogFn,
    pub timeout_ms: f64,
    state: AccountMap<RedeemState>,
    in_flight: RefCell<Option<Flight>>,
    /// The reset actions hold this across the fresh read and the manual claim.
    pub manual_in_flight: Cell<bool>,
    pub fleet_hold_started_at: Cell<Option<f64>>,
    /// The latest fleet hold this process armed.
    held_until: Cell<f64>,
}

impl ClaudeResetRedeemer {
    pub fn new(pool: Rc<dyn RedeemPool>, options: ClaudeRedeemerOptions) -> Rc<Self> {
        let status_fn = options.status_fn.unwrap_or_else(|| Rc::new(fetch_claude_reset_status));
        let claim_fn = options.claim_fn.unwrap_or_else(|| Rc::new(claim_claude_reset));
        Rc::new(Self {
            pool,
            config: options.config,
            status_fn: RefCell::new(status_fn),
            claim_fn: RefCell::new(claim_fn),
            now: RefCell::new(options.now.unwrap_or_else(default_now)),
            log: options.log.unwrap_or_else(default_log),
            timeout_ms: options.timeout_ms.unwrap_or(CLAUDE_REDEEM_BUDGET_MS),
            state: AccountMap::default(),
            in_flight: RefCell::default(),
            manual_in_flight: Cell::new(false),
            fleet_hold_started_at: Cell::new(None),
            held_until: Cell::new(0.0),
        })
    }

    fn now(&self) -> f64 {
        let now = self.now.borrow().clone();
        now()
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// The fleet hold: armed by a reset that landed or may have, it stops the next refusal (and the rest of this
    /// one's walk) spending a sibling's reset on top of it. Kept on the saved quota of every Claude account, so a
    /// restart minutes after a claim that may have landed does not spend another; the latest any account carries
    /// holds them all, and so does the latest this process armed, when no listed account is stamped with it.
    pub fn fleet_hold_until(&self) -> f64 {
        let accounts = self.pool.accounts();
        let stamped = accounts.iter().filter_map(|a| a.borrow().quota.claude_reset_hold_until);
        stamped.filter(|held| held.is_finite()).fold(self.held_until.get(), f64::max)
    }

    pub(crate) fn hold_fleet(&self, until: f64) {
        let previous = self.fleet_hold_until();
        if until >= previous {
            self.fleet_hold_started_at.set(Some(self.now()));
        }
        // An account added during a longer hold has no stamp of it, and after a restart it may be the only one left.
        let fleet_until = previous.max(until);
        for account in self.pool.accounts() {
            if account.with(is_claude) {
                account.update(|a| a.quota.claude_reset_hold_until = Some(fleet_until));
            }
        }
        self.held_until.set(fleet_until);
    }

    /// Whether an automatic attempt is in flight.
    pub fn is_redeeming(&self) -> bool {
        self.in_flight.borrow().is_some()
    }

    /// Every status read, including auto-redeem and the re-read after a claim.
    pub fn read_status(
        self: &Rc<Self>,
        account: &AccountRef,
        timeout_ms: Option<f64>,
    ) -> LocalBoxFuture<'static, Result<StatusRead, UsageError>> {
        let status_fn = self.status_fn.borrow().clone();
        let reading = status_fn(account, timeout_ms);
        let (this, account) = (self.clone(), account.clone());
        async move {
            let read = reading.await;
            let value = match &read {
                Ok(read) => json!({"reset": read.reset.as_ref().map(ResetStatus::to_json)}),
                Err(e) => json!({"error": e.error, "status": e.status, "retryAt": optional(e.retry_at)}),
            };
            remember_reset_reading(&account, Provider::Anthropic, &value, this.now());
            read
        }
        .boxed_local()
    }

    fn with_state<T>(&self, account: &AccountRef, f: impl FnOnce(&mut RedeemState) -> T) -> T {
        self.state.entry(account, RedeemState::default, f)
    }

    fn cool(&self, account: &AccountRef, until: f64) {
        self.with_state(account, |s| s.cooldown_until = until);
    }

    /// What the parked verdict reads off a refused request's model: the weekly bucket that governs it, and its family
    /// only where that bucket is the shared weekly and some account has learned a scoped bucket for the family.
    /// Whether an account is parked for one such request says nothing about a request with another key. Bounded,
    /// unlike the model name a client sends.
    fn model_key(&self, model: Option<&str>) -> String {
        let bucket = self.pool.weekly_bucket_for(model);
        let family = model_family(model);
        let scoped = bucket == "unified7d"
            && family != "other"
            && self.pool.accounts().iter().any(|a| a.borrow().quota.scoped_weekly.contains_key(family));
        if scoped { format!("{bucket}:{family}") } else { bucket }
    }

    /// Refresh the account's token, never waiting longer for it than the attempt has left: a refresh takes no timeout
    /// of its own. One that lands late carries on in the background, and this attempt does not act on it.
    async fn fresh_token(&self, account: &AccountRef, deadline: f64) -> Option<String> {
        let left = deadline - self.now();
        if left <= 0.0 {
            return Some("ran out of the redeem budget".into());
        }
        let refreshed = self.pool.clone().ensure_token_fresh(account.index());
        match clock::with_timeout(left, refreshed).await {
            None => Some("ran out of the redeem budget refreshing the token".into()),
            Some(Err(err)) => Some(format!("token refresh failed ({})", safe_line(&err.message, 80))),
            Some(Ok(())) => None,
        }
    }

    /// The pool-dry entry point: every Claude account this request could use is out, so maybe spend ONE reset on one
    /// of `accounts`. `model` is the refused request's: it decides which weekly bucket governs.
    ///
    /// The checks and the joining of an attempt in flight happen at the call, not at the first poll.
    pub fn maybe_redeem_for_pool(
        self: &Rc<Self>,
        accounts: &[AccountRef],
        model: Option<&str>,
    ) -> LocalBoxFuture<'static, ClaudeRedeemResult> {
        let refuse = |reason: &str| std::future::ready(ClaudeRedeemResult::no(reason)).boxed_local();
        if !armed(self.config.as_ref()) {
            return refuse("auto-redeem is switched off");
        }
        if accounts.is_empty() {
            return refuse("no candidate accounts");
        }
        if self.manual_in_flight.get() {
            return refuse("a manual reset is in progress");
        }
        let model = model.filter(|m| !m.is_empty()).map(str::to_string);
        let accounts = accounts.to_vec();
        let flight = self.in_flight.borrow().clone();
        if let Some(flight) = flight {
            // Concurrent refusals with the same key are one decision about the fleet. This refusal's key has to match
            // the one the attempt started with, and the two have to match again once it has run: its reads can teach
            // the fleet the scoped bucket that sets two models apart. A refusal with another key waits for it instead;
            // attempts never overlap, so one dry pool costs one reset. An answer about one account serves only a
            // refusal that was offered that account.
            let keyed_alike = flight.key == self.model_key(model.as_deref());
            let this = self.clone();
            return async move {
                let (earlier, about) = flight.done.await;
                let same_key =
                    keyed_alike && this.model_key(flight.model.as_deref()) == this.model_key(model.as_deref());
                let offered = about.as_ref().is_some_and(|a| accounts.contains(a));
                let answers = if same_key { about.is_none() || offered } else { earlier.redeemed && offered };
                if answers {
                    return earlier;
                }
                this.maybe_redeem_for_pool(&accounts, model.as_deref()).await
            }
            .boxed_local();
        }
        let key = self.model_key(model.as_deref());
        let clear = ClearFlight(self.clone());
        let (this, asked) = (self.clone(), model.clone());
        let attempt = run_detached(
            async move {
                let _clear = clear;
                this.attempt(accounts, asked).await
            },
            || (ClaudeRedeemResult::no("the redeem attempt failed"), None),
        )
        .shared();
        self.in_flight.replace(Some(Flight { done: attempt.clone(), model, key }));
        attempt.map(|(result, _)| result).boxed_local()
    }

    async fn attempt(self: Rc<Self>, accounts: Vec<AccountRef>, model: Option<String>) -> Outcome {
        let model = model.as_deref();
        let now = self.now();
        if now < self.fleet_hold_until() {
            return (ClaudeRedeemResult::no("holding off after a recent Claude reset attempt"), None);
        }
        // An account another attempt has just re-read may serve this request now: the pool is not dry, so nothing is
        // spent and the server selects again.
        if let Some(serving) = accounts.iter().find(|a| self.pool.unavailable_reason(a, model).is_none()) {
            let result = ClaudeRedeemResult {
                available: true,
                account: Some(safe_line(&serving.name(), 64)),
                ..ClaudeRedeemResult::no("an account can serve the request after all")
            };
            return (result, Some(serving.clone()));
        }
        let deadline = now + self.timeout_ms;
        let key = self.model_key(model);
        // Ranked on the readings that bar each account for the refused model, each against the threshold selection
        // holds it to. Another family's window does not bar the model. With no model every window counts against its
        // own bucket's threshold.
        let governing = model.map(|m| self.pool.weekly_bucket_for(Some(m)));
        let until = |account: &AccountRef| {
            let thresholds: Vec<(&str, f64)> = ["unified5h", "unified7d", "unified7dFable", "unified7dSonnet"]
                .into_iter()
                .map(|bucket| {
                    let at = |b: &str| self.pool.threshold_for(b, account);
                    let threshold =
                        match &governing {
                            Some(governing) if bucket != "unified5h" => {
                                if bucket == "unified7d" || bucket == governing { at(governing) } else { f64::INFINITY }
                            }
                            _ => at(bucket),
                        };
                    (bucket, threshold)
                })
                .collect();
            account.with(|a| {
                blocked_until(a, now, |bucket| {
                    thresholds.iter().find(|(b, _)| *b == bucket).map_or(f64::INFINITY, |(_, t)| *t)
                })
            })
        };
        let mut candidates: Vec<(f64, AccountRef)> = accounts
            .iter()
            // Not a cordoned account: a reset there would buy new work it takes none of. Nor a long-lived one: its
            // token cannot claim, and a scope denial would read as "may have been spent" and hold every other account.
            .filter(|a| {
                a.with(|a| {
                    is_claude(a)
                        && a.org_uuid.as_deref().is_some_and(|o| !o.is_empty())
                        && !a.disabled
                        && !a.cordoned
                        && a.auto_redeem_reset
                        && !a.long_lived
                        && a.quota.reset_credits.as_ref().is_none_or(|c| c.available != 0.0)
                })
            })
            .filter(|a| {
                self.with_state(a, |s| now >= s.cooldown_until && now >= s.declined.get(&key).copied().unwrap_or(0.0))
            })
            .map(|a| (until(a), a.clone()))
            .collect();
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut reason = "no Claude account holds a usable reset".to_string();
        for (_, account) in candidates {
            if self.now() >= deadline {
                reason = "ran out of the redeem budget".into();
                break;
            }
            let result = self.redeem(&account, deadline, model).await;
            if result.redeemed || result.available {
                return (result, Some(account));
            }
            reason = result.reason;
            if self.now() < self.fleet_hold_until() {
                break;
            }
        }
        (ClaudeRedeemResult::no(reason), None)
    }

    /// Pass over an account that holds a usable reset, and say so. The cooldown set here is also what rate-limits the
    /// line. A pass that turns on the refused request's model is kept under its `key`.
    fn decline(&self, account: &AccountRef, until: f64, reason: &str, key: Option<&str>) -> ClaudeRedeemResult {
        let name = safe_line(&account.name(), 64);
        self.with_state(account, |s| match key {
            Some(key) => {
                s.declined.insert(key.to_string(), until);
            }
            None => s.cooldown_until = until,
        });
        self.log(&format!("[TeamRouter] Account \"{name}\": banked reset not redeemed: {}", safe_line(reason, 160)));
        ClaudeRedeemResult::not(&name, reason)
    }

    async fn redeem(self: &Rc<Self>, account: &AccountRef, deadline: f64, model: Option<&str>) -> ClaudeRedeemResult {
        let name = safe_line(&account.name(), 64);
        let now = self.now();
        if let Some(refused) = self.fresh_token(account, deadline).await {
            return ClaudeRedeemResult::not(&name, refused);
        }
        let left = (deadline - self.now()).max(1.0);
        let read = match self.read_status(account, Some(left)).await {
            Ok(read) => read,
            Err(failure) => {
                self.cool(account, now + DECLINED_COOLDOWN_MS);
                let reason = format!("could not read reset status ({})", failure.error);
                return ClaudeRedeemResult::not(&name, reason);
            }
        };
        // The status read carries the account's quota as of now, so the manager judges on that and not on a reading
        // that may have gone stale.
        if let Some(usage) = &read.usage
            && let Err(err) = self.pool.apply_usage_data(account.index(), usage)
        {
            return ClaudeRedeemResult::not(&name, err.message.clone());
        }
        // Taken after the read, which can teach the fleet a scoped bucket that gives the model a key of its own.
        let key = self.model_key(model);
        // Stale enough that it can serve this request after all: the pool is not dry.
        if self.pool.unavailable_reason(account, model).is_none() {
            return ClaudeRedeemResult {
                available: true,
                ..ClaudeRedeemResult::not(&name, "its fresh quota reading can serve the request")
            };
        }
        let status = match read.reset {
            Some(status) if status.eligible => status,
            refused => {
                self.cool(account, now + NOTHING_COOLDOWN_MS);
                let why = refused.and_then(|s| s.ineligible_reason).filter(|r| !r.is_empty());
                let why = why.map_or_else(String::new, |r| format!(" ({r})"));
                return ClaudeRedeemResult::not(&name, format!("not eligible for resets{why}"));
            }
        };
        if !status.grants.iter().any(|g| usable_grant(g, now)) {
            self.cool(account, now + NOTHING_COOLDOWN_MS);
            return ClaudeRedeemResult::not(&name, "holds no usable reset");
        }
        // What the proxy itself holds the account out on for this model, at its weekly switch threshold. A reset that
        // leaves one of those standing does not return the account to service whatever upstream reports.
        let buckets = match self.pool.weekly_parked_buckets(account, model) {
            Ok(buckets) => buckets.filter(|b| !b.is_empty()),
            Err(err) => return ClaudeRedeemResult::not(&name, err.message.clone()),
        };
        if let Some(unknown) = buckets.iter().flatten().find(|b| limit_for_bucket(b).is_none()) {
            let reason = format!("no reset is known to clear its {unknown} reading");
            return self.decline(account, now + DECLINED_COOLDOWN_MS, &reason, Some(&key));
        }
        let parked: Option<Vec<String>> =
            buckets.map(|b| b.iter().filter_map(|b| limit_for_bucket(b)).map(str::to_string).collect());
        let both = |limits: &[String]| {
            let mut all: Vec<String> = Vec::new();
            for limit in limits.iter().chain(&status.exhausted) {
                if !all.contains(limit) {
                    all.push(limit.clone());
                }
            }
            all
        };
        // What a grant has to clear, and the grants that may be spent on it.
        let mut wall = status.clone();
        let at_limit = status.at_limit && !status.exhausted.is_empty();
        // A grant is scarce and a 5-hour wall lifts on its own within hours: spend one only where a weekly limit
        // (`seven_day*`) is what turns the account away: upstream's, or the proxy's own threshold on a weekly reading.
        if !at_limit || !status.exhausted.iter().any(|limit| limit.starts_with("seven_day")) {
            // Upstream reports no weekly wall. Selection stops using an account at its switch threshold, so a busy
            // fleet never reaches one: an account parked by a WEEKLY threshold counts as walled by the limits behind
            // that reading, beside any upstream reports.
            let Some(limits) = &parked else {
                let reason = if at_limit {
                    "no weekly limit is exhausted"
                } else {
                    "not at a usage limit, nor held out of rotation by its weekly switch threshold"
                };
                return self.decline(account, now + DECLINED_COOLDOWN_MS, reason, Some(&key));
            };
            // Short of any upstream limit, a grant that says it needs one reached would answer `not_limited`.
            if !at_limit {
                wall.grants.retain(|g| g.use_requires_limit != Some(true));
            }
            if !wall.grants.iter().any(|g| usable_grant(g, now)) {
                let reason = "its reset can only be used at the upstream limit";
                return self.decline(account, now + DECLINED_COOLDOWN_MS, reason, None);
            }
            wall.exhausted = both(limits);
        } else if let Some(limits) = &parked {
            // At upstream's own weekly wall, a park the proxy holds as well (the shared weekly behind a Fable wall)
            // has to be cleared with it.
            wall.exhausted = both(limits);
        }
        // Spent on an account it would not return to service, a reset buys this request nothing, and it is gone.
        let Some(grant) = choose_auto_grant(Some(&wall), now) else {
            let covered =
                |limit: &&String| wall.grants.iter().any(|g| usable_grant(g, now) && g.clears.contains(*limit));
            let uncovered: Vec<String> = wall.exhausted.iter().filter(|l| !covered(l)).cloned().collect();
            let named = if uncovered.is_empty() { &wall.exhausted } else { &uncovered };
            let reason = format!("its reset does not clear {}", named.join(", "));
            let key = (parked.is_some()).then_some(key.as_str());
            return self.decline(account, now + DECLINED_COOLDOWN_MS, &reason, key);
        };
        // Upstream already says a claim now would answer `cooldown`: save the POST.
        if let Some(until) = status.cooldown_until.filter(|until| *until > now) {
            return self.decline(account, until, "upstream reports a reset cooldown", None);
        }
        // Removed while it was read: no request can be served from it any more.
        if !self.pool.is_listed(account) {
            return ClaudeRedeemResult::not(&name, "account is no longer listed");
        }
        let options = GrantOptions { deadline: Some(deadline), kind: Some(claude_grant_kind(&grant)), manual: false };
        self.redeem_grant(account, &grant.id, options).await
    }

    /// Shared claim execution. Manual callers validate fresh details first (reset_actions); auto callers keep all
    /// policy checks in `redeem`. Unread claims keep a separate replay key for each chosen grant.
    ///
    /// The claim is sent and its outcome recorded whether or not the returned future is polled.
    pub fn redeem_grant(
        self: &Rc<Self>,
        account: &AccountRef,
        grant_id: &str,
        options: GrantOptions,
    ) -> LocalBoxFuture<'static, ClaudeRedeemResult> {
        let GrantOptions { manual, deadline, kind } = options;
        let deadline = deadline.unwrap_or_else(|| self.now() + self.timeout_ms);
        if manual && self.in_flight.borrow().is_some() {
            let refused = ClaudeRedeemResult::no("an automatic reset is in progress");
            return std::future::ready(refused).boxed_local();
        }
        let name = safe_line(&account.name(), 64);
        let now = self.now();
        let request_id = self.with_state(account, |s| {
            s.request_ids.entry(grant_id.to_string()).or_insert_with(crypto::random_uuid).clone()
        });
        if manual {
            self.log(&format!("[TeamRouter] Manually redeeming a banked Claude reset on \"{name}\""));
        } else {
            let kind = match kind {
                Some("fable") => "Fable",
                Some(kind) => kind,
                None => "usage-limit",
            };
            self.log(&format!(
                "[TeamRouter] Redeeming a banked Claude {kind} reset on \"{name}\" — no Claude account can serve the request"
            ));
        }
        let claim_fn = self.claim_fn.borrow().clone();
        let claim = claim_fn(account, grant_id, &request_id, Some((deadline - self.now()).max(1.0)));
        let (this, account, grant_id) = (self.clone(), account.clone(), grant_id.to_string());
        let lost = ClaudeRedeemResult { uncertain: true, ..ClaudeRedeemResult::no("the reset request was lost") };
        run_detached(
            async move {
                let claimed = Claim { account, name, grant_id, manual, now, deadline };
                this.settle(claimed, claim.await).await
            },
            || lost,
        )
    }

    /// Record what a claim answered.
    async fn settle(self: Rc<Self>, claim: Claim, answer: Result<ClaimVerdict>) -> ClaudeRedeemResult {
        let Claim { account, name, grant_id, manual, now, deadline } = claim;
        let action = if manual { "Manual Claude reset" } else { "Claude reset" };
        let verdict = match answer {
            Ok(verdict) => verdict,
            Err(err) => {
                // No verdict, over a POST that may have spent the grant: keep the key for a replay, and stop anything
                // else spending in the meantime.
                let error = thrown(&err);
                self.cool(&account, now + UNKNOWN_HOLD_MS);
                self.hold_fleet(now + UNKNOWN_HOLD_MS);
                self.log(&format!(
                    "[TeamRouter] {action} on \"{name}\" got no verdict ({error}); it may have been spent, so the fleet holds off"
                ));
                let reason = format!("reset request failed ({error}); it may still have gone through");
                return ClaudeRedeemResult { uncertain: true, ..ClaudeRedeemResult::not(&name, reason) };
            }
        };
        self.with_state(&account, |s| s.request_ids.shift_remove(&grant_id));
        let result = verdict.result.clone();
        if matches!(result.as_deref(), Some("reset" | "already_used")) {
            self.cool(&account, now + SUCCESS_HOLD_MS);
            self.hold_fleet(now + SUCCESS_HOLD_MS);
            let cleared = verdict.cleared.join(", ");
            self.log(&format!(
                "[TeamRouter] {} a Claude usage-limit reset on \"{name}\" — cleared {}, {} left",
                if manual { "Manually redeemed" } else { "Redeemed" },
                if cleared.is_empty() { "its limits" } else { &cleared },
                verdict.resets_left.map_or_else(|| "?".into(), |n| n.to_string()),
            ));
            if self.reapply(&account, deadline).await.is_err() {
                self.log(&format!(
                    "[TeamRouter] Could not re-read Claude quota for \"{name}\" after the reset — it will be re-learned from traffic"
                ));
            }
            return ClaudeRedeemResult {
                redeemed: true,
                result: Some(result),
                resets_left: Some(verdict.resets_left),
                cleared: Some(verdict.cleared),
                ..ClaudeRedeemResult::not(
                    &name,
                    if manual { "manual redeem" } else { "no Claude account could serve the request" },
                )
            };
        }
        let until = match (result.as_deref(), verdict.cooldown_until) {
            (Some("cooldown"), Some(until)) if until != 0.0 => until,
            _ => now + DECLINED_COOLDOWN_MS,
        };
        self.cool(&account, until);
        let why = result.as_deref().filter(|r| !r.is_empty()).unwrap_or("no result");
        let why = match verdict.reason.as_deref().filter(|r| !r.is_empty()) {
            Some(reason) => format!("{why}: {reason}"),
            None => why.to_string(),
        };
        self.log(&format!("[TeamRouter] {action} on \"{name}\" declined upstream ({why}); nothing was spent"));
        ClaudeRedeemResult {
            result: Some(result),
            ..ClaudeRedeemResult::not(&name, format!("upstream declined ({why})"))
        }
    }

    /// Put the account back in service: drop any hold and any stored upstream `rejected` verdict (a quota re-read does
    /// not touch it), then re-read its quota. Never fabricates a reading.
    async fn reapply(self: &Rc<Self>, account: &AccountRef, deadline: f64) -> Result<()> {
        self.pool.clear_rate_limited(account.index());
        self.pool.clear_upstream_rejected(account.index());
        let read = self.read_status(account, Some((deadline - self.now()).max(1.0))).await;
        match read.ok().and_then(|r| r.usage) {
            Some(usage) => self.pool.apply_usage_data(account.index(), &usage),
            None => Ok(()),
        }
    }
}

/// The options of `redeem_grant`.
#[derive(Clone, Copy, Debug, Default)]
pub struct GrantOptions {
    pub manual: bool,
    /// The end of the attempt's budget; a full budget from now when `None`.
    pub deadline: Option<f64>,
    /// `claude_grant_kind` of the grant, for the log line.
    pub kind: Option<&'static str>,
}

/// A claim that was sent.
struct Claim {
    account: AccountRef,
    name: String,
    grant_id: String,
    manual: bool,
    now: f64,
    deadline: f64,
}

fn is_claude(account: &Account) -> bool {
    provider_of(account) == Provider::Anthropic
        && account.upstream.as_deref().is_none_or(str::is_empty)
        && account.kind == "oauth"
}

#[cfg(test)]
pub(crate) mod tests;
