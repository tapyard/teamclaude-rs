//! Quota readings (`src/account-manager.js`, 402–446, 6976–7234 and 7507–7845): the headers of an answer, the usage
//! endpoints, the profile.
//!
//! A reading states what it states: a field an answer left out never blanks what was known. Text from upstream ends up
//! in status and in the log, so it is stripped and bounded here.

use serde_json::Value;

use super::sweep::FAMILY_WEEKLY_BUCKETS;
use super::{
    Account, AccountManager, AccountRef, AccountStatus, BackendQuota, CodexModelBucket, Quota, ResetCredits,
    SubscriptionLost, WindowReading, plan_of,
};
use crate::clock::now_ms;
use crate::codex_quota::{parse_codex_active_limit, parse_codex_plan_type, parse_codex_quota};
use crate::codex_usage::CodexUsage;
use crate::console_log;
use crate::js::{self, date, parse_float, parse_int, truthy};
use crate::oauth::{Usage, format_money};
use crate::provider::Provider;
use crate::safe_text::safe_line;
use crate::transport::Headers;

/// How many models an account's `recent_models` keeps.
const MAX_RECENT_MODELS: usize = 8;
/// Both tables are keyed by what an upstream or a client sent, so both are bounded.
const MAX_CODEX_MODEL_BUCKETS: usize = 32;
const MAX_CODEX_MODEL_LIMITS: usize = 32;

/// A `…-reset` header (epoch seconds) in ms; `None` when it is no positive number. A NaN would leave the window
/// unclearable, since no comparison with one is true.
fn reset_header_ms(value: Option<&str>) -> Option<f64> {
    let seconds = parse_int(value?, 10);
    (seconds.is_finite() && seconds > 0.0).then_some(seconds * 1000.0)
}

/// Whether a tokens or requests limit can be kept: it is the divisor of every reading of that quota.
pub(super) fn is_positive_limit(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

/// An RFC 3339 reset header, bounded; `None` when it names no moment.
fn reset_timestamp(value: Option<&str>) -> Option<String> {
    let text = safe_line(value.filter(|v| !v.is_empty())?, 64);
    date::parse(&text).is_finite().then_some(text)
}

fn number_header(headers: &Headers, name: &str) -> Option<f64> {
    headers.get(name).map(parse_float).filter(|n| !n.is_nan())
}

/// What one reading says of the windows of a plan.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct StatedWindows {
    pub session: bool,
    pub weekly: bool,
    /// The usage probe, which reads every limit at once: its word that there is no session window also clears a
    /// reading left from before the plan changed. The headers of one answer are weaker evidence of absence.
    pub clear: bool,
    /// A window that is still there accounts for a stored `rejected`, so the verdict stays.
    pub rejection_explained: bool,
}

/// Note whether the subscription meters a session (5-hour) window: yes when a reading stated one, no when it stated
/// the weekly one alone, and nothing when it stated neither. A fact of its own, because the reading itself is cleared
/// whenever its window runs out.
pub(super) fn note_session_window(q: &mut Quota, stated: StatedWindows) {
    if stated.session {
        q.session_window_stated = Some(true);
        return;
    }
    if !stated.weekly {
        return;
    }
    q.session_window_stated = Some(false);
    if !stated.clear {
        return;
    }
    let had_reading = q.unified_5h.is_some() || q.unified_5h_reset.is_some();
    q.unified_5h = None;
    q.unified_5h_reset = None;
    q.unified_5h_seen_at = None;
    // The verdict is about the shared windows, and with this one gone nothing else would clear it before it is stale.
    if had_reading && q.unified_status.as_deref() == Some("rejected") && !stated.rejection_explained {
        q.clear_status();
    }
}

/// Learned the weekly limit of an account that was being probed: the next selection weighs all accounts again.
fn end_probing(account: &AccountRef) -> bool {
    account.update(|a| {
        let learned = a.probing && a.quota.unified_7d_reset.is_some();
        if learned {
            a.probing = false;
            a.requalify = true;
        }
        learned
    })
}

fn shown(account: &AccountRef) -> String {
    safe_line(&account.name(), 64)
}

