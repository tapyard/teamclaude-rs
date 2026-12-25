//! The switch after a session reset and the best account available (`src/account-manager.js`, 6459–6970).
//!
//! Quota that is lost first is spent first. An account whose 5-hour window has come back takes the cursor when its
//! deadline is sooner than that of the account traffic rests on; otherwise rotation picks when it has to.

use std::collections::HashSet;

use indexmap::{IndexMap, IndexSet};

use super::select::Ask;
use super::thresholds::used_share;
use super::{AccountManager, AccountRef, AccountStatus, CapQuery};
use crate::clock::now_ms;
use crate::console_log;
use crate::js;
use crate::js::date;
use crate::provider::{DEFAULT_PROVIDER, Provider, can_serve_provider, provider_of};
use crate::safe_text::safe_line;

/// The lowest reading of one window in the pool, with the reset of the same account.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoolReading {
    pub utilization: f64,
    pub reset_at: f64,
}

impl AccountManager {
    /// `_switchOnSessionReset(candidates, model, exclude, advisorModel)`: move the cursor to an account whose session
    /// window has just reset, if its deadline is sooner than the current account's.
    ///
    /// A poll brings the resets of every provider at once, while the shared cursor is one provider's. So that
    /// provider's candidates go first, and each other provider's are weighed against its own incumbent, moving its own
    /// cursor only: in one field, a Codex account resetting in two days would take the cursor from a Claude account
    /// resetting in five. A manual choice under the cursor outranks this ranking for its own provider, on a request
    /// too. Any other request is not split.
    pub(super) fn switch_on_session_reset_to(
        &self,
        candidates: &[AccountRef],
        model: Option<&str>,
        exclude: Option<&HashSet<i64>>,
        advisor_model: Option<&str>,
    ) {
        let ask = Ask { exclude, model, advisor: advisor_model };
        let Some(current) = self.account(self.current_index.get()) else { return };
        let manual = self.is_manual_choice(&current, None);
        let poll = self.selecting_provider.get().is_none();
        if !manual && !poll {
            return self.weigh_session_resets(candidates, ask, None);
        }
        let of = |provider: Provider| -> Vec<AccountRef> {
            candidates.iter().filter(|a| a.with(provider_of) == provider).cloned().collect()
        };
        let held = current.with(provider_of);
        if !manual {
            self.weigh_session_resets(&of(held), ask, None);
        }
        let shared = self.account(self.current_index.get());
        let providers: IndexSet<Provider> = candidates.iter().map(|a| a.with(provider_of)).collect();
        for provider in providers.into_iter().filter(|p| *p != held) {
            let own = self.provider_cursors.borrow().get(&provider).copied();
            let own = own.and_then(|index| self.account(index)).filter(|a| a.with(provider_of) == provider);
            // Without a cursor of its own its next walk starts from the shared one's account, when that can serve it. At
            // the start no traffic rests there yet.
            let serves = |a: &AccountRef| can_serve_provider(&*a.borrow(), provider);
            let fallback = || shared.clone().filter(serves).or_else(|| Some(current.clone()).filter(serves));
            let incumbent = own.or_else(|| if poll && !self.starting_up.get() { fallback() } else { None });
            // No model and no exclusions: the cursor serves every request of its provider behind this one.
            if let Some(incumbent) = incumbent {
                self.weigh_session_resets(&of(provider), Ask::default(), Some(&incumbent));
            }
        }
    }

