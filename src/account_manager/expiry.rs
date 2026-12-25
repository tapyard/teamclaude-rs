//! Expiry pressure and rollover (`src/account-manager.js`, 5104–5995).
//!
//! Weekly quota that is not spent before its window resets is lost. With expiry routing on, selection keeps to the
//! accounts that lose the most per second of the time they have left (the top pressure band), and a sticky choice
//! whose window has rolled over is made again: its week is now the freshest of all.
//!
//! A roll is seen by comparing windows with a reading. A reading is taken where a request finds traffic resting, never
//! where a selection aims it, since the aimed request may never arrive. A roll that traffic was pushed off is held for
//! its account until a request served elsewhere settles it, so that a fail-back finds it again.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde_json::Value;

use super::select::Ask;
use super::{Account, AccountManager, AccountRef, DistributionMode, resolve_expiry_routing};
use crate::adaptive_distribution::{AdaptiveOptions, Scoring, five_hour_headroom_fraction};
use crate::band_decision::{
    AbsentReason, BandAccount, BandDecision, BandSnapshot, Pressure, WEEKLY_WINDOW_SECONDS, decide_band, pressure_of,
    pressure_rank,
};
use crate::clock::now_ms;
use crate::console_log;
use crate::model::{WEEKLY_BUCKET_KEYS, model_family};
use crate::provider::{Provider, is_subscription_account, provider_of};
use crate::rollover::{
    Hold, HoldKind, Observation, ObservationRef, ROLLOVER_MIN_JUMP_MS, Windows, drop_held, find_held,
};
use crate::safe_text::safe_line;

/// How much sooner another account's weekly reset must be before `preferSoonestWeeklyReset` moves traffic to it, so
/// that jitter in the reported times cannot flap.
const SOONER_RESET_MARGIN_MS: f64 = 60_000.0;

/// The weekly window that governs a model on an account: how spent it is and when it resets, always of one window.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GoverningWindow {
    /// A bucket's name, or `scoped:<family>`.
    pub window: String,
    pub utilization: Option<f64>,
    pub reset_at: Option<f64>,
}

/// The stamps a request selects under; `confirm_stay` takes them back once it was served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedGeneration {
    pub current: Option<u64>,
    pub pin: Option<u64>,
    /// The bucket the pin was read in: a route edit may reach the table before the answer comes.
    pub bucket: Option<String>,
}

/// A time that is known: the sample's truthiness, so 0 is not.
fn known(at: Option<f64>) -> Option<f64> {
    at.filter(|at| *at != 0.0 && !at.is_nan())
}

/// Has the window rolled since the reading? Absent on either side is not a roll, and neither is one reported again a
/// little later.
fn jumped(reading: &Windows, window: &str, reset_at: Option<f64>) -> bool {
    matches!((reading.get(window), reset_at), (Some(seen), Some(at)) if at - seen > ROLLOVER_MIN_JUMP_MS)
}

impl AccountManager {
    // ── Settings ─────────────────────────────────────────────

    /// `preferSoonestWeeklyReset`: keep traffic on the account whose governing week resets soonest. Only a literal
    /// `true` turns it on.
    pub fn set_prefer_soonest_weekly_reset(&self, enabled: &Value) {
        self.prefer_soonest_weekly_reset.set(*enabled == true);
    }

    /// `switchOnSessionReset`: move to an account whose 5-hour window has just reset. Only a literal `false` turns it
    /// off.
    pub fn set_switch_on_session_reset(&self, enabled: &Value) {
        self.switch_on_session_reset.set(*enabled != false);
    }

    /// The `adaptiveDistribution` block, already validated. The learners keep what they have learned.
    pub fn set_adaptive(&self, adaptive: &Value) {
        let options = AdaptiveOptions::from_validated(adaptive);
        self.burn_rate_learner.borrow_mut().configure(options);
        self.concurrency_learner.borrow_mut().configure(options);
        self.apply_adaptive_settings();
        // Its rows were scored with the old settings.
        self.adaptive_stats_cache.replace(None);
    }

