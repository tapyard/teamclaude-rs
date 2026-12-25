//! The screen cases of the sample's other test files.

use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::account_manager::{AccountManager, EntitlementRefusal};
use crate::anthropic_cost_report::{FailureKind, SpendFailure, SpendReading};
use crate::api_credit::{CreditMonitor, CreditMonitorOptions};
use crate::session_titles::SessionTitles;
use crate::support::TempDir;
use crate::tui::text::display_width;
use crate::tui::{Mode, settings::Field};

fn found(text: &str, pattern: &str) -> bool {
    regex_lite::Regex::new(pattern).unwrap().is_match(text)
}

fn found_row(rows: &[String], name: &str) -> String {
    rows.iter().find(|r| r.contains(name)).cloned().unwrap_or_default()
}

fn attached(am: &Rc<AccountManager>) -> Screen {
    let status = crate::js::parse(&crate::js::stringify(&am.get_status(false))).unwrap();
    screen_with(remote(&status), base_config(), |o| o.remote = true)
}

// js: billing-hold.test.js:206
#[test]
fn the_status_column_says_how_long_the_key_is_held() {
    let _clock = frozen();
    let start = crate::js::date::iso_string(NOW - 10.0 * DAY);
    let credit = json!({"name": "credit-key", "type": "apikey", "apiKey": "sk-ant-api03-credit",
        "credit": {"amount": 200, "cycleStart": &start[..10]}});
    let plain_key = json!({"name": "plain-key", "type": "apikey", "apiKey": "sk-ant-api03-plain"});
    let am = manager(&[credit, plain_key]);
    am.mark_billing_rejected(0, now());
    am.mark_billing_rejected(1, now());
    for (place, rows) in [("live", screen(am.clone()).draw_rows(100)), ("attached", attached(&am).draw_rows(100))] {
        assert!(found(&found_row(&rows, "credit-key"), r"\bbill \d+d\b"), "{place}: {rows:#?}");
        assert!(found(&found_row(&rows, "plain-key"), r"\bbill \d+m\b"), "{place}: {rows:#?}");
    }
}

/// `_renderAcct(i, 8, true, routes, [], {fable: null, sonnet: null})`.
fn bare_row(s: &Screen, i: usize) -> String {
    plain(&s.row_direct(i, 8, true, true, 12))
}

// js: entitlement-quarantine.test.js:141
#[test]
fn the_status_column_shows_an_entitlement_cooldown_and_a_usage_cap() {
    let clock = frozen();
    let mut capped = oauth("capped");
    capped["maxUsage"] = 0.5.into();
    let am = manager(&[oauth("denied"), capped, oauth("fine")]);
    let refusal = EntitlementRefusal { seconds: Some(240.0), ..Default::default() };
    am.mark_entitlement_denied(0, refusal);
    quota(&am, 1, json!({"unified7d": 0.6, "unified7dReset": now() + HOUR}));
    let live = screen(am.clone());
    let check = |s: &Screen| {
        assert!(bare_row(s, 0).contains("denied 4m"), "{}", bare_row(s, 0));
        assert!(bare_row(s, 1).contains("capped"));
        assert!(bare_row(s, 2).contains("active"));
    };
    check(&live);
    assert!(!bare_row(&live, 0).contains("active"));
    check(&attached(&am));

    clock.set(NOW + 241_000.0);
    am.account(0).unwrap().update(|a| a.entitlement_denied_until = Some(now() - 1.0));
    for s in [&live, &attached(&am)] {
        let row = bare_row(s, 0);
        assert!(row.contains("denied") && !row.contains("active"), "{row}");
    }
}

fn weekly_gate_row(patch: Value) -> (Rc<AccountManager>, String) {
    let am = manager(&[oauth("a")]);
    quota(&am, 0, patch);
    am.account(0).unwrap().update(|a| a.probing = false);
    let s = screen(am.clone());
    s.ui.borrow_mut().sel_idx = -1;
    let row = bare_row(&s, 0);
    (am, row)
}

fn gated(week: f64) -> (Rc<AccountManager>, String) {
    weekly_gate_row(json!({"unified5h": 0.1, "unified5hReset": now() + HOUR, "unified7d": week,
        "unified7dReset": now() + HOUR, "unified7dFable": 0.05, "unified7dFableReset": now() + HOUR}))
}

// js: weekly-gate.test.js:269
#[test]
fn the_blocked_tag_follows_the_gate_not_the_family_bucket() {
    let _clock = frozen();
    let (am, row) = gated(0.99);
    assert!(!am.is_available(&am.account(0).unwrap(), Some("claude-fable-5"), None));
    assert!(row.contains("⊘Wk"), "{row}");
}

// js: weekly-gate.test.js:288
#[test]
fn the_blocked_tag_stays_off_when_the_family_can_be_served() {
    let _clock = frozen();
    let (am, row) = gated(0.1);
    assert!(am.is_available(&am.account(0).unwrap(), Some("claude-fable-5"), None));
    assert!(!row.contains('⊘'), "{row}");
}

/// The usage payload of an account that can bill, `used` in cents.
fn spend_payload(used: i64) -> Value {
    json!({"extra_usage": {"is_enabled": true, "monthly_limit": 1_000_000, "used_credits": 0, "utilization": null,
            "currency": "USD", "decimal_places": 2, "disabled_reason": null, "user_disabled": false,
            "spend_limit_reached": false, "credits_ever_enabled": true},
        "spend": {"used": {"amount_minor": used, "currency": "USD", "exponent": 2},
            "limit": {"amount_minor": 1_000_000, "currency": "USD", "exponent": 2}, "percent": 0,
            "severity": "normal", "enabled": true}})
}

