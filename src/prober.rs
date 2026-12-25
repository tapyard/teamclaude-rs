//! The background quota probe (`src/prober.js`), off unless `quotaProbeSeconds` is set.
//!
//! It reads the quota of idle accounts from endpoints that cost no message quota, so that their figures stay fresh
//! without rotating onto them. Beside the keep-warm scheduler it is the only thing here that calls upstream of its own
//! accord.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use futures_util::future::{LocalBoxFuture, join_all};
use serde_json::{Value, json};

use crate::account_manager::{Account, AccountCell, AccountManager, AccountRef, AccountStatus, BackendQuota};
use crate::account_routing::RoutingProxy;
use crate::backend_quota::{fetch_backend_quota, has_backend_quota};
use crate::claude_resets::parse_reset_status;
use crate::clock::{self, Timer, now_ms};
use crate::codex_usage::{CodexUsage, fetch_codex_usage};
use crate::config::LiveConfig;
use crate::console::{self, LineFn};
use crate::js::date::iso;
use crate::js::promise::{Promise, start};
use crate::js::value::number;
use crate::js::weak_map::WeakMap;
use crate::js::{round, string_of, to_string, truthy};
use crate::oauth::{Usage, UsageError, fetch_usage};
use crate::provider::Provider;
use crate::reset_readings::remember_reset_reading;

/// The longest interval. A timer takes a 32-bit delay, and an interval past that, meant as "practically never", would
/// probe in a tight loop.
pub const MAX_PROBE_INTERVAL_MS: f64 = 7.0 * 24.0 * 3_600_000.0;

/// How often an account's OAuth profile is read again once its plan is known: a plan that lapses shows there, and it
/// changes far more rarely than quota does.
pub const PROFILE_RECHECK_MS: f64 = 3_600_000.0;

fn clamp_interval(ms: f64) -> f64 {
    if ms > 0.0 { ms.min(MAX_PROBE_INTERVAL_MS) } else { 0.0 }
}

/// Where an account's quota is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// Anthropic's usage endpoint. Its address is fixed, so a third-party backend's key must never go there. A long-lived
    /// token cannot read it.
    Anthropic,
    Codex,
    /// A third-party backend that publishes a quota of its own.
    Backend,
}

fn source_of(a: &Account) -> Option<Source> {
    if a.credential.is_empty() {
        return None;
    }
    if has_backend_quota(a.upstream.as_deref()) {
        return Some(Source::Backend);
    }
    if a.kind != "oauth" || a.upstream.is_some() {
        return None;
    }
    match a.provider {
        Provider::Codex => a.account_id.as_ref().filter(|id| !id.is_empty()).map(|_| Source::Codex),
        Provider::Anthropic => (!a.long_lived).then_some(Source::Anthropic),
    }
}

/// Whether the probe has something to read for this account; any other reads `not-applicable`.
pub fn probe_applicable(account: &Account) -> bool {
    source_of(account).is_some()
}

/// Sees the raw usage payload: it carries handles that spend a reset, which never enter the reading.
pub type PayloadFn = Rc<dyn Fn(&Value)>;

/// Reads Anthropic's usage, with the access token and the account's own proxy.
pub type ProbeFn =
    Rc<dyn Fn(String, Option<RoutingProxy>, PayloadFn) -> LocalBoxFuture<'static, Result<Usage, UsageError>>>;
pub type CodexProbeFn = Rc<dyn Fn(AccountRef) -> LocalBoxFuture<'static, Result<CodexUsage, UsageError>>>;
/// Reads an OAuth profile: its fields, or `error` and `status` (`oauth::fetch_profile`).
pub type ProfileFn = Rc<dyn Fn(String, Option<RoutingProxy>) -> LocalBoxFuture<'static, Value>>;
pub type BackendFn = Rc<dyn Fn(AccountRef) -> LocalBoxFuture<'static, Option<Result<BackendQuota, String>>>>;
/// The reset status in a usage payload's `cedar_ember` block.
pub type ResetParser = Rc<dyn Fn(&Value) -> Value>;

