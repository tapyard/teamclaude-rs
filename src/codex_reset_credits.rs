//! Spending Codex rate-limit reset credits (`src/codex-reset-credits.js`).
//!
//! OpenAI now and then grants a ChatGPT subscription a free "rate limit reset credit": redeeming one clears the
//! account's spent windows ahead of their own reset. The routes are not part of the public API. Three facts about
//! them shape what is below: the COUNT is already in `/wham/usage` (codex_usage.rs reads it); the detail rows state
//! times as ISO-8601 strings; and the consume endpoint answers HTTP 200 on failure as readily as on success, with its
//! verdict in a `code` field. A redemption cannot be undone.
//!
//! An account's credential goes to the provider that issued it and nowhere else. Everything from the POST to the
//! record of its outcome runs in a task of its own, so that a caller that gives up never takes the record along.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::abort::AbortSignal;
use crate::account_manager::{Account, AccountRef, AccountStatus};
use crate::account_routing::RoutingProxy;
use crate::claude_resets::{AccountMap, LogFn, NowFn, RedeemPool, armed, default_log, default_now, run_detached};
use crate::clock::{self, now_ms};
use crate::codex_reset_policy::{
    RedeemPolicy, RedeemRecord, Standing, auto_redeem_armed, auto_redeem_standing, by_exhaustion, daily_cap_verdict,
    min_days_reason, recent_redemptions, redeem_policy_from, redeemed_last_24h, reset_cohort, share_cap_verdict,
};
use crate::codex_usage::{CodexUsage, fetch_codex_usage};
use crate::config::LiveConfig;
use crate::crypto;
use crate::error::{Error, Result};
use crate::js::{self, date};
use crate::oauth::UsageError;
use crate::provider::{Provider, provider_of};
use crate::reset_readings::{remember_reset_reading, reset_retry_at};
use crate::safe_text::safe_line;
use crate::transport::Headers;
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};

pub const CODEX_RESET_CREDITS_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
pub const CODEX_RESET_CREDITS_CONSUME_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";

/// How close to expiry a credit must be for "use it or lose it" to override a pool that still has headroom.
pub const CREDIT_EXPIRY_WINDOW_MS: f64 = 3.0 * DAY_MS;
const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// How long a fetched list of credit rows is trusted: the only thing bounding how often a hot refusal loop touches
/// the detail endpoint before the policy has had a chance to say no.
const DETAIL_TTL_MS: f64 = 6.0 * 60.0 * 60.0 * 1000.0;

/// After an attempt that spent nothing, before this account may try again. An attempt whose verdict was never read
/// holds the whole fleet for the same span.
const RETRY_COOLDOWN_MS: f64 = 30.0 * 60.0 * 1000.0;

/// After an attempt that DID spend a credit, on the account and on the fleet alike. Longer on purpose: if the weekly
/// window still reads spent afterwards, the next refusal must not reach for a second credit.
const SUCCESS_COOLDOWN_MS: f64 = 6.0 * 60.0 * 60.0 * 1000.0;

/// How long the whole redemption may take (token refresh, detail read and consume TOGETHER): the refused request is
/// waiting on it, and a Codex client gives the response head 60s before it retries.
pub const REDEEM_BUDGET_MS: f64 = 10_000.0;

/// How often one account's unchanged "skipped" line is repeated.
const SKIP_LOG_INTERVAL_MS: f64 = 10.0 * 60.0 * 1000.0;

/// The weekly utilization at which the window counts as spent. Exactly 1, not the rotation threshold: a credit is
/// scarce and unrecoverable.
const WEEKLY_SPENT: f64 = 1.0;

// ── The wire ─────────────────────────────────────────────────

/// One credit of an account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResetCredit {
    pub id: String,
    /// `available`, `redeeming` or `redeemed`.
    pub status: Option<String>,
    pub supported_by_plan: bool,
    /// `None`: it does not expire.
    pub expires_at: Option<f64>,
    pub title: Option<String>,
}

impl ResetCredit {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "status": self.status,
            "supportedByPlan": self.supported_by_plan,
            "expiresAt": self.expires_at.map_or(Value::Null, js::value::number),
            "title": self.title,
        })
    }

    /// Back from the form a reading is remembered in.
    pub fn from_json(v: &Value) -> Self {
        let text = |key: &str| v[key].as_str().map(str::to_string);
        Self {
            id: text("id").unwrap_or_default(),
            status: text("status"),
            supported_by_plan: v["supportedByPlan"] != false,
            expires_at: v["expiresAt"].as_f64(),
            title: text("title"),
        }
    }
}

/// What a detail read says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CreditDetails {
    pub credits: Vec<ResetCredit>,
    /// The account's HOLDINGS, not the redeemable set.
    pub available_count: f64,
}

/// The answer to a consume. A declined one is an answer too: its reason is in `code`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConsumeVerdict {
    pub code: Option<String>,
    pub windows_reset: f64,
    pub credit: Option<ResetCredit>,
}