    /// Weigh the candidates against the account they would replace: the current one, or another provider's `incumbent`,
    /// whose own cursor is then moved.
    fn weigh_session_resets(&self, candidates: &[AccountRef], ask: Ask<'_>, incumbent: Option<&AccountRef>) {
        let now = now_ms();
        let Some(current) = incumbent.cloned().or_else(|| self.account(self.current_index.get())) else { return };
        // Unknown means that the account is still being probed: leave it alone.
        let Some(current_reset) = self.ranking_reset(&current, ask.model, now) else { return };
        let mut eligible: Vec<AccountRef> = candidates
            .iter()
            .filter(|a| {
                a.index() != current.index()
                    && !ask.excludes(a)
                    && self.is_available(a, ask.model, ask.advisor)
                    && a.priority() <= current.priority()
                    && self.ranking_reset(a, ask.model, now).is_some_and(|deadline| deadline < current_reset)
            })
            .cloned()
            .collect();
        eligible.push(current);
        let ranks = self.ranked_pressures(&eligible, ask.model, now);
        let Some((&current_rank, ranks)) = ranks.split_last() else { return };
        // Highest pressure, then soonest reset: the order the pick itself uses.
        let mut best: Option<(&AccountRef, f64)> = None;
        for (account, &rank) in eligible.iter().zip(ranks) {
            let better = best.is_none_or(|(chosen, theirs)| {
                rank < theirs
                    || (rank == theirs
                        && self.ranked_reset(account, ask.model, now) < self.ranked_reset(chosen, ask.model, now))
            });
            if better {
                best = Some((account, rank));
            }
        }
        let Some((best, rank)) = best else { return };
        // Worth spending at all, judged over the pool that the cursor serves and never by what this attempt has tried.
        if self.expiry_routing.get().enabled {
            let provider =
                incumbent.map(|a| a.with(provider_of)).or(self.selecting_provider.get()).unwrap_or(DEFAULT_PROVIDER);
            let foreign = self.exclude_other_providers(None, provider);
            if !self.banded_candidates(ask.excluding(foreign.as_ref())).contains(best) {
                return;
            }
        }
        // And no worse than where the cursor is.
        if rank > current_rank {
            return;
        }
        let ending = self.ranking_reset(best, ask.model, now) == best.borrow().ends_at;
        let why = if ending { "it ends sooner" } else { "weekly expires sooner" };
        let name = best.name();
        if incumbent.is_some() {
            self.provider_cursors.borrow_mut().insert(best.with(provider_of), best.index());
            self.begin_ramp(best);
            console_log!(
                "[TeamRouter] Account \"{name}\" session quota reset and {why} — its provider's traffic switches to it"
            );
            return;
        }
        self.set_current(best);
        self.begin_ramp(best);
        console_log!("[TeamRouter] Account \"{name}\" session quota reset and {why} — switching to it");
    }

    /// The bucket whose switch threshold the account is over: `unified5h`, the week that governs `model`, `tokens` or
    /// `requests`; `None` when every one is under. A line of the log prints this bucket beside its own number.
    pub(super) fn near_quota_bucket(&self, account: &AccountRef, model: Option<&str>) -> Option<String> {
        self.clear_expired_quotas(account);
        let a = account.borrow();
        let q = &a.quota;
        let over = |bucket: &str, used: Option<f64>| used.is_some_and(|u| u >= self.threshold_for(bucket, Some(&a)));
        if over("unified5h", q.unified_5h) {
            return Some("unified5h".into());
        }
        // The shared week bars the families too, which stops an account from ratcheting past its overall limit.
        let weekly = self.weekly_bucket_for(model);
        if over(&weekly, self.governing_weekly(&a, model)) {
            return Some(weekly);
        }
        if over("tokens", used_share(q.tokens_limit, q.tokens_remaining)) {
            return Some("tokens".into());
        }
        over("requests", used_share(q.requests_limit, q.requests_remaining)).then(|| "requests".into())
    }

    pub(super) fn is_near_quota(&self, account: &AccountRef, model: Option<&str>) -> bool {
        self.near_quota_bucket(account, model).is_some()
    }

    /// The utilization of a bucket `near_quota_bucket` named, as a whole percent; `None` when unknown.
    pub(super) fn bucket_pct(&self, account: &AccountRef, bucket: &str, model: Option<&str>) -> Option<f64> {
        let a = account.borrow();
        let q = &a.quota;
        let own = match bucket {
            "unified5h" => return q.unified_5h.map(|u| js::round(u * 100.0)),
            "tokens" => used_share(q.tokens_limit, q.tokens_remaining),
            "requests" => used_share(q.requests_limit, q.requests_remaining),
            _ => None,
        };
        own.or_else(|| self.governing_weekly(&a, model)).map(|u| js::round(u * 100.0))
    }

