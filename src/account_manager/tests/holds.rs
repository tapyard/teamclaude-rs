//! Holds over refusals: policy, models, families, keys, billing, proxies.

use super::*;
use crate::account_routing::parse_routing_url;
use crate::api_credit::{account_credit, cycle_bounds};
use crate::clock::freeze;
use crate::console;
use crate::js::{self, date};

const MIN: f64 = 60_000.0;
const WHY: &str = "upstream rejected its API key (401)";

fn start() -> f64 {
    date::parse("2026-07-03T12:00:00Z")
}

fn one(entry: Value) -> (Rc<AccountManager>, AccountRef) {
    let m = manager(json!([entry]));
    let account = m.account(0).unwrap();
    (m, account)
}

// ── A rejected API key ───────────────────────────────────────

// js: apikey-401-cooldown.test.js:65
// js: apikey-401-cooldown.test.js:103
// js: apikey-401-cooldown.test.js:122
// js: apikey-401-cooldown.test.js:195
#[test]
fn a_rejected_key_is_held_longer_each_time_until_a_success() {
    let clock = freeze(start());
    let (m, a) = one(api_key("revoked", json!({})));
    let [first, second, third, last] = CREDENTIAL_REJECTED_COOLDOWNS_SECONDS.map(|s| s * 1000.0);
    assert!(first < second && second < third && third < last);
    let held_for = |ms: f64| {
        m.mark_credential_rejected(0, WHY);
        assert_eq!(
            (a.borrow().credential_rejected_until, a.borrow().status),
            (Some(now_ms() + ms), AccountStatus::Active)
        );
        assert_eq!(m.unavailable_reason(&a, None, None), Some("credential"));
    };
    for hold in [first, second, third, last, last, last] {
        held_for(hold);
        clock.advance(hold - 1.0);
        assert_eq!(m.unavailable_reason(&a, None, None), Some("credential"));
        clock.advance(1.0);
        assert_eq!(m.unavailable_reason(&a, None, None), None);
    }
    assert_eq!(a.borrow().credential_rejections, 6);
    m.clear_credential_rejected(0);
    held_for(first);
    // Time alone proves nothing about the key.
    clock.advance(DAY);
    assert_eq!(m.unavailable_reason(&a, None, None), None);
    held_for(second);
    m.set_disabled(0, true);
    m.set_disabled(0, false);
    assert_eq!((m.unavailable_reason(&a, None, None), a.borrow().credential_rejections), (None, 0));
}

// js: apikey-401-cooldown.test.js:87
#[test]
fn answers_already_on_their_way_do_not_lengthen_the_hold() {
    let clock = freeze(start());
    let printed = console::capture();
    let (m, a) = one(api_key("gateway", json!({})));
    m.mark_credential_rejected(0, WHY);
    clock.advance(200.0);
    m.mark_credential_rejected(0, WHY);
    m.mark_credential_rejected(0, WHY);
    assert_eq!((a.borrow().credential_rejections, a.borrow().credential_rejected_until), (1, Some(start() + 60_000.0)));
    assert_eq!(
        printed.lines(),
        [format!(
            "[TeamClaude] Account \"gateway\" held out of rotation for 60s: {WHY} — it will be retried after that; if it keeps failing, check the key in the config"
        )]
    );
}

// js: apikey-401-cooldown.test.js:157
#[test]
fn a_login_is_taken_out_for_good() {
    let clock = freeze(start());
    let printed = console::capture();
    let (m, a) = one(json!({"name": "o", "type": "oauth", "accessToken": "t", "expiresAt": start() + HOUR}));
    m.mark_credential_rejected(0, "upstream rejected its token (401) and it has no refresh token");
    assert_eq!((a.borrow().status, a.borrow().credential_rejected_until), (AccountStatus::Error, None));
    assert_eq!(a.borrow().credential_rejections, 0);
    assert!(printed.text().contains("taken out of rotation") && printed.text().contains("teamclaude login"));
    clock.advance(DAY);
    assert_eq!(m.unavailable_reason(&a, None, None), Some("error"));
}

// ── Billing ──────────────────────────────────────────────────

fn credit_key(cycle_start: &str, amount: f64) -> Value {
    json!({"name": "credit-key", "type": "apikey", "apiKey": "sk-ant-api03-credit",
        "credit": {"amount": amount, "cycleStart": cycle_start}})
}

