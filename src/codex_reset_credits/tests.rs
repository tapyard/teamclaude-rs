//! Codex reset credits and the strategy for spending them. Nothing here reaches the network: a consume spends a real
//! credit on a real account, so every test injects its own answers or stubs `fetch`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use futures_util::FutureExt;
use serde_json::{Value, json};

use super::*;
use crate::account_manager::{AccountManager, ManagerOptions, ResetCredits, WindowReading};
use crate::claude_resets::tests::{TestPool, manager};
use crate::config::{create_default_config, live};
use crate::status_renderer::{Paint, auto_redeem_line};
use crate::support::{Gate, eventually, within};
use crate::transport::fetch::{FetchResponse, override_fetch};

const H: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * H;

fn oauth(name: &str) -> Value {
    json!({
        "name": name, "type": "oauth", "accessToken": format!("t-{name}"), "refreshToken": "r",
        "expiresAt": now_ms() + H,
    })
}

fn with(mut entry: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().into_iter().flatten() {
        entry[key] = value.clone();
    }
    entry
}

/// A Codex account exactly as a config that never mentions the option makes one.
fn codex(name: &str) -> Value {
    with(oauth(name), json!({"provider": "codex", "accountId": format!("acct-{name}")}))
}

fn codex_with(name: &str, extra: Value) -> Value {
    with(codex(name), extra)
}

fn armed_config() -> Value {
    json!({"autoRedeemResets": true})
}

fn weekly_spent_at(account: &AccountRef, now: f64) {
    account.update(|a| {
        a.quota.unified_7d = Some(1.0);
        a.quota.unified_7d_reset = Some(now + 3.0 * DAY);
        a.quota.unified_5h = Some(0.1);
    });
}

fn weekly_spent(account: &AccountRef) {
    weekly_spent_at(account, now_ms());
}

fn credit_as(id: &str, expires_at: Option<f64>) -> ResetCredit {
    ResetCredit {
        id: id.into(),
        status: Some("available".into()),
        supported_by_plan: true,
        expires_at,
        title: Some("Full reset".into()),
    }
}

fn credit_of(id: &str, days: f64) -> ResetCredit {
    credit_as(id, Some(now_ms() + days * DAY))
}

fn credit() -> ResetCredit {
    credit_of("RateLimitResetCredit_1", 30.0)
}

fn account_of(entry: Value) -> AccountRef {
    AccountRef::new(crate::account_manager::make_account(&entry, 0, None))
}

fn details(credits: Vec<ResetCredit>) -> Result<CreditDetails, UsageError> {
    let available_count = credits.len() as f64;
    Ok(CreditDetails { credits, available_count })
}

fn verdict(code: &str) -> Result<ConsumeVerdict> {
    Ok(ConsumeVerdict { code: Some(code.into()), windows_reset: 1.0, credit: None })
}

fn hang_up() -> Error {
    Error::new("socket hang up")
}

fn usage_of(utilization: f64) -> CodexUsage {
    let seven_day = WindowReading { utilization: Some(utilization), reset_at: Some(now_ms() + 7.0 * DAY) };
    CodexUsage { seven_day: Some(seven_day), ..CodexUsage::default() }
}

fn usage_answers(redeemer: &ResetCreditRedeemer, utilization: f64) {
    redeemer.usage_fn.replace(Rc::new(move |_, _| std::future::ready(Ok(usage_of(utilization))).boxed_local()));
}

fn clock_of(redeemer: &ResetCreditRedeemer, start: f64) -> Rc<Cell<f64>> {
    let at = Rc::new(Cell::new(start));
    let read = at.clone();
    redeemer.now.replace(Rc::new(move || read.get()));
    at
}

#[derive(Default)]
struct Calls {
    details: Vec<String>,
    consume: Vec<String>,
    keys: Vec<String>,
    usage: usize,
    logs: Vec<String>,
}

struct Harness {
    am: Rc<AccountManager>,
    config: LiveConfig,
    redeemer: Rc<ResetCreditRedeemer>,
    calls: Rc<RefCell<Calls>>,
}

impl Harness {
    fn over(am: Rc<AccountManager>, pool: Rc<dyn RedeemPool>, config: Value) -> Self {
        let calls = Rc::new(RefCell::new(Calls::default()));
        let logged = calls.clone();
        let config = live(config);
        let redeemer = ResetCreditRedeemer::new(
            pool,
            CodexRedeemerOptions {
                config: Some(config.clone()),
                log: Some(Rc::new(move |line| logged.borrow_mut().logs.push(line.to_string()))),
                ..CodexRedeemerOptions::default()
            },
        );
        let h = Self { am, config, redeemer, calls };
        h.details(|_| details(vec![credit()]));
        h.consume(|_, _| verdict("reset"));
        let calls = h.calls.clone();
        h.redeemer.usage_fn.replace(Rc::new(move |_, _| {
            calls.borrow_mut().usage += 1;
            std::future::ready(Ok(usage_of(0.0))).boxed_local()
        }));
        h
    }

    fn new(accounts: &[Value], config: Value) -> Self {
        let am = manager(accounts, json!(0.98));
        let pool = TestPool::new(am.clone());
        Self::over(am, pool, config)
    }

    /// One Codex account whose weekly window is spent, on an armed fleet.
    fn one() -> Self {
        let h = Self::new(&[codex("a")], armed_config());
        weekly_spent(&h.account(0));
        h
    }

    /// Every account spent.
    fn pool(accounts: &[Value], config: Value) -> Self {
        let h = Self::new(accounts, config);
        h.am.list().iter().for_each(weekly_spent);
        h
    }

    fn details(&self, read: impl Fn(&AccountRef) -> Result<CreditDetails, UsageError> + 'static) {
        let calls = self.calls.clone();
        self.redeemer.details_fn.replace(Rc::new(move |account, _| {
            calls.borrow_mut().details.push(account.name());
            std::future::ready(read(account)).boxed_local()
        }));
    }

    /// The rows of each account by name, one credit for one not named.
    fn rows(&self, rows: &[(&str, Vec<ResetCredit>)]) {
        let rows: HashMap<String, Vec<ResetCredit>> = rows.iter().map(|(n, r)| ((*n).to_string(), r.clone())).collect();
        self.details(move |a| details(rows.get(&a.name()).cloned().unwrap_or_else(|| vec![credit()])));
    }

    /// `answer(n, name)` for the nth consume, made on the account of that name.
    fn consume(&self, answer: impl Fn(usize, &str) -> Result<ConsumeVerdict> + 'static) {
        let calls = self.calls.clone();
        self.redeemer.consume_fn.replace(Rc::new(move |account, _, key, _| {
            let name = account.name();
            let n = {
                let mut calls = calls.borrow_mut();
                calls.consume.push(name.clone());
                calls.keys.push(key.to_string());
                calls.consume.len()
            };
            std::future::ready(answer(n, &name)).boxed_local()
        }));
    }

    fn account(&self, at: usize) -> AccountRef {
        self.am.list()[at].clone()
    }

    fn named(&self, name: &str) -> AccountRef {
        self.am.list().into_iter().find(|a| a.name() == name).expect("an account")
    }

    /// Every entry point is the pool-dry refusal, so a one-account decision is a one-account refusal.
    async fn offer(&self) -> RedeemResult {
        self.redeemer.maybe_redeem_for_pool(&[self.account(0)]).await
    }

    async fn refused(&self) -> RedeemResult {
        self.redeemer.maybe_redeem_for_pool(&self.am.list()).await
    }

    fn consumed(&self) -> Vec<String> {
        self.calls.borrow().consume.clone()
    }

    fn read(&self) -> Vec<String> {
        self.calls.borrow().details.clone()
    }

    fn logs(&self, holding: &str) -> Vec<String> {
        self.calls.borrow().logs.iter().filter(|l| l.contains(holding)).cloned().collect()
    }
}

// ── Reading the detail rows ──────────────────────────────────

type Seen = Rc<RefCell<Vec<(String, crate::transport::fetch::FetchOptions)>>>;

fn answering(status: u16, body: Value) -> (crate::transport::fetch::FetchGuard, Seen) {
    let seen: Seen = Rc::default();
    let recorded = seen.clone();
    let guard = override_fetch(move |url, options| {
        recorded.borrow_mut().push((url, options));
        std::future::ready(Ok(FetchResponse::json_body(status, &body)))
    });
    (guard, seen)
}

// js: codex-reset-credits.test.js:67
#[tokio::test(flavor = "local")]
async fn the_detail_read_is_account_scoped_and_parses_iso_expiry() {
    let (_guard, seen) = answering(
        200,
        json!({"credits": [{
            "id": "RateLimitResetCredit_c56df5a5", "reset_type": "codex_rate_limits", "is_supported_by_plan": true,
            "status": "available", "granted_at": "2026-09-05T04:20:30.807703Z",
            "expires_at": "2026-10-05T04:20:30.807703Z", "title": "Full reset",
        }], "available_count": 1}),
    );
    let account = account_of(json!({"accessToken": "secret", "accountId": "acct-1"}));
    let result = fetch_reset_credit_details(&account, None).await.unwrap();
    {
        let seen = seen.borrow();
        assert_eq!(seen[0].0, CODEX_RESET_CREDITS_URL);
        assert_eq!(seen[0].1.headers.get("authorization"), Some("Bearer secret"));
        assert_eq!(seen[0].1.headers.get("chatgpt-account-id"), Some("acct-1"));
    }
    assert_eq!(result.available_count, 1.0);
    assert_eq!(result.credits.len(), 1);
    assert_eq!(result.credits[0].id, "RateLimitResetCredit_c56df5a5");
    assert!(result.credits[0].supported_by_plan);
    // ISO-8601 at the HTTP layer; epoch seconds only one layer further down.
    assert_eq!(result.credits[0].expires_at, Some(date::parse("2026-10-05T04:20:30.807703Z")));
}

