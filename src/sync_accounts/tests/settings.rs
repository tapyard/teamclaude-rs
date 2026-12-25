//! Settings of a row that a reload applies to the running account and to its entry.

use super::*;
use crate::account_routing::RoutingProxy;
use crate::anthropic_cost_report::SpendReading;
use crate::api_credit::{CreditMonitor, CreditMonitorOptions};

fn first(am: &AccountManager) -> AccountRef {
    am.account(0).unwrap()
}

fn routing(am: &AccountManager, index: i64) -> Option<RoutingProxy> {
    am.account(index).unwrap().borrow().routing.clone()
}

// js: account-routing-manager.test.js:64
#[tokio::test(flavor = "local")]
async fn a_routing_edit_back_to_this_server_is_dropped() {
    let printed = capture();
    let (_, am) = running(json!([login("a")]));
    let config = live(json!({"proxy": {"port": 3456}, "accounts": [login("a")]}));
    reload(&json!([with(&login("a"), json!({"routing": "socks5://localhost:3456"}))]), &config, &am).await;
    assert_eq!(routing(&am, 0), None);
    let said = |line: &String| line.contains("\"a@x.com\"") && line.contains("that address is this server");
    assert!(printed.lines().iter().any(said), "{}", printed.text());
}

// js: account-routing-manager.test.js:109
#[tokio::test(flavor = "local")]
async fn a_routing_edit_and_its_removal_apply() {
    let mut disk = json!([login("a"), login("b")]);
    let (config, am) = running(disk.clone());
    disk[1]["routing"] = json!("socks5h://proxy.example.com:1080");
    reload(&disk, &config, &am).await;
    assert_eq!(routing(&am, 1).unwrap().protocol, "socks5h");
    assert_eq!(entries(&config)[1]["routing"], "socks5h://proxy.example.com:1080");
    disk[1] = without(&disk[1], "routing");
    reload(&disk, &config, &am).await;
    assert_eq!((routing(&am, 1), entries(&config)[1].get("routing")), (None, None));
}

// js: per-account-threshold.test.js:155
// js: per-account-threshold.test.js:174
// js: per-account-threshold.test.js:244
#[tokio::test(flavor = "local")]
async fn a_switch_threshold_edit_applies_through_the_startup_check() {
    let printed = capture();
    let plain = json!([api_key("a", "k"), api_key("b", "k2")]);
    let (config, am) = running(plain.clone());
    let b = am.account(1).unwrap();
    let weekly = || am.threshold_for("unified7d", Some(&b.borrow()));
    let set = |threshold: Value| json!([plain[0], with(&plain[1], json!({"switchThreshold": threshold}))]);

    reload(&set(json!(0.5)), &config, &am).await;
    assert_eq!((b.borrow().switch_threshold.clone(), weekly()), (json!(0.5), 0.5));
    reload(&plain, &config, &am).await;
    assert_eq!((b.borrow().switch_threshold.clone(), weekly()), (Value::Null, 0.98));

    reload(&set(json!({"unified7d": 0.5})), &config, &am).await;
    assert_eq!(entries(&config)[1]["switchThreshold"], json!({"unified7d": 0.5}));
    reload(&plain, &config, &am).await;
    assert_eq!(entries(&config)[1].get("switchThreshold"), None);

    assert!(!printed.text().contains("switchThreshold"));
    reload(&set(json!(98)), &config, &am).await;
    assert_eq!((b.borrow().switch_threshold.clone(), weekly()), (Value::Null, 0.98));
    let about = printed.lines().iter().filter(|l| l.contains("switchThreshold") && l.contains("\"b\"")).count();
    assert_eq!(about, 1);
}

// js: per-account-threshold.test.js:284
#[tokio::test(flavor = "local")]
async fn a_removed_priority_returns_to_the_default() {
    let plain = json!([api_key("a", "k"), api_key("b", "k2")]);
    let set = |priority: i64| json!([with(&plain[0], json!({"priority": priority})), plain[1]]);
    let (config, am) = running(set(1));
    assert_eq!(first(&am).borrow().priority, 1.0);
    reload(&plain, &config, &am).await;
    assert_eq!((first(&am).borrow().priority, entries(&config)[0].get("priority")), (0.0, None));
    reload(&set(3), &config, &am).await;
    assert_eq!(first(&am).borrow().priority, 3.0);
}

