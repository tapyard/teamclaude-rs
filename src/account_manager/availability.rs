//! Whether an account can serve (`src/account-manager.js`, 4068–4220 and 4501–4810).
//!
//! `unavailable_reason` is the one gate: whatever places a request asks it. It is not pure: a window or a hold that has
//! run out is cleared by the check that finds it.

use serde_json::{Value, json};

use super::select::Ask;
use super::thresholds::used_share;
use super::{Account, AccountManager, AccountRef, AccountStatus, AdvisorEligibility, WindowReading};
use crate::account_refusal::is_refused;
use crate::clock::now_ms;
use crate::console_log;
use crate::js::date::iso_string;
use crate::model::{gating_utilization, model_family};
use crate::provider::{Provider, provider_of};
use crate::safe_text::safe_line;
use crate::tool_sanitize::strips_advisor_tool;

/// What `unavailable_reason_for` is asked for.
#[derive(Clone, Copy, Debug, Default)]
pub struct AvailabilityQuery {
    /// This request is the one that asks again after a family refusal.
    pub recheck_family: bool,
    /// A pin names the account: the rules of placement (disabled, cordoned, routes) are not asked.
    pub named: bool,
}

impl AccountManager {
    /// The advisor's model, unless the account drops the advisor tool.
    pub(super) fn advisor_on<'a>(&self, account: &Account, advisor_model: Option<&'a str>) -> Option<&'a str> {
        advisor_model.filter(|m| !m.is_empty() && !strips_advisor_tool(&account.strip_request_fields))
    }

    pub fn is_available(&self, account: &AccountRef, model: Option<&str>, advisor_model: Option<&str>) -> bool {
        self.unavailable_reason(account, model, advisor_model).is_none()
    }

    /// Why the account cannot serve `model` right now, `None` when it can. It clears what has expired on the way.
    pub fn unavailable_reason(
        &self,
        account: &AccountRef,
        model: Option<&str>,
        advisor_model: Option<&str>,
    ) -> Option<&'static str> {
        self.unavailable_reason_for(account, model, advisor_model, AvailabilityQuery::default())
    }

    /// `unavailable_reason` with its options.
    ///
    /// One of `disabled`, `spend-capped`, `capped`, `entitlement`, `model-unsupported`, `credits-required`, `routing`,
    /// `credential`, `billing`, `throttled`, `exhausted`, `error`, `quota`, `upstream-rejected`, `local-only`, `route`,
    /// `advisor-stripped`, `advisor-capped`, `advisor-quota`, `advisor-route`, `cordoned`. The first that applies: caps
    /// stand above every passing state because they are decisions, and `cordoned` is last, so that it alone means that
    /// the account could serve but for the cordon.
    pub fn unavailable_reason_for(
        &self,
        account: &AccountRef,
        model: Option<&str>,
        advisor_model: Option<&str>,
        query: AvailabilityQuery,
    ) -> Option<&'static str> {
        let model = model.filter(|m| !m.is_empty());
        let advisor_model = advisor_model.filter(|m| !m.is_empty());
        if account.borrow().disabled && !query.named {
            return Some("disabled");
        }
        match self.cap_exceeded(account, model).as_deref() {
            Some("spend") => return Some("spend-capped"),
            Some(_) => return Some("capped"),
            None => {}
        }
        let now = now_ms();
        if self.entitlement_denied(account, now) {
            return Some("entitlement");
        }
        if self.model_denied(account, model, now) {
            return Some("model-unsupported");
        }
        if !query.recheck_family
            && (self.family_refused(account, model, now) || self.family_refused(account, advisor_model, now))
        {
            return Some("credits-required");
        }
        if self.routing_down(account, now) {
            return Some("routing");
        }
        if self.credential_held(account, now) {
            return Some("credential");
        }
        if self.is_billing_rejected(account.index(), now) {
            return Some("billing");
        }
        let hold = account.with(|a| a.rate_limited_until.filter(|_| a.status == AccountStatus::Throttled));
        if let Some(until) = hold {
            if now < until {
                return Some("throttled");
            }
            self.end_throttle(account, model, now);
        }
        match account.borrow().status {
            AccountStatus::Exhausted => return Some("exhausted"),
            AccountStatus::Error => return Some("error"),
            AccountStatus::Active | AccountStatus::Throttled => {}
        }
        // Only the shared 5-hour window and the week that governs this model. It expires stale windows, so it runs
        // before the verdict below is read.
        if self.is_near_quota(account, model) {
            return Some("quota");
        }
        {
            let a = account.borrow();
            // Upstream's own word that a shared window is spent; believing it saves the refused request.
            if a.quota.unified_status.as_deref() == Some("rejected") {
                return Some("upstream-rejected");
            }
            if a.local_ai && !query.named && !self.local_ai_claims(&a, model) {
                return Some("local-only");
            }
            if model.is_some() && !query.named && !self.route_allows(&a, model) {
                return Some("route");
            }
        }
        if advisor_model.is_some()
            && let Some(reason) = self.advisor_reason(account, advisor_model, query.named)
        {
            return Some(reason);
        }
        (account.borrow().cordoned && !query.named).then_some("cordoned")
    }

    /// What keeps the account from serving the advisor's model beside the request's own.
    fn advisor_reason(&self, account: &AccountRef, advisor_model: Option<&str>, named: bool) -> Option<&'static str> {
        if self.advisor_on(&account.borrow(), advisor_model).is_none() {
            // A pin is served, without the advisor.
            return (!named).then_some("advisor-stripped");
        }
        match self.family_cap_exceeded(account, advisor_model).as_deref() {
            Some("spend") => return Some("spend-capped"),
            Some(_) => return Some("advisor-capped"),
            None => {}
        }
        let a = account.borrow();
        if self.model_weekly_exhausted(&a, advisor_model) {
            return Some("advisor-quota");
        }
        (!named && !self.route_allows(&a, advisor_model)).then_some("advisor-route")
    }

    /// A 429's hold has run out. It is an hour at most, so it can end while the window that was spent still bars the
    /// account: the line says so.
    fn end_throttle(&self, account: &AccountRef, model: Option<&str>, now: f64) {
        account.update(|a| {
            a.status = AccountStatus::Active;
            a.rate_limited_until = None;
            a.throttled_at = None;
        });
        let barred = self.near_quota_bucket(account, model).map_or_else(String::new, |bucket| {
            let reset = account.borrow().quota.reset_of(&bucket).filter(|at| at.is_finite() && *at > now);
            let until = reset.map_or_else(String::new, |at| format!(" until {}", iso_string(at)));
            format!(" (still barred by its {bucket} quota{until})")
        });
        console_log!(
            "[TeamClaude] Account \"{}\" rate limit expired, marking active{barred}",
            safe_line(&account.name(), 64)
        );
    }

    /// The highest utilization among the windows that govern `model`, 0 when none is known: how spent an account is when
    /// a probe has to pick the least spent one.
    pub fn max_utilization(&self, account: &Account, model: Option<&str>) -> f64 {
        let q = &account.quota;
        let known = [
            q.unified_5h,
            self.governing_weekly(account, model),
            used_share(q.tokens_limit, q.tokens_remaining),
            used_share(q.requests_limit, q.requests_remaining),
        ];
        known.into_iter().flatten().fold(0.0, f64::max)
    }

    /// The weekly utilization that gates `model`: the higher of its family's window and the shared one, since family
    /// spend meters in both. `None` when neither is known.
    ///
    /// A gate only: a ratio of headroom to time must take both from one window (`governing_window`).
    pub fn governing_weekly(&self, account: &Account, model: Option<&str>) -> Option<f64> {
        let q = &account.quota;
        let key = self.weekly_bucket_for(model);
        if key != "unified7d" {
            return gating_utilization(&key, |bucket| q.utilization(bucket));
        }
        // No field of its own, but upstream may report a window scoped to this family.
        let scoped = self.scoped_weekly(account, model).and_then(|w| w.utilization);
        [q.unified_7d, scoped].into_iter().flatten().reduce(f64::max)
    }

    /// The learned weekly window scoped to `model`'s family.
    pub fn scoped_weekly(&self, account: &Account, model: Option<&str>) -> Option<WindowReading> {
        let family = model_family(model);
        if family == "other" { None } else { account.quota.scoped_weekly.get(family).copied() }
    }

    /// Whether the family's own weekly window is spent; `false` for a family without one. It leaves the shared one
    /// out on purpose: the callers ask whether the account can serve the family at all.
    pub(super) fn model_weekly_exhausted(&self, account: &Account, model: Option<&str>) -> bool {
        let key = self.weekly_bucket_for(model);
        key != "unified7d"
            && account.quota.utilization(&key).is_some_and(|used| used >= self.threshold_for(&key, Some(account)))
    }
}