fn never_enabled() -> Value {
    json!({"extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null, "currency": null,
            "decimal_places": null, "disabled_reason": null, "user_disabled": false, "credits_ever_enabled": false},
        "spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2}, "enabled": false}})
}

fn spend_rows(width: usize, spends: &[Option<Value>], caps: &[Option<f64>]) -> Vec<String> {
    let entries: Vec<Value> = (0..spends.len())
        .map(|i| {
            let mut entry = oauth(&format!("acct{i}@example.com"));
            if let Some(Some(cap)) = caps.get(i) {
                entry["maxSpend"] = (*cap).into();
            }
            entry
        })
        .collect();
    let am = manager(&entries);
    for (i, spend) in spends.iter().enumerate() {
        let ahead = now() + (i + 1) as f64 * DAY;
        quota(
            &am,
            i as i64,
            json!({"unified5h": 0.4, "unified5hReset": now() + 4.0 * HOUR, "unified7d": 0.3,
                "unified7dReset": ahead, "unified7dFable": 0.2, "unified7dFableReset": ahead}),
        );
        let spend = spend.as_ref().and_then(crate::oauth::normalize_spend);
        am.account(i as i64).unwrap().update(|a| {
            a.quota.spend = spend.map(|s| crate::account_manager::Spend {
                enabled: s.enabled,
                used_minor: s.used_minor,
                limit_minor: s.limit_minor,
                currency: s.currency,
                exponent: s.exponent,
                user_disabled: s.user_disabled,
                disabled_reason: s.disabled_reason,
            });
        });
    }
    screen(am).draw_rows(width)
}

fn widest(rows: &[String]) -> usize {
    rows.iter().map(|r| crate::js::utf16_len(r)).max().unwrap_or(0)
}

// js: spend-warning.test.js:247
#[test]
fn the_money_tag_never_pushes_a_row_past_the_edge() {
    let _clock = frozen();
    let billing = Some(spend_payload(4237));
    let spends = [None, Some(spend_payload(0)), billing.clone(), Some(never_enabled()), None, billing];
    for w in [60, 70, 76, 80, 86, 100, 120, 160] {
        let rows = spend_rows(w, &spends, &[]);
        assert!(widest(&rows) <= w, "W={w}: {rows:#?}");
        assert!(rows.iter().any(|r| r.contains('$')), "W={w}: the tag was never drawn");
    }
}

// js: spend-warning.test.js:258
#[test]
fn a_four_figure_amount_with_a_cap_still_fits() {
    let _clock = frozen();
    let spends = [Some(spend_payload(123_456)), Some(spend_payload(0)), None];
    for w in [60, 70, 80, 100, 160] {
        let rows = spend_rows(w, &spends, &[Some(2000.0), Some(20.0), None]);
        assert!(widest(&rows) <= w, "W={w}: {rows:#?}");
        assert!(rows.iter().any(|r| r.contains("$1,234.56/2000")), "W={w}: {rows:#?}");
    }
}

// js: spend-warning.test.js:269
#[test]
fn a_fleet_with_nothing_billable_reserves_no_columns() {
    let _clock = frozen();
    for w in [80, 100, 120] {
        let unused = w - widest(&spend_rows(w, &[None, None, None, None, None, None], &[]));
        assert!(unused <= 3, "W={w}: {unused}");
    }
}

// js: spend-warning.test.js:86
#[test]
fn an_exponent_in_no_currencys_minor_unit_reads_as_unknown() {
    let with_exponent = |exponent: Value| {
        let mut payload = spend_payload(0);
        payload["spend"]["used"] = json!({"amount_minor": 4237, "currency": "USD", "exponent": exponent});
        payload
    };
    for exponent in [json!(-1), json!(101), json!(7), json!(2.5)] {
        let spend = crate::oauth::normalize_spend(&with_exponent(exponent.clone())).unwrap();
        assert_eq!(crate::oauth::format_money(Some(&spend)), "unknown", "{exponent}");
        let view = json!({"enabled": spend.enabled, "usedMinor": spend.used_minor, "limitMinor": spend.limit_minor,
            "currency": spend.currency, "exponent": spend.exponent});
        let line = |cap: Value| {
            let account = json!({"quota": {"spend": view}, "maxSpend": cap});
            crate::status_renderer::spend_line(&account, crate::status_renderer::Paint::plain()).unwrap()
        };
        assert!(line(Value::Null).contains("billing real money — unknown"), "{}", line(Value::Null));
        assert_eq!(crate::tui::columns::spend_tag(&json!({"spend": view}), None), "unknown");
        assert!(!line(json!(20)).contains("cap"), "{}", line(json!(20)));
    }
    let am = manager(&[oauth("work")]);
    let said = crate::console::capture();
    let mut payload = with_exponent(json!(-1));
    payload["limits"] = json!([]);
    am.apply_usage_data(0, &crate::oauth::normalize_usage_payload(&payload, now()));
    let line = said.lines().into_iter().find(|l| l.contains("started spending real money")).unwrap_or_default();
    assert!(line.ends_with(": unknown"), "{line}");
    let six = crate::account_manager::Spend {
        used_minor: Some(1_234_567.0),
        limit_minor: None,
        currency: Some("USD".into()),
        exponent: 6.0,
        ..crate::oauth::normalize_spend(&spend_payload(0)).unwrap()
    };
    assert_eq!(crate::oauth::format_money(Some(&six)), "$1.234567");
}

/// The frame's account list at 140 columns.
fn listed(s: &Screen) -> Vec<String> {
    let lines = s.lines(140, 40);
    let end = lines.iter().position(|l| l.starts_with(" Activity")).unwrap();
    lines[3..end].iter().filter(|l| !l.trim().is_empty()).cloned().collect()
}

// js: refresh-token-expiry.test.js:425
#[test]
fn a_line_is_drawn_under_the_row_once_the_date_is_close() {
    use crate::refresh_token_expiry::refresh_token_expiry_warning;
    let _clock = frozen();
    let then = 1_700_000_000_000.0;
    assert_eq!(refresh_token_expiry_warning(&json!({"refreshTokenExpiresAt": then + 20.0 * DAY}), then), None);
    assert_eq!(refresh_token_expiry_warning(&json!({}), then), None);
    let close = json!({"provider": "codex", "refreshTokenExpiresAt": then + 2.0 * DAY + HOUR});
    let warning = refresh_token_expiry_warning(&close, then).unwrap();
    assert!(
        found(&warning, r"^refresh token expires in 2 days \(\d{4}-\d\d-\d\d\) — run: teamclaude login --codex$"),
        "{warning}"
    );

    let due = |name: &str, token: &str, lapses: Option<f64>| {
        let mut entry = json!({"name": name, "type": "oauth", "accessToken": token, "refreshToken": "rt-1",
            "expiresAt": NOW + HOUR});
        if let Some(lapses) = lapses {
            entry["refreshTokenExpiresAt"] = lapses.into();
        }
        entry
    };
    let am = manager(&[
        due("soon@x.com", "at-1", Some(NOW + 2.0 * DAY + 12.0 * HOUR)),
        due("later@x.com", "at-l", Some(NOW + 20.0 * DAY)),
        due("unknown@x.com", "at-u", None),
    ]);
    let lines = listed(&screen(am));
    let soon = lines.iter().position(|l| l.contains("soon@x.com")).unwrap();
    assert!(
        found(&lines[soon + 1], r"refresh token expires in 2 days \(\d{4}-\d\d-\d\d\) — run: teamclaude login"),
        "{lines:#?}"
    );
    assert_eq!(lines.iter().filter(|l| l.contains("refresh token")).count(), 1);
}

// js: long-lived-account.test.js:62
#[tokio::test(flavor = "local")]
async fn an_import_over_a_long_lived_account_makes_it_refreshable_again() {
    let entry = || {
        json!({"id": "a", "name": "a@example.com", "type": "oauth", "accountUuid": "ua", "accessToken": "at-long",
            "expiresAt": now() + 365.0 * DAY, "longLived": true})
    };
    let resolved = crate::resolve_accounts::resolve_accounts(&json!({"accounts": [entry()]})).await;
    let am = manager(&resolved);
    let mut config = base_config();
    config["accounts"] = json!([entry()]);
    let s = screen_with(am.clone(), config, |o| {
        o.read_credentials = Rc::new(|_| {
            let creds = json!({"accessToken": "at-imported", "refreshToken": "rt-imported",
                "expiresAt": now() + 8.0 * HOUR});
            Box::pin(async move { Ok(creds) })
        });
        o.read_profile = Rc::new(|_| Box::pin(async { json!({"accountUuid": "ua", "email": "a@example.com"}) }));
    });
    s.do_import();
    settle().await;
    let held = am.account(0).unwrap().with(|a| (a.credential.clone(), a.long_lived, a.refresh_token.clone()));
    assert_eq!(held, ("at-imported".to_string(), false, Some("rt-imported".to_string())));
    let accounts = s.config.borrow()["accounts"].clone();
    assert!(accounts[0].get("longLived").is_none());
    let saved =
        crate::account_pairing::merge_accounts_for_save(&accounts, &am.list(), &json!([entry()]), &Default::default());
    assert!(saved[0].get("longLived").is_none());
    assert_eq!(saved[0]["refreshToken"], "rt-imported");
}

/// Every account past its weekly threshold, so that only extra usage serves.
fn spent_fleet(entries: &[Value]) -> Rc<AccountManager> {
    let am = manager(entries);
    for i in 0..entries.len() {
        quota(&am, i as i64, json!({"unified7d": 1.0}));
    }
    am.next_probe_at.set(now() + 60_000.0);
    am
}

fn extra(name: &str) -> Value {
    let mut entry = oauth(name);
    entry["allowExtraUsage"] = true.into();
    entry
}

fn ask_opus(am: &Rc<AccountManager>) {
    let request =
        crate::account_manager::SelectionRequest { model: Some("claude-opus-5".into()), ..Default::default() };
    am.get_active_account(&request);
}

// js: extra-usage-fallback.test.js:695
#[test]
fn the_row_tag_is_xu_while_allowed_and_xu_bang_while_billing() {
    use crate::tui::columns::extra_usage_tag;
    assert_eq!(extra_usage_tag(false, false), "");
    assert_eq!(extra_usage_tag(true, false), "xu");
    assert_eq!(extra_usage_tag(true, true), "xu!");
    let am = spent_fleet(&[oauth("a"), extra("paid")]);
    ask_opus(&am);
    assert!(am.on_extra_usage(1));
    let status = crate::js::parse(&crate::js::stringify(&am.get_status(false))).unwrap();
    let rm = remote(&status);
    assert_eq!(rm.borrow().accounts[1]["allowExtraUsage"], true);
    assert!(rm.borrow().on_extra_usage(1));
    assert!(!rm.borrow().on_extra_usage(0));
    rm.borrow_mut().apply_status(&json!({"accounts": [{"name": "x", "onExtraUsage": "yes", "allowExtraUsage": 1}]}));
    assert!(!rm.borrow().on_extra_usage(0));
    assert_eq!(rm.borrow().accounts[0]["allowExtraUsage"], false);
}

// js: extra-usage-fallback.test.js:718
#[test]
fn the_extra_usage_tag_is_drawn_and_never_pushes_a_row_past_the_edge() {
    let _clock = frozen();
    let mut billing = extra("billing@example.com");
    billing["priority"] = (-1).into();
    let am = spent_fleet(&[oauth("plain@example.com"), extra("allowed@example.com"), billing]);
    for i in 0..3 {
        quota(
            &am,
            i,
            json!({"unified5h": 0.4, "unified5hReset": now() + HOUR, "unified7dReset": now() + DAY,
                "spend": {"enabled": true, "usedMinor": 5}}),
        );
    }
    ask_opus(&am);
    assert!(am.on_extra_usage(2));
    let s = screen(am);
    for w in [60, 70, 80, 100, 140] {
        let rows = s.draw_rows(w);
        assert!(widest(&rows) <= w, "W={w}: {rows:#?}");
        assert!(rows.iter().any(|r| found(r, r"xu!\s*$")), "W={w}: {rows:#?}");
        assert!(rows.iter().any(|r| found(r, r"\bxu\s*$")), "W={w}: {rows:#?}");
    }
}

// js: manual-switch-priority.test.js:121
#[test]
fn the_embedded_switch_survives_the_next_request_and_preview() {
    let manual = json!({"name": "manual", "type": "oauth", "accessToken": "token-m", "refreshToken": "refresh-m",
        "expiresAt": now() + HOUR, "priority": 10, "allowExtraUsage": true});
    let automatic = json!({"name": "automatic", "type": "apikey", "apiKey": "key-a", "priority": 0});
    let am = manager(&[automatic, manual]);
    let s = screen(am.clone());
    s.keys(&["s", "down"]);
    assert_eq!(s.ui.borrow().sel_idx, 1);
    s.key("enter");
    assert_eq!(s.ui.borrow().mode, Mode::Normal);
    assert_eq!(am.current_index.get(), 1);
    let request =
        crate::account_manager::SelectionRequest { model: Some("claude-opus-5-5".into()), ..Default::default() };
    assert_eq!(am.get_active_account(&request).unwrap().name(), "manual");
    let preview = am.preview_route_index(Some("claude-opus-5-5"), crate::provider::Provider::Anthropic);
    assert_eq!(preview, Some(1));
}

/// Two accounts, the second's five-hour window just expired and its week ending sooner.
fn reset_fleet(expiry: Option<Value>) -> Rc<AccountManager> {
    let options =
        crate::account_manager::ManagerOptions { expiry_routing: expiry.unwrap_or(Value::Null), ..Default::default() };
    let am = AccountManager::new(&[oauth("cur"), oauth("reset")], json!(0.98), options);
    for (i, hours) in [(0, 200.0), (1, 20.0)] {
        quota(&am, i, json!({"unified7d": 0.5, "unified7dReset": now() + hours * HOUR}));
        am.account(i).unwrap().update(|a| a.probing = false);
    }
    // An automatic placement: a manual choice would hold the cursor against the reset.
    am.current_index.set(0);
    quota(&am, 1, json!({"unified5h": 0.5, "unified5hReset": now() - 1000.0}));
    am
}

fn current_name(am: &Rc<AccountManager>) -> String {
    am.account(am.current_index.get()).unwrap().name()
}

fn session_reading(am: &Rc<AccountManager>) -> Option<f64> {
    am.account(1).unwrap().with(|a| a.quota.unified_5h)
}

// js: expiry-rollover.test.js:2845
#[test]
fn a_paint_clears_the_window_and_with_expiry_routing_leaves_the_switch() {
    let _clock = frozen();
    let paint = |am: &Rc<AccountManager>| _ = screen(am.clone()).frame(80, 24);

    let off = reset_fleet(None);
    paint(&off);
    assert_eq!(current_name(&off), "reset");
    assert_eq!(session_reading(&off), None);

    let expiry = json!({"enabled": true, "preempt": true});
    let on = reset_fleet(Some(expiry.clone()));
    paint(&on);
    assert_eq!(session_reading(&on), None);
    assert_eq!(current_name(&on), "cur", "a paint takes no routing decision");
    assert!(on.account(1).unwrap().with(|a| a.session_reset_pending));
    on.refresh_expired_quotas(None, Some(&Default::default()), None);
    assert_eq!(current_name(&on), "reset");

    // Neither setting lets the preview reach the switch.
    for expiry in [None, Some(expiry)] {
        let am = reset_fleet(expiry);
        am.preview_route_index(Some("claude-opus-5"), crate::provider::Provider::Anthropic);
        assert_eq!(current_name(&am), "cur");
    }
}

// ── switch-threshold ──

fn threshold_screen(threshold: f64) -> (Screen, Rc<AccountManager>) {
    let am = AccountManager::new(&[oauth("a")], json!(threshold), Default::default());
    let mut config = base_config();
    config["switchThreshold"] = threshold.into();
    (screen_with(am.clone(), config, |_| {}), am)
}

fn settings_field(s: &Screen, id: &str) -> Field {
    s.settings_fields(&s.am.rows()).into_iter().find(|f| f.id == id).unwrap()
}

fn live(am: &Rc<AccountManager>) -> f64 {
    am.switch_threshold.borrow().as_f64().unwrap()
}

async fn set(s: &Screen, input: &str) {
    s.do_set_threshold(input);
    settle().await;
}

fn threshold_shown(s: &Screen) -> String {
    plain(&settings_field(s, "threshold").value)
}

// js: switch-threshold.test.js:30
#[tokio::test(flavor = "local")]
async fn a_whole_percent_is_stored_as_its_fraction() {
    let (s, am) = threshold_screen(0.98);
    set(&s, "95").await;
    assert_eq!(live(&am), 0.95);
    assert_eq!(s.saved.borrow().last().unwrap()["switchThreshold"], 0.95);
    assert_eq!(threshold_shown(&s), "95%");
}

// js: switch-threshold.test.js:38
#[tokio::test(flavor = "local")]
async fn a_fraction_of_a_percent_survives() {
    let (s, am) = threshold_screen(0.98);
    set(&s, "99.5").await;
    assert_eq!(live(&am), 0.995);
    assert_eq!(threshold_shown(&s), "99.5%");
    assert!(s.logged("Switch threshold set to 99.5%"), "{:?}", s.log());
}

// js: switch-threshold.test.js:47
#[tokio::test(flavor = "local")]
async fn a_whole_percent_shows_no_decimal_point() {
    let (s, _) = threshold_screen(0.98);
    set(&s, "100").await;
    assert_eq!(threshold_shown(&s), "100%");
}

// js: switch-threshold.test.js:53
#[tokio::test(flavor = "local")]
async fn input_finer_than_a_tenth_is_quantised() {
    let (s, am) = threshold_screen(0.98);
    set(&s, "99.55").await;
    assert_eq!(live(&am), 0.996);
    assert_eq!(threshold_shown(&s), "99.6%");
}

// js: switch-threshold.test.js:60
#[tokio::test(flavor = "local")]
async fn an_out_of_range_or_non_numeric_entry_changes_nothing() {
    for bad in ["0", "0.5", "101", "abc", ""] {
        let (s, am) = threshold_screen(0.98);
        set(&s, bad).await;
        assert_eq!(live(&am), 0.98, "{bad:?} was accepted");
        assert!(s.saved.borrow().is_empty(), "{bad:?} was saved");
    }
}

async fn nudge(s: &Screen, right: bool) {
    let field = settings_field(s, "threshold");
    s.act(if right { field.right } else { field.left }.unwrap());
    settle().await;
}

// js: switch-threshold.test.js:69
#[tokio::test(flavor = "local")]
async fn nudging_keeps_the_fraction() {
    let (s, am) = threshold_screen(0.995);
    nudge(&s, false).await;
    assert_eq!(live(&am), 0.985);
    assert_eq!(threshold_shown(&s), "98.5%");
}

// js: switch-threshold.test.js:76
#[tokio::test(flavor = "local")]
async fn nudging_up_stops_at_100() {
    let (s, am) = threshold_screen(0.995);
    nudge(&s, true).await;
    assert_eq!(live(&am), 1.0);
    assert_eq!(threshold_shown(&s), "100%");
}

// js: switch-threshold.test.js:83
#[tokio::test(flavor = "local")]
async fn nudging_down_stops_at_1() {
    let (s, am) = threshold_screen(0.01);
    nudge(&s, false).await;
    assert_eq!(live(&am), 0.01);
}

// ── codex-reset-credits, the settings row ──

fn redeem_screen(switch: Option<bool>) -> Screen {
    let mut config = base_config();
    if let Some(on) = switch {
        config["autoRedeemResets"] = on.into();
    }
    screen_with(manager(&[oauth("a")]), config, |_| {})
}

fn redeem_value(s: &Screen) -> String {
    plain(&settings_field(s, "autoRedeemResets").value)
}

async fn press(s: &Screen, act: Option<crate::tui::settings::Act>) {
    s.act(act.unwrap());
    settle().await;
}

// js: codex-reset-credits.test.js:924
#[test]
fn the_row_reads_off_until_the_switch_is_set() {
    assert_eq!(redeem_value(&redeem_screen(None)), "off");
    assert_eq!(redeem_value(&redeem_screen(Some(false))), "off");
    assert_eq!(redeem_value(&redeem_screen(Some(true))), "on");
}

// js: codex-reset-credits.test.js:930
#[tokio::test(flavor = "local")]
async fn toggling_flips_the_config_the_redeemer_reads_and_persists_it() {
    let s = redeem_screen(None);
    press(&s, settings_field(&s, "autoRedeemResets").right).await;
    assert_eq!(s.config.borrow()["autoRedeemResets"], true);
    assert_eq!(s.saved.borrow().last().unwrap()["autoRedeemResets"], true);
    assert_eq!(redeem_value(&s), "on");
    press(&s, settings_field(&s, "autoRedeemResets").left).await;
    assert_eq!(s.config.borrow()["autoRedeemResets"], false);
    assert_eq!(s.saved.borrow().last().unwrap()["autoRedeemResets"], false);
    assert_eq!(redeem_value(&s), "off");
}

// js: codex-reset-credits.test.js:943
#[tokio::test(flavor = "local")]
async fn enter_toggles_it_the_same_way() {
    let s = redeem_screen(Some(true));
    press(&s, settings_field(&s, "autoRedeemResets").enter).await;
    assert_eq!(s.config.borrow()["autoRedeemResets"], false);
}

// js: codex-reset-credits.test.js:955
#[tokio::test(flavor = "local")]
async fn a_failed_save_puts_the_switch_back() {
    let s = redeem_screen(None);
    s.save_error.replace(Some("disk full".into()));
    press(&s, settings_field(&s, "autoRedeemResets").right).await;
    assert_ne!(s.config.borrow()["autoRedeemResets"], true);
    assert!(s.log().iter().any(|l| found(l, "Failed to save.*auto-redeem left unchanged")));
}

// ── session-titles ──

const SID: &str = "7fc09547-5aee-43e7-ac7d-a48246fb367a";

/// A projects directory as Claude Code lays one out, with a rename sidecar or a transcript of noise.
fn projects(title: Option<&str>) -> TempDir {
    let dir = TempDir::new();
    let project = dir.path().join("-Volumes-Code-District-district");
    std::fs::create_dir_all(&project).unwrap();
    match title {
        Some(title) => {
            std::fs::create_dir_all(project.join(SID)).unwrap();
            let sidecar = json!({"customTitle": title}).to_string();
            std::fs::write(project.join(SID).join("custom-title.json"), sidecar).unwrap();
        }
        None => {
            let noise = json!({"type": "user", "message": {"content": "x".repeat(50)}}).to_string();
            std::fs::write(project.join(format!("{SID}.jsonl")), format!("{noise}\n")).unwrap();
        }
    }
    dir
}

fn titled_screen(titles: Option<SessionTitles>) -> Screen {
    screen_with(manager(&[oauth("a@b.c")]), base_config(), |o| o.session_titles = titles)
}

async fn resolved(dir: &TempDir) -> SessionTitles {
    let titles = SessionTitles::new(&json!({"enabled": true, "projectsDir": dir.path().to_str()}));
    titles.resolve(SID, now()).await;
    titles
}

/// A request in flight, routed to `a@b.c`.
fn in_flight(s: &Screen, id: u64, path: &str, session: Option<&str>) {
    let info = ActivityInfo { session_id: session.map(str::to_string), ..request("POST", path) };
    s.on_request_start(id, &info);
    s.on_request_routed(id, &ActivityInfo { account: Some("a@b.c".into()), ..Default::default() });
}

fn activity_row(s: &Screen, needle: &str) -> String {
    found_row(&s.lines(100, 40), needle)
}

fn column_before_post(row: &str) -> usize {
    display_width(&row[..row.find(" POST ").unwrap()])
}

// js: session-titles.test.js:334
#[tokio::test(flavor = "local")]
async fn a_request_in_flight_shows_the_title_instead_of_the_id() {
    let dir = projects(Some("adv-review-rewrite"));
    let s = titled_screen(Some(resolved(&dir).await));
    in_flight(&s, 1, "/v1/messages", Some(SID));
    let row = activity_row(&s, "/v1/messages");
    assert!(row.contains("adv-review-rewrite") && !row.contains("7fc095"), "{row}");
}

// js: session-titles.test.js:346
#[tokio::test(flavor = "local")]
async fn a_session_with_no_known_title_keeps_its_id() {
    let dir = projects(None);
    let s = titled_screen(Some(resolved(&dir).await));
    in_flight(&s, 1, "/v1/messages", Some(SID));
    assert!(activity_row(&s, "/v1/messages").contains("7fc095"));
}

// js: session-titles.test.js:356
#[tokio::test(flavor = "local")]
async fn the_session_column_is_a_fixed_width() {
    let dir = projects(Some("adv-review-rewrite-that-runs-long"));
    let s = titled_screen(Some(resolved(&dir).await));
    in_flight(&s, 1, "/v1/messages", Some(SID));
    in_flight(&s, 2, "/v1/count_tokens", None);
    let (named, anonymous) = (activity_row(&s, "/v1/messages"), activity_row(&s, "/v1/count_tokens"));
    assert_eq!(column_before_post(&named), column_before_post(&anonymous));
}

// js: session-titles.test.js:369
#[tokio::test(flavor = "local")]
async fn a_cjk_title_takes_the_same_columns() {
    let dir = projects(Some("日本語のセッション名です"));
    let s = titled_screen(Some(resolved(&dir).await));
    in_flight(&s, 1, "/v1/messages", Some(SID));
    in_flight(&s, 2, "/v1/count_tokens", None);
    let (named, anonymous) = (activity_row(&s, "/v1/messages"), activity_row(&s, "/v1/count_tokens"));
    assert!(named.contains("日本語のセッション ") && !named.contains('名'), "{named}");
    assert_eq!(column_before_post(&named), column_before_post(&anonymous));
}

fn end_info() -> ActivityInfo {
    ActivityInfo {
        account: Some("a@b.c".into()),
        status: Some(200),
        session_id: Some(SID.into()),
        ..request("POST", "/v1/messages")
    }
}

// js: session-titles.test.js:385
#[tokio::test(flavor = "local")]
async fn a_completed_request_is_logged_under_its_title() {
    let dir = projects(Some("emmy-merge"));
    let s = titled_screen(Some(resolved(&dir).await));
    s.on_request_end(1, &end_info());
    assert!(s.log()[0].contains("emmy-merge"));
}

// js: session-titles.test.js:394
#[tokio::test(flavor = "local")]
async fn the_screen_draws_without_a_titles_store() {
    let s = titled_screen(None);
    in_flight(&s, 1, "/v1/messages", Some(SID));
    assert!(activity_row(&s, "/v1/messages").contains("7fc095"));
}

// js: session-titles.test.js:405
#[tokio::test(flavor = "local")]
async fn attach_mode_names_its_messages_from_the_same_titles() {
    let dir = projects(Some("emmy-merge"));
    let config = json!({"proxy": {"port": 1},
        "sessionTitles": {"enabled": true, "width": 16, "projectsDir": dir.path().to_str()}});
    let control = Rc::new(crate::tui_remote::RemoteControl::new(1, Some("k".into())));
    let term = FakeTerminal::new(100, 40);
    let attach =
        crate::tui::attach::create_attach_session(control, crate::config::live(config), Rc::new(|| {}), None, |o| {
            o.terminal = Some(term)
        });
    let tui = attach.tui.clone();
    tui.o.session_titles.as_ref().unwrap().resolve(SID, now()).await;
    tui.on_request_end(1, &end_info());
    let line = plain(&tui.log.borrow()[0].msg);
    assert!(line.contains("emmy-merge"), "{line}");
}

fn titles_settings(enabled: bool) -> (Screen, SessionTitles) {
    let mut config = base_config();
    config["sessionTitles"] = json!({"enabled": enabled, "width": 18, "projectsDir": "/nonexistent-projects"});
    let titles = SessionTitles::new(&config["sessionTitles"]);
    let store = titles.clone();
    (screen_with(manager(&[oauth("a")]), config, |o| o.session_titles = Some(store)), titles)
}

fn titles_value(s: &Screen) -> String {
    plain(&settings_field(s, "sessionTitles").value)
}

// js: session-titles.test.js:448
#[test]
fn the_session_titles_row_reports_the_state_in_force() {
    assert!(titles_value(&titles_settings(true).0).contains("on"));
    assert!(titles_value(&titles_settings(false).0).contains("off"));
}

// js: session-titles.test.js:453
#[tokio::test(flavor = "local")]
async fn toggling_stops_the_lookups_without_a_restart() {
    let (s, titles) = titles_settings(true);
    press(&s, settings_field(&s, "sessionTitles").right).await;
    assert!(!titles.enabled());
    assert!(titles_value(&s).contains("off"));
}

// js: session-titles.test.js:460
#[tokio::test(flavor = "local")]
async fn toggling_persists_the_change() {
    let (s, _) = titles_settings(true);
    press(&s, settings_field(&s, "sessionTitles").right).await;
    assert_eq!(s.saved.borrow().last().unwrap()["sessionTitles"]["enabled"], false);
}

// js: session-titles.test.js:466
#[tokio::test(flavor = "local")]
async fn toggling_back_turns_the_lookups_on_again() {
    let (s, titles) = titles_settings(false);
    press(&s, settings_field(&s, "sessionTitles").enter).await;
    assert!(titles.enabled());
    assert!(titles_value(&s).contains("on"));
}

// js: session-titles.test.js:473
#[tokio::test(flavor = "local")]
async fn the_toggle_keeps_the_width_and_directory() {
    let (s, titles) = titles_settings(true);
    s.config.borrow_mut()["sessionTitles"]["width"] = 24.into();
    press(&s, settings_field(&s, "sessionTitles").right).await;
    press(&s, settings_field(&s, "sessionTitles").right).await;
    assert!(titles.enabled());
    assert_eq!(titles.width(), 24);
    assert_eq!(titles.projects_dir().unwrap().to_str(), Some("/nonexistent-projects"));
    let saved = s.saved.borrow().last().unwrap()["sessionTitles"].clone();
    assert_eq!(saved, json!({"enabled": true, "width": 24, "projectsDir": "/nonexistent-projects"}));
}

// ── tui-credit-row ──

const ADMIN_KEY: &str = "sk-ant-admin01-tui-test-secret-0123456789"; // gitleaks:allow

fn anchor_date() -> String {
    crate::js::date::iso_string(now() - 10.0 * DAY)[..10].to_string()
}

/// The fleet of the credit rows, its cost reports already polled.
async fn credit_fleet(subscriptions: bool) -> Rc<AccountManager> {
    let key = |name: &str, i: usize, credit: Value| json!({"name": name, "type": "apikey", "apiKey": format!("k{i}"), "credit": credit});
    let credit = |amount: u32, admin: Option<String>| {
        let mut setting = json!({"amount": amount, "cycleStart": anchor_date()});
        if let Some(admin) = admin {
            setting["adminKey"] = admin.into();
        }
        setting
    };
    let mut entries = Vec::new();
    if subscriptions {
        entries.push(oauth("alice.subscription@example.com"));
        entries.push(oauth("bob.subscription@example.com"));
    }
    entries.push(key("credit-local@example.com", 1, credit(200, None)));
    let mut admin = key("credit-admin@example.com", 2, credit(200, Some(ADMIN_KEY.into())));
    admin["disabled"] = true.into();
    entries.push(admin);
    entries.push(key("credit-unread@example.com", 3, credit(100, Some(format!("{ADMIN_KEY}-b")))));
    entries.push(key("credit-over@example.com", 4, credit(100, Some(format!("{ADMIN_KEY}-c")))));
    entries.push(json!({"name": "plain-key@example.com", "type": "apikey", "apiKey": "k5"}));
    let mut routed = key("credit-routed@example.com", 6, credit(200, None));
    routed["routing"] = "http://127.0.0.1:8080".into();
    entries.push(routed);
    let _quiet = crate::console::capture();
    let am = manager(&entries);
    for (i, account) in am.list().iter().enumerate() {
        let patch = if account.with(|a| a.kind == "oauth") {
            json!({"unified5h": 0.4, "unified5hReset": now() + 4.0 * HOUR, "unified7d": 0.3,
                "unified7dReset": now() + 3.0 * DAY, "unified7dFable": 0.2, "unified7dFableReset": now() + 3.0 * DAY})
        } else {
            json!({"tokensLimit": 1_000_000, "tokensRemaining": 600_000, "requestsLimit": 1000,
                "requestsRemaining": 700, "resetsAt": crate::js::date::iso_string(now() + 60_000.0)})
        };
        quota(&am, i as i64, patch);
    }
    let by_name = |name: &str| am.list().into_iter().find(|a| a.name() == name).unwrap();
    let local = by_name("credit-local@example.com").index();
    let used = json!({"input_tokens": 2_000_000, "output_tokens": 500_000, "cache_read_input_tokens": 9_000_000});
    am.record_token_usage(local, None, Some("claude-opus-5-5"), &used);
    am.record_token_usage(local, None, Some("claude-unknown-1"), &json!({"input_tokens": 10}));

    let source = am.clone();
    let options = CreditMonitorOptions {
        log: Rc::new(|_| {}),
        fetch_spend: Rc::new(|request| {
            let failure =
                |kind, status: Option<u16>, message: &str| SpendFailure { kind, status, message: message.into() };
            let answer = if request.admin_key == ADMIN_KEY {
                Ok(SpendReading { spent_minor: 4567.8, buckets: 5, pages: 1 })
            } else if request.admin_key.ends_with("-c") {
                Err(failure(FailureKind::Credential, Some(401), "Admin API key rejected (HTTP 401)"))
            } else {
                Err(failure(FailureKind::Network, None, "unreached"))
            };
            Box::pin(async move { answer })
        }),
        ..CreditMonitorOptions::default()
    };
    let monitor = CreditMonitor::new(Rc::new(move || source.list()), options);
    monitor.poll(&by_name("credit-admin@example.com")).await;
    monitor.poll(&by_name("credit-over@example.com")).await;
    // An earlier good reading past the amount, then the failure above: a long tag.
    by_name("credit-over@example.com").update(|a| {
        let start = a.credit_state["admin"]["cycleStart"].clone();
        a.credit_state["admin"]["reading"] =
            json!({"spentMinor": 1_244_567, "at": now() - 600_000.0, "cycleStart": start});
    });
    am
}

const CREDIT_WIDTHS: [usize; 9] = [60, 70, 76, 80, 86, 100, 120, 160, 220];

fn credit_rows(s: &Screen, width: usize) -> Vec<String> {
    s.draw_rows_raw(width, 60)
}

fn widest_plain(rows: &[String]) -> usize {
    rows.iter().map(|r| crate::js::utf16_len(&plain(r))).max().unwrap_or(0)
}

// js: tui-credit-row.test.js:91
#[tokio::test(flavor = "local")]
async fn no_row_overflows_with_credit_rows_in_the_fleet() {
    for subscriptions in [true, false] {
        let s = screen(credit_fleet(subscriptions).await);
        for w in CREDIT_WIDTHS {
            let rows = credit_rows(&s, w);
            assert!(rows.len() >= 5, "W={w}: {} rows", rows.len());
            assert!(widest_plain(&rows) <= w, "W={w}: {} columns", widest_plain(&rows));
        }
    }
}

fn find_row(rows: &[String], name: &str) -> String {
    rows.iter().map(|r| plain(r)).find(|r| r.contains(&name[..12])).unwrap()
}

// js: tui-credit-row.test.js:101
#[tokio::test(flavor = "local")]
async fn a_wide_row_draws_the_cr_bar_and_the_amount_left_and_the_tag_outlives_the_bar() {
    let s = screen(credit_fleet(true).await);
    let wide = credit_rows(&s, 220);
    let expect = |name: &str, pattern: &str| {
        let row = find_row(&wide, name);
        assert!(found(&row, pattern), "{pattern}: {row}");
    };
    expect("credit-local@example.com", r"Tok .*Req .*Cr .*~\$\d+\.\d\d left\?");
    expect("credit-admin@example.com", r"Cr .*\$154\.32 left");
    expect("credit-unread@example.com", r"Cr .*cr \?");
    expect("credit-over@example.com", r"Cr .*\$12,345\.67 over!");
    assert!(!found(&find_row(&wide, "plain-key@example.com"), "Cr |left"));
    let narrow = credit_rows(&s, 76);
    let row = find_row(&narrow, "credit-admin@example.com");
    assert!(!row.contains("Cr ") && row.contains("$154.32 left"), "{row}");
    expect("credit-routed@example.com", r"~\$200\.00 left +via http://127\.0\.0\.1:8080");
    let tight = find_row(&credit_rows(&s, 80), "credit-routed@example.com");
    assert!(tight.contains("~$200.00 left") && !tight.contains("via "), "{tight}");
}

fn status_of(am: &Rc<AccountManager>) -> Value {
    crate::js::parse(&crate::js::stringify(&am.get_status(false))).unwrap()
}

// js: tui-credit-row.test.js:120
#[tokio::test(flavor = "local")]
async fn attach_mode_draws_the_same_credit_off_the_payload_and_fits() {
    let am = credit_fleet(true).await;
    let attached = screen_with(remote(&status_of(&am)), base_config(), |o| o.remote = true);
    for w in CREDIT_WIDTHS {
        let rows = credit_rows(&attached, w);
        assert!(widest_plain(&rows) <= w, "W={w}: {} columns", widest_plain(&rows));
    }
    let pattern = regex_lite::Regex::new(r"(~?\$[\d,.]+ (left|over)[^ ]*|cr \?)").unwrap();
    let tags = |rows: Vec<String>| -> Vec<Option<String>> {
        rows.iter().map(|r| pattern.find(&plain(r)).map(|m| m.as_str().to_string())).collect()
    };
    let local = tags(credit_rows(&screen(am), 220));
    assert_eq!(tags(credit_rows(&attached, 220)), local);
    assert!(local.iter().flatten().count() >= 4);
}

// js: tui-credit-row.test.js:135
#[tokio::test(flavor = "local")]
async fn a_hostile_credit_payload_cannot_put_an_escape_into_the_attached_row() {
    let am = credit_fleet(false).await;
    let mut status = status_of(&am);
    let row = status["accounts"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|a| a["credit"]["source"] == "admin" && !a["credit"]["spentMinor"].is_null())
        .unwrap();
    row["credit"]["currency"] = "\x1b]0;owned\x07EUR".into();
    row["credit"]["error"] = json!({"kind": "credential\x1b[2J", "status": "x", "message": "\x1b[31mred"});
    row["credit"]["remainingMinor"] = "lots".into();
    let attached = screen_with(remote(&status), base_config(), |o| o.remote = true);
    for r in credit_rows(&attached, 160) {
        assert!(!plain(&r).contains('\x1b'), "{:?}", plain(&r));
    }
}