// js: tui-reorder.test.js:390
#[tokio::test(flavor = "local")]
async fn a_display_order_is_normalised_on_load_and_on_reload() {
    let order = |am: &AccountManager| am.list().iter().map(|a| a.borrow().display_order).collect::<Vec<_>>();
    let (a, b, c) = (api_key("a", "k1"), api_key("b", "k2"), api_key("c", "k3"));
    let at = |row: &Value, order: Value| with(row, json!({"displayOrder": order}));
    let (config, am) = running(json!([at(&a, json!(2)), at(&b, json!("first")), c]));
    assert_eq!(order(&am), [Some(2.0), None, None]);
    reload(&json!([at(&a, json!(5)), b, at(&c, json!(0))]), &config, &am).await;
    assert_eq!(order(&am), [Some(5.0), None, Some(0.0)]);
}

// js: account-ends-at.test.js:335
// js: account-ends-at.test.js:352
#[tokio::test(flavor = "local")]
async fn an_end_time_is_set_moved_cleared_and_refused() {
    let printed = capture();
    let start = date::parse("2030-03-10T12:00:00Z");
    let entry = |ends_at: Value| {
        let row = json!({"id": "x", "name": "x@example.com", "type": "oauth", "accessToken": "at", "refreshToken": "rt", "expiresAt": start + HOUR});
        json!([if ends_at.is_null() { row } else { with(&row, json!({"endsAt": ends_at})) }])
    };
    let (config, am) = running(entry(Value::Null));
    assert_eq!(first(&am).borrow().ends_at, None);
    reload(&entry(json!("2030-03-10T12:00:00Z")), &config, &am).await;
    assert_eq!(
        (first(&am).borrow().ends_at, &entries(&config)[0]["endsAt"]),
        (Some(start), &json!("2030-03-10T12:00:00Z"))
    );
    reload(&entry(json!(start + DAY)), &config, &am).await;
    assert_eq!(first(&am).borrow().ends_at, Some(start + DAY));
    reload(&entry(Value::Null), &config, &am).await;
    assert_eq!((first(&am).borrow().ends_at, entries(&config)[0].get("endsAt")), (None, None));

    let (config, am) = running(entry(json!(start)));
    reload(&entry(json!("whenever")), &config, &am).await;
    assert_eq!((first(&am).borrow().ends_at, &entries(&config)[0]["endsAt"]), (None, &json!("whenever")));
    let said = printed.lines().iter().filter(|l| l.contains("ignoring endsAt \"whenever\"")).count();
    assert_eq!(said, 1);
}

// js: after-resets.test.js:110
// js: codex-reset-credits.test.js:989
#[tokio::test(flavor = "local")]
async fn the_reserve_and_the_reset_credit_opt_out_come_and_go() {
    let entry = with(&api_key("bk", "k"), json!({"id": "bk"}));
    let marked = json!([with(&entry, json!({"afterResets": true}))]);
    let (config, am) = running(json!([entry]));
    let state = || (first(&am).borrow().after_resets, entries(&config)[0].get("afterResets").cloned());
    assert!(!state().0);
    reload(&marked, &config, &am).await;
    assert_eq!(state(), (true, Some(json!(true))));
    reload(&json!([entry]), &config, &am).await;
    assert_eq!(state(), (false, None));

    let codex = with(&login("a"), json!({"provider": "codex", "accountId": "acct-a"}));
    let (config, am) = running(json!([codex]));
    let state = || (first(&am).borrow().auto_redeem_reset, entries(&config)[0].get("autoRedeemReset").cloned());
    assert!(state().0);
    reload(&json!([with(&codex, json!({"autoRedeemReset": false}))]), &config, &am).await;
    assert_eq!(state(), (false, Some(json!(false))));
    reload(&json!([codex]), &config, &am).await;
    assert_eq!(state(), (true, None));
}

// js: extra-usage-fallback.test.js:514
// js: extra-usage-priority.test.js:764
#[tokio::test(flavor = "local")]
async fn extra_usage_goes_through_the_startup_test() {
    let _quiet = capture();
    let codex = with(&login("codex"), json!({"provider": "codex"}));
    let (config, am) = running(json!([codex, login("paid")]));
    let on = json!({"allowExtraUsage": true});
    reload(&json!([with(&codex, on.clone()), with(&login("paid"), on)]), &config, &am).await;
    let allowed: Vec<bool> = am.list().iter().map(|a| a.borrow().allow_extra_usage).collect();
    assert_eq!(allowed, [false, true]);

    for entry in [
        with(&login("account"), json!({"allowExtraUsage": false, "preferExtraUsage": true})),
        with(&login("account"), json!({"preferExtraUsage": true})),
        with(&api_key("account", "key"), json!({"allowExtraUsage": true, "preferExtraUsage": true})),
    ] {
        let (config, am) = running(json!([with(&entry, json!({"preferExtraUsage": false}))]));
        reload(&json!([entry]), &config, &am).await;
        let account = first(&am);
        assert_eq!((account.borrow().allow_extra_usage, account.borrow().prefer_extra_usage), (false, false));
    }
}