/// Whether a request would go to an account, and what keeps it away when not; the words follow "<name> is".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Eligibility {
    pub eligible: bool,
    pub reason: Option<String>,
}

impl Eligibility {
    fn barred(reason: impl Into<String>) -> Self {
        Self { eligible: false, reason: Some(reason.into()) }
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({"eligible": self.eligible});
        if let Some(reason) = &self.reason {
            out["reason"] = json!(reason);
        }
        out
    }
}

impl AccountManager {
    /// Whether a request may be sent to an account that is otherwise out, to revalidate it: not one the operator took
    /// out, one with a broken token, or one under a live hold. A 429's hold is a snapshot that nothing revalidates while
    /// it lasts, so after a floor it may be asked.
    pub(crate) fn is_probeable(&self, account: &AccountRef) -> bool {
        let now = now_ms();
        let (out, throttled_at) = account.with(|a| {
            let out = a.disabled || a.cordoned || matches!(a.status, AccountStatus::Error | AccountStatus::Exhausted);
            let held = a.status == AccountStatus::Throttled && a.rate_limited_until.is_some_and(|until| now < until);
            (out, held.then(|| a.throttled_at.unwrap_or(0.0)))
        });
        !out && !self.held_out(account, now)
            && throttled_at.is_none_or(|at| now >= at + self.throttle_probe_floor_ms.get())
    }

