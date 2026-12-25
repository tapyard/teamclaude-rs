//! `tui-bar.test.js`, the cases that draw a row.

use serde_json::{Value, json};

use super::*;

/// The one account row of a fleet of one, with its colours, at 100 columns.
fn render_row(patch: Value, config: Value) -> String {
    let am = manager(&[oauth("acct@example.com")]);
    quota(&am, 0, patch);
    let mut base = base_config();
    for (k, v) in config.as_object().into_iter().flatten() {
        base[k] = v.clone();
    }
    screen_with(am, base, |_| {}).draw_rows_raw(100, 40).pop().unwrap()
}

/// The SGR parameters of the bar drawn after `label`.
fn fill_after(row: &str, label: &str) -> String {
    let rest = &row[row.find(label).unwrap() + label.len()..];
    let from = rest.find("\x1b[").unwrap() + 2;
    let to = from + rest[from..].find('m').unwrap();
    rest[from..to].to_string()
}

// js: tui-bar.test.js:193
#[test]
fn the_row_carries_the_percentage_on_every_bar_only_when_the_switch_is_on() {
    let _clock = frozen();
    let patch = json!({
        "unified5h": 0.42, "unified5hReset": NOW + 2.5 * HOUR,
        "unified7d": 0.31, "unified7dReset": NOW + 3.0 * DAY,
        "unified7dSonnet": 0.22, "unified7dSonnetReset": NOW + 3.0 * DAY,
        "unified7dFable": 0.11, "unified7dFableReset": NOW + 3.0 * DAY,
    });
    assert!(plain(&render_row(patch.clone(), json!({"quotaBarPercent": true}))).contains("31% · 3d"));
    let off = plain(&render_row(patch.clone(), json!({})));
    assert!(!off.contains('%'), "{off}");
    assert!(!plain(&render_row(patch, json!({"quotaBarPercent": false}))).contains('%'));
    assert!(off.contains("2h30m"));
}

// js: tui-bar.test.js:209
#[test]
fn a_spent_session_bucket_renders_red_on_the_row() {
    let _clock = frozen();
    let row = |used: f64| {
        let patch = json!({"unified5h": used, "unified5hReset": NOW + 60_000.0,
            "unified7d": 0.3, "unified7dReset": NOW + 3.0 * DAY});
        render_row(patch, json!({}))
    };
    assert!(row(0.99).contains("\x1b[41;97m"));
    assert!(!row(0.97).contains("\x1b[41;97m"));
}

// js: tui-bar.test.js:233
#[test]
fn the_session_bar_is_paced_against_five_hours() {
    let _clock = frozen();
    let row = render_row(
        json!({"unified5h": 0.5, "unified5hReset": NOW + 4.0 * HOUR,
            "unified7d": 0.3, "unified7dReset": NOW + 3.0 * DAY}),
        json!({}),
    );
    assert_eq!(fill_after(&row, "Ses "), "41;97");
}

// js: tui-bar.test.js:244
#[test]
fn the_weekly_bar_is_paced_against_seven_days() {
    let _clock = frozen();
    let row = render_row(
        json!({"unified5h": 0.05, "unified5hReset": NOW + 4.0 * HOUR,
            "unified7d": 0.1, "unified7dReset": NOW + 6.0 * DAY}),
        json!({}),
    );
    assert_eq!(fill_after(&row, "Wk  "), "42;30");
}

// js: tui-bar.test.js:255
#[test]
fn the_family_weekly_bars_are_paced_against_seven_days_too() {
    let _clock = frozen();
    let row = render_row(
        json!({"unified5h": 0.05, "unified5hReset": NOW + 4.0 * HOUR,
            "unified7d": 0.1, "unified7dReset": NOW + 6.0 * DAY,
            "unified7dSonnet": 0.1, "unified7dSonnetReset": NOW + 6.0 * DAY,
            "unified7dFable": 0.1, "unified7dFableReset": NOW + 6.0 * DAY}),
        json!({}),
    );
    assert_eq!(fill_after(&row, "S7  "), "42;30");
    assert_eq!(fill_after(&row, "F7  "), "42;30");
}

// js: tui-bar.test.js:274
#[test]
fn an_expired_session_window_is_cleared_before_the_row_is_drawn() {
    let _clock = frozen();
    let row = render_row(
        json!({"unified5h": 0.95, "unified5hReset": NOW - 60_000.0,
            "unified7d": 0.3, "unified7dReset": NOW + 3.0 * DAY}),
        json!({}),
    );
    assert_eq!(fill_after(&row, "Ses "), "100");
    assert!(!row.contains("95%"));
}

