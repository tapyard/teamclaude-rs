//! `tui-row-width`, `tui-name-column`, `tui-provider-column`, `tui-current-marker` and `tui-credit-row`.

use serde_json::{Value, json};

use super::*;
use crate::tui::columns::{routing_tag, switch_threshold_tag};
use crate::tui::text::display_width;

#[derive(Default)]
struct Fleet {
    fable: Vec<Option<f64>>,
    sonnet: Vec<Option<f64>>,
    accounts: Option<usize>,
    routes: Value,
    apikey: Vec<usize>,
    switch_threshold: Vec<Value>,
    reset_credits: Vec<Option<f64>>,
    fable_resets: Vec<f64>,
    weekly: Vec<f64>,
}

/// The rows of a generated fleet at `width`, without colour.
fn render_rows(width: usize, fleet: &Fleet) -> Vec<String> {
    let count = fleet.accounts.unwrap_or(6);
    let entries: Vec<Value> = (0..count)
        .map(|i| {
            let name = format!("acct{i}@example.com");
            if fleet.apikey.contains(&i) {
                json!({"name": name, "type": "apikey", "apiKey": format!("k-{i}")})
            } else {
                oauth(&name)
            }
        })
        .collect();
    let routes = if fleet.routes.is_null() { json!([]) } else { fleet.routes.clone() };
    let am = manager_routed(&entries, routes.clone());
    for (i, account) in am.list().iter().enumerate() {
        if let Some(t) = fleet.switch_threshold.get(i).filter(|t| !t.is_null()) {
            account.update(|a| a.switch_threshold = t.clone());
        }
        if fleet.apikey.contains(&i) {
            let resets = crate::js::date::iso_string(NOW + HOUR);
            quota(
                &am,
                i as i64,
                json!({"tokensLimit": 1_000_000, "tokensRemaining": 600_000,
                    "requestsLimit": 1000, "requestsRemaining": 700, "resetsAt": resets}),
            );
            continue;
        }
        let ahead = NOW + (i + 1) as f64 * DAY;
        let mut patch = json!({"unified5h": 0.4, "unified5hReset": NOW + 4.0 * HOUR,
            "unified7d": fleet.weekly.get(i).copied().unwrap_or(0.3), "unified7dReset": ahead});
        if let Some(Some(used)) = fleet.fable.get(i) {
            patch["unified7dFable"] = json!(used);
            patch["unified7dFableReset"] = json!(ahead);
        }
        if let Some(Some(used)) = fleet.sonnet.get(i) {
            patch["unified7dSonnet"] = json!(used);
            patch["unified7dSonnetReset"] = json!(ahead);
        }
        if let Some(Some(n)) = fleet.reset_credits.get(i) {
            patch["resetCredits"] = json!({"available": n, "applicable": n, "expiresAt": NOW + 19.0 * DAY,
                "seenAt": NOW, "fable": fleet.fable_resets.get(i).copied().unwrap_or(0.0)});
        }
        quota(&am, i as i64, patch);
    }
    let mut config = base_config();
    config["routes"] = routes;
    screen_with(am, config, |_| {}).draw_rows(width)
}

fn some(values: &[f64]) -> Vec<Option<f64>> {
    values.iter().map(|v| Some(*v)).collect()
}

/// `[null, 0.29, 0.02, …]`.
fn skipping_first(values: &[f64]) -> Vec<Option<f64>> {
    std::iter::once(None).chain(values.iter().map(|v| Some(*v))).collect()
}

fn widest(rows: &[String]) -> usize {
    rows.iter().map(|r| crate::js::utf16_len(r)).max().unwrap_or(0)
}

const WIDTHS: [usize; 8] = [60, 70, 76, 80, 86, 100, 120, 160];

fn assert_fits(width: usize, rows: &[String]) {
    assert!(widest(rows) <= width, "W={width}: widest row is {} columns: {rows:#?}", widest(rows));
}

// js: tui-row-width.test.js:88
#[test]
fn no_account_row_overflows_with_or_without_family_bars() {
    let _clock = frozen();
    for w in WIDTHS {
        for fable in [vec![], skipping_first(&[0.29, 0.02, 0.0, 0.11, 0.0])] {
            assert_fits(w, &render_rows(w, &Fleet { fable, ..Fleet::default() }));
        }
    }
}