    /// The readings that hold the account out of rotation for `model`, when it is the switch threshold on a weekly one:
    /// `unified7d`, the family's bucket or `scopedWeekly`, then `unified5h` when that is over too. `None` when it serves
    /// or something else bars it. Behind a 429's hold the readings decide, since a reset lifts that as well.
    ///
    /// For the redeemer of banked resets: every reading that is over is named, because a reset has to clear them all.
    pub fn weekly_parked_buckets(&self, account: &AccountRef, model: Option<&str>) -> Option<Vec<String>> {
        match self.unavailable_reason(account, model, None) {
            Some("quota") => {}
            Some("throttled") if self.is_near_quota(account, model) => {}
            _ => return None,
        }
        let a = account.borrow();
        let q = &a.quota;
        let key = self.weekly_bucket_for(model);
        let threshold = self.threshold_for(&key, Some(&a));
        let over = |used: Option<f64>| used.is_some_and(|used| used >= threshold);
        let mut buckets = Vec::new();
        if over(q.unified_7d) {
            buckets.push("unified7d".to_string());
        }
        if key != "unified7d" {
            if over(q.utilization(&key)) {
                buckets.push(key);
            }
        } else if over(self.scoped_weekly(&a, model).and_then(|w| w.utilization)) {
            buckets.push("scopedWeekly".into());
        }
        if buckets.is_empty() {
            return None;
        }
        if q.unified_5h.is_some_and(|used| used >= self.threshold_for("unified5h", Some(&a))) {
            buckets.push("unified5h".into());
        }
        Some(buckets)
    }

    // ── The best available ───────────────────────────────────

    /// The best account that can serve, moving nothing: by priority, then the highest expiry pressure (with expiry
    /// routing on), then the soonest reset, an unknown one first, since using the account is how it is learned.
    /// `preferSoonestWeeklyReset` puts the reset ahead of the pressure.
    pub(super) fn pick_best_available(&self, ask: Ask<'_>) -> Option<AccountRef> {
        let candidates = self.banded_candidates(ask);
        let now = now_ms();
        let pressures = self.ranked_pressures(&candidates, ask.model, now);
        let deadline_first = self.prefer_soonest_weekly_reset.get();
        let mut best: Option<(&AccountRef, [f64; 3])> = None;
        for (account, pressure) in candidates.iter().zip(pressures) {
            let reset = self.ranked_reset(account, ask.model, now);
            let (first, second) = if deadline_first { (reset, pressure) } else { (pressure, reset) };
            let rank = [account.priority(), first, second];
            if best.as_ref().is_none_or(|(_, chosen)| rank < *chosen) {
                best = Some((account, rank));
            }
        }
        best.map(|(account, _)| account.clone())
    }