pub struct ProberOptions {
    pub interval_ms: f64,
    pub probe_fn: ProbeFn,
    pub codex_probe_fn: CodexProbeFn,
    /// `None`: profiles are not read.
    pub profile_fn: Option<ProfileFn>,
    pub profile_interval_ms: f64,
    pub backend_fn: BackendFn,
    pub timeout_ms: f64,
    /// The shared config: `probeDisabledAccounts` is read from it in every cycle.
    pub config: Option<LiveConfig>,
    /// `claude_resets::parse_reset_status`, which tests replace.
    pub parse_resets: Option<ResetParser>,
    pub log: LineFn,
}

impl Default for ProberOptions {
    fn default() -> Self {
        Self {
            interval_ms: 0.0,
            probe_fn: Rc::new(|token, routing, on_payload| {
                Box::pin(async move { fetch_usage(&token, routing.as_ref(), Some(&*on_payload)).await })
            }),
            codex_probe_fn: Rc::new(|account| {
                Box::pin(async move {
                    let (token, id, routing) =
                        account.with(|a| (a.credential.clone(), a.account_id.clone(), a.routing.clone()));
                    fetch_codex_usage(&token, id.as_deref(), routing.as_ref()).await
                })
            }),
            profile_fn: None,
            profile_interval_ms: PROFILE_RECHECK_MS,
            backend_fn: Rc::new(|account| {
                Box::pin(async move {
                    let (upstream, token, routing) =
                        account.with(|a| (a.upstream.clone(), a.credential.clone(), a.routing.clone()));
                    fetch_backend_quota(upstream.as_deref(), &token, routing.as_ref()).await
                })
            }),
            timeout_ms: 10_000.0,
            config: None,
            parse_resets: Some(Rc::new(|block| {
                parse_reset_status(block).map_or(Value::Null, |status| status.to_json())
            })),
            // The console in force at each line: the TUI takes it over after this was built.
            log: Rc::new(|line| console::log(line)),
        }
    }
}

/// The last probe of an account, as status shows it.
#[derive(Clone, Debug, Default)]
struct Probed {
    status: &'static str,
    error: Option<String>,
    started_at: Option<f64>,
    finished_at: Option<f64>,
    duration_ms: Option<f64>,
}

/// How a cycle was asked for.
#[derive(Clone, Copy)]
struct Cycle {
    force_profile: bool,
    started_at: f64,
}

pub struct Prober {
    manager: Rc<AccountManager>,
    with: ProberOptions,
    interval_ms: Cell<f64>,
    /// By account: names are not unique.
    profile_read_at: RefCell<WeakMap<AccountCell, f64>>,
    timer: RefCell<Option<Timer>>,
    /// The cycle in flight, with the forced one queued behind it.
    run: RefCell<Option<Promise<()>>>,
    /// A forced probe was asked for while a cycle ran.
    force_queued: Cell<bool>,
    last_run_started_at: Cell<Option<f64>>,
    last_run_finished_at: Cell<Option<f64>>,
    next_run_at: Cell<Option<f64>>,
    account_status: RefCell<HashMap<String, Probed>>,
}

impl Prober {
    pub fn new(manager: Rc<AccountManager>, with: ProberOptions) -> Rc<Self> {
        let interval_ms = clamp_interval(with.interval_ms);
        Rc::new(Self {
            manager,
            with,
            interval_ms: Cell::new(interval_ms),
            profile_read_at: RefCell::default(),
            timer: RefCell::default(),
            run: RefCell::default(),
            force_queued: Cell::default(),
            last_run_started_at: Cell::default(),
            last_run_finished_at: Cell::default(),
            next_run_at: Cell::new((interval_ms > 0.0).then(|| now_ms() + interval_ms)),
            account_status: RefCell::default(),
        })
    }

