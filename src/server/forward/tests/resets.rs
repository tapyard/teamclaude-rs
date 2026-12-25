//! A dry pool asks for a banked reset before it refuses: whom it offers, with what model, and what each answer does to
//! the request.

use std::cell::RefCell;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::kit::*;
use crate::claude_resets::tests::parked::{FABLE, OPUS, parked, stale_fleet};
use crate::claude_resets::tests::{Harness, fable_grant, grant_block, weekly_grant, with};
use crate::claude_resets::{StatusRead, parse_reset_status};
use crate::oauth::Usage;
use crate::server::RedeemOutcome;

const RESPONSES: &str = "/backend-api/codex/responses";
const DAY: f64 = 24.0 * HOUR;

type Answer = LocalBoxFuture<'static, Result<RedeemOutcome, Error>>;
type Offers = Rc<RefCell<Vec<Vec<String>>>>;

/// What a redeemer that is asked answers.
#[derive(Clone, Copy)]
enum Redeemer {
    /// The proxy has none.
    Absent,
    Declines,
    Fails,
    /// It empties the readings of the first account it is offered.
    Spends,
}

/// The hook for `redeemer`, writing down whom it was offered.
fn redeeming(redeemer: Redeemer, offers: &Offers) -> Rc<impl Fn(Vec<AccountRef>, Option<String>) -> Answer + use<>> {
    let offers = offers.clone();
    Rc::new(move |accounts: Vec<AccountRef>, _| -> Answer {
        offers.borrow_mut().push(accounts.iter().map(AccountRef::name).collect());
        let answer = match redeemer {
            Redeemer::Fails => Err(Error::new("upstream exploded")),
            Redeemer::Spends => {
                set_quota(&accounts[0], json!({"unified7d": 0, "unified7dFable": 0}));
                Ok(RedeemOutcome { redeemed: true, available: false })
            }
            Redeemer::Declines | Redeemer::Absent => Ok(RedeemOutcome::default()),
        };
        Box::pin(std::future::ready(answer))
    })
}

/// One request to a pool whose accounts have spent `quota`: the status, how often upstream was asked, and the offers.
async fn refused(
    accounts: Value,
    quota: Value,
    redeemer: Redeemer,
    path: &str,
    model: &str,
) -> (u16, usize, Vec<Vec<String>>) {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let pool = pool(accounts);
    for account in pool.list() {
        set_quota(&account, quota.clone());
        // A Claude login with an upstream of its own would be a third party's, which has no resets.
        if path == RESPONSES {
            account.update(|a| a.upstream = Some(upstream.url()));
        }
    }
    pool.next_probe_at.set(now_ms() + HOUR);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let offers = Offers::default();
    if !matches!(redeemer, Redeemer::Absent) {
        proxy.hooks.redeem_codex_reset_for_pool.set(redeeming(redeemer, &offers));
        proxy.hooks.redeem_claude_reset_for_pool.set(redeeming(redeemer, &offers));
    }
    let status = proxy.post(path, &[], &json!({"model": model, "max_tokens": 1, "messages": []})).await.status;
    let offers = offers.borrow().clone();
    (status, upstream.requests().len(), offers)
}

fn codex(name: &str, extra: Value) -> Value {
    oauth(name, merged(json!({"provider": "codex", "accountId": format!("acct-{name}")}), extra))
}

fn weekly_spent() -> Value {
    json!({"unified7d": 1, "unified7dReset": now_ms() + 3.0 * DAY, "unified5h": 0.1})
}

// js: codex-reset-credits.test.js:795
// js: codex-reset-credits.test.js:802
// js: codex-reset-credits.test.js:809
// js: codex-reset-credits.test.js:840
#[tokio::test(flavor = "local")]
async fn a_dry_codex_pool_asks_for_a_reset_and_serves_the_request_with_one() {
    let offered = || vec![vec!["a".to_string()]];
    for (redeemer, expected) in [
        (Redeemer::Spends, (200, 1, offered())),
        (Redeemer::Declines, (429, 0, offered())),
        (Redeemer::Fails, (429, 0, offered())),
        (Redeemer::Absent, (429, 0, vec![])),
    ] {
        let accounts = json!([codex("a", json!({}))]);
        assert_eq!(refused(accounts, weekly_spent(), redeemer, RESPONSES, "gpt-5.6-sol").await, expected);
    }
}