fn noon() -> f64 {
    date::parse("2026-11-20T12:00:00Z")
}

// js: billing-hold.test.js:49
// js: billing-hold.test.js:63
// js: billing-hold.test.js:111
#[test]
fn a_spent_credit_is_held_to_its_renewal() {
    let printed = console::capture();
    let (m, a) = one(credit_key("2026-11-02", 200.0));
    let until = m.mark_billing_rejected(0, noon()).unwrap();
    assert_eq!(until, date::parse("2026-12-02T00:00:00Z"));
    assert_eq!(a.borrow().billing_hold, Some(BillingHold::Credit));
    assert!(m.is_billing_rejected(0, until - 1.0));
    assert_eq!(printed.lines().len(), 1);
    assert!(printed.text().contains("credit is spent until the cycle renews. Held until 2026-12-02T00:00:00.000Z"));
    assert!(!m.is_billing_rejected(0, until));
    assert_eq!((a.borrow().billing_rejected_until, a.borrow().billing_hold), (None, None));

    // At the start of a cycle the renewal may not have landed yet.
    for when in ["2026-11-02T00:00:00Z", "2026-11-03T23:59:59Z"] {
        m.clear_billing_rejected(0);
        let now = date::parse(when);
        assert_eq!(m.mark_billing_rejected(0, now), Some(now + 5.0 * MIN));
        assert_eq!(a.borrow().billing_hold, Some(BillingHold::Cooldown));
    }
    m.clear_billing_rejected(0);
    let now = date::parse("2026-11-04T00:00:00Z");
    assert_eq!(m.mark_billing_rejected(0, now), Some(cycle_bounds(2, now).1));
    m.set_disabled(0, false);
    assert!(!m.is_billing_rejected(0, now) && a.borrow().billing_hold.is_none());
}

// js: billing-hold.test.js:77
// js: billing-hold.test.js:99
// js: billing-hold.test.js:148
#[test]
fn a_plain_key_backs_off() {
    let printed = console::capture();
    let (m, a) = one(api_key("plain-key", json!({})));
    let mut now = noon();
    for hold in [5.0 * MIN, 15.0 * MIN, HOUR, 3.0 * HOUR, 3.0 * HOUR] {
        let until = m.mark_billing_rejected(0, now).unwrap();
        assert_eq!(until - now, hold);
        assert!(!m.is_billing_rejected(0, until) && a.borrow().billing_hold.is_none());
        now = until + MIN;
    }
    let lines = printed.lines();
    assert_eq!(lines.len(), 5);
    for (line, after) in [(0, "5 minutes."), (2, "1 hour."), (3, "3 hours.")] {
        assert!(lines[line].ends_with(&format!("Retrying after {after}")), "{}", lines[line]);
    }
    m.clear_billing_rejected(0);
    assert_eq!(m.mark_billing_rejected(0, now), Some(now + 5.0 * MIN));
    // Requests sent before the hold, refused after it.
    m.mark_billing_rejected(0, now + 1000.0);
    m.mark_billing_rejected(0, now + 2000.0);
    assert_eq!((a.borrow().billing_rejections, a.borrow().billing_rejected_until), (1, Some(now + 2000.0 + 5.0 * MIN)));
    assert_eq!(printed.lines().len(), 6);
    m.set_credit_config(0, Value::Null);
    assert!(m.is_billing_rejected(0, now));
}

// js: billing-hold.test.js:120
// js: billing-hold.test.js:156
#[test]
fn a_reload_lifts_a_credit_hold_only_with_another_setting() {
    let (m, _) = one(credit_key("2026-11-02", 200.0));
    let reload = |entry: Value| m.set_credit_config(0, account_credit(&entry));
    let held = || m.is_billing_rejected(0, noon());
    m.mark_billing_rejected(0, noon());
    let saved = js::stringify(&m.export_quota_state());
    assert!(!saved.contains("billingRejected") && !saved.contains("billingHold"));
    reload(credit_key("2026-11-02", 200.0));
    assert!(held());
    reload(credit_key("2026-10-02", 200.0));
    assert!(held(), "the same renewal day");
    reload(credit_key("2026-11-05", 200.0));
    assert!(!held());
    m.mark_billing_rejected(0, noon());
    reload(credit_key("2026-11-05", 100.0));
    assert!(!held());
    m.mark_billing_rejected(0, noon());
    reload(api_key("credit-key", json!({})));
    assert!(!held());
}

