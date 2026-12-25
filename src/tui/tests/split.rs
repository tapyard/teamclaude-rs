//! `tui-split-panes`.

use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::account_manager::AccountManager;
use crate::tui::{Mode, SelAction};

const GUTTER: &str = " │ ";

fn fill(am: &Rc<AccountManager>) {
    for (i, account) in am.list().iter().enumerate() {
        let (kind, is_codex) = account.with(|a| (a.kind.clone(), a.provider == crate::provider::Provider::Codex));
        let i = i as i64;
        if kind == "apikey" {
            let resets = crate::js::date::iso_string(now() + HOUR);
            quota(
                am,
                i,
                json!({"tokensLimit": 1000, "tokensRemaining": 600, "requestsLimit": 100,
                "requestsRemaining": 70, "resetsAt": resets}),
            );
            continue;
        }
        quota(
            am,
            i,
            json!({"unified5h": 0.2, "unified5hReset": now() + 3.0 * HOUR,
            "unified7d": 0.3 + i as f64 / 20.0, "unified7dReset": now() + (i + 1) as f64 * DAY}),
        );
        if !is_codex {
            quota(am, i, json!({"unified7dFable": 0.4, "unified7dFableReset": now() + 2.0 * DAY}));
        }
    }
}

fn fleet_routed(entries: &[Value], routes: Value) -> Rc<AccountManager> {
    let am = manager_routed(entries, routes);
    fill(&am);
    am
}

fn fleet(entries: &[Value]) -> Rc<AccountManager> {
    fleet_routed(entries, json!([]))
}

/// What one row was drawn as, and against what budget.
struct Row {
    idx: usize,
    pane: bool,
    width: usize,
    name_w: usize,
    bw: usize,
    text: String,
}

struct Drawn {
    lines: Vec<String>,
    s: Screen,
}

fn screen_at_config(am: impl Into<crate::tui::Pool>, width: usize, extra: Value, attached: bool) -> Drawn {
    let mut config = base_config();
    for (k, v) in extra.as_object().into_iter().flatten() {
        config[k] = v.clone();
    }
    let s = screen_with(am, config, |o| o.remote = attached);
    let lines = s.lines(width, 40);
    Drawn { lines, s }
}

fn drawn(am: &Rc<AccountManager>, width: usize) -> Drawn {
    screen_at_config(am.clone(), width, json!({}), false)
}

/// The rows as composed, with the layout each was drawn against, as `draw` computes it.
fn rows_of(d: &Drawn, width: usize) -> Vec<Row> {
    let tui = &d.s;
    let rows = tui.am.rows();
    let order = tui.display_order(&rows);
    let groups = {
        let mut groups: Vec<(crate::provider::Provider, Vec<usize>)> = Vec::new();
        for i in &order {
            let provider = crate::provider::provider_of(&rows[*i]);
            match groups.iter_mut().find(|g| g.0 == provider) {
                Some(group) => group.1.push(*i),
                None => groups.push((provider, vec![*i])),
            }
        }
        groups
    };
    let split = if groups.len() == 2 { tui.split_layout(&rows, &groups[0], &groups[1], width) } else { None };
    let current = tui.current_rows(&rows);
    let ui = tui.ui.borrow();
    let mut out = Vec::new();
    let mut draw = |layout: &crate::tui::render::Layout, indices: &[usize]| {
        for i in indices {
            let budget = &layout.budgets[&crate::tui::columns::row_category(&rows[*i])];
            out.push(Row {
                idx: *i,
                pane: layout.compact,
                width: layout.width,
                name_w: layout.name_w,
                bw: budget.bw,
                text: plain(&tui.render_row(&ui, &rows, *i, layout, &current)),
            });
        }
    };
    match split {
        Some(split) => {
            draw(&split.left, &groups[0].1);
            draw(&split.right, &groups[1].1);
        }
        None => draw(&tui.list_layout(&rows, &order, width, None, false), &order),
    }
    out
}

fn list_lines(lines: &[String]) -> &[String] {
    let end = lines.iter().position(|l| l.starts_with(" Activity") || l.starts_with(" Messages")).unwrap();
    &lines[2..end]
}

fn account_rows(lines: &[String]) -> Vec<String> {
    list_lines(lines)[1..].iter().filter(|l| !l.trim().is_empty()).cloned().collect()
}