// js: codex-reset-credits.test.js:818
#[tokio::test(flavor = "local")]
async fn only_accounts_a_reset_would_return_to_service_are_offered() {
    let accounts = json!([
        codex("off", json!({"disabled": true})),
        codex("a", json!({})),
        codex("capped", json!({"maxUsage": {"unified7d": 0.5}})),
    ]);
    let (_, _, offers) = refused(accounts, weekly_spent(), Redeemer::Declines, RESPONSES, "gpt-5.6-sol").await;
    assert_eq!(offers, [["a"]]);
}

// js: codex-reset-credits.test.js:826
#[tokio::test(flavor = "local")]
async fn a_dry_claude_pool_says_nothing_to_the_codex_redeemer() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let pool = pool(json!([oauth("claude", json!({}))]));
    set_quota(&account(&pool, 0), weekly_spent());
    pool.next_probe_at.set(now_ms() + HOUR);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let offers = Offers::default();
    proxy.hooks.redeem_codex_reset_for_pool.set(redeeming(Redeemer::Spends, &offers));
    assert_eq!(proxy.ask("claude-opus-4-1").await.status, 429);
    assert_eq!((offers.borrow().len(), upstream.requests().len()), (0, 0));
}

// js: claude-resets.test.js:1135
// js: claude-resets.test.js:1142
// js: claude-resets.test.js:1149
#[tokio::test(flavor = "local")]
async fn a_dry_claude_pool_asks_the_claude_redeemer() {
    let quota =
        json!({"unified5h": 0.1, "unified7d": 0.5, "unified7dFable": 1, "unified7dFableReset": now_ms() + 3.0 * DAY});
    for (redeemer, expected) in
        [(Redeemer::Spends, (200, 1, 1)), (Redeemer::Declines, (429, 0, 1)), (Redeemer::Absent, (429, 0, 0))]
    {
        let org = |name: &str| oauth(name, json!({"orgUuid": format!("org-{name}")}));
        let accounts = json!([org("a"), org("b")]);
        let (status, hits, offers) = refused(accounts, quota.clone(), redeemer, "/v1/messages", FABLE).await;
        assert_eq!((status, hits, offers.len()), expected);
        assert!(offers.iter().all(|offer| offer == &["a", "b"]), "{offers:?}");
    }
}

