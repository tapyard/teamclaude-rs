//! `tui-reorder` and `tui-account-sort`.

use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::account_manager::AccountManager;
use crate::tui::{Mode, SelAction};

/// A pool of OAuth accounts, its config rows paired by id.
struct Pool {
    s: Screen,
    am: Rc<AccountManager>,
}

impl std::ops::Deref for Pool {
    type Target = Screen;
    fn deref(&self) -> &Screen {
        &self.s
    }
}

fn pool_of(entries: Vec<Value>, sort: Option<&str>) -> Pool {
    let am = manager(&entries);
    let mut config = base_config();
    config["accounts"] =
        entries.iter().map(|e| json!({"id": e["id"], "name": e["name"], "type": e["type"]})).collect::<Value>();
    if let Some(sort) = sort {
        config["accountSort"] = sort.into();
    }
    Pool { s: screen_with(am.clone(), config, |_| {}), am }
}

fn member(index: usize, name: &str) -> Value {
    let mut entry = oauth(name);
    entry["id"] = format!("entry-{index}").into();
    entry
}

fn entries(names: &[&str], upstreams: &[&str]) -> Vec<Value> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mut entry = member(i, name);
            if upstreams.contains(name) {
                entry["upstream"] = "http://127.0.0.1:18765".into();
            }
            entry
        })
        .collect()
}

fn three() -> Pool {
    pool_of(entries(&["alpha", "bravo", "charlie"], &[]), None)
}

fn shown(p: &Screen) -> Vec<String> {
    let rows = p.am.rows();
    p.display_order(&rows).iter().map(|i| rows[*i]["name"].as_str().unwrap().to_string()).collect()
}

fn open_row(p: &Screen, id: &str) {
    p.key("g");
    let fields = p.settings_fields(&p.am.rows());
    for _ in 0..fields.iter().position(|f| f.id == id).unwrap() {
        p.key("down");
    }
    p.key("enter");
}

fn open_reorder(p: &Screen) {
    open_row(p, "orderAccounts");
}

async fn flush(p: &Screen) {
    p.flush_order_save();
    settle().await;
}

fn selected(p: &Pool) -> String {
    let idx = p.ui.borrow().sel_idx;
    p.am.account(idx).unwrap().name()
}

fn orders(am: &Rc<AccountManager>) -> Vec<Option<f64>> {
    am.list().iter().map(|a| a.with(|a| a.display_order)).collect()
}

fn config_values(p: &Screen, key: &str) -> Vec<Value> {
    p.config.borrow()["accounts"].as_array().unwrap().iter().map(|a| a[key].clone()).collect()
}

fn saved_values(p: &Screen, at: usize, key: &str) -> Vec<Value> {
    p.saved.borrow()[at]["accounts"].as_array().unwrap().iter().map(|a| a[key].clone()).collect()
}

fn mode(p: &Screen) -> Mode {
    p.ui.borrow().mode
}

// js: tui-reorder.test.js:70
#[tokio::test(flavor = "local")]
async fn right_moves_the_selected_account_down_and_left_back_up() {
    let p = three();
    open_reorder(&p);
    assert_eq!(mode(&p), Mode::Select);
    assert_eq!(p.ui.borrow().sel_action, Some(SelAction::Reorder));
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    p.key("right");
    assert_eq!(shown(&p), ["bravo", "alpha", "charlie"]);
    p.key("right");
    assert_eq!(shown(&p), ["bravo", "charlie", "alpha"]);
    p.key("left");
    assert_eq!(shown(&p), ["bravo", "alpha", "charlie"]);
    flush(&p).await;
}

// js: tui-reorder.test.js:86
#[tokio::test(flavor = "local")]
async fn the_cursor_rides_with_the_account_it_drags() {
    let p = three();
    open_reorder(&p);
    let dragged = p.ui.borrow().sel_idx;
    p.keys(&["right", "right"]);
    assert_eq!(p.ui.borrow().sel_idx, dragged);
    assert_eq!(selected(&p), "alpha");
    assert_eq!(shown(&p).last().unwrap(), "alpha");
    flush(&p).await;
}

