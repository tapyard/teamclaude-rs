//! `tui-accounts`, `tui-account-order`, `tui-account-proxy` and `tui-account-crossing`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::account_manager::AccountManager;
use crate::account_routing::{RoutingCheck, RoutingProxy};
use crate::tui::{Mode, SelAction};

/// A fleet of `entries` whose config rows pair with them by id.
fn paired(entries: Vec<Value>, adjust: impl FnOnce(&mut crate::tui::TuiOptions)) -> (Screen, Rc<AccountManager>) {
    let entries: Vec<Value> = entries
        .into_iter()
        .enumerate()
        .map(|(i, mut e)| {
            if e["id"].is_null() {
                e["id"] = format!("entry-{i}").into();
            }
            e
        })
        .collect();
    let am = manager(&entries);
    let mut config = base_config();
    config["accounts"] = json!(entries);
    (screen_with(am.clone(), config, adjust), am)
}

fn one() -> (Screen, Rc<AccountManager>) {
    paired(vec![oauth("a")], |_| {})
}

fn type_keys(s: &Screen, text: &str) {
    for c in text.chars() {
        s.key(&c.to_string());
    }
}

/// Open a settings row by its id.
fn open_row(s: &Screen, id: &str) {
    s.key("g");
    let fields = s.settings_fields(&s.am.rows());
    for _ in 0..fields.iter().position(|f| f.id == id).unwrap() {
        s.key("down");
    }
    s.key("enter");
}

fn mode(s: &Screen) -> Mode {
    s.ui.borrow().mode
}

/// A probe hook counting its calls, failing when told to.
fn probing(calls: Rc<Cell<usize>>, failure: Option<&'static str>) -> crate::tui::AsyncHook<crate::error::Result<()>> {
    Rc::new(move || {
        calls.set(calls.get() + 1);
        Box::pin(async move { failure.map_or(Ok(()), |m| Err(crate::error::Error::new(m))) })
    })
}

// js: tui-accounts.test.js:52
#[tokio::test(flavor = "local")]
async fn the_add_and_remove_shortcuts_are_gone_from_normal_mode() {
    let (s, _) = one();
    s.key("a");
    assert_eq!(mode(&s), Mode::Normal);
    s.key("r");
    assert_eq!(mode(&s), Mode::Normal);
}

// js: tui-accounts.test.js:60
#[tokio::test(flavor = "local")]
async fn p_probes_quota_on_all_accounts_and_logs_the_result() {
    let calls: Rc<Cell<usize>> = Rc::default();
    let probe = probing(calls.clone(), None);
    let (s, _) = paired(vec![oauth("a")], |o| o.probe_quota = Some(probe));
    s.key("p");
    settle().await;
    assert_eq!(calls.get(), 1);
    assert_eq!(mode(&s), Mode::Normal);
    assert!(s.logged("Refreshing quota on 1 account..."));
    assert!(s.logged("Quota refresh complete"));
}

// js: tui-accounts.test.js:70
#[tokio::test(flavor = "local")]
async fn p_reports_when_there_is_nothing_to_probe() {
    let calls: Rc<Cell<usize>> = Rc::default();
    let probe = probing(calls.clone(), None);
    let (s, _) = paired(vec![apikey("k")], |o| o.probe_quota = Some(probe));
    s.key("p");
    settle().await;
    assert_eq!(calls.get(), 0);
    assert!(s.logged("No OAuth accounts to probe"));
}

// js: tui-accounts.test.js:78
#[tokio::test(flavor = "local")]
async fn a_probe_failure_is_logged_and_a_re_press_probes_again() {
    let calls: Rc<Cell<usize>> = Rc::default();
    let probe = probing(calls.clone(), Some("boom"));
    let (s, _) = paired(vec![oauth("a")], |o| o.probe_quota = Some(probe));
    s.key("p");
    settle().await;
    assert!(s.logged("Quota refresh failed: boom"));
    s.key("p");
    settle().await;
    assert_eq!(calls.get(), 2);
}

// js: tui-accounts.test.js:89
#[tokio::test(flavor = "local")]
async fn adding_an_api_key_adds_the_account_and_returns_to_settings() {
    let (s, am) = one();
    open_row(&s, "addAccount");
    assert_eq!(mode(&s), Mode::Add);
    s.key("k");
    assert_eq!(mode(&s), Mode::Input);
    type_keys(&s, "sk-test");
    s.key("enter");
    settle().await;
    assert_eq!(mode(&s), Mode::Settings);
    assert_eq!(am.list().len(), 2);
    let config = s.config.borrow();
    assert_eq!(config["accounts"].as_array().unwrap().last().unwrap()["type"], "apikey");
}

// js: tui-accounts.test.js:104
#[tokio::test(flavor = "local")]
async fn esc_backs_out_of_the_add_chooser_to_settings() {
    let (s, _) = one();
    open_row(&s, "addAccount");
    s.key("esc");
    assert_eq!(mode(&s), Mode::Settings);
}