fn halves(row: &str) -> (String, String) {
    match row.split_once(GUTTER) {
        Some((left, right)) => (left.to_string(), right.to_string()),
        None => (row.to_string(), String::new()),
    }
}

/// The non-blank halves of one side.
fn side(d: &Drawn, pane: usize) -> Vec<String> {
    account_rows(&d.lines)
        .iter()
        .map(|r| {
            let (l, right) = halves(r);
            if pane == 0 { l } else { right }
        })
        .filter(|r| !r.trim().is_empty())
        .collect()
}

fn found(text: &str, pattern: &str) -> bool {
    regex_lite::Regex::new(pattern).unwrap().is_match(text)
}

fn matches(text: &str, pattern: &str) {
    assert!(found(text, pattern), "{pattern} not in {text:?}");
}

fn current_names(rows: &[String]) -> Vec<String> {
    let pattern = regex_lite::Regex::new(r"►\s+(\S+@\S+)").unwrap();
    rows.iter().filter_map(|r| Some(pattern.captures(r)?.get(1)?.as_str().to_string())).collect()
}

fn mixed_pair() -> Rc<AccountManager> {
    fleet(&[oauth("a@x.com"), oauth("b@x.com"), codex("k1@x.com"), codex("k2@x.com")])
}

// js: tui-split-panes.test.js:78
#[test]
fn a_mixed_pool_at_a_wide_terminal_is_two_panes() {
    let _clock = frozen();
    let am = fleet(&[oauth("a@x.com"), oauth("b@x.com"), oauth("c@x.com"), codex("k1@x.com"), codex("k2@x.com")]);
    let d = drawn(&am, 160);
    matches(&list_lines(&d.lines)[0], r"^ Anthropic ─+ │  Codex ─+\s*$");
    let rows = account_rows(&d.lines);
    assert_eq!(rows.len(), 3);
    let (left, right) = halves(&rows[0]);
    matches(&left, r"a@x\.com +active +Ses .*Wk .*F7");
    matches(&right, r"k1@x\.com +active +Ses .*Wk ");
    assert!(!right.contains("F7"));
    assert!(rows[2].contains("c@x.com"));
    assert_eq!(halves(&rows[2]).1.trim(), "");
}

fn column_of(line: &str, needle: &str) -> Option<usize> {
    line.find(needle).map(|at| line[..at].chars().count())
}

// js: tui-split-panes.test.js:92
#[test]
fn every_row_puts_the_gutter_in_the_column_of_the_title_line() {
    let _clock = frozen();
    let am = fleet(&[oauth("a-long-name@example.com"), oauth("b@x.com"), codex("k1@x.com")]);
    for width in [140, 170, 240] {
        let d = drawn(&am, width);
        let list: Vec<&String> = list_lines(&d.lines).iter().filter(|l| !l.trim().is_empty()).collect();
        let at = column_of(list[0], GUTTER).expect("splits");
        for line in &list {
            assert_eq!(column_of(line, GUTTER), Some(at), "W={width}: {line}");
        }
    }
}

// js: tui-split-panes.test.js:103
#[test]
fn the_split_costs_no_height() {
    let _clock = frozen();
    let activity = |am: Rc<AccountManager>| drawn(&am, 160).lines.iter().position(|l| l.starts_with(" Activity"));
    assert_eq!(activity(fleet(&[oauth("a@x.com"), codex("k1@x.com")])), activity(fleet(&[oauth("a@x.com")])));
}

// js: tui-split-panes.test.js:111
#[test]
fn it_splits_only_when_both_panes_draw_every_bar() {
    let _clock = frozen();
    let am = mixed_pair();
    quota(&am, 1, json!({"unified7dFable": 0.995}));
    let mut first = None;
    for width in 100..=200 {
        let d = drawn(&am, width);
        if !list_lines(&d.lines)[0].contains('│') {
            assert_eq!(first, None, "W={width} went back to one column");
            continue;
        }
        first.get_or_insert(width);
        for row in rows_of(&d, width) {
            if row.idx < 2 {
                matches(&row.text, "F7|⊘F");
            }
            assert!(row.bw >= 8, "W={width}: {}", row.text);
        }
    }
    assert!(first.is_some_and(|w| w < 200));
}