    /// The fields the manager reads off the adaptive settings directly.
    pub(super) fn apply_adaptive_settings(&self) {
        let options = self.burn_rate_learner.borrow().opts;
        self.scoring.set(options.scoring);
        self.pressure_five_hour.set(options.pressure_five_hour);
        self.five_hour_soft_margin.set(options.five_hour_soft_margin);
    }

    /// The `expiryRouting` block, at construction and on every reload.
    pub fn set_expiry_routing(&self, cfg: &Value) {
        let watching = self.watches_rollover();
        self.expiry_routing.set(resolve_expiry_routing(cfg));
        // No observation outlives a time the feature was off: every one is dropped, and none is written meanwhile.
        if !self.watches_rollover() {
            self.current_obs.replace(None);
            self.session_tracker.borrow_mut().clear_observations();
            return;
        }
        // Only the transition takes first readings; the same setting applied again reads nothing.
        if watching {
            return;
        }
        if let Some(current) = self.account(self.current_index.get()) {
            self.first_sight_on(&self.current_observation(), &current);
        }
        let pins = self.session_tracker.borrow_mut().live_pins(now_ms());
        for (session_id, bucket, idx) in pins {
            let obs = self.session_tracker.borrow_mut().refs_for(session_id.as_str(), bucket.as_str(), true, now_ms());
            if let (Some(obs), Some(account)) = (obs, self.account(idx)) {
                self.first_sight_on(&obs, &account);
            }
        }
    }

    /// Whether rollover readings are taken at all.
    pub(super) fn watches_rollover(&self) -> bool {
        let routing = self.expiry_routing.get();
        routing.enabled && routing.preempt
    }

    /// `this._currentObs ??= newObservation()`.
    pub(super) fn current_observation(&self) -> ObservationRef {
        self.current_obs.borrow_mut().get_or_insert_with(Rc::default).clone()
    }

    // ── Deadlines ────────────────────────────────────────────

    /// With `preferSoonestWeeklyReset` on, the available account of the same priority whose deadline comes sooner than
    /// `account`'s own by more than a minute, the soonest of them. An account whose reset is unknown never preempts: it
    /// may well reset later.
    pub(super) fn sooner_reset_preemptor(&self, account: &AccountRef, ask: Ask<'_>) -> Option<AccountRef> {
        if !self.prefer_soonest_weekly_reset.get() || self.is_manual_choice(account, None) {
            return None;
        }
        let now = now_ms();
        let mut soonest = known(self.ranking_reset(account, ask.model, now))? - SOONER_RESET_MARGIN_MS;
        let mut best = None;
        for a in self.list() {
            if a == *account
                || ask.excludes(&a)
                || a.priority() != account.priority()
                || !self.is_available(&a, ask.model, ask.advisor)
            {
                continue;
            }
            let Some(reset) = known(self.ranking_reset(&a, ask.model, now)).filter(|reset| *reset > now) else {
                continue;
            };
            if reset < soonest {
                soonest = reset;
                best = Some(a);
            }
        }
        best
    }

    /// The moment the account's unspent week is lost: `weekly_reset`, or the account's end time when that is still
    /// ahead and comes first. For ranking only: rollover compares the window's own reset, and nothing reads this to
    /// decide whether an account may serve.
    pub(super) fn deadline(&self, account: &AccountRef, weekly_reset: Option<f64>, now: f64) -> Option<f64> {
        let Some(ends_at) = account.borrow().ends_at.filter(|at| *at > now) else { return weekly_reset };
        match known(weekly_reset) {
            Some(reset) => Some(reset.min(ends_at)),
            // The unknown reset is a week away at most, so an end beyond that says nothing sooner.
            None => (ends_at < now + WEEKLY_WINDOW_SECONDS * 1000.0).then_some(ends_at),
        }
    }

    /// The account's deadline for `model`, `None` when it is not known here: the reset of the governing window with
    /// expiry routing on, of the family's named one without.
    pub(super) fn ranking_reset(&self, account: &AccountRef, model: Option<&str>, now: f64) -> Option<f64> {
        let weekly = if self.expiry_routing.get().enabled {
            self.governing_window(account, model).reset_at
        } else {
            self.governing_weekly_reset(&account.borrow(), model)
        };
        self.deadline(account, weekly, now)
    }