// js: codex-reset-credits.test.js:100
#[tokio::test(flavor = "local")]
async fn a_row_with_no_expiry_never_expires_and_one_with_no_id_is_dropped() {
    let (_guard, _) = answering(
        200,
        json!({"credits": [{"id": "keep", "status": "available", "expires_at": null}, {"status": "available"}]}),
    );
    let account = account_of(json!({"accessToken": "s", "accountId": "a"}));
    let result = fetch_reset_credit_details(&account, None).await.unwrap();
    assert_eq!(result.credits.len(), 1);
    assert_eq!(result.credits[0].expires_at, None);
    // No stated count: what the rows show.
    assert_eq!(result.available_count, 1.0);
}

// js: codex-reset-credits.test.js:113
#[tokio::test(flavor = "local")]
async fn a_refused_detail_read_is_an_error_and_not_an_empty_list() {
    let (_guard, _) = answering(401, json!({}));
    let account = account_of(json!({"accessToken": "s", "accountId": "a"}));
    let failure = fetch_reset_credit_details(&account, None).await.unwrap_err();
    assert_eq!(failure, UsageError { error: "HTTP 401".into(), status: Some(401), retry_at: None });
}

// ── Consuming ────────────────────────────────────────────────

fn body_of(seen: &Seen, at: usize) -> Value {
    js::parse_bytes(seen.borrow()[at].1.body.as_ref().expect("a body")).expect("JSON")
}

// js: codex-reset-credits.test.js:122
#[tokio::test(flavor = "local")]
async fn a_consume_posts_the_idempotency_key_and_the_chosen_credit() {
    let (_guard, seen) =
        answering(200, json!({"code": "reset", "credit": {"id": "cred-1", "status": "redeemed"}, "windows_reset": 2}));
    let account = account_of(json!({"accessToken": "secret", "accountId": "acct-1"}));
    let result = consume_reset_credit(&account, Some("cred-1"), "uuid-1", None).await.unwrap();
    assert_eq!(seen.borrow()[0].0, CODEX_RESET_CREDITS_CONSUME_URL);
    assert_eq!(seen.borrow()[0].1.method, "POST");
    assert_eq!(body_of(&seen, 0), json!({"redeem_request_id": "uuid-1", "credit_id": "cred-1"}));
    assert_eq!(result.code.as_deref(), Some("reset"));
    assert_eq!(result.windows_reset, 2.0);
}

// js: codex-reset-credits.test.js:140
#[tokio::test(flavor = "local")]
async fn a_declined_redemption_is_a_200_and_is_classified_on_the_body() {
    let (_guard, seen) = answering(200, json!({"code": "no_credit", "credit": null, "windows_reset": 0}));
    let account = account_of(json!({"accessToken": "s", "accountId": "a"}));
    let result = consume_reset_credit(&account, None, "uuid-1", None).await.unwrap();
    // No credit chosen: the backend picks the next available one itself.
    assert_eq!(body_of(&seen, 0), json!({"redeem_request_id": "uuid-1"}));
    assert_eq!(result, ConsumeVerdict { code: Some("no_credit".into()), windows_reset: 0.0, credit: None });
}

// js: codex-reset-credits.test.js:152
#[tokio::test(flavor = "local")]
async fn a_consume_without_an_idempotency_key_is_refused() {
    let (_guard, seen) = answering(200, json!({}));
    let account = account_of(json!({"accessToken": "s", "accountId": "a"}));
    let refused = consume_reset_credit(&account, None, "", None).await.unwrap_err();
    assert_eq!(seen.borrow().len(), 0);
    assert_eq!(refused.message, "missing redeem request id");
}

/// The calls of both routes leave by the account's own proxy, as every other call for that account does.
#[tokio::test(flavor = "local")]
async fn both_routes_go_by_the_accounts_own_proxy() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked: Rc<RefCell<Vec<String>>> = Rc::default();
    let recorded = asked.clone();
    tokio::task::spawn_local(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut first = String::new();
            let _ = BufReader::new(stream).read_line(&mut first).await;
            recorded.borrow_mut().push(first.trim_end().to_string());
        }
    });
    let account = account_of(json!({
        "accessToken": "s", "accountId": "a", "routing": format!("http://127.0.0.1:{port}"),
    }));
    assert!(within("the read", fetch_reset_credit_details(&account, None)).await.is_err());
    assert!(within("the consume", consume_reset_credit(&account, None, "key", None)).await.is_err());
    assert_eq!(asked.borrow().len(), 2);
    assert!(asked.borrow().iter().all(|l| l.starts_with("CONNECT chatgpt.com:443")), "{:?}", asked.borrow());
}

// ── The weekly-only trigger ──────────────────────────────────

fn preconditions(account: &AccountRef, armed: bool) -> Precondition {
    account.with(|a| redeem_preconditions(a, armed, 0.0, now_ms()))
}

// js: codex-reset-credits.test.js:162
#[test]
fn a_spent_five_hour_window_is_never_the_trigger() {
    let am = manager(&[codex("a")], json!(0.98));
    let account = &am.list()[0];
    account.update(|a| {
        a.quota.unified_5h = Some(1.0);
        a.quota.unified_5h_reset = Some(now_ms() + H);
        a.quota.unified_7d = Some(0.4);
        a.quota.unified_7d_reset = Some(now_ms() + 3.0 * DAY);
    });
    assert!(!account.with(|a| weekly_exhausted(a, now_ms())));
    assert!(!preconditions(account, true).ok);
}

// js: codex-reset-credits.test.js:173
#[test]
fn a_weekly_reading_whose_window_rolled_over_is_not_exhaustion() {
    let am = manager(&[codex("a")], json!(0.98));
    let account = &am.list()[0];
    account.update(|a| {
        a.quota.unified_7d = Some(1.0);
        a.quota.unified_7d_reset = Some(now_ms() - 1000.0);
    });
    assert!(!account.with(|a| weekly_exhausted(a, now_ms())));
}

// js: codex-reset-credits.test.js:181
#[test]
fn a_spent_weekly_window_satisfies_the_preconditions_only_on_an_armed_fleet() {
    let am = manager(&[codex("a")], json!(0.98));
    let account = &am.list()[0];
    weekly_spent(account);
    assert!(preconditions(account, true).ok);
    assert!(!preconditions(account, false).ok);
}

// js: codex-reset-credits.test.js:190
#[test]
fn the_fleet_switch_and_an_account_opt_out_give_different_reasons() {
    let am = manager(&[codex("a"), codex_with("b", json!({"autoRedeemReset": false}))], json!(0.98));
    let accounts = am.list();
    accounts.iter().for_each(weekly_spent);
    assert_eq!(preconditions(&accounts[0], false).reason, "auto-redeem is switched off");
    assert_eq!(preconditions(&accounts[1], true).reason, "auto-redeem is switched off for this account");
}

// js: codex-reset-credits.test.js:197
#[test]
fn an_anthropic_account_is_never_a_candidate() {
    let am = manager(&[oauth("a")], json!(0.98));
    let account = &am.list()[0];
    weekly_spent(account);
    assert!(!preconditions(account, true).ok);
}

// ── The policy ───────────────────────────────────────────────

fn should(account: &AccountRef, others: &[bool], credits: &[ResetCredit]) -> RedeemVerdict {
    account.with(|a| should_redeem_reset(a, true, 0.0, others, credits, now_ms()))
}

fn spent_accounts(accounts: &[Value]) -> Vec<AccountRef> {
    let am = manager(accounts, json!(0.98));
    weekly_spent(&am.list()[0]);
    am.list()
}

// js: codex-reset-credits.test.js:204
#[test]
fn a_dry_codex_pool_justifies_spending_a_credit() {
    let accounts = spent_accounts(&[codex("a"), codex_with("b", json!({"disabled": true}))]);
    let verdict = should(&accounts[0], &[false], &[credit()]);
    assert!(verdict.redeem);
    assert_eq!(verdict.credit_id.as_deref(), Some("RateLimitResetCredit_1"));
}

// js: codex-reset-credits.test.js:215
#[test]
fn a_single_account_pool_is_dry_once_its_weekly_is_spent() {
    let accounts = spent_accounts(&[codex("a")]);
    assert!(should(&accounts[0], &[], &[credit()]).redeem);
}

// js: codex-reset-credits.test.js:221
#[test]
fn a_sibling_that_can_serve_means_the_credit_waits() {
    let accounts = spent_accounts(&[codex("a"), codex("b")]);
    let verdict = should(&accounts[0], &[true], &[credit()]);
    assert!(!verdict.redeem);
    assert_eq!(verdict.reason, "another Codex account can still serve");
}

