//! Reading and spending resets for the panel and the control plane (`src/reset-actions.js`): details on demand, and
//! the redemption the operator chose. Manual choices ignore the automatic policy but share its replay keys and fleet
//! holds.

use std::cell::Cell;
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use serde_json::{Map, Value, json};

use crate::account_manager::{Account, AccountRef};
use crate::claude_resets::{
    AccountMap, ClaudeResetRedeemer, GrantOptions, NowFn, RedeemPool, ResetStatus, claude_grant_kind, default_now,
    run_detached,
};
use crate::codex_reset_credits::{CreditOptions, ResetCredit, ResetCreditRedeemer, weekly_exhausted};
use crate::js;
use crate::provider::{Provider, provider_of};
use crate::reset_readings::{RESET_CLAIM_TTL_MS, RESET_READ_FLOOR_MS, remember_reset_reading, reset_reading};
use crate::safe_text::safe_line;

fn optional(v: Option<f64>) -> Value {
    v.map_or(Value::Null, js::value::number)
}

/// One reset as the panel shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub id: String,
    /// `weekly`, `fable`, `session` or `codex`.
    pub kind: &'static str,
    pub label: Option<String>,
    pub resets_left: f64,
    pub resets_total: Option<f64>,
    pub clears: Vec<String>,
    pub ends_at: Option<f64>,
    pub next: bool,
    /// A hard block; warnings never prevent a manual claim.
    pub blocked: Option<String>,
    pub warnings: Vec<String>,
}

impl Grant {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "label": self.label,
            "resetsLeft": js::value::number(self.resets_left),
            "resetsTotal": optional(self.resets_total),
            "clears": self.clears,
            "endsAt": optional(self.ends_at),
            "next": self.next,
            "blocked": self.blocked,
            "warnings": self.warnings,
        })
    }
}

/// The resets of one account.
#[derive(Clone, Debug, PartialEq)]
pub struct ResetDetails {
    /// `claude` or `codex`.
    pub provider: &'static str,
    /// A failed panel read can keep cached grants.
    pub error: Option<String>,
    pub ineligible_reason: Option<String>,
    pub at_limit: Option<bool>,
    pub exhausted: Vec<String>,
    pub cooldown_until: Option<f64>,
    pub weekly_resets_at: Option<f64>,
    pub fleet_hold_until: Option<f64>,
    pub grants: Vec<Grant>,
    /// The last successful reading, epoch ms.
    pub seen_at: Option<f64>,
    /// The latest read failed; the grants are from an older one.
    pub stale: bool,
    /// Upstream's Retry-After, epoch ms.
    pub retry_at: Option<f64>,
}

impl ResetDetails {
    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "error": self.error,
            "ineligibleReason": self.ineligible_reason,
            "atLimit": self.at_limit,
            "exhausted": self.exhausted,
            "cooldownUntil": optional(self.cooldown_until),
            "weeklyResetsAt": optional(self.weekly_resets_at),
            "fleetHoldUntil": optional(self.fleet_hold_until),
            "grants": self.grants.iter().map(Grant::to_json).collect::<Vec<_>>(),
            "seenAt": optional(self.seen_at),
            "stale": self.stale,
            "retryAt": optional(self.retry_at),
        })
    }
}

/// What a manual redemption answers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ManualRedeemResult {
    pub redeemed: bool,
    /// No verdict was read; the reset may have been spent.
    pub uncertain: bool,
    /// One activity-log line, the account's name in it.
    pub message: String,
    /// Upstream's verdict: absent when nothing was sent, `Some(None)` when none was read.
    pub result: Option<Option<String>>,
    pub resets_left: Option<Option<i64>>,
    pub cleared: Option<Vec<String>>,
}