    /// The same as a sort key, where an unknown reset comes first: using the account is how it is learned.
    pub(super) fn ranked_reset(&self, account: &AccountRef, model: Option<&str>, now: f64) -> f64 {
        known(self.ranking_reset(account, model, now)).unwrap_or(f64::NEG_INFINITY)
    }

    // ── Pressure ─────────────────────────────────────────────

    /// The bucket a request bucket resolves to on this account: its own when the account reports it, else the shared
    /// week. Decided by the utilization alone.
    fn window_for_bucket(account: &Account, bucket: String) -> String {
        if account.quota.utilization(&bucket).is_none() { "unified7d".into() } else { bucket }
    }

    /// The window that governs `model`: read by the gate's ratio, the band, the tiebreak and the rollover alike. A
    /// family without a bucket of its own may be metered by a learned scoped one; of the two the more spent governs,
    /// and between equals the one that runs out first.
    pub(crate) fn governing_window(&self, account: &AccountRef, model: Option<&str>) -> GoverningWindow {
        let bucket = self.weekly_bucket_for(model);
        let shared = bucket == "unified7d";
        let a = account.borrow();
        let key = Self::window_for_bucket(&a, bucket);
        let flat =
            GoverningWindow { utilization: a.quota.utilization(&key), reset_at: a.quota.reset_of(&key), window: key };
        if !shared {
            return flat;
        }
        let Some((used, reset_at)) =
            self.scoped_weekly(&a, model).and_then(|scoped| Some((scoped.utilization?, scoped.reset_at)))
        else {
            return flat;
        };
        let scoped =
            GoverningWindow { window: format!("scoped:{}", model_family(model)), utilization: Some(used), reset_at };
        let Some(flat_used) = flat.utilization else { return scoped };
        if flat_used > used {
            return flat;
        }
        if flat_used < used {
            return scoped;
        }
        match (flat.reset_at, scoped.reset_at) {
            (None, _) => scoped,
            (_, None) => flat,
            (Some(flat_at), Some(scoped_at)) => {
                if scoped_at < flat_at {
                    scoped
                } else {
                    flat
                }
            }
        }
    }

    /// Headroom in the governing window per second until it resets, for status; `None` when either half is unknown.
    pub(super) fn expiry_pressure(&self, account: &AccountRef, model: Option<&str>, now: f64) -> Option<f64> {
        match self.pressure_variant(account, model, now) {
            Pressure::Known { value } => Some(value),
            Pressure::Absent { .. } => None,
        }
    }

    pub(super) fn pressure_variant(&self, account: &AccountRef, model: Option<&str>, now: f64) -> Pressure {
        pressure_of(&self.band_account(account, model, now), now)
    }

    /// What the "pressure" scoring prices the account at: the band's own figure, with what the band leaves open priced
    /// too, so that every candidate gets a score. No reading, or a reset that has passed, is a fresh window: at 0 it
    /// would starve the roomiest account.
    pub(super) fn placement_pressure(&self, account: &AccountRef, model: Option<&str>, now: f64) -> f64 {
        let seen = self.band_account(account, model, now);
        // A fresh window lasts a week, unless the account ends first.
        let fresh = || {
            let end = self.deadline(account, Some(now + WEEKLY_WINDOW_SECONDS * 1000.0), now).unwrap_or(f64::NAN);
            self.fresh_spendable(&account.borrow(), model) / ((end - now) / 1000.0)
        };
        match pressure_of(&seen, now) {
            Pressure::Known { value } if value > 0.0 || seen.reset_at.is_some_and(|at| at > now) => value,
            Pressure::Known { .. } => fresh(),
            Pressure::Absent { reason: AbsentReason::NoUtilization, .. } => fresh(),
            Pressure::Absent { reason: AbsentReason::NoReset, lower_bound } => lower_bound.unwrap_or(0.0),
            Pressure::Absent { .. } => 0.0,
        }
    }

    /// The 5-hour utilization while its reset is still ahead; anything else says nothing about the window the account
    /// is in now.
    fn live_five_hour_use(account: &Account, now: f64) -> Option<f64> {
        let q = &account.quota;
        q.unified_5h.filter(|used| used.is_finite() && q.unified_5h_reset.is_some_and(|at| at > now))
    }