// js: codex-reset-credits.test.js:233
#[test]
fn a_credit_about_to_expire_is_spent_though_a_sibling_could_serve() {
    let accounts = spent_accounts(&[codex("a"), codex("b")]);
    let verdict = should(&accounts[0], &[true], &[credit_of("RateLimitResetCredit_1", 2.0)]);
    assert!(verdict.redeem);
    assert!(verdict.reason.contains("expires in ~2d"), "{}", verdict.reason);
}

// js: codex-reset-credits.test.js:247
#[test]
fn the_soonest_expiring_redeemable_credit_is_chosen() {
    let accounts = spent_accounts(&[codex("a")]);
    let credits = [credit_of("later", 20.0), credit_of("sooner", 4.0), credit_as("never", None)];
    assert_eq!(should(&accounts[0], &[], &credits).credit_id.as_deref(), Some("sooner"));
}

fn unsupported(credit: ResetCredit) -> ResetCredit {
    ResetCredit { supported_by_plan: false, ..credit }
}

fn redeemed(credit: ResetCredit) -> ResetCredit {
    ResetCredit { status: Some("redeemed".into()), ..credit }
}

// js: codex-reset-credits.test.js:264
#[test]
fn a_credit_the_plan_does_not_support_is_not_held() {
    let accounts = spent_accounts(&[codex("a")]);
    let credits = [unsupported(credit()), redeemed(credit_of("spent", 30.0))];
    let verdict = should(&accounts[0], &[], &credits);
    assert!(!verdict.redeem);
    assert_eq!(verdict.reason, "holds no redeemable credit");
}

// js: codex-reset-credits.test.js:279
#[test]
fn an_unsupported_credit_expiring_tomorrow_justifies_nothing() {
    let accounts = spent_accounts(&[codex("a"), codex("b")]);
    let credits = [unsupported(credit_of("unsupported", 1.0)), credit_of("supported", 30.0)];
    let verdict = should(&accounts[0], &[true], &credits);
    assert!(!verdict.redeem);
    assert_eq!(verdict.reason, "another Codex account can still serve");
}

// ── Orchestration ────────────────────────────────────────────

// js: codex-reset-credits.test.js:320
#[tokio::test(flavor = "local")]
async fn a_successful_redemption_clears_the_hold_and_re_reads_the_quota() {
    let h = Harness::one();
    h.am.mark_rate_limited(0, 600.0);
    let result = h.offer().await;
    assert!(result.redeemed);
    assert_eq!(h.consumed().len(), 1);
    assert_eq!(h.calls.borrow().usage, 1);
    assert_eq!(h.account(0).borrow().status, AccountStatus::Active);
    assert_eq!(h.account(0).borrow().quota.unified_7d, Some(0.0));
}

// js: codex-reset-credits.test.js:331
#[tokio::test(flavor = "local")]
async fn the_policy_says_no_and_nothing_is_consumed() {
    // Two Codex accounts, the sibling healthy: rotation can still serve.
    let h = Harness::new(&[codex("a"), codex("b")], armed_config());
    weekly_spent(&h.account(0));
    assert!(!h.offer().await.redeemed);
    assert_eq!(h.consumed().len(), 0);
}

// js: codex-reset-credits.test.js:339
#[tokio::test(flavor = "local")]
async fn a_healthy_weekly_window_never_reaches_the_endpoints() {
    let h = Harness::new(&[codex("a")], armed_config());
    h.account(0).update(|a| a.quota.unified_7d = Some(0.5));
    assert!(!h.offer().await.redeemed);
    assert_eq!(h.read().len() + h.consumed().len(), 0);
}

// js: codex-reset-credits.test.js:347
#[tokio::test(flavor = "local")]
async fn a_known_zero_credit_count_costs_no_request() {
    let h = Harness::one();
    h.account(0).update(|a| {
        a.quota.reset_credits =
            Some(ResetCredits { available: 0.0, applicable: Some(0.0), seen_at: now_ms(), ..ResetCredits::default() });
    });
    assert_eq!(h.offer().await.reason, "holds no reset credits");
    assert_eq!(h.read().len(), 0);
}

// js: codex-reset-credits.test.js:355
#[tokio::test(flavor = "local")]
async fn a_declined_redemption_arms_a_cooldown() {
    let h = Harness::one();
    h.consume(|_, _| verdict("nothing_to_reset"));
    let first = h.offer().await;
    assert!(!first.redeemed && first.reason.contains("nothing_to_reset"));
    for _ in 0..5 {
        h.offer().await;
    }
    assert_eq!(h.consumed().len(), 1);
}

// js: codex-reset-credits.test.js:367
#[tokio::test(flavor = "local")]
async fn a_failed_attempt_reuses_its_key_and_already_redeemed_is_a_success() {
    let h = Harness::one();
    h.consume(|n, _| if n == 1 { Err(hang_up()) } else { verdict("already_redeemed") });
    assert!(!h.offer().await.redeemed);
    // Past the cooldown the failure armed.
    let later = now_ms() + 31.0 * 60_000.0;
    h.redeemer.now.replace(Rc::new(move || later));
    assert!(h.offer().await.redeemed);
    let keys = h.calls.borrow().keys.clone();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
}

// js: codex-reset-credits.test.js:382
#[tokio::test(flavor = "local")]
async fn the_detail_rows_are_cached_then_read_again_after_the_ttl() {
    // A healthy sibling, so the policy always declines and the only cost of asking again is the fetch.
    let h = Harness::new(&[codex("a"), codex("b")], armed_config());
    weekly_spent(&h.account(0));
    h.offer().await;
    h.offer().await;
    assert_eq!(h.read().len(), 1);
    let later = now_ms() + 7.0 * H;
    h.redeemer.now.replace(Rc::new(move || later));
    h.offer().await;
    assert_eq!(h.read().len(), 2);
}

// js: codex-reset-credits.test.js:395
#[tokio::test(flavor = "local")]
async fn a_credit_list_that_cannot_be_read_spends_nothing() {
    let h = Harness::one();
    h.details(|_| Err(UsageError { error: "HTTP 500".into(), status: None, retry_at: None }));
    let result = h.offer().await;
    assert!(!result.redeemed && result.reason.contains("HTTP 500"));
    assert_eq!(h.consumed().len(), 0);
}

// ── The time budget ──────────────────────────────────────────

struct Budgeted {
    h: Harness,
    details_timeout: Rc<Cell<f64>>,
    consume_timeout: Rc<Cell<f64>>,
}

/// A clock the test moves by hand, so that "the budget ran out" is a fact about the attempt.
fn budgeted(budget_ms: f64, refresh_cost: f64, details_cost: f64) -> Budgeted {
    let am = manager(&[codex("a")], json!(0.98));
    let at = Rc::new(Cell::new(now_ms()));
    weekly_spent_at(&am.list()[0], at.get());
    let pool = TestPool::new(am.clone());
    let clock = at.clone();
    pool.on_refresh(move |_| {
        clock.set(clock.get() + refresh_cost);
        std::future::ready(Ok(()))
    });
    let calls = Rc::new(RefCell::new(Calls::default()));
    let clock = at.clone();
    let redeemer = ResetCreditRedeemer::new(
        pool,
        CodexRedeemerOptions {
            config: Some(live(armed_config())),
            log: Some(Rc::new(|_| {})),
            now: Some(Rc::new(move || clock.get())),
            timeout_ms: Some(budget_ms),
            ..CodexRedeemerOptions::default()
        },
    );
    let h = Harness { am, config: live(armed_config()), redeemer, calls };
    let (details_timeout, consume_timeout) = (Rc::new(Cell::new(0.0)), Rc::new(Cell::new(0.0)));
    let (seen, clock, calls) = (details_timeout.clone(), at.clone(), h.calls.clone());
    h.redeemer.details_fn.replace(Rc::new(move |account, timeout| {
        calls.borrow_mut().details.push(account.name());
        seen.set(timeout.unwrap_or_default());
        clock.set(clock.get() + details_cost);
        std::future::ready(details(vec![credit()])).boxed_local()
    }));
    let (seen, calls) = (consume_timeout.clone(), h.calls.clone());
    h.redeemer.consume_fn.replace(Rc::new(move |account, _, _, timeout| {
        calls.borrow_mut().consume.push(account.name());
        seen.set(timeout.unwrap_or_default());
        std::future::ready(verdict("reset")).boxed_local()
    }));
    usage_answers(&h.redeemer, 0.0);
    Budgeted { h, details_timeout, consume_timeout }
}

// js: codex-reset-credits.test.js:445
#[tokio::test(flavor = "local")]
async fn a_slow_credit_read_leaves_the_redeem_only_what_is_left() {
    let b = budgeted(1000.0, 0.0, 600.0);
    assert!(b.h.offer().await.redeemed);
    assert_eq!(b.details_timeout.get(), 1000.0);
    assert_eq!(b.consume_timeout.get(), 400.0, "the remainder, never the whole budget a second time");
}

