//! `tui-route-selection`, `tui-routes`, `tui-hostile-input` and `tui-error-reason`.

use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::account_manager::{AccountManager, AccountStatus};
use crate::tui::text::{scrub_line, truncate};
use crate::tui::{Mode, SelAction};

// js: tui-route-selection.test.js:6
#[test]
fn a_rejected_route_pin_reports_the_reason_and_leaves_the_picker_open() {
    let routes = json!([{"name": "fable", "match": ["claude-fable*"], "accounts": ["allowed"]}]);
    let am = manager_routed(&[apikey("allowed"), apikey("outside")], routes);
    let s = screen(am.clone());
    s.keys(&["s", "down", "tab"]);
    assert_eq!(s.ui.borrow().sel_route.as_ref().unwrap()["name"], "fable");
    s.key("enter");
    assert_eq!(s.ui.borrow().mode, Mode::Select);
    assert!(s.log().iter().any(|m| m.contains("Can't pin:") && m.contains("does not allow")), "{:?}", s.log());
    assert!(am.get_route_pin("fable").is_none());
    assert_eq!(am.current_index.get(), 0);
}

// ── tui-routes ──

fn editor(routes: Value) -> (Screen, Rc<AccountManager>) {
    let am = manager_routed(&[apikey("a"), apikey("b")], routes.clone());
    let mut config = base_config();
    config["routes"] = routes;
    (screen_with(am.clone(), config, |_| {}), am)
}

fn mode(s: &Screen) -> Mode {
    s.ui.borrow().mode
}

fn type_keys(s: &Screen, text: &str) {
    for c in text.chars() {
        s.key(&c.to_string());
    }
}

fn open_routes(s: &Screen) {
    s.key("g");
    let fields = s.settings_fields(&s.am.rows());
    for _ in 0..fields.iter().position(|f| f.id == "routes").unwrap() {
        s.key("down");
    }
    s.key("enter");
}

fn routes_of(s: &Screen) -> Value {
    s.config.borrow()["routes"].clone()
}

fn applied(am: &Rc<AccountManager>) -> Vec<String> {
    am.get_routes().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect()
}

fn multi(s: &Screen) -> bool {
    s.ui.borrow().pick.as_ref().unwrap().multi
}

// js: tui-routes.test.js:59
#[tokio::test(flavor = "local")]
async fn adding_walks_name_glob_accounts_bucket_and_persists() {
    let (s, am) = editor(json!([]));
    open_routes(&s);
    assert_eq!(mode(&s), Mode::Routes);
    s.key("a");
    assert_eq!(mode(&s), Mode::Input);
    assert!(s.ui.borrow().input_prompt.contains("Route name"));
    type_keys(&s, "fable");
    s.key("enter");
    assert!(s.ui.borrow().input_prompt.contains("glob"));
    type_keys(&s, "*fable*");
    s.key("enter");
    assert_eq!(mode(&s), Mode::Pick);
    assert!(multi(&s));
    s.keys(&["down", " ", "enter"]);
    assert_eq!(mode(&s), Mode::Pick);
    assert!(!multi(&s));
    s.key("enter");
    assert_eq!(mode(&s), Mode::Pick);
    s.key("enter");
    settle().await;
    let expected = json!([{"name": "fable", "match": ["*fable*"], "accounts": ["b"]}]);
    assert_eq!(routes_of(&s), expected);
    assert_eq!(applied(&am), ["fable"]);
    assert_eq!(s.saved.borrow().last().unwrap()["routes"], expected);
    assert_eq!(mode(&s), Mode::Routes);
}

// js: tui-routes.test.js:93
#[tokio::test(flavor = "local")]
async fn a_blank_name_cancels_without_creating_a_route() {
    let (s, _) = editor(json!([]));
    open_routes(&s);
    s.keys(&["a", "enter"]);
    settle().await;
    assert_eq!(routes_of(&s), json!([]));
    assert_eq!(mode(&s), Mode::Routes);
    assert!(s.logged("Route name required — cancelled"));
}