    /// The exclusions widened by the accounts `fiveHourSoftMargin` keeps new sessions off: those of the top priority
    /// tier whose 5-hour use has come within the margin of their cap. Otherwise the window goes unseen until the
    /// account cannot serve, and then every session on it moves at once and loses its cache. A preference: it never
    /// empties the tier.
    pub(super) fn without_five_hour_soft(&self, ask: Ask<'_>) -> Option<HashSet<i64>> {
        let same = || ask.exclude.cloned();
        let margin = self.five_hour_soft_margin.get();
        if margin <= 0.0
            || self.distribution_mode.get() != DistributionMode::Adaptive
            || self.scoring.get() != Scoring::Pressure
        {
            return same();
        }
        let now = now_ms();
        let candidates = self.available(ask);
        let top = super::top_priority(&candidates);
        let tier: Vec<_> = candidates.into_iter().filter(|a| a.priority() == top).collect();
        let over: Vec<i64> = tier
            .iter()
            .filter(|a| {
                let a = a.borrow();
                let limit = self.cap_for("unified5h", &a).unwrap_or(1.0).min(1.0) - margin;
                Self::live_five_hour_use(&a, now).is_some_and(|used| used >= limit)
            })
            .map(AccountRef::index)
            .collect();
        if over.is_empty() || over.len() == tier.len() {
            return same();
        }
        Some(super::widened(ask.exclude, over))
    }

    /// What `pressureFiveHour` scales a score by: the share of the 5-hour room still free, under the lower of the
    /// account's cap and threshold. Without a live reading nothing is scaled.
    pub(super) fn five_hour_factor(&self, account: &Account, now: f64) -> f64 {
        let Some(used) = Self::live_five_hour_use(account, now) else { return 1.0 };
        let cap = self.cap_for("unified5h", account).unwrap_or(f64::INFINITY);
        five_hour_headroom_fraction(used, cap.min(self.threshold_for("unified5h", Some(account))))
    }

    /// The room a new window offers: the lowest of the caps on the shared week and the family's, and 1.
    fn fresh_spendable(&self, account: &Account, model: Option<&str>) -> f64 {
        let cap = |bucket: &str| self.cap_for(bucket, account).unwrap_or(1.0);
        cap("unified7d").min(cap(&self.weekly_bucket_for(model))).clamp(0.0, 1.0)
    }

    /// Each candidate's pressure as a sort key; the same for all with expiry routing off.
    pub(super) fn ranked_pressures(&self, candidates: &[AccountRef], model: Option<&str>, now: f64) -> Vec<f64> {
        if !self.expiry_routing.get().enabled {
            let absent = Pressure::Absent { reason: AbsentReason::ExpiryRoutingOff, lower_bound: None };
            return vec![pressure_rank(&absent); candidates.len()];
        }
        candidates.iter().map(|a| pressure_rank(&self.pressure_variant(a, model, now))).collect()
    }

    /// Which candidates are known to be nearly spent although their reset is not: 1 sorts behind 0. Load is compared
    /// before pressure, so without this an account measured at 95% would win on having fewer sessions. One without any
    /// reading is never held off.
    pub(super) fn below_band_floor(&self, candidates: &[AccountRef], model: Option<&str>, now: f64) -> Vec<u8> {
        let none = || vec![0; candidates.len()];
        if !self.expiry_routing.get().enabled {
            return none();
        }
        let snapshot = self.band_snapshot(candidates, model, now);
        let bounds: Vec<Option<f64>> = snapshot
            .accounts
            .iter()
            .map(|a| match pressure_of(a, now) {
                Pressure::Absent { lower_bound, .. } => lower_bound,
                Pressure::Known { .. } => None,
            })
            .collect();
        // A pool where every account is without a reset has no band; the best bound is the bar then.
        let floor = match decide_band(&snapshot) {
            BandDecision::Banded { floor, .. } => floor,
            BandDecision::Passthrough { .. } => bounds.iter().flatten().fold(f64::NEG_INFINITY, |max, b| max.max(*b)),
        };
        if !floor.is_finite() {
            return none();
        }
        bounds.iter().map(|bound| u8::from(bound.is_some_and(|b| b < floor))).collect()
    }