impl ManualRedeemResult {
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("redeemed".into(), self.redeemed.into());
        out.insert("uncertain".into(), self.uncertain.into());
        out.insert("message".into(), self.message.clone().into());
        if let Some(result) = &self.result {
            out.insert("result".into(), result.clone().into());
        }
        if let Some(left) = self.resets_left {
            out.insert("resetsLeft".into(), left.into());
        }
        if let Some(cleared) = &self.cleared {
            out.insert("cleared".into(), cleared.clone().into());
        }
        Value::Object(out)
    }
}

/// When the account was last read, and until when it is not to be read again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReadWindow {
    pub read_at: Option<f64>,
    pub until: f64,
}

/// Whether resets apply to the account at all: an OAuth Claude account (not a third-party backend) or a Codex one.
pub fn oauth_account(account: &Account) -> bool {
    let provider = provider_of(account);
    account.kind == "oauth"
        && (provider == Provider::Codex
            || (provider == Provider::Anthropic && account.upstream.as_deref().is_none_or(str::is_empty)))
}

/// A long-lived token does not carry the scope the reset read and the claim need, so neither is sent.
fn inference_only(account: &Account) -> bool {
    account.long_lived
}

fn account_block(account: &Account) -> Option<&'static str> {
    if !oauth_account(account) {
        return Some("not an OAuth Claude or Codex account");
    }
    if account.disabled {
        return Some("account is disabled");
    }
    if inference_only(account) {
        return Some("a long-lived token serves inference only and cannot read or redeem resets");
    }
    let claude = provider_of(account) == Provider::Anthropic;
    (claude && account.org_uuid.as_deref().is_none_or(str::is_empty)).then_some("missing Claude organization id")
}

fn readable(account: &AccountRef) -> bool {
    account.with(|a| oauth_account(a) && !inference_only(a))
}

fn codex_account(account: &AccountRef) -> bool {
    account.with(provider_of) == Provider::Codex
}

fn hold_warning(since: Option<f64>, until: Option<f64>, now: f64) -> Vec<String> {
    let Some(until) = until else { return Vec::new() };
    vec![match since {
        None => format!(
            "a reset landed or may have landed; hold {} min left",
            js::to_string(((until - now) / 60_000.0).ceil())
        ),
        Some(since) => format!(
            "a reset landed or may have landed {} min ago",
            js::to_string(((now - since) / 60_000.0).floor().max(0.0))
        ),
    }]
}

/// The reading of one account, as `details_for` takes it.
#[derive(Default)]
struct Read {
    reset: Option<Value>,
    credits: Option<Value>,
    error: Option<String>,
}

type PendingRead = Shared<LocalBoxFuture<'static, ResetDetails>>;

/// Clears the flags of a manual redemption however it ends.
struct Manual(Rc<ResetActions>, bool);

impl Manual {
    fn set(&self, on: bool) {
        let Manual(actions, codex) = self;
        actions.manual_in_flight.set(on);
        if *codex {
            actions.codex.manual_in_flight.set(on);
        } else {
            actions.claude.manual_in_flight.set(on);
        }
    }
}

impl Drop for Manual {
    fn drop(&mut self) {
        self.set(false);
    }
}

pub struct ResetActions {
    pool: Rc<dyn RedeemPool>,
    claude: Rc<ClaudeResetRedeemer>,
    codex: Rc<ResetCreditRedeemer>,
    now: NowFn,
    /// One operator action across both providers, its refresh and read included.
    manual_in_flight: Cell<bool>,
    /// One upstream read per account at a time: a panel reopened while its first read is pending shares it.
    pending_reads: AccountMap<Option<PendingRead>>,
}

pub fn create_reset_actions(
    pool: Rc<dyn RedeemPool>,
    claude_redeemer: Rc<ClaudeResetRedeemer>,
    codex_redeemer: Rc<ResetCreditRedeemer>,
    now: Option<NowFn>,
) -> Rc<ResetActions> {
    Rc::new(ResetActions {
        pool,
        claude: claude_redeemer,
        codex: codex_redeemer,
        now: now.unwrap_or_else(default_now),
        manual_in_flight: Cell::new(false),
        pending_reads: AccountMap::default(),
    })
}