// js: codex-reset-credits.test.js:453
#[tokio::test(flavor = "local")]
async fn a_refresh_that_eats_the_budget_stops_before_the_credit_read() {
    let b = budgeted(1000.0, 1000.0, 0.0);
    let result = b.h.offer().await;
    assert!(!result.redeemed && result.reason.contains("budget"));
    assert_eq!(b.h.read().len(), 0, "a call with nothing left to spend is not made at all");
}

// js: codex-reset-credits.test.js:461
#[tokio::test(flavor = "local")]
async fn a_budget_spent_before_the_redeem_declines_rather_than_redeeming_late() {
    let b = budgeted(1000.0, 0.0, 1000.0);
    let result = b.h.offer().await;
    assert!(!result.redeemed && result.reason.contains("budget"));
    assert_eq!(b.h.consumed().len(), 0);
}

// js: codex-reset-credits.test.js:472
#[tokio::test(flavor = "local")]
async fn a_spent_budget_arms_the_cooldown() {
    let b = budgeted(1000.0, 0.0, 1000.0);
    b.h.offer().await;
    assert!(b.h.offer().await.reason.contains("cooling down"));
    assert_eq!(b.h.consumed().len(), 0);
}

// js: codex-reset-credits.test.js:485
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_token_refresh_that_outlives_the_budget_is_left_behind() {
    let am = manager(&[codex("a")], json!(0.98));
    weekly_spent(&am.list()[0]);
    let pool = TestPool::new(am.clone());
    let finish = Gate::new();
    let refresh = finish.clone();
    pool.on_refresh(move |_| {
        let refresh = refresh.clone();
        async move {
            refresh.opened().await;
            Ok(())
        }
    });
    let h = Harness::over(am, pool, armed_config());
    let result = within("the budget", h.offer()).await;
    assert!(!result.redeemed);
    // The attempt gave up on the refresh rather than waiting for it.
    assert!(result.reason.contains("budget"), "{}", result.reason);
    assert_eq!(h.read().len(), 0, "nothing is read on a token the attempt never got");
    finish.open();
    tokio::task::yield_now().await;
    assert_eq!(h.consumed().len(), 0, "a refresh that finished late must not reach the irreversible call");
}

// js: codex-reset-credits.test.js:515
#[tokio::test(flavor = "local")]
async fn an_anthropic_account_never_reaches_a_codex_endpoint() {
    let h = Harness::pool(&[oauth("a")], armed_config());
    assert!(!h.offer().await.redeemed);
    assert_eq!(h.read().len() + h.consumed().len() + h.calls.borrow().usage, 0);
}

// js: codex-reset-credits.test.js:530
#[tokio::test(flavor = "local")]
async fn a_fleet_nobody_armed_stops_before_any_request() {
    let h = Harness::pool(&[codex("a")], json!({}));
    let result = h.offer().await;
    assert!(result.reason.ends_with("auto-redeem is switched off"), "{}", result.reason);
    assert_eq!(h.read().len(), 0);
}

// js: codex-reset-credits.test.js:539
#[tokio::test(flavor = "local")]
async fn an_account_that_opted_out_stops_there_on_an_armed_fleet() {
    let h = Harness::pool(&[codex_with("a", json!({"autoRedeemReset": false}))], armed_config());
    assert!(h.offer().await.reason.contains("switched off for this account"));
    assert_eq!(h.read().len(), 0);
}

// js: codex-reset-credits.test.js:547
#[tokio::test(flavor = "local")]
async fn a_per_account_true_redeems_nothing_while_the_fleet_switch_is_off() {
    let h = Harness::pool(&[codex_with("a", json!({"autoRedeemReset": true}))], json!({}));
    assert!(!h.offer().await.redeemed);
    assert_eq!(h.consumed().len(), 0);
}

// js: codex-reset-credits.test.js:557
#[tokio::test(flavor = "local")]
async fn flipping_the_fleet_switch_binds_on_the_next_refusal() {
    let h = Harness::pool(&[codex("a")], json!({}));
    assert!(!h.offer().await.redeemed);
    h.config.borrow_mut()["autoRedeemResets"] = json!(true);
    assert!(h.offer().await.redeemed);
    assert_eq!(h.consumed().len(), 1);
}

// ── Choosing between accounts ────────────────────────────────

fn ordered(candidates: &[(&str, Vec<ResetCredit>)]) -> Vec<(String, String)> {
    let candidates: Vec<(AccountRef, Vec<ResetCredit>)> =
        candidates.iter().map(|(name, rows)| (account_of(codex(name)), rows.clone())).collect();
    order_redeem_candidates(&candidates).into_iter().map(|(a, c)| (a.name(), c.id)).collect()
}

// js: codex-reset-credits.test.js:572
#[test]
fn the_ordering_drops_an_account_holding_nothing_and_offers_the_soonest_expiry_first() {
    let order = ordered(&[
        ("a", vec![credit_of("a-1", 20.0)]),
        ("b", vec![redeemed(credit_of("b-1", 1.0))]),
        ("c", vec![credit_of("c-1", 10.0)]),
    ]);
    assert_eq!(order.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["c", "a"]);
    assert_eq!(order[0].1, "c-1");
}

// js: codex-reset-credits.test.js:586
#[test]
fn a_credit_that_never_expires_sorts_behind_one_that_does() {
    let order = ordered(&[
        ("a", vec![credit_as("x", None)]),
        ("b", vec![credit_of("y", 5.0)]),
        ("c", vec![credit_as("z", None)]),
    ]);
    assert_eq!(order.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["b", "a", "c"]);
}

// js: codex-reset-credits.test.js:596
#[test]
fn an_account_whose_only_credit_its_plan_cannot_spend_is_not_a_candidate() {
    assert_eq!(ordered(&[("a", vec![unsupported(credit())])]), []);
}

// ── The pool-dry refusal ─────────────────────────────────────

fn two() -> Harness {
    Harness::pool(&[codex("a"), codex("b")], armed_config())
}

// js: codex-reset-credits.test.js:630
#[tokio::test(flavor = "local")]
async fn a_dry_pool_spends_the_credit_that_would_be_lost_first_and_exactly_one() {
    let h = two();
    h.rows(&[("a", vec![credit_of("a-1", 20.0)]), ("b", vec![credit_of("b-1", 10.0)])]);
    assert!(h.refused().await.redeemed);
    assert_eq!(h.consumed(), ["b"]);
}

// js: codex-reset-credits.test.js:643
#[tokio::test(flavor = "local")]
async fn an_account_holding_nothing_is_passed_over_for_one_that_does() {
    let h = two();
    h.rows(&[("a", vec![]), ("b", vec![credit()])]);
    assert!(h.refused().await.redeemed);
    assert_eq!(h.consumed(), ["b"]);
}

// js: codex-reset-credits.test.js:649
#[tokio::test(flavor = "local")]
async fn a_dry_pool_holding_no_credit_spends_nothing() {
    let h = two();
    h.rows(&[("a", vec![]), ("b", vec![])]);
    assert!(!h.refused().await.redeemed);
    assert_eq!(h.consumed().len(), 0);
}

// js: codex-reset-credits.test.js:659
#[tokio::test(flavor = "local")]
async fn concurrent_refusals_are_one_decision() {
    let h = two();
    let (a, b, c, d) = tokio::join!(h.refused(), h.refused(), h.refused(), h.refused());
    assert_eq!(h.consumed().len(), 1);
    assert_eq!([a, b, c, d].iter().filter(|r| r.redeemed).count(), 4);
}

// js: codex-reset-credits.test.js:666
#[tokio::test(flavor = "local")]
async fn an_unarmed_fleet_refuses_the_pool_without_reading_a_list() {
    let h = Harness::pool(&[codex("a"), codex("b")], json!({}));
    let result = h.refused().await;
    assert!(!result.redeemed && result.reason.ends_with("auto-redeem is switched off"));
    assert_eq!(h.read().len(), 0);
}

// js: codex-reset-credits.test.js:674
#[tokio::test(flavor = "local")]
async fn an_anthropic_account_among_the_candidates_never_reaches_a_codex_endpoint() {
    let h = Harness::pool(&[oauth("claude"), codex("b")], armed_config());
    assert!(h.refused().await.redeemed);
    assert_eq!(h.read(), ["b"]);
    assert_eq!(h.consumed(), ["b"]);
}

// js: codex-reset-credits.test.js:685
#[tokio::test(flavor = "local")]
async fn a_second_refusal_after_a_reset_that_does_not_read_as_one_is_held_by_the_cooldown() {
    let h = Harness::pool(&[codex("a")], armed_config());
    usage_answers(&h.redeemer, 1.0);
    assert!(h.refused().await.redeemed);
    let second = h.refused().await;
    assert!(!second.redeemed && second.reason.contains("cooling down"));
    assert_eq!(h.consumed(), ["a"]);
}

// js: codex-reset-credits.test.js:700
#[tokio::test(flavor = "local")]
async fn a_reset_whose_quota_re_read_fails_still_holds_every_other_account() {
    let h = two();
    h.redeemer.usage_fn.replace(Rc::new(|_, _| {
        let failed = UsageError { error: "HTTP 500".into(), status: None, retry_at: None };
        std::future::ready(Err(failed)).boxed_local()
    }));
    assert!(h.refused().await.redeemed);
    let second = h.refused().await;
    assert!(!second.redeemed && second.reason.contains("cooling down"));
    assert_eq!(h.consumed().len(), 1, "one dry pool, one credit");
}

