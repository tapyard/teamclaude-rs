//! Extra usage, probes and fallback episodes (`src/account-manager.js`, 1631–1770, 2443–2620 and 4223–4500).
//!
//! When no account is under its switch threshold, an opted-in pool goes on past it: first on quota that is left for
//! free, and only when there is none on paid overage. `preferExtraUsage` moves such a subscription ahead of API
//! capacity. An episode records which account serves which traffic that way: it is bookkeeping for the log, the status
//! and the ramp, and no routing decision reads it.

use std::collections::HashSet;

use indexmap::IndexMap;

use super::select::Ask;
use super::{AccountManager, AccountRef, AccountStatus, AdvisorEligibility, CapQuery, DistributionMode};
use crate::clock::now_ms;
use crate::console_log;
use crate::provider::{DEFAULT_PROVIDER, Provider, can_serve_provider, is_subscription_account, provider_of};
use crate::safe_text::safe_line;
use crate::tool_sanitize::strips_advisor_tool;

/// An account that serves one selection scope past its quota.
#[derive(Clone, Debug)]
pub struct FallbackEpisode {
    pub account: AccountRef,
    /// It bills: at 100% or refused upstream. Else it is only past its switch threshold.
    pub paid: bool,
    /// Reached by a failover hop, not yet confirmed by a selection.
    pub hop_only: bool,
    pub model: Option<String>,
    pub provider: Provider,
    /// Cursor key → the advisor model asked for under it.
    pub advisors: IndexMap<String, Option<String>>,
    /// Chosen by `preferExtraUsage`.
    pub preferred: bool,
    /// The month's spend when it began.
    pub used_minor_at: f64,
}

/// The capacity an account has past its switch threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackTier {
    /// Quota under 100%, which is paid for already.
    Free,
    Paid,
}

impl FallbackTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Paid => "paid",
        }
    }
}

/// An account taken past its threshold.
#[derive(Clone, Debug)]
pub(super) struct FallbackPick {
    pub account: AccountRef,
    pub paid: bool,
}

/// What the operator's manual choice says to a request.
#[derive(Clone, Debug)]
pub(super) struct ManualSelection {
    pub pick: FallbackPick,
    /// It is past its threshold and one of those the preference may spend on; else it serves normally.
    pub fallback: bool,
}

/// The money the account has billed this month.
fn used_minor(account: &AccountRef) -> f64 {
    account.borrow().quota.spend.as_ref().and_then(|s| s.used_minor).unwrap_or(0.0)
}

/// The end of a line that says which traffic an episode covers.
fn scope_label(model: Option<&str>) -> String {
    model.map_or_else(String::new, |model| format!(" for \"{}\"", safe_line(model, 64)))
}

impl AccountManager {
    fn any_prefers_extra(&self) -> bool {
        self.accounts.borrow().iter().any(|a| a.borrow().prefer_extra_usage)
    }

    fn any_allows_extra(&self) -> bool {
        self.accounts.borrow().iter().any(|a| a.borrow().allow_extra_usage)
    }

    fn reachable(&self, ask: Ask<'_>, provider: Provider) -> Vec<AccountRef> {
        let mut accounts = self.list();
        accounts.retain(|a| !ask.excludes(a) && can_serve_provider(&*a.borrow(), provider));
        accounts
    }

    // ── The preference ───────────────────────────────────────

    /// The manual choice as the preference reads it, `None` when it has no say in this request. Without a
    /// `preferExtraUsage` in the pool it never has: the choice is then only a hold against the automatic rankings.
    ///
    /// An account that can serve is in charge, and the preference stands aside. One past its threshold keeps the traffic
    /// if the preference may spend on it: the choice never widens what may be spent.
    pub(super) fn manual_selection(&self, ask: Ask<'_>, provider: Provider) -> Option<ManualSelection> {
        let account = self.manual_choice_for(ask, provider)?;
        if self.is_available(&account, ask.model, ask.advisor) {
            let read = !self.manual_choice_unread(ask, provider);
            return read.then(|| ManualSelection { pick: FallbackPick { account, paid: false }, fallback: false });
        }
        let tier = self.preferred_fallback_tier(&account, ask, provider)?;
        Some(ManualSelection { pick: FallbackPick { account, paid: tier == FallbackTier::Paid }, fallback: true })
    }