    /// Whether a refusal that is still fresh keeps the account from being asked at all: its organization's, its
    /// proxy's, a 401's or billing's.
    pub(super) fn held_out(&self, account: &AccountRef, now: f64) -> bool {
        self.entitlement_denied(account, now)
            || self.routing_down(account, now)
            || self.credential_held(account, now)
            || self.is_billing_rejected(account.index(), now)
    }

    /// The reset of the week that governs `model`, else of the shared one. A tiebreak among accounts that can serve:
    /// it may name another bucket than `governing_weekly` took the maximum from, so nothing divides one by the other.
    pub(super) fn governing_weekly_reset(&self, account: &Account, model: Option<&str>) -> Option<f64> {
        let q = &account.quota;
        [
            q.reset_of(&self.weekly_bucket_for(model)),
            self.scoped_weekly(account, model).and_then(|w| w.reset_at),
            q.unified_7d_reset,
        ]
        .into_iter()
        .flatten()
        .find(|at| *at != 0.0)
    }

    /// Which of a pin's accounts, in its order, a request goes to: the first under its threshold, else the first held
    /// back by the threshold alone, which a pin may spend past. `None` when each is barred by something harder. Under
    /// `prefer` an advisor that bars every one is set aside.
    pub fn pin_list_choice(
        &self,
        accounts: &[AccountRef],
        model: Option<&str>,
        advisor_model: Option<&str>,
    ) -> Option<AccountRef> {
        let advisor_model = advisor_model.filter(|m| !m.is_empty());
        self.pin_list_pass(accounts, model, advisor_model).or_else(|| {
            let prefer = self.advisor_eligibility.get() == AdvisorEligibility::Prefer;
            (advisor_model.is_some() && prefer).then(|| self.pin_list_pass(accounts, model, None)).flatten()
        })
    }

    fn pin_list_pass(
        &self,
        accounts: &[AccountRef],
        model: Option<&str>,
        advisor_model: Option<&str>,
    ) -> Option<AccountRef> {
        let query = AvailabilityQuery { named: true, ..AvailabilityQuery::default() };
        let mut past = None;
        for account in accounts {
            match self.unavailable_reason_for(account, model, advisor_model, query) {
                None => return Some(account.clone()),
                Some("quota") if past.is_none() && !self.spent_for_pin(&account.borrow(), model) => {
                    past = Some(account.clone());
                }
                Some(_) => {}
            }
        }
        past
    }

    /// Whether a reading says that the account cannot serve `model` at all: a window at 100%, or upstream's verdict.
    fn spent_for_pin(&self, account: &Account, model: Option<&str>) -> bool {
        let q = &account.quota;
        q.unified_5h.is_some_and(|used| used >= 1.0)
            || self.governing_weekly(account, model).is_some_and(|used| used >= 1.0)
            || q.unified_status.as_deref() == Some("rejected")
    }

