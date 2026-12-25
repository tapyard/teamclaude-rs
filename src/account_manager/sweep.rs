//! Clearing expired windows (`src/account-manager.js`, 6197–6455: `_clearExpiredQuotas`, `sweepExpiredQuotas`,
//! `refreshExpiredQuotas`).

use std::collections::HashSet;

use super::{Account, AccountManager, AccountRef};
use crate::clock::now_ms;
use crate::console_log;
use crate::js::date;
use crate::safe_text::safe_line;

/// The weekly windows of a model family that have fields of their own.
pub(super) const FAMILY_WEEKLY_BUCKETS: [(&str, &str); 2] =
    [("unified7dFable", "Fable"), ("unified7dSonnet", "Sonnet")];

/// How long a family reading at its account's cap is kept when no reset is known: one weekly window.
const CAPPED_FAMILY_HOLD_MS: f64 = 7.0 * 24.0 * 3_600_000.0;

/// What `clear_expired_quotas` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cleared {
    pub changed: bool,
    /// A session window ran out that was gating the account, or that the plan meters.
    pub session: bool,
}

impl AccountManager {
    /// Clear the readings of an account whose window has passed, and those too old to be believed. Every check that
    /// reads a window calls this first. On a plan without a session window, a session reading without a reset is
    /// cleared too, and one that runs out counts as a session reset only if it was gating the account.
    pub(super) fn clear_expired_quotas(&self, account: &AccountRef) -> Cleared {
        let now = now_ms();
        // Printed once the account is no longer borrowed.
        let mut said = Vec::new();
        let cleared = account.update(|a| self.clear_expired(a, now, &mut said));
        if !said.is_empty() {
            let name = safe_line(&account.name(), 64);
            for line in said {
                console_log!("[TeamClaude] Account \"{name}\" {line}");
            }
        }
        cleared
    }

    fn clear_expired(&self, a: &mut Account, now: f64, said: &mut Vec<String>) -> Cleared {
        let mut cleared = Cleared::default();
        let no_session_window = a.quota.session_window_stated == Some(false);
        let passed = |reset: Option<f64>| reset.is_some_and(|at| at != 0.0 && now >= at);

        if a.quota.unified_5h.is_some() {
            if passed(a.quota.unified_5h_reset) {
                said.push("session quota reset".into());
                // Kept on the account and not only returned: a status read may be the first to notice, and the switch
                // that follows a reset belongs to the next request.
                if !no_session_window || self.session_reading_gates(a) {
                    a.session_reset_pending = true;
                    cleared.session = true;
                }
                let q = &mut a.quota;
                q.unified_5h = None;
                q.unified_5h_reset = None;
                q.unified_5h_seen_at = None;
                // `rejected` describes the shared windows, and this is one of them.
                q.clear_status();
                cleared.changed = true;
            } else if no_session_window && a.quota.unified_5h_reset.is_none_or(|at| at == 0.0) {
                // With no reset it would never run out, and a spent one would hold the account for good.
                a.quota.unified_5h = None;
                a.quota.unified_5h_seen_at = None;
                cleared.changed = true;
            }
        }
        if a.quota.unified_7d.is_some() && passed(a.quota.unified_7d_reset) {
            said.push("weekly quota reset".into());
            let q = &mut a.quota;
            q.unified_7d = None;
            q.unified_7d_reset = None;
            q.unified_7d_seen_at = None;
            q.clear_status();
            cleared.changed = true;
        }
        for bucket in ["unified7dSonnet", "unified7dFable"] {
            if a.quota.utilization(bucket).is_some() && passed(a.quota.reset_of(bucket)) {
                if let Some(window) = a.quota.window_mut(bucket) {
                    window.clear();
                }
                cleared.changed = true;
            }
        }

        // Only an answer for that family refreshes a family's reading, and once it reads spent no request of the family
        // is sent: it would seal itself in until its reset. So a spent one is believed only while it is fresh, and the
        // next request of the family finds out.
        for (bucket, label) in FAMILY_WEEKLY_BUCKETS {
            let spent = a.quota.utilization(bucket).filter(|used| *used >= self.threshold_for(bucket, Some(a)));
            let Some(used) = spent else { continue };
            // An operator's cap is a decision, not an estimate a request could correct: it holds until the reset.
            let capped = self.cap_for(bucket, a).is_some_and(|cap| used >= cap);
            let stale_ms = self.family_stale_ms.get();
            let Some(window) = a.quota.window_mut(bucket) else { continue };
            // Of unknown age: the clock starts now.
            let Some(seen) = window.seen_at.filter(|at| *at != 0.0) else {
                *window.seen_at = Some(now);
                continue;
            };
            if now < seen + stale_ms {
                continue;
            }
            let has_reset = window.reset_at.is_some_and(|at| at != 0.0);
            if capped && (has_reset || now < seen + CAPPED_FAMILY_HOLD_MS) {
                continue;
            }
            window.clear();
            said.push(format!("{label} weekly reading is stale — revalidating on the next {label} request"));
            cleared.changed = true;
        }

        let known = a.quota.scoped_weekly.len();
        a.quota.scoped_weekly.retain(|_, window| !passed(window.reset_at));
        cleared.changed |= a.quota.scoped_weekly.len() != known;

        // A snapshot of the last answer; nothing revalidates it while the account is idle.
        if a.quota.unified_status.is_some() {
            match a.quota.unified_status_seen_at.filter(|at| *at != 0.0) {
                None => a.quota.unified_status_seen_at = Some(now),
                Some(seen) if now >= seen + self.status_stale_ms.get() => {
                    a.quota.clear_status();
                    cleared.changed = true;
                }
                Some(_) => {}
            }
        }

        if a.quota.resets_at.as_deref().is_some_and(|at| now >= date::parse(at)) {
            let q = &mut a.quota;
            q.tokens_remaining = None;
            q.tokens_limit = None;
            q.requests_remaining = None;
            q.requests_limit = None;
            q.resets_at = None;
            cleared.changed = true;
        }
        cleared
    }