impl AccountManager {
    /// The rate-limit headers of a Codex answer.
    fn update_codex_quota(&self, account: &AccountRef, headers: &Headers, model: Option<&str>) {
        let parsed = parse_codex_quota(headers);
        if let Some(plan) = parse_codex_plan_type(headers) {
            self.set_plan_type(account, &plan);
        }
        let now = now_ms();
        let mut observed = Vec::new();
        // Which limit metered this model: nothing but the answer says so.
        let metered = parse_codex_active_limit(headers).zip(model.map(|m| safe_line(m, 64).to_lowercase()));
        account.update(|a| {
            let q = &mut a.quota;
            if let Some((active, key)) = metered.filter(|(_, key)| !key.is_empty()) {
                // Inserted anew, so that the order is recency and the oldest makes room.
                q.codex_model_limits.shift_remove(&key);
                while q.codex_model_limits.len() >= MAX_CODEX_MODEL_LIMITS {
                    q.codex_model_limits.shift_remove_index(0);
                }
                q.codex_model_limits.insert(key, safe_line(&active, 64));
            }
            if parsed.unified_5h.is_some() {
                q.unified_5h = parsed.unified_5h;
                q.unified_5h_seen_at = Some(now);
            }
            if parsed.unified_7d.is_some() {
                q.unified_7d = parsed.unified_7d;
                q.unified_7d_seen_at = Some(now);
                observed.push("unified7d".to_string());
            }
            q.unified_5h_reset = parsed.unified_5h_reset.or(q.unified_5h_reset);
            q.unified_7d_reset = parsed.unified_7d_reset.or(q.unified_7d_reset);
            let (session, weekly) = (parsed.unified_5h.is_some(), parsed.unified_7d.is_some());
            note_session_window(q, StatedWindows { session, weekly, ..StatedWindows::default() });
            q.codex_model_buckets_read = true;
            for bucket in parsed.model_buckets {
                let slug = safe_line(&bucket.slug, 64);
                if slug.is_empty() {
                    continue;
                }
                let buckets = &mut q.codex_model_buckets;
                while !buckets.contains_key(&slug) && buckets.len() >= MAX_CODEX_MODEL_BUCKETS {
                    let stalest = buckets.iter().min_by(|x, y| x.1.seen_at.total_cmp(&y.1.seen_at));
                    let Some(stalest) = stalest.map(|(slug, _)| slug.clone()) else { break };
                    buckets.shift_remove(&stalest);
                }
                let reading = CodexModelBucket {
                    name: safe_line(&bucket.name, 64),
                    utilization: Some(bucket.utilization),
                    reset_at: bucket.reset_at,
                    seen_at: now,
                };
                buckets.insert(slug, reading);
            }
        });
        if end_probing(account) {
            console_log!("[TeamClaude] Learned weekly quota for \"{}\", re-evaluating selection", shown(account));
        }
        self.observe_burn_rate(account, &observed);
        self.observe_outside_spend(account, &observed, true);
        account.update(|a| {
            a.usage.total_requests += 1;
            a.usage.last_used = Some(now);
        });
        if let Some(bucket) = self.near_quota_bucket(account, None) {
            let pct = self.bucket_pct(account, &bucket, None).map_or_else(String::new, |pct| format!(" ({pct}%)"));
            console_log!("[TeamClaude] \"{}\" near {bucket} quota{pct}", shown(account));
        }
    }

