//! What `/teamclaude/status` shows of the pool (`src/account-manager.js`, 8551–8765: `getStatus`,
//! `creditStatus`, `setCreditConfig`). No credentials.

use indexmap::IndexSet;
use serde_json::{Map, Value, json};

use super::{
    Account, AccountManager, AccountRef, AccountStatus, AccountUsage, BackendQuota, BillingHold, CodexModelBucket,
    ErrorReason, Quota, Spend, WindowReading,
};
use crate::account_routing::describe_routing;
use crate::adaptive_distribution::Scoring;
use crate::api_credit::{credit_view, empty_credit_state, roll_credit_cycle};
use crate::clock::now_ms;
use crate::js::date::iso_string;
use crate::js::value::{deep_equal, number};
use crate::provider::{DEFAULT_PROVIDER, Provider, provider_of};

impl AccountManager {
    /// The account's API credit as payloads carry it, `None` without a credit setting. A cycle that ended while nothing
    /// was served is turned over first.
    pub fn credit_status(&self, account: &AccountRef, now: f64) -> Option<Value> {
        account.update(|a| {
            let Account { credit_config, credit_state, .. } = a;
            if credit_config.is_null() {
                return None;
            }
            roll_credit_cycle(credit_config, credit_state, now);
            credit_view(credit_config, credit_state, now)
        })
    }

    /// Apply a reloaded credit setting, `Null` for none. A hold to the end of the cycle was worked out from the setting,
    /// so a corrected amount or renewal day lifts it; any other reload leaves it. What another admin key read is
    /// dropped: it may be of another organization.
    pub fn set_credit_config(&self, index: i64, credit: Value) {
        let Some(account) = self.account(index) else { return };
        let same = |key: &str| deep_equal(&credit[key], &account.borrow().credit_config[key]);
        let corrected = credit.is_null() || !same("anchorDay") || !same("amountMinor");
        if corrected && account.borrow().billing_hold == Some(BillingHold::Credit) {
            self.clear_billing_rejected(index);
        }
        let new_key = !same("adminKey");
        account.update(|a| {
            if credit.is_null() || !a.credit_state.is_object() {
                a.credit_state = empty_credit_state();
            }
            if new_key {
                a.credit_state["admin"] = Value::Null;
            }
            a.credit_config = credit.clone();
        });
    }

    /// Everything the status shows of the pool. `session_detail` (`proxy.sessionDetail`) adds a row per session, which
    /// names it, its client and its dimensions to every holder of a key.
    pub fn get_status(&self, session_detail: bool) -> Value {
        let now = now_ms();
        // First what has run out: nothing else on the read path does it, and an idle server would report windows whose
        // reset has passed. Then the fallback episodes, before the cursors are read.
        self.sweep_expired_quotas();
        self.sweep_fallback();
        let sessions = self.session_tracker.borrow_mut().stats(now, session_detail);
        let accounts = self.list();
        let (mut current_accounts, mut current_indexes, mut default_targets) = (Map::new(), Map::new(), Map::new());
        let providers: IndexSet<Provider> = accounts.iter().map(|a| a.with(provider_of)).collect();
        for provider in providers {
            let index = self.current_index_for(provider);
            let name = index.and_then(|index| self.account(index)).map(|a| a.name());
            let key = provider.as_str();
            current_accounts.insert(key.into(), json!(name));
            // A name is ambiguous when an address is both a login of its own and a shared key.
            current_indexes.insert(key.into(), json!(index));
            default_targets.insert(key.into(), json!(self.route_target(None, provider)));
        }
        let mut out = Map::new();
        let mut put = |key: &str, value: Value| _ = out.insert(key.into(), value);
        if let Some(current) = self.account(self.current_index.get()) {
            put("currentAccount", json!(current.name()));
        }
        put("currentAccounts", current_accounts.into());
        put("currentIndexes", current_indexes.into());
        put("defaultTargets", default_targets.into());
        // Where a request goes that no route claims, which is not always the current account.
        put("defaultTarget", json!(self.route_target(None, DEFAULT_PROVIDER)));
        put("switchThreshold", number(self.effective_threshold()));
        let table = self.switch_threshold.borrow().clone();
        put("switchThresholds", if table.is_object() { table } else { Value::Null });
        let routing = self.expiry_routing.get();
        put(
            "expiryRouting",
            json!({
                "enabled": routing.enabled,
                "tolerance": number(routing.tolerance),
                "preempt": routing.preempt,
                "reclaimHours": number(routing.reclaim_hours),
                "reclaimAcrossOrganizations": routing.reclaim_across_organizations,
            }),
        );
        put("advisorEligibility", json!(self.advisor_eligibility.get().as_str()));
        let narrowing = self
            .advisor_narrowing
            .borrow()
            .as_ref()
            .map(|n| json!({"model": n.model, "eligible": n.eligible, "of": n.of, "at": number(n.at)}));
        put("advisorNarrowing", json!(narrowing));
        put("routes", self.get_routes().into());
        let mut session_view = sessions.clone();
        session_view["distribute"] = json!(self.distribute_sessions());
        session_view["mode"] = json!(self.distribution_mode.get().as_str());
        session_view["scoring"] = json!(match self.scoring.get() {
            Scoring::Burndown => "burndown",
            Scoring::Pressure => "pressure",
        });
        session_view["draining"] = json!(self.draining_count());
        put("sessions", session_view);
        put("sessionPins", self.session_pins.borrow_mut().list(session_detail, now).into());
        put("adaptive", self.adaptive_stats_cached(now));
        put("fleetForecast", self.fleet_forecast_status(now).map_or(Value::Null, |f| f.to_json()));
        put("fleetTimeline", self.fleet_timeline_status(now).unwrap_or(Value::Null));
        put("accounts", accounts.iter().map(|a| self.account_row(a, &sessions, now)).collect());
        Value::Object(out)
    }