/// One detail row, `None` when it names no credit that could ever be redeemed.
fn credit_row(raw: &Value) -> Option<ResetCredit> {
    let id = raw["id"].as_str().map(js::trim).filter(|id| !id.is_empty())?;
    let expires = raw.get("expires_at").filter(|v| !v.is_null()).map(|v| date::parse(&js::string_of(v)));
    Some(ResetCredit {
        id: safe_line(id, 128),
        status: raw["status"].as_str().map(str::to_string),
        // A payload that predates the field degrades to usable: reading an absent field as "your plan cannot spend
        // this" would switch the whole feature off silently.
        supported_by_plan: raw["is_supported_by_plan"] != false,
        expires_at: expires.filter(|t| t.is_finite()),
        title: raw["title"].as_str().map(|t| safe_line(t, 64)),
    })
}

/// The parts of an account a call of these routes needs, `None` when it has no Codex identity.
fn identity(account: &AccountRef) -> Option<(Headers, Option<RoutingProxy>)> {
    let (credential, account_id, routing) =
        account.with(|a| (a.credential.clone(), a.account_id.clone(), a.routing.clone()));
    let account_id = account_id.filter(|id| !id.is_empty() && !credential.is_empty())?;
    let mut headers = Headers::new();
    headers.set("authorization", format!("Bearer {credential}"));
    headers.set("chatgpt-account-id", account_id);
    headers.set("accept", "application/json");
    Some((headers, routing))
}

fn message_of(err: &Error) -> String {
    if err.message.is_empty() { err.name.to_string() } else { err.message.clone() }
}

/// The account's credit rows, with the expiry dates the policy reasons about.
pub fn fetch_reset_credit_details(
    account: &AccountRef,
    timeout_ms: Option<f64>,
) -> LocalBoxFuture<'static, Result<CreditDetails, UsageError>> {
    let identity = identity(account);
    async move {
        let failed = |error: String| UsageError { error, status: None, retry_at: None };
        let Some((headers, routing)) = identity else {
            return Err(failed("missing Codex account identity".into()));
        };
        let options = UpstreamOptions {
            headers,
            signal: Some(AbortSignal::timeout(timeout_ms.unwrap_or(10_000.0))),
            routing,
            ..UpstreamOptions::default()
        };
        let res = proxy_fetch(CODEX_RESET_CREDITS_URL, options).await.map_err(|e| failed(message_of(&e)))?;
        if !res.ok() {
            let retry_at = reset_retry_at(&res.headers, now_ms());
            return Err(UsageError { error: format!("HTTP {}", res.status), status: Some(res.status), retry_at });
        }
        let data = res.json().await.map_err(|e| failed(message_of(&e)))?;
        let credits: Vec<ResetCredit> =
            data["credits"].as_array().into_iter().flatten().filter_map(credit_row).collect();
        let stated = data.get("available_count").map_or(f64::NAN, js::number_of);
        // Upstream's own count when it states one, else what the rows show.
        let shown = credits.iter().filter(|c| c.status.as_deref() == Some("available")).count() as f64;
        Ok(CreditDetails { available_count: if stated.is_finite() { stated } else { shown }, credits })
    }
    .boxed_local()
}

/// Spend one credit. The single irreversible call in this file.
///
/// `redeem_request_id` is an idempotency key: replaying it after a failure that may or may not have reached upstream
/// answers `already_redeemed` instead of spending a second credit. Without a `credit_id` the backend picks one. An
/// error is no verdict: a declined redemption is an `Ok` with its `code`.
pub fn consume_reset_credit(
    account: &AccountRef,
    credit_id: Option<&str>,
    redeem_request_id: &str,
    timeout_ms: Option<f64>,
) -> LocalBoxFuture<'static, Result<ConsumeVerdict>> {
    let identity = identity(account);
    let mut payload = json!({"redeem_request_id": redeem_request_id});
    if let Some(credit_id) = credit_id.filter(|id| !id.is_empty()) {
        payload["credit_id"] = credit_id.into();
    }
    let unnamed = redeem_request_id.is_empty();
    async move {
        let Some((mut headers, routing)) = identity else {
            return Err(Error::new("missing Codex account identity"));
        };
        if unnamed {
            return Err(Error::new("missing redeem request id"));
        }
        headers.set("content-type", "application/json");
        let options = UpstreamOptions {
            method: "POST".into(),
            headers,
            body: Some(js::stringify(&payload).into()),
            signal: Some(AbortSignal::timeout(timeout_ms.unwrap_or(20_000.0))),
            routing,
            ..UpstreamOptions::default()
        };
        let res = proxy_fetch(CODEX_RESET_CREDITS_CONSUME_URL, options).await?;
        // A declined redemption comes back 200, so a non-2xx means only that no verdict was reached.
        if !res.ok() {
            return Err(Error::new(format!("HTTP {}", res.status)).with_status(res.status));
        }
        let data = res.json().await?;
        let windows = data.get("windows_reset").map_or(f64::NAN, js::number_of);
        Ok(ConsumeVerdict {
            code: data["code"].as_str().map(|c| safe_line(c, 64)),
            windows_reset: if windows.is_finite() { windows } else { 0.0 },
            credit: credit_row(&data["credit"]),
        })
    }
    .boxed_local()
}

// ── The policy ───────────────────────────────────────────────

/// Is this account's weekly window actually spent? Read from the parsed quota: the 5-hour window comes back on its
/// own in hours and is explicitly NOT a trigger.
pub fn weekly_exhausted(account: &Account, now: f64) -> bool {
    let q = &account.quota;
    let Some(used) = q.unified_7d else { return false };
    // A reading whose window has already rolled over describes a week that is over.
    if q.unified_7d_reset.is_some_and(|reset| reset <= now) {
        return false;
    }
    used >= WEEKLY_SPENT
}