    /// The choice, while it counts: for the provider of its account, and while that provider's cursor is still on it.
    fn manual_choice_for(&self, ask: Ask<'_>, provider: Provider) -> Option<AccountRef> {
        if !self.any_prefers_extra() {
            return None;
        }
        let account = self.manual_account.borrow().clone()?;
        let counts = account.with(provider_of) == provider
            && self.holds(&account)
            && self.current_index_for(provider) == Some(account.index())
            && !ask.excludes(&account);
        counts.then_some(account)
    }

    /// Whether new conversations do not read the manual choice: with distribution on they are placed within the best
    /// priority tier, and some account outranks the choice. Then it does not set the preference aside, and the
    /// preference leaves the cursor on it.
    fn manual_choice_unread(&self, ask: Ask<'_>, provider: Provider) -> bool {
        if !self.distribute_sessions() {
            return false;
        }
        let Some(account) = self.manual_choice_for(ask, provider) else { return false };
        if !self.is_available(&account, ask.model, ask.advisor) {
            return false;
        }
        let excluded = self.exclude_other_providers(ask.exclude, provider);
        self.outranked(&account, ask.excluding(excluded.as_ref()))
    }

    /// Whether `preferExtraUsage` applies to the request: the exclusions that confine selection to the preferred
    /// subscriptions (in place of the request's own), or `None` when it is routed as without the key.
    ///
    /// Not while the manual choice is in charge, nor over an eligible route pin; and only when some account can serve
    /// normally and none of those is a subscription. All it ever changes is which goes first: API capacity, or a
    /// preferred subscription past its threshold.
    pub(super) fn preferred_extra_usage(&self, ask: Ask<'_>, provider: Provider) -> Option<HashSet<i64>> {
        if !self.any_prefers_extra() || self.manual_selection(ask, provider).is_some() {
            return None;
        }
        let reachable = self.reachable(ask, provider);
        let serves = |a: &AccountRef| self.is_available(a, ask.model, ask.advisor);
        let pinned = self.pinned_account_for_model(ask.model, ask.advisor);
        if pinned.is_some_and(|pinned| reachable.contains(&pinned) && serves(&pinned)) {
            return None;
        }
        let normal: Vec<_> = reachable.iter().filter(|a| serves(a)).collect();
        if normal.is_empty() || normal.iter().any(|a| is_subscription_account(&*a.borrow())) {
            return None;
        }
        let candidates = self.preferred_fallback_candidates(ask, provider);
        if candidates.is_empty() {
            return None;
        }
        Some(self.list().iter().filter(|a| !candidates.contains(a)).map(AccountRef::index).collect())
    }

    /// The subscriptions the preference may spend on: the one place its order is decided, so that no path spends what
    /// another would refuse. Cheapest first, and each step stops those after it: a subscription under its threshold
    /// (then the answer is empty); free quota past the threshold, on whichever subscription it is, though only
    /// preferred ones are candidates; paid credits. An API account of a strictly better priority keeps its rank.
    pub(super) fn preferred_fallback_candidates(&self, ask: Ask<'_>, provider: Provider) -> Vec<AccountRef> {
        if !self.any_prefers_extra() {
            return Vec::new();
        }
        let reachable = self.reachable(ask, provider);
        let subscription = |a: &AccountRef| is_subscription_account(&*a.borrow());
        let normal: Vec<_> =
            reachable.iter().filter(|a| self.is_available(a, ask.model, ask.advisor)).cloned().collect();
        if normal.iter().any(subscription) {
            return Vec::new();
        }
        let tier = |a: &AccountRef| self.fallback_tier(a, ask.model, ask.advisor);
        let preferred = |a: &AccountRef| a.borrow().prefer_extra_usage;
        let permitted: Vec<_> = reachable
            .iter()
            .filter(|a| a.borrow().allow_extra_usage && preferred(a) && tier(a).is_some())
            .cloned()
            .collect();
        if permitted.is_empty() {
            return Vec::new();
        }
        let free: Vec<_> =
            reachable.into_iter().filter(|a| subscription(a) && tier(a) == Some(FallbackTier::Free)).collect();
        let mut candidates =
            if free.is_empty() { permitted } else { free.into_iter().filter(preferred).collect::<Vec<_>>() };
        let priority = super::top_priority(&normal);
        candidates.retain(|a| a.priority() <= priority);
        candidates
    }