    pub fn interval_ms(&self) -> f64 {
        self.interval_ms.get()
    }

    pub fn start(self: &Rc<Self>) {
        if self.interval_ms.get() > 0.0 {
            self.reschedule(self.interval_ms.get());
        }
    }

    /// Change the interval, 0 for off. Turning it on probes at once; a mere change does not.
    pub fn reschedule(self: &Rc<Self>, interval_ms: f64) {
        let timer = self.timer.take();
        let was_on = self.interval_ms.get() > 0.0 && timer.is_some();
        if let Some(timer) = timer {
            timer.clear();
        }
        let interval_ms = clamp_interval(interval_ms);
        self.interval_ms.set(interval_ms);
        if interval_ms > 0.0 {
            self.next_run_at.set(Some(now_ms() + interval_ms));
            if !was_on {
                self.probe_all(false);
            }
            let weak = Rc::downgrade(self);
            let timer = clock::set_interval(interval_ms, move || {
                if let Some(prober) = weak.upgrade() {
                    prober.probe_all(false);
                }
            });
            self.timer.replace(Some(timer));
            let seconds = to_string(round(interval_ms / 1000.0));
            (self.with.log)(&format!("[TeamClaude] Quota probe enabled (every {seconds}s)"));
        } else if was_on {
            self.next_run_at.set(None);
            (self.with.log)("[TeamClaude] Quota probe disabled");
        }
    }

    pub fn stop(&self) {
        if let Some(timer) = self.timer.take() {
            timer.clear();
        }
        self.next_run_at.set(None);
    }

    /// Probe every account once. While a cycle runs, another is skipped.
    ///
    /// `force_profile`, a probe somebody asked for, also reads each OAuth profile again whatever the hourly recheck says.
    /// It is not dropped behind a running cycle: one forced cycle follows it, and the caller waits for that one.
    pub fn probe_all(self: &Rc<Self>, force_profile: bool) -> Promise<()> {
        if let Some(run) = self.run.borrow().clone() {
            if !force_profile {
                return Promise::resolved(());
            }
            self.force_queued.set(true);
            return run;
        }
        let prober = self.clone();
        let run = start(async move {
            prober.cycle(force_profile).await;
            while prober.force_queued.replace(false) {
                prober.cycle(true).await;
            }
            prober.run.replace(None);
        });
        if run.result().is_none() {
            self.run.replace(Some(run.clone()));
        }
        run
    }

    async fn cycle(&self, force_profile: bool) {
        let started_at = now_ms();
        self.last_run_started_at.set(Some(started_at));
        let interval_ms = self.interval_ms.get();
        self.next_run_at.set((interval_ms > 0.0).then_some(started_at + interval_ms));
        let cycle = Cycle { force_profile, started_at };
        let probes: Vec<_> = self
            .manager
            .list()
            .into_iter()
            .filter(|account| self.is_probeable(&account.borrow()))
            .filter_map(|account| {
                let source = source_of(&account.borrow())?;
                Some(self.probe_account(account, source, cycle))
            })
            .collect();
        join_all(probes).await;
        self.last_run_finished_at.set(Some(now_ms()));
    }

    /// Only accounts in rotation: a probe forces a token refresh and sends the token upstream, and neither belongs to one
    /// the operator took out of service, or one whose refresh token was already rejected. `probeDisabledAccounts` lifts the
    /// first and only that. New tokens lift the others by themselves.
    fn is_probeable(&self, a: &Account) -> bool {
        let disabled_too = || {
            let config = self.with.config.as_ref();
            config.is_some_and(|c| c.borrow()["probeDisabledAccounts"] == Value::Bool(true))
        };
        let dead = a.dead_refresh_token.as_ref().filter(|t| !t.is_empty());
        let rejected = a.error_reason.as_ref().is_some_and(|r| r.code == "credential_rejected");
        !a.credential.is_empty()
            && (!a.disabled || disabled_too())
            && !(dead.is_some() && dead == a.refresh_token.as_ref())
            && !(a.status == AccountStatus::Error && rejected)
    }