// js: api-credit-cost-report.test.js:233
// js: api-credit-local.test.js:210
#[test]
fn a_new_admin_key_and_a_new_cycle_start_from_nothing() {
    let clock = freeze(noon());
    let entry = json!({"name": "k", "type": "apikey", "apiKey": "x",
        "credit": {"amount": 200, "cycleStart": "2026-11-02", "adminKey": "sk-ant-admin01-old"}});
    let (m, a) = one(entry);
    let (start, _) = cycle_bounds(2, now_ms());
    a.update(|a| {
        a.credit_state["admin"] = json!({"cycleStart": start, "error": null, "failures": 0, "nextAt": now_ms() + HOUR,
            "reading": {"spentMinor": 100, "at": now_ms(), "cycleStart": start}});
    });
    assert_eq!(m.credit_status(&a, now_ms()).unwrap()["spentMinor"].as_f64(), Some(100.0));
    let mut other = a.borrow().credit_config.clone();
    other["adminKey"] = json!("sk-ant-admin01-new");
    m.set_credit_config(0, other);
    assert_eq!(m.credit_status(&a, now_ms()).unwrap()["spentMinor"], Value::Null);
    assert_eq!(a.borrow().credit_state["admin"], Value::Null, "due at once");

    let (m, a) = one(credit_key("2026-11-02", 200.0));
    m.credit_status(&a, now_ms());
    let mut saved = m.export_quota_state();
    let local = &mut saved[0]["credit"]["local"];
    local["spentMinor"] = json!(5000);
    for key in ["cycleStart", "cycleEnd"] {
        local[key] = json!(local[key].as_f64().unwrap() - 31.0 * DAY);
    }
    let (restarted, a) = one(credit_key("2026-11-02", 200.0));
    restarted.restore_quota_state(&saved);
    assert_eq!(restarted.credit_status(&a, now_ms()).unwrap()["spentMinor"].as_f64(), Some(0.0));
    drop(clock);
}

// ── An organization's policy ─────────────────────────────────

fn deny(m: &AccountManager, epoch: Option<u64>, seconds: Option<f64>) -> Option<f64> {
    m.mark_entitlement_denied(0, EntitlementRefusal { epoch, seconds, detail: None })
}

// js: entitlement-quarantine.test.js:33
// js: entitlement-quarantine.test.js:42
// js: entitlement-reason.test.js:20
#[test]
fn a_denial_is_a_reason_and_is_never_shortened() {
    let (m, a) = one(oauth("a", json!({})));
    assert_eq!(m.unavailable_reason(&a, None, None), None);
    let first = deny(&m, None, Some(60.0));
    assert_eq!(deny(&m, None, Some(1.0)), first);
    assert_eq!(deny(&m, None, Some(0.0)), None);
    assert_eq!(a.borrow().entitlement_denied_until, first);
    assert_eq!(m.unavailable_reason(&a, None, None), Some("entitlement"));
    assert!(!js::stringify(&m.export_quota_state()).contains("entitlement"));
}

// js: entitlement-quarantine.test.js:56
// js: entitlement-quarantine.test.js:70
// js: entitlement-quarantine.test.js:87
#[test]
fn denials_in_a_row_wait_longer_and_each_counts_once() {
    let clock = freeze(start());
    let (m, a) = one(oauth("a", json!({})));
    let count = |a: &AccountRef| a.borrow().entitlement_denial.as_ref().map(|d| d.count);
    for (n, wait) in [(1, 5.0), (2, 15.0), (3, 60.0), (4, 60.0)] {
        assert_eq!(deny(&m, None, None), Some(now_ms() + wait * MIN));
        assert_eq!(count(&a), Some(n));
        clock.advance(wait * MIN);
        assert!(!m.is_entitlement_denied(0));
    }

    let (m, a) = one(oauth("a", json!({})));
    let epoch = a.borrow().entitlement_epoch;
    let until = deny(&m, None, None);
    assert_eq!((deny(&m, Some(epoch), None), count(&a)), (until, Some(1)), "the same news");
    clock.advance(5.0 * MIN);
    deny(&m, Some(epoch), None);
    assert!(count(&a) == Some(1) && !m.is_entitlement_denied(0));

    let (m, a) = one(oauth("a", json!({})));
    deny(&m, None, None);
    let epoch = a.borrow().entitlement_epoch;
    assert_eq!((deny(&m, Some(epoch), None), count(&a)), (Some(now_ms() + 15.0 * MIN), Some(2)));
}