// js: tui-reorder.test.js:100
#[tokio::test(flavor = "local")]
async fn a_move_off_either_end_does_nothing() {
    let p = three();
    open_reorder(&p);
    p.key("left");
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    p.keys(&["down", "down", "right"]);
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    flush(&p).await;
    assert_eq!(p.saved.borrow().len(), 0);
}

// js: tui-reorder.test.js:112
#[tokio::test(flavor = "local")]
async fn h_and_l_reorder_too() {
    let p = three();
    open_reorder(&p);
    p.key("l");
    assert_eq!(shown(&p), ["bravo", "alpha", "charlie"]);
    p.key("h");
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    flush(&p).await;
}

// js: tui-reorder.test.js:122
#[test]
fn enter_and_esc_both_leave_and_enter_removes_nothing() {
    for key in ["enter", "esc"] {
        let p = three();
        open_reorder(&p);
        p.key(key);
        assert_eq!(mode(&p), Mode::Settings, "{key}");
        assert_eq!(p.am.list().len(), 3);
    }
}

// js: tui-reorder.test.js:134
#[tokio::test(flavor = "local")]
async fn moving_a_row_leaves_every_manager_index_alone() {
    let p = three();
    let before: Vec<String> = p.am.list().iter().map(|a| a.name()).collect();
    open_reorder(&p);
    p.keys(&["right", "right"]);
    flush(&p).await;
    assert_eq!(p.am.list().iter().map(|a| a.name()).collect::<Vec<_>>(), before);
    assert_eq!(p.am.list().iter().map(|a| a.index()).collect::<Vec<_>>(), [0, 1, 2]);
    assert_eq!(p.am.current_index.get(), 0);
}

// js: tui-reorder.test.js:153
#[tokio::test(flavor = "local")]
async fn priority_is_never_written() {
    let p = three();
    p.am.account(2).unwrap().update(|a| a.priority = 100.0);
    p.config.borrow_mut()["accounts"][2]["priority"] = 100.into();
    open_reorder(&p);
    p.keys(&["right", "down", "left"]);
    flush(&p).await;
    let priorities: Vec<f64> = p.am.list().iter().map(|a| a.with(|a| a.priority)).collect();
    assert_eq!(priorities, [0.0, 0.0, 100.0]);
    let expected = [Value::Null, Value::Null, json!(100)];
    assert_eq!(config_values(&p, "priority"), expected);
    for i in 0..p.saved.borrow().len() {
        assert_eq!(saved_values(&p, i, "priority"), expected);
    }
}

// js: tui-reorder.test.js:172
#[test]
fn accounts_with_no_order_keep_config_order() {
    let p = three();
    for _ in 0..5 {
        assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    }
}

// js: tui-reorder.test.js:181
#[tokio::test(flavor = "local")]
async fn an_account_added_after_an_arrangement_lands_at_the_bottom() {
    let p = three();
    open_reorder(&p);
    p.key("right");
    flush(&p).await;
    let entry = member(3, "delta");
    p.config.borrow_mut()["accounts"].as_array_mut().unwrap().push(entry.clone());
    p.am.add_account(&entry);
    assert_eq!(shown(&p), ["bravo", "alpha", "charlie", "delta"]);
}

// js: tui-reorder.test.js:194
#[test]
fn a_hand_written_order_sorts_placed_accounts_first() {
    let p = three();
    p.am.account(2).unwrap().update(|a| a.display_order = Some(0.0));
    assert_eq!(shown(&p), ["charlie", "alpha", "bravo"]);
    p.am.account(1).unwrap().update(|a| a.display_order = Some(0.0));
    assert_eq!(shown(&p), ["bravo", "charlie", "alpha"]);
}

// js: tui-reorder.test.js:206
#[tokio::test(flavor = "local")]
async fn a_locally_served_account_still_lists_last() {
    let p = pool_of(entries(&["alpha", "codex", "bravo"], &["codex"]), None);
    assert_eq!(shown(&p), ["alpha", "bravo", "codex"]);
    open_reorder(&p);
    p.key("right");
    flush(&p).await;
    assert_eq!(shown(&p), ["bravo", "alpha", "codex"]);
    assert_eq!(orders(&p.am), [Some(1.0), None, Some(0.0)]);
    assert!(p.config.borrow()["accounts"][1].get("displayOrder").is_none());
}

