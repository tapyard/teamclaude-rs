//! Choosing the account for a request (`src/account-manager.js`, 2246–2430 and 2622–3060: `getActiveAccount`,
//! `pickAlternate`, the exclusions, `_pickActiveAccount`, `_select`, `_selectUntagged`).
//!
//! A selection is one synchronous walk. The manager keeps one shared cursor, `current_index`; a request of a provider
//! that does not own it borrows it for the walk and hands it back, so that two fleets do not drag it back and forth.
//! What a request cannot use is expressed as exclusion, which everything downstream reads already.

use std::collections::HashSet;

use serde_json::Value;

use super::{AccountManager, AccountRef, AdvisorEligibility, advisor_eligibility_mode, top_priority, widened};
use crate::clock::now_ms;
use crate::console_log;
use crate::oauth::is_token_expired;
use crate::provider::{DEFAULT_PROVIDER, Provider, can_serve_provider, provider_of};
use crate::safe_text::safe_line;

/// What a request asks of selection.
#[derive(Clone, Debug, Default)]
pub struct SelectionRequest {
    /// Accounts this request has tried.
    pub exclude: HashSet<i64>,
    pub model: Option<String>,
    pub advisor_model: Option<String>,
    /// The pin key (session and conversation).
    pub session_id: Option<String>,
    pub provider: Provider,
    /// Open the accounts held back until the rest is dry (`afterResets`).
    pub reserve: bool,
}

/// What a selection decided.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub account: Option<AccountRef>,
    /// The account whose rollover this walk routed the request away from (`decision.rolledOff`). It was never tried
    /// upstream, so a later hop of the same request has to be told, or it would undo the move.
    pub rolled_off: Option<AccountRef>,
}

/// The last advisor request whose advisor model left part of the pool out, for status.
#[derive(Clone, Debug, PartialEq)]
pub struct AdvisorNarrowing {
    pub model: String,
    /// How many of the `of` accounts that could serve the request could serve its advisor too.
    pub eligible: usize,
    pub of: usize,
    pub at: f64,
}

/// What a walk asks of the accounts: the sample's `(exclude, model, advisorModel)`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Ask<'a> {
    pub exclude: Option<&'a HashSet<i64>>,
    pub model: Option<&'a str>,
    /// The advisor's model, where it filters the accounts.
    pub advisor: Option<&'a str>,
}

impl<'a> Ask<'a> {
    pub fn of(model: Option<&'a str>) -> Self {
        Self { model, ..Self::default() }
    }

    pub fn excluding(self, exclude: Option<&'a HashSet<i64>>) -> Self {
        Self { exclude, ..self }
    }

    pub fn without_advisor(self) -> Self {
        Self { advisor: None, ..self }
    }

    pub fn excludes(&self, account: &AccountRef) -> bool {
        self.exclude.is_some_and(|excluded| excluded.contains(&account.index()))
    }
}

/// How many accounts can serve a request (`of`), and how many of them its advisor's model too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AdvisorReach {
    pub eligible: usize,
    pub of: usize,
}

impl AdvisorReach {
    fn narrows(self) -> bool {
        self.eligible > 0 && self.eligible < self.of
    }
}

impl SelectionRequest {
    fn ask(&self) -> Ask<'_> {
        let given = |text: &'_ Option<String>| text.as_ref().is_some_and(|t| !t.is_empty());
        Ask {
            exclude: Some(&self.exclude),
            model: self.model.as_deref().filter(|_| given(&self.model)),
            advisor: self.advisor_model.as_deref().filter(|_| given(&self.advisor_model)),
        }
    }
}

/// What a selection borrows for as long as it runs: the provider everything it calls asks about, and the shared cursor
/// when that rests on another provider's account. Given back however the walk ends: one that panicked half-way (a hook,
/// the console of the TUI) would leave every later request to be judged as this provider's.
struct Walk<'a> {
    manager: &'a AccountManager,
    /// Where the shared cursor was, when this walk moves it to its own provider's.
    saved: Option<i64>,
}

impl Drop for Walk<'_> {
    fn drop(&mut self) {
        self.manager.selecting_provider.set(None);
        if let Some(saved) = self.saved {
            self.manager.current_index.set(saved);
        }
    }
}

impl AccountManager {
    /// `advisorEligibility`, at construction and on every reload.
    pub fn set_advisor_eligibility(&self, setting: &Value) {
        self.advisor_eligibility.set(advisor_eligibility_mode(setting));
    }