// js: tui-bar.test.js:325
#[test]
fn an_elapsed_window_falls_back_to_the_raw_scale() {
    let _clock = frozen();
    let am = remote(&json!({
        "currentAccount": "acct@example.com", "switchThreshold": 0.98, "routes": [],
        "sessions": {"active": 0, "known": 0, "perAccount": {}},
        "accounts": [{"name": "acct@example.com", "type": "oauth", "status": "active", "usage": {}, "quota": {
            "unified5h": 0.95, "unified5hReset": NOW - 60_000.0,
            "unified7d": 0.30, "unified7dReset": NOW + 3.0 * DAY}}],
    }));
    let row = screen_with(am, base_config(), |o| o.remote = true).draw_rows_raw(100, 40).pop().unwrap();
    assert_eq!(fill_after(&row, "Ses "), "41;97");
    assert!(row.contains("95%"));
}

fn backend_entry() -> Value {
    json!({"name": "kimi", "type": "apikey", "apiKey": "k", "upstream": "https://api.kimi.com/coding"})
}

fn window(utilization: f64, ahead: f64) -> Value {
    json!({"utilization": utilization, "resetAt": NOW + ahead})
}

fn five_hour() -> Value {
    window(0.13, 2.0 * HOUR)
}

fn weekly() -> Value {
    window(0.03, 3.0 * DAY)
}

fn monthly() -> Value {
    window(0.05, 20.0 * DAY)
}

fn plan(windows: Value) -> Value {
    json!({"label": "Plan", "text": "x", "utilization": 0.13, "at": NOW, "windows": windows})
}

fn full_plan() -> Value {
    plan(json!({"fiveHour": five_hour(), "weekly": weekly(), "monthly": monthly()}))
}

/// `(row, bar width)` of a fleet of one backend account.
fn backend_row(backend: Value, percent: bool, width: usize) -> (String, usize) {
    let am = manager(&[backend_entry()]);
    quota(&am, 0, json!({"backend": backend}));
    let mut config = base_config();
    config["quotaBarPercent"] = percent.into();
    let s = screen_with(am, config, |_| {});
    let row = s.draw_rows_raw(width, 40).pop().unwrap();
    let rows = s.am.rows();
    let layout = s.list_layout(&rows, &[0], width, None, false);
    (row, layout.budgets.values().next().unwrap().bw)
}

fn drawn(backend: Value) -> String {
    backend_row(backend, true, 140).0
}

fn found(text: &str, pattern: &str) -> bool {
    regex_lite::Regex::new(pattern).unwrap().is_match(text)
}

// js: tui-bar.test.js:378
#[test]
fn a_backend_account_draws_its_probed_windows_as_ses_wk_mon_bars() {
    let _clock = frozen();
    let row = plain(&drawn(full_plan()));
    assert!(row.contains("Ses") && row.contains("13%"), "{row}");
    assert!(found(&row, "Wk.*3%") && found(&row, "Mon.*5%"), "{row}");
    assert!(!found(&row, "Tok|Req"));
}

// js: tui-bar.test.js:387
#[test]
fn a_backend_account_without_a_monthly_window_draws_no_mon_bar() {
    let _clock = frozen();
    let row = plain(&drawn(plan(json!({"fiveHour": five_hour(), "weekly": weekly()}))));
    assert!(!row.contains("Mon"));
    assert!(found(&row, "Ses.*13%"));
}

// js: tui-bar.test.js:394
#[test]
fn a_monthly_window_in_the_wk_slot_does_not_redden() {
    let _clock = frozen();
    let raw = drawn(plan(json!({"fiveHour": five_hour(), "monthly": window(0.99, 60_000.0)})));
    assert!(plain(&raw).contains("Mon"));
    assert!(!raw[raw.find("Mon").unwrap()..].contains("\x1b[41;97m"));
}

// js: tui-bar.test.js:403
#[test]
fn a_backend_with_no_weekly_window_draws_its_monthly_one_in_the_wk_slot() {
    let _clock = frozen();
    let row = plain(&drawn(plan(json!({"fiveHour": five_hour(), "monthly": monthly()}))));
    assert!(!row.contains("Wk"), "{row}");
    assert!(found(&row, "Mon.*5%") && found(&row, "Ses.*13%"));
}

// js: tui-bar.test.js:412
#[test]
fn a_balance_only_backend_reading_keeps_the_metered_row_shape() {
    let _clock = frozen();
    let row = plain(&drawn(json!({"label": "Balance", "text": "$25.81", "utilization": null, "at": NOW})));
    assert!(!found(&row, "Ses|Mon"));
    assert!(found(&row, "Tok.*Req"), "{row}");
}

