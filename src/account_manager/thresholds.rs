//! Thresholds and caps (`src/account-manager.js`, 1212–1514: `thresholdFor`, `capFor`, `capExceeded`, `_spendCapBinds`,
//! `capBars`, `pinBars`).
//!
//! A threshold is where rotation prefers another account, and a request that revalidates an exhausted pool may pass
//! it. A cap is the operator's budget: nothing passes it.

use serde_json::Value;

use super::{Account, AccountManager, AccountRef, AdvisorEligibility, DEFAULT_SWITCH_THRESHOLD};
use crate::clock::now_ms;
use crate::model::{resolve_max_usage, resolve_switch_threshold, spend_cap_reached};
use crate::provider::{Provider, can_serve_provider};

/// What `cap_bars` is asked for.
#[derive(Clone, Copy, Debug, Default)]
pub struct CapQuery {
    /// The operator named the account: a refused family is not asked about, upstream gives its own answer.
    pub pinned: bool,
    /// This request is the one that asks again after a family refusal.
    pub recheck_family: bool,
}

/// Whether a reading has reached its cap. A cap of 0 is reached with any reading and with none, since no request may
/// be sent to learn one.
fn at_cap(cap: Option<f64>, used: Option<f64>) -> bool {
    cap.is_some_and(|cap| cap <= 0.0 || used.is_some_and(|used| used >= cap))
}

/// A subscription window of an account past its money cap that may still bill: spent, or unknown although the plan
/// has not said that it meters no such window.
fn may_bill(utilization: Option<f64>, stated: Option<bool>) -> bool {
    // A NaN proves nothing.
    utilization.map_or(stated != Some(false), |u| u.is_nan() || u >= 1.0)
}

/// `1 - remaining / limit`, when both are known.
pub(super) fn used_share(limit: Option<f64>, remaining: Option<f64>) -> Option<f64> {
    Some(1.0 - remaining? / limit?)
}

impl AccountManager {
    /// The utilization at which `bucket` takes an account out of rotation: the account's own entry for the bucket, its
    /// own default, then the fleet's. Buckets are the quota's field names (`unified5h`, `unified7d`, `unified7dFable`,
    /// `unified7dSonnet`, `tokens`, `requests`).
    ///
    /// Takes the account by reference so that it may be asked from inside a borrow.
    pub fn threshold_for(&self, bucket: &str, account: Option<&Account>) -> f64 {
        let fleet = self.fleet_threshold_for(bucket);
        account.map_or(fleet, |a| resolve_switch_threshold(&a.switch_threshold, bucket, fleet))
    }

    /// The fleet's threshold for one bucket.
    pub(super) fn fleet_threshold_for(&self, bucket: &str) -> f64 {
        let set = match &*self.switch_threshold.borrow() {
            Value::Number(n) => n.as_f64(),
            table @ Value::Object(_) => {
                let own = &table[bucket];
                (if own.is_null() { &table["default"] } else { own }).as_f64()
            }
            _ => None,
        };
        set.unwrap_or(DEFAULT_SWITCH_THRESHOLD)
    }

    /// The one number that best represents the configured threshold.
    pub fn effective_threshold(&self) -> f64 {
        self.threshold_for("default", None)
    }

    /// The account's own cap (`maxUsage`) for a bucket, `None` when it has none: a bare number caps every bucket, a
    /// table those it lists and, with a `default`, the rest.
    pub fn cap_for(&self, bucket: &str, account: &Account) -> Option<f64> {
        resolve_max_usage(&account.max_usage, bucket)
    }

    /// The bucket that has reached the account's cap for `model`, `spend` for the money cap, or `None`.
    ///
    /// The shared windows cap every request, a family's window only that family. Both apply to a family request, since
    /// family spend meters in both: a budget on the shared week could otherwise be overrun by Fable alone.
    pub fn cap_exceeded(&self, account: &AccountRef, model: Option<&str>) -> Option<String> {
        if self.spend_cap_binds(account, model) {
            return Some("spend".into());
        }
        if account.borrow().max_usage.is_null() {
            return None;
        }
        // A window that has reset must not read as capped on a value that no longer applies.
        self.clear_expired_quotas(account);
        {
            let a = account.borrow();
            for bucket in ["unified5h", "unified7d"] {
                if at_cap(self.cap_for(bucket, &a), a.quota.utilization(bucket)) {
                    return Some(bucket.into());
                }
            }
        }
        if let Some(family) = self.family_cap_bucket(account, model) {
            return Some(family);
        }
        let a = account.borrow();
        let q = &a.quota;
        let standard = [
            ("tokens", used_share(q.tokens_limit, q.tokens_remaining)),
            ("requests", used_share(q.requests_limit, q.requests_remaining)),
        ];
        standard
            .into_iter()
            .find(|(bucket, used)| matches!((self.cap_for(bucket, &a), used), (Some(cap), Some(used)) if *used >= cap))
            .map(|(bucket, _)| bucket.into())
    }