    /// The tier of the account as a preferred candidate, `None` when the preference may not spend on it.
    pub(super) fn preferred_fallback_tier(
        &self,
        account: &AccountRef,
        ask: Ask<'_>,
        provider: Provider,
    ) -> Option<FallbackTier> {
        if !self.preferred_fallback_candidates(ask, provider).contains(account) {
            return None;
        }
        self.fallback_tier(account, ask.model, ask.advisor)
    }

    // ── The probe ────────────────────────────────────────────

    /// One account to revalidate with a live request when every one reads as over its threshold, at most once per
    /// interval: a stale reading would never be corrected otherwise. The least used of the best priority, as the
    /// likeliest to have headroom. It overrides readings, never decisions: caps and routes hold.
    pub(super) fn select_probe(&self, ask: Ask<'_>) -> Option<AccountRef> {
        let now = now_ms();
        if now < self.next_probe_at.get() {
            return None;
        }
        let mut best: Option<(AccountRef, [f64; 2])> = None;
        for account in self.list() {
            if ask.excludes(&account)
                || !self.is_probeable(&account)
                || (ask.model.is_some() && self.model_weekly_exhausted(&account.borrow(), ask.model))
                || self.cap_bars(&account, ask.model, ask.advisor, CapQuery::default()).is_some()
                || !self.placeable(&account, ask.model)
            {
                continue;
            }
            let rank = [account.priority(), self.max_utilization(&account.borrow(), ask.model)];
            if best.as_ref().is_none_or(|(_, least)| rank < *least) {
                best = Some((account, rank));
            }
        }
        let (best, _) = best?;
        self.next_probe_at.set(now + self.probe_interval_ms.get());
        // The current account may be barred for this model alone, and its other traffic stays there.
        if !self.current_barred_only_for(ask.model, ask.advisor) {
            self.set_current(&best);
        }
        self.begin_ramp(&best);
        let name = best.name();
        if best.borrow().status == AccountStatus::Throttled {
            console_log!(
                "[TeamRouter] All accounts unavailable — revalidating throttled \"{name}\" with a live request"
            );
        } else {
            console_log!("[TeamRouter] All accounts over threshold — probing \"{name}\" to refresh quota");
        }
        Some(best)
    }

    // ── The fallback ─────────────────────────────────────────

    /// Pick through `pick_fallback` and make it where the pool rests. `ask` may exclude all but the preferred pool, so
    /// the request's own exclusions come apart.
    pub(super) fn select_fallback(
        &self,
        ask: Ask<'_>,
        preferred: bool,
        request_exclude: Option<&HashSet<i64>>,
    ) -> Option<AccountRef> {
        let provider = self.selecting_provider.get().unwrap_or(DEFAULT_PROVIDER);
        let pick = self.pick_fallback(ask, provider, preferred)?;
        Some(self.activate_fallback(&pick, ask, provider, preferred, request_exclude))
    }

    /// Move the cursor to the pick, so that status names the account that serves, record the episode, and ramp when it is
    /// new. The cursor stays when the current account is barred for this model alone, judged on the request's own
    /// exclusions, or is a manual choice that new conversations do not read. It cannot trap the pool: an account past
    /// its threshold is never available, so the next walk leaves it once any other can serve.
    pub(super) fn activate_fallback(
        &self,
        pick: &FallbackPick,
        ask: Ask<'_>,
        provider: Provider,
        preferred: bool,
        request_exclude: Option<&HashSet<i64>>,
    ) -> AccountRef {
        if !self.current_barred_only_for(ask.model, None)
            && !self.manual_choice_unread(ask.excluding(request_exclude), provider)
        {
            self.set_current(&pick.account);
        }
        let preferred = preferred || self.preferred_fallback_candidates(ask, provider).contains(&pick.account);
        if self.note_fallback(&self.cursor_key(ask.model, None, provider), pick, ask, false, preferred) {
            self.begin_ramp(&pick.account);
        }
        pick.account.clone()
    }

