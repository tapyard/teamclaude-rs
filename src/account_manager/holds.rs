//! Holds over refusals (`src/account-manager.js`, 340–400 and 1872–2238): an organization's policy, a model or a family
//! the plan does not serve, a rejected key, billing, the account's own proxy.
//!
//! A hold that has run out is noticed by the check that asks for it, which then says so and lifts it. The count behind
//! it stays, so that the next refusal in a row holds longer; only a served request, or a sign that the reason is gone,
//! forgets it.

use indexmap::IndexMap;
use serde_json::Value;

use super::{Account, AccountManager, AccountRef, BillingHold, EntitlementDenial, FamilyRefusal, ModelDenial};
use crate::account_routing::{RoutingProxy, routing_to_url};
use crate::api_credit::cycle_bounds;
use crate::clock::now_ms;
use crate::js::date::iso_string;
use crate::js::{self, is_safe_integer};
use crate::model::{family_label, model_family};
use crate::safe_text::safe_line;
use crate::{console_error, console_log};

const MINUTE_MS: f64 = 60_000.0;
const HOUR_MS: f64 = 60.0 * MINUTE_MS;

/// An organization's OAuth policy is not repaired by asking again at once, but it may change without a restart. By the
/// number of denials in a row, as every list of steps here.
const ENTITLEMENT_DENIAL_COOLDOWNS_SECONDS: [f64; 3] = [5.0 * 60.0, 15.0 * 60.0, 60.0 * 60.0];
const MODEL_DENIAL_COOLDOWNS_SECONDS: [f64; 3] = [5.0 * 60.0, 15.0 * 60.0, 60.0 * 60.0];
/// A key without a `credit` setting says nothing about when money returns.
const BILLING_REJECTION_COOLDOWNS_MS: [f64; 4] = [5.0 * MINUTE_MS, 15.0 * MINUTE_MS, HOUR_MS, 3.0 * HOUR_MS];
/// A credit renews "shortly after your plan payment is processed", so a refusal in the first days of a cycle may be
/// one that has not landed yet, and holding to the cycle's end would cost all of it.
const CREDIT_RENEWAL_GRACE_MS: f64 = 48.0 * HOUR_MS;
/// Proxies come back, and the first request after the hold is the one that finds out.
pub(super) const ROUTING_FAILURE_COOLDOWN_SECONDS: f64 = 30.0;
/// How long an API key sits out after a 401. A gateway answers one while its own upstream is down, with a key that is
/// good, so it is never taken out for good: a revoked key costs one failed-over request an hour.
pub const CREDENTIAL_REJECTED_COOLDOWNS_SECONDS: [f64; 4] = [60.0, 5.0 * 60.0, 15.0 * 60.0, 60.0 * 60.0];

/// Both tables are keyed by what a client asked for, so both are bounded.
const MAX_MODEL_DENIALS: usize = 32;
const MAX_FAMILY_REFUSALS: usize = 32;
const REFUSABLE_FAMILIES: [&str; 5] = ["fable", "sonnet", "opus", "haiku", "other"];

/// How long an account sits out a family its plan wants usage credits for. A plan without the family will not have it
/// soon; a spent included allowance is closer to a quota window.
pub fn family_refusal_hold_seconds(reason: &str) -> f64 {
    if reason == "allowance-spent" { 60.0 * 60.0 } else { 24.0 * 60.0 * 60.0 }
}

/// The step for the `count`-th refusal in a row; the last one repeats.
pub(super) fn step(steps: &[f64], count: u32) -> f64 {
    let last = steps.len().saturating_sub(1);
    steps.get((count.max(1) as usize - 1).min(last)).copied().unwrap_or(0.0)
}

/// The key a model's denial is kept under: the model exactly as the request named it, when it is a plain model name.
fn model_denial_key(model: &str) -> Option<&str> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-');
    ((1..=64).contains(&model.len()) && model.bytes().all(plain)).then_some(model)
}