    /// The accounts one selection pass may choose from: those that can serve the request, narrowed to the top pressure
    /// band with expiry routing on. Every loop takes its candidates here.
    pub(super) fn banded_candidates(&self, ask: Ask<'_>) -> Vec<AccountRef> {
        self.top_pressure_band(self.available(ask), ask.model)
    }

    /// The candidates within the tolerance of the best pressure in the top priority tier. Never empty for a non-empty
    /// input.
    pub(super) fn top_pressure_band(&self, candidates: Vec<AccountRef>, model: Option<&str>) -> Vec<AccountRef> {
        match decide_band(&self.band_snapshot(&candidates, model, now_ms())) {
            BandDecision::Passthrough { .. } => candidates,
            BandDecision::Banded { keep, .. } => {
                let by_index: HashMap<i64, &AccountRef> = candidates.iter().map(|a| (a.index(), a)).collect();
                keep.iter().filter_map(|index| by_index.get(index).copied().cloned()).collect()
            }
        }
    }

    pub(super) fn band_snapshot(&self, candidates: &[AccountRef], model: Option<&str>, now: f64) -> BandSnapshot {
        let routing = self.expiry_routing.get();
        BandSnapshot {
            now,
            enabled: routing.enabled,
            tolerance: routing.tolerance,
            accounts: candidates.iter().map(|a| self.band_account(a, model, now)).collect(),
        }
    }

    /// One account as the band sees it; both halves of the ratio come from the one governing window.
    fn band_account(&self, account: &AccountRef, model: Option<&str>, now: f64) -> BandAccount {
        let GoverningWindow { window, utilization, reset_at } = self.governing_window(account, model);
        BandAccount {
            index: account.index(),
            priority: account.priority(),
            utilization,
            reset_at: self.deadline(account, known(reset_at), now),
            limit: self.spend_limit(&account.borrow(), &window, utilization),
        }
    }

    /// How far the governing window may be spent under the account's caps, as a level of that window; `None` without a
    /// cap. A family window is bound by its own cap and by the shared week's, since family spend meters in both.
    fn spend_limit(&self, account: &Account, window: &str, used: Option<f64>) -> Option<f64> {
        if account.max_usage.is_null() {
            return None;
        }
        // A scoped window stands in for a family that the shared week meters.
        let key = if window.starts_with("scoped:") { "unified7d" } else { window };
        let own = self.cap_for(key, account);
        let (Some(used), Some(cap_weekly)) = (used, self.cap_for("unified7d", account)) else { return own };
        if key == "unified7d" {
            return own;
        }
        let room = match account.quota.unified_7d {
            Some(weekly) => (cap_weekly - weekly).max(0.0),
            // Unread is unknown, not zero, but no reading could leave more than the cap itself. A plan that states no
            // week has none for the family's spend to count against.
            None if account.quota.weekly_window_stated != Some(false) => cap_weekly,
            None => return own,
        };
        Some(own.unwrap_or(1.0).min(used + room))
    }

    // ── Rollover ─────────────────────────────────────────────