// js: tui-routes.test.js:102
#[tokio::test(flavor = "local")]
async fn editing_prefills_the_pickers_from_the_route() {
    let (s, _) = editor(json!([{"name": "fable", "match": ["*fable*"], "accounts": ["b"]}]));
    open_routes(&s);
    s.ui.borrow_mut().route_idx = 0;
    s.key("e");
    assert_eq!(s.ui.borrow().input_buf, "fable");
    s.key("enter");
    assert_eq!(s.ui.borrow().input_buf, "*fable*");
    s.key("enter");
    assert_eq!(mode(&s), Mode::Pick);
    assert_eq!(s.ui.borrow().pick.as_ref().unwrap().sel.iter().collect::<Vec<_>>(), ["b"]);
    s.keys(&[" ", "enter"]);
    s.keys(&["down", "down", "enter"]);
    let items = &s.ui.borrow().pick.as_ref().unwrap().items.clone();
    for _ in 0..items.iter().position(|it| it.value == "magenta").unwrap() {
        s.key("down");
    }
    s.key("enter");
    settle().await;
    let expected = json!([{"name": "fable", "match": ["*fable*"], "accounts": ["a", "b"],
        "bucket": "unified7dFable", "color": "magenta"}]);
    assert_eq!(routes_of(&s), expected);
}

// js: tui-routes.test.js:132
#[tokio::test(flavor = "local")]
async fn defaults_omit_the_keys() {
    let (s, _) = editor(json!([]));
    open_routes(&s);
    s.key("a");
    type_keys(&s, "r");
    s.key("enter");
    type_keys(&s, "*opus*");
    s.keys(&["enter", "enter", "enter", "enter"]);
    settle().await;
    assert_eq!(routes_of(&s), json!([{"name": "r", "match": ["*opus*"]}]));
}

fn family(name: &str) -> Value {
    json!({"name": name, "match": [format!("*{name}*")], "color": "red"})
}

fn pin_name(am: &Rc<AccountManager>, route: &str) -> Option<String> {
    am.get_route_pin(route).map(|a| a.name())
}

fn target(s: &Screen) -> Option<String> {
    s.ui.borrow().sel_route.as_ref().map(|r| r["name"].as_str().unwrap().to_string())
}

// js: tui-routes.test.js:144
#[test]
fn tab_targets_a_route_and_enter_pins_the_highlighted_account() {
    let (s, am) = editor(json!([family("fable")]));
    s.key("s");
    assert_eq!(mode(&s), Mode::Select);
    assert_eq!(target(&s), None);
    s.key("tab");
    assert_eq!(target(&s).as_deref(), Some("fable"));
    s.keys(&["down", "enter"]);
    assert_eq!(pin_name(&am, "fable").as_deref(), Some("b"));
    assert_eq!(mode(&s), Mode::Normal);
}

// js: tui-routes.test.js:162
#[test]
fn enter_on_the_current_pin_clears_it() {
    let (s, am) = editor(json!([family("fable")]));
    am.set_route_pin("fable", 0).unwrap();
    s.keys(&["s", "tab", "enter"]);
    assert_eq!(pin_name(&am, "fable"), None);
    assert!(s.logged("Unpinned route \"fable\""));
    assert_eq!(mode(&s), Mode::Normal);
}

// js: tui-routes.test.js:177
#[test]
fn tab_is_inert_for_remove_and_toggle() {
    let (s, _) = editor(json!([family("fable")]));
    s.keys(&["r", "tab"]);
    assert_eq!(target(&s), None);
}

// js: tui-routes.test.js:185
#[test]
fn left_and_right_cycle_the_pin_target_and_wrap() {
    let (s, _) = editor(json!([family("fable"), family("sonnet")]));
    s.key("s");
    let step = |key: &str| {
        s.key(key);
        target(&s)
    };
    assert_eq!(target(&s), None);
    for (key, expected) in [
        ("right", Some("fable")),
        ("right", Some("sonnet")),
        ("right", None),
        ("left", Some("sonnet")),
        ("left", Some("fable")),
        ("left", None),
    ] {
        assert_eq!(step(key).as_deref(), expected, "after {key}");
    }
}

// js: tui-routes.test.js:208
#[test]
fn left_and_right_are_inert_for_toggle() {
    let (s, _) = editor(json!([family("fable")]));
    s.keys(&["d", "right", "left"]);
    assert_eq!(target(&s), None);
}