/// The key of a family refusal: the family, or the exact model outside the known ones.
fn family_key(model: &str) -> &str {
    match model_family(Some(model)) {
        "other" => model,
        family => family,
    }
}

fn some_text(text: Option<&str>) -> Option<String> {
    text.filter(|t| !t.is_empty()).map(str::to_string)
}

/// An organization's denial, as the refused request brought it.
#[derive(Clone, Debug, Default)]
pub struct EntitlementRefusal {
    /// Upstream's message, already bounded.
    pub detail: Option<String>,
    /// `entitlement_epoch` when the request was sent: an answer to one already on its way when the last denial was
    /// counted does not count again.
    pub epoch: Option<u64>,
    /// In place of the step the count gives.
    pub seconds: Option<f64>,
}

/// Family refusals read back from the state file. It can be edited by hand, and a malformed entry must not bar a
/// family, so only what `mark_family_refused` could have written is kept.
pub(super) fn restore_family_refusals(saved: &Value) -> IndexMap<String, FamilyRefusal> {
    let mut out = IndexMap::new();
    let now = now_ms();
    for r in saved.as_array().into_iter().flatten().take(MAX_FAMILY_REFUSALS) {
        let number = |key: &str| r[key].as_f64().filter(|x| x.is_finite());
        let (Some(family), Some(reason)) = (r["family"].as_str(), r["reason"].as_str()) else { continue };
        if !REFUSABLE_FAMILIES.contains(&family) || !matches!(reason, "not-in-plan" | "allowance-spent") {
            continue;
        }
        let (Some(since), Some(count)) =
            (number("since"), number("count").filter(|c| is_safe_integer(*c) && *c >= 1.0))
        else {
            continue;
        };
        let until = number("until");
        if until.is_none() && !r["until"].is_null() {
            continue;
        }
        let model = some_text(r["model"].as_str());
        let key = if family == "other" {
            model.clone().filter(|m| model_family(Some(m)) == "other")
        } else {
            Some(family.to_string())
        };
        let Some(key) = key else { continue };
        let refusal = FamilyRefusal {
            family: family.into(),
            model,
            reason: reason.into(),
            detail: some_text(r["detail"].as_str().map(|d| safe_line(d, 200)).as_deref()),
            // An edited file cannot bar a family for longer than a refusal would.
            until: until.map(|at| at.min(now + family_refusal_hold_seconds(reason) * 1000.0)),
            since,
            count: count as u32,
            armed_at: number("armedAt").unwrap_or(since),
            // No request of the old process is alive to compare with.
            epoch: 0,
        };
        out.insert(key, refusal);
    }
    out
}

fn shown(account: &AccountRef) -> String {
    safe_line(&account.name(), 64)
}

impl AccountManager {
    // ── Organization policy ──────────────────────────────────

    /// Keep an account whose organization denies OAuth out of rotation for a while; the end of it, `None` when there is
    /// nothing to hold. A cooldown is extended, never shortened.
    pub fn mark_entitlement_denied(&self, index: i64, refusal: EntitlementRefusal) -> Option<f64> {
        let account = self.account(index)?;
        account.update(|a| {
            if refusal.epoch.is_some_and(|epoch| epoch < a.entitlement_epoch) {
                return a.entitlement_denied_until;
            }
            let now = now_ms();
            let prior = a.entitlement_denial.clone();
            let count = prior.as_ref().map_or(0, |p| p.count) + 1;
            let seconds = refusal.seconds.unwrap_or_else(|| step(&ENTITLEMENT_DENIAL_COOLDOWNS_SECONDS, count));
            if !(seconds.is_finite() && seconds > 0.0) {
                return None;
            }
            a.entitlement_epoch += 1;
            a.entitlement_denial = Some(EntitlementDenial {
                detail: some_text(refusal.detail.as_deref()).or(prior.as_ref().and_then(|p| p.detail.clone())),
                since: prior.map_or(now, |p| p.since),
                count,
            });
            a.entitlement_denied_until = Some((now + seconds * 1000.0).max(a.entitlement_denied_until.unwrap_or(0.0)));
            a.entitlement_denied_until
        })
    }