#[derive(Clone, Debug, PartialEq)]
pub struct Precondition {
    pub ok: bool,
    pub reason: String,
}

/// The checks that need no network. `auto_redeem_resets` is the FLEET switch, the only thing that arms anything; an
/// account's own setting only ever vetoes. `min_days_to_reset` is the floor on what a credit must buy, 0 for none.
pub fn redeem_preconditions(
    account: &Account,
    auto_redeem_resets: bool,
    min_days_to_reset: f64,
    now: f64,
) -> Precondition {
    let no = |reason: &str| Precondition { ok: false, reason: reason.into() };
    if provider_of(account) != Provider::Codex {
        return no("not a Codex account");
    }
    if !auto_redeem_resets {
        return no("auto-redeem is switched off");
    }
    if !account.auto_redeem_reset {
        return no("auto-redeem is switched off for this account");
    }
    if !weekly_exhausted(account, now) {
        return no("weekly window is not exhausted");
    }
    // After the exhaustion check: the floor is about what the credit would BUY.
    match min_days_reason(account, min_days_to_reset, now) {
        Some(floor) => Precondition { ok: false, reason: floor },
        None => Precondition { ok: true, reason: "weekly window is exhausted".into() },
    }
}

/// Soonest to expire first; a credit that never expires sorts last.
fn by_expiry(a: Option<f64>, b: Option<f64>) -> Ordering {
    a.unwrap_or(f64::INFINITY).total_cmp(&b.unwrap_or(f64::INFINITY))
}

/// The one credit worth spending, `None` when the list names none. The plan gate applies before any expiry reasoning.
pub fn redeemable_credit(credits: &[ResetCredit]) -> Option<ResetCredit> {
    let spendable = credits.iter().filter(|c| c.status.as_deref() == Some("available") && c.supported_by_plan);
    spendable.min_by(|a, b| by_expiry(a.expires_at, b.expires_at)).cloned()
}

/// The accounts worth asking, best first: those holding something redeemable, the soonest expiry first.
pub fn order_redeem_candidates(candidates: &[(AccountRef, Vec<ResetCredit>)]) -> Vec<(AccountRef, ResetCredit)> {
    let mut ordered: Vec<(AccountRef, ResetCredit)> = candidates
        .iter()
        .filter_map(|(account, credits)| redeemable_credit(credits).map(|credit| (account.clone(), credit)))
        .collect();
    ordered.sort_by(|a, b| by_expiry(a.1.expires_at, b.1.expires_at));
    ordered
}

#[derive(Clone, Debug, PartialEq)]
pub struct RedeemVerdict {
    pub redeem: bool,
    pub reason: String,
    pub credit_id: Option<String>,
}

/// Whether to spend one of this account's reset credits, and which one. Pure. `others_available` states for each
/// OTHER Codex account whether it can serve. Beyond the preconditions a redemption needs the rest of the pool to be
/// unavailable too, or the credit to be about to expire.
pub fn should_redeem_reset(
    account: &Account,
    auto_redeem_resets: bool,
    min_days_to_reset: f64,
    others_available: &[bool],
    credits: &[ResetCredit],
    now: f64,
) -> RedeemVerdict {
    let no = |reason: String| RedeemVerdict { redeem: false, reason, credit_id: None };
    let pre = redeem_preconditions(account, auto_redeem_resets, min_days_to_reset, now);
    if !pre.ok {
        return no(pre.reason);
    }
    let Some(credit) = redeemable_credit(credits) else { return no("holds no redeemable credit".into()) };
    let yes = |reason: String| RedeemVerdict { redeem: true, reason, credit_id: Some(credit.id.clone()) };
    // No other Codex account left is true of an empty list, which is right: that one account out IS the pool dry.
    if others_available.iter().all(|available| !available) {
        return yes("every other Codex account is unavailable".into());
    }
    match credit.expires_at {
        Some(expires) if expires - now <= CREDIT_EXPIRY_WINDOW_MS => {
            let days = js::round((expires - now) / DAY_MS).max(0.0);
            yes(format!("credit expires in ~{}d and this weekly is spent", js::to_string(days)))
        }
        _ => no("another Codex account can still serve".into()),
    }
}

// ── The redeemer ─────────────────────────────────────────────

pub type DetailsFn = Rc<dyn Fn(&AccountRef, Option<f64>) -> LocalBoxFuture<'static, Result<CreditDetails, UsageError>>>;
/// Arguments: the account, the chosen credit, the idempotency key, the timeout.
pub type ConsumeFn =
    Rc<dyn Fn(&AccountRef, Option<&str>, &str, Option<f64>) -> LocalBoxFuture<'static, Result<ConsumeVerdict>>>;
pub type UsageFn = Rc<dyn Fn(&AccountRef, f64) -> LocalBoxFuture<'static, Result<CodexUsage, UsageError>>>;

fn read_usage(account: &AccountRef, timeout_ms: f64) -> LocalBoxFuture<'static, Result<CodexUsage, UsageError>> {
    let (credential, account_id, routing) =
        account.with(|a| (a.credential.clone(), a.account_id.clone(), a.routing.clone()));
    async move {
        let read = fetch_codex_usage(&credential, account_id.as_deref(), routing.as_ref());
        clock::with_timeout(timeout_ms, read).await.unwrap_or_else(|| {
            Err(UsageError { error: Error::timeout().message.clone(), status: None, retry_at: None })
        })
    }
    .boxed_local()
}

