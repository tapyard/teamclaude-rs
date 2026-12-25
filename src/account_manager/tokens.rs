//! Token refresh, and accounts that come and go (`src/account-manager.js`, 7843–8440).
//!
//! A grant retires the refresh token it was made with the moment upstream answers. So a grant and the save of what it
//! returned run in a task of their own: a request that is dropped while it waits, because its client has left, never
//! takes them along.

use std::cell::Cell;
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use serde_json::Value;

use super::holds::step;
use super::{
    Account, AccountManager, AccountRef, AccountStatus, CREDENTIAL_REJECTED_COOLDOWNS_SECONDS, ErrorReason,
    PersistPending, RefreshFailure, RefreshInFlight, make_account, refresh_held_until,
};
use crate::account_pairing::TokenPool;
use crate::account_refusal::{AccountRefusal, is_refused};
use crate::account_routing::is_routing_failure;
use crate::clock::{self, now_ms};
use crate::config::{Write, WriteOutcome};
use crate::error::{Error, Result};
use crate::js::date::iso_string;
use crate::js::to_string;
use crate::oauth::{RefreshOptions, is_refresh_rejection, is_token_expired, is_token_expiring_soon};
use crate::provider::Provider;
use crate::refresh_token_expiry::{Tokens, expiry_after_replacement, login_command_for, with_family_expiry};
use crate::rollover::{Observation, new_observation, remap_held};
use crate::safe_text::safe_line;
use crate::{console_error, console_log};

/// How long after a refresh a forced one is suppressed. 401s come in bursts: every request on its way when the token
/// went bad brings one, and each would rotate the token family once more.
pub(super) const FORCED_REFRESH_FLOOR_MS: f64 = 10_000.0;
/// How long a 429 without a Retry-After holds an account's refreshes, and a kept 400/401/403 those of its token: long
/// enough that the 401 and the retry of one request do not ask again.
const REFRESH_HOLD_MS: f64 = 30_000.0;
/// How long a rotated token waits for its first save before it is published anyway, with the save pending.
pub const TOKEN_PUBLISH_WAIT_MS: f64 = 5_000.0;

/// Renews tokens at a provider's endpoint: the refresh token, and the account's proxy with what is left of a lock.
pub type RefreshFn = Rc<dyn Fn(String, RefreshOptions) -> LocalBoxFuture<'static, Result<Tokens>>>;

/// The refresh of one account, for a coordinator to call. It takes how long the grant may last, for a coordinator that
/// holds a lock which lapses.
pub type Refresh = Rc<dyn Fn(Option<f64>) -> LocalBoxFuture<'static, Result<Tokens>>>;

/// Wraps every token refresh, `(account, refresh, forced)`: `credential_sync.rs` takes it through a shared lock. It may
/// answer with a token another install renewed instead of calling `refresh`, or with `None`: the token is still good
/// and another install is renewing it, so nothing changes here.
pub type RefreshCoordinator = Rc<dyn Fn(AccountRef, Refresh, bool) -> LocalBoxFuture<'static, Result<Option<Tokens>>>>;

/// Saves a rotated token before the account uses it: the account, its new tokens, and the refresh token the grant was
/// made with. `TokenPersistence::persist`.
pub type TokenPersister = dyn Fn(&AccountRef, &Tokens, &str) -> Write;

/// Hears of changed tokens: the account's index, the tokens, and for a rotation the persister holds whether it is saved.
pub type TokenListener = dyn Fn(i64, &Tokens, Option<bool>);

pub(super) fn plain_refresh_coordinator() -> RefreshCoordinator {
    Rc::new(|_account, refresh, _forced| Box::pin(async move { refresh(None).await.map(Some) }))
}

/// Clears `refresh_in_flight` when the refresh ends, however it ends.
struct InFlight(AccountRef);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.update(|a| a.refresh_in_flight = None);
    }
}

fn shown(account: &AccountRef) -> String {
    safe_line(&account.name(), 64)
}