// js: tui-row-width.test.js:98
#[test]
fn a_sonnet_and_fable_fleet_still_fits() {
    let _clock = frozen();
    for w in WIDTHS {
        let fleet = Fleet {
            fable: some(&[0.1, 0.29, 0.02, 0.0, 0.11, 0.0]),
            sonnet: some(&[0.2, 0.3, 0.4, 0.1, 0.2, 0.3]),
            ..Fleet::default()
        };
        assert_fits(w, &render_rows(w, &fleet));
    }
}

// js: tui-row-width.test.js:108
#[test]
fn the_row_fills_the_width_instead_of_stopping_short() {
    let _clock = frozen();
    for w in [70, 76, 80, 86, 100] {
        let fleet = Fleet { fable: skipping_first(&[0.29, 0.02, 0.0, 0.11, 0.0]), ..Fleet::default() };
        let unused = w - widest(&render_rows(w, &fleet));
        assert!(unused <= 3, "W={w}: {unused} columns left unused");
    }
}

fn marked_blocked(row: &str) -> bool {
    row.contains("⊘F") || row.contains("⊘ Fable")
}

// js: tui-row-width.test.js:123
#[test]
fn a_blocked_family_is_marked_whole_rather_than_cut_off() {
    let _clock = frozen();
    for w in [80, 86, 100, 120] {
        let rows = render_rows(w, &Fleet { fable: some(&[0.99, 0.29, 0.02, 0.0, 0.99, 0.0]), ..Fleet::default() });
        assert_fits(w, &rows);
        assert_eq!(rows.iter().filter(|r| marked_blocked(r)).count(), 2, "W={w}");
    }
}

// js: tui-row-width.test.js:131
#[test]
fn a_drawn_bar_carries_the_blocked_mark_and_the_trailing_tag_goes() {
    let _clock = frozen();
    let rows = render_rows(120, &Fleet { fable: some(&[0.99, 0.29, 0.02, 0.0, 0.99, 0.0]), ..Fleet::default() });
    assert!(rows[0].contains("⊘F") && !rows[0].contains("F7"), "{}", rows[0]);
    assert!(!rows.iter().any(|r| r.contains("⊘ Fable")));
    assert!(rows[1].contains("F7") && !rows[1].contains('⊘'), "{}", rows[1]);
    let fleet = Fleet { fable: some(&[0.1, 0.29, 0.02, 0.0, 0.1, 0.0]), weekly: vec![0.99], ..Fleet::default() };
    let wk = render_rows(120, &fleet);
    assert!(wk[0].contains("⊘Wk") && !wk[0].contains("⊘ Wk"), "{}", wk[0]);
    assert!(wk[0].contains("F7"), "{}", wk[0]);
}

// js: tui-row-width.test.js:142
#[test]
fn a_blocked_bucket_whose_bar_is_not_drawn_still_gets_the_tag() {
    let _clock = frozen();
    let rows = render_rows(60, &Fleet { weekly: vec![0.99], ..Fleet::default() });
    assert_fits(60, &rows);
    assert!(rows[0].contains("⊘ Wk"), "{}", rows[0]);
}

// js: tui-row-width.test.js:152
#[test]
fn a_blocked_row_keeps_its_reset_tag() {
    let _clock = frozen();
    let counts = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
    for w in [80, 86, 96, 100, 120, 160] {
        let fleet = Fleet {
            fable: some(&[0.99, 0.29, 0.99, 0.0, 0.99, 0.0]),
            reset_credits: some(&counts),
            fable_resets: counts.to_vec(),
            ..Fleet::default()
        };
        let rows = render_rows(w, &fleet);
        assert_fits(w, &rows);
        for (i, r) in rows.iter().enumerate() {
            assert!(r.contains(&format!("FR{}", i + 1)), "W={w}: row {i} lost its reset tag: {r}");
        }
        assert_eq!(rows.iter().filter(|r| marked_blocked(r)).count(), 3, "W={w}");
    }
}

// js: tui-row-width.test.js:162
#[test]
fn family_bars_are_dropped_not_truncated_when_they_cannot_fit() {
    let _clock = frozen();
    let rows = render_rows(70, &Fleet { fable: some(&[0.99; 6]), ..Fleet::default() });
    assert_fits(70, &rows);
    assert!(!rows.iter().any(|r| r.contains("F7")));
    assert!(rows.iter().all(|r| marked_blocked(r)));
}