    /// What serves when nothing can under the normal rules. Moves and logs nothing.
    ///
    /// Free quota goes strictly first: an account between its threshold and 100% holds quota that is already paid for,
    /// opted in or not. Asked of the pool and not of the request's exclusions, so that a hop off a paused account does
    /// not spend to save a few seconds; and a pool with no opt-in has neither tier. Within a tier: priority, then the
    /// least used.
    ///
    /// `prefer`: `ask` confines it to the preferred pool, which may serve beside normal capacity. There the account that
    /// serves this scope keeps it within its tier and priority, or two would alternate with every request; and with
    /// distribution on the pick is the least loaded.
    pub(super) fn pick_fallback(&self, ask: Ask<'_>, provider: Provider, prefer: bool) -> Option<FallbackPick> {
        if !self.any_allows_extra() {
            return None;
        }
        let partition = self.exclude_other_providers(None, provider);
        let own = Ask::of(ask.model).excluding(partition.as_ref());
        let accounts = self.list();
        let serves =
            |a: &AccountRef| !own.excludes(a) && (!prefer || !ask.excludes(a)) && self.is_available(a, ask.model, None);
        if accounts.iter().any(serves) {
            return None;
        }
        let (mut free, mut paid) = (Vec::new(), Vec::new());
        for account in accounts {
            if ask.excludes(&account) || own.excludes(&account) {
                continue;
            }
            match self.fallback_tier(&account, ask.model, ask.advisor) {
                Some(FallbackTier::Free) => free.push(account),
                Some(FallbackTier::Paid) => paid.push(account),
                None => {}
            }
        }
        let bills = free.is_empty();
        let pool = if bills { paid } else { free };
        let pick = |account: AccountRef| FallbackPick { account, paid: bills };
        if prefer && self.distribute_sessions() {
            // Adaptive scoring is left out: these are past their thresholds, where every score is 0.
            let by_requests = self.distribution_mode.get() == DistributionMode::Load;
            return self.pick_least_loaded_even(ask, by_requests, Some(pool)).map(pick);
        }
        let mut best: Option<(&AccountRef, [f64; 2])> = None;
        for account in &pool {
            let rank = [account.priority(), self.max_utilization(&account.borrow(), ask.model)];
            if best.as_ref().is_none_or(|(_, least)| rank < *least) {
                best = Some((account, rank));
            }
        }
        let (best, _) = best?;
        if prefer
            && let Some(serving) = self.serving_fallback(&pool, ask, provider)
            && serving.priority() == best.priority()
        {
            return Some(pick(serving));
        }
        Some(pick(best.clone()))
    }

    /// The account of the pool that requests of this scope are served by already: the one its route's cursor names, else
    /// the provider's.
    fn serving_fallback(&self, pool: &[AccountRef], ask: Ask<'_>, provider: Provider) -> Option<AccountRef> {
        let key = self.cursor_key(ask.model, ask.advisor, provider);
        let route = self.route_cursors.borrow().get(&key).copied();
        let in_pool = |index: Option<i64>| index.and_then(|i| self.account(i)).filter(|a| pool.contains(a));
        in_pool(route).or_else(|| in_pool(self.current_index_for(provider)))
    }