    /// A completion served for a request sent after the last denial, at `epoch`: the organization allows OAuth again.
    pub fn clear_entitlement_denied(&self, account: &AccountRef, epoch: u64) {
        if !self.holds(account) {
            return;
        }
        account.update(|a| {
            if a.entitlement_denial.is_some() && epoch >= a.entitlement_epoch {
                a.entitlement_denied_until = None;
                a.entitlement_denial = None;
            }
        });
    }

    pub(super) fn entitlement_denied(&self, account: &AccountRef, now: f64) -> bool {
        account.expect_unread();
        let Some(until) = account.borrow().entitlement_denied_until else { return false };
        if now < until {
            return true;
        }
        account.update(|a| a.entitlement_denied_until = None);
        console_log!("[TeamRouter] Account \"{}\" entitlement cooldown expired, marking available", shown(account));
        false
    }

    /// For callers outside selection. Always on the clock the cooldown was written by, since a check that finds it over
    /// ends it for rotation too.
    pub fn is_entitlement_denied(&self, index: i64) -> bool {
        self.account(index).is_some_and(|a| self.entitlement_denied(&a, now_ms()))
    }

    // ── A model the plan does not serve ──────────────────────

    /// Keep a Codex account out of rotation for one model its ChatGPT plan refused; the end of the cooldown. `epoch` is
    /// `model_denial_epoch` when the request was sent.
    pub fn mark_model_denied(
        &self,
        index: i64,
        model: Option<&str>,
        detail: Option<&str>,
        epoch: Option<u64>,
    ) -> Option<f64> {
        let account = self.account(index)?;
        let key = model_denial_key(model?)?;
        account.update(|a| {
            let prior = a.model_denials.get(key).cloned();
            if let (Some(prior), Some(epoch)) = (&prior, epoch)
                && epoch < prior.epoch
            {
                return prior.until;
            }
            let now = now_ms();
            let count = prior.as_ref().map_or(0, |p| p.count) + 1;
            let until = (now + step(&MODEL_DENIAL_COOLDOWNS_SECONDS, count) * 1000.0)
                .max(prior.as_ref().and_then(|p| p.until).unwrap_or(0.0));
            // Inserted anew, so that the order is recency and the oldest makes room.
            a.model_denials.shift_remove(key);
            while a.model_denials.len() >= MAX_MODEL_DENIALS {
                a.model_denials.shift_remove_index(0);
            }
            a.model_denial_epoch += 1;
            let denial = ModelDenial {
                model: key.into(),
                until: Some(until),
                detail: some_text(detail).or(prior.as_ref().and_then(|p| p.detail.clone())),
                since: prior.map_or(now, |p| p.since),
                count,
                epoch: a.model_denial_epoch,
            };
            a.model_denials.insert(key.into(), denial);
            Some(until)
        })
    }

    /// A completion of `model` for a request sent at `epoch`: the plan serves it again.
    pub fn clear_model_denied(&self, account: &AccountRef, model: Option<&str>, epoch: u64) {
        let Some(key) = model.and_then(model_denial_key).filter(|_| self.holds(account)) else { return };
        account.update(|a| {
            if a.model_denials.get(key).is_some_and(|entry| epoch >= entry.epoch) {
                a.model_denials.shift_remove(key);
            }
        });
    }

    /// The denial recorded for `model`.
    pub fn model_denial(&self, account: &AccountRef, model: Option<&str>) -> Option<ModelDenial> {
        account.borrow().model_denials.get(model_denial_key(model?)?).cloned()
    }