// js: tui-split-panes.test.js:131
#[test]
fn no_row_outgrows_its_pane_or_the_terminal() {
    let _clock = frozen();
    let routes = json!([{"name": "fast", "match": ["claude-opus-*"],
        "accounts": ["a-long-name@example.com", "b@x.com"]}]);
    let entries = [
        oauth("a-long-name@example.com"),
        oauth("b@x.com"),
        apikey("key@x.com"),
        codex("k1-long-name@example.com"),
        codex("k2@x.com"),
    ];
    let am = fleet_routed(&entries, routes);
    quota(&am, 1, json!({"unified7dFable": 0.995, "spend": {"enabled": true, "usedMinor": 0}}));
    let mut paned = 0;
    for width in (60..=240).step_by(3) {
        let d = drawn(&am, width);
        let rows = rows_of(&d, width);
        for row in &rows {
            assert!(
                row.text.chars().count() <= row.width,
                "W={width}: {} > {}: {}",
                row.text.len(),
                row.width,
                row.text
            );
        }
        let mut widths: Vec<usize> = rows.iter().filter(|r| r.pane).map(|r| r.width).collect();
        if !widths.is_empty() {
            paned += 1;
            widths.sort_unstable();
            widths.dedup();
            assert!(widths.iter().sum::<usize>() <= width - 3, "W={width}: panes {widths:?}");
        }
    }
    assert!(paned > 0);
}

// js: tui-split-panes.test.js:155
#[test]
fn the_width_goes_to_whole_names_before_wider_bars() {
    let _clock = frozen();
    let am = fleet(&[
        oauth("someone.long@example.com"),
        oauth("another.long@example.com"),
        codex("someone.long@example.com"),
        codex("k2@x.com"),
    ]);
    quota(&am, 1, json!({"unified7dFable": 0.995}));
    for row in account_rows(&drawn(&am, 158).lines) {
        let (left, right) = halves(&row);
        for half in [left, right] {
            if !half.trim().is_empty() {
                matches(&half, r"(someone|another)\.long@example\.com|k2@x\.com");
            }
        }
    }
}

// js: tui-split-panes.test.js:172
#[test]
fn a_width_short_of_whole_names_on_both_sides_is_shared() {
    let _clock = frozen();
    let am = fleet(&[
        oauth("someone.long@example.com"),
        oauth("another.long@example.com"),
        codex("someone.longer.name@example.com"),
        codex("k2@x.com"),
    ]);
    quota(&am, 1, json!({"unified7dFable": 0.995}));
    let d = drawn(&am, 150);
    let rows = rows_of(&d, 150);
    let of = |idx: usize| rows.iter().find(|r| r.pane && r.idx == idx).expect("it splits");
    let (left, right) = (of(0), of(2));
    assert!(left.name_w < 24 && right.name_w < 31, "{} / {}", left.name_w, right.name_w);
    assert!(left.name_w > 12, "{}", left.name_w);
    assert!(right.name_w > 20, "{}", right.name_w);
}

// js: tui-split-panes.test.js:188
#[test]
fn past_the_width_both_panes_need_more_columns_change_nothing() {
    let _clock = frozen();
    let am = fleet(&[oauth("someone.long@example.com"), oauth("b@x.com"), codex("k1@x.com"), codex("k2@x.com")]);
    let panes = |d: &Drawn| list_lines(&d.lines).iter().map(|l| l.trim_end().to_string()).collect::<Vec<_>>();
    let wide = drawn(&am, 300);
    let ultra = drawn(&am, 660);
    let rows = rows_of(&ultra, 660);
    assert!(!rows.is_empty() && rows.iter().all(|r| r.pane));
    for row in &rows {
        assert_eq!(row.bw, 20, "{}", row.text);
    }
    assert_eq!(panes(&ultra), panes(&wide));
}

// js: tui-split-panes.test.js:201
#[test]
fn each_pane_marks_its_own_current_account() {
    let _clock = frozen();
    let am = mixed_pair();
    am.set_current_account(1);
    am.set_current_account(3);
    let d = drawn(&am, 160);
    assert_eq!(current_names(&side(&d, 0)), ["b@x.com"]);
    assert_eq!(current_names(&side(&d, 1)), ["k2@x.com"]);
}

