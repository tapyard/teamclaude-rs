//! Money settings of an account that change on a reload, and what the selection makes of them.

use super::*;
use crate::config::{Live, live};
use crate::sync_accounts::sync_accounts_from_disk;

const MODEL: Option<&str> = Some("claude-opus-5");

async fn reload(disk: Value, config: &Live, m: &AccountManager) {
    sync_accounts_from_disk(&json!({"accounts": disk}), config, m).await;
}

fn pick(m: &AccountManager, session: Option<&str>) -> Option<AccountRef> {
    let request = SelectionRequest {
        model: MODEL.map(str::to_string),
        session_id: session.map(str::to_string),
        ..SelectionRequest::default()
    };
    m.get_active_account(&request)
}

fn picked(m: &AccountManager) -> Option<String> {
    pick(m, None).map(|a| a.name())
}

// js: account-max-spend.test.js:255
#[tokio::test(flavor = "local")]
async fn a_spend_cap_is_told_and_a_lower_one_binds_at_once() {
    let accounts = json!([oauth("a", json!({})), oauth("budget", json!({"maxSpend": 20}))]);
    let m = manager(accounts.clone());
    let budget = m.account(1).unwrap();
    budget.update(|a| a.quota.spend = usd(2000.0));
    let status = m.get_status(false);
    let (free, capped) = (&status["accounts"][0], &status["accounts"][1]);
    assert_eq!((capped["maxSpend"].as_f64(), capped["unavailable"].as_str()), (Some(20.0), Some("spend-capped")));
    assert_eq!(free["maxSpend"], Value::Null);

    budget.update(|a| a.quota.spend = usd(0.0));
    let mut disk = accounts.clone();
    disk[1]["maxSpend"] = json!(5);
    reload(disk, &live(json!({"accounts": accounts})), &m).await;
    assert_eq!(budget.borrow().max_spend, Some(5.0));
    budget.update(|a| a.quota.spend = usd(500.0));
    assert_eq!(m.cap_exceeded(&budget, MODEL).as_deref(), Some("spend"));
}

// js: extra-usage-fallback.test.js:522
#[tokio::test(flavor = "local")]
async fn the_permission_to_spend_extra_applies_at_once_both_ways() {
    let _quiet = crate::console::capture();
    let without = json!([oauth("a", json!({})), oauth("paid", json!({}))]);
    let config = live(json!({"accounts": without}));
    let m = manager(without.clone());
    m.list().iter().for_each(|a| set_quota(a, json!({"unified7d": 1.0})));
    m.next_probe_at.set(now_ms() + 60_000.0);
    assert_eq!(picked(&m), None);
    let allowed = |m: &AccountManager| m.account(1).unwrap().borrow().allow_extra_usage;

    let mut with = without.clone();
    with[1]["allowExtraUsage"] = json!(true);
    reload(with, &config, &m).await;
    assert_eq!((allowed(&m), &config.borrow()["accounts"][1]["allowExtraUsage"]), (true, &json!(true)));
    assert_eq!(picked(&m).as_deref(), Some("paid"));

    reload(without, &config, &m).await;
    assert_eq!((allowed(&m), config.borrow()["accounts"][1].get("allowExtraUsage")), (false, None));
    assert_eq!(picked(&m), None);
}

// js: extra-usage-priority.test.js:773
#[tokio::test(flavor = "local")]
async fn without_the_preference_one_account_is_billed_at_a_time() {
    let _quiet = crate::console::capture();
    let clock = crate::clock::freeze(now_ms());
    let preferring = json!({"allowExtraUsage": true, "preferExtraUsage": true});
    let accounts =
        json!([oauth("s1", preferring.clone()), oauth("s2", preferring), api_key("api", json!({"priority": 100}))]);
    let config = live(json!({"accounts": accounts}));
    let m = manager(accounts.clone());
    m.next_probe_at.set(now_ms() + 60_000.0);
    for i in 0..2 {
        set_quota(&m.account(i).unwrap(), json!({"unified7d": 1}));
    }
    m.set_distribute_sessions(&json!(true), true);
    let turn = |session: &str| {
        let account = pick(&m, Some(session)).unwrap();
        m.record_session(Some(session), account.index(), MODEL);
        account.name()
    };
    let billing = || {
        let status = m.get_status(false);
        status["accounts"].as_array().unwrap().iter().map(|a| a["onExtraUsage"] == true).collect::<Vec<_>>()
    };
    turn("first");
    turn("second");
    assert_eq!(billing(), [true, true, false]);

    let mut disk = accounts;
    disk[0]["preferExtraUsage"] = json!(false);
    disk[1]["preferExtraUsage"] = json!(false);
    disk[2]["disabled"] = json!(true);
    reload(disk, &config, &m).await;
    assert_eq!(["first", "second", "first", "second"].map(turn), ["s1"; 4]);
    let known = m.session_tracker.borrow().known_ttl_ms;
    clock.advance(known + 1.0);
    assert_eq!(billing(), [true, false, false]);
    let prefers: Vec<bool> = m.list().iter().take(2).map(|a| a.borrow().prefer_extra_usage).collect();
    assert_eq!(prefers, [false, false]);
}