// js: tui-accounts.test.js:111
#[tokio::test(flavor = "local")]
async fn removing_the_picked_account_returns_to_settings() {
    let (s, am) = paired(vec![oauth("a"), oauth("b")], |_| {});
    open_row(&s, "removeAccount");
    assert_eq!(mode(&s), Mode::Select);
    assert_eq!(s.ui.borrow().sel_action, Some(SelAction::Remove));
    s.key("down");
    s.key("enter");
    settle().await;
    assert_eq!(am.list().iter().map(|a| a.name()).collect::<Vec<_>>(), ["a"]);
    assert_eq!(s.config.borrow()["accounts"].as_array().unwrap().len(), 1);
    assert!(s.logged("Removed account \"b\""));
    assert_eq!(mode(&s), Mode::Settings);
}

// js: tui-accounts.test.js:130
#[tokio::test(flavor = "local")]
async fn the_remove_row_is_absent_without_accounts() {
    let (none, _) = paired(vec![], |_| {});
    let ids: Vec<&str> = none.settings_fields(&none.am.rows()).iter().map(|f| f.id).collect();
    assert!(!ids.contains(&"removeAccount"));
    assert!(ids.contains(&"addAccount"));
    let (s, _) = one();
    open_row(&s, "removeAccount");
    s.key("esc");
    assert_eq!(mode(&s), Mode::Settings);
}

// js: tui-accounts.test.js:141
#[tokio::test(flavor = "local")]
async fn the_event_logging_setting_cycles_and_writes_config() {
    let (s, _) = one();
    s.config.borrow_mut()["eventLogging"] = "hide".into();
    for (dir, expected) in [(1, "block"), (1, "show"), (-1, "block")] {
        s.cycle_event_logging(dir);
        settle().await;
        assert_eq!(s.config.borrow()["eventLogging"], expected);
    }
}

// js: tui-accounts.test.js:152
#[tokio::test(flavor = "local")]
async fn the_blocked_models_editor_adds_and_deletes_a_glob() {
    let (s, _) = one();
    open_row(&s, "blocklist");
    assert_eq!(mode(&s), Mode::Blocklist);
    s.key("a");
    assert_eq!(mode(&s), Mode::Input);
    type_keys(&s, "*fable*");
    s.key("enter");
    settle().await;
    assert_eq!(s.config.borrow()["blockedModels"], json!(["*fable*"]));
    assert_eq!(mode(&s), Mode::Blocklist);
    s.key("d");
    settle().await;
    assert_eq!(s.config.borrow()["blockedModels"], json!([]));
    s.key("esc");
    assert_eq!(mode(&s), Mode::Settings);
    assert_eq!(s.saved.borrow().len(), 2);
}

// js: tui-accounts.test.js:173
#[tokio::test(flavor = "local")]
async fn a_duplicate_glob_is_not_added_twice() {
    let (s, _) = one();
    s.config.borrow_mut()["blockedModels"] = json!(["*fable*"]);
    open_row(&s, "blocklist");
    s.key("a");
    type_keys(&s, "*fable*");
    s.key("enter");
    settle().await;
    assert_eq!(s.config.borrow()["blockedModels"], json!(["*fable*"]));
}

// js: tui-accounts.test.js:184
#[tokio::test(flavor = "local")]
async fn select_mode_entered_from_the_dashboard_returns_to_normal() {
    let (s, _) = one();
    s.key("d");
    assert_eq!(mode(&s), Mode::Select);
    s.key("esc");
    assert_eq!(mode(&s), Mode::Normal);
}

/// What the import reads: the credential file and the profile of its token.
fn importing(creds: Value, profile: Value) -> impl FnOnce(&mut crate::tui::TuiOptions) {
    move |o| {
        o.read_credentials = Rc::new(move |_| {
            let creds = creds.clone();
            Box::pin(async move { Ok(creds) })
        });
        o.read_profile = Rc::new(move |_| {
            let profile = profile.clone();
            Box::pin(async move { profile })
        });
    }
}

fn creds(access: &str, refresh: &str) -> Value {
    json!({"accessToken": access, "refreshToken": refresh, "expiresAt": now() + HOUR})
}

fn held(name: &str, org: &str, org_name: &str) -> Value {
    json!({"name": name, "type": "oauth", "accessToken": "old", "accountUuid": "u1", "orgUuid": org,
        "orgName": org_name})
}

async fn import(s: &Screen) {
    s.do_import();
    settle().await;
}

fn config_accounts(s: &Screen) -> Vec<Value> {
    s.config.borrow()["accounts"].as_array().cloned().unwrap_or_default()
}

fn credential(am: &Rc<AccountManager>, i: i64) -> String {
    am.account(i).unwrap().with(|a| a.credential.clone())
}