    /// A request arrived to find traffic resting on the account: take or advance the reading of this sticky choice.
    /// Nothing here releases a held roll, since arriving is not being served.
    fn rest_on(&self, obs: &ObservationRef, account: &AccountRef, model: Option<&str>) {
        let mut obs = obs.borrow_mut();
        let index = account.index();
        if obs.idx != Some(index) {
            // A reading that names nobody is what a removal leaves behind, and no cursor moved for `first_sight_on` to
            // run on: this is the arrival, and a roll still owed to the account is handed back.
            if obs.idx.is_none()
                && let Some(back) = find_held(obs.unescaped.as_deref(), |h| h.idx == index).cloned()
            {
                self.move_obs(&mut obs, index);
                obs.windows = back.windows;
                obs.handed_back = Some(self.account_windows(account));
                obs.unescaped = drop_held(obs.unescaped.as_deref(), index);
                return;
            }
            // The roll belongs to the fleet whose reading it preserves; one no walk has moved names none, and the fleet
            // that observes the roll takes it.
            let owed = self.rolled_away(&obs).map(|(idx, windows)| Hold {
                // Stamped below, by the move that escapes it.
                kind: HoldKind::HandBack,
                idx,
                windows,
                provider: obs.provider.clone().or_else(|| self.selecting_fleet()),
                prev: None,
            });
            self.move_obs(&mut obs, index);
            // Every account the traffic is still away from keeps its own roll, one each, the newest.
            if let Some(owed) = owed {
                let prev = drop_held(obs.unescaped.as_deref(), owed.idx);
                obs.unescaped = Some(Box::new(Hold { kind: HoldKind::Preemption { r#gen: obs.r#gen }, prev, ..owed }));
            }
            // Whole, from every window the account presents, so that one that comes back is a first sight.
            obs.windows = self.account_windows(account);
            return;
        }
        let win = self.governing_window(account, model);
        let Some(reset_at) = win.reset_at else { return };
        // Never forward over a roll this choice has not escaped: that would adopt the week the account has just gained
        // and park the fleet on it. The next request asks again.
        if jumped(&obs.windows, &win.window, win.reset_at) {
            return;
        }
        // Only the window this request was governed by is advanced; it is no evidence about the others. One that has
        // appeared since is taken, which discards nothing.
        obs.windows.insert(win.window, reset_at);
        for (window, reset) in self.account_windows(account) {
            obs.windows.entry(window).or_insert(reset);
        }
    }

    /// The one write an aim may make, and it must discard nothing: a choice that has never named an account, or whose
    /// account has not rolled, takes a fresh reading; one whose account has rolled is left alone. An arrival at an
    /// account the chain still owes a roll hands that roll back.
    pub(super) fn first_sight_on(&self, obs: &ObservationRef, account: &AccountRef) {
        let mut obs = obs.borrow_mut();
        let index = account.index();
        if obs.idx == Some(index) {
            return;
        }
        // Matched on the account alone: handing a roll back to the one that owes it is a restoration, not a settlement
        // by anyone.
        let Some(owed) = find_held(obs.unescaped.as_deref(), |h| h.idx == index).cloned() else {
            let left = obs.idx.and_then(|idx| self.account(idx));
            if left.is_some_and(|left| self.any_jumped(&obs.windows, &left)) {
                return;
            }
            self.move_obs(&mut obs, index);
            obs.windows = self.account_windows(account);
            return;
        };
        // The account being left may have rolled too, and the restore replaces its reading: chained like any other.
        let displaced = self.rolled_away(&obs).map(|(idx, windows)| Hold {
            // A move back is no evidence about the account it leaves, so it carries no stamp.
            kind: HoldKind::HandBack,
            idx,
            windows,
            provider: obs.provider.clone().or_else(|| owed.provider.clone()).or_else(|| self.selecting_fleet()),
            prev: None,
        });
        self.move_obs(&mut obs, index);
        obs.windows = owed.windows;
        obs.handed_back = Some(self.account_windows(account));
        // The reading handed back is the one the hold's fleet established.
        obs.provider = obs.provider.take().or(owed.provider);
        obs.unescaped = drop_held(obs.unescaped.as_deref(), index);
        if let Some(displaced) = displaced {
            let prev = drop_held(obs.unescaped.as_deref(), displaced.idx);
            obs.unescaped = Some(Box::new(Hold { prev, ..displaced }));
        }
    }

    /// The account and the windows of a reading that is about to be replaced although its account has rolled.
    fn rolled_away(&self, obs: &Observation) -> Option<(i64, Windows)> {
        let idx = obs.idx?;
        let leaving = self.account(idx)?;
        self.new_roll(obs, &leaving).then(|| (idx, obs.windows.clone()))
    }

    /// The provider of the selection that is running, as a reading keeps it.
    fn selecting_fleet(&self) -> Option<String> {
        self.selecting_provider.get().map(|p| p.as_str().to_string())
    }

    /// The stamp scopes a confirmation: a request that selected before this move, or after a later one, is no evidence
    /// here. A move inside a selection makes the reading that fleet's.
    fn move_obs(&self, obs: &mut Observation, index: i64) {
        self.obs_gen.set(self.obs_gen.get() + 1);
        obs.idx = Some(index);
        obs.r#gen = self.obs_gen.get();
        obs.handed_back = None;
        obs.provider = self.selecting_fleet();
    }

    /// Whether any window of the reading has rolled on its account.
    fn any_jumped(&self, reading: &Windows, account: &AccountRef) -> bool {
        self.account_windows(account).iter().any(|(window, at)| jumped(reading, window, Some(*at)))
    }

    /// Whether a window has rolled that the reading was not handed back for: a hand-back records the windows as they
    /// stood then, so the roll it restores is not found again.
    fn new_roll(&self, obs: &Observation, account: &AccountRef) -> bool {
        let Some(handed_back) = &obs.handed_back else { return self.any_jumped(&obs.windows, account) };
        self.account_windows(account).iter().any(|(window, at)| {
            jumped(&obs.windows, window, Some(*at))
                && (!handed_back.contains_key(window) || jumped(handed_back, window, Some(*at)))
        })
    }

    /// The stamps a request selects under, read before the walk: a move the walk makes is the request arriving, and only
    /// traffic found at rest can confirm a stay. `None` with the feature off.
    pub fn observed_generation(&self, session_id: Option<&str>, model: Option<&str>) -> Option<ObservedGeneration> {
        if !self.watches_rollover() {
            return None;
        }
        let session_id = session_id.filter(|id| !id.is_empty());
        let bucket = session_id.map(|_| self.weekly_bucket_for(model));
        let pin =
            bucket.as_deref().and_then(|b| self.session_tracker.borrow_mut().refs_for(session_id, b, false, now_ms()));
        Some(ObservedGeneration {
            current: self.current_obs.borrow().as_ref().map(|obs| obs.borrow().r#gen),
            pin: pin.map(|obs| obs.borrow().r#gen),
            bucket,
        })
    }

    /// The account served, with a status below 400, a request that selected under these stamps: release the roll that
    /// the move there escaped.
    pub fn confirm_stay(
        &self,
        account: &AccountRef,
        carried: Option<&ObservedGeneration>,
        session_id: Option<&str>,
        provider: Option<Provider>,
    ) {
        let Some(carried) = carried.filter(|_| self.watches_rollover()) else { return };
        let current = self.current_obs.borrow().clone();
        self.release_held(current.as_ref(), account, carried.current, provider);
        if let (Some(session_id), Some(bucket)) = (session_id.filter(|id| !id.is_empty()), &carried.bucket) {
            let pin = self.session_tracker.borrow_mut().refs_for(session_id, bucket, false, now_ms());
            self.release_held(pin.as_ref(), account, carried.pin, provider);
        }
    }

    /// Settle the roll the confirmed move escaped. Every other roll of the chain waits for its own.
    fn release_held(
        &self,
        obs: Option<&ObservationRef>,
        account: &AccountRef,
        carried: Option<u64>,
        provider: Option<Provider>,
    ) {
        let (Some(obs), Some(carried), Some(provider)) = (obs, carried, provider) else { return };
        let mut obs = obs.borrow_mut();
        let index = account.index();
        if obs.idx != Some(index) || obs.r#gen != carried {
            return;
        }
        let provider = provider.as_str();
        let held = obs.unescaped.as_deref();
        let owed =
            find_held(held, |h| h.kind == HoldKind::Preemption { r#gen: carried }).map(|h| (h.idx, h.provider.clone()));
        // Being served on the account that still owes the roll is the arrival the hold was waiting for, whatever move
        // stamped it; for its own fleet only.
        let own = find_held(held, |h| h.idx == index && h.provider.as_deref() == Some(provider)).is_some();
        if own {
            obs.unescaped = drop_held(obs.unescaped.as_deref(), index);
        }
        let Some((owed_idx, owed_fleet)) = owed else { return };
        // A subscription of the hold's own fleet serves no other; anywhere else the account has one reading for whoever
        // it serves, so any of them settles the roll.
        let settled_by_any = owed_fleet.as_deref().is_some_and(|fleet| {
            let a = account.borrow();
            !(is_subscription_account(&*a) && provider_of(&*a).as_str() == fleet)
        });
        if owed_fleet.as_deref() == Some(provider) || settled_by_any {
            obs.unescaped = drop_held(obs.unescaped.as_deref(), owed_idx);
        }
    }

    /// The reading for the current account, taken before anything in a selection can move the cursor. Not for one that
    /// this request has tried: that is a failed attempt coming back.
    pub(super) fn rest_on_current(&self, ask: Ask<'_>) {
        if !self.watches_rollover() {
            return;
        }
        if let Some(resting) = self.account(self.current_index.get()).filter(|a| !ask.excludes(a)) {
            self.rest_on(&self.current_observation(), &resting, ask.model);
        }
    }

    /// The same for a session's pin on the bucket this request is governed by.
    pub(super) fn rest_on_pin(&self, session_id: &str, ask: Ask<'_>) {
        if !self.watches_rollover() {
            return;
        }
        let bucket = self.weekly_bucket_for(ask.model);
        let now = now_ms();
        let pinned = self.session_tracker.borrow_mut().pinned_account(session_id, &bucket, now);
        let Some(account) = pinned.and_then(|idx| self.account(idx)).filter(|a| !ask.excludes(a)) else { return };
        let obs = self.session_tracker.borrow_mut().refs_for(session_id, &bucket, true, now);
        if let Some(obs) = obs {
            self.rest_on(&obs, &account, ask.model);
        }
    }

    /// Whether the account of a session's pin has rolled over since traffic was last found resting there.
    pub(crate) fn pin_rolled_over(&self, session_id: &str, pinned: &AccountRef, model: Option<&str>) -> bool {
        let bucket = self.weekly_bucket_for(model);
        let obs = self.session_tracker.borrow_mut().refs_for(session_id, &bucket, false, now_ms());
        obs.is_some_and(|obs| self.rolled_over(&obs, pinned, model))
    }

    /// The same for the shared current account.
    pub(crate) fn current_rolled_over(&self, current: &AccountRef, model: Option<&str>) -> bool {
        let obs = self.current_obs.borrow().clone();
        obs.is_some_and(|obs| self.rolled_over(&obs, current, model))
    }

    fn rolled_over(&self, obs: &ObservationRef, account: &AccountRef, model: Option<&str>) -> bool {
        let obs = obs.borrow();
        if obs.idx != Some(account.index()) {
            return false;
        }
        let win = self.governing_window(account, model);
        jumped(&obs.windows, &win.window, win.reset_at)
    }

    /// Say that a rollover fired and the traffic stayed, once a minute per account, window and reason: else the log
    /// reads the same whether nothing rolled over or a rollover cannot resolve.
    pub(super) fn note_held_rollover(&self, account: &AccountRef, ask: Ask<'_>) {
        let window = self.governing_window(account, ask.model).window;
        let elsewhere = self
            .list()
            .iter()
            .any(|a| a != account && !ask.excludes(a) && self.is_available(a, ask.model, ask.advisor));
        let (reason, why) = if elsewhere {
            ("ranks-best", "and still ranks best for it — staying there")
        } else {
            ("none-eligible", "but no eligible account can take that traffic — still routing there")
        };
        let key = format!("{}:{window}:{reason}", account.index());
        let now = now_ms();
        if self.rollover_held_log_at.borrow().get(&key).is_some_and(|until| now < *until) {
            return;
        }
        self.rollover_held_log_at.borrow_mut().insert(key, now + 60_000.0);
        console_log!(
            "[TeamRouter] Account \"{}\" rolled over its {window} window {why}",
            safe_line(&account.name(), 64)
        );
    }

    /// Every named window the account presents, with its reset: the bucket of each family and of each route, and the
    /// learned scoped ones, whether or not they govern anything now.
    pub(super) fn account_windows(&self, account: &AccountRef) -> Windows {
        let a = account.borrow();
        let routes = self.routes.borrow();
        let buckets = WEEKLY_BUCKET_KEYS.into_iter().chain(routes.iter().filter_map(|r| r.bucket.as_deref()));
        let mut out = Windows::new();
        for bucket in buckets {
            let window = Self::window_for_bucket(&a, bucket.into());
            if let Some(reset) = a.quota.reset_of(&window) {
                out.insert(window, reset);
            }
        }
        for (family, scoped) in &a.quota.scoped_weekly {
            if let Some(reset) = scoped.reset_at {
                out.insert(format!("scoped:{family}"), reset);
            }
        }
        out
    }
}