    /// The provider of the account at `index`; the default one's where there is none.
    pub(super) fn provider_at(&self, index: i64) -> Provider {
        self.account(index).map_or(DEFAULT_PROVIDER, |a| a.with(provider_of))
    }

    /// The accounts that can serve what is asked, in their order.
    pub(super) fn available(&self, ask: Ask<'_>) -> Vec<AccountRef> {
        let mut accounts = self.list();
        accounts.retain(|a| !ask.excludes(a) && self.is_available(a, ask.model, ask.advisor));
        accounts
    }

    /// Whether some account can serve what is asked and has a strictly better priority than `account`.
    pub(super) fn outranked(&self, account: &AccountRef, ask: Ask<'_>) -> bool {
        self.outranked_by_priority(account, ask).is_some()
    }

    // ── Exclusions ───────────────────────────────────────────

    /// The request's exclusions widened by every last-resort account (`afterResets`), unless the request may use them:
    /// the server opens the reserve once the rest of the pool is dry and a banked reset has had its chance.
    pub(super) fn exclude_reserve(&self, exclude: Option<&HashSet<i64>>, reserve: bool) -> Option<HashSet<i64>> {
        let accounts = self.accounts.borrow();
        let held = accounts.iter().map(|a| a.borrow()).filter(|a| !reserve && a.after_resets).map(|a| a.index);
        let held: Vec<i64> = held.collect();
        if held.is_empty() { exclude.cloned() } else { Some(widened(exclude, held)) }
    }

    /// The request's exclusions widened by every account that cannot serve the provider: a subscription belongs to one
    /// client, an API key serves any. `None` when nothing is excluded.
    pub(super) fn exclude_other_providers(
        &self,
        exclude: Option<&HashSet<i64>>,
        provider: Provider,
    ) -> Option<HashSet<i64>> {
        let mut excluded = exclude.cloned();
        for account in self.accounts.borrow().iter() {
            let account = account.borrow();
            if !can_serve_provider(&*account, provider) {
                excluded.get_or_insert_default().insert(account.index);
            }
        }
        excluded
    }

    /// The exclusions widened by the accounts whose cap bars the advisor's family, while another can still serve the
    /// request. Several paths set the advisor aside, and its call would then run on whichever account was chosen, past
    /// that account's cap. An account that has refused the advisor's family stays out in any case.
    pub(super) fn without_advisor_capped(&self, ask: Ask<'_>) -> Option<HashSet<i64>> {
        let same = ask.exclude.cloned();
        if ask.advisor.is_none() {
            return same;
        }
        let now = now_ms();
        let (mut held, mut capped, mut another) = (Vec::new(), Vec::new(), false);
        for account in self.list() {
            if ask.excludes(&account) {
                continue;
            }
            let advisor = self.advisor_on(&account.borrow(), ask.advisor);
            if advisor.is_some() && self.family_refused(&account, advisor, now) {
                held.push(account.index());
            } else if advisor.is_some() && self.family_cap_exceeded(&account, advisor).is_some() {
                capped.push(account.index());
            } else if self.is_available(&account, ask.model, None) {
                another = true;
            }
        }
        if another {
            held.append(&mut capped);
        }
        if held.is_empty() { same } else { Some(widened(ask.exclude, held)) }
    }