// js: tui-bar.test.js:421
#[test]
fn a_backend_monthly_bar_costs_claude_rows_nothing() {
    let _clock = frozen();
    let build = |with_backend: bool| {
        let mut entries = vec![oauth("max@example.com")];
        if with_backend {
            entries.push(backend_entry());
        }
        let am = manager(&entries);
        quota(
            &am,
            0,
            json!({"unified5h": 0.42, "unified5hReset": NOW + 2.5 * HOUR,
                "unified7d": 0.31, "unified7dReset": NOW + 3.0 * DAY,
                "unified7dSonnet": 0.22, "unified7dSonnetReset": NOW + 3.0 * DAY,
                "unified7dFable": 0.11, "unified7dFableReset": NOW + 3.0 * DAY}),
        );
        if with_backend {
            quota(&am, 1, json!({"backend": full_plan()}));
        }
        let mut config = base_config();
        config["quotaBarPercent"] = true.into();
        let s = screen_with(am, config, |_| {});
        let row = s.draw_rows_raw(80, 40).remove(0);
        let rows = s.am.rows();
        let order: Vec<usize> = (0..rows.len()).collect();
        let layout = s.list_layout(&rows, &order, 80, None, false);
        (row, layout.budgets[&crate::tui::columns::row_category(&rows[0])].bw)
    };
    let (_, alone) = build(false);
    let (claude_row, shared) = build(true);
    assert!(claude_row.contains("S7") && claude_row.contains("F7"), "{claude_row}");
    assert_eq!(shared, alone);
}

// js: tui-bar.test.js:471
#[test]
fn the_mon_bar_honours_the_family_budget_the_layout_granted() {
    let _clock = frozen();
    let am = manager(&[backend_entry()]);
    quota(&am, 0, json!({"backend": full_plan()}));
    let mut config = base_config();
    config["quotaBarPercent"] = true.into();
    let s = screen_with(am, config, |_| {});
    let without = plain(&s.row_direct(0, 10, true, false, 12));
    assert!(!without.contains("Mon"));
    assert!(found(&without, "Ses.*13%.*Wk.*3%"), "{without}");
    assert!(found(&plain(&s.row_direct(0, 10, true, true, 12)), "Mon.*5%"));
}

// js: tui-bar.test.js:490
#[test]
fn an_expired_monthly_window_reserves_no_mon_column() {
    let _clock = frozen();
    let bw = |windows: Value| backend_row(plan(windows), true, 100).1;
    let without = bw(json!({"fiveHour": five_hour(), "weekly": weekly()}));
    let expired = bw(json!({"fiveHour": five_hour(), "weekly": weekly(), "monthly": window(0.05, -1000.0)}));
    let live = bw(json!({"fiveHour": five_hour(), "weekly": weekly(), "monthly": monthly()}));
    assert_eq!(expired, without);
    assert!(live < without);
}

// js: tui-bar.test.js:499
#[test]
fn a_bar_slot_filled_from_a_backend_window_never_reddens_beside_a_unified_one() {
    let _clock = frozen();
    let am = manager(&[backend_entry()]);
    quota(&am, 0, json!({"unified7d": 0.3, "unified7dReset": NOW + 3.0 * DAY}));
    quota(
        &am,
        0,
        json!({"backend": {"label": "Plan", "text": "x", "utilization": 0.99, "at": NOW,
        "windows": {"fiveHour": window(0.99, 60_000.0)}}}),
    );
    let mut config = base_config();
    config["quotaBarPercent"] = true.into();
    let raw = screen_with(am, config, |_| {}).row_direct(0, 12, true, true, 12);
    let after_ses = &raw[raw.find("Ses").unwrap()..];
    let before_wk = &after_ses[..after_ses.find("Wk").unwrap()];
    assert!(!before_wk.contains("\x1b[41;97m"), "{before_wk:?}");
}

// js: tui-bar.test.js:518
#[test]
fn an_expired_backend_window_is_not_drawn_as_current() {
    let _clock = frozen();
    let row = plain(&drawn(plan(json!({"fiveHour": window(0.95, -1000.0), "weekly": weekly()}))));
    assert!(!row.contains("95%"), "{row}");
    assert!(row.contains("3%"));
}

// js: tui-bar.test.js:528
#[test]
fn backend_bars_never_redden_at_a_threshold() {
    let _clock = frozen();
    let raw = drawn(plan(json!({"fiveHour": window(0.99, 60_000.0)})));
    assert!(!raw.contains("\x1b[41;97m"));
    assert!(plain(&raw).contains("99%"));
}

// js: tui-bar.test.js:534
#[test]
fn the_percentage_switch_covers_the_backend_bars_too() {
    let _clock = frozen();
    assert!(plain(&drawn(full_plan())).contains("13%"));
    assert!(!plain(&backend_row(full_plan(), false, 140).0).contains('%'));
}
