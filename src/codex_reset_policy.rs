//! The spending strategy for Codex rate-limit reset credits (`src/codex-reset-policy.js`).
//!
//! A Codex credit clears the spent weekly window and restarts the 7-day timer. So it is worth only the days left to
//! the natural reset, and redeeming many accounts at once makes them all run out together. Three knobs answer that,
//! all off unless set. Codex only, and pure: the redeemer that calls this is the only place with a side effect.

use std::cmp::Ordering;

use serde_json::{Value, json};

use crate::account_manager::{Account, AccountRef};
use crate::js::{self, to_string};
use crate::provider::{Provider, provider_of};
use crate::safe_text::safe_line;

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const WEEK_MS: f64 = 7.0 * DAY_MS;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RedeemPolicy {
    pub min_days_to_reset: f64,
    pub max_share: f64,
    pub max_per_day: f64,
}

/// Every knob off.
pub const DEFAULT_REDEEM_POLICY: RedeemPolicy =
    RedeemPolicy { min_days_to_reset: 0.0, max_share: 1.0, max_per_day: 0.0 };

/// One past redemption, for the cohort and per-day caps. `cohort` is the one the account was in before the credit
/// moved its reset; `manual` ones are the operator's and do not count towards the per-day cap.
#[derive(Clone, Debug)]
pub struct RedeemRecord {
    pub account: AccountRef,
    pub name: String,
    pub cohort: Option<f64>,
    pub at: f64,
    pub manual: bool,
}

/// Only a number, or a string that spells one: a knob nobody set must not start limiting on `true` or `[1]`.
fn knob(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if !js::trim(s).is_empty() => js::parse_number(s),
        _ => f64::NAN,
    }
}

/// The policy as the config states it, each knob off for anything that is not a usable number.
pub fn redeem_policy_from(config: &Value) -> RedeemPolicy {
    let min_days = knob(&config["autoRedeemMinDaysToReset"]);
    let share = knob(&config["autoRedeemMaxShare"]);
    let per_day = knob(&config["autoRedeemMaxPerDay"]);
    RedeemPolicy {
        min_days_to_reset: if min_days.is_finite() && min_days > 0.0 { min_days } else { 0.0 },
        max_share: if share.is_finite() && share > 0.0 && share < 1.0 { share } else { 1.0 },
        max_per_day: if js::is_integer(per_day) && per_day > 0.0 { per_day } else { 0.0 },
    }
}

/// One log line for each knob set to a value read as off, and for a floor of 7 days or more, which on a 7-day
/// window stops every automatic redemption.
pub fn redeem_policy_warnings(config: &Value) -> Vec<String> {
    let policy = redeem_policy_from(config);
    let mut lines = Vec::new();
    let mut check = |key: &str, off: f64, read: f64, wanted: &str, limit: &str| {
        let value = &config[key];
        if value.is_null() || read != off || knob(value) == off {
            return;
        }
        let shown = safe_line(&js::stringify(value), 40);
        lines.push(format!("[TeamRouter] {key} is {shown}, which is not {wanted}, so the {limit} is off"));
    };
    check("autoRedeemMinDaysToReset", 0.0, policy.min_days_to_reset, "a number of days above 0", "minimum-days floor");
    check("autoRedeemMaxShare", 1.0, policy.max_share, "a fraction strictly between 0 and 1", "cohort share cap");
    check("autoRedeemMaxPerDay", 0.0, policy.max_per_day, "a whole number above 0", "per-day cap");
    if policy.min_days_to_reset >= 7.0 {
        lines.push(format!(
            "[TeamRouter] autoRedeemMinDaysToReset is {}, but an account whose 7-day weekly window has run out is always less than 7 days from its reset, so no Codex credit on such a window is redeemed automatically (the usage parser also reads a window of up to 7.7 days as weekly)",
            to_string(policy.min_days_to_reset)
        ));
    }
    lines
}

fn weekly_reset(account: &Account) -> Option<f64> {
    account.quota.unified_7d_reset.filter(|r| r.is_finite())
}

/// Days until the natural weekly reset, never negative; `None` when the account has not stated one.
pub fn days_to_reset(account: &Account, now: f64) -> Option<f64> {
    weekly_reset(account).map(|reset| ((reset - now) / DAY_MS).max(0.0))
}