    async fn probe_account(&self, account: AccountRef, source: Source, cycle: Cycle) {
        let started_at = now_ms();
        self.record(&account, |r| {
            r.status = "running";
            r.started_at = Some(started_at);
        });
        let (status, error) = match source {
            Source::Backend => self.probe_backend(&account).await,
            Source::Codex => self.probe_codex(&account).await,
            Source::Anthropic => self.probe_anthropic(&account, cycle).await,
        };
        let finished_at = now_ms();
        self.record(&account, |r| {
            *r = Probed {
                status,
                error,
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                duration_ms: Some(finished_at - started_at),
            };
        });
    }

    async fn probe_anthropic(&self, account: &AccountRef, cycle: Cycle) -> (&'static str, Option<String>) {
        let parse = self.with.parse_resets.clone();
        let reader = account.clone();
        let on_payload: PayloadFn = Rc::new(move |data| {
            if let Some(parse) = &parse {
                let reading = json!({"reset": parse(&data["cedar_ember"])});
                remember_reset_reading(&reader, Provider::Anthropic, &reading, now_ms());
            }
        });
        let read = || {
            let (token, routing) = account.with(|a| (a.credential.clone(), a.routing.clone()));
            clock::with_timeout(self.with.timeout_ms, (self.with.probe_fn)(token, routing, on_payload.clone()))
        };
        self.manager.ensure_token_fresh(account.index(), false).await;
        let mut usage = read().await;
        if matches!(&usage, Some(Err(err)) if err.status == Some(401)) {
            // Token rejected: refresh in any case, and once more.
            self.manager.ensure_token_fresh(account.index(), true).await;
            usage = read().await;
        }
        match usage {
            Some(Ok(usage)) => {
                self.manager.apply_usage_data(account.index(), &usage);
                let profile = self.read_profile(account, cycle).await;
                ("ok", profile.map(|error| format!("profile: {error}")))
            }
            Some(Err(err)) => {
                let read = json!({"error": err.error, "status": err.status, "retryAt": err.retry_at.map(number)});
                remember_reset_reading(account, Provider::Anthropic, &read, now_ms());
                // A refused read can be the lapsed plan itself, or a dead token answered 429 instead of 401; the profile
                // says.
                if !self.is_rejected(account, err.status.map(f64::from)) {
                    self.read_profile(account, cycle).await;
                }
                ("error", Some(err.error))
            }
            None => {
                let read = json!({"error": "probe timed out"});
                remember_reset_reading(account, Provider::Anthropic, &read, now_ms());
                ("timeout", Some("probe timed out".into()))
            }
        }
    }

    /// A 401 on a token with no refresh token behind it: the verdict a request routed to the account would reach, without
    /// waiting for one. An account that holds a refresh token is left to the refresh.
    fn is_rejected(&self, account: &AccountRef, status: Option<f64>) -> bool {
        let renewable = account.borrow().refresh_token.as_ref().is_some_and(|t| !t.is_empty());
        if status != Some(401.0) || renewable {
            return false;
        }
        let why = "upstream rejected its token (401) and it has no refresh token";
        self.manager.mark_credential_rejected(account.index(), why);
        true
    }