#[test]
fn only_a_later_completion_on_the_account_itself_ends_a_denial() {
    let (m, a) = one(oauth("a", json!({})));
    let before = a.borrow().entitlement_epoch;
    deny(&m, None, None);
    let denied = || a.borrow().entitlement_denial.is_some();
    m.clear_entitlement_denied(&a, before);
    let epoch = a.borrow().entitlement_epoch;
    let stranger = AccountRef::new(make_account(&oauth("a", json!({})), 0, None));
    m.clear_entitlement_denied(&stranger, epoch);
    assert!(denied());
    m.clear_entitlement_denied(&a, epoch);
    assert!(!denied() && a.borrow().entitlement_denied_until.is_none());
}

// ── Models and families ──────────────────────────────────────

const MODEL: Option<&str> = Some("gpt-6.1-terra");
const OTHER: Option<&str> = Some("gpt-6-luna");

fn codex() -> (Rc<AccountManager>, AccountRef) {
    one(oauth("a", json!({"provider": "codex", "accountId": "acct-a"})))
}

// js: codex-model-unsupported.test.js:204
// js: codex-model-unsupported.test.js:241
#[test]
fn a_model_the_plan_refuses_sits_out_alone() {
    let clock = freeze(start());
    let (m, a) = codex();
    for (n, wait) in [(1, 5.0), (2, 15.0), (3, 60.0), (4, 60.0)] {
        assert_eq!(m.mark_model_denied(0, MODEL, Some("not supported"), None), Some(now_ms() + wait * MIN));
        assert_eq!(m.model_denial(&a, MODEL).unwrap().count, n);
        assert_eq!(m.unavailable_reason(&a, MODEL, None), Some("model-unsupported"));
        assert_eq!(m.unavailable_reason(&a, OTHER, None), None);
        let bars = |model| m.cap_bars(&a, model, None, CapQuery::default());
        assert_eq!((bars(MODEL).as_deref(), bars(OTHER)), (Some("model-unsupported"), None));
        clock.advance(wait * MIN);
        assert_eq!(m.unavailable_reason(&a, MODEL, None), None);
    }
    let denial = m.model_denial(&a, MODEL).unwrap();
    assert_eq!((denial.since, denial.until, denial.detail.as_deref()), (start(), None, Some("not supported")));
    assert_eq!(m.mark_model_denied(0, Some("no such\nmodel"), None, None), None);
}

// js: codex-model-unsupported.test.js:219
#[test]
fn a_denial_of_a_model_counts_once_and_is_cleared_by_a_later_completion() {
    let (m, a) = codex();
    let sent = a.borrow().model_denial_epoch;
    let until = m.mark_model_denied(0, MODEL, None, None);
    assert_eq!(m.mark_model_denied(0, MODEL, None, Some(sent)), until);
    m.mark_model_denied(0, OTHER, None, Some(sent));
    let count = |model| m.model_denial(&a, model).map(|d| d.count);
    assert_eq!((count(MODEL), count(OTHER)), (Some(1), Some(1)));
    m.clear_model_denied(&a, MODEL, sent);
    assert_eq!(count(MODEL), Some(1));
    let epoch = a.borrow().model_denial_epoch;
    m.clear_model_denied(&a, MODEL, epoch);
    assert_eq!((count(MODEL), count(OTHER)), (None, Some(1)));
}

#[test]
fn the_table_of_denied_models_keeps_the_latest() {
    let (m, a) = codex();
    for i in 0..40 {
        m.mark_model_denied(0, Some(&format!("model-{i}")), None, None);
    }
    m.mark_model_denied(0, Some("model-8"), None, None);
    m.mark_model_denied(0, Some("model-new"), None, None);
    let a = a.borrow();
    assert_eq!((a.model_denials.len(), a.model_denials.contains_key("model-9")), (32, false));
    assert!(a.model_denials.contains_key("model-8"));
}