// js: claude-resets.test.js:1159
#[tokio::test(flavor = "local")]
async fn an_account_the_request_tried_is_not_offered() {
    let reset = crate::js::to_string(((now_ms() + HOUR) / 1000.0).floor());
    let upstream = FakeUpstream::start(move |_| {
        let headers = [
            ("retry-after", "3600"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-reset", reset.as_str()),
            ("anthropic-ratelimit-unified-5h-utilization", "1"),
        ];
        Reply::json_with(429, &headers, &json!({"type": "error", "error": {"type": "rate_limit_error"}}))
    })
    .await;
    let org = |name: &str| oauth(name, json!({"orgUuid": format!("org-{name}")}));
    let pool = pool(json!([org("a"), org("b")]));
    let spent =
        json!({"unified5h": 0.1, "unified7d": 0.5, "unified7dFable": 1, "unified7dFableReset": now_ms() + 3.0 * DAY});
    set_quota(&account(&pool, 1), spent);
    pool.next_probe_at.set(now_ms() + HOUR);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let offers = Offers::default();
    proxy.hooks.redeem_claude_reset_for_pool.set(redeeming(Redeemer::Declines, &offers));
    proxy.ask(FABLE).await;
    assert_eq!(seen(&upstream), ["t-a"]);
    assert_eq!(*offers.borrow(), [["b"]]);
}

// ── With the redeemer itself ─────────────────────────────────

/// One request to the pool of `h`, whose redeemer the proxy asks: the status, who served, and the offers.
async fn through(h: &Harness, body: Value) -> (u16, Vec<String>, Vec<Vec<String>>) {
    let upstream = FakeUpstream::start(|_| ok()).await;
    h.am.next_probe_at.set(now_ms() + HOUR);
    let proxy = Proxy::start(&h.am, &upstream.url(), json!({})).await;
    let offers = Offers::default();
    let (redeemer, log) = (h.redeemer.clone(), offers.clone());
    proxy.hooks.redeem_claude_reset_for_pool.set(Rc::new(move |accounts, model| {
        log.borrow_mut().push(accounts.iter().map(AccountRef::name).collect());
        let attempt = redeemer.maybe_redeem_for_pool(&accounts, model.as_deref());
        Box::pin(async move {
            let result = attempt.await;
            Ok(RedeemOutcome { redeemed: result.redeemed, available: result.available })
        })
    }));
    let body = merged(json!({"max_tokens": 1, "messages": []}), body);
    let status = proxy.post("/v1/messages", &[], &body).await.status;
    let offers = offers.borrow().clone();
    (status, seen(&upstream), offers)
}

// js: claude-resets.test.js:983
#[tokio::test(flavor = "local")]
async fn the_redeemer_is_told_the_model() {
    let h = parked(json!({"unified7dFable": 0.99})).of(&["a", "b"]).holding(&[weekly_grant(), fable_grant()]).start();
    let (status, served, _) = through(&h, json!({"model": FABLE})).await;
    assert_eq!((status, served.len()), (200, 1));
    assert_eq!(h.grants(), ["fable"], "the Fable bucket parked it");
}

// js: claude-resets.test.js:1026
#[tokio::test(flavor = "local")]
async fn an_account_that_a_fresh_read_shows_can_serve_serves_without_a_reset() {
    let h = stale_fleet();
    let (status, served, _) = through(&h, json!({"model": OPUS})).await;
    assert_eq!((status, served), (200, vec!["t-x".to_string()]));
    assert_eq!(h.claimed().len(), 0, "no reset is spent on y");
}

// js: claude-resets.test.js:1057
#[tokio::test(flavor = "local")]
async fn a_reset_for_an_advisor_request_is_judged_on_its_own_model() {
    let shared = with(weekly_grant(), json!({"clears": ["five_hour", "seven_day"]}));
    let quota = json!({"unified7d": 0.99, "unified7dFable": 0.99});
    let h = parked(quota).of(&["a", "b"]).holding(std::slice::from_ref(&shared)).start();
    let calls = h.calls.clone();
    // The reset leaves the week of the advisor's family spent.
    h.redeemer.status_fn.replace(Rc::new(move |_, _| {
        let window = |utilization: f64| {
            Some(crate::account_manager::WindowReading { utilization: Some(utilization), reset_at: None })
        };
        let usage = Usage {
            five_hour: window(0.1),
            seven_day: window(if calls.borrow().claim.is_empty() { 0.99 } else { 0.0 }),
            seven_day_fable: window(0.99),
            ..Usage::default()
        };
        let block = grant_block(std::slice::from_ref(&shared), json!({"at_limit": false, "exhausted": []}));
        Box::pin(std::future::ready(Ok(StatusRead { reset: parse_reset_status(&block), usage: Some(usage) })))
    }));
    let tools = json!([{"type": "advisor_20260301", "name": "advisor", "model": FABLE}]);
    let (status, served, _) = through(&h, json!({"model": OPUS, "tools": tools})).await;
    assert_eq!((h.claimed().len(), status, served.len()), (1, 200, 1));
}

// js: claude-resets.test.js:1084
#[tokio::test(flavor = "local")]
async fn only_the_accounts_of_the_models_route_are_offered() {
    for (used, block) in [(0.99, json!({})), (1.0, json!({"at_limit": true, "exhausted": ["seven_day"]}))] {
        let mut setup = parked(json!({"unified7d": used})).of(&["a", "b"]);
        setup.block = block;
        let h = setup.start();
        h.am.set_routes(&json!([{"name": "fable-on-a", "match": ["*fable*"], "accounts": ["a"]}]));
        set_quota(&account(&h.am, 1), json!({"unified7dReset": now_ms() + 6.0 * DAY}));
        let (status, served, offers) = through(&h, json!({"model": FABLE})).await;
        assert_eq!((status, served, offers), (200, vec!["t-a".to_string()], vec![vec!["a".to_string()]]));
        assert_eq!(h.claimed(), ["a"]);
    }
}