// js: tui-split-panes.test.js:210
#[test]
fn an_api_key_account_sits_in_its_providers_pane() {
    let _clock = frozen();
    let routes = json!([{"name": "fast", "match": ["claude-opus-*"], "accounts": ["key@x.com"]}]);
    let am = fleet_routed(&[oauth("a@x.com"), apikey("key@x.com"), codex("k1@x.com")], routes);
    let rows = account_rows(&drawn(&am, 170).lines);
    let (left, right) = halves(&rows[1]);
    matches(&left, r"key@x\.com +active +Tok .*Req ");
    assert_eq!(right.trim(), "");
    matches(&halves(&rows[0]).1, r"^ {2}[► ] k1@x\.com");
}

// js: tui-split-panes.test.js:222
#[test]
fn a_narrow_terminal_keeps_one_column_grouped_by_provider() {
    let _clock = frozen();
    let am = fleet(&[codex("k1@x.com"), oauth("a@x.com"), oauth("b@x.com")]);
    let d = drawn(&am, 100);
    assert_eq!(list_lines(&d.lines)[0].trim(), "");
    let rows = account_rows(&d.lines);
    assert_eq!(rows.len(), 3);
    matches(&rows[0], r"a@x\.com\s+Anthropic");
    matches(&rows[1], r"b@x\.com\s+Anthropic");
    matches(&rows[2], r"k1@x\.com\s+Codex");
    assert!(!rows.iter().any(|r| r.contains('│')));
    assert_eq!(current_names(&rows).len(), 2);
}

// js: tui-split-panes.test.js:235
#[test]
fn a_single_provider_pool_is_unchanged() {
    let _clock = frozen();
    for entries in [[oauth("a@x.com"), oauth("b@x.com")], [codex("k1@x.com"), codex("k2@x.com")]] {
        let am = fleet(&entries);
        let d = drawn(&am, 200);
        assert!(!list_lines(&d.lines)[0].contains('│'));
        let rows = account_rows(&d.lines);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("oauth"));
        assert_eq!(current_names(&rows).len(), 1);
    }
}

fn no_session_window(am: &Rc<AccountManager>, i: i64) {
    quota(am, i, json!({"unified5h": null, "unified5hReset": null, "sessionWindowStated": false}));
}

// js: tui-split-panes.test.js:252
#[test]
fn a_codex_pane_without_five_hour_windows_drops_ses() {
    let _clock = frozen();
    let am = fleet(&[oauth("a@x.com"), codex("k1@x.com"), codex("k2@x.com")]);
    for i in [1, 2] {
        no_session_window(&am, i);
    }
    let d = drawn(&am, 160);
    let (left, right) = halves(&account_rows(&d.lines)[0]);
    matches(&left, "Ses .*Wk .*F7");
    assert!(!right.contains("Ses"));
    matches(&right, r"k1@x\.com +active +Wk ");
    quota(&am, 2, json!({"unified5h": 0.1, "sessionWindowStated": true}));
    let rows: Vec<String> = account_rows(&drawn(&am, 160).lines).iter().map(|r| halves(r).1).collect();
    matches(&rows[0], r"k1@x\.com +active +Wk ");
    assert!(!rows[0].contains("Ses"));
    matches(&rows[1], r"k2@x\.com +active +Ses .*Wk ");
}

// js: tui-split-panes.test.js:272
#[test]
fn a_codex_row_keeps_ses_while_a_session_reading_is_present() {
    let _clock = frozen();
    let am = fleet(&[oauth("a@x.com"), codex("k1@x.com"), codex("k2@x.com")]);
    no_session_window(&am, 1);
    quota(&am, 2, json!({"unified5h": 0.99, "unified5hReset": now() + HOUR, "sessionWindowStated": false}));
    let rows = side(&drawn(&am, 160), 1);
    matches(&rows[0], r"k1@x\.com +active +Wk ");
    assert!(!rows[0].contains("Ses"));
    matches(&rows[1], r"k2@x\.com .*Ses .*Wk ");
}