#[derive(Default)]
pub struct CodexRedeemerOptions {
    /// The SHARED config object: the switch and the policy are read off it per refusal.
    pub config: Option<LiveConfig>,
    pub details_fn: Option<DetailsFn>,
    pub consume_fn: Option<ConsumeFn>,
    pub usage_fn: Option<UsageFn>,
    pub now: Option<NowFn>,
    pub log: Option<LogFn>,
    /// The TOTAL budget of one attempt, not a per-call timeout.
    pub timeout_ms: Option<f64>,
    pub detail_ttl_ms: Option<f64>,
}

/// What an attempt answers. `redeemed` is the one field a caller must read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RedeemResult {
    pub redeemed: bool,
    pub reason: String,
    /// No verdict was read: the credit may have been spent.
    pub uncertain: bool,
    /// Upstream's verdict; the outer `None` when the consume was not answered or not sent.
    pub code: Option<Option<String>>,
    pub windows_reset: Option<f64>,
}

impl RedeemResult {
    fn no(reason: impl Into<String>) -> Self {
        Self { reason: reason.into(), ..Self::default() }
    }
}

/// The options of `redeem_grant`.
#[derive(Clone, Debug, Default)]
pub struct CreditOptions {
    pub manual: bool,
    /// The end of the attempt's budget; a full budget from now when `None`.
    pub deadline: Option<f64>,
    /// For the log line; `manual redeem` when `None`.
    pub reason: Option<String>,
}

#[derive(Clone, Default)]
struct RedeemState {
    cooldown_until: f64,
    /// `None` when nothing is cached, which is not an empty list.
    credits: Option<Vec<ResetCredit>>,
    credits_at: f64,
    /// The key of the automatic attempt whose answer is not known.
    redeem_request_id: Option<String>,
    request_ids: IndexMap<String, String>,
    /// By key: the cohort the account was in when the request was sent.
    cohorts: IndexMap<String, Option<f64>>,
    skip_reason: Option<String>,
    skip_logged_at: f64,
}

type Flight = Shared<LocalBoxFuture<'static, RedeemResult>>;

struct ClearFlight(Rc<ResetCreditRedeemer>);

impl Drop for ClearFlight {
    fn drop(&mut self) {
        self.0.in_flight.replace(None);
    }
}

/// Turns the policy into the one action it authorises.
///
/// The way in is `maybe_redeem_for_pool`: selection refused a request because every Codex account it could have used
/// is out of quota. Concurrent refusals join one attempt. Those that arrive one after another are bounded by a
/// fleet-wide hold, armed the moment an attempt has spent a credit or may have, and read before the next attempt
/// reads anything at all: an account that never touched the endpoint is just as able to spend the second credit.
pub struct ResetCreditRedeemer {
    pool: Rc<dyn RedeemPool>,
    config: Option<LiveConfig>,
    pub details_fn: RefCell<DetailsFn>,
    pub consume_fn: RefCell<ConsumeFn>,
    pub usage_fn: RefCell<UsageFn>,
    pub now: RefCell<NowFn>,
    pub log: LogFn,
    pub timeout_ms: f64,
    pub detail_ttl_ms: f64,
    /// Keyed by the account object; purely transient, so it never reaches the saved quota or status.
    state: AccountMap<RedeemState>,
    in_flight: RefCell<Option<Flight>>,
    /// The reset actions hold this across the fresh read and the manual consume.
    pub manual_in_flight: Cell<bool>,
    pub fleet_hold_started_at: Cell<Option<f64>>,
    pub fleet_cooldown_until: Cell<f64>,
    /// The redemptions of the last week, newest last, manual ones too, for the caps. Transient: a restart forgets it.
    ledger: RefCell<Vec<RedeemRecord>>,
}

impl ResetCreditRedeemer {
    pub fn new(pool: Rc<dyn RedeemPool>, options: CodexRedeemerOptions) -> Rc<Self> {
        let details_fn = options.details_fn.unwrap_or_else(|| Rc::new(fetch_reset_credit_details));
        let consume_fn = options.consume_fn.unwrap_or_else(|| Rc::new(consume_reset_credit));
        let usage_fn = options.usage_fn.unwrap_or_else(|| Rc::new(read_usage));
        Rc::new(Self {
            pool,
            config: options.config,
            details_fn: RefCell::new(details_fn),
            consume_fn: RefCell::new(consume_fn),
            usage_fn: RefCell::new(usage_fn),
            now: RefCell::new(options.now.unwrap_or_else(default_now)),
            log: options.log.unwrap_or_else(default_log),
            timeout_ms: options.timeout_ms.unwrap_or(REDEEM_BUDGET_MS),
            detail_ttl_ms: options.detail_ttl_ms.unwrap_or(DETAIL_TTL_MS),
            state: AccountMap::default(),
            in_flight: RefCell::default(),
            manual_in_flight: Cell::new(false),
            fleet_hold_started_at: Cell::new(None),
            fleet_cooldown_until: Cell::new(0.0),
            ledger: RefCell::default(),
        })
    }

