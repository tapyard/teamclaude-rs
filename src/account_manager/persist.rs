//! What the state file keeps of the accounts (`src/account-manager.js`, 230–275 and 8442–8545): quota readings, the
//! plan, what was learned, a rejected token. No credentials.

use serde_json::{Map, Value, json};

use super::holds::restore_family_refusals;
use super::readings::is_positive_limit;
use super::{
    Account, AccountManager, AccountRef, AccountStatus, ErrorReason, Quota, ResetCredits, SubscriptionLost,
    WindowReading,
};
use crate::api_credit::{export_credit_state, restore_credit_state};
use crate::clock::now_ms;
use crate::crypto::sha256_hex;
use crate::identity::{distinct_accounts, same_identity};
use crate::js::truthy;
use crate::js::value::number;
use crate::refresh_token_expiry::login_command_for;
use crate::safe_text::safe_line;

/// The errors that are about the token: one that upstream rejected never works again, so the rejection outlives a
/// restart while the account still holds it. A refusal of the account itself is asked again.
const PERSISTED_ERROR_CODES: [&str; 2] = ["credential_rejected", "refresh_rejected"];

/// Which tokens an account holds, as a digest: the state file names the rejected token without holding it.
fn token_fingerprint(a: &Account) -> String {
    let mut digest = sha256_hex(format!("{}\0{}", a.credential, a.refresh_token.as_deref().unwrap_or("")));
    digest.truncate(32);
    digest
}

fn num(value: Option<f64>) -> Value {
    value.map_or(Value::Null, number)
}

fn window_json(window: &WindowReading) -> Value {
    json!({"utilization": num(window.utilization), "resetAt": num(window.reset_at)})
}

fn finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|x| x.is_finite())
}

impl ResetCredits {
    /// As the sample keeps it: a Codex reading has no expiry fields, a Claude one has all of them.
    pub fn to_json(&self) -> Value {
        let mut out = json!({"available": number(self.available), "applicable": num(self.applicable)});
        if let Some(fable) = self.fable {
            out["expiresAt"] = num(self.expires_at);
            out["fable"] = number(fable);
            out["fableExpiresAt"] = num(self.fable_expires_at);
        }
        out["seenAt"] = number(self.seen_at);
        out
    }

    fn read(saved: &Value) -> Option<Self> {
        Some(Self {
            available: finite(&saved["available"])?,
            applicable: finite(&saved["applicable"]),
            seen_at: finite(&saved["seenAt"]).unwrap_or(0.0),
            expires_at: finite(&saved["expiresAt"]),
            fable: finite(&saved["fable"]),
            fable_expires_at: finite(&saved["fableExpiresAt"]),
        })
    }
}

/// The quota fields that survive a restart: levels and resets learned from answers. Not what is derived or passing,
/// such as `probing` or a rate-limit hold. `reset_credits` is no quota, but the probe is off by default, and without
/// it a restart would forget that an account holds one. The two facts about the plan's windows keep a restored row from
/// being drawn one way first and another way after its first reading.
fn quota_json(q: &Quota) -> Value {
    let mut out = Map::new();
    let mut put = |key: &str, value: Value| {
        out.insert(key.into(), value);
    };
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
    put("unifiedStatusSeenAt", num(q.unified_status_seen_at));
    put("tokensLimit", num(q.tokens_limit));
    put("tokensRemaining", num(q.tokens_remaining));
    put("requestsLimit", num(q.requests_limit));
    put("requestsRemaining", num(q.requests_remaining));
    put("resetsAt", json!(q.resets_at));
    let scoped = q.scoped_weekly.iter().map(|(family, window)| (family.clone(), window_json(window)));
    put("scopedWeekly", Value::Object(scoped.collect()));
    // Learned fields: absent, not null, until there is a reading.
    if let Some(credits) = &q.reset_credits {
        put("resetCredits", credits.to_json());
    }
    if let Some(until) = q.claude_reset_hold_until {
        put("claudeResetHoldUntil", number(until));
    }
    put("sessionWindowStated", json!(q.session_window_stated));
    put("weeklyWindowStated", json!(q.weekly_window_stated));
    Value::Object(out)
}