// js: message-threads-refusal.test.js:147
// js: message-threads-refusal.test.js:176
#[tokio::test(flavor = "local")]
async fn the_line_about_message_threads_may_be_said_again_after_a_change() {
    let at = |upstream: &str| with(&api_key("zen", "k"), json!({"upstream": upstream}));
    let zen = at("https://zen.example");
    let (config, am) = running(json!([zen]));
    let account = first(&am);
    // Whether the line was re-armed by a reload of `row`.
    let rearmed = async |row: Value| {
        account.update(|a| a.thread_refusal_reported = true);
        reload(&json!([row]), &config, &am).await;
        !account.borrow().thread_refusal_reported
    };
    assert!(rearmed(with(&zen, json!({"messageThreads": true}))).await);
    assert!(account.borrow().message_threads);
    assert_eq!(entries(&config)[0]["messageThreads"], true);
    assert!(rearmed(zen.clone()).await);
    assert!(!account.borrow().message_threads);
    assert_eq!(entries(&config)[0].get("messageThreads"), None);
    assert!(!rearmed(zen.clone()).await);

    for upstream in ["https://other.example", "https://api.anthropic.com", "https://other.example"] {
        assert!(rearmed(at(upstream)).await, "{upstream}");
    }
}

// js: session-pin.test.js:193
#[tokio::test(flavor = "local")]
async fn a_session_pin_follows_a_rename() {
    let session = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
    let (config, am) = running(json!([login("a"), login("b")]));
    am.session_pins.borrow_mut().set(session, Some("b@x.com"), now_ms());
    let _quiet = capture();
    reload(&json!([login("a"), with(&login("b"), json!({"name": "b-renamed"}))]), &config, &am).await;
    assert_eq!(names(&am), ["a@x.com", "b-renamed"]);
    assert_eq!(am.session_pins.borrow_mut().get(Some(session), now_ms()).as_deref(), Some("b-renamed"));
}

const FABLE: Option<&str> = Some("claude-fable-5");

// js: credits-required-failover.test.js:453
#[tokio::test(flavor = "local")]
async fn a_plan_change_from_a_profile_or_a_reload_ends_family_holds() {
    let _quiet = capture();
    let row = with(&login("a"), json!({"hasClaudeMax": true, "seatTier": "old"}));
    let (config, am) = running(json!([row]));
    let account = first(&am);
    let refused = || {
        am.mark_family_refused(0, FABLE, "allowance-spent", None);
        am.unavailable_reason(&account, FABLE, None)
    };
    assert!(refused().is_some());
    am.apply_profile_data(0, &json!({"seatTier": "new"}));
    assert_eq!(am.unavailable_reason(&account, FABLE, None), None);

    assert!(refused().is_some());
    reload(&json!([with(&row, json!({"rateLimitTier": "new"}))]), &config, &am).await;
    assert_eq!(am.unavailable_reason(&account, FABLE, None), None);

    am.apply_profile_data(0, &json!({"hasClaudeMax": false, "hasClaudePro": false}));
    assert!(refused().is_some());
    am.apply_profile_data(0, &json!({"hasClaudeMax": true}));
    assert_eq!(am.unavailable_reason(&account, FABLE, None), None);
}

// js: credits-required-failover.test.js:471
#[tokio::test(flavor = "local")]
async fn an_unchanged_plan_on_disk_is_no_news() {
    let _quiet = capture();
    let row = with(&login("a"), json!({"rateLimitTier": "old"}));
    let (config, am) = running(json!([row]));
    let account = first(&am);
    let changed = json!([with(&row, json!({"seatTier": "new-seat"}))]);
    reload(&changed, &config, &am).await;
    assert_eq!(account.borrow().seat_tier.as_deref(), Some("new-seat"));
    am.apply_profile_data(0, &json!({"rateLimitTier": "probed-tier", "seatTier": "probed-seat"}));
    am.mark_family_refused(0, FABLE, "allowance-spent", None);
    reload(&changed, &config, &am).await;
    assert_eq!(am.unavailable_reason(&account, FABLE, None), Some("credits-required"));
    let a = account.borrow();
    assert_eq!((a.rate_limit_tier.as_deref(), a.seat_tier.as_deref()), (Some("probed-tier"), Some("probed-seat")));
}