// js: tui-reorder.test.js:224
#[test]
fn the_reorder_cursor_never_stops_on_a_row_it_cannot_move() {
    let p = pool_of(entries(&["alpha", "codex", "bravo"], &["codex"]), None);
    open_reorder(&p);
    assert_eq!(selected(&p), "alpha");
    p.key("down");
    assert_eq!(selected(&p), "bravo");
    p.key("down");
    assert_eq!(selected(&p), "bravo");
}

fn mixed() -> Pool {
    let named = |name: &str, provider: &str| {
        let mut entry = if provider == "codex" { codex(name) } else { oauth(name) };
        entry["id"] = format!("id-{name}").into();
        entry
    };
    let list = vec![
        named("claude-a", "anthropic"),
        named("codex-a", "codex"),
        named("claude-b", "anthropic"),
        named("codex-b", "codex"),
    ];
    let am = manager(&list);
    let mut config = base_config();
    config["accounts"] = json!(list);
    Pool { s: screen_with(am.clone(), config, |_| {}), am }
}

/// The names drawn, per provider, top to bottom.
fn drawn_by_provider(p: &Pool) -> (Vec<String>, Vec<String>) {
    let rows = p.draw_rows(160);
    let of = |prefix: &str| {
        let pattern = regex_lite::Regex::new(&format!(r"({prefix}-[ab])\b")).unwrap();
        rows.iter().filter_map(|r| Some(pattern.captures(r)?.get(1)?.as_str().to_string())).collect()
    };
    (of("claude"), of("codex"))
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

// js: tui-reorder.test.js:298
#[tokio::test(flavor = "local")]
async fn a_move_across_the_provider_groups_moves_nothing_and_writes_nothing() {
    let p = mixed();
    let before = (strings(&["claude-a", "claude-b"]), strings(&["codex-a", "codex-b"]));
    assert_eq!(drawn_by_provider(&p), before);
    p.running.set(false);
    open_reorder(&p);
    p.key("down");
    assert_eq!(selected(&p), "claude-b");
    p.keys(&["right", "down"]);
    assert_eq!(selected(&p), "codex-a");
    p.key("left");
    flush(&p).await;
    assert_eq!(drawn_by_provider(&p), before);
    assert_eq!(orders(&p.am), [None; 4]);
    assert!(p.config.borrow()["accounts"].as_array().unwrap().iter().all(|a| a.get("displayOrder").is_none()));
    assert_eq!(p.saved.borrow().len(), 0);
}

// js: tui-reorder.test.js:318
#[tokio::test(flavor = "local")]
async fn a_move_inside_a_provider_group_leaves_the_other_alone() {
    let p = mixed();
    open_reorder(&p);
    p.keys(&["down", "down", "right"]);
    flush(&p).await;
    let drawn = drawn_by_provider(&p);
    assert_eq!(drawn, (strings(&["claude-a", "claude-b"]), strings(&["codex-b", "codex-a"])));
    assert_eq!(p.saved.borrow().len(), 1);
}

// js: tui-reorder.test.js:331
#[tokio::test(flavor = "local")]
async fn a_run_of_moves_is_written_once_on_leaving() {
    let p = three();
    open_reorder(&p);
    p.keys(&["right", "right", "left"]);
    assert_eq!(p.saved.borrow().len(), 0);
    p.key("enter");
    flush(&p).await;
    assert_eq!(p.saved.borrow().len(), 1);
    assert_eq!(saved_values(&p, 0, "displayOrder"), [json!(1), json!(0), json!(2)]);
}

#[tokio::test(flavor = "local")]
async fn a_waiting_arrangement_is_written_by_its_timer_and_by_stop() {
    let p = three();
    open_reorder(&p);
    p.key("right");
    p.timers.fire();
    settle().await;
    assert_eq!(p.saved.borrow().len(), 1);
    p.key("right");
    p.stop();
    settle().await;
    assert_eq!(p.saved.borrow().len(), 2);
}

// js: tui-reorder.test.js:344
#[test]
fn get_status_carries_display_order() {
    let mut first = apikey("a");
    first["displayOrder"] = 1.into();
    let am = manager(&[first, apikey("b")]);
    let status = am.get_status(false);
    let shown: Vec<Option<f64>> =
        status["accounts"].as_array().unwrap().iter().map(|a| a["displayOrder"].as_f64()).collect();
    assert_eq!(shown, [Some(1.0), None]);
}

// js: tui-reorder.test.js:354
#[tokio::test(flavor = "local")]
async fn the_arrangement_is_written_to_the_entries_the_accounts_came_from() {
    let p = three();
    open_reorder(&p);
    p.key("right");
    flush(&p).await;
    assert_eq!(p.saved.borrow().len(), 1);
    assert_eq!(config_values(&p, "displayOrder"), [json!(1), json!(0), json!(2)]);
    assert_eq!(saved_values(&p, 0, "displayOrder"), [json!(1), json!(0), json!(2)]);
}

// js: tui-reorder.test.js:366
#[tokio::test(flavor = "local")]
async fn the_order_survives_a_merge_for_save_and_a_reload() {
    let p = three();
    open_reorder(&p);
    p.keys(&["right", "right"]);
    flush(&p).await;
    let arranged = shown(&p);
    assert_eq!(arranged, ["bravo", "charlie", "alpha"]);

    let accounts = p.config.borrow()["accounts"].clone();
    let disk: Vec<Value> = accounts
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            let mut a = a.clone();
            a["displayOrder"] = 99.into();
            a["importFrom"] = "/creds.json".into();
            a
        })
        .collect();
    let written =
        crate::account_pairing::merge_accounts_for_save(&accounts, &p.am.list(), &json!(disk), &Default::default());
    let written = written.as_array().unwrap();
    let order: Vec<f64> = written.iter().map(|a| a["displayOrder"].as_f64().unwrap()).collect();
    assert_eq!(order, [2.0, 0.0, 1.0]);
    assert!(written.iter().all(|a| a["importFrom"] == "/creds.json"));

    let reloaded = three();
    for (i, account) in reloaded.am.list().iter().enumerate() {
        account.update(|a| a.display_order = written[i]["displayOrder"].as_f64());
    }
    assert_eq!(shown(&reloaded), arranged);
}