    /// Whether the account is the one the operator switched to, and rotation has not left it since, for traffic of
    /// `provider` (by default that of the running selection, else the account's own). The automatic rankings do not
    /// outrank it; what makes an account unable to serve still applies. The choice counts for the provider of the
    /// account only: a shared key picked for Claude says nothing about Codex.
    pub(super) fn is_manual_choice(&self, account: &AccountRef, provider: Option<Provider>) -> bool {
        let own = account.with(provider_of);
        self.manual_account.borrow().as_ref() == Some(account)
            && provider.or(self.selecting_provider.get()).unwrap_or(own) == own
    }

    /// The account that preempts `account` by priority. Within a tier nothing moves.
    pub(super) fn preempted_by(
        &self,
        account: &AccountRef,
        ask: Ask<'_>,
        provider: Option<Provider>,
    ) -> Option<AccountRef> {
        if self.is_manual_choice(account, provider) { None } else { self.outranked_by_priority(account, ask) }
    }

    /// The first available account with a strictly lower priority value, manual choice or not.
    pub(super) fn outranked_by_priority(&self, account: &AccountRef, ask: Ask<'_>) -> Option<AccountRef> {
        let priority = account.priority();
        self.list()
            .into_iter()
            .find(|a| self.is_available(a, ask.model, ask.advisor) && !ask.excludes(a) && a.priority() < priority)
    }

    /// Whether a request right now would go to the account, for those who record a choice and have to say whether it
    /// takes effect. It asks what selection asks. `manual_switch` is for a manual switch: with distribution on, new
    /// conversations do not read the choice, so a better priority takes them.
    pub fn eligibility(&self, index: i64, manual_switch: bool) -> Eligibility {
        let Some(account) = self.account(index) else { return Eligibility::barred("no such account") };
        let provider = account.with(provider_of);
        let nothing = Ask::default();
        if !self.is_available(&account, None, None) {
            // Past its threshold, but one of those that `preferExtraUsage` goes to ahead of API capacity.
            if self.preferred_fallback_tier(&account, nothing, provider).is_some()
                && self.manual_selection(nothing, provider).is_none_or(|manual| manual.pick.account == account)
            {
                return Eligibility { eligible: true, reason: None };
            }
            return Eligibility::barred(self.why_barred(&account));
        }
        if let Some(better) = self.preempted_by(&account, nothing, None) {
            return Eligibility::barred(format!("outranked by higher-priority account \"{}\"", better.name()));
        }
        if let Some(sooner) = self.sooner_reset_preemptor(&account, nothing) {
            // Which clock decided it: an end time is not explained by the weekly reset in the status row.
            let ending = self.ranking_reset(&sooner, None, now_ms()) == sooner.borrow().ends_at;
            let how = if ending { "which ends sooner" } else { "whose weekly quota resets sooner" };
            return Eligibility::barred(format!(
                "outranked by \"{}\", {how} (preferSoonestWeeklyReset)",
                sooner.name()
            ));
        }
        if manual_switch && self.distribute_sessions() {
            let foreign = self.exclude_other_providers(None, provider);
            if let Some(placed) = self.outranked_by_priority(&account, nothing.excluding(foreign.as_ref())) {
                return Eligibility::barred(format!(
                    "outranked by higher-priority account \"{}\" when distributeSessions places new conversations",
                    placed.name()
                ));
            }
        }
        Eligibility { eligible: true, reason: None }
    }

    fn why_barred(&self, account: &AccountRef) -> &'static str {
        let (disabled, status, refused) = account.with(|a| (a.disabled, a.status, is_refused(a)));
        if disabled {
            return "disabled";
        }
        match status {
            AccountStatus::Error if refused => return "refused by upstream",
            AccountStatus::Error => return "in an error state and needs a re-login",
            AccountStatus::Exhausted => return "out of quota",
            AccountStatus::Throttled => return "rate-limited",
            AccountStatus::Active => {}
        }
        match self.unavailable_reason(account, None, None) {
            Some("cordoned") => "cordoned, so it takes no new conversations",
            Some("capped") => "at its maxUsage cap",
            Some("spend-capped") => "at its maxSpend cap",
            Some("entitlement") => "refused by its organization for now",
            _ => "at or above the switch threshold",
        }
    }
}