    /// The rate-limit headers of an answer, which also counts the request. `status` is the answer's, where the caller
    /// has one; it only tells whether a missing session window says anything.
    pub fn update_quota(&self, index: i64, headers: &Headers, model: Option<&str>, status: Option<u16>) {
        let Some(account) = self.account(index) else { return };
        let now = now_ms();
        let model = model.filter(|m| !m.is_empty());
        if let Some(name) = model.map(|m| safe_line(m, 64)).filter(|name| !name.is_empty()) {
            account.update(|a| {
                let seen = &mut a.usage.recent_models;
                seen.insert(name, now);
                seen.sort_by(|_, x, _, y| y.total_cmp(x));
                seen.truncate(MAX_RECENT_MODELS);
            });
        }
        if account.borrow().provider == Provider::Codex {
            return self.update_codex_quota(&account, headers, model);
        }
        let unified = |name: &str| headers.get(&format!("anthropic-ratelimit-unified-{name}"));
        let mut observed = Vec::new();
        account.update(|a| {
            let subscription = a.kind == "oauth" && a.upstream.is_none();
            let q = &mut a.quota;
            let used_5h = number_header(headers, "anthropic-ratelimit-unified-5h-utilization");
            let used_7d = number_header(headers, "anthropic-ratelimit-unified-7d-utilization");
            if used_5h.is_some() {
                q.unified_5h = used_5h;
                q.unified_5h_seen_at = Some(now);
            }
            if used_7d.is_some() {
                q.unified_7d = used_7d;
                q.unified_7d_seen_at = Some(now);
                observed.push("unified7d".to_string());
            }
            // A 5-hour window with no weekly one is a Team seat.
            if used_7d.is_some() || used_5h.is_some() {
                q.weekly_window_stated = Some(used_7d.is_some());
            }
            // The mirror of it, a week with no session window, is believed only from an answer that names the session
            // window in no header at all and was served: a refusal over the week can carry its headers alone, and the
            // note would stand for days. And only of an Anthropic subscription.
            if subscription {
                let names_session = headers.names().any(|n| n.starts_with("anthropic-ratelimit-unified-5h-"));
                let refused = status.is_some_and(|s| s >= 400)
                    || ["status", "7d-status", "7d_oi-status"].iter().any(|k| unified(k) == Some("rejected"));
                let stated = StatedWindows {
                    session: used_5h.is_some(),
                    weekly: used_7d.is_some() && !names_session && !refused,
                    ..StatedWindows::default()
                };
                note_session_window(q, stated);
            }
            q.unified_5h_reset = reset_header_ms(unified("5h-reset")).or(q.unified_5h_reset);
            q.unified_7d_reset = reset_header_ms(unified("7d-reset")).or(q.unified_7d_reset);
            // `7d_oi` ("overage included") is the weekly limit of Fable, and rides on Fable answers only.
            if let Some(used) = number_header(headers, "anthropic-ratelimit-unified-7d_oi-utilization") {
                q.unified_7d_fable = Some(used);
                q.unified_7d_fable_seen_at = Some(now);
                observed.push("unified7dFable".to_string());
            }
            q.unified_7d_fable_reset = reset_header_ms(unified("7d_oi-reset")).or(q.unified_7d_fable_reset);
        });
        if end_probing(&account) {
            console_log!("[TeamClaude] Learned weekly quota for \"{}\", re-evaluating selection", shown(&account));
        }
        account.update(|a| {
            // The verdict is on this answer. A family's spent window makes it `rejected` too, while the shared windows
            // on the same answer say `allowed`: then it is the family's, whose reading above already bars the family.
            if let Some(verdict) = unified("status").filter(|s| !s.is_empty()) {
                let shared = [unified("5h-status"), unified("7d-status")].map(|s| s.filter(|s| !s.is_empty()));
                let shared_allowed = shared.iter().any(Option::is_some) && !shared.contains(&Some("rejected"));
                let family_only = verdict == "rejected" && shared_allowed;
                a.quota.unified_status = Some(if family_only { "allowed".into() } else { safe_line(verdict, 32) });
                a.quota.unified_status_seen_at = Some(now);
            }
            note_standard_limits(&mut a.quota, headers);
        });
        self.observe_burn_rate(&account, &observed);
        self.observe_outside_spend(&account, &observed, false);
        account.update(|a| {
            a.usage.total_requests += 1;
            a.usage.last_used = Some(now);
        });
        if let Some(bucket) = self.near_quota_bucket(&account, model) {
            let pct = self.bucket_pct(&account, &bucket, model).map_or_else(|| "?".into(), js::to_string);
            console_log!(
                "[TeamClaude] Account \"{}\" at {pct}% {bucket} usage — will switch on next request",
                shown(&account)
            );
        }
    }