    pub(super) fn model_denied(&self, account: &AccountRef, model: Option<&str>, now: f64) -> bool {
        account.expect_unread();
        let Some(key) = model.and_then(model_denial_key) else { return false };
        let Some(until) = account.borrow().model_denials.get(key).and_then(|d| d.until) else { return false };
        if now < until {
            return true;
        }
        account.update(|a| {
            if let Some(entry) = a.model_denials.get_mut(key) {
                entry.until = None;
            }
        });
        console_log!(
            "[TeamRouter] Account \"{}\" cooldown for model {key} expired; the next request re-checks it",
            shown(account)
        );
        false
    }

    // ── A family the plan wants usage credits for ────────────

    /// A time finer than the clock's milliseconds and never the same twice, so that two accounts armed together are
    /// still asked again in the order their refusals came.
    fn arm_stamp(&self) -> f64 {
        let at = now_ms().max(self.last_armed_at.get() + 0.001);
        self.last_armed_at.set(at);
        at
    }

    /// Keep an account out of rotation for the family of `model`; the end of the hold. `reason` is that of
    /// `credits_required_refusal`.
    pub fn mark_family_refused(
        &self,
        index: i64,
        model: Option<&str>,
        reason: &str,
        detail: Option<&str>,
    ) -> Option<f64> {
        let account = self.account(index)?;
        let model = model.filter(|m| !m.is_empty())?;
        let key = family_key(model);
        let armed_at = self.arm_stamp();
        let now = now_ms();
        account.update(|a| {
            let prior = a.family_refusals.get(key).cloned();
            let until = (now + family_refusal_hold_seconds(reason) * 1000.0)
                .max(prior.as_ref().and_then(|p| p.until).unwrap_or(0.0));
            if prior.is_none() && a.family_refusals.len() >= MAX_FAMILY_REFUSALS {
                let others = a.family_refusals.iter().filter(|(_, r)| r.family == "other");
                let oldest = others.min_by(|x, y| x.1.armed_at.total_cmp(&y.1.armed_at)).map(|(k, _)| k.clone());
                if let Some(oldest) = oldest {
                    a.family_refusals.shift_remove(&oldest);
                }
            }
            a.family_refusal_epoch += 1;
            let refusal = FamilyRefusal {
                family: model_family(Some(model)).into(),
                model: Some(model.into()),
                reason: reason.into(),
                detail: some_text(detail).or(prior.as_ref().and_then(|p| p.detail.clone())),
                since: prior.as_ref().map_or(now, |p| p.since),
                count: prior.map_or(0, |p| p.count) + 1,
                until: Some(until),
                armed_at,
                epoch: a.family_refusal_epoch,
            };
            a.family_refusals.insert(key.into(), refusal);
            Some(until)
        })
    }

    /// Move the holds of these models to the back of the order in which they are asked again, without extending them.
    pub fn defer_family_recheck(&self, account: &AccountRef, models: &[Option<&str>]) {
        let (now, armed_at) = (now_ms(), self.arm_stamp());
        account.update(|a| {
            for model in models.iter().flatten().filter(|m| !m.is_empty()) {
                if let Some(entry) = a.family_refusals.get_mut(family_key(model))
                    && entry.until.is_some_and(|until| until > now)
                {
                    entry.armed_at = armed_at;
                }
            }
        });
    }

    /// A request for `model` sent at `epoch` was served: the plan has the family.
    pub fn clear_family_refused(&self, account: &AccountRef, model: Option<&str>, epoch: u64) {
        let Some(model) = model.filter(|m| !m.is_empty() && self.holds(account)) else { return };
        let Some(entry) = self.family_refusal(account, Some(model)).filter(|r| epoch >= r.epoch) else { return };
        account.update(|a| a.family_refusals.shift_remove(family_key(model)));
        console_log!(
            "[TeamRouter] Account \"{}\" served {}; it is back in rotation for it",
            shown(account),
            refused_label(&entry, model)
        );
    }