impl ResetActions {
    fn hold_until_for(&self, account: &AccountRef) -> Option<f64> {
        let hold =
            if codex_account(account) { self.codex.fleet_cooldown_until.get() } else { self.claude.fleet_hold_until() };
        (hold.is_finite() && hold > (self.now)()).then_some(hold)
    }

    /// Time-sensitive blocks and fleet warnings are derived at display time, a cached reading included.
    fn details_for(&self, account: &AccountRef, read: &Read, seen_at: Option<f64>) -> ResetDetails {
        let at = (self.now)();
        let codex = codex_account(account);
        let fleet_hold_until = self.hold_until_for(account);
        let mut details = ResetDetails {
            provider: if codex { "codex" } else { "claude" },
            error: None,
            ineligible_reason: None,
            at_limit: None,
            exhausted: Vec::new(),
            cooldown_until: None,
            weekly_resets_at: None,
            fleet_hold_until,
            grants: Vec::new(),
            seen_at,
            stale: false,
            retry_at: None,
        };
        let blocked = account.with(account_block);
        if !readable(account) {
            details.error = blocked.map(str::to_string);
            return details;
        }
        let since =
            if codex { self.codex.fleet_hold_started_at.get() } else { self.claude.fleet_hold_started_at.get() };
        let held = hold_warning(since, fleet_hold_until, at);
        if let Some(error) = read.error.as_deref().filter(|e| !e.is_empty()) {
            details.error = Some(safe_line(error, 120));
            return details;
        }
        let blocked = blocked.map(str::to_string);
        if codex {
            let Some(credits) = read.credits.as_ref().and_then(Value::as_array) else {
                details.error = Some("could not read reset credits".into());
                return details;
            };
            let (spent, weekly_reset) =
                account.with(|a| (weekly_exhausted(a, at), a.quota.unified_7d_reset.filter(|r| r.is_finite())));
            details.at_limit = Some(spent);
            details.exhausted = if spent { vec!["weekly".into()] } else { Vec::new() };
            details.weekly_resets_at = weekly_reset;
            details.grants = credits
                .iter()
                .map(ResetCredit::from_json)
                .map(|credit| {
                    let status = credit.status.as_deref();
                    let own = if status != Some("available") {
                        let status = status.filter(|s| !s.is_empty()).unwrap_or("unavailable");
                        Some(format!("credit is {}", safe_line(status, 32)))
                    } else if !credit.supported_by_plan {
                        Some("not supported by this plan".into())
                    } else {
                        credit.expires_at.filter(|ends| *ends <= at).map(|_| "credit has expired".into())
                    };
                    let unspent = (!spent).then(|| "weekly window is not exhausted".to_string());
                    Grant {
                        kind: "codex",
                        label: credit.title,
                        resets_left: if status == Some("available") { 1.0 } else { 0.0 },
                        resets_total: None,
                        clears: Vec::new(),
                        ends_at: credit.expires_at,
                        next: false,
                        blocked: blocked.clone().or(own),
                        warnings: unspent.into_iter().chain(held.iter().cloned()).collect(),
                        id: credit.id,
                    }
                })
                .collect();
        } else {
            let Some(status) = read.reset.as_ref().and_then(ResetStatus::from_json) else {
                details.error = Some("could not read reset status".into());
                return details;
            };
            details.ineligible_reason = if status.eligible { None } else { status.ineligible_reason.clone() };
            details.at_limit = Some(status.at_limit);
            details.exhausted = status.exhausted.clone();
            details.cooldown_until = status.cooldown_until;
            details.weekly_resets_at = status.weekly_resets_at;
            let named = |reason: &Option<String>| {
                reason.as_deref().filter(|r| !r.is_empty()).map_or_else(String::new, |r| format!(" ({r})"))
            };
            details.grants = status
                .grants
                .iter()
                .map(|grant| {
                    let mut warnings = held.clone();
                    if !status.at_limit && grant.use_requires_limit != Some(false) {
                        warnings.push(
                            "not at a usage limit — upstream may still accept, and the reset is then spent".into(),
                        );
                    }
                    if !status.exhausted.iter().any(|limit| limit.starts_with("seven_day")) {
                        warnings.push("no weekly limit is exhausted".into());
                    }
                    let uncovered: Vec<&str> = status
                        .exhausted
                        .iter()
                        .filter(|limit| !grant.clears.contains(limit))
                        .map(String::as_str)
                        .collect();
                    if !uncovered.is_empty() {
                        warnings.push(format!("does not clear {}", safe_line(&uncovered.join(", "), 120)));
                    }
                    if status.cooldown_until.is_some_and(|until| until > at) {
                        warnings.push("upstream reports a reset cooldown".into());
                    }
                    let own = if !status.eligible {
                        Some(format!("not eligible for resets{}", named(&status.ineligible_reason)))
                    } else if grant.resets_left < 1.0 {
                        Some("no resets left".into())
                    } else if grant.paused {
                        Some("reset is paused".into())
                    } else if !grant.usable_now {
                        Some(format!("reset is not usable now{}", named(&grant.unavailable_reason)))
                    } else {
                        grant.ends_at.filter(|ends| *ends <= at).map(|_| "reset has expired".into())
                    };
                    Grant {
                        id: grant.id.clone(),
                        kind: claude_grant_kind(grant),
                        label: grant.label.clone(),
                        resets_left: grant.resets_left,
                        resets_total: grant.resets_total,
                        clears: grant.clears.clone(),
                        ends_at: grant.ends_at,
                        next: status.next_grant_id.as_deref() == Some(grant.id.as_str()),
                        blocked: blocked.clone().or(own),
                        warnings,
                    }
                })
                .collect();
        }
        details
    }