    /// A reading of the usage endpoint (the background probe), which counts no traffic. A read that failed states
    /// nothing, and has nothing to apply.
    pub fn apply_usage_data(&self, index: i64, usage: &Usage) {
        let Some(account) = self.account(index) else { return };
        let now = now_ms();
        let name = shown(&account);
        let mut said = Vec::new();
        let mut observed: Vec<String> = Vec::new();
        account.update(|a| {
            for (bucket, reading) in [("unified5h", usage.five_hour), ("unified7d", usage.seven_day)] {
                let (Some(reading), Some(window)) = (reading, a.quota.window_mut(bucket)) else { continue };
                if reading.utilization.is_some() {
                    *window.utilization = reading.utilization;
                    *window.seen_at = Some(now);
                    if bucket == "unified7d" {
                        observed.push(bucket.into());
                    }
                }
                *window.reset_at = reading.reset_at.or(*window.reset_at);
            }
            // Keyed on the reading, not on the window being there: a window without a utilization is no reading.
            let read = |window: Option<WindowReading>| window.is_some_and(|w| w.utilization.is_some());
            let (session, weekly) = (read(usage.five_hour), read(usage.seven_day));
            if session || weekly {
                a.quota.weekly_window_stated = Some(weekly);
            }

            // A family missing from a payload that listed the scoped limits has none any more, and the old number must
            // go, or it would gate on a limit that is no longer there. A payload without the list proves nothing. The
            // reset is taken as stated, a missing one included: a window that has not started has none.
            for ((bucket, label), reading) in
                FAMILY_WEEKLY_BUCKETS.into_iter().zip([usage.seven_day_fable, usage.seven_day_sonnet])
            {
                let threshold = self.threshold_for(bucket, Some(a));
                let Some(window) = a.quota.window_mut(bucket) else { continue };
                let spent = |used: Option<f64>| used.is_some_and(|used| used >= threshold);
                let was_spent = spent(*window.utilization);
                match reading {
                    Some(reading) if reading.utilization.is_some() => {
                        *window.utilization = reading.utilization;
                        *window.reset_at = reading.reset_at;
                        *window.seen_at = Some(now);
                        observed.push(bucket.into());
                    }
                    None if usage.scoped_weekly_listed => window.clear(),
                    _ => continue,
                }
                if was_spent && !spent(a.quota.utilization(bucket)) {
                    said.push(format!("{label} weekly quota confirmed available by probe"));
                }
            }
            // The other families: replaced as a whole, for the same reason.
            if usage.scoped_weekly_listed || !usage.scoped_weekly.is_empty() {
                a.quota.scoped_weekly = usage.scoped_weekly.clone();
                let read = usage.scoped_weekly.iter().filter(|(_, w)| w.utilization.is_some());
                observed.extend(read.map(|(family, _)| format!("scoped:{family}")));
            }

            // After the families, so that a stored rejection is judged on what this payload says of them. A session
            // reading that held the account and is cleared here returns it to rotation as its expiry would.
            let gating = self.session_reading_gates(a);
            let names_session = usage.five_hour.is_some_and(|w| w.reset_at.is_some()) || usage.session_listed;
            let stated = StatedWindows {
                session,
                weekly: weekly && !names_session,
                clear: true,
                rejection_explained: self.weekly_explains_rejection(a),
            };
            note_session_window(&mut a.quota, stated);
            if gating && a.quota.unified_5h.is_none() {
                a.session_reset_pending = true;
            }
        });
        self.observe_burn_rate(&account, &observed);
        self.observe_outside_spend(&account, &observed, true);
        account.update(|a| {
            // A payload that says nothing of them leaves the last reading, whose age tells what it is worth.
            if let Some(banked) = usage.reset_credits {
                a.quota.reset_credits = Some(ResetCredits {
                    available: banked.available,
                    applicable: Some(banked.applicable),
                    seen_at: now,
                    expires_at: banked.expires_at,
                    fable: Some(banked.fable),
                    fable_expires_at: banked.fable_expires_at,
                });
            }
            // Real money is the one change that cannot be told from the bars, so its start is said.
            if let Some(spend) = &usage.spend {
                let was = a.quota.spend.replace(spend.clone());
                if spend.enabled && !was.as_ref().is_some_and(|s| s.enabled) {
                    said.push("can bill real money past its plan limits (extra usage is enabled upstream)".into());
                }
                let spends = |used: Option<f64>| used.is_some_and(|used| used > 0.0);
                if spends(spend.used_minor) && !spends(was.and_then(|s| s.used_minor)) {
                    said.push(format!("has started spending real money: {}", format_money(Some(spend))));
                }
            }
        });
        for line in said {
            console_log!("[TeamClaude] Account \"{name}\" {line}");
        }
        end_probing(&account);
    }