    /// The lowest reading of each unified window among the accounts that could serve this request now, with that
    /// account's reset, by the name the headers give the window. `None` when `account` is the only one left: rotation
    /// cannot help any more, and its own readings stand.
    pub fn pool_quota_readings(
        &self,
        account: &AccountRef,
        model: Option<&str>,
        advisor_model: Option<&str>,
        provider: Provider,
    ) -> Option<IndexMap<&'static str, PoolReading>> {
        let foreign = self.exclude_other_providers(None, provider);
        let candidates = self.available(Ask { exclude: foreign.as_ref(), model, advisor: advisor_model });
        if !candidates.iter().any(|a| a != account) {
            return None;
        }
        let now = now_ms();
        let mut out: IndexMap<&'static str, PoolReading> = IndexMap::new();
        for (name, bucket) in [("5h", "unified5h"), ("7d", "unified7d"), ("7d_oi", "unified7dFable")] {
            for a in &candidates {
                let a = a.borrow();
                let (Some(utilization), Some(reset_at)) = (a.quota.utilization(bucket), a.quota.reset_of(bucket))
                else {
                    continue;
                };
                if reset_at > now && out.get(name).is_none_or(|lowest| utilization < lowest.utilization) {
                    out.insert(name, PoolReading { utilization, reset_at });
                }
            }
        }
        Some(out)
    }

    /// Place the cursor at the start, once the saved quota is restored: the best account, or where it is when none can
    /// serve, since the server starts all the same.
    pub fn select_active_account(&self) -> Option<AccountRef> {
        // No traffic rests on the cursor yet, so the switch takes it as nobody's incumbent.
        self.starting_up.set(true);
        self.refresh_expired_quotas(None, None, None);
        self.starting_up.set(false);
        let Some(best) = self.pick_best_available(Ask::default()) else {
            return self.account(self.current_index.get());
        };
        self.set_current(&best);
        self.begin_ramp(&best);
        let (priority, used) = best.update(|a| {
            a.probing = a.quota.unified_7d_reset.is_none();
            (a.priority, a.quota.unified_7d)
        });
        let week = used.map_or_else(
            || "weekly quota unknown".into(),
            |used| format!("{}% weekly used", js::to_fixed(used * 100.0, 1)),
        );
        console_log!(
            "[TeamRouter] Starting on account \"{}\" (priority {}, {week})",
            best.name(),
            js::to_string(priority)
        );
        Some(best)
    }

    /// Rotate to the best account. When none can serve, to the one whose hold or window has already ended.
    pub(super) fn select_next(&self, ask: Ask<'_>) -> Option<AccountRef> {
        let Some(best) = self.pick_best_available(ask) else { return self.take_soonest_reset(ask) };
        let switched = self.previous_cursor(ask).is_some_and(|previous| previous != best.index());
        let current = self.account(self.current_index.get());
        // An account barred for this request alone diverts the request, and the pool stays: it was chosen, often by hand,
        // to be spent by what it can serve.
        let scoped = self.current_barred_only_for(ask.model, ask.advisor);
        if !scoped {
            self.set_current(&best);
        }
        // Its week is unknown: weigh again once it is learned.
        best.update(|a| a.probing = a.quota.unified_7d_reset.is_none());
        if switched {
            self.begin_ramp(&best);
            match current.filter(|_| scoped) {
                Some(current) => console_log!(
                    "[TeamRouter] Diverting \"{}\" to \"{}\" — \"{}\" cannot serve it",
                    safe_line(ask.model.unwrap_or(""), 64),
                    best.name(),
                    current.name()
                ),
                None => console_log!("[TeamRouter] Switched to account \"{}\"", best.name()),
            }
        }
        Some(best)
    }

    /// The account whose hold or window ends first, once it has: the reading that bars it is out of date. Never one that
    /// is out for a reason a reset does not touch, since this places a request and lifts the hold.
    fn take_soonest_reset(&self, ask: Ask<'_>) -> Option<AccountRef> {
        let now = now_ms();
        let mut soonest: Option<(AccountRef, f64)> = None;
        for account in self.list() {
            let out = account
                .with(|a| ask.excludes(&account) || a.disabled || a.status == AccountStatus::Error || a.cordoned);
            if out
                || self.credential_held(&account, now)
                || self.is_billing_rejected(account.index(), now)
                || self.entitlement_denied(&account, now)
                || self.routing_down(&account, now)
                || !self.placeable(&account, ask.model)
                || account.with(|a| self.advisor_on(a, ask.advisor).is_some() && !self.route_allows(a, ask.advisor))
                || self.cap_bars(&account, ask.model, ask.advisor, CapQuery::default()).is_some()
            {
                continue;
            }
            let known = |at: Option<f64>| at.filter(|at| *at != 0.0 && !at.is_nan());
            let reset = account.with(|a| {
                let q = &a.quota;
                // An active account is under no hold: a time left on it is a leftover.
                known(a.rate_limited_until.filter(|_| a.status != AccountStatus::Active))
                    .or(known(q.unified_5h_reset))
                    .or(known(q.unified_7d_reset))
                    .or_else(|| known(q.resets_at.as_deref().map(date::parse)))
            });
            if let Some(reset) = reset.filter(|at| soonest.as_ref().is_none_or(|(_, first)| at < first)) {
                soonest = Some((account, reset));
            }
        }
        let (account, _) = soonest.filter(|(_, at)| *at <= now)?;
        account.update(|a| {
            a.status = AccountStatus::Active;
            a.rate_limited_until = None;
        });
        if !self.current_barred_only_for(ask.model, ask.advisor) {
            self.set_current(&account);
        }
        self.begin_ramp(&account);
        console_log!("[TeamRouter] Account \"{}\" reset, switching to it", account.name());
        Some(account)
    }

    /// Whether the rules of routes and local AI let a new request for `model` go to the account; asked apart by the
    /// paths that take an account which `unavailable_reason` refuses.
    pub(super) fn placeable(&self, account: &AccountRef, model: Option<&str>) -> bool {
        let a = account.borrow();
        (model.is_none() || self.route_allows(&a, model)) && (!a.local_ai || self.local_ai_claims(&a, model))
    }
}