// js: codex-reset-credits.test.js:715
#[tokio::test(flavor = "local")]
async fn a_consume_whose_verdict_never_arrived_stops_the_walk() {
    let h = two();
    h.consume(|_, _| Err(hang_up()));
    let result = h.refused().await;
    assert!(!result.redeemed && result.reason.contains("socket hang up"));
    assert_eq!(h.consumed().len(), 1, "a POST that may have landed is never answered with a second one");
    assert!(h.refused().await.reason.contains("cooling down"));
    assert_eq!(h.consumed().len(), 1);
}

// js: codex-reset-credits.test.js:731
#[tokio::test(flavor = "local")]
async fn a_redemption_that_returns_one_account_to_service_stops_the_sibling_spending() {
    let h = two();
    assert!(h.refused().await.redeemed);
    let first = h.consumed()[0].clone();
    let sibling = h.am.list().into_iter().find(|a| a.name() != first).unwrap();
    let later = now_ms() + 7.0 * H;
    h.redeemer.now.replace(Rc::new(move || later));
    let second = h.redeemer.maybe_redeem_for_pool(&[sibling]).await;
    assert!(!second.redeemed);
    assert_eq!(second.reason, "another Codex account can still serve");
    assert_eq!(h.consumed().len(), 1);
}

#[tokio::test(flavor = "local")]
async fn a_consume_is_recorded_though_nobody_waits_for_it() {
    let h = two();
    let release = Gate::new();
    let held = release.clone();
    let calls = h.calls.clone();
    h.redeemer.consume_fn.replace(Rc::new(move |account, _, _, _| {
        calls.borrow_mut().consume.push(account.name());
        let held = held.clone();
        async move {
            held.opened().await;
            verdict("reset")
        }
        .boxed_local()
    }));
    let attempt = h.redeemer.maybe_redeem_for_pool(&h.am.list());
    eventually("the consume is sent", || h.consumed().len() == 1).await;
    drop(attempt);
    let manual = CreditOptions { manual: true, ..CreditOptions::default() };
    let direct = h.redeemer.redeem_grant(&h.account(1), Some("x"), manual).await;
    assert_eq!(direct.reason, "an automatic reset is in progress");
    release.open();
    eventually("the hold is armed", || h.redeemer.fleet_cooldown_until.get() > 0.0).await;
    assert!(h.refused().await.reason.contains("cooling down"));
    assert_eq!(h.consumed().len(), 1);
}

// ── Configuration and what is kept ───────────────────────────

// js: codex-reset-credits.test.js:968
#[test]
fn the_fleet_switch_defaults_off_in_a_fresh_config() {
    assert_eq!(create_default_config()["autoRedeemResets"], json!(false));
}

// js: codex-reset-credits.test.js:974
#[test]
fn the_per_account_setting_only_ever_vetoes() {
    let am = manager(
        &[
            codex("default"),
            codex_with("off", json!({"autoRedeemReset": false})),
            codex_with("on", json!({"autoRedeemReset": true})),
        ],
        json!(0.98),
    );
    let flags: Vec<bool> = am.list().iter().map(|a| a.borrow().auto_redeem_reset).collect();
    assert_eq!(flags, [true, false, true]);
}

// js: codex-reset-credits.test.js:1007
#[test]
fn the_credit_count_survives_export_and_restore() {
    let am = manager(&[codex("a")], json!(0.98));
    let seven_day = WindowReading { utilization: Some(1.0), reset_at: Some(now_ms() + DAY) };
    am.apply_codex_usage_data(
        0,
        &CodexUsage {
            seven_day: Some(seven_day),
            reset_credits: Some(crate::codex_usage::ResetCreditCounts { available: 1.0, applicable: Some(0.0) }),
            ..CodexUsage::default()
        },
    );
    let held = am.list()[0].borrow().quota.reset_credits.clone().expect("credits");
    assert_eq!(held.available, 1.0);
    assert!(held.seen_at > 0.0);
    let saved = js::parse(&js::stringify(&am.export_quota_state())).unwrap();
    let restored = manager(&[codex("a")], json!(0.98));
    restored.restore_quota_state(&saved);
    let available = restored.list()[0].borrow().quota.reset_credits.as_ref().map(|c| c.available);
    assert_eq!(available, Some(1.0));
}

// js: codex-reset-credits.test.js:1021
#[test]
fn a_usage_reading_with_no_credit_counters_leaves_the_last_one() {
    let am = manager(&[codex("a")], json!(0.98));
    am.apply_codex_usage_data(
        0,
        &CodexUsage {
            reset_credits: Some(crate::codex_usage::ResetCreditCounts { available: 1.0, applicable: Some(1.0) }),
            ..CodexUsage::default()
        },
    );
    let seven_day = WindowReading { utilization: Some(0.5), reset_at: Some(now_ms() + DAY) };
    am.apply_codex_usage_data(0, &CodexUsage { seven_day: Some(seven_day), ..CodexUsage::default() });
    let available = am.list()[0].borrow().quota.reset_credits.as_ref().map(|c| c.available);
    assert_eq!(available, Some(1.0));
}

// ── The strategy, at the refusal ─────────────────────────────

/// A pool of spent Codex accounts whose resets are `days` away each, with the real manager, a fixed clock and the log
/// captured. `extras[i]` goes into the i-th entry.
struct Fleet {
    h: Harness,
    clock: Rc<Cell<f64>>,
    now: f64,
}

struct FleetSetup<'a> {
    days: &'a [Option<f64>],
    extras: &'a [Value],
    config: Value,
    refuse_refresh: bool,
}

fn fleet_of(setup: FleetSetup<'_>) -> Fleet {
    let names: Vec<String> = (0..setup.days.len()).map(|i| char::from(b'a' + i as u8).to_string()).collect();
    let accounts: Vec<Value> = names
        .iter()
        .enumerate()
        .map(|(i, name)| codex_with(name, setup.extras.get(i).cloned().unwrap_or_else(|| json!({}))))
        .collect();
    let mut options = ManagerOptions::default();
    if setup.refuse_refresh {
        options.codex_refresh_fn = Some(Rc::new(|_, _| {
            let refused = Error::new("Codex token refresh failed (400): invalid_grant").with_status(400);
            std::future::ready(Err(refused)).boxed_local()
        }));
    }
    let am = AccountManager::new(&accounts, json!(0.98), options);
    let now = now_ms();
    for (account, days) in am.list().iter().zip(setup.days) {
        account.update(|a| {
            a.quota.unified_7d = Some(1.0);
            a.quota.unified_7d_reset = days.map(|d| now + d * DAY);
            a.quota.unified_5h = Some(0.1);
        });
    }
    let h = Harness::over(am.clone(), am, setup.config);
    h.details(|a| {
        let id = format!("{}-1", a.name());
        details(vec![credit_of(&id, 30.0)])
    });
    let clock = clock_of(&h.redeemer, now);
    Fleet { h, clock, now }
}

fn fleet(days: &[f64], config: Value) -> Fleet {
    let days: Vec<Option<f64>> = days.iter().map(|d| Some(*d)).collect();
    fleet_of(FleetSetup { days: &days, extras: &[], config, refuse_refresh: false })
}

fn fleet_with(days: &[f64], extras: &[Value], config: Value) -> Fleet {
    let days: Vec<Option<f64>> = days.iter().map(|d| Some(*d)).collect();
    fleet_of(FleetSetup { days: &days, extras, config, refuse_refresh: false })
}

fn refusing_fleet(days: &[f64], config: Value) -> Fleet {
    let days: Vec<Option<f64>> = days.iter().map(|d| Some(*d)).collect();
    fleet_of(FleetSetup { days: &days, extras: &[], config, refuse_refresh: true })
}

fn knobs(extra: Value) -> Value {
    with(armed_config(), extra)
}

fn half_share() -> Value {
    knobs(json!({"autoRedeemMaxShare": 0.5}))
}

impl Fleet {
    /// Upstream has not caught up with its own reset.
    fn not_caught_up(self) -> Self {
        usage_answers(&self.h.redeemer, 1.0);
        self
    }

    fn later(&self, ms: f64) {
        self.clock.set(self.clock.get() + ms);
    }

    /// Put each natural reset on ONE UTC calendar day, `days_ahead` on and an hour apart.
    fn same_utc_day(&self, count: usize, days_ahead: f64) {
        let day_start = ((self.now / DAY).floor() + days_ahead) * DAY;
        for (i, account) in self.h.am.list().iter().take(count).enumerate() {
            account.update(|a| a.quota.unified_7d_reset = Some(day_start + (i + 1) as f64 * H));
        }
    }

    /// The accounts a redemption has not touched.
    fn untouched(&self, among: &[AccountRef]) -> Vec<AccountRef> {
        let ledger = self.h.redeemer.ledger.borrow();
        among.iter().filter(|a| !ledger.iter().any(|r| r.account == **a)).cloned().collect()
    }

    async fn offer(&self, accounts: &[AccountRef]) -> RedeemResult {
        self.h.redeemer.maybe_redeem_for_pool(accounts).await
    }