// js: tui-row-width.test.js:223
#[test]
fn no_account_row_overflows_with_a_switch_threshold_tag() {
    let _clock = frozen();
    for w in WIDTHS {
        let thresholds = vec![json!(1.0), Value::Null, json!({"unified7dFable": 0.5}), Value::Null, json!(0.9)];
        assert_fits(w, &render_rows(w, &Fleet { switch_threshold: thresholds, ..Fleet::default() }));
    }
}

// js: tui-row-width.test.js:230
#[test]
fn the_switch_tag_gets_its_own_room() {
    let _clock = frozen();
    for w in [80, 86, 100, 120] {
        let thresholds = vec![json!(1.0), Value::Null, json!({"unified7dFable": 0.5})];
        let rows = render_rows(w, &Fleet { switch_threshold: thresholds, ..Fleet::default() });
        assert_fits(w, &rows);
        assert!(rows.iter().any(|r| r.contains("switch at 100%")), "W={w}");
        assert!(rows.iter().any(|r| r.contains("switch fable 50%")), "W={w}");
    }
}

// js: tui-row-width.test.js:239
#[test]
fn the_reset_credit_tag_gets_its_own_room() {
    let _clock = frozen();
    let fable = some(&[0.1, 0.29, 0.02, 0.0, 0.11, 0.0]);
    let sonnet = some(&[0.2, 0.3, 0.4, 0.1, 0.2, 0.3]);
    for w in [80, 86, 100, 120, 160] {
        for (fable, sonnet) in [(vec![], vec![]), (fable.clone(), vec![]), (fable.clone(), sonnet.clone())] {
            let fleet =
                Fleet { fable, sonnet, reset_credits: vec![None, Some(1.0), None, Some(2.0)], ..Fleet::default() };
            let rows = render_rows(w, &fleet);
            assert_fits(w, &rows);
            assert!(rows.iter().any(|r| r.contains("RC1")), "W={w}");
            assert!(rows.iter().any(|r| r.contains("RC2")), "W={w}");
        }
    }
}

const SPENT: f64 = 0.99;

// js: tui-row-width.test.js:261
#[test]
fn a_row_blocked_on_both_families_does_not_overflow() {
    let _clock = frozen();
    for w in [70, 72, 73, 76, 80, 100] {
        let fleet =
            Fleet { accounts: Some(2), fable: some(&[SPENT; 2]), sonnet: some(&[SPENT; 2]), ..Fleet::default() };
        assert_fits(w, &render_rows(w, &fleet));
    }
}

// js: tui-row-width.test.js:273
#[test]
fn a_blocked_row_with_general_routes_does_not_overflow() {
    let _clock = frozen();
    let routes = json!([
        {"match": ["claude-opus-*"], "accounts": ["acct0@example.com"]},
        {"match": ["claude-haiku-*"], "accounts": ["acct1@example.com"]},
        {"match": ["claude-3-*"], "accounts": ["acct0@example.com"]},
    ]);
    for w in [70, 73, 76, 80, 90, 120] {
        let fleet = Fleet {
            accounts: Some(2),
            routes: routes.clone(),
            fable: some(&[SPENT; 2]),
            sonnet: some(&[SPENT; 2]),
            ..Fleet::default()
        };
        assert_fits(w, &render_rows(w, &fleet));
    }
}

// js: tui-row-width.test.js:292
#[test]
fn the_blocked_tag_survives_the_narrowing() {
    let _clock = frozen();
    let fleet = Fleet { accounts: Some(2), fable: some(&[SPENT; 2]), sonnet: some(&[SPENT; 2]), ..Fleet::default() };
    assert!(render_rows(70, &fleet).iter().any(|r| r.contains('⊘')));
}

fn metered(row: &str) -> bool {
    row.contains(" Tok ")
}

const UNCAPPED: [usize; 4] = [70, 76, 80, 86];

fn split(rows: &[String]) -> (Vec<String>, Vec<String>) {
    rows.iter().cloned().partition(|r| metered(r))
}

// js: tui-row-width.test.js:310
#[test]
fn an_api_key_row_fills_its_width() {
    let _clock = frozen();
    for w in [70, 76, 80, 86, 100, 120] {
        let fleet = Fleet {
            fable: vec![None, Some(0.29), Some(0.02), None, Some(0.11), Some(0.0)],
            sonnet: vec![None, Some(0.3), Some(0.4), None, Some(0.2), Some(0.3)],
            apikey: vec![0, 3],
            ..Fleet::default()
        };
        let rows = render_rows(w, &fleet);
        let (keys, unified) = split(&rows);
        assert_eq!(keys.len(), 2);
        assert_fits(w, &rows);
        if !UNCAPPED.contains(&w) {
            continue;
        }
        assert!(w - widest(&keys) <= 3, "W={w}: API-key rows leave space");
        assert!(w - widest(&unified) <= 3, "W={w}: subscription rows leave space");
    }
}

