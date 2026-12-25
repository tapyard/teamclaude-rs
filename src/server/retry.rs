//! How long until a refused request is worth sending again (`src/server.js`, 7020–7191).

use crate::account_manager::{AccountManager, AccountRef, AccountStatus};
use crate::clock::now_ms;
use crate::js::date;

/// What a block without a clock is worth.
const UNTIMED_RETRY_AFTER_SECONDS: f64 = 60.0;

/// An account that could take the request, whatever keeps it from it now.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub account: AccountRef,
    /// Takes no new conversation. Not set for the one this request's own conversation is kept on.
    pub cordoned: bool,
}

/// The resets that hold the account back for this request, each off the window that imposes it: the quota gate's own
/// checks, in its order and against its thresholds. A window that is not in the way must not name the moment.
fn blocking_resets(
    manager: &AccountManager,
    account: &AccountRef,
    model: Option<&str>,
    advisor_model: Option<&str>,
) -> Vec<f64> {
    let until = |model| manager.family_refusal(account, model).and_then(|refusal| refusal.until);
    let mut resets = vec![until(model), until(advisor_model)];
    let a = account.borrow();
    let q = &a.quota;
    resets.extend([
        a.rate_limited_until,
        a.entitlement_denied_until,
        a.routing_failed_until,
        a.credential_rejected_until,
        a.billing_rejected_until,
    ]);
    let over = |used: Option<f64>, threshold: f64| used.is_some_and(|used| used >= threshold);

    if over(q.unified_5h, manager.threshold_for("unified5h", None)) {
        resets.push(q.unified_5h_reset);
    }
    // Every weekly bucket at the threshold counts, the family's and the shared one its spend meters in as well: the
    // account is free only when the last of them rolls.
    let bucket = manager.weekly_bucket_for(model);
    let threshold = manager.threshold_for(&bucket, None);
    if over(manager.governing_weekly(&a, model), threshold) {
        if over(q.utilization(&bucket), threshold) {
            resets.push(q.reset_of(&bucket));
        }
        if bucket != "unified7d" {
            if over(q.unified_7d, threshold) {
                resets.push(q.unified_7d_reset);
            }
        } else if let Some(scoped) = manager.scoped_weekly(&a, model).filter(|w| over(w.utilization, threshold)) {
            resets.push(scoped.reset_at);
        }
    }
    // `resets_at` is the clock of the token and request limits and answers for them alone.
    let used = |limit: Option<f64>, left: Option<f64>| Some(1.0 - left? / limit?);
    if over(used(q.tokens_limit, q.tokens_remaining), manager.threshold_for("tokens", None))
        || over(used(q.requests_limit, q.requests_remaining), manager.threshold_for("requests", None))
    {
        resets.push(q.resets_at.as_deref().map(date::parse));
    }
    resets.into_iter().flatten().collect()
}

/// The wait of a refusal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryWait {
    /// The `retry-after`.
    pub seconds: f64,
    /// When the block of the soonest account ends, epoch ms; `None` when it has no clock.
    pub reset_at: Option<f64>,
}

/// How long before one of the candidates can serve: an account is blocked until the last of its blocks ends, the pool
/// until the first account is free. Not capped: Claude Code obeys the figure, and a shorter one makes it ask in vain
/// once a minute for days.
///
/// An account that is out without a clock counts with the default, since it may serve the next attempt. Those that do
/// not come back by themselves do not count.
pub fn retry_wait(
    manager: &AccountManager,
    candidates: &[Candidate],
    model: Option<&str>,
    advisor_model: Option<&str>,
) -> RetryWait {
    let now = now_ms();
    let mut soonest: Option<(f64, Option<f64>)> = None;
    for Candidate { account, cordoned } in candidates {
        if *cordoned || account.with(|a| a.disabled || a.status == AccountStatus::Error) {
            continue;
        }
        let resets = blocking_resets(manager, account, model, advisor_model);
        // What does not parse is NaN, and a hold that has run out holds nothing.
        let blocked_for = resets.into_iter().map(|at| at - now).filter(|ms| *ms > 0.0).reduce(f64::max);
        let wait = blocked_for.unwrap_or(UNTIMED_RETRY_AFTER_SECONDS * 1000.0);
        if soonest.is_none_or(|(best, _)| wait < best) {
            soonest = Some((wait, blocked_for.map(|ms| now + ms)));
        }
    }
    match soonest {
        None => RetryWait { seconds: UNTIMED_RETRY_AFTER_SECONDS, reset_at: None },
        Some((wait, reset_at)) => RetryWait { seconds: (wait / 1000.0).ceil().max(1.0), reset_at },
    }
}

#[cfg(test)]
mod tests;