    async fn named(&self, names: &[&str]) -> RedeemResult {
        let accounts: Vec<AccountRef> = names.iter().map(|n| self.h.named(n)).collect();
        self.offer(&accounts).await
    }

    async fn manual(&self, at: usize) -> RedeemResult {
        let account = self.h.account(at);
        let id = format!("{}-1", account.name());
        let options = CreditOptions { manual: true, ..CreditOptions::default() };
        self.h.redeemer.redeem_grant(&account, Some(&id), options).await
    }

    /// Spent again, and the accounts' own cooldowns over.
    fn spend_again(&self) {
        for account in self.h.am.list() {
            account.update(|a| a.quota.unified_7d = Some(1.0));
            self.h.redeemer.with_state(&account, |s| s.cooldown_until = 0.0);
        }
    }

    fn record(&self, at: usize) -> RedeemRecord {
        self.h.redeemer.ledger.borrow()[at].clone()
    }
}

// js: codex-reset-strategy.test.js:73
#[test]
fn the_floor_is_a_precondition_with_its_own_reason_and_off_by_default() {
    let now = now_ms();
    let account = account_of(codex("a"));
    weekly_spent_at(&account, now);
    account.update(|a| a.quota.unified_7d_reset = Some(now + DAY));
    let at = |min| account.with(|a| redeem_preconditions(a, true, min, now));
    assert!(at(0.0).ok, "no floor passed: as before");
    let floored = at(2.0);
    assert!(!floored.ok);
    assert!(floored.reason.contains("natural weekly reset is 1d away, under the 2d minimum"), "{}", floored.reason);
    // The exhaustion check comes first: a healthy window is never "too close to reset".
    let healthy = account_of(codex("h"));
    healthy.update(|a| {
        a.quota.unified_7d = Some(0.2);
        a.quota.unified_7d_reset = Some(now + DAY);
    });
    let reason = healthy.with(|a| redeem_preconditions(a, true, 2.0, now)).reason;
    assert_eq!(reason, "weekly window is not exhausted");
    let verdict = account.with(|a| should_redeem_reset(a, true, 2.0, &[], &[credit()], now));
    assert!(!verdict.redeem && verdict.reason.contains("under the 2d minimum"));
}

// js: codex-reset-strategy.test.js:92
#[tokio::test(flavor = "local")]
async fn with_no_key_set_a_dry_pool_spends_as_before() {
    let f = fleet(&[0.5, 0.2], armed_config());
    assert!(f.offer(&f.h.am.list()).await.redeemed);
    assert_eq!(f.h.consumed().len(), 1);
}

fn floor_of_two() -> Value {
    knobs(json!({"autoRedeemMinDaysToReset": 2}))
}

// js: codex-reset-strategy.test.js:99
#[tokio::test(flavor = "local")]
async fn the_floor_skips_an_account_whose_credit_buys_too_little_and_says_why() {
    let f = fleet(&[1.0, 4.0], floor_of_two());
    assert!(f.offer(&f.h.am.list()).await.redeemed);
    assert_eq!(f.h.consumed(), ["b"]);
    assert_eq!(f.h.read(), ["b"], "the floored account never had its rows read");
    assert_eq!(
        f.h.logs("skipped"),
        [
            "[TeamClaude] Codex rate-limit reset on \"a\" skipped — natural weekly reset is 1d away, under the 2d minimum (the credit would buy 0.14 of a week)"
        ]
    );
}

// js: codex-reset-strategy.test.js:109
#[tokio::test(flavor = "local")]
async fn a_whole_pool_under_the_floor_spends_nothing() {
    let f = fleet(&[1.0, 0.5], floor_of_two());
    let result = f.offer(&f.h.am.list()).await;
    assert!(!result.redeemed && result.reason.contains("under the 2d minimum"));
    assert_eq!(f.h.consumed().len(), 0);
}

// js: codex-reset-strategy.test.js:117
#[tokio::test(flavor = "local")]
async fn an_unchanged_skip_is_logged_once() {
    let f = fleet(&[1.0], floor_of_two());
    for _ in 0..5 {
        f.offer(&f.h.am.list()).await;
    }
    assert_eq!(f.h.logs("skipped").len(), 1);
}

// js: codex-reset-strategy.test.js:125
#[tokio::test(flavor = "local")]
async fn a_half_share_of_one_cohort_redeems_two_of_four_and_then_holds() {
    let f = fleet(&[3.0; 4], half_share()).not_caught_up();
    f.same_utc_day(4, 3.0);
    let dry = async || {
        let result = f.offer(&f.untouched(&f.h.am.list())).await;
        f.later(7.0 * H);
        result
    };
    assert!(dry().await.redeemed);
    assert!(dry().await.redeemed);
    assert_eq!(f.untouched(&f.h.am.list()).len(), 2);
    let third = dry().await;
    assert!(!third.redeemed);
    assert!(third.reason.contains("cohort of 4 already had 2 redeemed, the 50% share cap allows 2"));
    assert!(!dry().await.redeemed, "however many refusals follow, the other half keeps its phase");
    assert_eq!(f.h.consumed().len(), 2);
    assert!(!f.h.logs("skipped — its reset cohort of 4 already had 2 redeemed").is_empty());
}

fn two_credits(f: &Fleet) {
    f.h.rows(&[("a", vec![credit_of("a-1", 2.0)]), ("b", vec![credit_of("b-1", 20.0)])]);
    f.h.account(1).update(|a| a.quota.unified_7d = Some(1.3));
}

// js: codex-reset-strategy.test.js:151
#[tokio::test(flavor = "local")]
async fn under_a_share_cap_the_slot_goes_to_the_most_exhausted() {
    let f = fleet(&[3.0, 3.0], half_share());
    two_credits(&f);
    assert!(f.offer(&f.h.am.list()).await.redeemed);
    assert_eq!(f.h.consumed(), ["b"]);
}

// js: codex-reset-strategy.test.js:164
#[tokio::test(flavor = "local")]
async fn without_a_share_cap_the_soonest_expiring_credit_is_spent_first() {
    let f = fleet(&[3.0, 3.0], armed_config());
    two_credits(&f);
    assert!(f.offer(&f.h.am.list()).await.redeemed);
    assert_eq!(f.h.consumed(), ["a"]);
}

// js: codex-reset-strategy.test.js:175
#[tokio::test(flavor = "local")]
async fn a_disabled_and_a_cordoned_account_are_left_out_of_a_cohort_and_a_capped_one_stays() {
    let extras = [
        json!({}),
        json!({}),
        json!({"disabled": true}),
        json!({"cordoned": true}),
        json!({"maxUsage": {"unified7d": 0.5}}),
    ];
    let f = fleet_with(&[3.0, 3.0, 3.0, 3.0, 5.0], &extras, half_share()).not_caught_up();
    f.same_utc_day(4, 3.0);
    let offered = || f.untouched(&f.h.am.list()[..2]);
    assert!(f.offer(&offered()).await.redeemed);
    f.later(7.0 * H);
    let second = f.offer(&offered()).await;
    assert!(!second.redeemed);
    assert!(second.reason.contains("cohort of 2 already had 1 redeemed, the 50% share cap allows 1"));
    assert_eq!(f.h.consumed().len(), 1);
    assert!(!f.h.logs("skipped — its reset cohort of 2 already had 1 redeemed").is_empty());
    assert_eq!(f.h.am.unavailable_reason(&f.h.account(4), None, None), Some("capped"));
    let members: Vec<String> = f.h.redeemer.members().iter().map(AccountRef::name).collect();
    assert_eq!(members, ["a", "b", "e"]);
}

// js: codex-reset-strategy.test.js:202
#[tokio::test(flavor = "local")]
async fn a_cohort_counts_armed_codex_accounts_only() {
    let extras = [json!({}), json!({}), json!({"autoRedeemReset": false}), json!({"provider": "anthropic"})];
    let f = fleet_with(&[3.0; 4], &extras, half_share()).not_caught_up();
    f.same_utc_day(4, 3.0);
    let offered = || f.untouched(&f.h.am.list()[..2]);
    assert!(f.offer(&offered()).await.redeemed);
    f.later(7.0 * H);
    assert!(!f.offer(&offered()).await.redeemed);
    assert_eq!(f.h.consumed().len(), 1, "one of the two armed Codex accounts, not two of four rows");
}

// js: codex-reset-strategy.test.js:217
#[tokio::test(flavor = "local")]
async fn an_account_waiting_for_a_sign_in_does_not_widen_its_cohort() {
    let f = fleet(&[3.0; 4], half_share()).not_caught_up();
    f.same_utc_day(4, 3.0);
    for at in [2, 3] {
        f.h.account(at).update(|a| a.status = AccountStatus::Error);
    }
    let offered = || {
        let mut live = f.h.am.list();
        live.retain(|a| a.borrow().status != AccountStatus::Error);
        f.untouched(&live)
    };
    assert!(f.offer(&offered()).await.redeemed);
    f.later(7.0 * H);
    let reason = f.offer(&offered()).await.reason;
    assert!(reason.contains("cohort of 2 already had 1 redeemed, the 50% share cap allows 1"), "{reason}");
    assert_eq!(f.h.consumed().len(), 1);
}