const KEY: &str = "sk-ant-admin01-report-test-secret-0123456789abcdef"; // gitleaks:allow

// js: api-credit-cost-report.test.js:248
#[tokio::test(flavor = "local")]
async fn a_credit_setting_is_added_changed_and_removed() {
    let _quiet = capture();
    let mut disk = json!([api_key("credit-key", "sk-ant-api03-k")]);
    ensure_account_ids(&mut disk);
    let (config, am) = running(disk.clone());
    let account = first(&am);
    let credit = || am.credit_status(&account, now_ms());
    assert_eq!(credit(), None);
    let anchor = date::iso_string(now_ms() - 10.0 * DAY)[..10].to_string();
    disk[0]["credit"] = json!({"amount": 100, "cycleStart": anchor, "adminKey": KEY});
    reload(&disk, &config, &am).await;
    assert_eq!(account.borrow().credit_config["amountMinor"].as_f64(), Some(10_000.0));
    assert_eq!(account.borrow().credit_config["adminKey"], KEY);
    assert_eq!(entries(&config)[0]["credit"], disk[0]["credit"]);

    // A reading under the first key, which another key must not inherit.
    let accounts = am.clone();
    let reading = Ok(SpendReading { spent_minor: 500.0, buckets: 1, pages: 1 });
    let options = CreditMonitorOptions {
        fetch_spend: Rc::new(move |_| Box::pin(std::future::ready(reading.clone()))),
        log: Rc::new(|_| {}),
        ..CreditMonitorOptions::default()
    };
    CreditMonitor::new(Rc::new(move || accounts.list()), options).tick(now_ms()).await;
    assert_eq!(credit().unwrap()["spentMinor"].as_f64(), Some(500.0));
    disk[0]["credit"]["amount"] = json!(200);
    disk[0]["credit"]["adminKey"] = json!(format!("{KEY}-rotated"));
    reload(&disk, &config, &am).await;
    let now = credit().unwrap();
    assert_eq!((now["amountMinor"].as_f64(), &now["spentMinor"]), (Some(20_000.0), &Value::Null));

    disk[0] = without(&disk[0], "credit");
    reload(&disk, &config, &am).await;
    assert_eq!((credit(), entries(&config)[0].get("credit")), (None, None));
    assert_eq!(am.get_status(false)["accounts"][0].get("credit"), None);
}

#[tokio::test(flavor = "local")]
async fn the_remaining_settings_reach_the_account_and_the_entry() {
    let _quiet = capture();
    let plain = login("a");
    let (config, am) = running(json!([plain]));
    let account = first(&am);
    let set = json!({"maxUsage": {"unified7d": 0.5}, "maxSpend": 5, "cordoned": true, "disabled": 1, "localAI": true,
        "modelMap": {"x": "y"}, "stripRequestFields": ["z"], "orgUuid": "org", "orgName": "Org"});
    reload(&json!([with(&plain, set.clone())]), &config, &am).await;
    let mem = entries(&config);
    for key in ["maxUsage", "maxSpend", "cordoned", "localAI", "modelMap", "stripRequestFields"] {
        assert_eq!(mem[0][key], set[key], "{key}");
    }
    assert_eq!(mem[0]["disabled"], true);
    // The entry never receives the organization the account learns.
    assert_eq!(mem[0].get("orgUuid"), None);
    account.with(|a| {
        assert_eq!((&a.max_usage, a.max_spend), (&json!({"unified7d": 0.5}), Some(5.0)));
        assert_eq!((a.cordoned, a.disabled, a.local_ai), (true, true, true));
        assert_eq!((&a.model_map, &a.strip_request_fields), (&json!({"x": "y"}), &json!(["z"])));
        assert_eq!((a.org_uuid.as_deref(), a.org_name.as_deref()), (Some("org"), Some("Org")));
    });
    reload(&json!([plain]), &config, &am).await;
    assert_eq!(entries(&config)[0], plain);
    account.with(|a| {
        assert_eq!((&a.max_usage, a.max_spend, a.cordoned, a.disabled), (&Value::Null, None, false, false));
    });
}