    /// Whether the account has spent its money cap (`maxSpend`) this month; says nothing about a request.
    pub(super) fn spend_cap_reached(&self, account: &Account) -> bool {
        let Some(spend) = &account.quota.spend else { return false };
        account.max_spend.is_some()
            && spend_cap_reached(account.max_spend, spend.enabled, spend.used_minor, Some(spend.exponent))
    }

    /// Whether the money cap bars a request for `model`.
    ///
    /// The cap is on what the account bills, and a request served from included quota bills nothing. So past the cap
    /// it serves only what is provably free: every window the request meters is known and under 1.0. Unknown is not
    /// proof, except where the plan has said that it meters no such window. Utilization reaching 1.0 is what billing
    /// looks like in the readings; the margin is not the switch threshold, which is only a preference.
    pub(super) fn spend_cap_binds(&self, account: &AccountRef, model: Option<&str>) -> bool {
        if !self.spend_cap_reached(&account.borrow()) {
            return false;
        }
        self.clear_expired_quotas(account);
        {
            let a = account.borrow();
            let q = &a.quota;
            if q.unified_status.as_deref() == Some("rejected")
                || may_bill(q.unified_5h, q.session_window_stated)
                || may_bill(q.unified_7d, q.weekly_window_stated)
            {
                return true;
            }
        }
        self.family_spend_cap_binds(account, model)
    }

    /// The family half of `spend_cap_binds`: whether `model`'s own window is spent. An unknown one does not bind,
    /// unlike a shared one: most plans meter no such window, and the shared ones, already required known, govern.
    pub(super) fn family_spend_cap_binds(&self, account: &AccountRef, model: Option<&str>) -> bool {
        let key = self.weekly_bucket_for(model);
        let own = if key == "unified7d" { None } else { account.borrow().quota.utilization(&key) };
        let scoped = self.scoped_weekly(&account.borrow(), model).and_then(|w| w.utilization);
        [own, scoped].into_iter().flatten().any(|u| u >= 1.0)
    }

    /// The family window that has reached its cap for `model`, `spend` when the account is past its money cap and that
    /// window is not free, or `None`. For the advisor's model: the shared windows were already judged for the request's
    /// own.
    pub(super) fn family_cap_exceeded(&self, account: &AccountRef, model: Option<&str>) -> Option<String> {
        if self.spend_cap_reached(&account.borrow()) {
            self.clear_expired_quotas(account);
            if self.family_spend_cap_binds(account, model) {
                return Some("spend".into());
            }
        }
        if account.borrow().max_usage.is_null() {
            return None;
        }
        self.clear_expired_quotas(account);
        self.family_cap_bucket(account, model)
    }

    /// The family window metering `model` that is at its cap: the dedicated one, else the learned scoped one against
    /// the weekly cap, as `governing_weekly` reads them.
    pub(super) fn family_cap_bucket(&self, account: &AccountRef, model: Option<&str>) -> Option<String> {
        let key = self.weekly_bucket_for(model);
        let a = account.borrow();
        let cap = self.cap_for(&key, &a);
        if key != "unified7d" {
            return at_cap(cap, a.quota.utilization(&key)).then_some(key);
        }
        let scoped = self.scoped_weekly(&a, model).and_then(|w| w.utilization);
        (scoped.is_some() && at_cap(cap, scoped)).then(|| "scopedWeekly".into())
    }

    /// What bars this request from the account on every path a request can take, those included that pick an account
    /// without `unavailable_reason` (a probe, the paid fallback, a pin): a cap for the request's model, one for the
    /// advisor's family, a model its plan refuses (`model-unsupported`) or a family it wants usage credits for
    /// (`credits-required`). Under `advisorEligibility: "prefer"` the advisor's caps do not count.
    pub fn cap_bars(
        &self,
        account: &AccountRef,
        model: Option<&str>,
        advisor_model: Option<&str>,
        query: CapQuery,
    ) -> Option<String> {
        let advisor_model = self.advisor_on(&account.borrow(), advisor_model);
        if let Some(cap) = self.cap_exceeded(account, model) {
            return Some(cap);
        }
        if advisor_model.is_some()
            && self.advisor_eligibility.get() != AdvisorEligibility::Prefer
            && let Some(cap) = self.family_cap_exceeded(account, advisor_model)
        {
            return Some(cap);
        }
        let now = now_ms();
        if self.model_denied(account, model, now) {
            return Some("model-unsupported".into());
        }
        let refused = !query.pinned
            && !query.recheck_family
            && (self.family_refused(account, model, now) || self.family_refused(account, advisor_model, now));
        refused.then(|| "credits-required".into())
    }

    /// Why a hard pin to the account is not forwarded, `None` when it is: another provider's subscription, or a cap.
    pub fn pin_bars(
        &self,
        account: &AccountRef,
        model: Option<&str>,
        advisor_model: Option<&str>,
        provider: Provider,
    ) -> Option<String> {
        if !can_serve_provider(&*account.borrow(), provider) {
            return Some("provider".into());
        }
        self.cap_bars(account, model, advisor_model, CapQuery { pinned: true, ..CapQuery::default() })
    }
}
