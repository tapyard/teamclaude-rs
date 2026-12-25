//! What an account serves and spends (`src/account-manager.js`, 7236–7505): open requests, spend from outside the
//! proxy, burn rate, tokens, the operator's switches.

use indexmap::IndexMap;
use serde_json::Value;

use super::{Account, AccountManager, AccountRef, AccountStatus, Quota};
use crate::api_credit::record_credit_usage;
use crate::clock::now_ms;
use crate::console_log;
use crate::forecast::{ForecastInput, ForecastView, forecast_window};
use crate::js::truthy;
use crate::outside_spend::{OUTSIDE_SPEND_SETTLE_MS, OutsideSpendState, OutsideSpendView, outside_spend_key};
use crate::safe_text::safe_line;

/// Utilization and reset of a window by its bucket name, `scoped:<family>` for a learned one.
fn window_of(q: &Quota, bucket: &str) -> (Option<f64>, Option<f64>) {
    match bucket.strip_prefix("scoped:") {
        Some(family) => q.scoped_weekly.get(family).map_or((None, None), |w| (w.utilization, w.reset_at)),
        None => (q.utilization(bucket), q.reset_of(bucket)),
    }
}

impl AccountManager {
    /// A request went to the account. Pair it with `end_activity` once the answer has ended in full: an open stream
    /// spends quota long after its headers.
    pub fn begin_activity(&self, index: i64) {
        if let Some(account) = self.account(index) {
            account.update(|a| {
                a.activity_seq += 1;
                a.activity_open += 1;
            });
        }
    }

    pub fn end_activity(&self, index: i64) {
        if let Some(account) = self.account(index) {
            account.update(|a| {
                a.activity_open = a.activity_open.saturating_sub(1);
                a.activity_ended_at = now_ms();
            });
        }
    }

    /// The account's activity at the moment of a reading: two readings with one stamp enclose a time in which it served
    /// nothing. While a request is open, or has only just ended and may not show in the usage endpoint yet, the stamp
    /// is one no other reading can have.
    pub(super) fn activity_stamp(&self, account: &Account, now: f64) -> String {
        if account.activity_open > 0 || now - account.activity_ended_at < OUTSIDE_SPEND_SETTLE_MS {
            self.busy_stamp.set(self.busy_stamp.get() + 1);
            return format!("busy:{}", self.busy_stamp.get());
        }
        format!("seq:{}", account.activity_seq)
    }

    /// Give fresh weekly readings to the outside-spend tracker. `family_resets`: whether the resets of the families
    /// can be trusted to date a window, which those of the header path cannot.
    pub(super) fn observe_outside_spend(&self, account: &AccountRef, buckets: &[String], family_resets: bool) {
        let now = now_ms();
        let a = account.borrow();
        let stamp = self.activity_stamp(&a, now);
        let mut done: Vec<&str> = Vec::new();
        for bucket in buckets {
            // A probe reports Fable under two names; counting both would show it twice.
            let key = outside_spend_key(bucket);
            if done.contains(&key) {
                continue;
            }
            done.push(key);
            let (utilization, reset_at) = window_of(&a.quota, bucket);
            let reset_at = reset_at.filter(|_| family_resets || key == "unified7d");
            if let Some(used) = utilization {
                self.outside_spend.borrow_mut().observe(a.index, key, used, reset_at, &stamp, now);
            }
        }
    }

    /// `quota.outsideSpend` of the status: every weekly window the account reports, one nothing is known about as
    /// `not_observed`, so that a reader never has to guess between absent and zero.
    pub fn outside_spend_status(&self, account: &AccountRef, now: f64) -> IndexMap<String, OutsideSpendView> {
        let a = account.borrow();
        let mut tracked = self.outside_spend.borrow().view_all(a.index, now);
        let fields = ["unified7d", "unified7dFable", "unified7dSonnet"];
        let mut known: Vec<String> =
            fields.iter().filter(|key| a.quota.utilization(key).is_some()).map(|key| (*key).to_string()).collect();
        for (family, window) in &a.quota.scoped_weekly {
            if window.utilization.is_some() {
                known.push(outside_spend_key(&format!("scoped:{family}")).to_string());
            }
        }
        for key in known {
            tracked.entry(key).or_insert(OutsideSpendView {
                share: None,
                state: OutsideSpendState::NotObserved,
                since: None,
            });
        }
        // The families are named by upstream, and this goes to a terminal.
        tracked.into_iter().map(|(key, view)| (safe_line(&key, 64), view)).collect()
    }