// js: tui-split-panes.test.js:284
#[test]
fn a_claude_row_without_a_five_hour_window_draws_only_the_weekly_bar() {
    let _clock = frozen();
    let am = fleet(&[oauth("ultra@x.com"), oauth("max@x.com"), codex("k@x.com")]);
    no_session_window(&am, 0);
    let rows = side(&drawn(&am, 160), 0);
    matches(&rows[0], r"ultra@x\.com +active +Wk .*F7");
    assert!(!rows[0].contains("Ses"));
    matches(&rows[1], r"max@x\.com +active +Ses .*Wk .*F7");

    let only = fleet(&[oauth("u1@x.com"), oauth("u2@x.com")]);
    for i in [0, 1] {
        no_session_window(&only, i);
    }
    for row in account_rows(&drawn(&only, 120).lines) {
        assert!(!row.contains("Ses") && row.contains("Wk "), "{row}");
    }
}

fn stretched_rows(am: &Rc<AccountManager>, config: Value) -> Vec<String> {
    side(&screen_at_config(am.clone(), 160, config, false), 0)
}

// js: tui-split-panes.test.js:302
#[test]
fn quota_bar_stretch_false_keeps_a_lone_bar_in_its_column() {
    let _clock = frozen();
    let am = fleet(&[oauth("ultra@x.com"), oauth("max@x.com"), codex("k@x.com")]);
    no_session_window(&am, 0);
    let rows = stretched_rows(&am, json!({"quotaBarStretch": false}));
    let (ultra, max) = (&rows[0], &rows[1]);
    assert!(!ultra.contains("Ses"), "{ultra}");
    matches(ultra, r"ultra@x\.com +active {2,}Wk .*F7");
    assert_eq!(column_of(ultra, "Wk "), column_of(max, "Wk "));
    assert_eq!(column_of(ultra, "F7"), column_of(max, "F7"));
    for config in [json!({}), json!({"quotaBarStretch": true})] {
        let rows = stretched_rows(&am, config);
        assert!(column_of(&rows[0], "Wk ") < column_of(&rows[1], "Wk "), "{}", rows[0]);
        assert_eq!(column_of(&rows[0], "F7"), column_of(&rows[1], "F7"));
    }
}

// js: tui-split-panes.test.js:323
#[test]
fn quota_bar_stretch_false_leaves_the_wk_cell_blank_without_a_weekly_window() {
    let _clock = frozen();
    let am = fleet(&[oauth("seat@x.com"), oauth("max@x.com"), codex("k@x.com")]);
    quota(&am, 0, json!({"unified7d": null, "unified7dReset": null, "weeklyWindowStated": false}));
    let rows = stretched_rows(&am, json!({"quotaBarStretch": false}));
    matches(&rows[0], r"seat@x\.com +active +Ses ");
    assert!(!rows[0].contains("Wk "), "{}", rows[0]);
    assert_eq!(column_of(&rows[0], "F7"), column_of(&rows[1], "F7"));
}

fn weekly_reset(am: &Rc<AccountManager>, i: i64) {
    quota(am, i, json!({"unified7d": null, "unified7dReset": null}));
}

// js: tui-split-panes.test.js:336
#[test]
fn a_row_with_no_five_hour_window_keeps_its_shape_across_a_weekly_reset() {
    let _clock = frozen();
    let cases = [
        ("Claude", [oauth("u@x.com"), oauth("max@x.com"), codex("k@x.com")], 0),
        ("Codex", [oauth("a@x.com"), codex("u@x.com"), codex("k@x.com")], 1),
    ];
    for (label, entries, pane) in cases {
        let am = fleet(&entries);
        let i = i64::from(label != "Claude");
        no_session_window(&am, i);
        weekly_reset(&am, i);
        let rows = side(&drawn(&am, 160), pane);
        matches(&rows[0], r"u@x\.com +active +Wk ");
        assert!(!rows[0].contains("Ses"), "{label}: {}", rows[0]);
    }
    let only = fleet(&[oauth("u1@x.com"), oauth("u2@x.com")]);
    for i in [0, 1] {
        no_session_window(&only, i);
    }
    weekly_reset(&only, 0);
    for row in account_rows(&drawn(&only, 120).lines) {
        assert!(!row.contains("Ses") && row.contains("Wk "), "{row}");
    }
}