    /// A reading of Codex's `/wham/usage`, which counts no traffic.
    pub fn apply_codex_usage_data(&self, index: i64, usage: &CodexUsage) {
        let Some(account) = self.account(index) else { return };
        let now = now_ms();
        account.update(|a| {
            for (bucket, reading) in [("unified5h", usage.five_hour), ("unified7d", usage.seven_day)] {
                if let (Some(reading), Some(window)) = (reading, a.quota.window_mut(bucket)) {
                    *window.utilization = reading.utilization;
                    *window.reset_at = reading.reset_at;
                    *window.seen_at = Some(now);
                }
            }
        });
        // Read without spending, so it can close an idle interval.
        if usage.seven_day.is_some_and(|w| w.utilization.is_some()) {
            self.observe_outside_spend(&account, &["unified7d".into()], true);
        }
        let stated = StatedWindows {
            session: usage.five_hour.is_some(),
            weekly: usage.seven_day.is_some(),
            clear: true,
            ..StatedWindows::default()
        };
        account.update(|a| note_session_window(&mut a.quota, stated));
        if let Some(plan) = &usage.plan_type {
            self.set_plan_type(&account, plan);
        }
        account.update(|a| {
            if let Some(credits) = usage.reset_credits {
                a.quota.reset_credits = Some(ResetCredits {
                    available: credits.available,
                    applicable: credits.applicable,
                    seen_at: now,
                    ..ResetCredits::default()
                });
            }
            let buckets = usage.model_buckets.iter().take(MAX_CODEX_MODEL_BUCKETS).filter(|b| !b.slug.is_empty());
            a.quota.codex_model_buckets_read = true;
            a.quota.codex_model_buckets = buckets
                .map(|bucket| {
                    let reading = CodexModelBucket {
                        name: safe_line(if bucket.name.is_empty() { &bucket.slug } else { &bucket.name }, 64),
                        utilization: Some(bucket.utilization),
                        reset_at: bucket.reset_at,
                        seen_at: now,
                    };
                    (safe_line(&bucket.slug, 64), reading)
                })
                .collect();
        });
        end_probing(&account);
    }

    /// The plan an OAuth profile shows (`fetch_profile`). A lapsed one is only reported: whether the account still
    /// serves is for upstream's answers to say.
    pub fn apply_profile_data(&self, index: i64, profile: &Value) {
        let Some(account) = self.account(index) else { return };
        if !truthy(profile) || truthy(&profile["error"]) {
            return;
        }
        let (plan, tier) = account.with(|a| (plan_of(a), a.rate_limit_tier.clone()));
        self.update_plan_metadata(&account, profile);
        let name = shown(&account);
        let (now, tier_now, lost) =
            account.with(|a| (plan_of(a), a.rate_limit_tier.clone(), a.subscription_lost.is_some()));
        let flags = [&profile["hasClaudeMax"], &profile["hasClaudePro"]];
        let label = |plan: &str, tier: &Option<String>| match tier {
            Some(tier) => format!("Claude {plan} ({})", safe_line(tier, 64)),
            None => format!("Claude {plan}"),
        };
        if let Some(plan) = plan.filter(|_| flags.iter().all(|f| **f == Value::Bool(false))) {
            // A reload puts back the plan the row was signed in with, and the same loss is read again.
            if lost {
                return;
            }
            account.update(|a| {
                a.subscription_lost = Some(SubscriptionLost { plan: plan.into(), since: now_ms() });
            });
            console_log!(
                "[TeamClaude] Account \"{name}\": its OAuth profile no longer shows the Claude {plan} plan — renew the plan or disable the account"
            );
        } else if lost && flags.iter().any(|f| **f == Value::Bool(true)) {
            account.update(|a| a.subscription_lost = None);
            self.clear_family_refusals_for_plan_change(&account);
            console_log!(
                "[TeamClaude] Account \"{name}\": its OAuth profile shows the Claude {} plan again",
                now.unwrap_or("null")
            );
        } else if let (Some(plan), Some(now)) = (plan, now)
            && (plan != now || (tier.is_some() && tier_now != tier))
        {
            console_log!(
                "[TeamClaude] Account \"{name}\": plan changed from {} to {}",
                label(plan, &tier),
                label(now, &tier_now)
            );
        }
    }

    /// Take over the plan fields that `metadata` states, from a profile or from a reloaded entry.
    pub fn update_plan_metadata(&self, account: &AccountRef, metadata: &Value) {
        let changed = account.update(|a: &mut Account| {
            let plan = plan_of(a);
            let mut tier_changed = false;
            let fields = [
                ("organizationType", &mut a.organization_type),
                ("rateLimitTier", &mut a.rate_limit_tier),
                ("seatTier", &mut a.seat_tier),
            ];
            for (key, field) in fields {
                if let Some(stated) = metadata[key].as_str() {
                    tier_changed |= field.as_deref() != Some(stated);
                    *field = Some(stated.into());
                }
            }
            a.has_claude_max = metadata["hasClaudeMax"].as_bool().or(a.has_claude_max);
            a.has_claude_pro = metadata["hasClaudePro"].as_bool().or(a.has_claude_pro);
            tier_changed || plan != plan_of(a)
        });
        if changed {
            self.clear_family_refusals_for_plan_change(account);
        }
    }