    /// One account's row.
    fn account_row(&self, account: &AccountRef, sessions: &Value, now: f64) -> Value {
        // Asked outside a borrow: these may clear what has run out.
        let on_extra_usage = self.on_extra_usage(account.index());
        let fallback_tier = self.fallback_tier(account, None, None).map(|tier| tier.as_str());
        // Read ahead of the next line, which ends a hold that has run out: the row says what it was.
        let status = account.borrow().status;
        let unavailable = self.unavailable_reason(account, None, None);
        let pressure = self.expiry_pressure(account, None, now);
        let outside: Map<String, Value> =
            self.outside_spend_status(account, now).into_iter().map(|(key, view)| (key, view.to_json())).collect();
        let forecast: Map<String, Value> =
            self.forecast_status(account, now).into_iter().map(|(key, view)| (key, view.to_json())).collect();
        let credit = self.credit_status(account, now);
        let a = account.borrow();
        let index = a.index.to_string();
        let ahead = |at: Option<f64>| at.filter(|at| *at > now).map(iso_string);
        let count = |table: &str| sessions[table].get(&index).cloned().unwrap_or(json!(0));

        let mut row = Map::new();
        let mut put = |key: &str, value: Value| _ = row.insert(key.into(), value);
        put("name", json!(a.name));
        put("type", json!(a.kind));
        put("provider", json!(a.provider.as_str()));
        put("orgName", json!(a.org_name));
        put("priority", number(a.priority));
        put("recentRequests", json!(self.session_tracker.borrow_mut().recent_requests_for(a.index, now)));
        put("displayOrder", num(a.display_order));
        put("disabled", json!(a.disabled));
        put("cordoned", json!(a.cordoned));
        if a.cordoned {
            put("cordonRemaining", json!(self.cordon_remaining(a.index, Some(&sessions["knownPerAccount"]))));
        }
        put("maxUsage", a.max_usage.clone());
        put("endsAt", num(a.ends_at));
        put("maxSpend", num(a.max_spend));
        put("switchThreshold", a.switch_threshold.clone());
        put("allowExtraUsage", json!(a.allow_extra_usage));
        put("preferExtraUsage", json!(a.prefer_extra_usage));
        put("afterResets", json!(a.after_resets));
        put("localAI", json!(a.local_ai));
        put("onExtraUsage", json!(on_extra_usage));
        put("fallbackTier", json!(fallback_tier));
        put("routing", json!(a.routing.as_ref().map(describe_routing)));
        put("status", json!(status.as_str()));
        let error = a.error_reason.as_ref().filter(|_| status == AccountStatus::Error);
        put("errorReason", error.map_or(Value::Null, ErrorReason::to_json));
        put("lastRefreshAt", num(a.last_refresh_at));
        if let Some(at) = a.refresh_token_expires_at {
            put("refreshTokenExpiresAt", number(at));
        }
        if a.long_lived {
            put("longLived", json!(true));
            put("expiresAt", num(a.expires_at));
        }
        let lost = a.subscription_lost.as_ref().map(|l| json!({"plan": l.plan, "since": number(l.since)}));
        put("subscriptionLost", json!(lost));
        put("unavailable", json!(unavailable));
        put("sessions", count("perAccount"));
        put("knownSessions", count("knownPerAccount"));
        put("pressure", num(pressure));
        put("sessionsByBucket", sessions["perAccountBucket"].get(&index).cloned().unwrap_or(Value::Null));
        let mut quota = quota_view(&a.quota);
        quota.insert("outsideSpend".into(), outside.into());
        quota.insert("forecast".into(), forecast.into());
        put("quota", quota.into());
        put("usage", usage_view(&a.usage));
        put("rateLimitedUntil", json!(a.rate_limited_until.map(iso_string)));
        put("pausedUntil", json!(ahead(a.paused_until)));
        put("entitlementDeniedUntil", json!(ahead(a.entitlement_denied_until)));
        let denial = a.entitlement_denial.as_ref();
        put(
            "entitlementDenial",
            json!(denial.map(|d| json!({"detail": d.detail, "since": number(d.since), "count": d.count}))),
        );
        let refusals = a.family_refusals.values().map(|r| {
            json!({
                "family": r.family,
                "model": r.model,
                "reason": r.reason,
                "detail": r.detail,
                "until": ahead(r.until),
                "since": number(r.since),
                "count": r.count,
            })
        });
        put("familyRefusals", refusals.collect());
        let denials = a.model_denials.values().map(|d| {
            json!({
                "model": d.model,
                "until": ahead(d.until),
                "detail": d.detail,
                "since": number(d.since),
                "count": d.count,
            })
        });
        put("modelDenials", denials.collect());
        put("routingFailedUntil", json!(ahead(a.routing_failed_until)));
        put("billingRejectedUntil", json!(ahead(a.billing_rejected_until)));
        let hold = a.billing_hold.filter(|_| a.billing_rejected_until.is_some_and(|until| until > now));
        put(
            "billingHold",
            json!(hold.map(|hold| match hold {
                BillingHold::Credit => "credit",
                BillingHold::Cooldown => "cooldown",
            })),
        );
        put("credentialRejectedUntil", json!(ahead(a.credential_rejected_until)));
        if !a.credit_config.is_null() {
            put("credit", credit.unwrap_or(Value::Null));
        }
        Value::Object(row)
    }
}