    /// The advisor model to hold accounts to, `None` where `prefer` sets it aside.
    ///
    /// A client declares the advisor tool on every request, used or not. Where only some of the accounts can serve the
    /// advisor too, `strict` confines all traffic to them and says so; `prefer` routes as though none was declared. It
    /// costs nothing where every candidate can serve it, and where none can is a case of the walk itself. `note` is for
    /// a first attempt: the exclusions of a retry describe that request and not the pool.
    fn advisor_for_selection<'a>(&self, ask: Ask<'a>, note: bool) -> Option<&'a str> {
        let advisor = ask.advisor?;
        let reach = self.advisor_reach(ask);
        let AdvisorReach { eligible, of } = reach;
        let prefer = self.advisor_eligibility.get() == AdvisorEligibility::Prefer;
        let now = now_ms();
        if note && reach.narrows() {
            let model = safe_line(advisor, 64);
            if now >= self.advisor_narrow_log_at.get() {
                self.advisor_narrow_log_at.set(now + 60_000.0);
                if prefer {
                    console_log!(
                        "[TeamClaude] Advisor model \"{model}\" is served by {eligible} of {of} accounts — advisorEligibility is \"prefer\", routing by request model only"
                    );
                } else {
                    console_log!(
                        "[TeamClaude] Advisor model \"{model}\" narrows selection to {eligible} of {of} accounts — set advisorEligibility to \"prefer\" to route by request model instead"
                    );
                }
            }
            self.advisor_narrowing.replace(Some(AdvisorNarrowing { model, eligible, of, at: now }));
        } else if note && eligible > 0 {
            self.advisor_narrowing.replace(None);
        }
        (!(reach.narrows() && prefer)).then_some(advisor)
    }

    pub(super) fn advisor_reach(&self, ask: Ask<'_>) -> AdvisorReach {
        let able = self.available(ask.without_advisor());
        let eligible = able.iter().filter(|a| self.is_available(a, ask.model, ask.advisor)).count();
        AdvisorReach { eligible, of: able.len() }
    }

    // ── Selection ────────────────────────────────────────────

    /// The account to serve a request, `None` when there is none.
    pub fn get_active_account(&self, request: &SelectionRequest) -> Option<AccountRef> {
        self.select(request).account
    }

    /// `get_active_account` with what the walk decided on the way.
    pub fn select(&self, request: &SelectionRequest) -> Selection {
        let ask = request.ask();
        let provider = request.provider;
        let saved = self.current_index.get();
        let borrowed = !self.accounts.borrow().is_empty() && self.provider_at(saved) != provider;
        let walk = Walk { manager: self, saved: borrowed.then_some(saved) };
        if borrowed {
            let own = self.provider_cursors.borrow().get(&provider).copied();
            if let Some(own) = own.filter(|own| self.account(*own).is_some_and(|a| a.with(provider_of) == provider)) {
                self.current_index.set(own);
            }
        }
        self.selecting_provider.set(Some(provider));

        let excluded = self.exclude_other_providers(ask.exclude, provider);
        let excluded = self.exclude_reserve(excluded.as_ref(), request.reserve);
        let uncapped = self.without_advisor_capped(ask.excluding(excluded.as_ref()));
        let ask = ask.excluding(uncapped.as_ref());
        // Settled once, for every path of the walk and for the key of the cursor below.
        let routed = Ask { advisor: self.advisor_for_selection(ask, request.exclude.is_empty()), ..ask };
        let session_id = request.session_id.as_deref().filter(|id| !id.is_empty());
        let selection = self.pick_active_account(routed, session_id);

        let walked = self.current_index.get();
        drop(walk);

        // Where this route sits now, whatever path chose it: the steady state never reaches the code that rotates, and
        // a cursor left unset would leave the next failover unpaced.
        if let Some(account) = &selection.account {
            let key = self.cursor_key(routed.model, routed.advisor, provider);
            self.route_cursors.borrow_mut().insert(key, account.index());
            // The provider's cursor takes the place where the walk left the slot, else the account that served, and
            // nothing when that is another provider's, as a shared key is.
            let rest = if self.provider_at(walked) == provider { walked } else { account.index() };
            if self.provider_at(rest) == provider {
                self.provider_cursors.borrow_mut().insert(provider, rest);
            }
        }
        self.settle_fallback(&selection, request);
        selection
    }

    /// End the extra-usage episodes this selection shows to be over. A pool with no opt-in and no episode pays nothing
    /// for it.
    fn settle_fallback(&self, selection: &Selection, request: &SelectionRequest) {
        let opted_in = || self.accounts.borrow().iter().any(|a| a.borrow().allow_extra_usage);
        if self.extra_usage.borrow().is_empty() && !opted_in() {
            return;
        }
        let model = request.ask().model;
        let scope = self.cursor_key(model, None, request.provider);
        let account = selection.account.as_ref();
        let episodes: Vec<(AccountRef, bool)> = self
            .extra_usage
            .borrow()
            .get(&scope)
            .map(|episodes| episodes.iter().map(|e| (e.account.clone(), e.preferred)).collect())
            .unwrap_or_default();
        // No account at all because the paid one was already tried is not a pool that cannot serve.
        let over = match account {
            None => request.exclude.is_empty(),
            Some(account) => !episodes.is_empty() && self.is_available(account, model, None),
        };
        for (serving, preferred) in episodes.iter().filter(|_| over) {
            if account.is_some() && *preferred && !self.is_available(serving, model, None) {
                continue;
            }
            let headroom = account.map(|a| format!("Quota headroom is back on \"{}\"", safe_line(&a.name(), 64)));
            self.end_fallback(&scope, headroom.as_deref(), serving);
        }
        self.sweep_fallback();
        self.unstrand_cursor(request.provider);
    }

    /// The walk of one request; the slot and the exclusions are ready.
    fn pick_active_account(&self, ask: Ask<'_>, session_id: Option<&str>) -> Selection {
        let picked = |account: AccountRef| Selection { account: Some(account), rolled_off: None };
        // The readings come before anything can move the cursor, and the pin's in every mode: a pin is recorded whether
        // or not sessions are distributed.
        self.rest_on_current(ask);
        if let Some(session_id) = session_id {
            self.rest_on_pin(session_id, ask);
        }
        self.refresh_expired_quotas(ask.model, ask.exclude, ask.advisor);

        let route_pin = self.pinned_account_for_model(ask.model, ask.advisor);
        if let Some(session_id) = session_id {
            // A cordon keeps what is running, in every mode. A route pin to another account still wins.
            if route_pin.as_ref().is_none_or(|pin| pin.borrow().cordoned)
                && let Some(kept) = self.keep_on_cordoned(session_id, ask)
            {
                return picked(kept);
            }
            if route_pin.is_none() {
                let kept = if self.distribute_sessions() {
                    self.select_for_session(session_id, ask)
                } else if self.is_draining_session(session_id) {
                    self.select_draining_session(session_id, ask)
                } else {
                    None
                };
                if let Some(kept) = kept {
                    return picked(kept);
                }
            }
        }
        let provider = self.selecting_provider.get().unwrap_or(DEFAULT_PROVIDER);
        let eligible_pin =
            route_pin.as_ref().is_some_and(|p| !ask.excludes(p) && self.is_available(p, ask.model, ask.advisor));
        if let Some(manual) = self.manual_selection(ask, provider)
            && manual.fallback
            && !eligible_pin
        {
            return picked(self.activate_fallback(&manual.pick, ask, provider, false, ask.exclude));
        }
        if let Some(pool) = self.preferred_extra_usage(ask, provider) {
            let account = self.select_fallback(ask.excluding(Some(&pool)), true, ask.exclude);
            return Selection { account, rolled_off: None };
        }
        if self.distribute_sessions() && route_pin.is_none() {
            // An untagged request has no session to pin, and the walk below would rest all of them on one account.
            let placed = match session_id {
                Some(_) => self.pick_least_loaded(ask, super::adaptive::Purpose::Placement),
                None => self.select_untagged(ask),
            };
            if let Some(account) = placed {
                return picked(account);
            }
        }
        if ask.advisor.is_some() {
            let selection = self.walk(ask, false);
            if selection.account.is_some() {
                return selection;
            }
        }
        let degraded = self.walk(ask.without_advisor(), true);
        if let Some(advisor) = ask.advisor {
            let now = now_ms();
            // After the walk, so that the line can say how it ended.
            if now >= self.advisor_degrade_log_at.get() {
                self.advisor_degrade_log_at.set(now + 60_000.0);
                let how = if degraded.account.is_some() {
                    "routing by request model only"
                } else {
                    "and no account is available for the request model either, so no account was selected"
                };
                console_log!(
                    "[TeamClaude] No account eligible for advisor model \"{}\" — {how}",
                    safe_line(advisor, 64)
                );
            }
        }
        degraded
    }

    /// `_select`: manual route pin, current account, best available. The advisor's pass is not the `last` one: it fails
    /// soft instead of spending the probe, or money, on the stricter wish.
    fn walk(&self, ask: Ask<'_>, last: bool) -> Selection {
        let picked = |account: Option<AccountRef>| Selection { account, rolled_off: None };
        let serves =
            |account: &AccountRef| self.is_available(account, ask.model, ask.advisor) && !ask.excludes(account);
        if let Some(pinned) = self.pinned_account_for_model(ask.model, ask.advisor).filter(serves) {
            return picked(Some(pinned));
        }
        let current = self.account(self.current_index.get());
        // The weekly quota of a probed account has just been learned: weigh all of them again. The flag is consumed on
        // the last pass, or by a move.
        if let Some(current) = &current
            && current.borrow().requalify
            && self.manual_account.borrow().as_ref() != Some(current)
        {
            if last {
                current.update(|a| a.requalify = false);
            }
            if let Some(next) = self.select_next(ask) {
                current.update(|a| a.requalify = false);
                return picked(Some(next));
            }
        }
        if let Some(current) = current.filter(serves) {
            if self.watches_rollover() && self.current_rolled_over(&current, ask.model) {
                let next = self.select_next(ask);
                // Nobody to go to, or the ranking hands the same account back: the reading stays, and the next request
                // asks again.
                if next.as_ref().is_none_or(|next| *next == current) {
                    self.note_held_rollover(&current, ask);
                }
                if let Some(next) = next {
                    let rolled_off = (next != current).then_some(current);
                    return Selection { account: Some(next), rolled_off };
                }
            }
            if self.preempted_by(&current, ask, None).is_some() || self.sooner_reset_preemptor(&current, ask).is_some()
            {
                return picked(self.select_next(ask));
            }
            return picked(Some(current));
        }
        // Barred for this request only: the family stays where it was diverted. Barred outright: rotate.
        if self.current_barred_only_for(ask.model, ask.advisor)
            && let Some(diverted) = self.diverted_for(ask)
        {
            return picked(Some(diverted));
        }
        if let Some(next) = self.select_next(ask) {
            return picked(Some(next));
        }
        if !last {
            return Selection::default();
        }
        // The probe is free, so it goes first when it is due; the fallback may cost money.
        picked(self.select_probe(ask).or_else(|| self.select_fallback(ask, false, ask.exclude)))
    }

    /// Round-robin for requests without a session, within the best priority tier. On a cursor of its own: moving the
    /// shared one for a catalog fetch would take a running conversation with it, and its prompt cache.
    fn select_untagged(&self, ask: Ask<'_>) -> Option<AccountRef> {
        let mut candidates = self.banded_candidates(ask);
        let top = top_priority(&candidates);
        candidates.retain(|a| a.priority() == top);
        let turn = self.untagged_cursor.get();
        let account = candidates.get(turn.checked_rem(candidates.len() as i64)? as usize).cloned();
        self.untagged_cursor.set(turn + 1);
        account
    }

    /// The best account this request could hop to, moving nothing: a detour around an account that has just refused one
    /// request is no decision about where the pool rests. The candidates are those of a selection.
    pub fn pick_alternate(&self, request: &SelectionRequest) -> Option<AccountRef> {
        let ask = request.ask();
        let provider = request.provider;
        let excluded = self.exclude_other_providers(ask.exclude, provider);
        let excluded = self.exclude_reserve(excluded.as_ref(), request.reserve);
        let mut excluded = self.without_advisor_capped(ask.excluding(excluded.as_ref()));

        // A hop has no second pass on the request's model alone, so the advisor is set aside here: under `prefer` where
        // it narrows the choice, under `strict` where no account of the pool can serve it, tried ones included. A pool
        // that cannot serve the request at all keeps it, and its cap binds in any case.
        let mut selected = ask.advisor;
        if ask.advisor.is_some() {
            if self.advisor_eligibility.get() == AdvisorEligibility::Prefer {
                let reach = self.advisor_reach(ask.excluding(excluded.as_ref()));
                if reach.eligible < reach.of {
                    selected = None;
                }
            } else {
                let partition = self.exclude_other_providers(None, provider);
                let partition = self.without_advisor_capped(ask.excluding(partition.as_ref()));
                let fleet = self.advisor_reach(ask.excluding(partition.as_ref()));
                if fleet.of > 0 && fleet.eligible == 0 {
                    selected = None;
                    let mut capped = self.list();
                    let outside = ask.excluding(excluded.as_ref());
                    capped.retain(|a| !outside.excludes(a) && self.family_cap_exceeded(a, ask.advisor).is_some());
                    if !capped.is_empty() {
                        excluded = Some(widened(excluded.as_ref(), capped.iter().map(AccountRef::index)));
                    }
                }
            }
        }
        let ask = Ask { exclude: excluded.as_ref(), model: ask.model, advisor: selected };
        let pool = self.preferred_extra_usage(ask, provider);
        let within = ask.excluding(pool.as_ref().or(ask.exclude));
        if let Some(normal) = self.pick_best_available(within) {
            return Some(normal);
        }
        let pick = self.pick_fallback(within, provider, pool.is_some())?;
        // A detour neither moves nor ramps, but it must not bill silently: the episode is recorded and said once.
        let preferred = self.preferred_fallback_candidates(ask, provider).contains(&pick.account);
        let scope = self.cursor_key(ask.model, None, provider);
        self.note_fallback(&scope, &pick, ask, true, preferred);
        Some(pick.account)
    }

    /// `get_active_account`, waiting for a renewal when the token of the account has already expired: for a caller that
    /// sends the token at once. One that merely expires soon is left to the background.
    pub async fn get_active_account_fresh(self: &std::rc::Rc<Self>, request: &SelectionRequest) -> Option<AccountRef> {
        let account = self.get_active_account(request)?;
        let expired = account.with(|a| {
            a.kind == "oauth"
                && a.refresh_token.as_deref().is_some_and(|t| !t.is_empty())
                && is_token_expired(a.expires_at)
        });
        if expired {
            self.ensure_token_fresh(account.index(), false).await;
        }
        Some(account)
    }
}