fn metering(names: &[&str], sonnet: bool) -> Rc<AccountManager> {
    let am = manager(&names.iter().map(|n| oauth(n)).collect::<Vec<_>>());
    let future = NOW + 7.0 * DAY;
    for i in 0..names.len() {
        quota(
            &am,
            i as i64,
            json!({"unified5h": 0.1, "unified5hReset": future, "unified7d": 0.1, "unified7dReset": future,
                "unified7dFable": 0.2, "unified7dFableReset": future}),
        );
        if sonnet {
            quota(&am, i as i64, json!({"unified7dSonnet": 0.2, "unified7dSonnetReset": future}));
        }
    }
    am
}

/// `_renderAcct` with the family targets given.
fn row(s: &Screen, idx: usize, fable: Option<usize>) -> String {
    use crate::tui::render::{Budget, Layout};
    let rows = s.am.rows();
    let rows = s.am.drawn_rows(rows, &(0..s.am.len()).collect::<Vec<_>>());
    let budget = Budget {
        bw: 8,
        show_both: true,
        show_family: true,
        any_fable: true,
        any_sonnet: true,
        slack: 0,
        short_bar: true,
        route_tags: true,
        complete: true,
        stages: [0; 3],
    };
    let layout = Layout {
        routes: s.am.routes(),
        gen_routes: Vec::new(),
        budgets: [(crate::tui::columns::row_category(&rows[idx]), budget)].into(),
        name_w: 12,
        fable_target: fable,
        sonnet_target: None,
        compact: false,
        width: 100,
        complete: true,
        stages: [0; 3],
    };
    let current = s.current_rows(&rows);
    s.render_row(&s.ui.borrow(), &rows, idx, &layout, &current)
}

// js: tui-routes.test.js:216
#[test]
fn the_f7_marker_sits_on_exactly_one_account() {
    let _clock = frozen();
    let am = metering(&["a", "b", "c"], false);
    quota(&am, 0, json!({"unified7dFable": 1.0}));
    let s = screen(am.clone());
    s.ui.borrow_mut().sel_idx = -1;
    let fable = am
        .preview_route_index(Some("claude-fable-5"), crate::provider::Provider::Anthropic)
        .and_then(|i| usize::try_from(i).ok());
    let rows: Vec<String> = (0..3).map(|i| plain(&row(&s, i, fable))).collect();
    let marker = regex_lite::Regex::new(r"►\s*F7").unwrap();
    assert_eq!(rows.iter().filter(|r| marker.is_match(r)).count(), 1, "{rows:#?}");
    assert!(!marker.is_match(&rows[0]));
    assert!(rows[0].contains("⊘F"), "{}", rows[0]);
}

// js: tui-routes.test.js:242
#[tokio::test(flavor = "local")]
async fn delete_removes_the_selected_route() {
    let (s, am) = editor(json!([{"name": "fable", "match": ["*fable*"]}, {"name": "bulk", "match": ["*opus*"]}]));
    open_routes(&s);
    s.ui.borrow_mut().route_idx = 0;
    s.key("d");
    settle().await;
    assert_eq!(routes_of(&s), json!([{"name": "bulk", "match": ["*opus*"]}]));
    assert_eq!(applied(&am), ["bulk"]);
    assert!(s.logged("Route \"fable\" deleted"));
}

// js: tui-routes.test.js:255
#[test]
fn targeting_a_family_route_moves_the_cursor_to_its_bar() {
    let _clock = frozen();
    let am = metering(&["a", "b"], true);
    let routes = am.get_routes();
    let named = |name: &str| routes.iter().find(|r| r["name"] == name).cloned();
    let (fable, sonnet) = (named("fable").unwrap(), named("sonnet").unwrap());
    let s = screen(am.clone());
    {
        let mut ui = s.ui.borrow_mut();
        ui.mode = Mode::Select;
        ui.sel_action = Some(SelAction::Switch);
        ui.sel_idx = 1;
    }
    let cyan = "\x1b[36m>\x1b[0m";
    let dim = "\x1b[2m>\x1b[0m";
    let bright = row(&s, 1, None);
    assert!(bright.starts_with(&format!(" {cyan}")));
    assert!(!regex_lite::Regex::new(r">\s*►?\s*F7").unwrap().is_match(&plain(&bright)));
    let width = plain(&bright).chars().count();

    s.ui.borrow_mut().sel_route = Some(fable.clone());
    let at_fable = row(&s, 1, None);
    assert!(at_fable.starts_with(&format!(" {dim}")));
    assert!(at_fable.contains(&format!("{cyan} F7")), "{:?}", plain(&at_fable));
    assert_eq!(plain(&at_fable).chars().count(), width);
    assert!(!row(&s, 0, None).contains('>'));

    s.ui.borrow_mut().sel_route = Some(sonnet);
    let at_sonnet = row(&s, 1, None);
    assert!(at_sonnet.contains(&format!("{cyan} S7")));
    assert!(!at_sonnet.contains(&format!("{cyan} F7")));

    s.ui.borrow_mut().sel_route = Some(fable);
    assert!(plain(&row(&s, 1, Some(1))).contains(">►F7"));

    am.account(1).unwrap().update(|a| a.quota.unified_7d_fable = None);
    assert!(row(&s, 1, None).starts_with(&format!(" {cyan}")));
}