/// Lay a saved quota over what is known; a field that is missing or of another type changes nothing.
fn restore_quota(q: &mut Quota, saved: &Value) {
    let numbers = [
        ("unified5h", &mut q.unified_5h),
        ("unified7d", &mut q.unified_7d),
        ("unified7dSonnet", &mut q.unified_7d_sonnet),
        ("unified7dFable", &mut q.unified_7d_fable),
        ("unified5hReset", &mut q.unified_5h_reset),
        ("unified7dReset", &mut q.unified_7d_reset),
        ("unified7dSonnetReset", &mut q.unified_7d_sonnet_reset),
        ("unified7dFableReset", &mut q.unified_7d_fable_reset),
        ("unified5hSeenAt", &mut q.unified_5h_seen_at),
        ("unified7dSeenAt", &mut q.unified_7d_seen_at),
        ("unified7dSonnetSeenAt", &mut q.unified_7d_sonnet_seen_at),
        ("unified7dFableSeenAt", &mut q.unified_7d_fable_seen_at),
        ("unifiedStatusSeenAt", &mut q.unified_status_seen_at),
        ("tokensLimit", &mut q.tokens_limit),
        ("tokensRemaining", &mut q.tokens_remaining),
        ("requestsLimit", &mut q.requests_limit),
        ("requestsRemaining", &mut q.requests_remaining),
        ("claudeResetHoldUntil", &mut q.claude_reset_hold_until),
    ];
    for (key, field) in numbers {
        *field = finite(&saved[key]).or(*field);
    }
    for (key, field) in [("unifiedStatus", &mut q.unified_status), ("resetsAt", &mut q.resets_at)] {
        if let Some(text) = saved[key].as_str() {
            *field = Some(text.into());
        }
    }
    for (key, field) in
        [("sessionWindowStated", &mut q.session_window_stated), ("weeklyWindowStated", &mut q.weekly_window_stated)]
    {
        *field = saved[key].as_bool().or(*field);
    }
    if let Some(scoped) = saved["scopedWeekly"].as_object() {
        let windows = scoped.iter().filter(|(_, w)| w.is_object()).map(|(family, w)| {
            (family.clone(), WindowReading { utilization: finite(&w["utilization"]), reset_at: finite(&w["resetAt"]) })
        });
        q.scoped_weekly = windows.collect();
    }
    q.reset_credits = ResetCredits::read(&saved["resetCredits"]).or(q.reset_credits.take());
    // An older version kept a limit that is no positive number, and restoring one would make every reading a NaN. The
    // pair was one bad reading and is dropped whole.
    for (limit, remaining) in
        [(&mut q.tokens_limit, &mut q.tokens_remaining), (&mut q.requests_limit, &mut q.requests_remaining)]
    {
        if limit.is_some_and(|limit| !is_positive_limit(limit)) {
            *limit = None;
            *remaining = None;
        }
    }
}

/// What the profile said, and the families the plan refused.
fn profile_json(a: &Account) -> Value {
    let refusals: Vec<Value> = a
        .family_refusals
        .values()
        .map(|r| {
            json!({
                "family": r.family,
                "model": r.model,
                "reason": r.reason,
                "detail": r.detail,
                "since": number(r.since),
                "count": r.count,
                "until": num(r.until),
                "armedAt": number(r.armed_at),
            })
        })
        .collect();
    json!({
        "organizationType": a.organization_type,
        "rateLimitTier": a.rate_limit_tier,
        "seatTier": a.seat_tier,
        "hasClaudeMax": a.has_claude_max,
        "hasClaudePro": a.has_claude_pro,
        "subscriptionLost": a.subscription_lost.as_ref().map(|lost| json!({"plan": lost.plan, "since": number(lost.since)})),
        "familyRefusals": refusals,
    })
}

fn restore_profile(a: &mut Account, saved: &Value) {
    for (key, field) in [
        ("organizationType", &mut a.organization_type),
        ("rateLimitTier", &mut a.rate_limit_tier),
        ("seatTier", &mut a.seat_tier),
    ] {
        if let Some(text) = saved[key].as_str() {
            *field = Some(text.into());
        }
    }
    a.has_claude_max = saved["hasClaudeMax"].as_bool().or(a.has_claude_max);
    a.has_claude_pro = saved["hasClaudePro"].as_bool().or(a.has_claude_pro);
    let lost = &saved["subscriptionLost"];
    if let (Some(plan), Some(since)) = (lost["plan"].as_str(), finite(&lost["since"])) {
        a.subscription_lost = Some(SubscriptionLost { plan: plan.into(), since });
    }
    a.family_refusals = restore_family_refusals(&saved["familyRefusals"]);
}