// js: tui-reorder.test.js:410
#[test]
fn the_reorder_row_appears_once_there_are_two_to_arrange() {
    let has = |p: Pool| p.settings_fields(&p.s.am.rows()).iter().any(|f| f.id == "orderAccounts");
    assert!(!has(pool_of(entries(&["alpha"], &[]), None)));
    assert!(has(pool_of(entries(&["alpha", "bravo"], &[]), None)));
    assert!(!has(pool_of(entries(&["alpha", "codex"], &["codex"]), None)));
}

// js: tui-reorder.test.js:420
#[test]
fn the_reorder_footer_offers_the_move_keys() {
    let p = three();
    {
        let mut ui = p.ui.borrow_mut();
        ui.mode = Mode::Select;
        ui.sel_action = Some(SelAction::Reorder);
    }
    let foot = p.lines(100, 40).pop().unwrap();
    assert!(foot.contains("move") && foot.contains("done") && !foot.contains("remove"), "{foot}");
}

// ── tui-account-sort ──

/// Accounts with a shared weekly at half, resetting at the given time, and whatever else is set on top.
fn sorted(names: &[&str], sort: Option<&str>, resets: &[(&str, f64)], quotas: &[(&str, Value)]) -> Pool {
    let list: Vec<Value> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mut entry = if name.starts_with("codex") { codex(name) } else { member(i, name) };
            entry["id"] = format!("entry-{i}").into();
            if *name == "local" {
                entry["upstream"] = "http://127.0.0.1:18765".into();
            }
            entry
        })
        .collect();
    let p = pool_of(list, sort);
    for (i, name) in names.iter().enumerate() {
        let reset = resets.iter().find(|(n, _)| n == name).map(|(_, at)| *at);
        quota(&p.am, i as i64, json!({"unified7d": 0.5, "unified7dReset": reset}));
        for (_, patch) in quotas.iter().filter(|(n, _)| n == name) {
            quota(&p.am, i as i64, patch.clone());
        }
    }
    p
}