// ── tui-hostile-input ──

const CLIP: &str = "\x1b]52;c;aGVsbG8=\x07";
const CLEAR: &str = "\x1b[2J";

fn hostile_model() -> String {
    format!("claude-{CLIP}{CLEAR}\u{9b}2J\x07evil")
}

fn leaks(text: &str) -> bool {
    text.contains(['\x1b', '\x07', '\u{9b}'])
}

fn end_with(model: Option<String>, session: &str) -> ActivityInfo {
    ActivityInfo {
        account: Some("a".into()),
        status: Some(200),
        model,
        session_id: Some(session.into()),
        ..request("POST", "/v1/messages")
    }
}

// js: tui-hostile-input.test.js:56
#[tokio::test(flavor = "local")]
async fn a_hostile_model_string_is_drawn_without_its_escapes() {
    let s = screen(manager(&[oauth("a")]));
    let start = ActivityInfo { session_id: Some("abc123def".into()), ..request("POST", "/v1/messages") };
    s.on_request_start(1, &start);
    s.on_request_model(1, &ActivityInfo { model: Some(hostile_model()), ..ActivityInfo::default() });
    let live = s.frame(120, 30);
    assert!(super::screens::foreign_escapes(&live).is_empty(), "{live:?}");
    assert!(live.contains("claude-"));
    s.on_request_end(1, &end_with(Some(hostile_model()), "abc123def"));
    assert!(s.ui.borrow().active.is_empty());
    let line = s.log()[0].clone();
    assert!(!leaks(&line) && line.contains("claude-"), "{line:?}");
    assert!(super::screens::foreign_escapes(&s.frame(120, 30)).is_empty());
}

// js: tui-hostile-input.test.js:74
#[tokio::test(flavor = "local")]
async fn the_request_path_and_method_are_cut_down_on_ingress() {
    let s = screen(manager(&[oauth("a")]));
    s.on_request_start(1, &request(&format!("POST{CLEAR}"), &format!("/v1/{CLIP}messages\r\nforged")));
    let info = s.ui.borrow().active[&1].info.clone();
    assert_eq!(info.method.as_deref(), Some("POST"));
    let path = info.path.unwrap();
    assert!(!path.contains(['\x1b', '\x07', '\r', '\n']) && path.contains("forged"), "{path:?}");
    s.on_request_start(2, &request("GET", &format!("/{}", "x".repeat(5000))));
    assert!(s.ui.borrow().active[&2].info.path.as_ref().unwrap().len() <= 256);
}

// js: tui-hostile-input.test.js:88
#[test]
fn add_log_keeps_its_own_colour_and_drops_every_other_escape() {
    let s = screen(manager(&[oauth("a")]));
    s.add_log(&format!("\x1b[36mtag\x1b[0m {CLIP}{CLEAR}done"));
    assert_eq!(s.log.borrow()[0].msg, "\x1b[36mtag\x1b[0m done");
}

#[test]
fn scrub_line_and_truncate_refuse_other_escapes() {
    assert_eq!(scrub_line(&format!("a{CLIP}b{CLEAR}c\u{9b}d\x07e")), "abcde");
    assert_eq!(scrub_line("\x1b]0;title\x1b\\x"), "x");
    let cut = truncate(&format!("\x1b[31m{CLIP}red{CLEAR}\x07"), 20);
    assert!(!plain(&cut).contains(['\x1b', '\x07']));
    assert!(cut.starts_with("\x1b[31m"));
}