// js: tui-row-width.test.js:323
#[test]
fn rows_line_up_within_their_category() {
    let _clock = frozen();
    for w in [80, 100, 120] {
        let fleet = Fleet {
            fable: vec![None, Some(0.29), Some(0.02), None, Some(0.11), Some(0.0)],
            apikey: vec![0, 3],
            ..Fleet::default()
        };
        let (keys, unified) = split(&render_rows(w, &fleet));
        for rows in [keys, unified] {
            let lengths: std::collections::HashSet<usize> = rows.iter().map(|r| crate::js::utf16_len(r)).collect();
            assert_eq!(lengths.len(), 1, "W={w}: {rows:#?}");
        }
    }
}

// js: tui-row-width.test.js:333
#[test]
fn a_blocked_family_does_not_shorten_the_api_key_rows() {
    let _clock = frozen();
    for w in UNCAPPED {
        let fleet = Fleet {
            fable: vec![None, Some(0.99), Some(0.02), None, Some(0.11), Some(0.0)],
            apikey: vec![0, 3],
            ..Fleet::default()
        };
        let rows = render_rows(w, &fleet);
        assert!(rows.iter().any(|r| marked_blocked(r)));
        assert_fits(w, &rows);
        assert!(w - widest(&split(&rows).0) <= 3, "W={w}");
    }
}

// js: tui-row-width.test.js:345
#[test]
fn a_subscription_account_with_no_reading_yet_draws_its_own_bars() {
    let _clock = frozen();
    let am = manager(&[oauth("probed@example.com"), oauth("fresh@example.com"), apikey("key@example.com")]);
    quota(
        &am,
        0,
        json!({"unified5h": 0.4, "unified5hReset": NOW + HOUR, "unified7d": 0.3, "unified7dReset": NOW + DAY}),
    );
    let drawn = screen(am).draw_rows(120);
    let [probed, fresh, key] = drawn.as_slice() else { panic!("three rows: {drawn:#?}") };
    assert!(fresh.contains("Ses ") && fresh.contains("Wk "), "{fresh}");
    assert!(!fresh.contains("Tok") && !fresh.contains("Req"));
    let column = |row: &str| row.find("Wk ").map(|at| crate::js::utf16_len(&row[..at]));
    assert_eq!(column(fresh), column(probed));
    assert!(key.contains("Tok ") && key.contains("Req "), "{key}");
}

// The unit halves of `switchThresholdTag` and `routingTag` are in `columns_tests.rs`; these keep the imports honest.
#[test]
fn the_tags_are_silent_without_their_setting() {
    assert_eq!(switch_threshold_tag(&json!({}), |_| 0.98), "");
    assert_eq!(routing_tag(&json!({})), "");
}

// ── tui-name-column ──

const WIDE_NAME: &str = "帳號名字中文帳號名字";
const COMBINING_NAME: &str = "sen\u{303}or@example.com";
const PLAIN_NAME: &str = "ascii@example.com";
const LONG_NAME: &str = "a-considerably-longer-name@example.com";

fn name_rows(width: usize, names: &[&str]) -> Vec<String> {
    let am = manager(&names.iter().map(|n| oauth(n)).collect::<Vec<_>>());
    for i in 0..names.len() {
        quota(
            &am,
            i as i64,
            json!({"unified5h": 0.4, "unified5hReset": NOW + 4.0 * HOUR,
                "unified7d": 0.3, "unified7dReset": NOW + (i + 1) as f64 * DAY}),
        );
    }
    screen(am).draw_rows(width)
}

// js: tui-name-column.test.js:71
#[test]
fn a_name_measured_in_columns_keeps_every_row_the_same_width() {
    let _clock = frozen();
    for w in (55..156).chain([160, 200]) {
        let rows = name_rows(w, &[WIDE_NAME, COMBINING_NAME, PLAIN_NAME]);
        let widths: Vec<usize> = rows.iter().map(|r| display_width(r)).collect();
        assert!(widths.windows(2).all(|p| p[0] == p[1]), "W={w}: {widths:?}");
        assert!(widths[0] <= w, "W={w}: row is {} columns", widths[0]);
    }
}