/// What a credit spent now is worth as a fraction of a week. `None`, unknown, is not zero.
pub fn credit_value_weeks(account: &Account, now: f64) -> Option<f64> {
    days_to_reset(account, now).map(|days| (days / 7.0).min(1.0))
}

/// Why the minimum-days rule stops this account. With the floor on, an unknown reset stops it too: a credit that
/// cannot be valued cannot be shown to clear the floor.
pub fn min_days_reason(account: &Account, min_days_to_reset: f64, now: f64) -> Option<String> {
    if min_days_to_reset.is_nan() || min_days_to_reset <= 0.0 {
        return None;
    }
    let minimum = to_string(min_days_to_reset);
    let (Some(days), Some(shown)) = (days_to_reset(account, now), shown_to_reset(account, now)) else {
        return Some(format!(
            "weekly reset time is unknown, so the credit cannot be valued against the {minimum}d minimum"
        ));
    };
    if days >= min_days_to_reset {
        return None;
    }
    Some(format!(
        "natural weekly reset is {} away, under the {minimum}d minimum (the credit would buy {} of a week)",
        format_days(shown.days),
        js::to_fixed(shown.weeks, 2)
    ))
}

/// The UTC calendar day of the natural reset: accounts of one cohort come back together.
pub fn reset_cohort(account: &Account) -> Option<f64> {
    weekly_reset(account).map(|reset| (reset / DAY_MS).floor())
}

/// Whether the auto-redeem policy may ever spend on this account.
pub fn auto_redeem_armed(account: &Account, auto_redeem_resets: bool) -> bool {
    auto_redeem_resets && provider_of(account) == Provider::Codex && account.auto_redeem_reset
}

/// The records of the last week: after that every member has reset on its own.
pub fn recent_redemptions(ledger: &[RedeemRecord], now: f64) -> Vec<&RedeemRecord> {
    ledger.iter().filter(|r| now - r.at < WEEK_MS).collect()
}

/// Automatic redemptions of the last 24 hours.
pub fn redeemed_last_24h(ledger: &[RedeemRecord], now: f64) -> usize {
    recent_redemptions(ledger, now).iter().filter(|r| !r.manual && now - r.at < DAY_MS).count()
}

#[derive(Clone, Debug, PartialEq)]
pub struct DailyVerdict {
    pub ok: bool,
    pub reason: Option<String>,
    pub redeemed_last_24h: usize,
}