// js: tui-hostile-input.test.js:105
#[tokio::test(flavor = "local")]
async fn a_session_id_outside_the_safe_shape_is_not_drawn_raw() {
    let s = screen(manager(&[oauth("a")]));
    s.on_request_end(1, &end_with(None, "\u{9b}2Jab\x1b[2Jcdef"));
    let line = s.log()[0].clone();
    assert!(!line.contains(['\x1b', '\u{9b}']) && line.contains("2Jab"), "{line:?}");
    s.on_request_end(2, &end_with(None, "f00dbeef-1234"));
    assert!(s.log()[0].contains("f00dbe "));
}

// ── tui-error-reason ──

/// The drawn lines of the account list.
fn listed(s: &Screen, width: usize) -> Vec<String> {
    let lines = s.lines(width, 40);
    let end = lines.iter().position(|l| l.starts_with(" Activity") || l.starts_with(" Messages")).unwrap();
    lines[3..end].iter().filter(|l| !l.trim().is_empty()).cloned().collect()
}

fn lapsed(name: &str) -> Value {
    let mut account = oauth(name);
    account["expiresAt"] = json!(now() - 1000.0);
    account
}

/// A pool whose refreshes upstream rejects, its first account's refresh already tried.
async fn refused_refresh(entries: &[Value]) -> Rc<AccountManager> {
    let options = crate::account_manager::ManagerOptions {
        refresh_fn: Some(Rc::new(|_, _| {
            Box::pin(async { Err(crate::error::Error::new("Token refresh failed (400)").with_status(400)) })
        })),
        ..Default::default()
    };
    let am = AccountManager::new(entries, json!(0.98), options);
    am.ensure_token_fresh(0, false).await;
    am
}

async fn dead_and_fine() -> Rc<AccountManager> {
    refused_refresh(&[lapsed("dead@x.com"), oauth("fine@x.com")]).await
}

fn row_of(lines: &[String], name: &str) -> usize {
    lines.iter().position(|l| l.contains(name)).unwrap()
}

const RELOGIN: &str = "needs a re-login: upstream rejected its refresh token (400) — run: teamrouter login";

// js: tui-error-reason.test.js:57
#[tokio::test(flavor = "local")]
async fn a_rejected_refresh_reads_re_login_with_the_reason_under_the_row() {
    let lines = listed(&screen(dead_and_fine().await), 140);
    let at = row_of(&lines, "dead@x.com");
    assert!(lines[at].contains("re-login") && !lines[at].contains(" error "), "{}", lines[at]);
    assert!(lines[at + 1].contains(RELOGIN), "{lines:#?}");
    assert!(lines[at + 2].contains("fine@x.com"));
}

// js: tui-error-reason.test.js:66
#[test]
fn a_token_refused_with_nothing_to_refresh_reads_re_login() {
    let mut entry = oauth("k@x.com");
    entry.as_object_mut().unwrap().remove("refreshToken");
    let am = manager(&[entry]);
    am.mark_credential_rejected(0, "upstream rejected its token (401) and it has no refresh token");
    let lines = listed(&screen(am), 140);
    assert!(lines[0].contains("re-login"));
    assert!(
        lines[1].contains("upstream rejected its token (401) and it has no refresh token — run: teamrouter login"),
        "{lines:#?}"
    );
}

fn attached(status: &Value) -> Screen {
    screen_with(remote(status), base_config(), |o| o.remote = true)
}

// js: tui-error-reason.test.js:74
#[tokio::test(flavor = "local")]
async fn attach_mode_reads_the_code_off_the_status_payload() {
    let mut status = dead_and_fine().await.get_status(false);
    let mut drawn = |code: &str| {
        status["accounts"][0]["errorReason"]["code"] = code.into();
        listed(&attached(&status), 140)
    };
    let lines = drawn("account_on_hold");
    assert!(lines[0].contains("on hold"));
    assert!(
        lines[1].contains(
            "refused by upstream: upstream rejected its refresh token (400) — once resolved, run: teamrouter login"
        ),
        "{lines:#?}"
    );
    let lines = drawn("verification_required");
    assert!(lines[0].contains("refused"));
    assert!(lines[1].contains("refused by upstream"));
    let lines = drawn("toString");
    assert!(lines[0].contains(" error "), "{}", lines[0]);
    assert!(!["re-login", "on hold", "function"].iter().any(|w| lines[0].contains(w)));
}