fn num(value: Option<f64>) -> Value {
    value.map_or(Value::Null, number)
}

impl ErrorReason {
    pub fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "detail": self.detail,
            "since": number(self.since),
            "remedy": self.remedy,
            "link": self.link,
        })
    }
}

impl Spend {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "usedMinor": num(self.used_minor),
            "limitMinor": num(self.limit_minor),
            "currency": self.currency,
            "exponent": number(self.exponent),
            "userDisabled": self.user_disabled,
            "disabledReason": self.disabled_reason,
        })
    }
}

impl WindowReading {
    pub fn to_json(&self) -> Value {
        json!({"utilization": num(self.utilization), "resetAt": num(self.reset_at)})
    }
}

impl BackendQuota {
    /// `windows` is there only when the provider reports windows apart.
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "label": self.label,
            "text": self.text,
            "utilization": num(self.utilization),
        });
        let windows: Map<String, Value> =
            [("fiveHour", self.five_hour), ("weekly", self.weekly), ("monthly", self.monthly)]
                .into_iter()
                .filter_map(|(key, window)| Some((key.to_string(), window?.to_json())))
                .collect();
        if !windows.is_empty() {
            out["windows"] = windows.into();
        }
        out["at"] = number(self.at);
        out
    }
}

/// `account.quota` under the sample's names and in its order. What is only ever learned comes last and is absent until
/// then.
pub(crate) fn quota_view(q: &Quota) -> Map<String, Value> {
    let mut out = Map::new();
    let mut put = |key: &str, value: Value| _ = out.insert(key.into(), value);
    put("tokensLimit", num(q.tokens_limit));
    put("tokensRemaining", num(q.tokens_remaining));
    put("requestsLimit", num(q.requests_limit));
    put("requestsRemaining", num(q.requests_remaining));
    put("unified5h", num(q.unified_5h));
    put("unified7d", num(q.unified_7d));
    put("unified7dSonnet", num(q.unified_7d_sonnet));
    put("unified7dFable", num(q.unified_7d_fable));
    put("unified5hReset", num(q.unified_5h_reset));
    put("unified7dReset", num(q.unified_7d_reset));
    put("unified7dSonnetReset", num(q.unified_7d_sonnet_reset));
    put("unified7dFableReset", num(q.unified_7d_fable_reset));
    put("unified5hSeenAt", num(q.unified_5h_seen_at));
    put("unified7dSeenAt", num(q.unified_7d_seen_at));
    put("unified7dSonnetSeenAt", num(q.unified_7d_sonnet_seen_at));
    put("unified7dFableSeenAt", num(q.unified_7d_fable_seen_at));
    put("unifiedStatus", json!(q.unified_status));
    put("weeklyWindowStated", json!(q.weekly_window_stated));
    put("sessionWindowStated", json!(q.session_window_stated));
    put("backend", q.backend.as_ref().map_or(Value::Null, BackendQuota::to_json));
    put("unifiedStatusSeenAt", num(q.unified_status_seen_at));
    let scoped: Map<String, Value> = q.scoped_weekly.iter().map(|(family, w)| (family.clone(), w.to_json())).collect();
    put("scopedWeekly", scoped.into());
    put("spend", q.spend.as_ref().map_or(Value::Null, Spend::to_json));
    put("resetsAt", json!(q.resets_at));
    if let Some(plan) = &q.plan_type {
        put("planType", json!(plan));
    }
    if !q.codex_model_limits.is_empty() {
        let limits: Map<String, Value> =
            q.codex_model_limits.iter().map(|(model, limit)| (model.clone(), json!(limit))).collect();
        put("codexModelLimits", limits.into());
    }
    if q.codex_model_buckets_read || !q.codex_model_buckets.is_empty() {
        let bucket = |b: &CodexModelBucket| {
            json!({
                "name": b.name,
                "utilization": num(b.utilization),
                "resetAt": num(b.reset_at),
                "seenAt": number(b.seen_at),
            })
        };
        let buckets: Map<String, Value> =
            q.codex_model_buckets.iter().map(|(slug, b)| (slug.clone(), bucket(b))).collect();
        put("codexModelBuckets", buckets.into());
    }
    if let Some(credits) = &q.reset_credits {
        put("resetCredits", credits.to_json());
    }
    if let Some(until) = q.claude_reset_hold_until {
        put("claudeResetHoldUntil", number(until));
    }
    out
}

pub(super) fn usage_view(usage: &AccountUsage) -> Value {
    let by_bucket: Map<String, Value> = usage
        .by_bucket
        .iter()
        .map(|(bucket, u)| {
            let view = json!({
                "cacheReadTokens": number(u.cache_read_tokens),
                "cacheCreationTokens": number(u.cache_creation_tokens),
            });
            (bucket.clone(), view)
        })
        .collect();
    let mut out = json!({
        "totalInputTokens": number(usage.total_input_tokens),
        "totalOutputTokens": number(usage.total_output_tokens),
        "totalCacheReadTokens": number(usage.total_cache_read_tokens),
        "totalCacheCreationTokens": number(usage.total_cache_creation_tokens),
        "byBucket": by_bucket,
        "totalRequests": usage.total_requests,
        "lastUsed": usage.last_used.map(iso_string),
    });
    if !usage.recent_models.is_empty() {
        let recent: Map<String, Value> =
            usage.recent_models.iter().map(|(model, at)| (model.clone(), number(*at))).collect();
        out["recentModels"] = recent.into();
    }
    out
}