/// What an account holds, as the rules of `refresh_token_expiry.rs` read it.
fn held_tokens(a: &Account) -> Tokens {
    Tokens {
        access_token: Some(a.credential.clone()),
        refresh_token: a.refresh_token.clone(),
        expires_at: a.expires_at,
        refresh_token_expires_at: a.refresh_token_expires_at,
    }
}

fn how_written(outcome: WriteOutcome) -> &'static str {
    if outcome == WriteOutcome::CommittedUnlocked { " (written without the config lock)" } else { "" }
}

fn is_committed(outcome: WriteOutcome) -> bool {
    matches!(outcome, WriteOutcome::Committed | WriteOutcome::CommittedUnlocked)
}

impl AccountManager {
    /// Renew an OAuth account's token when it is about to expire, or in any case with `force` (after a 401). Calls that
    /// overlap share one refresh.
    ///
    /// The refresh is under way when this returns; the future only waits for it, and dropping it cancels nothing.
    pub fn ensure_token_fresh(self: &Rc<Self>, index: i64, force: bool) -> LocalBoxFuture<'static, ()> {
        match self.start_refresh(index, force) {
            Some(running) => running.boxed_local(),
            None => std::future::ready(()).boxed_local(),
        }
    }

    /// The refresh to wait for, `None` when there is none to make.
    fn start_refresh(self: &Rc<Self>, index: i64, force: bool) -> Option<RefreshInFlight> {
        let account = self.account(index)?;
        // A third-party backend's credential is another party's: Anthropic's token endpoint must never see it.
        let sent = account
            .with(|a| a.refresh_token.clone().filter(|t| !t.is_empty() && a.kind == "oauth" && a.upstream.is_none()))?;
        if self.token_is_dead(&account, &sent) {
            return None;
        }
        let (held_until, expires_at) = account.with(|a| (refresh_held_until(a), a.expires_at));
        if now_ms() < held_until {
            return None;
        }
        if force {
            // A 401 on a token minted moments ago is about its predecessor. Only a forced refresh reacts to an answer,
            // so only it can stampede.
            let last = account.borrow().last_refresh_at;
            if last.is_some_and(|at| now_ms() - at < self.forced_refresh_floor_ms) {
                return None;
            }
        } else {
            // The last rotation is not on disk yet: another one now would retire the token that write carries, for a
            // renewal that is minutes early.
            let unsaved = account.borrow().persist_pending.is_some();
            if !is_token_expiring_soon(expires_at) || (unsaved && !is_token_expired(expires_at)) {
                return None;
            }
        }
        if let Some(running) = account.borrow().refresh_in_flight.clone() {
            return Some(running);
        }
        if self.refreshes_closed.get() {
            return None;
        }
        console_log!("[TeamRouter] Refreshing token for account \"{}\"...", shown(&account));
        let manager = self.clone();
        let refreshed = account.clone();
        let task = tokio::task::spawn_local(async move {
            let _in_flight = InFlight(refreshed.clone());
            manager.refresh_account(&refreshed, sent, force).await;
        });
        let running = task.map(|_| ()).boxed_local().shared();
        account.update(|a| a.refresh_in_flight = Some(running.clone()));
        Some(running)
    }

    /// Whether upstream has already rejected this refresh token. Sending it again would only flood the endpoint, and
    /// some callers ask for every account whatever its status. By the token and not by the status, so that a new token
    /// lifts it by itself.
    ///
    /// The account must then also read as in need of a sign-in: a re-import can bring a new access token beside the same
    /// dead refresh token and set the status to active, and its next 401 would go to the client.
    fn token_is_dead(&self, account: &AccountRef, sent: &str) -> bool {
        if account.borrow().dead_refresh_token.as_deref() != Some(sent) {
            return false;
        }
        if account.borrow().status != AccountStatus::Error {
            // A hold keeps its own reason: the same refusal set both.
            let on_hold = account.with(|a| a.error_reason.as_ref().is_some_and(|r| r.code == "account_on_hold"));
            if on_hold {
                account.update(|a| a.status = AccountStatus::Error);
            } else {
                self.needs_login(account, "refresh_rejected", "its refresh token was already rejected", None);
            }
            console_error!(
                "[TeamRouter] Account \"{}\" still holds a rejected refresh token — run: teamrouter login",
                shown(account)
            );
        }
        true
    }

    /// One refresh, from the grant to the save. `sent` is the token it goes out with: another one may be installed while
    /// it runs, and what comes back is about `sent` alone.
    async fn refresh_account(self: Rc<Self>, account: &AccountRef, sent: String, force: bool) {
        if let Err(err) = self.renew(account, &sent, force).await {
            self.refresh_failed(account, &sent, &err);
        }
    }

    async fn renew(self: &Rc<Self>, account: &AccountRef, sent: &str, force: bool) -> Result<()> {
        // Whether the token endpoint itself answered: tokens a coordinator took from the store are not known good.
        let minted = Rc::new(Cell::new(false));
        let held_expiry = account.borrow().refresh_token_expires_at;
        let refresh: Refresh = {
            let (manager, account) = (self.clone(), account.clone());
            let (sent, minted) = (sent.to_string(), minted.clone());
            Rc::new(move |budget_ms| {
                let (codex, routing) = account.with(|a| (a.provider == Provider::Codex, a.routing.clone()));
                let grant = if codex { &manager.codex_refresh_fn } else { &manager.refresh_fn };
                // A refresh is the account's own traffic, so it goes by the account's own proxy.
                let grant = grant(sent.clone(), RefreshOptions { routing, budget_ms, ..RefreshOptions::default() });
                let minted = minted.clone();
                Box::pin(async move {
                    let tokens = grant.await?;
                    minted.set(true);
                    Ok(with_family_expiry(held_expiry, tokens, now_ms()))
                })
            })
        };
        let coordinator = self.refresh_coordinator.borrow().clone();
        let Some(mut tokens) = coordinator(account.clone(), refresh, force).await? else { return Ok(()) };
        // From here on by the account's present place: a removal may have renumbered the list meanwhile.
        if !self.holds(account) {
            console_log!(
                "[TeamRouter] Discarding refresh result for account \"{}\" — it was removed while the refresh was in flight",
                shown(account)
            );
            return Ok(());
        }
        let holds_sent = || account.borrow().refresh_token.as_deref() == Some(sent);
        if !holds_sent() {
            console_log!(
                "[TeamRouter] Discarding refresh result for account \"{}\" — its tokens were replaced while the refresh was in flight",
                shown(account)
            );
            return Ok(());
        }
        // The listeners save what they are given, so they are given the date the account will hold. A token from the
        // store is no rotation of ours and brings its own date or none.
        tokens.refresh_token_expires_at = account.with(|a| expiry_after_replacement(&held_tokens(a), &tokens));
        let name = shown(account);
        let Some(persist) = self.token_persister.get() else {
            self.publish_tokens(account, &tokens, minted.get());
            console_log!("[TeamRouter] Token refreshed for account \"{name}\"");
            self.tell_token_refresh(account, &tokens, None);
            return Ok(());
        };
        // Upstream has already retired `sent`, so the new pair goes to disk before anything uses it. A first attempt that
        // fails or takes too long publishes all the same, for availability.
        let write = persist(account, &tokens, sent);
        let first = clock::with_timeout(self.token_publish_wait_ms, write.first.clone()).await;
        let outcome = first.unwrap_or(WriteOutcome::Pending);
        if !self.holds(account) || !holds_sent() {
            console_log!("[TeamRouter] Discarding refresh result for \"{name}\" — replaced while it was being saved");
            return Ok(());
        }
        if outcome == WriteOutcome::Superseded {
            console_log!(
                "[TeamRouter] Discarding refresh result for \"{name}\" — the config holds a different credential"
            );
            self.tell_superseded(account);
            return Ok(());
        }
        self.publish_tokens(account, &tokens, minted.get());
        if is_committed(outcome) {
            console_log!("[TeamRouter] Token refreshed for account \"{name}\"");
            console_log!("[TeamRouter] Token persisted for \"{name}\"{}", how_written(outcome));
            self.tell_token_refresh(account, &tokens, Some(true));
            return Ok(());
        }
        console_log!("[TeamRouter] Token refreshed for account \"{name}\" (persistence pending)");
        let pending = PersistPending { generation: write.generation, settled: write.last.clone() };
        account.update(|a| a.persist_pending = Some(pending));
        let (manager, saved) = (self.clone(), account.clone());
        let kept = tokens.refresh_token.clone();
        tokio::task::spawn_local(async move {
            let outcome = write.last.await;
            manager.save_settled(&saved, write.generation, outcome, kept.as_deref());
        });
        self.tell_token_refresh(account, &tokens, Some(false));
        Ok(())
    }

    /// The save of a pair that was published before it reached the disk has ended. `kept` is the pair's refresh token.
    fn save_settled(&self, account: &AccountRef, generation: u64, outcome: WriteOutcome, kept: Option<&str>) {
        let name = shown(account);
        // Only its own generation clears the marker; a newer one owns it by now.
        let current = account.update(|a| {
            let current = a.persist_pending.as_ref().is_some_and(|p| p.generation == generation);
            if current {
                a.persist_pending = None;
            }
            current
        });
        if current && is_committed(outcome) {
            console_log!("[TeamRouter] Token persisted for \"{name}\"{}", how_written(outcome));
        }
        if outcome != WriteOutcome::Superseded || !self.holds(account) {
            return;
        }
        // Another credential was found on disk after the pair was published: the account takes that one, unless it has
        // moved on since.
        if current && account.borrow().refresh_token.as_deref() == kept {
            console_log!(
                "[TeamRouter] Discarding refresh result for \"{name}\" — the config holds a different credential (found after it was published)"
            );
            self.tell_superseded(account);
        } else {
            console_log!(
                "[TeamRouter] A late save for \"{name}\" found a different credential in the config; the account has moved on since, and keeps what it holds"
            );
        }
    }

    /// Only the token endpoint's word that the token is dead takes the account out for good. A failure of any other kind
    /// keeps the token and is tried again.
    fn refresh_failed(&self, account: &AccountRef, sent: &str, err: &Error) {
        let name = shown(account);
        console_error!("[TeamRouter] Token refresh failed for \"{name}\": {}", err.message);
        let holds_sent = account.borrow().refresh_token.as_deref() == Some(sent);
        let routing_failed = is_routing_failure(err);
        // Why, for the client whose request then fails. Not of a token replaced meanwhile, unless the failure leaves a
        // hold on the new one too.
        if holds_sent || err.status == Some(429) || routing_failed {
            let why = if err.message.is_empty() { err.name.as_ref() } else { err.message.as_str() };
            let failure = RefreshFailure { at: now_ms(), reason: safe_line(why, 300), status: err.status };
            account.update(|a| a.last_refresh_failure = Some(failure));
        }
        // The request that follows would fail on the same proxy.
        if routing_failed {
            self.mark_routing_failed(account.index(), None);
        }
        if err.status == Some(429) {
            let asked = err.extra.get("retryAfterMs").and_then(Value::as_f64).filter(|ms| ms.is_finite());
            let until = now_ms() + asked.unwrap_or(REFRESH_HOLD_MS);
            account.update(|a| {
                a.refresh_held_until = Some(until);
                // Every token's, whatever a kept refusal held.
                a.refresh_held_token = None;
            });
            console_error!(
                "[TeamRouter] Account \"{name}\": the token endpoint asked to wait (429); no refresh before {}",
                iso_string(until)
            );
        }
        if !is_refresh_rejection(err) {
            // A firewall's page, say. Every request and probe that picks the account would send the token to it again, so
            // this token, and no other, waits a little.
            if let Some(status @ (400 | 401 | 403)) = err.status {
                account.update(|a| {
                    a.refresh_held_until = Some(now_ms() + REFRESH_HOLD_MS);
                    a.refresh_held_token = Some(sent.into());
                });
                console_error!(
                    "[TeamRouter] Account \"{name}\": the refresh was refused ({status}) without naming the token, which is not taken for dead; not sending it again for {}s",
                    REFRESH_HOLD_MS / 1000.0
                );
            }
            return;
        }
        // The token that was sent, not the one the account holds now.
        account.update(|a| a.dead_refresh_token = Some(sent.into()));
        if !holds_sent {
            console_log!(
                "[TeamRouter] Account \"{name}\" received new tokens while its old refresh token was being rejected — keeping the new ones"
            );
            return;
        }
        if let Some(link) = err.extra.get("appealUrl").and_then(Value::as_str) {
            let detail = format!("Your account is on hold and can't use Claude Code. View details or appeal: {link}");
            let reason = self.needs_login(account, "account_on_hold", &detail, Some(link.into()));
            console_error!("[TeamRouter] Account \"{name}\": {}", reason.detail);
        } else {
            // The endpoint's reason tells an expired token from a revoked one, which need different follow-ups.
            let why = err.extra.get("oauthError").and_then(Value::as_str);
            let why = why.map_or_else(String::new, |why| format!(" {}", safe_line(why, 140)));
            let status = err.status.map_or_else(|| "undefined".into(), |s| s.to_string());
            let detail = format!("upstream rejected its refresh token ({status}{why})");
            self.needs_login(account, "refresh_rejected", &detail, None);
            console_error!(
                "[TeamRouter] Account \"{name}\" needs re-login (refresh token rejected) — run: teamrouter login"
            );
        }
        self.tell_account_error(account);
    }

    /// Install a rotated pair: from here on requests use it.
    fn publish_tokens(&self, account: &AccountRef, tokens: &Tokens, minted: bool) {
        account.update(|a| {
            a.credential = tokens.access_token.clone().unwrap_or_default();
            a.refresh_token = tokens.refresh_token.clone();
            a.expires_at = tokens.expires_at;
            a.refresh_token_expires_at = tokens.refresh_token_expires_at;
            a.last_refresh_at = Some(now_ms());
            a.dead_refresh_token = None;
            a.refresh_held_until = None;
            a.refresh_held_token = None;
            a.last_refresh_failure = None;
            // Before the listener runs: it is what lets the credential store take them.
            a.minted = minted;
        });
    }

    fn tell_token_refresh(&self, account: &AccountRef, tokens: &Tokens, persisted: Option<bool>) {
        if let Some(tell) = self.on_token_refresh.get() {
            tell(account.index(), tokens, persisted);
        }
    }

    fn tell_superseded(&self, account: &AccountRef) {
        if let Some(tell) = self.on_token_superseded.get() {
            tell(account);
        }
    }

    fn tell_account_error(&self, account: &AccountRef) {
        if let Some(tell) = self.on_account_error.get() {
            tell(account);
        }
    }

    /// Replace the refresh coordinator.
    pub fn set_refresh_coordinator(&self, coordinator: RefreshCoordinator) {
        self.refresh_coordinator.replace(coordinator);
    }

    /// Take an account out of rotation because upstream rejected its credential.
    ///
    /// An OAuth account goes into `error`, which a new sign-in or enabling it clears. An API key gets a hold, longer
    /// each time it is rejected again without a success in between: nothing else would ever ask for it again.
    /// `why` is one clause for the log.
    pub fn mark_credential_rejected(&self, index: i64, why: &str) {
        let Some(account) = self.account(index) else { return };
        if account.borrow().status == AccountStatus::Error {
            return;
        }
        let name = shown(&account);
        if account.borrow().kind == "oauth" {
            let reason = self.needs_login(&account, "credential_rejected", why, None);
            console_error!("[TeamRouter] Account \"{name}\" taken out of rotation: {why} — run: {}", reason.remedy);
            self.tell_account_error(&account);
            return;
        }
        let now = now_ms();
        // Requests that were on their way with the first bring the same news, not further rejections.
        if account.borrow().credential_rejected_until.is_some_and(|until| now < until) {
            return;
        }
        let (seconds, count) = account.update(|a| {
            a.credential_rejections += 1;
            let seconds = step(&CREDENTIAL_REJECTED_COOLDOWNS_SECONDS, a.credential_rejections);
            a.credential_rejected_until = Some(now + seconds * 1000.0);
            (seconds, a.credential_rejections)
        });
        let nth = if count > 1 { format!(", {count} in a row") } else { String::new() };
        console_error!(
            "[TeamRouter] Account \"{name}\" held out of rotation for {}s: {why}{nth} — it will be retried after that; if it keeps failing, check the key in the config",
            to_string(seconds)
        );
    }

    /// Put an account in `error` and keep the reason beside it, for whoever reads status. A refusal of the account itself
    /// stays: a dead token on top of it changes nothing the owner must do.
    fn needs_login(&self, account: &AccountRef, code: &str, detail: &str, link: Option<String>) -> ErrorReason {
        account.update(|a| {
            if let Some(reason) = a.error_reason.clone().filter(|_| is_refused(a)) {
                return reason;
            }
            let reason = ErrorReason {
                code: code.into(),
                detail: detail.into(),
                since: now_ms(),
                remedy: login_command_for(a).into(),
                link,
            };
            a.status = AccountStatus::Error;
            a.error_reason = Some(reason.clone());
            reason
        })
    }

    /// Take an account out of rotation over a refusal about the account itself. Its owner has to resolve it upstream and
    /// sign in again.
    pub fn mark_refused(&self, account: &AccountRef, refusal: &AccountRefusal) {
        // It replaces the error of a dead token, which a new sign-in alone would have fixed.
        if !self.holds(account) || is_refused(&account.borrow()) {
            return;
        }
        let reason = self.needs_login(account, &refusal.code, &refusal.message, refusal.link.clone());
        console_error!(
            "[TeamRouter] Account \"{}\" taken out of rotation: upstream refused it ({}): {} — once resolved, run: {}",
            shown(account),
            refusal.code,
            safe_line(&refusal.message, 300),
            reason.remedy
        );
    }

    /// Give an OAuth account tokens from elsewhere: a reload that found them changed on disk, or the credential store.
    /// A field that is not given stays as it is, except the expiry, which goes with the access token.
    pub fn update_account_tokens(&self, index: i64, tokens: &Tokens) {
        let Some(account) = self.account(index).filter(|a| a.borrow().kind == "oauth") else { return };
        let given = |token: &Option<String>| token.clone().filter(|t| !t.is_empty());
        let held = account.update(|a| {
            let access_token = given(&tokens.access_token);
            let mut refresh_token = given(&tokens.refresh_token);
            if a.long_lived {
                // It holds no refresh token, whatever arrives.
                refresh_token = None;
                a.refresh_token_expires_at = None;
            } else {
                a.refresh_token_expires_at = expiry_after_replacement(&held_tokens(a), tokens);
            }
            let expires_at = tokens.expires_at.filter(|at| *at != 0.0);
            if access_token.is_some() || expires_at.is_some() {
                a.expires_at = expires_at;
            }
            a.credential = access_token.unwrap_or_else(|| std::mem::take(&mut a.credential));
            a.refresh_token = refresh_token.or(a.refresh_token.take());
            a.minted = false;
            a.last_refresh_failure = None;
            // The new sign-in may be on a renewed plan; if not, the next profile read says so.
            a.subscription_lost = None;
            // Any error, a refusal included: a sign-in and a renewal made elsewhere arrive alike. An account upstream
            // still refuses costs one failed-over request.
            if a.status == AccountStatus::Error {
                a.status = AccountStatus::Active;
                a.rate_limited_until = None;
            }
            held_tokens(a)
        });
        console_log!("[TeamRouter] Updated tokens for account \"{}\"", shown(&account));
        // What the account holds now: the listener writes it onto the config row, and a missing field would blank it.
        self.tell_token_refresh(&account, &held, None);
    }

    /// Add an account while running; its index.
    pub fn add_account(&self, entry: &Value) -> i64 {
        let index = self.accounts.borrow().len() as i64;
        let account = make_account(entry, index, self.listener.as_ref());
        self.accounts.borrow_mut().push(AccountRef::new(account));
        index
    }

    /// Remove an account. Everything that names accounts by their place follows the shift, and the account itself is
    /// left at -1, so that work still holding it reaches nobody.
    pub fn remove_account(&self, index: i64) {
        let Some(removed) = self.account(index) else { return };
        let before = self.account(self.current_index.get());
        self.accounts.borrow_mut().remove(index as usize);
        if self.manual_account.borrow().as_ref() == Some(&removed) {
            self.manual_account.replace(None);
        }
        if let Some(tell) = self.on_account_removed.get() {
            tell(&removed);
        }
        for (i, account) in self.list().iter().enumerate() {
            account.update(|a| a.index = i as i64);
        }
        removed.update(|a| a.index = -1);
        let len = self.accounts.borrow().len() as i64;
        let current = self.current_index.get();
        if current >= len {
            self.current_index.set((len - 1).max(0));
        } else if current > index {
            self.current_index.set(current - 1);
        }
        let remap = |idx: i64| (idx != index).then(|| if idx > index { idx - 1 } else { idx });
        for cursors in [&self.route_pins, &self.route_cursors] {
            cursors.borrow_mut().retain(|_, idx| remap(*idx).map(|new| *idx = new).is_some());
        }
        // A cursor on the removed account is dropped, not handed to whoever slid into its place.
        self.provider_cursors.borrow_mut().retain(|_, idx| remap(*idx).map(|new| *idx = new).is_some());
        self.session_tracker.borrow_mut().remap_accounts(&remap);
        self.burn_rate_learner.borrow_mut().remap_accounts(&remap);
        self.outside_spend.borrow_mut().remap_accounts(&remap);
        self.concurrency_learner.borrow_mut().remap_accounts(&remap);
        self.remap_current_observation(&remap);
        // The cursor was left at a neighbour, with a reading that names nobody.
        let landed = self.account(self.current_index.get());
        let nameless = self.current_obs.borrow().clone().filter(|obs| obs.borrow().idx.is_none());
        if let (Some(landed), Some(obs)) = (landed, nameless)
            && Some(&landed) != before.as_ref()
        {
            self.first_sight_on(&obs, &landed);
        }
        // Its keys name accounts by place; they last a minute, and dropping them only makes a line come sooner.
        self.rollover_held_log_at.borrow_mut().clear();
    }

    /// Renumber the reading of the account traffic rests on. When that account is the removed one, the rolls the reading
    /// held for others move onto a fresh one, which is evidence about nobody.
    fn remap_current_observation(&self, remap: &dyn Fn(i64) -> Option<i64>) {
        let Some(obs) = self.current_obs.borrow_mut().take() else { return };
        let old = obs.borrow();
        let unescaped = remap_held(old.unescaped.as_deref(), remap);
        let next = match old.idx.and_then(remap) {
            Some(idx) => Observation { idx: Some(idx), unescaped, ..old.clone() },
            None if unescaped.is_some() => Observation { unescaped, ..new_observation() },
            None => return,
        };
        self.current_obs.replace(Some(Rc::new(next.into())));
    }
}

impl TokenPool for AccountManager {
    fn accounts(&self) -> Vec<AccountRef> {
        self.list()
    }

    fn add_account(&self, entry: &Value) {
        AccountManager::add_account(self, entry);
    }

    fn update_account_tokens(&self, index: i64, tokens: &Tokens) {
        AccountManager::update_account_tokens(self, index, tokens);
    }
}