    /// The capacity the account has past its switch threshold; `None` for one that serves normally, or is out for
    /// anything harder than its own readings.
    pub fn fallback_tier(
        &self,
        account: &AccountRef,
        model: Option<&str>,
        advisor_model: Option<&str>,
    ) -> Option<FallbackTier> {
        // `quota` is reported ahead of `cordoned`, and the fallback places new work.
        if account.borrow().cordoned || !self.any_allows_extra() {
            return None;
        }
        let model = model.filter(|m| !m.is_empty());
        let advisor_model = advisor_model.filter(|m| !m.is_empty());
        if !matches!(self.unavailable_reason(account, model, None), Some("quota" | "upstream-rejected")) {
            return None;
        }
        {
            let a = account.borrow();
            if model.is_some() && !self.route_allows(&a, model) {
                return None;
            }
            // The advisor's route binds as its cap does: not under `prefer`.
            if advisor_model.is_some()
                && self.advisor_eligibility.get() != AdvisorEligibility::Prefer
                && !strips_advisor_tool(&a.strip_request_fields)
                && !self.route_allows(&a, advisor_model)
            {
                return None;
            }
        }
        if self.cap_bars(account, model, advisor_model, CapQuery::default()).is_some() {
            return None;
        }
        let a = account.borrow();
        // `quota` is also reported ahead of upstream's verdict, which says that the next request is refused whatever the
        // counters read.
        if self.max_utilization(&a, model) < 1.0 && a.quota.unified_status.as_deref() != Some("rejected") {
            return Some(FallbackTier::Free);
        }
        let billing_off = a.quota.spend.as_ref().is_some_and(|spend| !spend.enabled);
        (a.allow_extra_usage && !billing_off).then_some(FallbackTier::Paid)
    }

    // ── Episodes ─────────────────────────────────────────────

    /// Whether the account bills as the extra-usage fallback right now: past 100%, or with the month's spend risen since
    /// the episode began. Only a read: the TUI asks per row on every repaint.
    pub fn on_extra_usage(&self, index: i64) -> bool {
        let Some(account) = self.account(index) else { return false };
        self.extra_usage.borrow().values().flatten().filter(|e| e.account == account && e.paid).any(|e| {
            self.max_utilization(&account.borrow(), e.model.as_deref()) >= 1.0 || used_minor(&account) > e.used_minor_at
        })
    }

    /// Record that the account serves the scope, and say so when that is new: a first pick, another account, or the step
    /// from free quota to paid. Interleaved conversations share the active episodes. Whether to start a ramp: a hop never
    /// does, and records nothing over an episode that a selection has confirmed.
    pub(super) fn note_fallback(
        &self,
        scope: &str,
        pick: &FallbackPick,
        ask: Ask<'_>,
        hop_only: bool,
        preferred: bool,
    ) -> bool {
        let FallbackPick { account, paid } = pick;
        let paid = *paid;
        let provider = account.with(provider_of);
        let advisor = ask.advisor.filter(|_| preferred);
        let key = self.cursor_key(ask.model, advisor, provider);
        let spent = used_minor(account);
        let moved = {
            let mut scopes = self.extra_usage.borrow_mut();
            let episodes = scopes.entry(scope.into()).or_default();
            episodes.retain(|e| {
                let permitted = e.account.with(|a| a.allow_extra_usage && a.prefer_extra_usage);
                e.account == *account || (e.preferred && permitted)
            });
            match episodes.iter_mut().find(|e| e.account == *account) {
                Some(prev) => {
                    prev.advisors.insert(key, advisor.map(str::to_string));
                    prev.preferred = preferred;
                    let moved = prev.paid != paid;
                    if !moved && (hop_only || !prev.hop_only) {
                        return false;
                    }
                    prev.paid = paid;
                    prev.hop_only = hop_only;
                    prev.model = ask.model.map(str::to_string);
                    prev.provider = provider;
                    // Kept when a selection only confirms a hop: a rise since then shows that the account bills.
                    if moved {
                        prev.used_minor_at = spent;
                    }
                    moved
                }
                None => {
                    episodes.push(FallbackEpisode {
                        account: account.clone(),
                        paid,
                        hop_only,
                        model: ask.model.map(str::to_string),
                        provider,
                        advisors: [(key, advisor.map(str::to_string))].into_iter().collect(),
                        preferred,
                        used_minor_at: spent,
                    });
                    true
                }
            }
        };
        // Announced by the hop already; the pool only moves there now.
        if !moved {
            return true;
        }
        let name = safe_line(&account.name(), 64);
        let whom = scope_label(ask.model);
        match (hop_only, preferred, paid) {
            (true, _, true) => {
                console_log!("[TeamRouter] Failover hop onto \"{name}\" on extra usage (paid overage){whom}");
            }
            (true, _, false) => console_log!(
                "[TeamRouter] Failover hop onto \"{name}\" — past its switch threshold, but with free quota left{whom}"
            ),
            (false, true, true) => {
                console_log!("[TeamRouter] Routing to \"{name}\" on extra usage (paid overage){whom}");
            }
            (false, true, false) => {
                console_log!("[TeamRouter] Routing to \"{name}\" on included quota past its switch threshold{whom}");
            }
            (false, false, true) => console_log!(
                "[TeamRouter] No account has quota left{whom} — routing to \"{name}\" on extra usage (paid overage)"
            ),
            (false, false, false) => console_log!(
                "[TeamRouter] No account is under its switch threshold{whom} — routing to \"{name}\" on the free quota it has left"
            ),
        }
        true
    }