pub fn daily_cap_verdict(ledger: &[RedeemRecord], max_per_day: f64, now: f64) -> DailyVerdict {
    let used = redeemed_last_24h(ledger, now);
    if max_per_day.is_nan() || max_per_day <= 0.0 || (used as f64) < max_per_day {
        return DailyVerdict { ok: true, reason: None, redeemed_last_24h: used };
    }
    let plural = if max_per_day == 1.0 { "" } else { "s" };
    let reason = format!(
        "the daily cap of {} auto-redemption{plural} is reached ({used} in the last 24h)",
        to_string(max_per_day)
    );
    DailyVerdict { ok: false, reason: Some(reason), redeemed_last_24h: used }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShareVerdict {
    pub ok: bool,
    pub reason: Option<String>,
    pub cohort: Option<f64>,
    pub size: usize,
    pub allowed: usize,
    pub used: usize,
}

/// The share cap for one account against its cohort, sized as it was before anything was redeemed: sized on the
/// current members alone, each redemption would shrink it and let the next one through. `allowed` is rounded up,
/// from just under the product, since a share that is not exact in binary overshoots a whole number.
pub fn share_cap_verdict(
    account: &AccountRef,
    members: &[AccountRef],
    ledger: &[RedeemRecord],
    max_share: f64,
    now: f64,
) -> ShareVerdict {
    let cohort = account.with(reset_cohort);
    if !(max_share > 0.0 && max_share < 1.0) || cohort.is_none() {
        return ShareVerdict { ok: true, reason: None, cohort, size: 0, allowed: 0, used: 0 };
    }
    let moved: Vec<&RedeemRecord> =
        recent_redemptions(ledger, now).into_iter().filter(|r| r.cohort == cohort).collect();
    let mut population: Vec<&AccountRef> = Vec::new();
    let counted = members.iter().filter(|m| m.with(reset_cohort) == cohort);
    for member in counted.chain([account]).chain(moved.iter().map(|r| &r.account)) {
        if !population.contains(&member) {
            population.push(member);
        }
    }
    let size = population.len();
    let used = moved.len();
    let allowed = (max_share * size as f64 - 1e-9).ceil() as usize;
    if used < allowed {
        return ShareVerdict { ok: true, reason: None, cohort, size, allowed, used };
    }
    let pct = to_string(js::round(max_share * 100.0));
    let reason =
        format!("its reset cohort of {size} already had {used} redeemed, the {pct}% share cap allows {allowed}");
    ShareVerdict { ok: false, reason: Some(reason), cohort, size, allowed, used }
}

/// Most exhausted first: the order a cohort's slots are handed out in.
pub fn by_exhaustion(a: &Account, b: &Account) -> Ordering {
    let differences = [
        b.quota.unified_7d.unwrap_or(0.0) - a.quota.unified_7d.unwrap_or(0.0),
        b.quota.unified_5h.unwrap_or(0.0) - a.quota.unified_5h.unwrap_or(0.0),
        b.quota.unified_7d_reset.unwrap_or(0.0) - a.quota.unified_7d_reset.unwrap_or(0.0),
    ];
    match differences.into_iter().find(|d| *d != 0.0 && !d.is_nan()) {
        Some(d) if d < 0.0 => Ordering::Less,
        Some(_) => Ordering::Greater,
        None => a.index.cmp(&b.index),
    }
}

/// The account's standing under the policy, for status.
#[derive(Clone, Debug, PartialEq)]
pub struct Standing {
    pub armed: bool,
    pub exempt_reason: Option<String>,
    pub credit_value_weeks: Option<f64>,
    pub days_to_reset: Option<f64>,
}

impl Standing {
    pub fn to_json(&self) -> Value {
        let num = |v: Option<f64>| v.map_or(Value::Null, js::value::number);
        json!({
            "armed": self.armed,
            "exemptReason": self.exempt_reason,
            "creditValueWeeks": num(self.credit_value_weeks),
            "daysToReset": num(self.days_to_reset),
        })
    }
}

/// `armed` does not wait for the account to run out, but it moves with the clock: the floor turns on how far the
/// reset is, the caps on what the last day and week spent.
pub fn auto_redeem_standing(
    account: &AccountRef,
    auto_redeem_resets: bool,
    policy: &RedeemPolicy,
    members: &[AccountRef],
    ledger: &[RedeemRecord],
    now: f64,
) -> Standing {
    let (shown, own_switch, floor) = account
        .with(|a| (shown_to_reset(a, now), a.auto_redeem_reset, min_days_reason(a, policy.min_days_to_reset, now)));
    let standing = |exempt_reason: Option<String>| Standing {
        armed: exempt_reason.is_none(),
        exempt_reason,
        credit_value_weeks: shown.map(|s| s.weeks),
        days_to_reset: shown.map(|s| s.days),
    };
    if !auto_redeem_resets {
        return standing(Some("auto-redeem is switched off".into()));
    }
    if !own_switch {
        return standing(Some("auto-redeem is switched off for this account".into()));
    }
    if floor.is_some() {
        return standing(floor);
    }
    let daily = daily_cap_verdict(ledger, policy.max_per_day, now);
    if !daily.ok {
        return standing(daily.reason);
    }
    let share = share_cap_verdict(account, members, ledger, policy.max_share, now);
    standing(share.reason)
}

#[derive(Clone, Copy)]
struct Shown {
    days: f64,
    weeks: f64,
}

/// Days to the tenth below and weeks to the hundredth below, both from one reading and neither rounded up: a reset
/// 1.96 days away is not yet 2. Counted in milliseconds, so an exact step never lands one low.
fn shown_to_reset(account: &Account, now: f64) -> Option<Shown> {
    let ms = (weekly_reset(account)? - now).max(0.0);
    Some(Shown { days: (ms * 10.0 / DAY_MS).floor() / 10.0, weeks: (ms * 100.0 / WEEK_MS).floor().min(100.0) / 100.0 })
}

fn format_days(days: f64) -> String {
    format!("{}d", if js::is_integer(days) { to_string(days) } else { js::to_fixed(days, 1) })
}

#[cfg(test)]
#[path = "codex_reset_policy_tests.rs"]
mod tests;