    pub(super) fn clear_family_refusals_for_plan_change(&self, account: &AccountRef) {
        if account.update(|a| std::mem::take(&mut a.family_refusals)).is_empty() {
            return;
        }
        console_log!("[TeamClaude] Account \"{}\": cleared usage-credit holds from its previous plan", shown(account));
    }

    /// A third-party backend's own reading (`backend_quota.rs`), kept apart from the subscription windows.
    pub fn apply_backend_quota(&self, index: i64, reading: BackendQuota) {
        if let Some(account) = self.account(index) {
            account.update(|a| a.quota.backend = Some(reading));
        }
    }

    /// Hold an account after a 429 over its quota.
    pub fn mark_rate_limited(&self, index: i64, retry_after_seconds: f64) {
        let Some(account) = self.account(index) else { return };
        if !(retry_after_seconds.is_finite() && retry_after_seconds > 0.0) {
            return;
        }
        // An answer to a request already on its way must not turn an account in error into a hold that ends by itself.
        if account.borrow().status == AccountStatus::Error {
            return;
        }
        let now = now_ms();
        account.update(|a| {
            a.status = AccountStatus::Throttled;
            a.rate_limited_until = Some(now + retry_after_seconds * 1000.0);
            // A probe may revalidate the hold only a while after this, and one that is refused again moves it on.
            a.throttled_at = Some(now);
        });
        console_log!(
            "[TeamClaude] Account \"{}\" rate limited for {}s",
            shown(&account),
            js::to_string(retry_after_seconds)
        );
    }

    /// Any answer other than a 429 on a held account: the hold no longer applies.
    pub fn clear_rate_limited(&self, index: i64) {
        let Some(account) = self.account(index).filter(|a| a.borrow().status == AccountStatus::Throttled) else {
            return;
        };
        account.update(|a| {
            a.status = AccountStatus::Active;
            a.rate_limited_until = None;
            a.throttled_at = None;
        });
        console_log!(
            "[TeamClaude] Account \"{}\" revalidated — rate limit no longer applies, back in rotation",
            shown(&account)
        );
    }

    /// Whether a weekly reading still on the account is at its threshold, and so may be what a stored `rejected` is
    /// about.
    pub(super) fn weekly_explains_rejection(&self, account: &Account) -> bool {
        ["unified7d", "unified7dSonnet", "unified7dFable"].iter().any(|bucket| {
            account.quota.utilization(bucket).is_some_and(|used| used >= self.threshold_for(bucket, Some(account)))
        })
    }

    /// A usage-limit reset has landed: drop the stored `rejected`, which a new reading does not touch.
    pub fn clear_upstream_rejected(&self, index: i64) {
        let Some(account) = self.account(index) else { return };
        if account.borrow().quota.unified_status.as_deref() != Some("rejected") {
            return;
        }
        account.update(|a| a.quota.clear_status());
        console_log!("[TeamClaude] Account \"{}\" upstream rejection cleared — it no longer applies", shown(&account));
    }
}

/// The limits of an API key. A limit that is no positive number makes the answer no reading of that quota: nothing sent
/// with it is kept, or the new remainder, read against the limit already held, could lift a cap that had tripped, and
/// its reset end the pair early or keep it for ever. The reset is shared: a good reading of the other quota sets it.
fn note_standard_limits(q: &mut Quota, headers: &Headers) {
    let read = |quota: &str| {
        let header = |name: &str| headers.get(&format!("anthropic-ratelimit-{quota}-{name}"));
        let whole = |name: &str| header(name).map(|v| parse_int(v, 10));
        let limit = whole("limit");
        if limit.is_some_and(|limit| !is_positive_limit(limit)) {
            return (None, None, None);
        }
        (limit, whole("remaining").filter(|n| !n.is_nan()), reset_timestamp(header("reset")))
    };
    let (tokens_limit, tokens_remaining, tokens_reset) = read("tokens");
    let (requests_limit, requests_remaining, requests_reset) = read("requests");
    q.tokens_limit = tokens_limit.or(q.tokens_limit);
    q.tokens_remaining = tokens_remaining.or(q.tokens_remaining);
    q.requests_limit = requests_limit.or(q.requests_limit);
    q.requests_remaining = requests_remaining.or(q.requests_remaining);
    if let Some(at) = tokens_reset.or(requests_reset) {
        q.resets_at = Some(at);
    }
}