    /// End the account's episode in the scope, moving a cursor that the fallback parked first, while the record still says
    /// so. `headroom` names what ended it; `None` ends it quietly, so that the next one is announced afresh.
    pub(super) fn end_fallback(&self, scope: &str, headroom: Option<&str>, account: &AccountRef) {
        let episode = self
            .extra_usage
            .borrow()
            .get(scope)
            .and_then(|episodes| episodes.iter().find(|e| e.account == *account).cloned());
        let Some(episode) = episode else { return };
        if self.holds(&episode.account) {
            self.unstrand_cursor(episode.provider);
        }
        self.drop_episode(scope, account);
        let Some(headroom) = headroom else { return };
        let whom = scope_label(episode.model.as_deref());
        if episode.paid {
            console_log!("[TeamRouter] {headroom} — leaving extra usage{whom}");
        } else {
            console_log!(
                "[TeamRouter] {headroom} — \"{}\" no longer serves past its switch threshold{whom}",
                safe_line(&account.name(), 64)
            );
        }
    }

    fn drop_episode(&self, scope: &str, account: &AccountRef) {
        let mut scopes = self.extra_usage.borrow_mut();
        if let Some(episodes) = scopes.get_mut(scope) {
            episodes.retain(|e| e.account != *account);
            if episodes.is_empty() {
                scopes.shift_remove(scope);
            }
        }
    }

    /// Whether a preferred episode whose account sits out a 429 is one the preference would go on with after the hold: it
    /// asks the same order without that one gate, so that a hold of seconds does not end and announce it again.
    fn throttled_preference_permitted(&self, episode: &FallbackEpisode, ask: Ask<'_>) -> bool {
        let FallbackEpisode { account, paid, .. } = episode;
        if !account.with(|a| a.allow_extra_usage && a.prefer_extra_usage)
            || self.unavailable_reason(account, ask.model, ask.advisor) != Some("throttled")
        {
            return false;
        }
        !self.list().iter().any(|a| {
            !ask.excludes(a)
                && is_subscription_account(&*a.borrow())
                && (self.is_available(a, ask.model, ask.advisor)
                    || (*paid && self.fallback_tier(a, ask.model, ask.advisor) == Some(FallbackTier::Free)))
        })
    }

    /// End every episode that is no longer needed: its account has left, or some account can serve the scope normally
    /// again, unless a manual fallback, the preference or a session's pin keeps it. Run by every selection and every
    /// status read, so that a mark does not outlive the billing it describes.
    pub(super) fn sweep_fallback(&self) {
        let scopes: Vec<(String, Vec<FallbackEpisode>)> =
            self.extra_usage.borrow().iter().map(|(scope, episodes)| (scope.clone(), episodes.clone())).collect();
        let mut pinned: Option<HashSet<i64>> = None;
        for (scope, episodes) in scopes {
            for episode in episodes {
                if !self.holds(&episode.account) {
                    self.drop_episode(&scope, &episode.account);
                    continue;
                }
                let partition = self.exclude_other_providers(None, episode.provider);
                let ask = Ask::of(episode.model.as_deref()).excluding(partition.as_ref());
                let needed = episode.advisors.values().any(|advisor| {
                    self.still_needed(&episode, Ask { advisor: advisor.as_deref(), ..ask }, &mut pinned)
                });
                if !needed {
                    self.end_fallback(&scope, Some("Quota headroom is back"), &episode.account);
                }
            }
        }
    }