/// `account`'s token is expired, so the next read of its rows refreshes it, and the refused refresh puts it in the
/// error state; a read on an expired token is answered 401.
fn refuse_refresh_of(account: &AccountRef, f: &Fleet) {
    account.update(|a| a.expires_at = Some(now_ms() - 1000.0));
    f.h.details(|a| {
        if a.borrow().expires_at.is_some_and(|at| at < now_ms()) {
            return Err(UsageError { error: "HTTP 401".into(), status: Some(401), retry_at: None });
        }
        details(vec![credit_of(&format!("{}-1", a.name()), 30.0)])
    });
}

// js: codex-reset-strategy.test.js:246
#[tokio::test(flavor = "local")]
async fn a_refused_refresh_during_the_reads_takes_its_account_out_of_the_cohort() {
    for order in [["b", "c"], ["c", "b"]] {
        let f = refusing_fleet(&[3.0; 3], half_share()).not_caught_up();
        f.same_utc_day(3, 3.0);
        let c = f.h.account(2);
        assert!(f.named(&["a"]).await.redeemed);
        f.later(7.0 * H);
        refuse_refresh_of(&c, &f);
        let result = f.named(&order).await;
        assert_eq!(c.borrow().status, AccountStatus::Error, "{order:?}");
        assert!(!result.redeemed, "{order:?}");
        assert!(result.reason.contains("cohort of 2 already had 1 redeemed, the 50% share cap allows 1"));
        assert_eq!(f.h.consumed(), ["a"]);
        assert!(!f.h.logs("\"b\" skipped — its reset cohort of 2 already had 1 redeemed").is_empty());
    }
}

// js: codex-reset-strategy.test.js:269
#[tokio::test(flavor = "local")]
async fn an_account_the_cap_holds_back_after_the_reads_does_not_end_the_walk() {
    for order in [["b", "c", "d"], ["c", "b", "d"]] {
        let f = refusing_fleet(&[3.0, 3.0, 3.0, 5.0], half_share()).not_caught_up();
        f.same_utc_day(3, 3.0);
        let (b, c) = (f.h.account(1), f.h.account(2));
        assert!(f.named(&["a"]).await.redeemed);
        f.later(7.0 * H);
        b.update(|a| a.quota.unified_7d = Some(1.3));
        refuse_refresh_of(&c, &f);
        let result = f.named(&order).await;
        assert_eq!(c.borrow().status, AccountStatus::Error, "{order:?}");
        assert!(result.redeemed, "{order:?}: {}", result.reason);
        assert_eq!(f.h.consumed(), ["a", "d"]);
    }
}

// js: codex-reset-strategy.test.js:290
#[tokio::test(flavor = "local")]
async fn the_switch_turned_off_during_the_reads_is_the_reason_given() {
    let f = fleet(&[3.0; 3], half_share()).not_caught_up();
    f.same_utc_day(3, 3.0);
    assert!(f.named(&["a"]).await.redeemed);
    f.later(7.0 * H);
    let config = f.h.config.clone();
    f.h.details(move |read| {
        if read.name() == "c" {
            config.borrow_mut()["autoRedeemResets"] = json!(false);
        }
        details(vec![credit_of(&format!("{}-1", read.name()), 30.0)])
    });
    let result = f.named(&["b", "c"]).await;
    assert!(!result.redeemed);
    assert_eq!(result.reason, "auto-redeem is switched off");
    assert_eq!(f.h.consumed(), ["a"]);
    assert_eq!(f.h.logs("skipped"), Vec::<String>::new());
}

// js: codex-reset-strategy.test.js:315
#[tokio::test(flavor = "local")]
async fn the_share_cap_is_asked_again_before_each_decision() {
    let f = refusing_fleet(&[3.0; 3], half_share()).not_caught_up();
    f.same_utc_day(3, 3.0);
    f.h.consume(|_, name| {
        if name == "c" {
            Ok(ConsumeVerdict { code: Some("no_credit".into()), ..ConsumeVerdict::default() })
        } else {
            verdict("reset")
        }
    });
    assert!(f.named(&["a"]).await.redeemed);
    f.later(7.0 * H);
    let c = f.h.account(2);
    c.update(|a| a.quota.unified_7d = Some(1.3));
    f.h.details(|read| {
        if read.name() == "c" {
            read.update(|a| a.expires_at = Some(now_ms() + 60_000.0));
        }
        details(vec![credit_of(&format!("{}-1", read.name()), 30.0)])
    });
    let result = f.named(&["b", "c"]).await;
    assert_eq!(c.borrow().status, AccountStatus::Error, "the consume's refresh put c in the error state");
    assert_eq!(f.h.consumed(), ["a", "c"]);
    assert!(!result.redeemed);
    assert!(result.reason.contains("cohort of 2 already had 1 redeemed, the 50% share cap allows 1"));
    assert!(!f.h.logs("\"b\" skipped — its reset cohort of 2 already had 1 redeemed").is_empty());
}

// js: codex-reset-strategy.test.js:348
#[tokio::test(flavor = "local")]
async fn a_throttled_account_of_the_same_day_still_counts_in_its_cohort() {
    let f = fleet(&[3.0; 3], half_share()).not_caught_up();
    f.same_utc_day(3, 3.0);
    f.h.account(2).update(|a| {
        a.status = AccountStatus::Throttled;
        a.rate_limited_until = Some(now_ms() + H);
    });
    let offered = || f.untouched(&f.h.am.list()[..2]);
    assert!(f.offer(&offered()).await.redeemed);
    f.later(7.0 * H);
    assert!(f.offer(&offered()).await.redeemed, "a half share of three allows two");
    assert_eq!(f.h.consumed().len(), 2);
}

// js: codex-reset-strategy.test.js:361
#[tokio::test(flavor = "local")]
async fn the_status_standing_sizes_a_cohort_over_the_same_accounts() {
    let extras = [json!({}), json!({}), json!({"disabled": true}), json!({"cordoned": true})];
    let f = fleet_with(&[3.0; 4], &extras, half_share()).not_caught_up();
    f.same_utc_day(4, 3.0);
    assert!(f.manual(0).await.redeemed);
    let standing = f.h.redeemer.describe(&f.h.account(1)).expect("a standing");
    assert!(!standing.armed);
    assert_eq!(
        standing.exempt_reason.as_deref(),
        Some("its reset cohort of 2 already had 1 redeemed, the 50% share cap allows 1")
    );
}

// js: codex-reset-strategy.test.js:376
#[tokio::test(flavor = "local")]
async fn accounts_in_different_cohorts_are_capped_separately() {
    let f = fleet(&[2.0, 5.0], half_share()).not_caught_up();
    assert!(f.offer(&f.h.am.list()).await.redeemed);
    f.later(7.0 * H);
    f.spend_again();
    assert!(f.offer(&f.h.am.list()).await.redeemed);
    assert_eq!(f.h.consumed().len(), 2, "a cohort of one allows one, twice over");
}

fn per_day(max: u32) -> Value {
    knobs(json!({"autoRedeemMaxPerDay": max}))
}

// js: codex-reset-strategy.test.js:389
#[tokio::test(flavor = "local")]
async fn the_per_day_cap_stops_the_fleet_and_lifts_a_day_later() {
    let f = fleet(&[3.0, 5.0, 6.0], per_day(1)).not_caught_up();
    let dry = async || {
        let result = f.offer(&f.h.am.list()).await;
        f.spend_again();
        result
    };
    assert!(dry().await.redeemed);
    f.later(7.0 * H);
    let capped = dry().await;
    assert!(!capped.redeemed);
    assert!(capped.reason.contains("daily cap of 1 auto-redemption is reached (1 in the last 24h)"));
    assert!(!f.h.logs("skipped — the daily cap of 1").is_empty());
    f.later(18.0 * H);
    assert!(dry().await.redeemed, "a day later the cap has room again");
    assert_eq!(f.h.consumed().len(), 2);
}

// js: codex-reset-strategy.test.js:409
#[tokio::test(flavor = "local")]
async fn a_reached_per_day_cap_is_asked_before_any_refresh_or_read() {
    let days = [Some(3.0), Some(4.0), Some(5.0)];
    let f = fleet_of(FleetSetup { days: &days, extras: &[], config: per_day(1), refuse_refresh: false });
    let pool = TestPool::new(f.h.am.clone());
    let refreshes: Rc<RefCell<Vec<i64>>> = Rc::default();
    let (am, seen) = (f.h.am.clone(), refreshes.clone());
    pool.on_refresh(move |index| {
        seen.borrow_mut().push(index);
        let refreshed = AccountManager::ensure_token_fresh(&am, index, false);
        async move {
            refreshed.await;
            Ok(())
        }
    });
    let h = Harness::over(f.h.am.clone(), pool, per_day(1));
    let clock = clock_of(&h.redeemer, f.now);
    assert!(h.redeemer.maybe_redeem_for_pool(&[h.account(0)]).await.redeemed);
    let (read, refreshed) = (h.read().len(), refreshes.borrow().len());
    // Past the fleet hold and past the cached rows, three times over.
    for _ in 0..3 {
        clock.set(clock.get() + 7.0 * H);
        let capped = h.redeemer.maybe_redeem_for_pool(&h.am.list()[1..]).await;
        assert!(capped.reason.contains("daily cap of 1"));
    }
    assert_eq!(h.read().len(), read);
    assert_eq!(refreshes.borrow().len(), refreshed);
    assert_eq!(h.consumed(), ["a"]);
}