/// A rejected token, for the state file: the reason with the digest of the token.
fn rejection_json(a: &Account) -> Option<Value> {
    let reason = a
        .error_reason
        .as_ref()
        .filter(|r| a.status == AccountStatus::Error && PERSISTED_ERROR_CODES.contains(&r.code.as_str()))?;
    Some(json!({
        "code": reason.code,
        "detail": reason.detail,
        "since": number(reason.since),
        "remedy": reason.remedy,
        "link": reason.link,
        "token": token_fingerprint(a),
    }))
}

/// Put an account back in error over a token rejected in a previous run, if it still holds that token.
fn restore_rejection(a: &mut Account, saved: &Value) {
    let Some(code) = saved["code"].as_str().filter(|code| PERSISTED_ERROR_CODES.contains(code)) else { return };
    if saved["token"].as_str() != Some(token_fingerprint(a).as_str()) {
        return;
    }
    a.status = AccountStatus::Error;
    a.error_reason = Some(ErrorReason {
        code: code.into(),
        detail: saved["detail"].as_str().map(|d| safe_line(d, 300)).unwrap_or_default(),
        since: finite(&saved["since"]).unwrap_or_else(now_ms),
        remedy: login_command_for(a).into(),
        link: None,
    });
    // As after the rejection itself: the dead token is not sent again.
    if code == "refresh_rejected" && a.refresh_token.as_ref().is_some_and(|t| !t.is_empty()) {
        a.dead_refresh_token.clone_from(&a.refresh_token);
    }
}

impl AccountManager {
    /// The state of every account, each row with the identity it is found by after a restart.
    pub fn export_quota_state(&self) -> Value {
        self.list().iter().map(|account| self.export_account(&account.borrow())).collect()
    }

    fn export_account(&self, a: &Account) -> Value {
        // Provider and account id identify a Codex account: a row without them would read as an Anthropic one.
        let mut row = json!({
            "id": a.id,
            "accountUuid": a.account_uuid,
            "accountId": a.account_id,
            "userId": a.user_id,
            "provider": a.provider.as_str(),
            "orgUuid": a.org_uuid,
            "orgName": a.org_name,
            "name": a.name,
            "profile": profile_json(a),
            "quota": quota_json(&a.quota),
            "adaptive": {
                "burnRate": self.burn_rate_learner.borrow().export(a.index),
                "concCap": num(self.concurrency_learner.borrow().export(a.index)),
            },
            "outsideSpend": self.outside_spend.borrow().export(a.index),
        });
        // Only where there is something, so that a pool without credit writes the file it always wrote.
        let credit = export_credit_state(&a.credit_config, &a.credit_state);
        if truthy(&credit) {
            row["credit"] = credit;
        }
        if let Some(rejected) = rejection_json(a) {
            row["rejected"] = rejected;
        }
        row
    }

    /// Restore what a previous run learned. Windows that have passed meanwhile are cleared at their first use.
    pub fn restore_quota_state(&self, saved: &Value) {
        let Some(saved) = saved.as_array() else { return };
        for account in self.list() {
            if let Some(row) = matching_row(saved, &account).filter(|row| truthy(&row["quota"])) {
                self.restore_account(&account, row);
            }
        }
    }

    fn restore_account(&self, account: &AccountRef, row: &Value) {
        let now = now_ms();
        let index = account.index();
        self.burn_rate_learner.borrow_mut().restore(index, &row["adaptive"]["burnRate"], now);
        self.outside_spend.borrow_mut().restore(index, &row["outsideSpend"], now);
        self.concurrency_learner.borrow_mut().restore(index, &row["adaptive"]["concCap"]);
        account.update(|a| {
            restore_quota(&mut a.quota, &row["quota"]);
            restore_profile(a, &row["profile"]);
            restore_credit_state(&a.credit_config, &mut a.credit_state, &row["credit"]);
            restore_rejection(a, &row["rejected"]);
            // Its week is known, so there is nothing to probe for.
            if a.quota.unified_7d_reset.is_some() {
                a.probing = false;
            }
        });
    }
}

/// The row saved for an account: by entry id, else, among rows saved without one, by identity. A row with an id belongs
/// to its own entry only, since a new account can take the name of a removed one; and an id whose entry now names
/// another upstream account does not count.
fn matching_row<'a>(saved: &'a [Value], account: &AccountRef) -> Option<&'a Value> {
    let a = account.borrow();
    let id_of = |row: &'a Value| row["id"].as_str().filter(|id| !id.is_empty());
    saved
        .iter()
        .find(|row| id_of(row).is_some_and(|id| a.id.as_deref() == Some(id)) && !distinct_accounts(*row, &*a))
        .or_else(|| saved.iter().find(|row| id_of(row).is_none() && same_identity(*row, &*a)))
}