    fn still_needed(&self, episode: &FallbackEpisode, ask: Ask<'_>, pinned: &mut Option<HashSet<i64>>) -> bool {
        let FallbackEpisode { account, provider, .. } = episode;
        let provider = *provider;
        if self.manual_selection(ask, provider).is_some_and(|m| m.fallback && m.pick.account == *account) {
            return true;
        }
        if self.preferred_extra_usage(ask, provider).is_some_and(|others| !others.contains(&account.index())) {
            return true;
        }
        let held = self.throttled_preference_permitted(episode, ask);
        if self.distribute_sessions()
            && episode.preferred
            && (held || self.preferred_fallback_tier(account, ask, provider).is_some())
            && self.pinned_account_for_model(ask.model, ask.advisor).is_none()
            && self.preempted_by(account, ask, None).is_none()
        {
            let pinned = pinned.get_or_insert_with(|| {
                let pins = self.session_tracker.borrow_mut().live_pins(now_ms());
                pins.into_iter().map(|(_, _, index)| index).collect()
            });
            if pinned.contains(&account.index()) {
                return true;
            }
        }
        let accounts = self.list();
        let free_elsewhere = |a: &AccountRef| {
            !ask.excludes(a)
                && is_subscription_account(&*a.borrow())
                && self.fallback_tier(a, ask.model, ask.advisor) == Some(FallbackTier::Free)
        };
        if episode.preferred && episode.paid && accounts.iter().any(free_elsewhere) {
            return false;
        }
        !accounts.iter().any(|a| !ask.excludes(a) && self.is_available(a, ask.model, None))
    }

    /// Move a provider's cursor off an account that can no longer serve normally and that the fallback parked it on, once
    /// some account can. Affinity, the untagged round-robin and a route pin answer without the cursor, which would name
    /// the paid account for good. One that is barred for a family alone keeps it.
    pub(super) fn unstrand_cursor(&self, provider: Provider) {
        let Some(index) = self.current_index_for(provider) else { return };
        let Some(parked) = self.account(index) else { return };
        if self.is_available(&parked, None, None) {
            return;
        }
        let nothing = Ask::default();
        if self.manual_selection(nothing, provider).is_some_and(|manual| manual.pick.account == parked) {
            return;
        }
        let episode = || self.extra_usage.borrow().values().flatten().any(|e| e.account == parked);
        if !parked.borrow().allow_extra_usage && !episode() {
            return;
        }
        let partition = self.exclude_other_providers(None, provider);
        let within = nothing.excluding(partition.as_ref());
        // Where the preference applies, general traffic goes to its pool rather than to the best that can serve normally.
        let best = match self.preferred_extra_usage(within, provider) {
            Some(others) if !others.contains(&index) => return,
            Some(others) => self.pick_fallback(nothing.excluding(Some(&others)), provider, true).map(|p| p.account),
            None => self.pick_best_available(within),
        };
        let Some(best) = best else { return };
        // The shared slot is this provider's only when it names one of its own accounts.
        if self.current_index.get() == index {
            self.set_current(&best);
        } else {
            self.provider_cursors.borrow_mut().insert(provider, best.index());
        }
        let why = match self.unavailable_reason(&parked, None, None) {
            Some("quota") => "is past its switch threshold".into(),
            Some("upstream-rejected") => "was refused upstream on quota".into(),
            Some(reason) => format!("is unavailable ({reason})"),
            None => "can no longer serve normally".to_string(),
        };
        console_log!(
            "[TeamRouter] Switched to account \"{}\" — \"{}\" {why} and only served as the fallback",
            safe_line(&best.name(), 64),
            safe_line(&parked.name(), 64)
        );
    }
}