    /// Read the account's OAuth profile when it is due or the cycle forces it. The error of the read, `None` when it went
    /// well or was not due.
    ///
    /// A successful read is stamped with the start of the cycle, so that the time the usage read took does not push the next
    /// one an interval late. A failed one is not, and is tried again by the next cycle.
    async fn read_profile(&self, account: &AccountRef, cycle: Cycle) -> Option<String> {
        let read = self.with.profile_fn.as_ref()?;
        let stated = |tier: &Option<String>| tier.as_ref().is_some_and(|t| !t.is_empty());
        let plan_known = account.with(|a| {
            stated(&a.rate_limit_tier)
                || stated(&a.seat_tier)
                || a.has_claude_max.is_some()
                || a.has_claude_pro.is_some()
        });
        let read_at = self.profile_read_at.borrow().get(&account.downgrade()).copied();
        let recent = read_at.is_some_and(|at| cycle.started_at - at < self.with.profile_interval_ms);
        if !cycle.force_profile && plan_known && recent {
            return None;
        }
        let (token, routing) = account.with(|a| (a.credential.clone(), a.routing.clone()));
        let profile = clock::with_timeout(self.with.timeout_ms, read(token.clone(), routing)).await;
        let profile = profile.unwrap_or(Value::Null);
        // Replaced while the read was out: the answer is about the old token, and its 401 must not condemn the new one.
        if account.borrow().credential != token {
            return None;
        }
        let error = Some(&profile["error"]).filter(|e| truthy(e)).map(string_of);
        if self.is_rejected(account, profile["status"].as_f64()) {
            return error.or_else(|| Some("HTTP 401".into()));
        }
        if !truthy(&profile) {
            return Some("timed out".into());
        }
        if error.is_some() {
            return error;
        }
        self.profile_read_at.borrow_mut().set(account.downgrade(), cycle.started_at);
        self.manager.apply_profile_data(account.index(), &profile);
        None
    }

    async fn probe_codex(&self, account: &AccountRef) -> (&'static str, Option<String>) {
        let read = || clock::with_timeout(self.with.timeout_ms, (self.with.codex_probe_fn)(account.clone()));
        self.manager.ensure_token_fresh(account.index(), false).await;
        let mut usage = read().await;
        if matches!(&usage, Some(Err(err)) if err.status == Some(401)) {
            self.manager.ensure_token_fresh(account.index(), true).await;
            usage = read().await;
        }
        match usage {
            Some(Ok(usage)) => {
                self.manager.apply_codex_usage_data(account.index(), &usage);
                ("ok", None)
            }
            Some(Err(err)) => ("error", Some(err.error)),
            None => ("timeout", Some("probe timed out".into())),
        }
    }

    /// Read a third-party backend's own quota.
    async fn probe_backend(&self, account: &AccountRef) -> (&'static str, Option<String>) {
        match (self.with.backend_fn)(account.clone()).await {
            Some(Ok(reading)) => {
                self.manager.apply_backend_quota(account.index(), reading);
                ("ok", None)
            }
            Some(Err(why)) if !why.is_empty() => ("error", Some(why)),
            _ => ("error", Some("no reading".into())),
        }
    }

    pub fn get_status(&self) -> Value {
        let records = self.account_status.borrow();
        let time = |at: Option<f64>| at.and_then(iso);
        let accounts: Vec<Value> = self
            .manager
            .list()
            .iter()
            .map(|account| {
                let a = account.borrow();
                let last = records.get(&a.name).cloned().unwrap_or_default();
                let status = if last.status.is_empty() { "never" } else { last.status };
                json!({
                    "name": a.name,
                    "status": if probe_applicable(&a) { status } else { "not-applicable" },
                    "lastProbedAt": time(last.finished_at),
                    "startedAt": time(last.started_at),
                    "durationMs": last.duration_ms.map(number),
                    "error": last.error,
                })
            })
            .collect();
        json!({
            "enabled": self.interval_ms.get() > 0.0,
            "intervalSeconds": number(round(self.interval_ms.get() / 1000.0)),
            "running": self.run.borrow().is_some(),
            "lastRunStartedAt": time(self.last_run_started_at.get()),
            "lastRunFinishedAt": time(self.last_run_finished_at.get()),
            "nextRunAt": time(self.next_run_at.get()),
            "accounts": accounts,
        })
    }

    fn record(&self, account: &AccountRef, change: impl FnOnce(&mut Probed)) {
        change(self.account_status.borrow_mut().entry(account.name()).or_default());
    }
}

#[cfg(test)]
mod tests;
