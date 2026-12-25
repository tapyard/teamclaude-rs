//! Selection: the cases of the sample that a replay (`decisions/sample.rs`) cannot carry, since they replace a part of the
//! manager, wait for a refresh or hold a value that JSON has no word for.

use std::cell::Cell;
use std::collections::HashSet;

use super::*;
use crate::clock::freeze;
use crate::console;
use crate::js::date;
use crate::model::{is_fable_model, parse_request_model};
use crate::oauth::{RefreshOptions, oauth_error_summary, refresh_access_token};
use crate::provider::is_subscription_account;
use crate::refresh_token_expiry::account_refresh_token_expiry;
use crate::status_renderer::{Paint, RenderOptions, render_status, unavailable_line};
use crate::support::{FakeUpstream, Reply};
use select::Ask;

fn names(accounts: &[AccountRef]) -> Vec<String> {
    accounts.iter().map(AccountRef::name).collect()
}

fn start() -> f64 {
    date::parse("2026-07-03T12:00:00Z")
}

/// Accounts in adaptive mode, probed already.
fn adaptive(names: &[&str], options: Value) -> Rc<AccountManager> {
    let entries = names.iter().map(|name| oauth(name, json!({}))).collect();
    let options =
        ManagerOptions { distribute_sessions: json!("adaptive"), adaptive: options, ..ManagerOptions::default() };
    let m = manager_with(entries, json!(0.98), options);
    m.list().iter().for_each(|a| a.update(|a| a.probing = false));
    m
}

fn weekly(m: &AccountManager, index: i64, used: f64) {
    let account = m.account(index).unwrap();
    set_quota(&account, json!({"unified7dReset": now_ms() + 72.0 * HOUR}));
    account.update(|a| a.quota.unified_7d = Some(used));
}

// ── Settings ─────────────────────────────────────────────────

// js: adaptive-distribution.test.js:41
// js: adaptive-distribution.test.js:751
#[test]
fn the_distribution_setting_names_a_mode() {
    use DistributionMode::{Adaptive, Even, Off};
    for (setting, mode) in [
        (json!(null), Off),
        (json!(false), Off),
        (json!(true), Even),
        (json!("adaptive"), Adaptive),
        (json!("off"), Off),
        (json!("false"), Off),
        (json!("no"), Off),
        (json!("0"), Off),
        (json!(" OFF "), Off),
    ] {
        assert_eq!(distribution_mode(&setting), mode, "{setting}");
    }
}

// js: adaptive-distribution.test.js:51
#[test]
fn a_typo_in_the_distribution_setting_distributes_evenly_and_is_said_once() {
    let printed = console::capture();
    for value in ["adaptve", "adaptve", " ADAPTVE ", "on", "true", "yes", "1", "even", "ON"] {
        assert_eq!(distribution_mode(&json!(value)), DistributionMode::Even, "{value}");
    }
    assert_eq!(distribution_mode(&json!(true)), DistributionMode::Even);
    assert_eq!(printed.lines().len(), 1, "{:?}", printed.lines());
    assert!(printed.lines()[0].contains("distributeSessions: unrecognised value \"adaptve\""));
    assert!(printed.lines()[0].contains("distributing evenly"));
}

// js: advisor-eligibility.test.js:52
#[test]
fn the_advisor_setting_is_strict_unless_it_says_prefer() {
    use AdvisorEligibility::{Prefer, Strict};
    let printed = console::capture();
    for (setting, mode) in [
        (json!(null), Strict),
        (json!("strict"), Strict),
        (json!("prefer"), Prefer),
        (json!(" Prefer "), Prefer),
        (json!("preferred-zz"), Strict),
        (json!("preferred-zz"), Strict),
        (json!(true), Strict),
    ] {
        assert_eq!(advisor_eligibility_mode(&setting), mode, "{setting}");
    }
    let lines = printed.lines();
    assert_eq!(lines.iter().filter(|l| l.contains("preferred-zz")).count(), 1);
    assert!(lines[0].contains("advisorEligibility: unrecognised value \"preferred-zz\", using \"strict\""));
}

// js: account-ends-at.test.js:103
#[test]
fn an_end_time_is_read_once_and_a_bad_one_is_said_in_one_line() {
    let at = date::parse("2030-03-10T12:00:00Z");
    for (entry, expected) in [
        (json!({"name": "a"}), None),
        (json!({"name": "a", "endsAt": null}), None),
        (json!({"name": "a", "endsAt": at}), Some(at)),
        (json!({"name": "a", "endsAt": "2030-03-10T12:00:00Z"}), Some(at)),
    ] {
        assert_eq!(account_ends_at(&entry), expected);
    }
    // NaN and Infinity cannot come out of a config file; a number past any date can.
    for bad in [json!("next \u{1b}[2Jweek"), json!(1e300), json!({}), json!(false)] {
        let printed = console::capture();
        let m = manager(json!([oauth("odd", json!({"endsAt": bad}))]));
        let account = m.account(0).unwrap();
        assert_eq!(account.borrow().ends_at, None);
        let lines: Vec<_> = printed.lines().into_iter().filter(|l| l.contains("endsAt")).collect();
        assert_eq!(lines.len(), 1, "{bad}");
        assert!(lines[0].contains("Account \"odd\": ignoring endsAt ") && !lines[0].contains('\u{1b}'));
        assert_eq!(m.deadline(&account, Some(at + HOUR), at), Some(at + HOUR));
    }
    let printed = console::capture();
    manager(json!([oauth("quiet", json!({}))]));
    assert!(!printed.text().contains("endsAt"));
}