// js: codex-model-unsupported.test.js:249
#[test]
fn another_plan_takes_the_refused_models_back() {
    let (m, a) = codex();
    let plan = |plan: &str| crate::codex_usage::CodexUsage { plan_type: Some(plan.into()), ..Default::default() };
    let header = |plan: &str| Headers::from([("x-codex-plan-type", plan)]);
    let denied = || a.borrow().model_denials.len();
    m.apply_codex_usage_data(0, &plan("free"));
    m.mark_model_denied(0, MODEL, None, None);
    m.mark_model_denied(0, OTHER, None, None);
    m.update_quota(0, &header("free"), OTHER, Some(200));
    assert_eq!(denied(), 2);
    m.update_quota(0, &header("pro"), OTHER, Some(200));
    assert_eq!((denied(), m.unavailable_reason(&a, MODEL, None)), (0, None));
    m.mark_model_denied(0, MODEL, None, None);
    m.apply_codex_usage_data(0, &plan("free"));
    assert_eq!(denied(), 0);
}

// js: credits-required-failover.test.js:443
#[test]
fn a_family_refusal_survives_a_restart_and_an_unknown_model_stands_for_itself() {
    let rows = json!([oauth("a", json!({"accountUuid": "u-a"}))]);
    let m = manager(rows.clone());
    m.mark_family_refused(0, Some("claude-new-family-1"), "not-in-plan", None);
    m.mark_family_refused(0, FABLE, "allowance-spent", Some("spent"));
    let after = manager(rows);
    after.restore_quota_state(&js::parse(&js::stringify(&m.export_quota_state())).unwrap());
    let a = after.account(0).unwrap();
    let reason = |model| after.unavailable_reason(&a, model, None);
    assert_eq!(reason(Some("claude-new-family-1")), Some("credits-required"));
    assert_eq!(
        (reason(Some("claude-new-family-2")), reason(FABLE), reason(OPUS)),
        (None, Some("credits-required"), None)
    );
    let (saved, restored) =
        (m.family_refusal(&m.account(0).unwrap(), FABLE).unwrap(), after.family_refusal(&a, FABLE).unwrap());
    assert_eq!(FamilyRefusal { epoch: 0, ..saved }, restored);
}

#[test]
fn a_family_refusal_holds_the_family_until_it_ends_or_is_served() {
    let clock = freeze(start());
    let printed = console::capture();
    let (m, a) = one(oauth("a", json!({})));
    assert_eq!(m.mark_family_refused(0, FABLE, "allowance-spent", None), Some(start() + HOUR));
    let bars = |query| m.cap_bars(&a, OPUS, FABLE, query);
    assert_eq!(bars(CapQuery::default()).as_deref(), Some("credits-required"));
    assert_eq!(bars(CapQuery { pinned: true, ..Default::default() }), None);
    assert_eq!(bars(CapQuery { recheck_family: true, ..Default::default() }), None);
    let armed = m.family_refusal(&a, FABLE).unwrap().armed_at;
    m.defer_family_recheck(&a, &[FABLE, None]);
    let entry = m.family_refusal(&a, FABLE).unwrap();
    assert!(entry.armed_at > armed && entry.until == Some(start() + HOUR));
    // A longer hold replaces a shorter one, and counts on.
    assert_eq!(m.mark_family_refused(0, Some("claude-fable-5-1"), "not-in-plan", None), Some(start() + DAY));
    assert_eq!(m.mark_family_refused(0, FABLE, "allowance-spent", None), Some(start() + DAY));
    assert_eq!(m.family_refusal(&a, FABLE).unwrap().count, 3);
    clock.advance(DAY);
    assert_eq!(m.unavailable_reason(&a, FABLE, None), None);
    assert!(m.family_refusal(&a, FABLE).is_some(), "it still says why the next request asks again");
    m.clear_family_refused(&a, FABLE, 2);
    assert!(m.family_refusal(&a, FABLE).is_some());
    m.clear_family_refused(&a, FABLE, 3);
    assert_eq!(m.family_refusal(&a, FABLE), None);
    assert_eq!(
        printed.lines(),
        [
            "[TeamClaude] Account \"a\" hold for Fable (usage credits required) expired; the next request re-checks it",
            "[TeamClaude] Account \"a\" served Fable; it is back in rotation for it",
        ]
    );
}