    /// `quota.forecast` of the status: when each weekly window the account reports reaches its threshold at the learned
    /// rate, under the same keys.
    pub fn forecast_status(&self, account: &AccountRef, now: f64) -> IndexMap<String, ForecastView> {
        let a = account.borrow();
        let learner = self.burn_rate_learner.borrow();
        let mut out = IndexMap::new();
        // `learned`: where the learner may hold the rate; a probe reports Fable and Sonnet twice, and it may have
        // learned either.
        let mut add = |key: &str, window: (Option<f64>, Option<f64>), learned: &[&str]| {
            let safe_key = safe_line(key, 64);
            if out.contains_key(&safe_key) {
                return;
            }
            // A family without a field of its own is gated by the threshold of the shared week.
            let threshold_key = if key.starts_with("scoped:") { "unified7d" } else { key };
            let seen_at = a
                .quota
                .seen_at(key)
                .or_else(|| learned.iter().find_map(|bucket| learner.last_reading_at(a.index, bucket)));
            let view = forecast_window(&ForecastInput {
                utilization: window.0,
                threshold: self.threshold_for(threshold_key, Some(&a)),
                rate_per_ms: learned.iter().find_map(|bucket| learner.learned_rate(a.index, bucket)),
                reset_at: window.1,
                seen_at,
                now,
            });
            out.insert(safe_key, view);
        };
        for (key, scoped) in
            [("unified7d", None), ("unified7dFable", Some("scoped:fable")), ("unified7dSonnet", Some("scoped:sonnet"))]
        {
            let window = window_of(&a.quota, key);
            if window.0.is_some() {
                let learned: Vec<&str> = std::iter::once(key).chain(scoped).collect();
                add(key, window, &learned);
            }
        }
        for (family, window) in &a.quota.scoped_weekly {
            if window.utilization.is_none() {
                continue;
            }
            let bucket = format!("scoped:{family}");
            let key = outside_spend_key(&bucket);
            let window = (window.utilization, window.reset_at);
            if key == bucket { add(key, window, &[key]) } else { add(key, window, &[key, &bucket]) }
        }
        out
    }

    /// Give the burn learner the weekly windows this answer refreshed, and only those: a cached one would close a
    /// sample it is no evidence for.
    pub(super) fn observe_burn_rate(&self, account: &AccountRef, buckets: &[String]) {
        let now = now_ms();
        let a = account.borrow();
        let mut learner = self.burn_rate_learner.borrow_mut();
        for bucket in buckets {
            if let Some(used) = window_of(&a.quota, bucket).0 {
                learner.observe_utilization(a.index, bucket, used, now);
            }
        }
    }

    /// Add the tokens of an answer to the account's totals.
    pub fn update_usage(&self, index: i64, input_tokens: f64, output_tokens: f64) {
        if let Some(account) = self.account(index) {
            account.update(|a| {
                // Neither 0 nor NaN adds anything.
                for (total, tokens) in
                    [(&mut a.usage.total_input_tokens, input_tokens), (&mut a.usage.total_output_tokens, output_tokens)]
                {
                    *total += if tokens.is_nan() { 0.0 } else { tokens };
                }
            });
        }
    }

    /// Record one upstream usage report against the account that served it and the session that asked. For the operator
    /// to read: nothing routes on it. The two are independent, since a request without a session is spend all the same.
    pub fn record_token_usage(&self, index: i64, session_id: Option<&str>, model: Option<&str>, usage: &Value) {
        if !truthy(usage) {
            return;
        }
        // The bucket routing goes by, so that totals and decisions agree on the family of a request.
        let bucket = self.weekly_bucket_for(model);
        let now = now_ms();
        if let Some(account) = self.account(index) {
            let count = |key: &str| usage[key].as_f64().filter(|n| n.is_finite()).unwrap_or(0.0);
            let (read, creation) = (count("cache_read_input_tokens"), count("cache_creation_input_tokens"));
            account.update(|a| {
                a.usage.total_cache_read_tokens += read;
                a.usage.total_cache_creation_tokens += creation;
                let per = a.usage.by_bucket.entry(bucket.clone()).or_default();
                per.cache_read_tokens += read;
                per.cache_creation_tokens += creation;
                let Account { credit_config, credit_state, .. } = a;
                if !credit_config.is_null() {
                    record_credit_usage(credit_config, credit_state, model, usage, now);
                }
            });
        }
        self.session_tracker.borrow_mut().record_tokens(session_id, bucket.as_str(), usage, now);
    }

    /// Take an account out of service or put it back. Enabling is an explicit "try this again": it clears an error, the
    /// token behind it, and the holds of a rejected key and of billing.
    pub fn set_disabled(&self, index: i64, disabled: bool) {
        let Some(account) = self.account(index) else { return };
        let recovered = account.update(|a| {
            a.disabled = disabled;
            let recovers = !disabled && a.status == AccountStatus::Error;
            if recovers {
                a.status = AccountStatus::Active;
                a.rate_limited_until = None;
                a.dead_refresh_token = None;
            }
            recovers
        });
        if recovered {
            console_log!(
                "[TeamClaude] Account \"{}\" re-enabled — clearing error state",
                safe_line(&account.name(), 64)
            );
        }
        if !disabled {
            self.clear_credential_rejected(index);
            self.clear_billing_rejected(index);
        }
    }

    /// A cordoned account takes no new conversation and keeps those it has.
    pub fn set_cordoned(&self, index: i64, cordoned: bool) {
        if let Some(account) = self.account(index) {
            account.update(|a| a.cordoned = cordoned);
        }
    }
}