// js: tui-split-panes.test.js:361
#[test]
fn in_single_bar_mode_the_weekly_bar_takes_the_one_slot() {
    let _clock = frozen();
    let cases =
        [("Claude", [oauth("ultra@x.com"), oauth("max@x.com")]), ("Codex", [codex("k1@x.com"), codex("k2@x.com")])];
    for (label, entries) in cases {
        let am = fleet(&entries);
        no_session_window(&am, 0);
        let d = drawn(&am, 60);
        let rows = account_rows(&d.lines);
        assert_eq!(rows.len(), 2, "{label}");
        assert!(rows[0].contains("Wk ") && !rows[0].contains("Ses"), "{label}: {}", rows[0]);
        matches(&rows[0], r"Wk .* 1d\b");
        assert!(rows[1].contains("Ses ") && !rows[1].contains("Wk"), "{label}: {}", rows[1]);
        let layout = rows_of(&d, 60);
        let length = |idx: usize| layout.iter().find(|r| r.idx == idx).unwrap().text.trim_end().chars().count();
        assert_eq!(length(0), length(1), "{label}");
    }
}

// js: tui-split-panes.test.js:384
#[test]
fn a_claude_row_keeps_ses_until_a_probe_clears_the_old_reading() {
    let _clock = frozen();
    let am = fleet(&[oauth("ultra@x.com"), oauth("max@x.com"), codex("k@x.com")]);
    let mut headers = crate::transport::Headers::default();
    headers.set("anthropic-ratelimit-unified-7d-utilization", "0.3");
    headers.set("anthropic-ratelimit-unified-7d-reset", format!("{}", ((now() + 24.0 * HOUR) / 1000.0).floor()));
    am.update_quota(0, &headers, None, None);
    assert_eq!(am.account(0).unwrap().with(|a| a.quota.session_window_stated), Some(false));
    let row = halves(&account_rows(&drawn(&am, 160).lines)[0]).0;
    matches(&row, r"ultra@x\.com +active +Ses .*Wk ");
    let usage = crate::oauth::Usage {
        seven_day: Some(crate::account_manager::WindowReading {
            utilization: Some(0.3),
            reset_at: Some(now() + 24.0 * HOUR),
        }),
        ..Default::default()
    };
    am.apply_usage_data(0, &usage);
    let row = halves(&account_rows(&drawn(&am, 160).lines)[0]).0;
    matches(&row, r"ultra@x\.com +active +Wk ");
    assert!(!row.contains("Ses"));
}

fn set_quota(am: &Rc<AccountManager>, i: i64, patch: Value) {
    am.account(i).unwrap().update(|a| a.quota = Default::default());
    quota(am, i, patch);
}

// js: tui-split-panes.test.js:399
#[test]
fn a_claude_row_with_no_weekly_window_draws_only_the_ses_bar() {
    let _clock = frozen();
    let am = fleet(&[oauth("a@x.com"), oauth("team@x.com"), oauth("idle@x.com"), codex("k@x.com")]);
    set_quota(
        &am,
        0,
        json!({"unified5h": 0.1, "unified5hReset": now() + HOUR, "unified7d": 0.2,
        "unified7dReset": now() + 24.0 * HOUR, "weeklyWindowStated": true}),
    );
    set_quota(
        &am,
        1,
        json!({"unified5h": 0.38, "unified5hReset": now() + HOUR, "unified7d": null,
        "weeklyWindowStated": false}),
    );
    set_quota(&am, 2, json!({"unified5h": null, "unified7d": null, "weeklyWindowStated": false}));
    let rows = side(&drawn(&am, 160), 0);
    matches(&rows[0], r"a@x\.com +active +Ses .*Wk ");
    matches(&rows[1], r"team@x\.com +active +Ses ");
    assert!(!rows[1].contains("Wk"));
    matches(&rows[2], r"idle@x\.com +active +Ses ");
    assert!(!rows[2].contains("Wk"));
}

// js: tui-split-panes.test.js:413
#[test]
fn an_account_that_has_not_reported_keeps_the_ses_column() {
    let _clock = frozen();
    let am = fleet(&[oauth("a@x.com"), codex("k1@x.com"), codex("k2@x.com")]);
    no_session_window(&am, 1);
    set_quota(&am, 2, json!({}));
    let rows = side(&drawn(&am, 160), 1);
    assert_eq!(rows.len(), 2);
    matches(&rows[0], r"k1@x\.com +active +Wk ");
    matches(&rows[1], r"k2@x\.com +active +Ses .*Wk ");
}