// js: tui-name-column.test.js:85
#[test]
fn the_name_column_grows_to_the_longest_name_when_the_row_has_slack() {
    let _clock = frozen();
    let rows = name_rows(160, &[PLAIN_NAME, LONG_NAME]);
    assert!(rows.iter().any(|r| r.contains(LONG_NAME)));
    assert!(rows.iter().any(|r| r.contains(PLAIN_NAME)));
    assert!(rows.iter().map(|r| display_width(r)).max().unwrap() <= 160);
}

// js: tui-name-column.test.js:94
#[test]
fn a_narrow_terminal_keeps_the_twelve_column_name() {
    let _clock = frozen();
    let rows = name_rows(70, &[PLAIN_NAME, LONG_NAME]);
    assert!(rows.iter().any(|r| r.contains(&LONG_NAME[..12])));
    assert!(!rows.iter().any(|r| r.contains(&LONG_NAME[..13])));
}

// js: tui-name-column.test.js:100
#[test]
fn a_short_fleet_gets_the_floor() {
    let _clock = frozen();
    let rows = name_rows(120, &["ann", "bob"]);
    for name in ["ann", "bob"] {
        assert!(rows.iter().any(|r| r.contains(&format!("{name:<12} oauth"))), "{rows:#?}");
    }
}

// ── tui-provider-column ──

fn provider_screen(accounts: &[Value]) -> Screen {
    let mut config = base_config();
    config["accounts"] = json!(accounts);
    screen_with(manager(accounts), config, |_| {})
}

fn row_of(s: &Screen, i: usize) -> String {
    plain(&s.row_direct(i, 20, false, true, 32))
}

// js: tui-provider-column.test.js:35
#[test]
fn a_mixed_pool_names_each_rows_provider() {
    let _clock = frozen();
    let s = provider_screen(&[oauth("someone@example.com"), codex("someone@example.com")]);
    let (claude, codex) = (row_of(&s, 0), row_of(&s, 1));
    assert!(claude.contains("Anthropic") && codex.contains("Codex"));
    assert!(claude.contains("someone@example.com") && codex.contains("someone@example.com"));
}

// js: tui-provider-column.test.js:49
#[test]
fn the_provider_label_is_not_truncated() {
    let _clock = frozen();
    let s = provider_screen(&[oauth("a@example.com"), codex("b@example.com")]);
    assert!(row_of(&s, 0).contains("Anthropic "));
}

// js: tui-provider-column.test.js:59
#[test]
fn a_single_provider_pool_keeps_showing_the_auth_type() {
    let _clock = frozen();
    let row = row_of(&provider_screen(&[oauth("a@example.com"), oauth("b@example.com")]), 0);
    assert!(row.contains("oauth") && !row.contains("Anthropic"), "{row}");
}

// js: tui-provider-column.test.js:66
#[test]
fn a_codex_only_pool_also_keeps_the_auth_type() {
    let _clock = frozen();
    let row = row_of(&provider_screen(&[codex("a@example.com"), codex("b@example.com")]), 0);
    assert!(row.contains("oauth") && !row.contains("Codex"), "{row}");
}

// js: tui-provider-column.test.js:78
#[test]
fn a_mixed_pool_row_never_outgrows_the_terminal() {
    let _clock = frozen();
    let s = provider_screen(&[oauth("someone@example.com"), codex("someone@example.com")]);
    let am = s.am.live().unwrap().clone();
    quota(
        &am,
        0,
        json!({"unified5h": 0.4, "unified5hReset": NOW + 4.0 * HOUR,
            "unified7d": 0.3, "unified7dReset": NOW + 48.0 * HOUR,
            "unified7dFable": 0.995, "unified7dFableReset": NOW + 48.0 * HOUR,
            "spend": {"enabled": true, "usedMinor": 0}}),
    );
    quota(&am, 1, json!({"unified5h": 0.1, "unified7d": 0.2, "unified7dReset": NOW + 24.0 * HOUR}));
    for width in [70, 80, 100, 120, 160] {
        for row in s.draw_rows(width) {
            assert!(crate::js::utf16_len(&row) <= width, "W={width}: {row}");
        }
    }
}

// ── tui-current-marker ──

/// The names a frame at 120 columns marks with ►.
fn marked_names(s: &Screen) -> Vec<String> {
    let pattern = regex_lite::Regex::new(r"►\s+(\S+@\S+)").unwrap();
    s.lines(120, 30).iter().filter_map(|l| Some(pattern.captures(l)?.get(1)?.as_str().to_string())).collect()
}

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