    /// The refusal recorded for the family of `model`.
    pub fn family_refusal(&self, account: &AccountRef, model: Option<&str>) -> Option<FamilyRefusal> {
        account.borrow().family_refusals.get(family_key(model.filter(|m| !m.is_empty())?)).cloned()
    }

    pub(super) fn family_refused(&self, account: &AccountRef, model: Option<&str>, now: f64) -> bool {
        account.expect_unread();
        let Some(model) = model.filter(|m| !m.is_empty()) else { return false };
        // Asked for every account on every selection, and nearly always empty.
        let Some(until) = account.borrow().family_refusals.get(family_key(model)).and_then(|r| r.until) else {
            return false;
        };
        if now < until {
            return true;
        }
        let label = account.update(|a| {
            a.family_refusals.get_mut(family_key(model)).map(|entry| {
                entry.until = None;
                refused_label(entry, model)
            })
        });
        console_log!(
            "[TeamRouter] Account \"{}\" hold for {} (usage credits required) expired; the next request re-checks it",
            shown(account),
            label.unwrap_or_default()
        );
        false
    }

    /// Record a Codex plan. It decides which models are served, so a change forgets what was refused under the old one.
    pub(super) fn set_plan_type(&self, account: &AccountRef, plan: &str) {
        let next = safe_line(plan, 64);
        let left = account.update(|a| {
            let prior = a.quota.plan_type.replace(next.clone()).filter(|p| !p.is_empty() && *p != next)?;
            if a.model_denials.is_empty() {
                return None;
            }
            a.model_denials.clear();
            Some(prior)
        });
        if let Some(prior) = left {
            console_log!(
                "[TeamRouter] Account \"{}\" plan changed from {} to {next}; re-admitting the models it refused",
                shown(account),
                safe_line(&prior, 64)
            );
        }
    }

    // ── The account's own proxy ──────────────────────────────

    /// Keep an account whose own proxy failed out of rotation briefly, so that the requests behind the first do not each
    /// pay for the connection attempt; the end of the hold, `None` without a proxy or with a length that is none.
    pub fn mark_routing_failed(&self, index: i64, seconds: Option<f64>) -> Option<f64> {
        let account = self.account(index).filter(|a| a.borrow().routing.is_some())?;
        let seconds = seconds.unwrap_or(ROUTING_FAILURE_COOLDOWN_SECONDS);
        if !(seconds.is_finite() && seconds > 0.0) {
            return None;
        }
        account.update(|a| {
            a.routing_failed_until = Some((now_ms() + seconds * 1000.0).max(a.routing_failed_until.unwrap_or(0.0)));
            a.routing_failed_until
        })
    }

    /// Give the account another proxy, or none. The hold learned on the old one goes with it.
    pub fn set_routing(&self, index: i64, routing: Option<RoutingProxy>) {
        let Some(account) = self.account(index) else { return };
        account.update(|a| {
            if routing.as_ref().map(routing_to_url) != a.routing.as_ref().map(routing_to_url) {
                a.routing_failed_until = None;
            }
            a.routing = routing;
        });
    }

    pub fn is_routing_down(&self, index: i64, now: f64) -> bool {
        self.account(index).is_some_and(|a| self.routing_down(&a, now))
    }

    /// An answer came back through the proxy.
    pub fn clear_routing_failed(&self, index: i64) {
        if let Some(account) = self.account(index) {
            account.update(|a| a.routing_failed_until = None);
        }
    }

    pub(super) fn routing_down(&self, account: &AccountRef, now: f64) -> bool {
        account.expect_unread();
        let Some(until) = account.borrow().routing_failed_until else { return false };
        if now < until {
            return true;
        }
        account.update(|a| a.routing_failed_until = None);
        console_log!(
            "[TeamRouter] Account \"{}\" routing cooldown expired; the next request retries its proxy",
            shown(account)
        );
        false
    }

    // ── A rejected API key ───────────────────────────────────