    /// The cached reading, with the local blocks and warnings of now.
    pub fn cached(&self, account: &AccountRef) -> Option<ResetDetails> {
        let reading = reset_reading(account)?;
        let read = Read { reset: reading.reset, credits: reading.credits, error: None };
        let details = self.details_for(account, &read, reading.seen_at);
        Some(ResetDetails {
            stale: reading.error.is_some() && reading.seen_at.is_some(),
            error: reading.error,
            retry_at: reading.retry_at,
            ..details
        })
    }

    pub fn read_window(&self, account: &AccountRef) -> ReadWindow {
        let reading = reset_reading(account).unwrap_or_default();
        let floor = reading.read_at.map_or(0.0, |at| at + RESET_READ_FLOOR_MS);
        ReadWindow { read_at: reading.read_at, until: floor.max(reading.retry_at.unwrap_or(0.0)) }
    }

    /// Attempt a fresh read.
    async fn read_fresh(&self, account: &AccountRef) -> ResetDetails {
        if !readable(account) {
            return self.details_for(account, &Read::default(), None);
        }
        // Judged on what this read said, never on what was remembered before it: an answer without grants must not
        // bring an earlier list back.
        let read = if codex_account(account) {
            self.codex.read_details(account, None).await.map(|read| Read {
                credits: Some(Value::Array(read.credits.iter().map(ResetCredit::to_json).collect())),
                ..Read::default()
            })
        } else {
            self.claude
                .read_status(account, None)
                .await
                .map(|read| Read { reset: read.reset.as_ref().map(ResetStatus::to_json), ..Read::default() })
        };
        match read {
            Ok(read) => {
                let seen_at = reset_reading(account).and_then(|r| r.seen_at);
                self.details_for(account, &read, seen_at)
            }
            Err(failure) => {
                let read = Read { error: Some(failure.error), ..Read::default() };
                self.details_for(account, &read, None)
            }
        }
    }