// js: tui-error-reason.test.js:97
#[tokio::test(flavor = "local")]
async fn a_malformed_reason_off_the_wire_neither_panics_nor_reaches_the_terminal_raw() {
    let mut status = dead_and_fine().await.get_status(false);
    status["accounts"][0]["errorReason"] = json!({"code": "refresh_rejected", "detail": {"toString": null},
        "remedy": "teamrouter login\x1b[2J"});
    let s = attached(&status);
    let rows = s.am.rows();
    let layout = s.list_layout(&rows, &[0, 1], 140, None, false);
    let why = s.row_lines(&s.ui.borrow(), &rows, 0, &layout, &Default::default()).remove(1);
    assert!(!why.contains("\x1b[2J"));
    assert!(plain(&why).contains("run: teamrouter login"));
}

// js: tui-error-reason.test.js:110
#[tokio::test(flavor = "local")]
async fn attach_mode_keeps_a_refusals_whole_appeal_link() {
    let mut status = dead_and_fine().await.get_status(false);
    let link = format!("https://claude.ai/restricted?case={}", "c".repeat(300));
    let reason = &mut status["accounts"][0]["errorReason"];
    reason["code"] = "account_on_hold".into();
    reason["detail"] = format!("On hold. Appeal: {link}").into();
    reason["link"] = link.clone().into();
    let am = remote(&status);
    let kept = am.borrow().accounts[0]["errorReason"].clone();
    assert_eq!(kept["link"], link);
    assert_eq!(kept["detail"], format!("On hold. Appeal: {link}"));
}

// js: tui-error-reason.test.js:120
#[test]
fn an_error_with_no_reason_keeps_the_bare_cell_and_the_status_line() {
    let am = manager(&[oauth("old@x.com"), oauth("fine@x.com")]);
    am.account(0).unwrap().update(|a| a.status = AccountStatus::Error);
    let lines = listed(&screen(am), 140);
    assert!(lines[0].contains(" error "), "{}", lines[0]);
    assert!(lines[1].contains("account error (see logs)"), "{lines:#?}");
    assert!(lines[2].contains("fine@x.com"));
}

// js: tui-error-reason.test.js:129
#[tokio::test(flavor = "local")]
async fn a_cap_that_bars_the_account_first_is_what_the_cell_says() {
    let am = dead_and_fine().await;
    am.account(0).unwrap().update(|a| a.max_usage = json!(0.5));
    quota(&am, 0, json!({"unified7d": 0.6, "unified7dReset": now() + HOUR}));
    let lines = listed(&screen(am), 140);
    assert!(lines[0].contains("capped"), "{}", lines[0]);
    assert!(lines[1].contains("fine@x.com"), "{lines:#?}");
}

// js: tui-error-reason.test.js:138
#[tokio::test(flavor = "local")]
async fn in_split_panes_the_reason_line_stays_in_its_own_pane() {
    let am = refused_refresh(&[lapsed("dead@x.com"), oauth("b@x.com"), codex("k@x.com")]).await;
    let lines = listed(&screen(am), 220);
    assert!(lines[0].contains('│'));
    let left = |l: &String| l.split(" │ ").next().unwrap().to_string();
    let at = lines.iter().position(|l| left(l).contains("dead@x.com")).unwrap();
    let next = lines.iter().position(|l| left(l).contains("b@x.com")).unwrap();
    assert!(left(&lines[at]).contains("re-login"));
    let why: Vec<String> = lines[at + 1..next].iter().map(|l| left(l).trim().to_string()).collect();
    assert!(why.join(" ").contains(RELOGIN), "{why:?}");
}

// js: tui-error-reason.test.js:152
#[tokio::test(flavor = "local")]
async fn live_the_line_says_whether_the_account_bills_on_extra_usage() {
    let am = dead_and_fine().await;
    let s = screen(am);
    let rows = s.am.rows();
    let mut rows = s.am.drawn_rows(rows, &[0, 1]);
    // As the sample's stubbed `am.onExtraUsage`: the manager's answer for the first account.
    rows[0]["onExtraUsage"] = true.into();
    let layout = s.list_layout(&rows, &[0, 1], 140, None, false);
    let lines = s.row_lines(&s.ui.borrow(), &rows, 0, &layout, &Default::default());
    let text = lines[1..].iter().map(|l| plain(l).trim().to_string()).collect::<Vec<_>>().join(" ");
    assert!(text.contains("serving on extra usage (paid overage), billing"), "{text}");
}