    fn now(&self) -> f64 {
        let now = self.now.borrow().clone();
        now()
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// The strategy knobs as the shared config states them right now.
    fn policy(&self) -> RedeemPolicy {
        self.config
            .as_ref()
            .map_or_else(|| redeem_policy_from(&Value::Null), |config| redeem_policy_from(&config.borrow()))
    }

    fn armed(&self) -> bool {
        armed(self.config.as_ref())
    }

    /// The accounts the automatic policy may spend on: what a reset cohort is counted over. A disabled, a cordoned and
    /// an errored account are never offered and stay so until the operator acts, so they are left out; a capped one
    /// stays counted, since its cap is read off its usage, which changes within the week.
    fn members(&self) -> Vec<AccountRef> {
        let armed = self.armed();
        let mut accounts = self.pool.accounts();
        accounts.retain(|account| {
            account
                .with(|a| auto_redeem_armed(a, armed) && !a.disabled && !a.cordoned && a.status != AccountStatus::Error)
        });
        accounts
    }

    fn with_state<T>(&self, account: &AccountRef, f: impl FnOnce(&mut RedeemState) -> T) -> T {
        self.state.entry(account, RedeemState::default, f)
    }

    fn cool(&self, account: &AccountRef, until: f64) {
        self.with_state(account, |s| s.cooldown_until = until);
    }

    /// One line per skipped account, throttled per account and per reason.
    fn log_skip(&self, account: &AccountRef, reason: &str, now: f64) {
        let repeated = self.with_state(account, |s| {
            if s.skip_reason.as_deref() == Some(reason) && now - s.skip_logged_at < SKIP_LOG_INTERVAL_MS {
                return true;
            }
            s.skip_reason = Some(reason.to_string());
            s.skip_logged_at = now;
            false
        });
        if !repeated {
            let name = safe_line(&account.name(), 64);
            self.log(&format!("[TeamClaude] Codex rate-limit reset on \"{name}\" skipped — {reason}"));
        }
    }

    /// The policy's view of one account for the status payload, `None` for one the policy never looks at.
    pub fn describe(&self, account: &AccountRef) -> Option<Standing> {
        let armed = self.armed();
        if account.with(provider_of) != Provider::Codex || !armed {
            return None;
        }
        let (members, policy, now) = (self.members(), self.policy(), self.now());
        Some(auto_redeem_standing(account, armed, &policy, &members, &self.ledger.borrow(), now))
    }

    /// The fleet-level policy block of the status payload.
    pub fn policy_status(&self) -> Value {
        let policy = self.policy();
        json!({
            "minDaysToReset": js::value::number(policy.min_days_to_reset),
            "maxShare": js::value::number(policy.max_share),
            "maxPerDay": js::value::number(policy.max_per_day),
            "redeemedLast24h": redeemed_last_24h(&self.ledger.borrow(), self.now()),
        })
    }

    /// Whether an automatic attempt is in flight.
    pub fn is_redeeming(&self) -> bool {
        self.in_flight.borrow().is_some()
    }

    /// Record real detail reads, not the cache hits of the automatic policy.
    pub fn read_details(
        self: &Rc<Self>,
        account: &AccountRef,
        timeout_ms: Option<f64>,
    ) -> LocalBoxFuture<'static, Result<CreditDetails, UsageError>> {
        let details_fn = self.details_fn.borrow().clone();
        let reading = details_fn(account, timeout_ms);
        let (this, account) = (self.clone(), account.clone());
        async move {
            let read = reading.await;
            let value = match &read {
                Ok(read) => json!({
                    "credits": read.credits.iter().map(ResetCredit::to_json).collect::<Vec<_>>(),
                    "availableCount": js::value::number(read.available_count),
                }),
                Err(e) => json!({
                    "error": e.error,
                    "status": e.status,
                    "retryAt": e.retry_at.map_or(Value::Null, js::value::number),
                }),
            };
            remember_reset_reading(&account, Provider::Codex, &value, this.now());
            read
        }
        .boxed_local()
    }