// js: provider-cursor.test.js:53
// js: quota-probe.test.js:224
#[test]
fn what_an_account_and_a_model_are() {
    assert!(is_subscription_account(&json!({"type": "oauth"})));
    assert!(!is_subscription_account(&json!({"type": "apikey"})) && !is_subscription_account(&json!(null)));
    assert!(is_fable_model(Some("claude-fable-5")));
    assert!(!is_fable_model(Some("claude-opus-4-8")) && !is_fable_model(None));
    let model = |body: &str| parse_request_model(body.as_bytes());
    assert_eq!(model(r#"{"model":"claude-fable-5","max_tokens":1}"#).as_deref(), Some("claude-fable-5"));
    assert_eq!(model(r#"{ "model" : "claude-opus-4-8" }"#).as_deref(), Some("claude-opus-4-8"));
    assert_eq!((model(r#"{"max_tokens":1}"#), model("")), (None, None));
}

// ── A token that has expired ─────────────────────────────────

/// One account whose token expires `in_ms`, how often it was renewed, and what the renewal gives.
fn renewing(entry: Value, answers: Vec<crate::error::Result<Tokens>>) -> (Rc<AccountManager>, Rc<Cell<usize>>) {
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    let refresh: RefreshFn = Rc::new(move |_, _| {
        let answer = answers[count.replace(count.get() + 1)].clone();
        Box::pin(std::future::ready(answer))
    });
    let options = ManagerOptions { refresh_fn: Some(refresh), ..Default::default() };
    (manager_with(json!([entry]), json!(0.98), options), calls)
}

fn tokens(name: &str, expires_at: f64) -> Tokens {
    Tokens {
        access_token: Some(name.into()),
        refresh_token: Some(format!("r-{name}")),
        expires_at: Some(expires_at),
        ..Tokens::default()
    }
}

fn expired() -> Value {
    oauth("a", json!({"accessToken": "STALE", "expiresAt": now_ms() - 1000.0}))
}

fn rejected(status: u16) -> crate::error::Error {
    let text = format!("Token refresh failed ({status}): {{\"error\":\"invalid_grant\"}}");
    crate::error::Error::new(text).with_status(status)
}

// js: account-error-recovery.test.js:39
// js: account-error-recovery.test.js:53
#[tokio::test(flavor = "local")]
async fn a_fresh_account_is_waited_for_only_when_its_token_has_expired() {
    let (m, calls) = renewing(expired(), vec![Ok(tokens("FRESH", now_ms() + HOUR))]);
    let account = m.get_active_account_fresh(&SelectionRequest::default()).await.unwrap();
    assert_eq!((account.borrow().credential.as_str(), calls.get()), ("FRESH", 1));

    let (m, calls) = renewing(oauth("a", json!({"accessToken": "GOOD"})), vec![]);
    let account = m.get_active_account_fresh(&SelectionRequest::default()).await.unwrap();
    assert_eq!((account.borrow().credential.as_str(), calls.get()), ("GOOD", 0));
}

// js: account-error-recovery.test.js:103
#[tokio::test(flavor = "local")]
async fn a_rejected_refresh_carries_the_status_of_the_answer() {
    let endpoint = FakeUpstream::start(|_| Reply::json(400, &json!({"error": "invalid_grant"}))).await;
    let options = RefreshOptions { endpoint: Some(format!("{}/token", endpoint.url())), ..Default::default() };
    assert_eq!(refresh_access_token("r", options).await.unwrap_err().status, Some(400));
}

// js: error-reason.test.js:51
#[tokio::test(flavor = "local")]
async fn the_reason_leaves_status_once_the_account_is_back() {
    let (m, _) = renewing(expired(), vec![Err(rejected(401))]);
    m.ensure_token_fresh(0, false).await;
    assert!(m.get_status(false)["accounts"][0]["errorReason"].is_object());
    m.update_account_tokens(0, &tokens("at2", now_ms() + HOUR));
    let row = m.get_status(false)["accounts"][0].clone();
    assert_eq!((&row["status"], &row["errorReason"]), (&json!("active"), &Value::Null));
}

// js: error-reason.test.js:66
#[tokio::test(flavor = "local")]
async fn status_prints_the_reason_and_the_command() {
    let (m, _) = renewing(expired(), vec![Err(rejected(400))]);
    m.ensure_token_fresh(0, false).await;
    let line = unavailable_line(&m.get_status(false)["accounts"][0], Paint::plain()).unwrap();
    assert!(
        line.contains("needs a re-login: upstream rejected its refresh token (400) — run: teamrouter login"),
        "{line}"
    );
    assert!(!line.contains("see logs"));
}

// js: error-reason.test.js:76
#[tokio::test(flavor = "local")]
async fn what_the_token_endpoint_said_is_kept_bounded() {
    let said = |text: &str| oauth_error_summary(text);
    let full = r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#;
    assert_eq!(said(full).as_deref(), Some("invalid_grant: Refresh token expired"));
    assert_eq!(said(r#"{"error":"invalid_grant"}"#).as_deref(), Some("invalid_grant"));
    assert_eq!((said("not json"), said(r#"{"error":"<script>"}"#)), (None, None));
    let long = json!({"error": "invalid_grant", "error_description": "x".repeat(500)}).to_string();
    assert!(said(&long).unwrap().len() < 130);

    let mut error = rejected(400);
    error.extra.insert("oauthError".into(), said(full).unwrap().into());
    let (m, _) = renewing(expired(), vec![Err(error)]);
    m.ensure_token_fresh(0, false).await;
    let row = m.get_status(false)["accounts"][0].clone();
    assert_eq!(
        row["errorReason"]["detail"],
        "upstream rejected its refresh token (400 invalid_grant: Refresh token expired)"
    );
    assert_eq!(row["lastRefreshAt"], Value::Null, "none has worked in this process");
    assert!(!unavailable_line(&row, Paint::plain()).unwrap().contains("last good refresh"));
}

// js: error-reason.test.js:107
#[tokio::test(flavor = "local")]
async fn status_names_the_last_refresh_that_worked() {
    let (m, _) = renewing(expired(), vec![Ok(tokens("at2", now_ms() - 1000.0)), Err(rejected(400))]);
    m.ensure_token_fresh(0, false).await;
    let at = m.get_status(false)["accounts"][0]["lastRefreshAt"].clone();
    assert!(at.is_number());
    m.ensure_token_fresh(0, false).await;
    let row = m.get_status(false)["accounts"][0].clone();
    assert_eq!((&row["status"], &row["lastRefreshAt"]), (&json!("error"), &at));
    let line = unavailable_line(&row, Paint::plain()).unwrap();
    let (before, after) = line.split_once("; last good refresh ").unwrap();
    assert!(before.ends_with("needs a re-login: upstream rejected its refresh token (400)"), "{line}");
    let (age, after) = after.split_once(" ago").unwrap();
    assert!(!age.contains(' ') && after.starts_with(" — run: teamrouter login"), "{line}");
}

// js: refresh-token-expiry.test.js:179
#[tokio::test(flavor = "local")]
async fn an_unknown_end_of_a_refresh_token_stays_unknown() {
    let entry = oauth("a@example.com", json!({"expiresAt": now_ms() - 1000.0}));
    let (m, _) = renewing(entry, vec![Ok(tokens("at-2", now_ms() + 8.0 * HOUR))]);
    let handed = Rc::new(RefCell::new(Vec::new()));
    let sink = handed.clone();
    m.on_token_refresh.set(Rc::new(move |_, tokens, _| sink.borrow_mut().push(tokens.clone())));
    let known = || m.account(0).unwrap().borrow().refresh_token_expires_at;
    assert_eq!(known(), None);
    m.ensure_token_fresh(0, false).await;
    assert_eq!(known(), None);
    assert_eq!(handed.borrow()[0].refresh_token_expires_at, None);
    assert_eq!(m.get_status(false)["accounts"][0].get("refreshTokenExpiresAt"), None);
}

// js: refresh-token-expiry.test.js:377
#[test]
fn an_account_in_error_has_no_second_line_about_its_login() {
    let now = date::parse("2026-10-04T12:00:00Z");
    let row = json!({"name": "a", "type": "oauth", "priority": 0, "status": "error", "quota": {}, "usage": {},
        "refreshTokenExpiresAt": now - DAY});
    assert_eq!(account_refresh_token_expiry(&row, now), None);
    let status = json!({"currentAccount": "a", "switchThreshold": 0.98, "accounts": [row]});
    let printed = render_status(&status, RenderOptions { color: false, now });
    assert!(!printed.lines().any(|line| line.contains("Login") && line.contains("refresh token")), "{printed}");
}

// ── A refusal seen by an old account object ──────────────────

// js: entitlement-quarantine.test.js:99
#[test]
fn a_denial_stays_in_status_until_a_later_request_is_served() {
    let clock = freeze(start());
    let m = manager(json!([oauth("a", json!({}))]));
    let account = m.account(0).unwrap();
    let before = account.borrow().entitlement_epoch;
    let detail = "OAuth authentication is currently not allowed for this organization.";
    let denied = |detail: Option<&str>, epoch| {
        let refusal = EntitlementRefusal { detail: detail.map(str::to_string), epoch, seconds: None };
        m.mark_entitlement_denied(0, refusal)
    };
    denied(Some(detail), None);
    clock.advance(5.0 * 60_000.0);
    assert_eq!(m.get_active_account(&SelectionRequest::default()), Some(account.clone()));
    let denial = || m.get_status(false)["accounts"][0]["entitlementDenial"].clone();
    let seen = denial();
    assert_eq!((&seen["detail"], seen["since"].as_f64(), &seen["count"]), (&json!(detail), Some(start()), &json!(1)));

    m.clear_entitlement_denied(&account, before);
    assert_eq!(denial()["count"], 1, "a request sent before the denial proves nothing");
    let epoch = account.borrow().entitlement_epoch;
    let stranger = AccountRef::new(make_account(&oauth("a", json!({})), 0, None));
    m.clear_entitlement_denied(&stranger, epoch);
    assert_eq!(denial()["count"], 1, "an account that is not in the pool clears nothing");
    m.clear_entitlement_denied(&account, epoch);
    assert_eq!(denial(), Value::Null);

    denied(None, Some(before));
    assert_eq!((denial(), m.is_entitlement_denied(0)), (Value::Null, false));
    assert_eq!(denied(None, None), Some(now_ms() + 5.0 * 60_000.0));
}

// ── Adaptive distribution ────────────────────────────────────

// js: adaptive-distribution.test.js:387
#[test]
fn the_reserve_is_that_of_the_window_supplying_the_utilization() {
    let clock = freeze(start());
    let entry = |name: &str| oauth(name, json!({"rateLimitTier": "default_claude_ai"}));
    let options = ManagerOptions { distribute_sessions: json!("adaptive"), ..ManagerOptions::default() };
    let m = manager_with(json!([entry("a"), entry("b")]), json!(0.98), options);
    // In place of the sample's stub: the shared week burns at a rate whose reserve is 0.03, Fable's at the ceiling.
    for (index, bucket, per_half_hour) in
        [(0, "unified7d", 0.03), (1, "unified7d", 0.03), (0, "unified7dFable", 0.19), (1, "unified7dFable", 0.19)]
    {
        let mut learner = m.burn_rate_learner.borrow_mut();
        let slot = json!({bucket: {"burnRate": per_half_hour / 1_800_000.0}});
        let known = learner.export(index);
        let both: serde_json::Map<String, Value> =
            known.as_object().unwrap().clone().into_iter().chain(slot.as_object().unwrap().clone()).collect();
        learner.restore(index, &Value::Object(both), now_ms());
    }
    let reset = now_ms() + 72.0 * HOUR;
    for (i, shared, fable) in [(0, 0.80, 0.10), (1, 0.30, 0.20)] {
        set_quota(
            &m.account(i).unwrap(),
            json!({"unified7d": shared, "unified7dReset": reset, "unified7dFable": fable, "unified7dFableReset": reset}),
        );
    }
    let rows = m.adaptive_stats(FABLE, None);
    let reserve = rows[0]["reserve"].as_f64().unwrap();
    assert_eq!((&rows[0]["name"], &rows[0]["window"]), (&json!("a"), &json!("unified7d")));
    assert!((reserve - 0.03).abs() < 1e-12, "{reserve}");
    assert_eq!(rows[0]["planWeight"].as_f64(), Some(1.0));
    drop(clock);
}

// js: adaptive-distribution.test.js:485
#[test]
fn the_rows_compete_within_the_band_of_selection() {
    let _clock = freeze(start());
    let m = adaptive(&["a", "b"], json!({}));
    // The sample puts a band of its own in place; here it is a real one, which `b`, sooner to reset, is alone in.
    m.set_expiry_routing(&json!({"enabled": true, "tolerance": 1}));
    weekly(&m, 0, 0.40);
    weekly(&m, 1, 0.60);
    set_quota(&m.account(1).unwrap(), json!({"unified7dReset": now_ms() + 2.0 * HOUR}));
    assert_eq!(names(&m.banded_candidates(Ask::default())), ["b"]);
    let rows = m.adaptive_stats(None, None);
    let of = |i: usize| (rows[i]["name"].clone(), rows[i]["competing"].clone(), rows[i]["next"].clone());
    assert_eq!(of(0), (json!("a"), json!(false), json!(false)));
    assert_eq!(of(1), (json!("b"), json!(true), json!(true)));
}

// js: adaptive-distribution.test.js:591
#[tokio::test(flavor = "local")]
async fn the_concurrency_learner_is_taught_sessions_and_requests() {
    let m = adaptive(&["a", "b"], json!({"initialConcCap": 3, "concGrowth": 1, "concBackoff": 1, "concBackoffTo": 1}));
    m.record_session(Some("s1"), 0, None);
    m.record_session(Some("s2"), 0, None);
    assert!(m.admit(0, || false).await);
    // Two sessions and the request itself: at the cap, so the success raises it by the whole step.
    assert_eq!(m.release(0, true), Some(3.0));
    assert_eq!(m.concurrency_learner.borrow().cap(0), 4.0);
    // The refusal is at the two sessions left, which the cap falls back to whole.
    m.pause_account(0, 5.0, None);
    assert_eq!(m.concurrency_learner.borrow().cap(0), 2.0);
}

// js: adaptive-pressure.test.js:372
#[test]
fn scores_that_are_all_zero_are_not_called_reserved() {
    let now = date::parse("2026-01-01T00:00:00Z");
    let _clock = freeze(now);
    let m = adaptive(&["A", "B"], json!({"scoring": "pressure"}));
    m.set_expiry_routing(&json!({"enabled": true}));
    // A reading that nothing can be priced from.
    weekly(&m, 0, f64::NAN);
    weekly(&m, 1, f64::NAN);
    let printed = render_status(&m.get_status(false), RenderOptions { color: false, now });
    assert!(printed.contains("weight n/a (all zero, ") && !printed.contains("all reserved"), "{printed}");
}

// ── Expiry pressure ──────────────────────────────────────────

fn with_expiry(names: &[&str], enabled: bool, distribute: bool) -> Rc<AccountManager> {
    let entries = names.iter().map(|name| oauth(name, json!({}))).collect();
    let options = ManagerOptions {
        expiry_routing: json!({"enabled": enabled}),
        distribute_sessions: json!(distribute),
        ..ManagerOptions::default()
    };
    manager_with(entries, json!(0.98), options)
}

// js: expiry-pressure.test.js:110
#[test]
fn the_gate_and_the_ranking_read_one_number() {
    let _clock = freeze(start());
    let opus = Some("claude-opus-5");
    let hours = |h: f64| now_ms() + h * HOUR;
    let scoped = json!({"opus": {"utilization": 0.90, "resetAt": hours(12.0)}});
    let fable = json!({"fable": {"utilization": 0.95, "resetAt": hours(5.0)}});
    let shared = |used: f64| json!({"unified7d": used, "unified7dReset": hours(40.0)});
    let with = |mut quota: Value, extra: Value| {
        quota.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        quota
    };
    for (label, model, reset, quota) in [
        ("scoped binds", opus, 12.0, with(shared(0.10), json!({"scopedWeekly": scoped}))),
        ("shared binds", opus, 40.0, with(shared(0.95), json!({"scopedWeekly": scoped}))),
        ("no scoped map", opus, 40.0, with(shared(0.40), json!({"scopedWeekly": {}}))),
        // The sample's malformed `7`: a typed window without a reading.
        ("malformed entry", opus, 40.0, with(shared(0.40), json!({"scopedWeekly": {"opus": 7}}))),
        ("family bucket absent", FABLE, 40.0, with(shared(0.10), json!({"scopedWeekly": fable}))),
        (
            "family bucket present",
            FABLE,
            30.0,
            with(
                shared(0.10),
                json!({"unified7dFable": 0.55, "unified7dFableReset": hours(30.0), "scopedWeekly": fable}),
            ),
        ),
    ] {
        let m = with_expiry(&["a"], true, false);
        let account = m.account(0).unwrap();
        set_quota(&account, quota);
        let window = m.governing_window(&account, model);
        assert_eq!(window.utilization, m.governing_weekly(&account.borrow(), model), "{label}");
        assert_eq!(window.reset_at, Some(hours(reset)), "{label}");
    }
    // A route's bucket: one that is reported, and one that nothing reports.
    for (bucket, used, reset) in [("unified7dFable", 0.70, 60.0), ("unified7dCustom", 0.10, 40.0)] {
        let m = with_expiry(&["a"], true, false);
        m.set_routes(&json!([{"name": "r", "match": ["claude-opus-*"], "bucket": bucket}]));
        let account = m.account(0).unwrap();
        let reported = json!({"scopedWeekly": scoped, "unified7dFable": 0.70, "unified7dFableReset": hours(60.0)});
        set_quota(&account, with(shared(0.10), reported));
        let window = m.governing_window(&account, opus);
        assert_eq!(window.utilization, m.governing_weekly(&account.borrow(), opus), "{bucket}");
        assert_eq!((window.utilization, window.reset_at), (Some(used), Some(hours(reset))), "{bucket}");
    }
}

// js: expiry-pressure.test.js:321
#[test]
fn a_spent_account_without_a_reset_does_not_outrank_measured_quota() {
    let build = |enabled: bool| {
        let m = with_expiry(&["spent-unpaired", "ample-expiring"], enabled, true);
        m.list().iter().for_each(|a| a.update(|a| a.probing = false));
        let hours = |h: f64| now_ms() + h * HOUR;
        set_quota(
            &m.account(0).unwrap(),
            json!({"unified7dFable": 0.95, "unified7dFableReset": null, "unified7d": 0.10, "unified7dReset": hours(200.0)}),
        );
        set_quota(
            &m.account(1).unwrap(),
            json!({"unified7dFable": 0.05, "unified7dFableReset": hours(1.0), "unified7d": 0.10, "unified7dReset": hours(200.0)}),
        );
        m
    };
    let ask = Ask::of(FABLE);
    for enabled in [true, false] {
        let m = build(enabled);
        assert_eq!(m.pick_best_available(ask).unwrap().name(), "ample-expiring", "{enabled}");
        let placed = m.pick_least_loaded(ask, adaptive::Purpose::Placement).unwrap();
        assert_eq!(placed.name(), "ample-expiring", "{enabled}");
    }
    let m = build(true);
    assert_eq!(names(&m.banded_candidates(ask)), ["spent-unpaired", "ample-expiring"]);
    assert_eq!(m.expiry_pressure(&m.account(0).unwrap(), FABLE, now_ms()), None);
}

// js: even-placement-order.test.js:195
#[test]
fn the_documentation_lists_the_keys_of_even_placement() {
    let docs = include_str!("../../../docs/routing.md");
    let lead = "Placement compares the eligible accounts on these keys, in this order,";
    let list = docs.split_once(lead).unwrap().1;
    let items: Vec<(&str, &str)> = list
        .lines()
        .skip_while(|line| !line.starts_with("1. **"))
        .take_while(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once(". **")?.1.split_once("**"))
        .collect();
    // The order of the array `pick_least_loaded_even` compares.
    let keys = [
        ("Priority", None),
        ("Nearly spent", None),
        ("Recent requests", Some("`load`")),
        ("Active conversations", None),
        ("In flight", None),
        ("Expiry pressure", None),
        ("Deadline", None),
    ];
    assert_eq!(items.iter().map(|(key, _)| *key).collect::<Vec<_>>(), keys.map(|(key, _)| key));
    for ((_, text), (key, mode)) in items.iter().zip(keys) {
        assert!(mode.is_none_or(|mode| text.contains(mode)), "{key}: {text}");
    }
}

// ── A selection of our own ───────────────────────────────────

/// What `select` says beside the account: where a rollover moved the request away from.
#[test]
fn a_selection_names_the_account_that_a_rollover_left() {
    let clock = freeze(start());
    let m = with_expiry(&["a", "b"], true, false);
    for (i, used, hours) in [(0, 0.2, 2.0), (1, 0.2, 40.0)] {
        set_quota(&m.account(i).unwrap(), json!({"unified7d": used, "unified7dReset": now_ms() + hours * HOUR}));
    }
    let first = m.select(&SelectionRequest::default());
    assert_eq!((first.account.unwrap().name(), first.rolled_off), ("a".into(), None));
    clock.advance(HOUR);
    // The week of `a` begins anew, and that of `b` is now the sooner to end.
    set_quota(&m.account(0).unwrap(), json!({"unified7d": 0.0, "unified7dReset": now_ms() + 7.0 * DAY}));
    let moved = m.select(&SelectionRequest::default());
    assert_eq!((moved.account.unwrap().name(), moved.rolled_off.unwrap().name()), ("b".into(), "a".into()));
    let tried: HashSet<i64> = [1].into();
    let back = m.select(&SelectionRequest { exclude: tried, ..SelectionRequest::default() });
    assert_eq!(back.account.unwrap().name(), "a", "the only one left");
}

// js: account-cordon.test.js:138
#[test]
fn a_route_pinned_to_a_cordoned_account_keeps_the_conversations_on_it() {
    let m = manager(json!([api_key("a0", json!({})), api_key("a1", json!({}))]));
    m.set_routes(&json!([{"name": "opus", "match": ["*opus*"]}]));
    m.set_route_pin("opus", 0).unwrap();
    m.session_tracker.borrow_mut().touch("running", 0, "unified7d", now_ms());
    m.set_cordoned(0, true);
    let serves = |session: &str| {
        let request =
            SelectionRequest { model: OPUS.map(Into::into), session_id: Some(session.into()), ..Default::default() };
        m.get_active_account(&request).map(|a| a.index())
    };
    assert_eq!((serves("running"), serves("a-new-one")), (Some(0), Some(1)));
}

// ── cases that came with the screen (the TUI package) ──

/// A pool whose one account is refused as on hold, with `link` as the appeal.
async fn held(link: &str) -> Rc<AccountManager> {
    let mut error = rejected(400);
    error.extra.insert("appealUrl".into(), link.into());
    let (m, _) = renewing(expired(), vec![Err(error)]);
    m.ensure_token_fresh(0, false).await;
    m
}

// js: refresh-account-on-hold.test.js:159
#[tokio::test(flavor = "local")]
async fn status_says_the_account_is_on_hold() {
    let m = held("https://claude.ai/restricted").await;
    let line = unavailable_line(&m.get_status(false)["accounts"][0], Paint::plain()).unwrap();
    let said =
        "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted";
    assert!(line.contains(said), "{line}");
    assert!(!line.contains("needs a re-login"));
}

// js: refresh-account-on-hold.test.js:166
#[tokio::test(flavor = "local")]
async fn status_prints_a_long_appeal_link_whole() {
    let url = format!("https://support.anthropic.com/appeal?case={}", "c".repeat(200));
    let m = held(&url).await;
    let line = unavailable_line(&m.get_status(false)["accounts"][0], Paint::plain()).unwrap();
    assert!(line.contains(&url), "{line}");
}

// The dashboard's banner, which this case checks too, was left out by the owner.
// js: refresh-account-on-hold.test.js:172
#[tokio::test(flavor = "local")]
async fn a_switch_says_upstream_refused_the_account() {
    let m = held("https://claude.ai/restricted").await;
    assert_eq!(m.eligibility(0, false).reason.as_deref(), Some("refused by upstream"));
}

// The dashboard's `sessionPinsText`, which this case checks too, was left out by the owner.
// js: session-pin.test.js:177
#[test]
fn status_lists_the_pins_with_the_session_id_shortened() {
    let session = "0199a2f1-7c4e-7d11-9a54-6f2a1c3b4d5e";
    let m = manager(json!([api_key("a", json!({})), api_key("b", json!({}))]));
    m.session_pins.borrow_mut().set(session, Some("b"), now_ms());
    let row = m.get_status(false)["sessionPins"][0].clone();
    assert_eq!((row["session"].as_str(), row["account"].as_str()), (Some(&session[..8]), Some("b")));
    assert!(row.get("id").is_none());
    assert_eq!(m.get_status(true)["sessionPins"][0]["id"], session);
    let plain = RenderOptions { color: false, ..Default::default() };
    let text = render_status(&m.get_status(false), plain);
    let pinned = regex_lite::Regex::new(&format!(r"Pinned\s+{} → b", &session[..8])).unwrap();
    assert!(pinned.is_match(&text), "{text}");
    let other = manager(json!([api_key("a", json!({}))]));
    let plain = RenderOptions { color: false, ..Default::default() };
    assert!(!render_status(&other.get_status(false), plain).contains("Pinned"));
}

// js: extra-usage-fallback.test.js:677
#[test]
fn the_status_header_names_the_opt_in_even_while_unused() {
    let m = manager(json!([oauth("a", json!({})), oauth("paid", json!({"allowExtraUsage": true}))]));
    let text = render_status(&m.get_status(false), RenderOptions { color: false, ..Default::default() });
    assert!(text.lines().any(|l| l.contains("paid") && l.contains("extra usage allowed")), "{text}");
    let other = regex_lite::Regex::new(r"\ba\b \(oauth.*extra usage").unwrap();
    assert!(!text.lines().any(|l| other.is_match(l)), "{text}");
}

/// Accounts `a`, `b`, `c` under expiry routing that preempts.
fn rolling(names: &[&str]) -> Rc<AccountManager> {
    let entries = names.iter().map(|name| oauth(name, json!({}))).collect();
    let options =
        ManagerOptions { expiry_routing: json!({"enabled": true, "preempt": true}), ..ManagerOptions::default() };
    manager_with(entries, json!(0.98), options)
}

/// A shared weekly reading that resets in `hours`.
fn bucket(m: &AccountManager, index: i64, used: f64, hours: f64) {
    let account = m.account(index).unwrap();
    set_quota(&account, json!({"unified7d": used, "unified7dReset": now_ms() + hours * HOUR}));
    account.update(|a| a.probing = false);
}

fn roll_window(m: &AccountManager, index: i64) {
    m.account(index).unwrap().update(|a| a.quota.unified_7d_reset = a.quota.unified_7d_reset.map(|r| r + 7.0 * DAY));
}

fn walk(m: &AccountManager) -> String {
    let request = SelectionRequest { model: Some("claude-opus-5".into()), ..Default::default() };
    m.get_active_account(&request).unwrap().name()
}

// js: expiry-rollover.test.js:2019
#[test]
fn an_operator_switch_that_hands_a_roll_back_keeps_the_fleet_on_the_reading() {
    let m = rolling(&["a", "b", "c"]);
    for (i, hours) in [(0, 10.0), (1, 20.0), (2, 30.0)] {
        bucket(&m, i, 0.4, hours);
    }
    m.select_active_account();
    assert_eq!(walk(&m), "a");
    roll_window(&m, 0);
    assert_eq!(walk(&m), "b");
    assert_eq!(walk(&m), "b");
    roll_window(&m, 1);

    assert!(m.set_current_account(0));
    let observed = || m.current_obs.borrow().clone().unwrap();
    assert_eq!(observed().borrow().provider.as_deref(), Some("anthropic"));
    assert!(m.set_current_account(1));
    assert!(observed().borrow().unescaped.is_none(), "a roll handed back was held again");
}

// js: expiry-rollover.test.js:2901
#[test]
fn a_repaint_takes_no_reading() {
    let m = rolling(&["a", "b", "c"]);
    for (i, hours) in [(0, 10.0), (1, 20.0), (2, 30.0)] {
        bucket(&m, i, 0.4, hours);
    }
    assert!(m.set_current_account(0));
    assert_eq!(walk(&m), "a");
    roll_window(&m, 0);
    set_quota(&m.account(1).unwrap(), json!({"unified5h": 0.5, "unified5hReset": now_ms() - 1000.0}));

    let window = || {
        let observed = m.current_obs.borrow().clone().unwrap();
        let observed = observed.borrow();
        (observed.idx, format!("{:?}", observed.windows.get("unified7d")))
    };
    let before = window();
    m.refresh_expired_quotas(None, None, None);
    assert_eq!(window(), (Some(0), before.1), "the paint re-read the account");
    let first = m.account(0).unwrap();
    assert!(m.current_rolled_over(&first, Some("claude-opus-5")), "the paint spent the roll");
}

// js: expiry-rollover.test.js:3193
#[test]
fn the_preview_names_the_account_the_next_request_gets() {
    let m = rolling(&["a", "b"]);
    bucket(&m, 0, 0.4, 10.0);
    bucket(&m, 1, 0.4, 10.0);
    assert_eq!(walk(&m), "a");
    roll_window(&m, 0);
    let preview = m.preview_route_index(Some("claude-opus-5"), crate::provider::Provider::Anthropic);
    let request = SelectionRequest { model: Some("claude-opus-5".into()), ..Default::default() };
    assert_eq!(preview, Some(m.get_active_account(&request).unwrap().index()));
}

// js: manual-switch-priority.test.js:157
#[test]
fn a_poll_driven_session_reset_switch_keeps_the_manual_choice() {
    let m = manager(json!([oauth("a", json!({})), oauth("b", json!({}))]));
    set_quota(
        &m.account(0).unwrap(),
        json!({"unified5h": 0.5, "unified5hReset": now_ms() - 1000.0, "unified7d": 0.5,
            "unified7dReset": now_ms() + 6.0 * HOUR, "sessionWindowStated": true}),
    );
    set_quota(
        &m.account(1).unwrap(),
        json!({"unified5h": 0.2, "unified5hReset": now_ms() + 4.0 * HOUR, "unified7d": 0.1,
            "unified7dReset": now_ms() + 58.0 * HOUR}),
    );
    assert!(m.set_current_account(1));
    m.refresh_expired_quotas(None, None, None);
    assert_eq!(m.current_index.get(), 1);
    assert_eq!(m.provider_cursors.borrow().get(&crate::provider::Provider::Anthropic), Some(&1));
    let request = SelectionRequest { model: Some("claude-opus-5-5".into()), ..Default::default() };
    assert_eq!(m.get_active_account(&request).unwrap().name(), "b");
}

// js: manual-switch-priority.test.js:207
#[test]
fn a_poll_keeps_a_claude_choice_and_still_moves_the_codex_cursor() {
    let codex = |name: &str, id: &str| oauth(name, json!({"provider": "codex", "accountId": id}));
    let m = manager(json!([
        oauth("claude-a1", json!({"accountUuid": "u1"})),
        oauth("claude-a2", json!({"accountUuid": "u2"})),
        codex("codex-c1", "i1"),
        codex("codex-c2", "i2"),
    ]));
    for (i, used, days) in [(0, 0.3, 5.0), (1, 0.1, 6.0), (2, 0.3, 6.0), (3, 0.3, 1.0)] {
        set_quota(
            &m.account(i).unwrap(),
            json!({"unified7d": used, "unified7dReset": now_ms() + days * DAY, "unified5h": 0.1,
                "unified5hReset": now_ms() + HOUR}),
        );
    }
    let ask = |model: &str, provider| {
        let request = SelectionRequest { model: Some(model.into()), provider, ..Default::default() };
        m.get_active_account(&request).unwrap().name()
    };
    let openai = crate::provider::Provider::Codex;
    m.set_current(&m.account(2).unwrap());
    assert_eq!(ask("gpt-5", openai), "codex-c1");
    let chosen = m.account(0).unwrap();
    assert!(m.set_current_account(0));
    set_quota(&m.account(3).unwrap(), json!({"unified5h": 0.5, "unified5hReset": now_ms() - 1000.0}));
    m.refresh_expired_quotas(None, None, None);
    assert_eq!(m.account(m.current_index.get()).unwrap().name(), "claude-a1");
    assert!(m.is_manual_choice(&chosen, None));
    assert_eq!(ask("gpt-5", openai), "codex-c2");
    assert_eq!(ask("claude-opus-5-5", crate::provider::Provider::Anthropic), "claude-a1");
}

/// The console of the TUI draws while a selection prints, and a hook may fail as well.
#[test]
fn a_selection_that_fails_half_way_leaves_the_pool_as_it_was() {
    let codex = oauth("codex", json!({"provider": "codex", "accountId": "i1"}));
    let m = manager(json!([oauth("claude", json!({})), codex]));
    let ask = |model: &str, provider| {
        let request = SelectionRequest { model: Some(model.into()), provider, ..Default::default() };
        m.get_active_account(&request).unwrap().name()
    };
    let (claude, openai) = (crate::provider::Provider::Anthropic, crate::provider::Provider::Codex);
    assert_eq!((ask("claude-opus-5-5", claude), ask("gpt-5", openai)), ("claude".into(), "codex".into()));
    assert_eq!(m.current_index.get(), 0);
    set_quota(&m.account(1).unwrap(), json!({"unified7d": 0.5, "unified7dReset": now_ms() - 1000.0}));

    let failing = crate::console::Console::all(Rc::new(|line| panic!("cannot print {line}")));
    let previous = crate::console::replace(failing);
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask("gpt-5", openai)));
    crate::console::replace(previous);
    assert!(failed.unwrap_err().downcast_ref::<String>().unwrap().contains("weekly quota reset"));
    assert_eq!((m.current_index.get(), m.selecting_provider.get()), (0, None));
    // Outside a selection the provider is that of the account asked about.
    assert!(m.set_current_account(1) && m.is_manual_choice(&m.account(1).unwrap(), None));
    assert_eq!((ask("claude-opus-5-5", claude), ask("gpt-5", openai)), ("claude".into(), "codex".into()));
}