    /// Whether an API key sits out a 401 (`mark_credential_rejected`).
    pub(super) fn credential_held(&self, account: &AccountRef, now: f64) -> bool {
        account.expect_unread();
        let Some(until) = account.borrow().credential_rejected_until else { return false };
        if now < until {
            return true;
        }
        account.update(|a| a.credential_rejected_until = None);
        console_log!(
            "[TeamRouter] Account \"{}\" 401 cooldown expired; the next request retries its API key",
            shown(account)
        );
        false
    }

    /// An answer that is no error: the key works, and the next 401 starts from the shortest hold.
    pub fn clear_credential_rejected(&self, index: i64) {
        if let Some(account) = self.account(index) {
            account.update(|a| {
                a.credential_rejected_until = None;
                a.credential_rejections = 0;
            });
        }
    }

    // ── Billing ──────────────────────────────────────────────

    /// Exclude an account whose billing refused a request; the end of the hold. With a `credit` setting it is the
    /// renewal of the cycle, except in the grace period at its start; any other account backs off. A refusal while a hold
    /// is live belongs to a request sent before it: it neither lengthens the back-off nor is said again.
    pub fn mark_billing_rejected(&self, index: i64, now: f64) -> Option<f64> {
        let account = self.account(index)?;
        let name = shown(&account);
        let live_until = account.borrow().billing_rejected_until.filter(|until| *until > now);
        let anchor_day = account.borrow().credit_config["anchorDay"].as_f64();
        if let Some((start, end)) = anchor_day.map(|day| cycle_bounds(day as i64, now))
            && now - start >= CREDIT_RENEWAL_GRACE_MS
        {
            let was = account.update(|a| {
                a.billing_rejected_until = Some(end);
                a.billing_hold.replace(BillingHold::Credit)
            });
            if live_until.is_none() || was != Some(BillingHold::Credit) {
                console_error!(
                    "[TeamRouter] Account \"{name}\": upstream billing refused usage; its credit is spent until the cycle renews. Held until {} (re-enable the account to retry sooner).",
                    iso_string(end)
                );
            }
            return Some(end);
        }
        let (until, ms) = account.update(|a: &mut Account| {
            if live_until.is_none() {
                a.billing_rejections += 1;
            }
            let ms = step(&BILLING_REJECTION_COOLDOWNS_MS, a.billing_rejections);
            let until = (now + ms).max(live_until.unwrap_or(0.0));
            a.billing_rejected_until = Some(until);
            a.billing_hold = Some(BillingHold::Cooldown);
            (until, ms)
        });
        if live_until.is_none() {
            let after = if ms < HOUR_MS {
                format!("{} minutes", js::round(ms / MINUTE_MS))
            } else {
                format!("{} hour{}", js::round(ms / HOUR_MS), if ms == HOUR_MS { "" } else { "s" })
            };
            console_error!(
                "[TeamRouter] Account \"{name}\": upstream billing refused usage; check billing or purchase credits. Retrying after {after}."
            );
        }
        Some(until)
    }

    /// Billing was repaired, or the operator asks to try again: the back-off starts over.
    pub fn clear_billing_rejected(&self, index: i64) {
        if let Some(account) = self.account(index) {
            account.update(|a| {
                a.billing_rejected_until = None;
                a.billing_hold = None;
                a.billing_rejections = 0;
            });
        }
    }

    pub fn is_billing_rejected(&self, index: i64, now: f64) -> bool {
        let Some(account) = self.account(index) else { return false };
        account.expect_unread();
        let Some(until) = account.borrow().billing_rejected_until else { return false };
        if until > now {
            return true;
        }
        account.update(|a| {
            a.billing_rejected_until = None;
            a.billing_hold = None;
        });
        false
    }
}

/// What a refusal is about, for a line of the log.
fn refused_label(refusal: &FamilyRefusal, model: &str) -> String {
    if refusal.family == "other" { safe_line(model, 64) } else { family_label(&refusal.family) }
}