const ABC: [&str; 3] = ["alpha", "bravo", "charlie"];

fn descending() -> [(&'static str, f64); 3] {
    [("alpha", NOW + 5.0 * DAY), ("bravo", NOW + 3.0 * DAY), ("charlie", NOW + DAY)]
}

fn sort_field(p: &Screen) -> Option<crate::tui::settings::Field> {
    p.settings_fields(&p.am.rows()).into_iter().find(|f| f.id == "accountSort")
}

fn sort_value(p: &Screen) -> String {
    plain(&sort_field(p).unwrap().value)
}

async fn step(p: &Screen, right: bool) {
    let field = sort_field(p).unwrap();
    p.act(if right { field.right } else { field.left }.unwrap());
    settle().await;
}

// js: tui-account-sort.test.js:68
#[test]
fn the_list_stays_arranged_until_the_sort_is_on() {
    let _clock = frozen();
    assert_eq!(shown(&sorted(&ABC, None, &descending(), &[])), ["alpha", "bravo", "charlie"]);
}

// js: tui-account-sort.test.js:74
#[test]
fn weekly_reset_lists_the_soonest_first() {
    let _clock = frozen();
    assert_eq!(shown(&sorted(&ABC, Some("weekly-reset"), &descending(), &[])), ["charlie", "bravo", "alpha"]);
}

// js: tui-account-sort.test.js:83
#[test]
fn no_reading_or_a_passed_reset_lists_last() {
    let _clock = frozen();
    let resets = [("stale", NOW - HOUR), ("late", NOW + 6.0 * DAY), ("soon", NOW + HOUR)];
    let p = sorted(&["stale", "none", "late", "soon"], Some("weekly-reset"), &resets, &[]);
    assert_eq!(shown(&p), ["soon", "late", "stale", "none"]);
}

// js: tui-account-sort.test.js:94
#[test]
fn the_arranged_order_breaks_ties() {
    let _clock = frozen();
    let same = NOW + 2.0 * DAY;
    let p = sorted(&ABC, Some("weekly-reset"), &[("alpha", same), ("bravo", same)], &[]);
    for (i, order) in [(0, 2.0), (1, 1.0), (2, 0.0)] {
        p.am.account(i).unwrap().update(|a| a.display_order = Some(order));
    }
    assert_eq!(shown(&p), ["bravo", "alpha", "charlie"]);
}

/// Add a Kimi account whose only reading is its backend's windows.
fn add_kimi(p: &Pool, windows: Value) {
    let index = p.am.add_account(&json!({"id": "entry-kimi", "name": "kimi", "type": "apikey", "apiKey": "k",
        "upstream": "https://api.kimi.com/coding"}));
    set_windows(p, index, windows);
}

fn set_windows(p: &Pool, index: i64, windows: Value) {
    quota(
        &p.am,
        index,
        json!({"backend": {"label": "Plan", "text": "x", "utilization": 0.5, "at": NOW,
        "windows": windows}}),
    );
}

fn window(utilization: f64, reset: Value) -> Value {
    json!({"utilization": utilization, "resetAt": reset})
}

// js: tui-account-sort.test.js:107
#[test]
fn session_and_weekly_sorts_read_a_backend_window_reset_too() {
    let _clock = frozen();
    let quotas = [
        ("alpha", json!({"unified5h": 0.4, "unified5hReset": NOW + 4.0 * HOUR})),
        ("bravo", json!({"unified5h": 0.4, "unified5hReset": NOW + HOUR})),
    ];
    let resets = [("alpha", NOW + 3.0 * DAY), ("bravo", NOW + 5.0 * DAY)];
    let p = sorted(&ABC, Some("session-reset"), &resets, &quotas);
    add_kimi(
        &p,
        json!({"fiveHour": window(0.5, json!(NOW + 2.0 * HOUR)), "weekly": window(0.1, json!(NOW + 2.0 * DAY))}),
    );
    assert_eq!(shown(&p), ["bravo", "kimi", "alpha", "charlie"]);
    p.config.borrow_mut()["accountSort"] = "weekly-reset".into();
    assert_eq!(shown(&p), ["kimi", "alpha", "bravo", "charlie"]);
    set_windows(
        &p,
        3,
        json!({"fiveHour": window(0.5, json!(NOW + 2.0 * HOUR)), "monthly": window(0.1, json!(NOW + 2.0 * DAY))}),
    );
    assert_eq!(shown(&p), ["kimi", "alpha", "bravo", "charlie"]);
    set_windows(&p, 3, json!({"weekly": window(0.1, json!(NOW - 1000.0)), "monthly": window(0.1, json!(NOW + DAY))}));
    assert_eq!(shown(&p), ["kimi", "alpha", "bravo", "charlie"]);
    set_windows(&p, 3, json!({"weekly": window(0.1, Value::Null), "monthly": window(0.1, json!(NOW + DAY))}));
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie", "kimi"]);
}

// js: tui-account-sort.test.js:150
#[test]
fn family_sorts_fall_back_to_a_backend_weekly_window() {
    let _clock = frozen();
    let resets = [("alpha", NOW + DAY), ("bravo", NOW + 5.0 * DAY)];
    let p = sorted(&ABC, Some("sonnet-reset"), &resets, &[]);
    add_kimi(&p, json!({"weekly": window(0.1, json!(NOW + 2.0 * DAY))}));
    assert_eq!(shown(&p), ["alpha", "kimi", "bravo", "charlie"]);
}

// js: tui-account-sort.test.js:161
#[test]
fn session_reset_lists_an_unopened_window_last() {
    let _clock = frozen();
    let quotas = [
        ("bravo", json!({"unified5h": 0.4, "unified5hReset": NOW + 4.0 * HOUR})),
        ("charlie", json!({"unified5h": 0.9, "unified5hReset": NOW + HOUR})),
    ];
    let resets = [("alpha", NOW + DAY), ("bravo", NOW + 3.0 * DAY), ("charlie", NOW + 5.0 * DAY)];
    let p = sorted(&ABC, Some("session-reset"), &resets, &quotas);
    assert_eq!(shown(&p), ["charlie", "bravo", "alpha"]);
}

fn family_sort(sort: &str, key: &str) {
    let _clock = frozen();
    let patch = |used: f64, ahead: f64| {
        let mut patch = serde_json::Map::new();
        patch.insert(key.to_string(), used.into());
        patch.insert(format!("{key}Reset"), (NOW + ahead).into());
        Value::Object(patch)
    };
    let quotas = [("own-late", patch(0.3, 4.0 * DAY)), ("own-soon", patch(0.8, DAY))];
    let resets = [("own-late", NOW + HOUR), ("none", NOW + 2.0 * DAY), ("own-soon", NOW + 6.0 * DAY)];
    let p = sorted(&["own-late", "none", "own-soon"], Some(sort), &resets, &quotas);
    assert_eq!(shown(&p), ["own-soon", "none", "own-late"]);
}

// js: tui-account-sort.test.js:180
#[test]
fn f7_and_s7_reset_read_the_familys_own_weekly_bucket() {
    family_sort("fable-reset", "unified7dFable");
    family_sort("sonnet-reset", "unified7dSonnet");
}

// js: tui-account-sort.test.js:198
#[test]
fn provider_groups_and_locally_served_rows_keep_their_places() {
    let _clock = frozen();
    let resets =
        [("codex-a", NOW + HOUR), ("claude-a", NOW + 4.0 * DAY), ("local", NOW + 2.0 * HOUR), ("claude-b", NOW + DAY)];
    let p = sorted(&["codex-a", "claude-a", "local", "claude-b"], Some("weekly-reset"), &resets, &[]);
    assert_eq!(shown(&p), ["claude-b", "claude-a", "local", "codex-a"]);
}

// js: tui-account-sort.test.js:212
#[test]
fn an_unknown_sort_value_reads_as_arranged() {
    let _clock = frozen();
    let resets = [("alpha", NOW + 5.0 * DAY), ("charlie", NOW + DAY)];
    let p = sorted(&ABC, Some("sideways"), &resets, &[]);
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    assert_eq!(sort_value(&p), "arranged");
}

// js: tui-account-sort.test.js:221
#[tokio::test(flavor = "local")]
async fn the_reorder_screen_shows_and_edits_the_arrangement() {
    let _clock = frozen();
    let p = sorted(&ABC, Some("weekly-reset"), &descending(), &[]);
    assert_eq!(shown(&p), ["charlie", "bravo", "alpha"]);
    open_reorder(&p);
    assert_eq!(p.ui.borrow().sel_action, Some(SelAction::Reorder));
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    p.key("right");
    assert_eq!(shown(&p), ["bravo", "alpha", "charlie"]);
    p.key("enter");
    flush(&p).await;
    assert_eq!(orders(&p.am), [Some(1.0), Some(0.0), Some(2.0)]);
    let last = p.saved.borrow().len() - 1;
    assert_eq!(saved_values(&p, last, "displayOrder"), [json!(1), json!(0), json!(2)]);
    assert_eq!(shown(&p), ["charlie", "bravo", "alpha"]);
}

fn saved_sort(p: &Screen) -> Value {
    p.saved.borrow().last().unwrap()["accountSort"].clone()
}

// js: tui-account-sort.test.js:250
#[tokio::test(flavor = "local")]
async fn the_settings_row_cycles_the_sort_and_saves_it() {
    let _clock = frozen();
    let p = sorted(&ABC, None, &descending(), &[]);
    assert_eq!(sort_value(&p), "arranged");
    step(&p, true).await;
    step(&p, true).await;
    assert_eq!(p.config.borrow()["accountSort"], "weekly-reset");
    assert_eq!(sort_value(&p), "weekly reset");
    assert_eq!(shown(&p), ["charlie", "bravo", "alpha"]);
    assert_eq!(saved_sort(&p), "weekly-reset");
    step(&p, false).await;
    step(&p, false).await;
    assert_eq!(p.config.borrow()["accountSort"], "arranged");
    assert_eq!(shown(&p), ["alpha", "bravo", "charlie"]);
    assert_eq!(saved_sort(&p), "arranged");
}

// js: tui-account-sort.test.js:269
#[tokio::test(flavor = "local")]
async fn the_row_cycles_every_sort_and_wraps_both_ways() {
    let p = three();
    let mut seen = Vec::new();
    for _ in 0..5 {
        step(&p, true).await;
        seen.push(p.config.borrow()["accountSort"].as_str().unwrap().to_string());
    }
    assert_eq!(seen, ["session-reset", "weekly-reset", "sonnet-reset", "fable-reset", "arranged"]);
    step(&p, false).await;
    assert_eq!(p.config.borrow()["accountSort"], "fable-reset");
    assert_eq!(sort_value(&p), "F7 reset");
}

// js: tui-account-sort.test.js:280
#[tokio::test(flavor = "local")]
async fn a_save_that_fails_puts_the_old_sort_back() {
    let p = three();
    p.save_error.replace(Some("disk full".into()));
    step(&p, true).await;
    assert!(p.config.borrow().get("accountSort").is_none());
    assert_eq!(sort_value(&p), "arranged");
}

// js: tui-account-sort.test.js:287
#[test]
fn the_sort_row_appears_with_two_accounts_and_is_drawn() {
    assert!(sort_field(&pool_of(entries(&["alpha"], &[]), None)).is_none());
    let p = pool_of(entries(&["alpha", "bravo"], &[]), None);
    let rows = p.s.am.rows();
    let at = p.settings_fields(&rows).iter().position(|f| f.id == "accountSort").unwrap();
    let mut lines = Vec::new();
    let mut ui = p.ui.borrow_mut();
    ui.set_idx = at;
    let selected = p.render_settings(&mut ui, &rows, &mut lines);
    let line = plain(&lines[usize::try_from(selected).unwrap()]);
    assert!(regex_lite::Regex::new(r"Sort accounts\s+arranged").unwrap().is_match(&line), "{line}");
}