    /// Redeem a credit for ONE of `accounts`, chosen among them, if the policy allows it. The caller is the refusal
    /// selection produces when nothing can serve a request.
    pub fn maybe_redeem_for_pool(self: &Rc<Self>, accounts: &[AccountRef]) -> LocalBoxFuture<'static, RedeemResult> {
        let refuse = |reason: &str| std::future::ready(RedeemResult::no(reason)).boxed_local();
        if accounts.is_empty() {
            return refuse("no candidate accounts");
        }
        if self.manual_in_flight.get() {
            return refuse("a manual reset is in progress");
        }
        // A pool-dry refusal is a FLEET state: two refusals walking the same list could reach different accounts and
        // spend a credit on each.
        if let Some(flight) = self.in_flight.borrow().clone() {
            return flight.boxed_local();
        }
        let clear = ClearFlight(self.clone());
        let (this, accounts) = (self.clone(), accounts.to_vec());
        let attempt = run_detached(
            async move {
                let _clear = clear;
                this.attempt(accounts).await
            },
            || RedeemResult::no("the redeem attempt failed"),
        )
        .shared();
        self.in_flight.replace(Some(attempt.clone()));
        attempt.boxed_local()
    }

    async fn attempt(self: Rc<Self>, accounts: Vec<AccountRef>) -> RedeemResult {
        let now = self.now();
        // Before a single row is read: an attempt that has just spent a credit, or may have, speaks for the pool.
        if now < self.fleet_cooldown_until.get() {
            return RedeemResult::no("the pool is cooling down after a recent redemption attempt");
        }
        // ONE budget for the whole refusal: the client is waiting on the refusal, not on an account.
        let deadline = now + self.timeout_ms;
        let policy = self.policy();

        // Everything that costs nothing is asked before anything is fetched: the preconditions, then the caps.
        let mut askable = Vec::new();
        let mut reason = "no Codex account holds a credit worth spending".to_string();
        for account in &accounts {
            match self.precheck(account, now) {
                Some(why) => reason = why,
                None => askable.push(account.clone()),
            }
        }
        // The per-day cap is a fact about the fleet: asked once, said once.
        let daily = daily_cap_verdict(&self.ledger.borrow(), policy.max_per_day, now);
        if let (false, Some(why), Some(first)) = (daily.ok, &daily.reason, askable.first()) {
            self.log_skip(first, why, now);
            return RedeemResult::no(why.clone());
        }
        let members = if policy.max_share < 1.0 { self.members() } else { Vec::new() };
        let mut holders = Vec::new();
        for account in askable {
            let share = share_cap_verdict(&account, &members, &self.ledger.borrow(), policy.max_share, now);
            if let (false, Some(why)) = (share.ok, share.reason) {
                reason = why;
                self.log_skip(&account, &reason, now);
                continue;
            }
            match self.credits(&account, now, deadline).await {
                Ok(credits) => holders.push((account, credits)),
                Err(error) => {
                    self.cool(&account, now + RETRY_COOLDOWN_MS);
                    reason = format!("could not read reset credits ({error})");
                }
            }
        }

        // By the credit each would spend, soonest expiry first; under a share cap the cohort's slots go to the most
        // exhausted first, which is what the cap promises.
        let mut ordered = order_redeem_candidates(&holders);
        if policy.max_share < 1.0 {
            ordered.sort_by(|a, b| by_exhaustion(&a.0.borrow(), &b.0.borrow()));
        }
        for (account, _) in ordered {
            // An account the reads left in the error state serves nothing until it is signed in again.
            if account.borrow().status == AccountStatus::Error {
                reason = "went into the error state while its credits were read".into();
                self.log_skip(&account, &reason, now);
                continue;
            }
            // The share cap again, over the accounts as they stand now: a refresh token rejected during the reads
            // leaves the cohort smaller. Only while the fleet switch is on: switched off meanwhile, `members` is empty
            // and the cap would answer with its own reason where `decide` says that the switch is off.
            if policy.max_share < 1.0 && self.armed() {
                let members = self.members();
                let share = share_cap_verdict(&account, &members, &self.ledger.borrow(), policy.max_share, now);
                if let (false, Some(why)) = (share.ok, share.reason) {
                    reason = why;
                    self.log_skip(&account, &reason, now);
                    continue;
                }
            }
            let rows = holders.iter().find(|(a, _)| *a == account).map(|(_, rows)| rows.clone()).unwrap_or_default();
            let result = self.decide(&account, &rows, now, deadline).await;
            // A lost answer is returned as it came: it armed the fleet hold, so the walk would end here anyway.
            if result.redeemed || result.uncertain {
                return result;
            }
            reason = result.reason;
            // A fleet hold, or a budget with nothing left, ends the walk.
            if self.now() < self.fleet_cooldown_until.get() || self.time_left(deadline) <= 0.0 {
                break;
            }
        }
        RedeemResult::no(reason)
    }

    /// The checks before any decision that need nothing fetched: why the account is not a candidate at all.
    fn precheck(&self, account: &AccountRef, now: f64) -> Option<String> {
        let armed = self.armed();
        let min_days = self.policy().min_days_to_reset;
        let pre = account.with(|a| redeem_preconditions(a, armed, min_days, now));
        if !pre.ok {
            // The floor is a POLICY saying no to an account that could otherwise redeem, so it is the one logged.
            if account.with(|a| min_days_reason(a, min_days, now)).is_some_and(|floor| floor == pre.reason) {
                self.log_skip(account, &pre.reason, now);
            }
            return Some(pre.reason);
        }
        if now < self.with_state(account, |s| s.cooldown_until) {
            return Some("cooling down after a recent attempt".into());
        }
        // The HOLDINGS count of the usage probe: only ever a negative gate. An absent reading is not "none".
        if account.borrow().quota.reset_credits.as_ref().is_some_and(|c| c.available == 0.0) {
            return Some("holds no reset credits".into());
        }
        None
    }

    /// The policy, and the one action it authorises, for one account whose rows are in hand.
    async fn decide(
        self: &Rc<Self>,
        account: &AccountRef,
        credits: &[ResetCredit],
        now: f64,
        deadline: f64,
    ) -> RedeemResult {
        let armed = self.armed();
        let min_days = self.policy().min_days_to_reset;
        // Resolved through the manager, so that this and rotation cannot disagree. It is also what stops a second
        // credit moments after the first: the account that one returned to service can serve.
        let others: Vec<bool> = self
            .pool
            .accounts()
            .iter()
            .filter(|other| *other != account && other.with(provider_of) == Provider::Codex)
            .map(|other| self.pool.unavailable_reason(other, None).is_none())
            .collect();
        let verdict = account.with(|a| should_redeem_reset(a, armed, min_days, &others, credits, now));
        // A policy "no" arms no cooldown: it turns on pool state that can change within the minute.
        if !verdict.redeem {
            return RedeemResult::no(verdict.reason);
        }
        self.consume(account, verdict, now, deadline).await
    }

    fn time_left(&self, deadline: f64) -> f64 {
        deadline - self.now()
    }

    /// Refresh the account's token, never waiting longer for it than the attempt has left. One that lands late carries
    /// on in the background, and this attempt does not act on it: an irreversible call made for a client that has
    /// stopped waiting is the worst of both outcomes.
    async fn fresh_token(&self, account: &AccountRef, deadline: f64) -> Result<(), String> {
        let left = self.time_left(deadline);
        if left <= 0.0 {
            return Err("ran out of the redeem budget before refreshing the token".into());
        }
        let refreshed = self.pool.clone().ensure_token_fresh(account.index());
        match clock::with_timeout(left, refreshed).await {
            None => Err("ran out of the redeem budget refreshing the token".into()),
            Some(Err(err)) => Err(format!("token refresh failed ({})", safe_line(&err.message, 80))),
            Some(Ok(())) => Ok(()),
        }
    }

    /// The detail rows, from cache while they are fresh.
    async fn credits(
        self: &Rc<Self>,
        account: &AccountRef,
        now: f64,
        deadline: f64,
    ) -> Result<Vec<ResetCredit>, String> {
        let cached =
            self.with_state(account, |s| s.credits.clone().filter(|_| now - s.credits_at < self.detail_ttl_ms));
        if let Some(credits) = cached {
            return Ok(credits);
        }
        self.fresh_token(account, deadline).await?;
        let timeout_ms = self.time_left(deadline);
        if timeout_ms <= 0.0 {
            return Err("ran out of the redeem budget before reading the credit rows".into());
        }
        let read = self.read_details(account, Some(timeout_ms)).await.map_err(|e| e.error)?;
        self.with_state(account, |s| {
            s.credits = Some(read.credits.clone());
            s.credits_at = now;
        });
        Ok(read.credits)
    }

    async fn consume(
        self: &Rc<Self>,
        account: &AccountRef,
        verdict: RedeemVerdict,
        now: f64,
        deadline: f64,
    ) -> RedeemResult {
        let name = safe_line(&account.name(), 64);
        let fresh = self.fresh_token(account, deadline).await;
        let timeout_ms = if fresh.is_ok() { self.time_left(deadline) } else { 0.0 };
        if timeout_ms <= 0.0 {
            // Declined like any attempt that spent nothing: a cooldown, and no key minted for a request never made.
            let why = fresh.err().unwrap_or_else(|| "ran out of the redeem budget".into());
            self.cool(account, now + RETRY_COOLDOWN_MS);
            self.log(&format!("[TeamClaude] Codex rate-limit reset on \"{name}\" stopped before redeeming — {why}"));
            return RedeemResult::no(why);
        }
        // Removed while the attempt read it: a credit spent there serves nothing.
        if !self.pool.is_listed(account) {
            return RedeemResult::no("account is no longer listed");
        }
        let options = CreditOptions { manual: false, deadline: Some(deadline), reason: Some(verdict.reason) };
        self.redeem_grant(account, verdict.credit_id.as_deref(), options).await
    }

    /// Shared consume execution, after the caller has checked its policy or a fresh manual detail read. Each chosen
    /// credit keeps its own unread key.
    ///
    /// The consume is sent and its outcome recorded whether or not the returned future is polled.
    pub fn redeem_grant(
        self: &Rc<Self>,
        account: &AccountRef,
        credit_id: Option<&str>,
        options: CreditOptions,
    ) -> LocalBoxFuture<'static, RedeemResult> {
        let CreditOptions { manual, deadline, reason } = options;
        let reason = reason.unwrap_or_else(|| "manual redeem".into());
        let deadline = deadline.unwrap_or_else(|| self.now() + self.timeout_ms);
        if manual && self.in_flight.borrow().is_some() {
            let refused = RedeemResult::no("an automatic reset is in progress");
            return std::future::ready(refused).boxed_local();
        }
        let name = safe_line(&account.name(), 64);
        let now = self.now();
        let key = credit_id.unwrap_or("").to_string();
        // Read BEFORE the POST: a reset that lands moves this account's natural reset a week on, and the cohort the
        // caps charge is the one it is leaving. Kept with the key: a POST whose answer was lost may have landed.
        let cohort = account.with(reset_cohort);
        // The automatic attempt keeps its one key even if refreshed rows now name another credit. Manual choices
        // replay only their own.
        let request_id = self.with_state(account, |s| {
            let held = if manual { None } else { s.redeem_request_id.clone() };
            let id = held.or_else(|| s.request_ids.get(&key).cloned()).unwrap_or_else(crypto::random_uuid);
            if !manual {
                s.redeem_request_id = Some(id.clone());
            }
            s.request_ids.insert(key, id.clone());
            s.cohorts.entry(id.clone()).or_insert(cohort);
            id
        });
        self.log(&format!(
            "[TeamClaude] {} a free Codex rate-limit reset on \"{name}\" — {reason}",
            if manual { "Manually redeeming" } else { "Redeeming" }
        ));
        let consume_fn = self.consume_fn.borrow().clone();
        let timeout_ms = self.time_left(deadline).max(1.0);
        let consumed = consume_fn(account, credit_id, &request_id, Some(timeout_ms));
        let (this, account) = (self.clone(), account.clone());
        let lost = RedeemResult { uncertain: true, ..RedeemResult::no("the redeem request was lost") };
        run_detached(
            async move {
                let sent = Sent { account, name, request_id, manual, reason, now, deadline };
                this.settle(sent, consumed.await).await
            },
            || lost,
        )
    }

    /// Record what a consume answered.
    async fn settle(self: Rc<Self>, sent: Sent, answer: Result<ConsumeVerdict>) -> RedeemResult {
        let Sent { account, name, request_id, manual, reason, now, deadline } = sent;
        let action = if manual { "Manual Codex rate-limit reset" } else { "Codex rate-limit reset" };
        let verdict = match answer {
            Ok(verdict) => verdict,
            Err(err) => {
                // No verdict over an irreversible POST: keep its key and hold the fleet.
                let error = message_of(&err);
                self.cool(&account, now + RETRY_COOLDOWN_MS);
                self.hold_fleet(now + RETRY_COOLDOWN_MS);
                self.log(&format!(
                    "[TeamClaude] {action} failed on \"{name}\" — {}; it may still have been spent, so the pool holds off",
                    safe_line(&error, 120)
                ));
                let reason = format!("redeem failed ({error}); it may still have been spent");
                return RedeemResult { uncertain: true, ..RedeemResult::no(reason) };
            }
        };
        let cohort = self.with_state(&account, |s| {
            s.request_ids.retain(|_, id| *id != request_id);
            if s.redeem_request_id.as_deref() == Some(request_id.as_str()) {
                s.redeem_request_id = None;
            }
            // Whatever upstream decided, the list held describes a moment before it.
            s.credits = None;
            s.cohorts.shift_remove(&request_id).flatten()
        });
        let code = verdict.code.clone();
        // Our replay key answers for an earlier spend as well as a new one.
        if matches!(code.as_deref(), Some("reset" | "already_redeemed")) {
            self.cool(&account, now + SUCCESS_COOLDOWN_MS);
            self.hold_fleet(now + SUCCESS_COOLDOWN_MS);
            // A manual redemption is recorded too: it moved an account out of its cohort like any other.
            {
                let mut ledger = self.ledger.borrow_mut();
                let mut recent: Vec<RedeemRecord> = recent_redemptions(&ledger, now).into_iter().cloned().collect();
                recent.push(RedeemRecord { account: account.clone(), name: name.clone(), cohort, at: now, manual });
                *ledger = recent;
            }
            let windows = verdict.windows_reset;
            self.log(&format!(
                "[TeamClaude] {} a free Codex rate-limit reset on \"{name}\" — {} window(s) reset ({})",
                if manual { "Manually redeemed" } else { "Redeemed" },
                js::to_string(windows),
                code.as_deref().unwrap_or_default(),
            ));
            if self.refresh(&account, &name, deadline).await.is_err() {
                self.could_not_reread(&name);
            }
            return RedeemResult {
                redeemed: true,
                code: Some(code),
                windows_reset: Some(windows),
                ..RedeemResult::no(reason)
            };
        }
        self.cool(&account, now + RETRY_COOLDOWN_MS);
        let said = code.as_deref().filter(|c| !c.is_empty());
        self.log(&format!(
            "[TeamClaude] {action} declined on \"{name}\" — upstream said \"{}\", no credit spent",
            said.unwrap_or("nothing")
        ));
        let reason = format!("upstream declined ({})", said.unwrap_or("no code"));
        RedeemResult { code: Some(code), ..RedeemResult::no(reason) }
    }

    pub(crate) fn hold_fleet(&self, until: f64) {
        if until >= self.fleet_cooldown_until.get() {
            self.fleet_hold_started_at.set(Some(self.now()));
        }
        self.fleet_cooldown_until.set(self.fleet_cooldown_until.get().max(until));
    }

    fn could_not_reread(&self, name: &str) {
        self.log(&format!(
            "[TeamClaude] Could not re-read Codex quota for \"{name}\" after the reset — it will be re-learned from traffic"
        ));
    }

    /// Put the account back in service after a reset: drop the hold and re-read its quota, within the same budget.
    /// Nothing here fabricates a reading.
    async fn refresh(&self, account: &AccountRef, name: &str, deadline: f64) -> Result<()> {
        self.pool.clear_rate_limited(account.index());
        let timeout_ms = self.time_left(deadline);
        if timeout_ms <= 0.0 {
            self.log(&format!(
                "[TeamClaude] Out of time to re-read Codex quota for \"{name}\" after the reset — it will be re-learned from traffic"
            ));
            return Ok(());
        }
        let usage_fn = self.usage_fn.borrow().clone();
        match usage_fn(account, timeout_ms).await {
            Ok(usage) => self.pool.apply_codex_usage_data(account.index(), &usage),
            Err(_) => {
                self.could_not_reread(name);
                Ok(())
            }
        }
    }
}

/// A consume that was sent.
struct Sent {
    account: AccountRef,
    name: String,
    request_id: String,
    manual: bool,
    reason: String,
    now: f64,
    deadline: f64,
}

#[cfg(test)]
mod tests;
