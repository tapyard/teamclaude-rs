//! Caps, advisors and the accounts held back until the rest of the pool is dry.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_manager::tests::set_quota;
use crate::server::RedeemOutcome;

const OPUS: &str = "claude-opus-5";
const FABLE: &str = "claude-fable-5-1";

// js: account-max-usage.test.js:203
#[tokio::test(flavor = "local")]
async fn a_pin_to_an_account_past_its_cap_sends_nothing() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let pool = pool(json!([oauth("alpha", json!({})), oauth("beta", json!({"maxUsage": {"unified7d": 0.6}}))]));
    set_quota(&account(&pool, 1), json!({"unified7d": 0.7}));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let body = json!({"model": OPUS, "messages": []});
    assert_eq!(proxy.post("/tc-acct/beta/v1/messages", &[], &body).await.status, 429);
    assert!(upstream.requests().is_empty());
}

// js: max-usage-paths.test.js:53
#[tokio::test(flavor = "local")]
async fn a_queued_request_leaves_an_account_that_reached_its_cap_meanwhile() {
    let release = Gate::new();
    let gate = release.clone();
    let upstream = FakeUpstream::start(move |req| {
        if token(req) != "t-capped" {
            return ok();
        }
        let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nanthropic-ratelimit-unified-5h-utilization: 0.75\r\n\r\n{\"ok\":true}";
        Reply::raw("").wait(&gate).then_raw(head)
    })
    .await;
    let ramp = json!({"enabled": true, "startConc": 1, "stepConc": 1, "stepMs": 1000, "windowMs": 30_000, "pollMs": 5});
    let pool = pool_with(
        json!([oauth("capped", json!({"maxUsage": 0.7})), oauth("b", json!({}))]),
        ManagerOptions { ramp, ..ManagerOptions::default() },
    );
    account(&pool, 0).update(|a| a.ramp_started_at = Some(now_ms()));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let opening = async {
        eventually("both on the capped account", || told(&activity, "routed").len() == 2).await;
        release.open();
    };
    let (one, two, ()) = tokio::join!(proxy.ask(OPUS), proxy.ask(OPUS), opening);
    assert_eq!((one.status, two.status), (200, 200));
    assert_eq!(seen(&upstream), ["t-capped", "t-b"]);
}

// js: advisor-cap-modes.test.js:69
// js: advisor-cap-modes.test.js:78
// js: advisor-cap-modes.test.js:87
// js: advisor-cap-modes.test.js:94
#[tokio::test(flavor = "local")]
async fn a_capped_advisor_bars_under_strict_and_not_under_prefer() {
    for (mode, path, expected) in [
        ("strict", "/v1/messages", Some("No account can serve this request")),
        ("strict", "/tc-acct/capped/v1/messages", Some("Pinned account is unavailable")),
        ("prefer", "/v1/messages", None),
        ("prefer", "/tc-acct/capped/v1/messages", None),
    ] {
        let upstream = FakeUpstream::start(|_| Reply::json(200, &message())).await;
        let capped = oauth("capped", json!({"maxUsage": {"unified7dFable": 0.8}}));
        let options = ManagerOptions { advisor_eligibility: json!(mode), ..ManagerOptions::default() };
        let pool = pool_with(json!([capped]), options);
        let reading = json!({"unified7dFable": 0.85, "unified7dFableReset": now_ms() + 48.0 * HOUR});
        set_quota(&account(&pool, 0), reading);
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        let body = json!({"model": OPUS, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "advisor_20260301", "name": "advisor", "model": FABLE}]});
        let response = proxy.post(path, &[], &body).await;
        assert_eq!(response.status, if expected.is_some() { 429 } else { 200 }, "{mode} {path}");
        assert!(response.text().contains(expected.unwrap_or("")), "{}", response.text());
        assert_eq!(upstream.requests().len(), usize::from(expected.is_none()));
    }
}

// ── The reserve ──────────────────────────────────────────────

type Redeem = fn(&[AccountRef]) -> RedeemOutcome;

/// One request to two logins and a backend held in reserve: the status, who served, and who was offered a reset.
async fn with_reserve(spent: bool, redeem: Option<Redeem>, path: &str) -> (u16, Vec<String>, Vec<Vec<String>>) {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let reserve = json!({"upstream": upstream.url(), "priority": 0, "afterResets": true});
    let pool = pool(json!([
        oauth("a", json!({"priority": 1, "orgUuid": "org-a"})),
        oauth("b", json!({"priority": 1, "orgUuid": "org-b"})),
        api_key("bk", reserve)
    ]));
    if spent {
        for index in [0, 1] {
            let fields: Value = json!({"unified5h": 0.1, "unified7d": 0.5, "unified7dFable": 1,
                "unified7dFableReset": now_ms() + 72.0 * HOUR});
            set_quota(&account(&pool, index), fields);
        }
    }
    pool.next_probe_at.set(now_ms() + HOUR);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let asked = Rc::new(RefCell::new(Vec::new()));
    if let Some(redeem) = redeem {
        let log = asked.clone();
        proxy.hooks.redeem_claude_reset_for_pool.set(Rc::new(move |accounts: Vec<AccountRef>, model| {
            assert_eq!(model.as_deref(), Some(FABLE));
            log.borrow_mut().push(accounts.iter().map(AccountRef::name).collect::<Vec<_>>());
            Box::pin(std::future::ready(Ok(redeem(&accounts))))
        }));
    }
    let body = json!({"model": FABLE, "max_tokens": 1, "messages": []});
    let status = proxy.post(path, &[], &body).await.status;
    let asked = asked.borrow().clone();
    (status, seen(&upstream), asked)
}

const MESSAGES: &str = "/v1/messages";

// js: after-resets.test.js:59
// js: after-resets.test.js:72
// js: after-resets.test.js:94
#[tokio::test(flavor = "local")]
async fn the_reserve_serves_a_dry_pool_or_a_pin_and_nothing_else() {
    for (spent, path, server) in
        [(false, MESSAGES, "t-a"), (true, MESSAGES, "sk-bk"), (false, "/tc-acct/bk/v1/messages", "sk-bk")]
    {
        assert_eq!(with_reserve(spent, None, path).await, (200, vec![server.into()], vec![]));
    }
}

// js: after-resets.test.js:65
// js: after-resets.test.js:78
// js: after-resets.test.js:85
#[tokio::test(flavor = "local")]
async fn the_redeemer_is_asked_before_the_reserve() {
    let offered = vec![vec!["a".to_string(), "b".to_string()]];
    let nothing: Redeem = |_| RedeemOutcome::default();
    let in_vain: Redeem = |_| RedeemOutcome { redeemed: true, available: false };
    let lands: Redeem = |accounts| {
        set_quota(&accounts[0], json!({"unified7dFable": 0, "unified7d": 0}));
        RedeemOutcome { redeemed: true, available: false }
    };
    for (redeem, server) in [(nothing, "sk-bk"), (in_vain, "sk-bk"), (lands, "t-a")] {
        let outcome = with_reserve(true, Some(redeem), MESSAGES).await;
        assert_eq!(outcome, (200, vec![server.into()], offered.clone()));
    }
}