    /// A panel read: fresh, but a failure keeps the last successful grants.
    pub fn read(self: &Rc<Self>, account: &AccountRef) -> LocalBoxFuture<'static, ResetDetails> {
        if let Some(pending) = self.pending_reads.get(account).flatten() {
            return pending.boxed_local();
        }
        let (this, target) = (self.clone(), account.clone());
        // What a read that never finished answers.
        let lost = ResetDetails {
            error: Some("the reset read failed".into()),
            ..self.details_for(account, &Read::default(), None)
        };
        let pending = run_detached(
            async move {
                let details = this.read_once(&target).await;
                this.pending_reads.remove(&target);
                details
            },
            || lost,
        )
        .shared();
        let held = pending.clone();
        self.pending_reads.entry(account, || None, |slot| *slot = Some(held));
        pending.boxed_local()
    }

    async fn read_once(self: &Rc<Self>, account: &AccountRef) -> ResetDetails {
        if !self.pool.is_listed(account) {
            return ResetDetails {
                error: Some("account is no longer listed".into()),
                grants: Vec::new(),
                ..self.details_for(account, &Read::default(), None)
            };
        }
        if account.with(oauth_account)
            && let Err(err) = self.pool.clone().ensure_token_fresh(account.index()).await
        {
            let provider = if codex_account(account) { Provider::Codex } else { Provider::Anthropic };
            let error = format!("token refresh failed ({})", safe_line(&err.message, 80));
            remember_reset_reading(account, provider, &json!({"error": error}), (self.now)());
            if let Some(cached) = self.cached(account) {
                return cached;
            }
        }
        let details = self.read_fresh(account).await;
        self.cached(account).unwrap_or(details)
    }

    /// Spend the chosen grant. `refuse_while_held` declines while the fleet hold a recent claim armed is running: the
    /// panel shows the hold as a warning to the person confirming, but a caller with nobody to read it is refused, so
    /// that a request retried after a lost answer does not spend a second reset.
    ///
    /// The checks happen at the call, and the redemption goes on whether or not the returned future is polled.
    pub fn redeem(
        self: &Rc<Self>,
        account: &AccountRef,
        grant_id: &str,
        refuse_while_held: bool,
    ) -> LocalBoxFuture<'static, ManualRedeemResult> {
        let name = account.name();
        let name = safe_line(if name.is_empty() { "unknown account" } else { &name }, 64);
        let declined = |reason: &str| std::future::ready(decline(&name, reason)).boxed_local();
        if !self.pool.is_listed(account) {
            return declined("account is no longer listed");
        }
        if let Some(blocked) = account.with(account_block) {
            return declined(blocked);
        }
        if refuse_while_held && self.hold_until_for(account).is_some() {
            return declined(
                "a reset was spent, or may have been, within the last hour; read again, and send \"force\": true to spend another",
            );
        }
        let codex = codex_account(account);
        let (busy, automatic) = if codex {
            (self.codex.manual_in_flight.get(), self.codex.is_redeeming())
        } else {
            (self.claude.manual_in_flight.get(), self.claude.is_redeeming())
        };
        if self.manual_in_flight.get() || busy {
            return declined("a manual reset is in progress");
        }
        if automatic {
            return declined("an automatic reset is in progress");
        }
        let manual = Manual(self.clone(), codex);
        manual.set(true);
        let (this, account, grant_id) = (self.clone(), account.clone(), grant_id.to_string());
        let lost = ManualRedeemResult { uncertain: true, ..decline(&name, "the redemption was lost") };
        run_detached(
            async move {
                let _manual = manual;
                this.redeem_manually(&account, &grant_id, &name).await
            },
            || lost,
        )
    }

    async fn redeem_manually(self: &Rc<Self>, account: &AccountRef, grant_id: &str, name: &str) -> ManualRedeemResult {
        if let Err(err) = self.pool.clone().ensure_token_fresh(account.index()).await {
            return decline(name, &format!("token refresh failed ({})", safe_line(&err.message, 80)));
        }
        let mut details = self.read_fresh(account).await;
        // A manual Claude claim may fall back on a recent reading when the fresh read fails: upstream checks the claim.
        // A successful read that removes or blocks a grant stays authoritative.
        if let Some(error) = details.error.clone()
            && account.with(provider_of) == Provider::Anthropic
        {
            let fallback = self.cached(account);
            let at = (self.now)();
            let age = fallback.as_ref().and_then(|f| f.seen_at).map(|seen| at - seen);
            let retry_at = fallback.as_ref().and_then(|f| f.retry_at);
            let usable = fallback.filter(|f| {
                age.is_some_and(|age| (0.0..=RESET_CLAIM_TTL_MS).contains(&age))
                    && f.grants.iter().any(|g| g.id == grant_id && g.resets_left > 0.0 && g.blocked.is_none())
            });
            let (Some(fallback), Some(age)) = (usable, age) else {
                let until = match retry_at {
                    Some(retry_at) if retry_at > at => retry_at,
                    _ => (at + RESET_READ_FLOOR_MS).max(self.read_window(account).until),
                };
                return decline(
                    name,
                    &format!(
                        "could not read reset status ({error}) and no recent reading to fall back on — try again in {}s",
                        js::to_string(((until - at) / 1000.0).ceil())
                    ),
                );
            };
            let ago = if age < 60_000.0 {
                format!("{}s", js::to_string((age / 1000.0).floor()))
            } else {
                format!("{}m", js::to_string((age / 60_000.0).floor()))
            };
            (self.claude.log)(&format!(
                "[TeamRouter] Manual reset on \"{name}\": fresh reset read failed ({error}); claiming on the reading from {ago} ago — upstream checks the claim"
            ));
            details = ResetDetails { error: None, ..fallback };
        }
        if let Some(error) = details.error.as_deref().filter(|e| !e.is_empty()) {
            return decline(name, error);
        }
        let Some(grant) = details.grants.iter().find(|g| g.id == grant_id) else {
            return decline(name, "chosen reset is no longer listed");
        };
        if let Some(blocked) = account.with(account_block).map(str::to_string).or_else(|| grant.blocked.clone()) {
            return decline(name, &blocked);
        }
        // Asked again next to the claim: the refresh and the read above are where a removal lands, and the claim
        // cannot be undone.
        if !self.pool.is_listed(account) {
            return decline(name, "account is no longer listed");
        }
        let (redeemed, uncertain, reason, verdict, resets_left, cleared) = if codex_account(account) {
            let options = CreditOptions { manual: true, ..CreditOptions::default() };
            let r = self.codex.redeem_grant(account, Some(grant_id), options).await;
            (r.redeemed, r.uncertain, r.reason, r.code.flatten(), None, None)
        } else {
            let options = GrantOptions { manual: true, ..GrantOptions::default() };
            let r = self.claude.redeem_grant(account, grant_id, options).await;
            let success = r.redeemed;
            (
                r.redeemed,
                r.uncertain,
                r.reason,
                r.result.flatten(),
                r.resets_left.filter(|_| success),
                r.cleared.filter(|_| success),
            )
        };
        let message = if redeemed {
            let verdict = verdict.as_deref().filter(|v| !v.is_empty()).unwrap_or("reset");
            format!("Manually redeemed a {} reset on \"{name}\" ({verdict})", details.provider)
        } else {
            format!("Manual reset on \"{name}\": {reason}")
        };
        ManualRedeemResult {
            redeemed,
            uncertain,
            message: safe_line(&message, 320),
            result: Some(verdict),
            resets_left,
            cleared,
        }
    }
}

fn decline(name: &str, reason: &str) -> ManualRedeemResult {
    ManualRedeemResult {
        message: format!("Manual reset on \"{name}\": {}", safe_line(reason, 240)),
        ..ManualRedeemResult::default()
    }
}

#[cfg(test)]
mod tests;