    /// Clear what has expired on every account, without the switch that follows a session reset: for reads, which must
    /// not move the pool.
    pub fn sweep_expired_quotas(&self) {
        for account in self.list() {
            self.clear_expired_quotas(&account);
        }
    }

    /// Clear what has expired and act on session resets: an account whose window has just come back may be the better
    /// choice. Whether anything was cleared.
    ///
    /// A request hands its exclusions, empty ones included; the display loop and other polls hand none, and that is
    /// what tells them apart. With expiry routing on, a reset waits for the first request that can act on it.
    pub fn refresh_expired_quotas(
        &self,
        model: Option<&str>,
        exclude: Option<&HashSet<i64>>,
        advisor_model: Option<&str>,
    ) -> bool {
        let routing = self.expiry_routing.get().enabled;
        let scope = exclude.filter(|_| routing);
        let accounts = self.list();
        // Selection admits an advisor request on both of its models, unless no account can serve the advisor's.
        let advisor = scope.zip(advisor_model.filter(|m| !m.is_empty())).and_then(|(scope, advisor)| {
            accounts
                .iter()
                .any(|a| !scope.contains(&a.index()) && self.is_available(a, model, Some(advisor)))
                .then_some(advisor)
        });
        let can_route_to = |account: &AccountRef| {
            scope.is_some_and(|scope| !scope.contains(&account.index())) && self.is_available(account, model, advisor)
        };
        // The current account is one end of every comparison the switch makes, so a request that cannot be sent there
        // settles nothing and leaves the event.
        let spends = !routing || self.account(self.current_index.get()).is_some_and(|current| can_route_to(&current));
        // Inside a selection the providers stay apart: the other one's events wait for its own next request.
        let partition = match self.selecting_provider.get() {
            Some(provider) if !routing => self.exclude_other_providers(None, provider),
            _ => None,
        };
        let mut changed = false;
        let mut reset = Vec::new();
        for account in &accounts {
            changed |= self.clear_expired_quotas(account).changed;
            if !spends || (scope.is_some() && !can_route_to(account)) {
                continue;
            }
            if partition.as_ref().is_some_and(|other| other.contains(&account.index())) {
                continue;
            }
            // The flag and not what was cleared here: a status read may have cleared the window before.
            if account.update(|a| std::mem::take(&mut a.session_reset_pending)) {
                reset.push(account.clone());
            }
        }
        if !reset.is_empty() && self.switch_on_session_reset.get() {
            self.switch_on_session_reset_to(&reset, model.filter(|_| routing), scope.or(partition.as_ref()), advisor);
        }
        changed
    }

    /// Whether the account's 5-hour reading is what holds it out of rotation: at its switch threshold or its cap.
    pub(super) fn session_reading_gates(&self, account: &Account) -> bool {
        account.quota.unified_5h.is_some_and(|used| {
            used >= self.threshold_for("unified5h", Some(account))
                || self.cap_for("unified5h", account).is_some_and(|cap| used >= cap)
        })
    }
}