fn identity(am: &Rc<AccountManager>, i: i64) -> (Option<String>, Option<String>, Option<String>) {
    am.account(i).unwrap().with(|a| (a.account_uuid.clone(), a.org_uuid.clone(), a.org_name.clone()))
}

// js: tui-accounts.test.js:197
#[tokio::test(flavor = "local")]
async fn importing_a_second_org_adds_an_account() {
    let profile = json!({"email": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme", "orgName": "Acme"});
    let (s, am) = paired(vec![held("a@x.com", "o-personal", "Personal")], importing(creds("new", "r"), profile));
    import(&s).await;
    assert_eq!(config_accounts(&s).len(), 2);
    assert_eq!(am.list().len(), 2);
    assert_eq!(identity(&am, 0).1.as_deref(), Some("o-personal"));
    assert_eq!(credential(&am, 0), "old");
    let names: Vec<Value> = config_accounts(&s).iter().map(|a| a["name"].clone()).collect();
    assert_eq!(names, ["a@x.com (Personal)", "a@x.com (Acme)"]);
}

// js: tui-accounts.test.js:213
#[tokio::test(flavor = "local")]
async fn re_importing_the_same_account_and_org_updates_in_place() {
    let profile = json!({"email": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme", "orgName": "Acme"});
    let (s, am) = paired(vec![held("a@x.com", "o-acme", "Acme")], importing(creds("fresh", "r2"), profile));
    import(&s).await;
    assert_eq!(config_accounts(&s).len(), 1);
    assert_eq!(am.list().len(), 1);
    assert_eq!(credential(&am, 0), "fresh");
}

// js: tui-accounts.test.js:227
#[tokio::test(flavor = "local")]
async fn re_importing_a_routed_account_keeps_its_proxy_and_says_so() {
    let mut entry = held("a@x.com", "o-acme", "Acme");
    let routing = "socks5h://alice:s3cret@proxy.example.com:1080"; // gitleaks:allow
    entry["routing"] = routing.into();
    let profile = json!({"email": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme", "orgName": "Acme"});
    let (s, _) = paired(vec![entry], importing(creds("fresh", "r2"), profile));
    import(&s).await;
    assert_eq!(config_accounts(&s)[0]["routing"], routing);
    assert!(s.logged("\"a@x.com\" has its own proxy, and this import's profile lookup did not go through it"));
    assert!(!s.logged("s3cret"));
}

// js: tui-accounts.test.js:242
#[tokio::test(flavor = "local")]
async fn an_import_with_an_unidentified_profile_adds_no_placeholder() {
    let lapsed = json!({"accessToken": "invalid", "refreshToken": "invalid-refresh", "expiresAt": now() - 1.0});
    let (s, am) = paired(vec![oauth("a")], importing(lapsed, json!({"error": "expired token"})));
    import(&s).await;
    assert_eq!(config_accounts(&s).len(), 1);
    assert_eq!(am.list().len(), 1);
    assert!(s.logged("Import refused: could not identify OAuth account — expired token"));
}

// js: tui-accounts.test.js:259
#[tokio::test(flavor = "local")]
async fn an_email_only_profile_re_import_preserves_the_running_identity() {
    let entry = held("a@x.com", "o1", "Example");
    let (s, am) = paired(vec![entry], importing(creds("fresh", "fresh-refresh"), json!({"email": "a@x.com"})));
    import(&s).await;
    assert_eq!(identity(&am, 0), (Some("u1".into()), Some("o1".into()), Some("Example".into())));
    assert_eq!(credential(&am, 0), "fresh");
}

// js: tui-accounts.test.js:293
#[tokio::test(flavor = "local")]
async fn import_stores_the_quota_tier_of_the_profile() {
    let expires = 1_900_000_000_000_i64;
    let creds = json!({"accessToken": "fresh", "refreshToken": "r", "expiresAt": expires});
    let profile = json!({"email": "team@x.com", "accountUuid": "u1", "orgUuid": "o1", "orgName": "Team",
        "organizationType": "claude_team", "rateLimitTier": "default_raven", "seatTier": "team_standard",
        "hasClaudeMax": true, "hasClaudePro": false});
    let (s, _) = paired(vec![], importing(creds, profile));
    import(&s).await;
    let mut entry = config_accounts(&s).remove(0);
    let id = entry.as_object_mut().unwrap().shift_remove("id").unwrap();
    assert!(regex_lite::Regex::new("^[0-9a-f-]{36}$").unwrap().is_match(id.as_str().unwrap()));
    let expected = json!({"name": "team@x.com", "type": "oauth", "source": "import",
        "accountUuid": "u1", "orgUuid": "o1", "orgName": "Team",
        "organizationType": "claude_team", "rateLimitTier": "default_raven", "seatTier": "team_standard",
        "hasClaudeMax": true, "hasClaudePro": false,
        "accessToken": "fresh", "refreshToken": "r", "expiresAt": expires});
    assert!(crate::js::value::deep_equal(&entry, &expected), "{entry}");
}

// js: tui-accounts.test.js:321
#[tokio::test(flavor = "local")]
async fn a_probe_interval_over_seven_days_is_refused() {
    let (s, _) = one();
    s.config.borrow_mut()["quotaProbeSeconds"] = 300.into();
    s.do_set_probe("2147484");
    settle().await;
    assert_eq!(s.config.borrow()["quotaProbeSeconds"], 300);
    assert!(s.logged("at most 604800s"));
    assert_eq!(mode(&s), Mode::Settings);
    s.do_set_probe("604800");
    settle().await;
    assert_eq!(s.config.borrow()["quotaProbeSeconds"].as_f64(), Some(604_800.0));
}

fn footer(s: &Screen) -> String {
    plain(s.lines(100, 40).last().unwrap())
}

// js: tui-accounts.test.js:336
#[tokio::test(flavor = "local")]
async fn an_api_key_being_typed_is_masked_in_the_footer() {
    let (s, _) = one();
    open_row(&s, "addAccount");
    s.key("k");
    type_keys(&s, "sk-secret");
    let shown = footer(&s);
    assert!(!shown.contains("sk-secret"));
    assert!(shown.contains("API key: *********█"), "{shown}");
    s.key("esc");
    s.prompt_input("Switch threshold (%)", crate::tui::input::InputCb::Threshold, false);
    type_keys(&s, "95");
    assert!(footer(&s).contains("95█"));
}

// ── tui-account-order ──

fn local(mut entry: Value) -> Value {
    entry["upstream"] = "http://127.0.0.1:18765".into();
    entry
}

/// The manager indices drawn, in order.
fn draw_order(s: &Screen) -> Vec<usize> {
    let rows = s.draw_rows(120);
    let names: Vec<String> = s.am.rows().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect();
    rows.iter()
        .map(|row| {
            let at = |name: &String| row.find(&format!(" {name} "));
            (0..names.len()).find(|i| at(&names[*i]).is_some()).unwrap()
        })
        .collect()
}

fn fleet(entries: &[Value]) -> Screen {
    screen(manager(entries))
}

// js: tui-account-order.test.js:53
#[test]
fn a_loopback_upstream_marks_a_locally_served_account() {
    for upstream in ["http://127.0.0.1:18765", "http://localhost:1234", "http://[::1]:9", "http://127.5.5.5"] {
        assert!(crate::provider::is_local_upstream(&json!({"upstream": upstream})), "{upstream}");
    }
}

// js: tui-account-order.test.js:59
#[test]
fn a_remote_third_party_backend_is_not_local() {
    for account in [
        json!({"upstream": "https://api.deepseek.com"}),
        json!({"upstream": "https://open.bigmodel.cn/api/paas/v4"}),
        json!({}),
        Value::Null,
        json!({"upstream": "not a url"}),
    ] {
        assert!(!crate::provider::is_local_upstream(&account), "{account}");
    }
}

// js: tui-account-order.test.js:68
#[test]
fn the_local_upstream_row_is_drawn_last() {
    let _clock = frozen();
    let s = fleet(&[oauth("claude-a"), local(oauth("codex")), oauth("claude-b")]);
    assert_eq!(draw_order(&s), [0, 2, 1]);
}

// js: tui-account-order.test.js:73
#[test]
fn accounts_added_after_it_still_sort_above_it() {
    let _clock = frozen();
    let s = fleet(&[oauth("claude-a"), local(oauth("codex")), oauth("claude-b"), oauth("claude-c")]);
    assert_eq!(draw_order(&s), [0, 2, 3, 1]);
}

// js: tui-account-order.test.js:79
#[test]
fn a_fleet_with_no_local_upstream_keeps_its_order() {
    let _clock = frozen();
    assert_eq!(draw_order(&fleet(&[oauth("a"), oauth("b"), oauth("c")])), [0, 1, 2]);
}

// js: tui-account-order.test.js:84
#[test]
fn selection_walks_the_rows_as_drawn_but_stores_a_manager_index() {
    let s = fleet(&[oauth("claude-a"), local(oauth("codex")), oauth("claude-b")]);
    {
        let mut ui = s.ui.borrow_mut();
        ui.mode = Mode::Select;
        ui.sel_action = Some(SelAction::Switch);
        ui.sel_idx = 0;
    }
    let step = |key: &str| {
        s.key(key);
        s.ui.borrow().sel_idx
    };
    assert_eq!(step("down"), 2);
    assert_eq!(step("down"), 1);
    assert_eq!(step("down"), 1);
    assert_eq!(step("up"), 2);
    assert_eq!(step("up"), 0);
    assert_eq!(step("up"), 0);
}

// ── tui-account-proxy ──

type Tested = Rc<RefCell<Vec<(RoutingProxy, String)>>>;

struct Proxied {
    s: Screen,
    am: Rc<AccountManager>,
    tested: Tested,
}

fn proxied(failure: Option<&'static str>) -> Proxied {
    let entries = vec![
        json!({"id": "id-a", "name": "alice@example.com", "type": "apikey", "apiKey": "sk-a"}),
        json!({"id": "id-b", "name": "bob@example.com", "type": "apikey", "apiKey": "sk-b",
            "routing": "socks5://old.example.com:1080"}),
    ];
    let tested: Tested = Rc::default();
    let record = tested.clone();
    let (s, am) = paired(entries, |o| {
        o.test_routing = Rc::new(move |routing, url| {
            record.borrow_mut().push((routing, url));
            let check = RoutingCheck {
                ok: failure.is_none(),
                host: "api.anthropic.com".into(),
                ms: Some(12.0),
                error: failure.map(str::to_string),
            };
            Box::pin(async move { check })
        });
    });
    Proxied { s, am, tested }
}

/// Settings, the Account proxy row, Enter: the account picker.
fn open_picker(s: &Screen) {
    s.ui.borrow_mut().mode = Mode::Settings;
    let at = s.settings_fields(&s.am.rows()).iter().position(|f| f.id == "accountProxy").unwrap();
    s.ui.borrow_mut().set_idx = at;
    s.key("enter");
}

fn host(am: &Rc<AccountManager>, i: i64) -> Option<String> {
    am.account(i).unwrap().with(|a| a.routing.as_ref().map(|r| r.host.clone()))
}

// js: tui-account-proxy.test.js:47
#[test]
fn the_account_proxy_row_sits_under_the_fleet_proxy() {
    let p = proxied(None);
    let ids: Vec<&str> = p.s.settings_fields(&p.s.am.rows()).iter().map(|f| f.id).collect();
    let fleet = ids.iter().position(|id| *id == "upstreamProxy").unwrap();
    assert_eq!(ids[fleet + 1], "accountProxy");
    let mut lines = Vec::new();
    let rows = p.s.am.rows();
    let mut ui = p.s.ui.borrow_mut();
    ui.set_idx = fleet + 1;
    p.s.render_settings(&mut ui, &rows, &mut lines);
    let text = lines.iter().map(|l| plain(l)).collect::<Vec<_>>().join("\n");
    assert!(regex_lite::Regex::new(r"▸ Account proxy\s+1 of 2 routed").unwrap().is_match(&text), "{text}");
    assert!(text.find("Upstream proxy").unwrap() < text.find("Account proxy").unwrap());
    assert!(text.contains("socks5h://user:pass@host:1080"));
}

// js: tui-account-proxy.test.js:61
#[tokio::test(flavor = "local")]
async fn a_typed_url_is_tested_applied_saved_and_logged_masked() {
    let p = proxied(None);
    let s = &p.s;
    open_picker(s);
    assert_eq!(mode(s), Mode::Select);
    assert_eq!(s.ui.borrow().sel_action, Some(SelAction::Routing));
    assert!(footer(s).contains("Enter set its proxy  Esc cancel"));
    s.key("enter");
    assert_eq!(mode(s), Mode::Input);
    assert_eq!(s.ui.borrow().input_prompt, "Proxy for alice@example.com (URL)");
    type_keys(s, "socks5h://alice:s3cret@proxy.example.com"); // gitleaks:allow
    s.key("enter");
    settle().await;

    assert_eq!(mode(s), Mode::Settings);
    assert_eq!(p.tested.borrow().len(), 1);
    assert_eq!(p.tested.borrow()[0].1, "https://api.anthropic.com");
    let routing = p.am.account(0).unwrap().with(|a| a.routing.clone()).unwrap();
    assert_eq!(routing.password.as_deref(), Some("s3cret"));
    let canonical = "socks5h://alice:s3cret@proxy.example.com:1080"; // gitleaks:allow
    assert_eq!(config_accounts(s)[0]["routing"], canonical);
    assert_eq!(s.saved.borrow().len(), 1);
    assert_eq!(s.saved.borrow()[0]["accounts"][0]["routing"], canonical);
    assert_eq!(s.saved.borrow()[0]["accounts"][1]["routing"], "socks5://old.example.com:1080");
    assert!(s.logged("\"alice@example.com\" now leaves through socks5h://alice:***@proxy.example.com:1080"));
    assert!(!s.logged("s3cret"));
}

// js: tui-account-proxy.test.js:93
#[tokio::test(flavor = "local")]
async fn enter_in_the_routing_picker_never_reaches_the_remove_branch() {
    let p = proxied(None);
    open_picker(&p.s);
    p.s.keys(&["enter", "esc"]);
    settle().await;
    assert_eq!(p.am.list().len(), 2);
    assert_eq!(mode(&p.s), Mode::Settings);
}

// js: tui-account-proxy.test.js:104
#[tokio::test(flavor = "local")]
async fn a_proxy_that_fails_its_test_changes_nothing() {
    let error = "account routing proxy socks5://alice:***@127.0.0.1:9: SOCKS5 authentication failed";
    let p = proxied(Some(error));
    open_picker(&p.s);
    p.s.keys(&["down", "enter"]);
    assert_eq!(p.s.ui.borrow().input_prompt, "Proxy for bob@example.com (URL, or none to clear)");
    type_keys(&p.s, "socks5://alice:wrong@127.0.0.1:9"); // gitleaks:allow
    p.s.key("enter");
    settle().await;
    assert_eq!(host(&p.am, 1).as_deref(), Some("old.example.com"));
    assert_eq!(config_accounts(&p.s)[1]["routing"], "socks5://old.example.com:1080");
    assert_eq!(p.s.saved.borrow().len(), 0);
    assert!(p.s.logged(&format!("Proxy not set: {error}")));
}

// js: tui-account-proxy.test.js:122
#[tokio::test(flavor = "local")]
async fn this_servers_own_address_is_refused_before_the_test() {
    let p = proxied(None);
    open_picker(&p.s);
    p.s.key("enter");
    type_keys(&p.s, "http://127.0.0.1:1");
    p.s.key("enter");
    settle().await;
    assert_eq!(p.tested.borrow().len(), 0);
    assert_eq!(host(&p.am, 0), None);
    assert!(config_accounts(&p.s)[0].get("routing").is_none());
    assert_eq!(p.s.saved.borrow().len(), 0);
    assert!(p.s.logged("Proxy not set: http://127.0.0.1:1 is this server's own address"), "{:?}", p.s.log());
}

// js: tui-account-proxy.test.js:139
#[tokio::test(flavor = "local")]
async fn none_clears_the_proxy_without_a_test_and_lifts_its_cooldown() {
    let p = proxied(None);
    p.am.mark_routing_failed(1, None);
    let bob = p.am.account(1).unwrap();
    assert_eq!(p.am.unavailable_reason(&bob, None, None), Some("routing"));
    open_picker(&p.s);
    p.s.keys(&["down", "enter"]);
    type_keys(&p.s, "none");
    p.s.key("enter");
    settle().await;
    assert_eq!(host(&p.am, 1), None);
    assert_eq!(p.am.unavailable_reason(&bob, None, None), None);
    assert_eq!(config_accounts(&p.s)[1].get("routing"), Some(&Value::Null));
    assert_eq!(p.s.saved.borrow().len(), 1);
    assert_eq!(p.tested.borrow().len(), 0);
    assert!(p.s.logged("Cleared the proxy for \"bob@example.com\""));
}

// js: tui-account-proxy.test.js:159
#[tokio::test(flavor = "local")]
async fn an_unusable_url_is_refused_before_any_test_its_password_masked() {
    let p = proxied(None);
    open_picker(&p.s);
    p.s.key("enter");
    type_keys(&p.s, "https://alice:s3cret@proxy.example.com:443"); // gitleaks:allow
    p.s.key("enter");
    settle().await;
    assert_eq!(host(&p.am, 0), None);
    assert_eq!(p.s.saved.borrow().len(), 0);
    assert_eq!(p.tested.borrow().len(), 0);
    assert!(p.s.logged("Invalid proxy: unsupported routing protocol \"https\""), "{:?}", p.s.log());
    assert!(!p.s.logged("s3cret"));
}

// js: tui-account-proxy.test.js:175
#[tokio::test(flavor = "local")]
async fn a_blank_entry_and_esc_both_leave_everything() {
    let p = proxied(None);
    open_picker(&p.s);
    p.s.keys(&["down", "enter", "enter"]);
    settle().await;
    assert_eq!(mode(&p.s), Mode::Settings);
    assert_eq!(host(&p.am, 1).as_deref(), Some("old.example.com"));
    open_picker(&p.s);
    p.s.key("esc");
    assert_eq!(mode(&p.s), Mode::Settings);
    assert_eq!(p.s.saved.borrow().len(), 0);
}

// js: tui-account-proxy.test.js:193
#[tokio::test(flavor = "local")]
async fn a_pasted_url_fills_the_prompt() {
    let p = proxied(None);
    open_picker(&p.s);
    p.s.key("enter");
    assert_eq!(mode(&p.s), Mode::Input);
    p.s.on_data("socks5h://alice:s3cret@proxy.example.com:1080\n"); // gitleaks:allow
    assert_eq!(p.s.ui.borrow().input_buf, "socks5h://alice:s3cret@proxy.example.com:1080"); // gitleaks:allow
    assert_eq!(mode(&p.s), Mode::Input);
    p.s.on_data("\r");
    settle().await;
    assert_eq!(host(&p.am, 0).as_deref(), Some("proxy.example.com"));
}

// js: tui-account-proxy.test.js:211
#[test]
fn a_chunk_is_text_only_inside_a_prompt_and_never_with_an_escape() {
    let p = proxied(None);
    p.s.ui.borrow_mut().mode = Mode::Settings;
    p.s.on_data("qqq");
    assert_eq!(mode(&p.s), Mode::Settings);
    p.s.prompt_input("Anything", crate::tui::input::InputCb::Threshold, false);
    p.s.on_data("ab\x1b[Acd");
    assert_eq!(p.s.ui.borrow().input_buf, "");
    p.s.on_data("a\x00b\x07c\x7fd");
    assert_eq!(p.s.ui.borrow().input_buf, "abcd");
}

// ── tui-account-crossing ──

/// The startup pipeline: ids are given, unusable entries dropped, and each account keeps its entry's id.
async fn started(
    mut entries: Vec<Value>,
    adjust: impl FnOnce(&mut crate::tui::TuiOptions),
) -> (Screen, Rc<AccountManager>) {
    for (i, e) in entries.iter_mut().enumerate() {
        e["id"] = format!("id-{i}").into();
    }
    let resolved = crate::resolve_accounts::resolve_accounts(&json!({"accounts": entries})).await;
    let am = manager(&resolved);
    let mut config = base_config();
    config["accounts"] = json!(entries);
    (screen_with(am.clone(), config, adjust), am)
}

/// A tokenless OAuth entry is in the config and has no account, so every later index shifts.
fn dropped_ahead() -> Vec<Value> {
    vec![
        json!({"name": "tokenless@example.com", "type": "oauth"}),
        json!({"name": "first@example.com", "type": "apikey", "apiKey": "k-first"}),
        json!({"name": "second@example.com", "type": "apikey", "apiKey": "k-second"}),
    ]
}

fn names(s: &Screen) -> Vec<String> {
    config_accounts(s).iter().map(|a| a["name"].as_str().unwrap().to_string()).collect()
}

fn id_of(am: &Rc<AccountManager>, i: i64) -> Option<String> {
    am.account(i).unwrap().with(|a| a.id.clone())
}

// js: tui-account-crossing.test.js:46
#[tokio::test(flavor = "local")]
async fn an_account_carries_the_id_of_its_entry() {
    let (s, am) = started(dropped_ahead(), |_| {}).await;
    assert_eq!(am.list().len(), 2);
    assert_eq!(id_of(&am, 0).as_deref(), config_accounts(&s)[1]["id"].as_str());
    assert_eq!(id_of(&am, 1).as_deref(), config_accounts(&s)[2]["id"].as_str());
    assert_ne!(id_of(&am, 0), id_of(&am, 1));
}

// js: tui-account-crossing.test.js:55
#[tokio::test(flavor = "local")]
async fn removing_an_account_deletes_its_own_entry() {
    let (s, _) = started(dropped_ahead(), |_| {}).await;
    s.do_remove(1);
    settle().await;
    assert_eq!(names(&s), ["tokenless@example.com", "first@example.com"]);
}

// js: tui-account-crossing.test.js:69
#[tokio::test(flavor = "local")]
async fn removing_an_account_leaves_a_credential_less_entry_alone() {
    let (s, _) = started(dropped_ahead(), |_| {}).await;
    s.do_remove(0);
    settle().await;
    assert_eq!(names(&s), ["tokenless@example.com", "second@example.com"]);
}

// js: tui-account-crossing.test.js:83
#[tokio::test(flavor = "local")]
async fn disabling_an_account_writes_the_flag_onto_its_own_entry() {
    let (s, am) = started(dropped_ahead(), |_| {}).await;
    s.do_toggle_disabled(1);
    settle().await;
    assert!(am.account(1).unwrap().with(|a| a.disabled));
    let entries = config_accounts(&s);
    assert_eq!(entries[2]["disabled"], true);
    assert!(entries[1].get("disabled").is_none() && entries[0].get("disabled").is_none());
    assert!(s.logged("Disabled account \"second@example.com\""));
}

// js: tui-account-crossing.test.js:94
#[tokio::test(flavor = "local")]
async fn a_re_import_puts_the_token_on_the_account_its_entry_owns() {
    let entries = vec![
        json!({"name": "tokenless@example.com", "type": "oauth"}),
        json!({"name": "user@example.com", "type": "oauth", "accountUuid": "uuid-a", "accessToken": "t-a"}),
    ];
    let fresh = json!({"accessToken": "t-a-fresh", "refreshToken": "r-a-fresh", "expiresAt": 3000});
    let profile = json!({"accountUuid": "uuid-a", "email": "user@example.com"});
    let (s, am) = started(entries, importing(fresh, profile)).await;
    let before = config_accounts(&s)[1]["id"].clone();
    import(&s).await;
    assert_eq!(credential(&am, 0), "t-a-fresh");
    assert_eq!(config_accounts(&s)[1]["accessToken"], "t-a-fresh");
    assert_eq!(config_accounts(&s)[1]["id"], before);
    assert_eq!(id_of(&am, 0).as_deref(), before.as_str());
}

// js: tui-account-crossing.test.js:112
#[tokio::test(flavor = "local")]
async fn a_re_import_that_changes_the_plan_clears_its_family_hold() {
    let model = "claude-fable-5-2";
    let entries = vec![json!({"name": "user@example.com", "type": "oauth", "accountUuid": "uuid-a",
        "accessToken": "t-a", "rateLimitTier": "old-tier"})];
    let profile = json!({"accountUuid": "uuid-a", "email": "user@example.com", "rateLimitTier": "new-tier"});
    let (s, am) = started(entries, importing(creds("t-a-fresh", "r-a-fresh"), profile)).await;
    am.mark_family_refused(0, Some(model), "model_requires_credits", None);
    let account = am.account(0).unwrap();
    assert_eq!(am.unavailable_reason(&account, Some(model), None), Some("credits-required"));
    import(&s).await;
    assert_eq!(account.with(|a| a.rate_limit_tier.clone()).as_deref(), Some("new-tier"));
    assert_eq!(am.unavailable_reason(&account, Some(model), None), None);
}

// js: tui-account-crossing.test.js:128
#[tokio::test(flavor = "local")]
async fn a_re_import_onto_a_tokenless_entry_rewrites_no_live_account() {
    let entries = vec![
        json!({"name": "user@example.com", "type": "oauth"}),
        json!({"name": "other@example.com", "type": "oauth", "accountUuid": "uuid-b", "orgUuid": "org-b",
            "accessToken": "t-b"}),
    ];
    let fresh = json!({"accessToken": "t-a-fresh", "refreshToken": "r-a-fresh", "expiresAt": 3000});
    let profile = json!({"accountUuid": "uuid-a", "orgUuid": "org-a", "email": "user@example.com"});
    let (s, am) = started(entries, importing(fresh, profile)).await;
    import(&s).await;
    assert_eq!(config_accounts(&s)[0]["accessToken"], "t-a-fresh");
    assert_eq!(credential(&am, 0), "t-b");
    assert_eq!(identity(&am, 0).0.as_deref(), Some("uuid-b"));
    assert_eq!(identity(&am, 0).1.as_deref(), Some("org-b"));
}

// js: tui-account-crossing.test.js:152
#[tokio::test(flavor = "local")]
async fn an_import_named_after_an_api_key_account_is_refused() {
    let fresh = json!({"accessToken": "at-imported", "refreshToken": "rt-imported", "expiresAt": now() + 8.0 * HOUR});
    let profile = json!({"accountUuid": "ua", "orgUuid": "oa", "email": "a@example.com"});
    let entries = vec![json!({"name": "a@example.com", "type": "apikey", "apiKey": "k-a"})];
    let (s, am) = started(entries, importing(fresh, profile)).await;
    import(&s).await;
    let entries = config_accounts(&s);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["type"], "apikey");
    assert_eq!(entries[0]["apiKey"], "k-a");
    assert!(entries[0].get("accessToken").is_none());
    assert_eq!(am.list().len(), 1);
    assert_eq!(s.saved.borrow().len(), 0);
    assert!(s.logged(
        "Import refused: \"a@example.com\" already names an API-key account; remove or rename that account first"
    ));
}

// js: tui-account-crossing.test.js:166
#[tokio::test(flavor = "local")]
async fn an_imported_account_pairs_with_the_entry_that_created_it() {
    let fresh = json!({"accessToken": "t-new", "refreshToken": "r-new", "expiresAt": 4000});
    let profile = json!({"accountUuid": "uuid-new", "email": "new@example.com"});
    let (s, am) = started(dropped_ahead(), importing(fresh, profile)).await;
    import(&s).await;
    let added = config_accounts(&s).pop().unwrap();
    assert_eq!(added["name"], "new@example.com");
    assert!(added["id"].is_string());
    let last = am.list().len() as i64 - 1;
    assert_eq!(id_of(&am, last).as_deref(), added["id"].as_str());
    let tokens = crate::refresh_token_expiry::Tokens::of(
        &json!({"accessToken": "t-new-fresh", "refreshToken": "r-new-fresh", "expiresAt": 5000}),
    );
    let mut entries = s.config.borrow()["accounts"].clone();
    let written = crate::account_pairing::sync_refreshed_tokens(&mut entries, &am.list(), last, &tokens);
    assert_eq!(written.map(|i| entries[i]["id"].clone()), Some(added["id"].clone()));
}

// js: tui-account-crossing.test.js:187
#[tokio::test(flavor = "local")]
async fn an_added_account_pairs_with_the_entry_that_created_it() {
    let (s, am) = started(dropped_ahead(), |_| {}).await;
    s.do_add_key("k-added".into());
    settle().await;
    let added = config_accounts(&s).pop().unwrap();
    assert_eq!(added["apiKey"], "k-added");
    assert_eq!(id_of(&am, am.list().len() as i64 - 1).as_deref(), added["id"].as_str());
    assert_eq!(config_accounts(&s).len(), 4);
    assert_eq!(am.list().len(), 3);
}