// js: tui-current-marker.test.js:44
#[test]
fn a_mixed_pool_marks_the_current_account_of_each_provider() {
    let _clock = frozen();
    let am = manager(&[oauth("a@x.com"), oauth("b@x.com"), codex("k1@x.com"), codex("k2@x.com")]);
    am.set_current_account(1);
    am.set_current_account(3);
    assert_eq!(sorted(marked_names(&screen(am))), ["b@x.com", "k2@x.com"]);
}

// js: tui-current-marker.test.js:52
#[test]
fn a_single_provider_pool_keeps_its_one_marker() {
    let _clock = frozen();
    let am = manager(&[oauth("a@x.com"), oauth("b@x.com")]);
    am.set_current_account(1);
    assert_eq!(marked_names(&screen(am)), ["b@x.com"]);
}

// js: tui-current-marker.test.js:58
#[test]
fn a_shared_api_key_account_is_marked_when_a_pools_cursor_names_it() {
    let _clock = frozen();
    let am = manager(&[oauth("a@x.com"), apikey("key@x.com"), codex("k1@x.com")]);
    am.account(2).unwrap().update(|a| a.disabled = true);
    let status = am.get_status(false);
    assert_eq!(am.current_index_for(crate::provider::Provider::Codex), Some(1));
    assert_eq!(status["currentAccounts"]["codex"], "key@x.com");
    assert!(marked_names(&screen(am)).contains(&"key@x.com".to_string()));
}

// js: tui-current-marker.test.js:69
#[test]
fn attach_mode_marks_each_pool_from_the_per_provider_cursors() {
    let _clock = frozen();
    let status = json!({
        "accounts": [
            {"name": "me@x.com", "type": "oauth", "provider": "anthropic", "quota": {}},
            {"name": "other@x.com", "type": "oauth", "provider": "anthropic", "quota": {}},
            {"name": "me@x.com", "type": "oauth", "provider": "codex", "quota": {}},
        ],
        "currentAccount": "other@x.com",
        "currentAccounts": {"anthropic": "other@x.com", "codex": "me@x.com"},
    });
    let rm = remote(&status);
    let provider = |p: &str| crate::provider::Provider::from_id(p).unwrap();
    let index = |p: &str| rm.borrow().current_index_for(provider(p));
    assert_eq!(index("anthropic"), Some(1));
    assert_eq!(index("codex"), Some(2));
    let s = screen_with(rm.clone(), base_config(), |o| o.remote = true);
    assert_eq!(sorted(marked_names(&s)), ["me@x.com", "other@x.com"]);

    let mut gone = status.clone();
    gone["currentAccounts"] = json!({"anthropic": "other@x.com", "codex": "gone@x.com"});
    rm.borrow_mut().apply_status(&gone);
    assert_eq!(index("codex"), None);

    let mut old = status.clone();
    old.as_object_mut().unwrap().remove("currentAccounts");
    rm.borrow_mut().apply_status(&old);
    assert_eq!(index("anthropic"), Some(1));
    assert_eq!(index("codex"), None);
    assert_eq!(marked_names(&s), ["other@x.com"]);

    let mut list = status.clone();
    list["currentAccounts"] = json!(["me@x.com"]);
    rm.borrow_mut().apply_status(&list);
    assert!(rm.borrow().current_accounts.is_none());
}

// js: tui-current-marker.test.js:101
#[test]
fn attach_mode_tells_a_shared_api_key_from_a_codex_login_with_the_same_address() {
    let _clock = frozen();
    let am = manager(&[oauth("a@x.com"), apikey("me@x.com"), codex("me@x.com")]);
    am.account(2).unwrap().update(|a| a.disabled = true);
    let status = crate::js::parse(&crate::js::stringify(&am.get_status(false))).unwrap();
    assert_eq!(status["currentAccounts"]["codex"], "me@x.com");
    assert_eq!(status["currentIndexes"]["codex"].as_f64(), Some(1.0));
    let rm = remote(&status);
    let index = || rm.borrow().current_index_for(crate::provider::Provider::Codex);
    assert_eq!(index(), Some(1));
    let mut outside = status.clone();
    outside["currentIndexes"] = json!({"codex": 99});
    rm.borrow_mut().apply_status(&outside);
    assert_eq!(index(), None);
}