#[test]
fn saved_family_refusals_are_checked() {
    let _clock = freeze(start());
    let good =
        json!({"family": "fable", "reason": "allowance-spent", "since": 1, "count": 2, "until": 9e15, "detail": "d"});
    let mut rows = vec![good.clone()];
    for (key, bad) in [
        ("family", json!("nova")),
        ("reason", json!("bored")),
        ("since", json!("1")),
        ("count", json!(0)),
        ("count", json!(1.5)),
        ("until", json!("soon")),
    ] {
        let mut row = good.clone();
        row["family"] = json!("opus");
        row[key] = bad;
        rows.push(row);
    }
    rows.push(json!({"family": "other", "reason": "not-in-plan", "since": 1, "count": 1, "model": "claude-opus-5"}));
    rows.push(json!(null));
    let restored = super::super::holds::restore_family_refusals(&json!(rows));
    assert_eq!(restored.keys().collect::<Vec<_>>(), ["fable"]);
    let r = &restored["fable"];
    assert_eq!((r.until, r.armed_at, r.count, r.detail.as_deref()), (Some(start() + HOUR), 1.0, 2, Some("d")));
}

// ── The account's own proxy ──────────────────────────────────

#[test]
fn a_proxy_that_failed_is_held_briefly_and_another_one_is_not() {
    let _clock = freeze(start());
    let m =
        manager(json!([api_key("routed", json!({"routing": "socks5://127.0.0.1:1"})), api_key("direct", json!({}))]));
    assert_eq!(m.mark_routing_failed(1, None), None);
    let until = m.mark_routing_failed(0, None);
    assert_eq!((until, m.mark_routing_failed(0, Some(5.0))), (Some(start() + 30_000.0), until));
    assert!(m.is_routing_down(0, now_ms()) && !m.is_routing_down(0, start() + 30_001.0));
    assert_eq!(m.account(0).unwrap().borrow().routing_failed_until, None);
    m.mark_routing_failed(0, None);
    m.set_routing(0, parse_routing_url("socks5://127.0.0.1:1").unwrap());
    assert!(m.is_routing_down(0, now_ms()), "the same proxy written again");
    m.set_routing(0, parse_routing_url("socks5://127.0.0.1:2").unwrap());
    assert!(!m.is_routing_down(0, now_ms()));
    m.mark_routing_failed(0, None);
    m.clear_routing_failed(0);
    assert!(!m.is_routing_down(0, now_ms()));
}

// ── A 429's hold ─────────────────────────────────────────────

// js: hold-log-lines.test.js:25
// js: hold-log-lines.test.js:40
#[test]
fn the_end_of_a_hold_names_what_still_bars_the_account() {
    let clock = freeze(start());
    let printed = console::capture();
    let (m, a) = one(oauth("a", json!({})));
    let reset = start() + 3.0 * HOUR;
    set_quota(&a, json!({"unified5h": 1.0, "unified5hReset": reset}));
    m.mark_rate_limited(0, 60.0);
    assert_eq!(m.unavailable_reason(&a, None, None), Some("throttled"));
    clock.advance(60_000.0);
    assert_eq!(m.unavailable_reason(&a, None, None), Some("quota"));
    set_quota(&a, json!({"unified5h": 0.1}));
    m.mark_rate_limited(0, 60.0);
    clock.advance(60_000.0);
    assert_eq!(m.unavailable_reason(&a, None, None), None);
    assert_eq!(
        [&printed.lines()[1], &printed.lines()[3]],
        [
            &format!(
                "[TeamClaude] Account \"a\" rate limit expired, marking active (still barred by its unified5h quota until {})",
                date::iso_string(reset)
            ),
            &"[TeamClaude] Account \"a\" rate limit expired, marking active".to_string(),
        ]
    );
}

// js: throttle-revalidation.test.js:66
#[test]
fn only_a_hold_is_cleared_by_an_answer() {
    let (m, a) = one(oauth("a", json!({})));
    m.clear_rate_limited(0);
    a.update(|a| a.status = AccountStatus::Error);
    m.clear_rate_limited(0);
    m.mark_rate_limited(0, 30.0);
    assert_eq!(a.borrow().status, AccountStatus::Error);
    m.set_disabled(0, false);
    m.mark_rate_limited(0, 30.0);
    m.clear_rate_limited(0);
    assert_eq!(
        (a.borrow().status, a.borrow().rate_limited_until, a.borrow().throttled_at),
        (AccountStatus::Active, None, None)
    );
}