// js: codex-reset-strategy.test.js:429
#[tokio::test(flavor = "local")]
async fn a_reached_per_day_cap_over_accounts_that_fail_their_preconditions_names_the_precondition() {
    let f = fleet(&[3.0, 1.0], knobs(json!({"autoRedeemMaxPerDay": 1, "autoRedeemMinDaysToReset": 2})));
    assert!(f.named(&["a"]).await.redeemed);
    f.later(7.0 * H);
    let result = f.named(&["b"]).await;
    assert!(!result.redeemed);
    assert!(result.reason.contains("under the 2d minimum"), "{}", result.reason);
    assert_eq!(f.h.consumed(), ["a"]);
}

// js: codex-reset-strategy.test.js:442
#[tokio::test(flavor = "local")]
async fn an_account_the_share_cap_holds_back_has_no_row_read() {
    let f = fleet(&[3.0, 3.0], half_share()).not_caught_up();
    f.same_utc_day(2, 3.0);
    f.h.account(0).update(|a| a.quota.unified_7d = Some(1.3));
    assert!(f.named(&["a", "b"]).await.redeemed);
    assert_eq!(f.h.consumed(), ["a"]);
    let read = f.h.read().len();
    f.later(7.0 * H);
    assert!(f.named(&["b"]).await.reason.contains("share cap allows 1"));
    assert_eq!(f.h.read().len(), read, "past the cached rows, and still not read");
}

// js: codex-reset-strategy.test.js:457
#[tokio::test(flavor = "local")]
async fn an_account_the_share_cap_holds_back_does_not_end_the_walk() {
    let f = fleet(&[3.0, 3.0, 5.0], half_share()).not_caught_up();
    f.same_utc_day(2, 3.0);
    assert!(f.manual(0).await.redeemed);
    f.later(7.0 * H);
    f.h.account(1).update(|a| a.quota.unified_7d = Some(1.3));
    assert!(f.named(&["b", "c"]).await.redeemed);
    assert_eq!(f.h.consumed(), ["a", "c"]);
}

// js: codex-reset-strategy.test.js:473
#[tokio::test(flavor = "local")]
async fn the_per_day_cap_is_logged_once() {
    let f = fleet(&[3.0, 4.0, 5.0], per_day(1)).not_caught_up();
    assert!(f.named(&["a"]).await.redeemed);
    f.later(7.0 * H);
    assert!(f.named(&["b", "c"]).await.reason.contains("daily cap of 1"));
    assert_eq!(
        f.h.logs("skipped"),
        [
            "[TeamClaude] Codex rate-limit reset on \"b\" skipped — the daily cap of 1 auto-redemption is reached (1 in the last 24h)"
        ]
    );
}

// js: codex-reset-strategy.test.js:485
#[tokio::test(flavor = "local")]
async fn the_six_hour_hold_already_keeps_automatic_redemptions_to_four_a_day() {
    for (per_day, spends) in [(None, 4), (Some(4), 4), (Some(10), 4), (Some(3), 3)] {
        let f = fleet(&[3.0; 8], knobs(json!({"autoRedeemMaxPerDay": per_day}))).not_caught_up();
        for _ in 0..48 {
            let mut left = f.h.am.list();
            let consumed = f.h.consumed();
            left.retain(|a| !consumed.contains(&a.name()));
            f.offer(&left).await;
            f.later(30.0 * 60_000.0);
        }
        assert_eq!(f.h.consumed().len(), spends, "autoRedeemMaxPerDay {per_day:?}");
    }
}

// ── A redemption made by hand ────────────────────────────────

// js: codex-reset-strategy.test.js:506
#[tokio::test(flavor = "local")]
async fn a_manual_redemption_takes_a_slot_of_its_cohort() {
    let f = fleet(&[3.0, 3.0], half_share()).not_caught_up();
    f.same_utc_day(2, 3.0);
    assert!(f.manual(0).await.redeemed);
    assert_eq!(f.h.redeemer.ledger.borrow().len(), 1);
    assert!(f.record(0).manual);
    assert_eq!(f.record(0).account, f.h.account(0));
    f.later(7.0 * H);
    let next = f.named(&["b"]).await;
    assert!(!next.redeemed);
    assert!(next.reason.contains("cohort of 2 already had 1 redeemed, the 50% share cap allows 1"));
    assert_eq!(f.h.consumed(), ["a"]);
    assert!(!f.h.logs("\"b\" skipped — its reset cohort of 2 already had 1 redeemed").is_empty());
}

// js: codex-reset-strategy.test.js:526
#[tokio::test(flavor = "local")]
async fn a_manual_redemption_does_not_count_against_the_per_day_cap() {
    let f = fleet(&[3.0, 5.0], per_day(1)).not_caught_up();
    assert!(f.manual(0).await.redeemed);
    assert_eq!(f.h.redeemer.policy_status()["redeemedLast24h"], 0);
    f.later(7.0 * H);
    assert!(f.named(&["b"]).await.redeemed, "the one automatic redemption of the day is still there");
    assert_eq!(f.h.consumed(), ["a", "b"]);
    assert_eq!(f.h.redeemer.policy_status()["redeemedLast24h"], 1);
}

// js: codex-reset-strategy.test.js:539
#[tokio::test(flavor = "local")]
async fn a_redemption_whose_answer_was_lost_is_charged_to_the_cohort_it_was_sent_from() {
    let f = fleet(&[3.0], armed_config());
    f.h.consume(|n, _| if n == 1 { Err(hang_up()) } else { verdict("already_redeemed") });
    let before = f.h.account(0).borrow().quota.unified_7d_reset.expect("a reset");
    assert!(!f.named(&["a"]).await.redeemed);
    assert_eq!(f.h.redeemer.ledger.borrow().len(), 0, "no verdict, no record");
    // The POST did land: a quota read in between already shows the moved timer.
    let moved = f.clock.get() + 7.0 * DAY;
    f.h.account(0).update(|a| a.quota.unified_7d_reset = Some(moved));
    f.later(31.0 * 60_000.0);
    let replay = f.named(&["a"]).await;
    assert!(replay.redeemed);
    assert_eq!(replay.code, Some(Some("already_redeemed".into())));
    assert_eq!(f.h.redeemer.ledger.borrow().len(), 1);
    assert_eq!(f.record(0).cohort, Some((before / DAY).floor()));
}

// js: codex-reset-strategy.test.js:562
#[tokio::test(flavor = "local")]
async fn a_consume_whose_answer_was_lost_comes_back_as_uncertain() {
    let f = fleet(&[3.0], armed_config());
    f.h.consume(|_, _| Err(hang_up()));
    let result = f.offer(&f.h.am.list()).await;
    assert!(!result.redeemed && result.uncertain);
    assert!(result.reason.contains("it may still have been spent"));
    assert_eq!(f.h.consumed(), ["a"]);
}

// ── What the operator sees ───────────────────────────────────

// js: codex-reset-strategy.test.js:573
#[test]
fn describe_answers_for_a_codex_row_and_no_other() {
    let f = fleet(&[3.5], armed_config());
    let standing = f.h.redeemer.describe(&f.h.account(0)).expect("a standing");
    assert_eq!(
        standing.to_json(),
        json!({"armed": true, "exemptReason": null, "creditValueWeeks": 0.5, "daysToReset": 3.5})
    );
    assert_eq!(f.h.redeemer.describe(&account_of(json!({"name": "claude", "type": "oauth"}))), None);
    let off = fleet(&[3.5], json!({"autoRedeemResets": false, "autoRedeemMinDaysToReset": 2}));
    assert_eq!(off.h.redeemer.describe(&off.h.account(0)), None);
    assert_eq!(
        js::stringify(&f.h.redeemer.policy_status()),
        "{\"minDaysToReset\":0,\"maxShare\":1,\"maxPerDay\":0,\"redeemedLast24h\":0}"
    );
}

fn redeem_line(f: &Fleet) -> String {
    let standing = f.h.redeemer.describe(&f.h.account(0)).expect("a standing");
    auto_redeem_line(&json!({"autoRedeem": standing.to_json()}), Paint::plain()).expect("a line")
}

// js: codex-reset-strategy.test.js:600
#[test]
fn the_redeem_line_states_the_days_as_the_floors_reason_does() {
    // 1.04 and 1.96 days: worked back from the weeks and rounded they would read as the minimum.
    for (days, away, to_reset) in [(1.04, "1d away", "(1.0d to reset)"), (1.96, "1.9d away", "(1.9d to reset)")] {
        let line = redeem_line(&fleet(&[days], floor_of_two()));
        assert!(line.contains(&format!("exempt — natural weekly reset is {away}")), "{line}");
        assert!(line.ends_with(to_reset), "{line}");
        assert!(line.contains("under the 2d minimum"), "{line}");
    }
    let line = redeem_line(&fleet(&[6.199], armed_config()));
    assert!(line.ends_with("armed, credit worth 0.88 of a week (6.1d to reset)"), "{line}");
}