// js: tui-split-panes.test.js:431
#[test]
fn a_codex_row_whose_five_hour_window_expired_keeps_both_cells() {
    let _clock = frozen();
    let am = fleet(&[oauth("a@x.com"), codex("k1@x.com"), codex("k2@x.com")]);
    let usage = crate::codex_usage::CodexUsage {
        five_hour: Some(crate::account_manager::WindowReading { utilization: Some(0.4), reset_at: Some(now() - 1.0) }),
        seven_day: Some(crate::account_manager::WindowReading {
            utilization: Some(0.3),
            reset_at: Some(now() + 24.0 * HOUR),
        }),
        ..Default::default()
    };
    am.apply_codex_usage_data(1, &usage);
    no_session_window(&am, 2);
    let rows = side(&drawn(&am, 160), 1);
    let kept = am.account(1).unwrap().with(|a| (a.quota.unified_5h, a.quota.session_window_stated));
    assert_eq!(kept, (None, Some(true)));
    matches(&rows[0], r"k1@x\.com +active +Ses .*Wk ");
    matches(&rows[1], r"k2@x\.com +active +Wk ");
    assert!(!rows[1].contains("Ses"));
}

// js: tui-split-panes.test.js:446
#[test]
fn a_codex_only_list_drops_ses_and_a_mixed_column_draws_one_wide_bar() {
    let _clock = frozen();
    let only = fleet(&[codex("k1@x.com"), codex("k2@x.com")]);
    for i in [0, 1] {
        no_session_window(&only, i);
    }
    for row in account_rows(&drawn(&only, 120).lines) {
        assert!(!row.contains("Ses") && row.contains("Wk "), "{row}");
    }
    let mixed = fleet(&[oauth("a@x.com"), codex("k1@x.com")]);
    no_session_window(&mixed, 1);
    let d = drawn(&mixed, 100);
    let narrow = account_rows(&d.lines);
    assert_eq!(narrow.len(), 2);
    matches(&narrow[0], r"a@x\.com.*Ses ");
    matches(&narrow[1], r"k1@x\.com.*Wk ");
    assert!(!narrow[1].contains("Ses"));
    let rows = rows_of(&d, 100);
    let (claude, codex) = (&rows[0], &rows[1]);
    assert!(!claude.pane && !codex.pane);
    assert_eq!(codex.bw, claude.bw);
    let wide_end = column_of(&codex.text, "Wk ").unwrap() + 4 + (2 * codex.bw + 6);
    assert_eq!(codex.text.chars().count(), wide_end, "{}\n{}", claude.text, codex.text);
    assert_eq!(column_of(&claude.text, "  Wk ").unwrap() + 6 + claude.bw, wide_end);
}

// js: tui-split-panes.test.js:472
#[test]
fn selection_walks_one_pane_then_the_other_and_stores_manager_indices() {
    let _clock = frozen();
    let am = fleet(&[codex("k1@x.com"), oauth("a@x.com"), codex("k2@x.com"), oauth("b@x.com")]);
    let d = drawn(&am, 160);
    assert_eq!(d.s.display_order(&d.s.am.rows()), [1, 3, 0, 2]);
    {
        let mut ui = d.s.ui.borrow_mut();
        ui.mode = Mode::Select;
        ui.sel_action = Some(SelAction::Toggle);
        ui.sel_idx = 1;
    }
    let mut seen = vec![1];
    for _ in 0..3 {
        d.s.key("down");
        seen.push(d.s.ui.borrow().sel_idx);
    }
    assert_eq!(seen, [1, 3, 0, 2]);
}

// js: tui-split-panes.test.js:485
#[test]
fn attach_mode_draws_the_same_panes_from_a_status_payload() {
    let _clock = frozen();
    let am = fleet(&[oauth("me@x.com"), oauth("b@x.com"), codex("me@x.com"), codex("k2@x.com")]);
    am.set_current_account(1);
    am.set_current_account(2);
    let status = crate::js::parse(&crate::js::stringify(&am.get_status(false))).unwrap();
    let d = screen_at_config(remote(&status), 160, json!({}), true);
    matches(&list_lines(&d.lines)[0], "Anthropic ─+ │  Codex");
    assert_eq!(current_names(&side(&d, 0)), ["b@x.com"]);
    assert_eq!(current_names(&side(&d, 1)), ["me@x.com"]);
}
