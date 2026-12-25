//! The reset actions, with the parts of `reset-readings.test.js` that need no prober. Every network boundary is
//! stated by the test: these POSTs spend real, scarce resets.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::*;
use crate::account_manager::make_account;
use crate::claude_resets::{
    ClaimVerdict, ClaudeRedeemResult, ClaudeRedeemerOptions, StatusRead, claim_claude_reset, fetch_claude_reset_status,
    parse_reset_status,
};
use crate::codex_reset_credits::{
    CodexRedeemerOptions, ConsumeVerdict, CreditDetails, consume_reset_credit, fetch_reset_credit_details,
};
use crate::codex_usage::CodexUsage;
use crate::config::live;
use crate::error::{Error, Result};
use crate::js::date;
use crate::oauth::{Usage, UsageError, fetch_usage};
use crate::support::Gate;
use crate::transport::fetch::{FetchResponse, override_fetch};

const HOUR: f64 = 3_600_000.0;

fn now_at() -> f64 {
    date::parse("2026-11-13T12:00:00Z")
}

fn iso(ms: f64) -> String {
    date::iso_string(ms)
}

fn with(mut entry: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().into_iter().flatten() {
        entry[key] = value.clone();
    }
    entry
}

fn raw_grant(extra: Value) -> Value {
    let base = json!({
        "id": "weekly", "label": "Weekly reset", "resets_total": 2, "resets_left": 1, "usable_now": true,
        "paused": false, "clears": ["seven_day"], "ends_at": iso(now_at() + 24.0 * HOUR),
    });
    with(base, extra)
}

fn block(extra: Value) -> Value {
    let fable = json!({"id": "fable", "clears": ["seven_day_overage_included"], "label": "Fable reset"});
    let base = json!({
        "eligible": true, "at_limit": true, "exhausted": ["seven_day"], "next_grant_id": "weekly",
        "grants": [raw_grant(json!({})), raw_grant(fable)],
    });
    with(base, extra)
}

fn grants_block(grants: Value) -> Value {
    block(json!({"grants": grants}))
}

fn credit_as(id: &str, extra: impl FnOnce(&mut ResetCredit)) -> ResetCredit {
    let mut credit = ResetCredit {
        id: id.into(),
        title: Some("Full reset".into()),
        status: Some("available".into()),
        supported_by_plan: true,
        expires_at: Some(now_at() + 24.0 * HOUR),
    };
    extra(&mut credit);
    credit
}

fn credit() -> ResetCredit {
    credit_as("credit-1", |_| {})
}

#[derive(Default)]
struct Calls {
    tokens: Vec<i64>,
    statuses: usize,
    details: usize,
    claims: Vec<(String, String)>,
    consumes: Vec<(Option<String>, String)>,
    clear: Vec<i64>,
    rejected: Vec<i64>,
    usage: usize,
    logs: Vec<String>,
}

type EnsureFn = Rc<dyn Fn(i64) -> LocalBoxFuture<'static, Result<()>>>;

/// The sample's stand-in for the manager.
struct FakePool {
    accounts: RefCell<Vec<AccountRef>>,
    calls: Rc<RefCell<Calls>>,
    ensure: RefCell<Option<EnsureFn>>,
    usage_fails: Cell<bool>,
}

impl FakePool {
    fn applied(&self) -> Result<()> {
        if self.usage_fails.get() {
            return Err(Error::new("quota failed"));
        }
        self.calls.borrow_mut().usage += 1;
        Ok(())
    }
}

impl RedeemPool for FakePool {
    fn accounts(&self) -> Vec<AccountRef> {
        self.accounts.borrow().clone()
    }

    fn ensure_token_fresh(self: Rc<Self>, index: i64) -> LocalBoxFuture<'static, Result<()>> {
        let ensure = self.ensure.borrow().clone();
        match ensure {
            Some(ensure) => ensure(index),
            None => {
                self.calls.borrow_mut().tokens.push(index);
                std::future::ready(Ok(())).boxed_local()
            }
        }
    }

    fn unavailable_reason(&self, _account: &AccountRef, _model: Option<&str>) -> Option<&'static str> {
        Some("quota")
    }

    fn weekly_bucket_for(&self, _model: Option<&str>) -> String {
        "unified7d".into()
    }

    fn threshold_for(&self, _bucket: &str, _account: &AccountRef) -> f64 {
        1.0
    }

    fn weekly_parked_buckets(&self, _account: &AccountRef, _model: Option<&str>) -> Result<Option<Vec<String>>> {
        Ok(None)
    }

    fn apply_usage_data(&self, _index: i64, _usage: &Usage) -> Result<()> {
        self.applied()
    }

    fn apply_codex_usage_data(&self, _index: i64, _usage: &CodexUsage) -> Result<()> {
        self.applied()
    }

    fn clear_rate_limited(&self, index: i64) {
        self.calls.borrow_mut().clear.push(index);
    }

    fn clear_upstream_rejected(&self, index: i64) {
        self.calls.borrow_mut().rejected.push(index);
    }
}

struct Setup {
    codex: bool,
    status: Value,
    credits: Vec<ResetCredit>,
    extra: Value,
    armed: bool,
}

fn setup() -> Setup {
    Setup { codex: false, status: block(json!({})), credits: vec![credit()], extra: json!({}), armed: false }
}

fn codex_setup() -> Setup {
    Setup { codex: true, ..setup() }
}

fn by_provider(codex: bool) -> Setup {
    Setup { codex, ..setup() }
}

struct Harness {
    pool: Rc<FakePool>,
    account: AccountRef,
    calls: Rc<RefCell<Calls>>,
    clock: Rc<Cell<f64>>,
    claude: Rc<ClaudeResetRedeemer>,
    codex: Rc<ResetCreditRedeemer>,
    actions: Rc<ResetActions>,
}

fn account_of(extra: &Value, codex: bool, index: i64) -> AccountRef {
    let mut entry = json!({
        "name": "test-account", "type": "oauth", "accessToken": "fake-token", "orgUuid": "org-1",
    });
    if codex {
        entry = with(entry, json!({"provider": "codex", "accountId": "acct-1"}));
    }
    let account = AccountRef::new(make_account(&with(entry, extra.clone()), index, None));
    account.update(|a| {
        a.quota.unified_7d = Some(1.0);
        a.quota.unified_7d_reset = Some(now_at() + 7.0 * 24.0 * HOUR);
    });
    account
}

fn claude_reset() -> Result<ClaimVerdict> {
    Ok(ClaimVerdict {
        result: Some("reset".into()),
        resets_left: Some(0),
        cleared: vec!["seven_day".into()],
        ..ClaimVerdict::default()
    })
}

fn claimed(result: &str) -> Result<ClaimVerdict> {
    Ok(ClaimVerdict { result: Some(result.into()), ..ClaimVerdict::default() })
}

fn consumed(code: &str) -> Result<ConsumeVerdict> {
    Ok(ConsumeVerdict { code: Some(code.into()), windows_reset: 2.0, credit: None })
}

fn zero_week() -> Usage {
    let reading = crate::account_manager::WindowReading { utilization: Some(0.0), reset_at: None };
    Usage { seven_day: Some(reading), ..Usage::default() }
}

fn status_read(block: &Value) -> Result<StatusRead, UsageError> {
    Ok(StatusRead { reset: parse_reset_status(block), usage: Some(zero_week()) })
}

fn failed(error: &str, status: Option<u16>, retry_at: Option<f64>) -> UsageError {
    UsageError { error: error.into(), status, retry_at }
}

fn too_many() -> UsageError {
    failed("HTTP 429", Some(429), None)
}

fn harness(setup: Setup) -> Harness {
    let Setup { codex, status, credits, extra, armed } = setup;
    let calls = Rc::new(RefCell::new(Calls::default()));
    let account = account_of(&extra, codex, 0);
    let pool = Rc::new(FakePool {
        accounts: RefCell::new(vec![account.clone()]),
        calls: calls.clone(),
        ensure: RefCell::default(),
        usage_fails: Cell::new(false),
    });
    let clock = Rc::new(Cell::new(now_at()));
    let now: NowFn = {
        let clock = clock.clone();
        Rc::new(move || clock.get())
    };
    let config = live(json!({"autoRedeemResets": armed}));
    let logged = calls.clone();
    let log: crate::claude_resets::LogFn = Rc::new(move |line| logged.borrow_mut().logs.push(line.to_string()));
    let claude = ClaudeResetRedeemer::new(
        pool.clone(),
        ClaudeRedeemerOptions {
            config: Some(config.clone()),
            now: Some(now.clone()),
            log: Some(log.clone()),
            ..ClaudeRedeemerOptions::default()
        },
    );
    let codex_redeemer = ResetCreditRedeemer::new(
        pool.clone(),
        CodexRedeemerOptions {
            config: Some(config),
            now: Some(now.clone()),
            log: Some(log),
            ..CodexRedeemerOptions::default()
        },
    );
    let actions = create_reset_actions(pool.clone(), claude.clone(), codex_redeemer.clone(), Some(now));
    let h = Harness { pool, account, calls, clock, claude, codex: codex_redeemer, actions };
    h.statuses(move |_| status_read(&status));
    h.details(move |_| Ok(credits.clone()));
    h.claim(|_| claude_reset());
    h.consume(|_| consumed("reset"));
    h.codex.usage_fn.replace(Rc::new(|_, _| std::future::ready(Ok(CodexUsage::default())).boxed_local()));
    h
}

impl Harness {
    /// `read(n)` for the nth status read.
    fn statuses(&self, read: impl Fn(usize) -> Result<StatusRead, UsageError> + 'static) {
        let calls = self.calls.clone();
        self.claude.status_fn.replace(Rc::new(move |_, _| {
            calls.borrow_mut().statuses += 1;
            let n = calls.borrow().statuses;
            std::future::ready(read(n)).boxed_local()
        }));
    }

    fn details(&self, read: impl Fn(usize) -> Result<Vec<ResetCredit>, UsageError> + 'static) {
        let calls = self.calls.clone();
        self.codex.details_fn.replace(Rc::new(move |_, _| {
            calls.borrow_mut().details += 1;
            let n = calls.borrow().details;
            let read = read(n).map(|credits| {
                let available_count = credits.len() as f64;
                CreditDetails { credits, available_count }
            });
            std::future::ready(read).boxed_local()
        }));
    }

    fn claim(&self, answer: impl Fn(usize) -> Result<ClaimVerdict> + 'static) {
        let calls = self.calls.clone();
        self.claude.claim_fn.replace(Rc::new(move |_, grant, request, _| {
            calls.borrow_mut().claims.push((grant.to_string(), request.to_string()));
            let n = calls.borrow().claims.len();
            std::future::ready(answer(n)).boxed_local()
        }));
    }

    fn consume(&self, answer: impl Fn(usize) -> Result<ConsumeVerdict> + 'static) {
        let calls = self.calls.clone();
        self.codex.consume_fn.replace(Rc::new(move |_, credit, key, _| {
            calls.borrow_mut().consumes.push((credit.map(str::to_string), key.to_string()));
            let n = calls.borrow().consumes.len();
            std::future::ready(answer(n)).boxed_local()
        }));
    }

    async fn read(&self) -> ResetDetails {
        self.actions.read(&self.account).await
    }

    async fn redeem(&self, id: &str) -> ManualRedeemResult {
        self.actions.redeem(&self.account, id, false).await
    }

    /// The chosen grant of the harness's provider.
    async fn redeem_own(&self) -> ManualRedeemResult {
        let id = if codex_account(&self.account) { "credit-1" } else { "weekly" };
        self.redeem(id).await
    }

    /// The automatic path of the harness's provider.
    fn auto(&self) -> LocalBoxFuture<'static, (bool, String)> {
        if codex_account(&self.account) {
            let attempt = self.codex.maybe_redeem_for_pool(std::slice::from_ref(&self.account));
            attempt.map(|r| (r.redeemed, r.reason)).boxed_local()
        } else {
            let attempt = self.claude.maybe_redeem_for_pool(std::slice::from_ref(&self.account), None);
            attempt.map(|r: ClaudeRedeemResult| (r.redeemed, r.reason)).boxed_local()
        }
    }

    fn spends(&self) -> usize {
        let calls = self.calls.borrow();
        calls.claims.len() + calls.consumes.len()
    }

    /// The replay key of the nth spend.
    fn key(&self, at: usize) -> String {
        let calls = self.calls.borrow();
        if codex_account(&self.account) { calls.consumes[at].1.clone() } else { calls.claims[at].1.clone() }
    }

    fn remove_all(&self) {
        self.pool.accounts.borrow_mut().clear();
    }
}

// js: reset-actions.test.js:48
#[test]
fn grant_kind_follows_clears_before_the_session_type() {
    let kind = |clears: &[&str], grant_type: Option<&str>| {
        claude_grant_kind(&crate::claude_resets::ResetGrant {
            clears: clears.iter().map(|c| c.to_string()).collect(),
            grant_type: grant_type.map(str::to_string),
            ..Default::default()
        })
    };
    assert_eq!(kind(&["five_hour", "seven_day_overage_included"], Some("session")), "fable");
    assert_eq!(kind(&["seven_day", "seven_day_overage_included"], Some("full")), "weekly");
    assert_eq!(kind(&["five_hour"], Some("session")), "session");
    assert_eq!(kind(&[], None), "weekly");
}

// js: reset-actions.test.js:55
#[test]
fn reset_status_keeps_the_new_grant_fields_and_sanitizes_text() {
    let grant = raw_grant(json!({
        "label": format!("\u{1b}[31mWeekly\nreset{}", "x".repeat(100)), "resets_total": 3,
        "starts_at": iso(now_at() - HOUR), "type": "full", "gives_back_weekly": true, "use_requires_limit": false,
        "percent_used": {"seven_day": 75, "five_hour": 0, "invalid": 101, "fraction": 0.5, "string": "10"},
        "blocking": ["seven_day", 10, "x".repeat(65)],
        "unavailable_reason": format!("upstream\nreason{}", "x".repeat(40)),
    }));
    let parsed = parse_reset_status(&block(json!({
        "weekly_resets_at": iso(now_at() + HOUR), "grants": [grant],
    })))
    .unwrap();
    let g = &parsed.grants[0];
    assert_eq!(parsed.weekly_resets_at, Some(now_at() + HOUR));
    assert_eq!(g.resets_total, Some(3.0));
    assert_eq!(g.starts_at, Some(now_at() - HOUR));
    assert_eq!(g.grant_type.as_deref(), Some("full"));
    assert!(g.gives_back_weekly);
    assert_eq!(g.use_requires_limit, Some(false));
    assert_eq!(g.percent_used.clone().map(Value::Object), Some(json!({"seven_day": 75, "five_hour": 0})));
    assert_eq!(g.blocking, ["seven_day"]);
    let label = g.label.as_deref().unwrap();
    assert!(label.starts_with("Weekly reset") && label.len() <= 64, "{label}");
    let reason = g.unavailable_reason.as_deref().unwrap();
    assert!(reason.starts_with("upstream reason") && reason.len() <= 32, "{reason}");
}

// js: reset-actions.test.js:77
#[test]
fn invalid_and_absent_grant_fields_use_safe_defaults() {
    let grant = raw_grant(json!({
        "label": {}, "resets_total": -1, "starts_at": "bad", "type": "unknown", "gives_back_weekly": "yes",
        "use_requires_limit": "no", "percent_used": [], "blocking": {}, "unavailable_reason": 123,
    }));
    let parsed = parse_reset_status(&block(json!({"weekly_resets_at": 123, "grants": [grant]}))).unwrap();
    let g = &parsed.grants[0];
    assert_eq!(parsed.weekly_resets_at, None);
    assert_eq!((g.label.clone(), g.resets_total, g.starts_at, g.grant_type.clone()), (None, None, None, None));
    assert!(!g.gives_back_weekly);
    assert_eq!(g.use_requires_limit, None);
    assert_eq!(g.percent_used, None);
    assert!(g.blocking.is_empty());
    assert_eq!(g.unavailable_reason, None);
}

fn answering(body: Value) -> (crate::transport::fetch::FetchGuard, Rc<RefCell<Vec<Value>>>) {
    let sent: Rc<RefCell<Vec<Value>>> = Rc::default();
    let recorded = sent.clone();
    let guard = override_fetch(move |_, options| {
        let request = options.body.as_ref().and_then(|b| js::parse_bytes(b).ok()).unwrap_or_default();
        recorded.borrow_mut().push(request);
        std::future::ready(Ok(FetchResponse::json_body(200, &body)))
    });
    (guard, sent)
}

// js: reset-actions.test.js:95
#[tokio::test(flavor = "local")]
async fn a_claim_verdict_carries_the_weekly_reset_date() {
    let (_guard, _) = answering(json!({"result": "reset", "weekly_resets_at": iso(now_at() + HOUR)}));
    let account = account_of(&json!({"accessToken": "fake", "orgUuid": "org"}), false, 0);
    let result = claim_claude_reset(&account, "weekly", "req", None).await.unwrap();
    assert_eq!(result.weekly_resets_at, Some(now_at() + HOUR));
}

// js: reset-actions.test.js:102
#[tokio::test(flavor = "local")]
async fn a_claude_detail_read_names_all_grants_the_next_one_and_the_weekly_date() {
    let h = harness(Setup { status: block(json!({"weekly_resets_at": iso(now_at() + HOUR)})), ..setup() });
    let details = h.read().await;
    assert_eq!(h.calls.borrow().tokens, [0]);
    assert_eq!(details.provider, "claude");
    assert_eq!(details.error, None);
    assert_eq!(details.ineligible_reason, None);
    assert_eq!(details.at_limit, Some(true));
    assert_eq!(details.exhausted, ["seven_day"]);
    assert_eq!(details.cooldown_until, None);
    assert_eq!(details.weekly_resets_at, Some(now_at() + HOUR));
    assert_eq!(details.fleet_hold_until, None);
    assert_eq!(
        js::stringify(&details.grants[0].to_json()),
        js::stringify(
            &json!({"id": "weekly", "kind": "weekly", "label": "Weekly reset", "resetsLeft": 1, "resetsTotal": 2,
            "clears": ["seven_day"], "endsAt": js::value::number(now_at() + 24.0 * HOUR), "next": true,
            "blocked": null, "warnings": []})
        )
    );
    assert_eq!(details.grants[1].kind, "fable");
    assert!(!details.grants[1].next);
}

// js: reset-actions.test.js:120
#[tokio::test(flavor = "local")]
async fn auto_policy_objections_are_warnings_not_hard_blocks() {
    let status = block(json!({"at_limit": false, "exhausted": ["five_hour"], "cooldown_until": iso(now_at() + HOUR)}));
    let h = harness(Setup { status, ..setup() });
    h.claude.hold_fleet(now_at() + HOUR);
    let details = h.read().await;
    assert_eq!(details.cooldown_until, Some(now_at() + HOUR));
    assert_eq!(details.fleet_hold_until, Some(now_at() + HOUR));
    let g = &details.grants[0];
    assert_eq!(g.blocked, None);
    for part in ["not at a usage limit", "no weekly limit", "does not clear five_hour", "cooldown", "0 min ago"] {
        assert!(g.warnings.iter().any(|w| w.contains(part)), "{part}: {:?}", g.warnings);
    }
    let id = g.id.clone();
    assert!(h.redeem(&id).await.redeemed);
}

// js: reset-actions.test.js:137
#[tokio::test(flavor = "local")]
async fn a_grant_that_needs_no_usage_limit_does_not_warn_about_one() {
    let status = block(json!({"at_limit": false, "exhausted": [],
        "grants": [raw_grant(json!({"use_requires_limit": false}))]}));
    let h = harness(Setup { status, ..setup() });
    assert_eq!(h.read().await.grants[0].warnings, ["no weekly limit is exhausted"]);
}

// js: reset-actions.test.js:143
#[tokio::test(flavor = "local")]
async fn claude_hard_blocks_stop_the_claim_on_a_fresh_read() {
    let cases = [
        (json!({"resets_left": 0}), json!({}), json!({}), "no resets left"),
        (json!({"paused": true}), json!({}), json!({}), "paused"),
        (json!({"usable_now": false, "unavailable_reason": "future"}), json!({}), json!({}), "not usable now (future)"),
        (json!({"ends_at": iso(now_at())}), json!({}), json!({}), "expired"),
        (
            json!({}),
            json!({"eligible": false, "ineligible_reason": "tier"}),
            json!({}),
            "not eligible for resets (tier)",
        ),
        (json!({}), json!({}), json!({"disabled": true}), "disabled"),
        (json!({}), json!({}), json!({"orgUuid": null}), "organization"),
    ];
    for (grant, status, extra, reason) in cases {
        let status = block(with(status, json!({"grants": [raw_grant(grant)]})));
        let h = harness(Setup { status, extra, ..setup() });
        let read = h.read().await;
        let blocked = read.grants[0].blocked.as_deref().unwrap_or_default();
        assert!(blocked.contains(reason), "{reason}: {blocked}");
        let result = h.redeem("weekly").await;
        assert!(!result.redeemed && !result.uncertain);
        assert!(result.message.contains(reason), "{reason}: {}", result.message);
        assert_eq!(h.calls.borrow().claims.len(), 0);
    }
}

// js: reset-actions.test.js:164
#[tokio::test(flavor = "local")]
async fn unsupported_account_types_and_backends_never_read_or_spend() {
    for extra in [json!({"type": "api-key"}), json!({"upstream": "https://example.invalid"})] {
        let h = harness(Setup { extra, ..setup() });
        let details = h.read().await;
        assert!(details.error.as_deref().unwrap().contains("not an OAuth"));
        assert!(details.grants.is_empty());
        assert!(h.redeem("weekly").await.message.contains("not an OAuth"));
        let calls = h.calls.borrow();
        assert_eq!(calls.statuses + calls.details + calls.claims.len() + calls.consumes.len(), 0);
    }
}

// js: reset-actions.test.js:175
#[tokio::test(flavor = "local")]
async fn a_long_lived_account_never_reads_or_spends() {
    let h = harness(Setup { extra: json!({"longLived": true}), ..setup() });
    let details = h.read().await;
    assert!(details.error.as_deref().unwrap().contains("long-lived token serves inference only"));
    assert!(details.grants.is_empty());
    assert!(h.redeem("weekly").await.message.contains("long-lived token serves inference only"));
    let calls = h.calls.borrow();
    assert_eq!(calls.statuses + calls.details + calls.claims.len() + calls.consumes.len(), 0);
}

/// The claim goes through the real `claim_claude_reset`, against a stubbed `fetch`.
fn claim_on_the_wire(h: &Harness) {
    let calls = h.calls.clone();
    h.claude.claim_fn.replace(Rc::new(move |account, grant, request, timeout| {
        calls.borrow_mut().claims.push((grant.to_string(), request.to_string()));
        claim_claude_reset(account, grant, request, timeout)
    }));
}

fn fable_cleared() -> Value {
    json!({"result": "reset", "resets_left": 0, "cleared": ["seven_day_overage_included"]})
}

// js: reset-actions.test.js:184
#[tokio::test(flavor = "local")]
async fn a_manual_claim_sends_the_chosen_grant_and_re_applies_quota() {
    let (_guard, sent) = answering(fable_cleared());
    let h = harness(setup());
    claim_on_the_wire(&h);
    let result = h.redeem("fable").await;
    assert_eq!(sent.borrow()[0]["grant_id"], "fable");
    assert!(!sent.borrow()[0]["request_id"].as_str().unwrap().is_empty());
    assert_eq!(
        result.to_json(),
        json!({"redeemed": true, "uncertain": false,
            "message": "Manually redeemed a claude reset on \"test-account\" (reset)", "result": "reset",
            "resetsLeft": 0, "cleared": ["seven_day_overage_included"]})
    );
    assert_eq!(h.calls.borrow().clear, [0]);
    assert_eq!(h.calls.borrow().rejected, [0]);
    assert_eq!(h.calls.borrow().usage, 1);
    assert_eq!(h.calls.borrow().statuses, 2);
    assert_eq!(h.account.borrow().quota.claude_reset_hold_until, Some(now_at() + HOUR));
    assert_eq!(h.claude.fleet_hold_until(), now_at() + HOUR);
    let logs = h.calls.borrow().logs.clone();
    assert!(logs.iter().all(|line| line.to_lowercase().contains("manual")), "{logs:?}");
}

// js: reset-actions.test.js:203
#[tokio::test(flavor = "local")]
async fn manual_ignores_the_opt_out_and_the_fleet_hold() {
    for codex in [false, true] {
        let h = harness(Setup { extra: json!({"autoRedeemReset": false}), ..by_provider(codex) });
        if codex {
            h.codex.hold_fleet(now_at() + HOUR);
        } else {
            h.claude.hold_fleet(now_at() + HOUR);
        }
        assert!(h.redeem_own().await.redeemed, "codex={codex}");
    }
}

// js: reset-actions.test.js:213
#[tokio::test(flavor = "local")]
async fn manual_retries_replay_per_grant_keys() {
    let h = harness(setup());
    h.claim(|n| {
        if n < 3 {
            Err(Error::new("socket hang up"))
        } else {
            Ok(ClaimVerdict {
                result: Some("already_used".into()),
                resets_left: Some(0),
                cleared: vec!["seven_day".into()],
                ..ClaimVerdict::default()
            })
        }
    });
    let first = h.redeem("weekly").await;
    assert!(!first.redeemed && first.uncertain);
    assert!(first.message.contains("test-account") && first.message.contains("may still have gone through"));
    assert_eq!(h.claude.fleet_hold_until(), now_at() + HOUR / 2.0);
    h.redeem("fable").await;
    assert!(h.redeem("weekly").await.redeemed);
    assert_eq!(h.key(0), h.key(2));
    assert_ne!(h.key(0), h.key(1));
    assert_eq!(h.claude.fleet_hold_until(), now_at() + HOUR);
}

// js: reset-actions.test.js:228
#[tokio::test(flavor = "local")]
async fn manual_claims_read_again_instead_of_trusting_the_previous_read() {
    let h = harness(setup());
    h.statuses(|n| status_read(&grants_block(json!([raw_grant(json!({"resets_left": i32::from(n == 1)}))]))));
    assert_eq!(h.read().await.grants[0].blocked, None);
    assert!(h.redeem("weekly").await.message.contains("no resets left"));
    assert_eq!(h.calls.borrow().claims.len(), 0);
    assert_eq!(h.calls.borrow().tokens, [0, 0]);
}

// js: reset-actions.test.js:236
#[tokio::test(flavor = "local")]
async fn missing_grants_spend_nothing_while_failed_panel_reads_keep_cached_grants() {
    let h = harness(setup());
    assert!(h.redeem("missing").await.message.contains("no longer listed"));
    h.statuses(|_| Err(failed("HTTP 503", None, None)));
    let details = h.read().await;
    assert_eq!(details.error.as_deref(), Some("HTTP 503"));
    assert!(details.stale);
    assert_eq!(details.seen_at, Some(now_at()));
    assert_eq!(details.grants[0].id, "weekly");
    assert_eq!(h.calls.borrow().claims.len(), 0);
}

fn later(h: &Harness, ms: f64) {
    h.clock.set(h.clock.get() + ms);
}

// js: reset-actions.test.js:248
#[tokio::test(flavor = "local")]
async fn a_held_grant_is_claimed_on_a_reading_up_to_15_minutes_old_after_a_429() {
    for age in [3.0, 15.0] {
        let (_guard, sent) = answering(fable_cleared());
        let h = harness(setup());
        claim_on_the_wire(&h);
        h.read().await;
        later(&h, age * 60_000.0);
        h.statuses(|_| Err(too_many()));
        let result = h.redeem("fable").await;
        assert!(result.redeemed);
        assert_eq!(sent.borrow()[0]["grant_id"], "fable");
        assert_eq!(result.resets_left, Some(Some(0)));
        assert_eq!(result.cleared, Some(vec!["seven_day_overage_included".to_string()]));
        let logs = h.calls.borrow().logs.clone();
        assert_eq!(logs.iter().filter(|l| l.contains("fresh reset read failed")).count(), 1);
        let line = format!(
            "fresh reset read failed (HTTP 429); claiming on the reading from {age}m ago — upstream checks the claim"
        );
        assert!(logs.iter().any(|l| l.contains(&line)), "{logs:?}");
        assert_eq!(h.calls.borrow().clear, [0]);
        assert_eq!(h.calls.borrow().rejected, [0]);
    }
}

// js: reset-actions.test.js:271
#[tokio::test(flavor = "local")]
async fn the_manual_fallback_also_handles_other_errors_and_thrown_reads() {
    for error in ["HTTP 503", "connection lost"] {
        let h = harness(setup());
        h.read().await;
        h.statuses(move |_| Err(failed(error, None, None)));
        assert!(h.redeem("weekly").await.redeemed, "{error}");
        assert_eq!(h.calls.borrow().claims.len(), 1);
    }
}

// js: reset-actions.test.js:281
#[tokio::test(flavor = "local")]
async fn a_missing_or_old_fallback_declines_and_names_the_wait() {
    for age in [None, Some(15.0 * 60_000.0 + 1.0), Some(20.0 * 60_000.0)] {
        for retry_ms in [None, Some(90_000.0), Some(180_000.0)] {
            let h = harness(setup());
            if let Some(age) = age {
                h.read().await;
                later(&h, age);
            }
            let clock = h.clock.clone();
            h.statuses(move |_| Err(failed("HTTP 429", Some(429), retry_ms.map(|ms| clock.get() + ms))));
            let result = h.redeem("weekly").await;
            assert!(!result.redeemed && !result.uncertain);
            let expected = format!(
                "could not read reset status (HTTP 429) and no recent reading to fall back on — try again in {}s",
                retry_ms.unwrap_or(120_000.0) / 1000.0
            );
            assert!(result.message.contains(&expected), "{}", result.message);
            assert_eq!(h.calls.borrow().claims.len(), 0);
        }
    }
}

// js: reset-actions.test.js:297
#[tokio::test(flavor = "local")]
async fn the_fallback_requires_the_chosen_grant_to_be_held_and_unblocked_now() {
    let lists = [
        json!([]),
        json!([raw_grant(json!({"id": "another"}))]),
        json!([raw_grant(json!({"resets_left": 0}))]),
        json!([raw_grant(json!({"paused": true}))]),
        json!([raw_grant(json!({"usable_now": false}))]),
        json!([raw_grant(json!({"ends_at": iso(now_at() + 60_000.0)}))]),
    ];
    for grants in lists {
        let h = harness(Setup { status: grants_block(grants.clone()), ..setup() });
        h.read().await;
        later(&h, 3.0 * 60_000.0);
        h.statuses(|_| Err(too_many()));
        let result = h.redeem("weekly").await;
        assert!(result.message.contains("no recent reading to fall back on"), "{grants}: {}", result.message);
        assert_eq!(h.calls.borrow().claims.len(), 0);
    }
}

// js: reset-actions.test.js:309
#[tokio::test(flavor = "local")]
async fn a_successful_fresh_read_with_a_missing_grant_never_falls_back() {
    let h = harness(setup());
    h.statuses(|n| status_read(&grants_block(if n == 1 { json!([raw_grant(json!({}))]) } else { json!([]) })));
    h.read().await;
    assert!(h.redeem("weekly").await.message.contains("no longer listed"));
    assert_eq!(h.calls.borrow().claims.len(), 0);
}

// js: reset-actions.test.js:316
#[tokio::test(flavor = "local")]
async fn codex_and_automatic_claude_redemption_require_a_successful_fresh_read() {
    for codex in [false, true] {
        let h = harness(Setup { armed: true, ..by_provider(codex) });
        h.read().await;
        if codex {
            h.details(|_| Err(too_many()));
            assert!(!h.redeem("credit-1").await.redeemed);
        } else {
            h.statuses(|_| Err(too_many()));
            assert!(!h.auto().await.0);
        }
        assert_eq!(h.spends(), 0);
    }
}

// js: reset-actions.test.js:331
#[tokio::test(flavor = "local")]
async fn a_claude_success_keeps_its_verdict_when_the_re_read_returns_429() {
    for manual in [false, true] {
        let h = harness(Setup { armed: true, ..setup() });
        let calls = h.calls.clone();
        h.statuses(move |n| {
            if n == 1 {
                return Ok(StatusRead { reset: parse_reset_status(&block(json!({}))), usage: None });
            }
            assert_eq!(calls.borrow().clear, [0], "clear the rate-limit hold before reading");
            assert_eq!(calls.borrow().rejected, [0], "clear the upstream rejection before reading");
            Err(too_many())
        });
        let (redeemed, result, left, cleared) = if manual {
            let r = h.redeem("weekly").await;
            (r.redeemed, r.result, r.resets_left, r.cleared)
        } else {
            let r = h.claude.maybe_redeem_for_pool(std::slice::from_ref(&h.account), None).await;
            (r.redeemed, r.result, r.resets_left, r.cleared)
        };
        assert!(redeemed);
        assert_eq!(result, Some(Some("reset".into())));
        assert_eq!(left, Some(Some(0)));
        assert_eq!(cleared, Some(vec!["seven_day".to_string()]));
        assert_eq!(h.calls.borrow().usage, 0);
        assert!(h.actions.cached(&h.account).unwrap().stale);
    }
}

fn refresh_with(h: &Harness, f: impl Fn(i64) -> LocalBoxFuture<'static, Result<()>> + 'static) {
    h.pool.ensure.replace(Some(Rc::new(f)));
}

// js: reset-actions.test.js:351
#[tokio::test(flavor = "local")]
async fn a_failed_refresh_and_a_thrown_read_are_reported_without_spending() {
    let h = harness(setup());
    refresh_with(&h, |_| std::future::ready(Err(Error::new("token failed"))).boxed_local());
    assert!(h.read().await.error.unwrap().contains("token failed"));
    assert!(h.redeem("weekly").await.message.contains("token failed"));
    assert_eq!(h.calls.borrow().statuses + h.calls.borrow().claims.len(), 0);
    refresh_with(&h, |_| std::future::ready(Ok(())).boxed_local());
    h.statuses(|_| Err(failed("read failed", None, None)));
    assert!(h.read().await.error.unwrap().contains("read failed"));
    assert_eq!(h.calls.borrow().claims.len(), 0);
}

// js: reset-actions.test.js:363
#[tokio::test(flavor = "local")]
async fn a_manual_decline_clears_the_request_key_and_sets_no_hold() {
    for codex in [false, true] {
        let h = harness(by_provider(codex));
        h.claim(|_| claimed("not_limited"));
        h.consume(|_| consumed("nothing_to_reset"));
        let result = h.redeem_own().await;
        assert!(!result.redeemed && !result.uncertain);
        assert!(result.message.contains("upstream declined"));
        assert_eq!(h.read().await.fleet_hold_until, None);
        h.redeem_own().await;
        assert_ne!(h.key(0), h.key(1));
    }
}

/// The first answer of a read waits until it is released.
fn gated_read(h: &Harness, codex: bool) -> (Gate, Gate, Rc<Cell<usize>>) {
    let (started, release, reads) = (Gate::new(), Gate::new(), Rc::new(Cell::new(0)));
    let (s, r, n) = (started.clone(), release.clone(), reads.clone());
    let wait = move || {
        n.set(n.get() + 1);
        let (s, r, first) = (s.clone(), r.clone(), n.get() == 1);
        async move {
            if first {
                s.open();
                r.opened().await;
            }
        }
    };
    if codex {
        h.codex.details_fn.replace(Rc::new(move |_, _| {
            let wait = wait();
            async move {
                wait.await;
                Ok(CreditDetails { credits: vec![credit()], available_count: 1.0 })
            }
            .boxed_local()
        }));
    } else {
        h.claude.status_fn.replace(Rc::new(move |_, _| {
            let wait = wait();
            async move {
                wait.await;
                Ok(StatusRead { reset: parse_reset_status(&block(json!({}))), usage: None })
            }
            .boxed_local()
        }));
    }
    (started, release, reads)
}

// js: reset-actions.test.js:379
#[tokio::test(flavor = "local")]
async fn a_manual_redemption_is_refused_while_an_auto_attempt_is_in_flight() {
    for codex in [false, true] {
        let h = harness(Setup { armed: true, ..by_provider(codex) });
        let (started, release, reads) = gated_read(&h, codex);
        let attempt = h.auto();
        started.opened().await;
        let result = h.redeem_own().await;
        assert!(result.message.contains("automatic reset is in progress"), "{}", result.message);
        assert_eq!(reads.get(), 1, "declined before a read of its own");
        assert_eq!(h.spends(), 0);
        release.open();
        assert!(attempt.await.0);
    }
}

// js: reset-actions.test.js:403
#[tokio::test(flavor = "local")]
async fn an_account_removed_before_the_panel_acts_is_neither_read_nor_claimed_on() {
    let h = harness(setup());
    h.remove_all();
    assert_eq!(h.read().await.error.as_deref(), Some("account is no longer listed"));
    assert_eq!(h.redeem("weekly").await.message, "Manual reset on \"test-account\": account is no longer listed");
    assert!(h.calls.borrow().tokens.is_empty(), "no token refresh for an account that is gone");
    assert_eq!(h.calls.borrow().statuses + h.calls.borrow().claims.len(), 0);
}

/// The reads remove every account before they answer.
fn removing_reads(h: &Harness) {
    let pool = Rc::downgrade(&h.pool);
    let status = h.claude.status_fn.borrow().clone();
    let gone = pool.clone();
    h.claude.status_fn.replace(Rc::new(move |account, timeout| {
        if let Some(pool) = gone.upgrade() {
            pool.accounts.borrow_mut().clear();
        }
        status(account, timeout)
    }));
    let details = h.codex.details_fn.borrow().clone();
    h.codex.details_fn.replace(Rc::new(move |account, timeout| {
        if let Some(pool) = pool.upgrade() {
            pool.accounts.borrow_mut().clear();
        }
        details(account, timeout)
    }));
}

// js: reset-actions.test.js:414
#[tokio::test(flavor = "local")]
async fn an_account_removed_while_its_details_are_read_is_never_claimed_on() {
    for codex in [false, true] {
        let h = harness(by_provider(codex));
        removing_reads(&h);
        let result = h.redeem_own().await;
        assert_eq!(result.message, "Manual reset on \"test-account\": account is no longer listed");
        assert_eq!(h.spends(), 0, "codex={codex}");
    }
    for codex in [false, true] {
        let h = harness(Setup { armed: true, ..by_provider(codex) });
        removing_reads(&h);
        let (redeemed, reason) = h.auto().await;
        assert!(!redeemed);
        assert_eq!(reason, "account is no longer listed");
        assert_eq!(h.spends(), 0, "codex={codex}");
    }
}

/// A claim or consume whose first call waits until it is released.
fn held_first(h: &Harness, codex: bool) -> (Gate, Gate) {
    let (started, release) = (Gate::new(), Gate::new());
    let wait = |n: usize, started: Gate, release: Gate| async move {
        if n == 1 {
            started.open();
            release.opened().await;
        }
    };
    let calls = h.calls.clone();
    let (s, r) = (started.clone(), release.clone());
    if codex {
        h.codex.consume_fn.replace(Rc::new(move |_, credit, key, _| {
            calls.borrow_mut().consumes.push((credit.map(str::to_string), key.to_string()));
            let waited = wait(calls.borrow().consumes.len(), s.clone(), r.clone());
            async move {
                waited.await;
                consumed("reset")
            }
            .boxed_local()
        }));
    } else {
        h.claude.claim_fn.replace(Rc::new(move |_, grant, request, _| {
            calls.borrow_mut().claims.push((grant.to_string(), request.to_string()));
            let waited = wait(calls.borrow().claims.len(), s.clone(), r.clone());
            async move {
                waited.await;
                claude_reset()
            }
            .boxed_local()
        }));
    }
    (started, release)
}

// js: reset-actions.test.js:445
#[tokio::test(flavor = "local")]
async fn no_automatic_attempt_starts_while_a_manual_claim_is_in_flight() {
    for codex in [false, true] {
        let h = harness(Setup { armed: true, ..by_provider(codex) });
        let (started, release) = held_first(&h, codex);
        let manual = h.actions.redeem(&h.account, if codex { "credit-1" } else { "weekly" }, false);
        started.opened().await;
        let reason = h.auto().await.1;
        assert!(reason.contains("manual reset is in progress"), "codex={codex}: {reason}");
        release.open();
        assert!(manual.await.redeemed);
        assert_eq!(h.spends(), 1);
    }
}

// js: reset-actions.test.js:460
#[tokio::test(flavor = "local")]
async fn a_manual_claim_on_the_redeemer_is_refused_while_an_auto_attempt_is_in_flight() {
    for codex in [false, true] {
        let h = harness(Setup { armed: true, ..by_provider(codex) });
        let (started, release) = held_first(&h, codex);
        let attempt = h.auto();
        started.opened().await;
        let (redeemed, reason) = if codex {
            let options = CreditOptions { manual: true, ..CreditOptions::default() };
            let r = h.codex.redeem_grant(&h.account, Some("credit-1"), options).await;
            (r.redeemed, r.reason)
        } else {
            let options = GrantOptions { manual: true, ..GrantOptions::default() };
            let r = h.claude.redeem_grant(&h.account, "weekly", options).await;
            (r.redeemed, r.reason)
        };
        assert!(!redeemed);
        assert_eq!(reason, "an automatic reset is in progress");
        release.open();
        assert!(attempt.await.0);
        assert_eq!(h.spends(), 1);
    }
}

// js: reset-actions.test.js:477
#[tokio::test(flavor = "local")]
async fn a_panel_reopened_while_its_first_read_is_pending_shares_it() {
    let h = harness(setup());
    let (first, second) = tokio::join!(h.read(), h.read());
    assert_eq!(h.calls.borrow().statuses, 1);
    assert_eq!(first, second);
}

// js: reset-actions.test.js:484
#[tokio::test(flavor = "local")]
async fn a_fallback_never_claims_on_a_reading_dated_after_now() {
    let h = harness(setup());
    h.read().await;
    later(&h, -60_000.0);
    h.statuses(|_| Err(too_many()));
    assert!(h.redeem("weekly").await.message.contains("no recent reading to fall back on"));
    assert_eq!(h.calls.borrow().claims.len(), 0);
}

// js: reset-actions.test.js:493
#[tokio::test(flavor = "local")]
async fn a_manual_codex_claim_replays_its_own_credits_key_only() {
    let h = harness(Setup { armed: true, credits: vec![credit(), credit_as("credit-2", |_| {})], ..codex_setup() });
    h.consume(|n| if n == 1 { Err(Error::new("lost verdict")) } else { consumed("reset") });
    h.auto().await;
    let first = h.calls.borrow().consumes[0].clone();
    let other = if first.0.as_deref() == Some("credit-1") { "credit-2" } else { "credit-1" };
    assert!(h.redeem(other).await.redeemed);
    assert_eq!(h.calls.borrow().consumes[1].0.as_deref(), Some(other));
    assert_ne!(h.key(1), first.1);
}

// js: reset-actions.test.js:503
#[tokio::test(flavor = "local")]
async fn one_manual_redeem_at_a_time_and_auto_cannot_race_its_fresh_read() {
    let h = harness(Setup { armed: true, ..setup() });
    let (started, release, refreshes) = (Gate::new(), Gate::new(), Rc::new(Cell::new(0)));
    let (s, r, n) = (started.clone(), release.clone(), refreshes.clone());
    refresh_with(&h, move |_| {
        n.set(n.get() + 1);
        let (s, r, first) = (s.clone(), r.clone(), n.get() == 1);
        async move {
            if first {
                s.open();
                r.opened().await;
            }
            Ok(())
        }
        .boxed_local()
    });
    let first = h.actions.redeem(&h.account, "weekly", false);
    started.opened().await;
    assert!(h.redeem("fable").await.message.contains("manual reset is in progress"));
    assert!(h.auto().await.1.contains("manual reset is in progress"));
    let codex = account_of(&json!({"accountId": "codex"}), true, 1);
    h.pool.accounts.borrow_mut().push(codex.clone());
    assert!(h.actions.redeem(&codex, "credit-1", false).await.message.contains("manual reset is in progress"));
    assert_eq!(refreshes.get(), 1, "nothing else refreshed a token while the first claim was out");
    {
        let calls = h.calls.borrow();
        assert_eq!(calls.statuses + calls.details + calls.claims.len() + calls.consumes.len(), 0);
    }
    release.open();
    assert!(first.await.redeemed);
    assert_eq!(h.calls.borrow().claims.len(), 1);
}

// js: reset-actions.test.js:528
#[tokio::test(flavor = "local")]
async fn a_codex_detail_read_maps_credits_expiry_plan_blocks_and_exhaustion() {
    let credits = vec![
        credit(),
        credit_as("spent", |c| c.status = Some("redeemed".into())),
        credit_as("plan", |c| c.supported_by_plan = false),
        credit_as("expired", |c| c.expires_at = Some(now_at())),
    ];
    let h = harness(Setup { credits, ..codex_setup() });
    let details = h.read().await;
    assert_eq!(details.provider, "codex");
    assert_eq!(details.at_limit, Some(true));
    assert_eq!(details.exhausted, ["weekly"]);
    assert_eq!(details.weekly_resets_at, h.account.borrow().quota.unified_7d_reset);
    assert_eq!(
        js::stringify(&details.grants[0].to_json()),
        js::stringify(
            &json!({"id": "credit-1", "kind": "codex", "label": "Full reset", "resetsLeft": 1, "resetsTotal": null,
            "clears": [], "endsAt": js::value::number(now_at() + 24.0 * HOUR), "next": false, "blocked": null,
            "warnings": []})
        )
    );
    for (at, part) in [(1, "redeemed"), (2, "plan"), (3, "expired")] {
        assert!(details.grants[at].blocked.as_deref().unwrap().contains(part));
    }
    for id in ["spent", "plan", "expired"] {
        assert!(!h.redeem(id).await.redeemed);
    }
    assert_eq!(h.calls.borrow().consumes.len(), 0);
    h.account.update(|a| a.quota.unified_7d = Some(0.5));
    assert_eq!(h.read().await.grants[0].warnings, ["weekly window is not exhausted"]);
}

// js: reset-actions.test.js:547
#[tokio::test(flavor = "local")]
async fn a_manual_codex_consume_sends_the_chosen_credit_and_refreshes_quota() {
    let (_guard, sent) = answering(json!({"code": "reset", "windows_reset": 2}));
    let h = harness(codex_setup());
    h.codex.consume_fn.replace(Rc::new(consume_reset_credit));
    h.account.update(|a| a.quota.unified_7d = Some(0.5));
    let result = h.redeem("credit-1").await;
    assert!(result.redeemed);
    assert_eq!(result.result, Some(Some("reset".into())));
    assert_eq!(sent.borrow()[0]["credit_id"], "credit-1");
    assert!(!sent.borrow()[0]["redeem_request_id"].as_str().unwrap().is_empty());
    assert_eq!(h.calls.borrow().details, 1);
    assert_eq!(h.calls.borrow().usage, 1);
    assert_eq!(h.codex.fleet_cooldown_until.get(), now_at() + 6.0 * HOUR);
}

// js: reset-actions.test.js:563
#[tokio::test(flavor = "local")]
async fn a_codex_unread_verdict_arms_the_hold_and_replays_the_key() {
    let h = harness(codex_setup());
    h.consume(|n| if n == 1 { Err(Error::new("network failed")) } else { consumed("already_redeemed") });
    let first = h.redeem("credit-1").await;
    assert!(first.uncertain && !first.redeemed);
    assert_eq!(h.codex.fleet_cooldown_until.get(), now_at() + HOUR / 2.0);
    assert_eq!(h.read().await.fleet_hold_until, Some(now_at() + HOUR / 2.0));
    assert!(h.redeem("credit-1").await.redeemed);
    assert_eq!(h.key(0), h.key(1));
    assert_eq!(h.codex.fleet_cooldown_until.get(), now_at() + 6.0 * HOUR);
}

// js: reset-actions.test.js:575
#[tokio::test(flavor = "local")]
async fn auto_and_manual_share_the_unread_request_key_in_both_directions() {
    for codex in [false, true] {
        for manual_first in [false, true] {
            let h = harness(Setup { armed: true, ..by_provider(codex) });
            h.claim(|n| if n == 1 { Err(Error::new("lost verdict")) } else { claimed("already_used") });
            h.consume(|n| if n == 1 { Err(Error::new("lost verdict")) } else { consumed("already_redeemed") });
            if manual_first {
                h.redeem_own().await;
            } else {
                h.auto().await;
            }
            later(&h, 31.0 * 60_000.0);
            let redeemed = if manual_first { h.auto().await.0 } else { h.redeem_own().await.redeemed };
            assert!(redeemed, "codex={codex} manual_first={manual_first}");
            assert_eq!(h.key(0), h.key(1));
        }
    }
}

// js: reset-actions.test.js:596
#[tokio::test(flavor = "local")]
async fn codex_auto_keeps_its_attempts_key_when_fresh_rows_name_another_credit() {
    let h = harness(Setup { armed: true, ..codex_setup() });
    h.details(|n| Ok(vec![credit_as(if n == 1 { "original-credit" } else { "new-credit" }, |_| {})]));
    h.consume(|n| if n == 1 { Err(Error::new("lost verdict")) } else { consumed("already_redeemed") });
    h.auto().await;
    later(&h, 7.0 * HOUR);
    assert!(h.auto().await.0);
    let consumes = h.calls.borrow().consumes.clone();
    assert_eq!(consumes[0].0.as_deref(), Some("original-credit"));
    assert_eq!(consumes[1].0.as_deref(), Some("new-credit"));
    assert_eq!(consumes[0].1, consumes[1].1);
}

// js: reset-actions.test.js:609
#[tokio::test(flavor = "local")]
async fn a_manual_outcome_that_spent_or_may_have_holds_the_next_automatic_attempt() {
    for codex in [false, true] {
        for uncertain in [false, true] {
            let h = harness(Setup { armed: true, ..by_provider(codex) });
            if uncertain {
                h.claim(|_| Err(Error::new("lost verdict")));
                h.consume(|_| Err(Error::new("lost verdict")));
            }
            h.redeem_own().await;
            assert!(!h.auto().await.0);
            assert_eq!(h.spends(), 1, "codex={codex} uncertain={uncertain}");
        }
    }
}

// js: reset-actions.test.js:623
#[tokio::test(flavor = "local")]
async fn expired_holds_are_hidden_and_a_grant_that_expired_during_a_slow_read_is_blocked() {
    let h = harness(setup());
    h.claude.hold_fleet(now_at() + HOUR);
    h.clock.set(now_at() + HOUR);
    assert_eq!(h.read().await.fleet_hold_until, None);
    let clock = h.clock.clone();
    h.statuses(move |_| {
        clock.set(clock.get() + 24.0 * HOUR);
        status_read(&block(json!({})))
    });
    assert!(h.redeem("weekly").await.message.contains("expired"));
    assert_eq!(h.calls.borrow().claims.len(), 0);
}

// js: reset-actions.test.js:636
#[tokio::test(flavor = "local")]
async fn claim_errors_are_uncertain_and_quota_errors_after_success_keep_the_success() {
    for codex in [false, true] {
        let h = harness(by_provider(codex));
        h.claim(|_| Err(Error::new("lost connection")));
        h.consume(|_| Err(Error::new("lost connection")));
        assert!(h.redeem_own().await.uncertain);
        h.claim(|_| claimed("reset"));
        h.consume(|_| consumed("reset"));
        h.pool.usage_fails.set(true);
        assert!(h.redeem_own().await.redeemed, "codex={codex}");
    }
}

// js: reset-actions.test.js:654
#[tokio::test(flavor = "local")]
async fn every_real_redeemer_read_fills_the_panel_cache() {
    for codex in [false, true] {
        let h = harness(Setup { armed: true, ..by_provider(codex) });
        h.statuses(|n| status_read(&grants_block(json!([raw_grant(json!({"resets_left": i32::from(n == 1)}))]))));
        assert_eq!(h.actions.cached(&h.account), None);
        h.auto().await;
        let cached = h.actions.cached(&h.account).expect("a reading");
        assert_eq!(cached.seen_at, Some(now_at()));
        assert!(!cached.stale);
        assert_eq!(cached.grants[0].resets_left, if codex { 1.0 } else { 0.0 });
    }
}

// js: reset-actions.test.js:667
#[tokio::test(flavor = "local")]
async fn cached_readings_follow_the_account_and_recalculate_blocks() {
    let h = harness(setup());
    h.read().await;
    assert_eq!(h.actions.cached(&account_of(&json!({}), false, 0)), None);
    h.account.update(|a| a.disabled = true);
    let blocked = |h: &Harness| h.actions.cached(&h.account).unwrap().grants[0].blocked.clone().unwrap();
    assert!(blocked(&h).contains("disabled"));
    h.account.update(|a| a.disabled = false);
    later(&h, 25.0 * HOUR);
    assert!(blocked(&h).contains("expired"));
}

// js: reset-actions.test.js:678
#[tokio::test(flavor = "local")]
async fn a_429_keeps_the_successful_time_and_starts_a_new_read_floor() {
    for codex in [false, true] {
        let h = harness(by_provider(codex));
        h.read().await;
        later(&h, 4.0 * 60_000.0);
        let retry_at = h.clock.get() + 90_000.0;
        let failure = move || failed("HTTP 429", Some(429), Some(retry_at));
        h.statuses(move |_| Err(failure()));
        h.details(move |_| Err(failure()));
        let refused = h.read().await;
        assert_eq!(refused.seen_at, Some(now_at()));
        assert!(refused.stale);
        assert!(!refused.grants.is_empty());
        let window = ReadWindow { read_at: Some(h.clock.get()), until: h.clock.get() + 120_000.0 };
        assert_eq!(h.actions.read_window(&h.account), window);
        assert_eq!(refused.retry_at, Some(retry_at));
        later(&h, 120_000.0);
        h.statuses(|_| status_read(&block(json!({}))));
        h.details(|_| Ok(vec![credit()]));
        let recovered = h.read().await;
        assert!(!recovered.stale);
        assert_eq!(recovered.error, None);
        assert_eq!(recovered.retry_at, None);
        assert_eq!(recovered.seen_at, Some(h.clock.get()));
    }
}

// js: reset-actions.test.js:704
#[tokio::test(flavor = "local")]
async fn manual_codex_validation_ignores_a_fresh_cache_when_the_credit_was_spent() {
    let h = harness(codex_setup());
    h.details(|n| {
        Ok(vec![credit_as("credit-1", |c| {
            if n != 1 {
                c.status = Some("redeemed".into());
            }
        })])
    });
    assert_eq!(h.read().await.grants[0].blocked, None);
    assert_eq!(h.actions.cached(&h.account).unwrap().seen_at, Some(now_at()));
    assert!(h.redeem("credit-1").await.message.contains("redeemed"));
    assert_eq!(h.calls.borrow().details, 2);
    assert_eq!(h.calls.borrow().consumes.len(), 0);
}

#[tokio::test(flavor = "local")]
async fn a_read_without_grants_never_brings_an_earlier_list_back() {
    let h = harness(setup());
    h.read().await;
    h.statuses(|_| Ok(StatusRead::default()));
    assert!(h.redeem("weekly").await.redeemed, "the failed read may still fall back on the recent one");
    let h = harness(codex_setup());
    h.read().await;
    h.details(|_| Ok(vec![]));
    assert!(h.redeem("credit-1").await.message.contains("no longer listed"));
    assert_eq!(h.spends(), 0);
}

#[tokio::test(flavor = "local")]
async fn a_redemption_the_caller_gave_up_on_is_still_recorded_and_lets_the_next_one_in() {
    for codex in [false, true] {
        let h = harness(by_provider(codex));
        let (started, release) = held_first(&h, codex);
        let manual = h.actions.redeem(&h.account, if codex { "credit-1" } else { "weekly" }, false);
        started.opened().await;
        drop(manual);
        assert!(h.redeem_own().await.message.contains("manual reset is in progress"));
        release.open();
        crate::support::eventually("the hold is armed", || h.actions.hold_until_for(&h.account).is_some()).await;
        let held = h.actions.redeem(&h.account, "weekly", true).await;
        assert!(held.message.contains("send \"force\": true"), "{}", held.message);
        assert_eq!(h.spends(), 1);
    }
}

// ── Reset readings ───────────────────────────────────────────

fn payload() -> Value {
    json!({
        "seven_day": {"utilization": 35, "resets_at": iso(crate::clock::now_ms() + 86_400_000.0)},
        "cedar_ember": {"eligible": true, "at_limit": false, "grants": [
            {"id": "probe-spend-handle", "label": "Probe gift", "resets_left": 2, "usable_now": true,
                "clears": ["seven_day"]},
        ]},
    })
}

/// Every request of this thread is answered with `body`; how many there were.
fn answered_with(body: Value) -> (crate::transport::fetch::FetchGuard, Rc<Cell<usize>>) {
    let calls: Rc<Cell<usize>> = Rc::default();
    let count = calls.clone();
    let guard = override_fetch(move |_, _| {
        count.set(count.get() + 1);
        std::future::ready(Ok(FetchResponse::json_body(200, &body)))
    });
    (guard, calls)
}

fn subscription(more: Value) -> Value {
    let base = json!({"name": "test", "type": "oauth", "accessToken": "fake", "orgUuid": "org",
        "expiresAt": crate::clock::now_ms() + HOUR});
    with(base, more)
}

// js: reset-readings.test.js:22
#[tokio::test(flavor = "local")]
async fn the_probes_one_read_brings_the_grants_which_no_file_ever_holds() {
    use crate::account_manager::{AccountManager, ManagerOptions};
    use crate::prober::{Prober, ProberOptions};
    use crate::reset_readings::reset_reading;
    let home = crate::support::TempHome::new();
    let entry = subscription(json!({}));
    let manager = AccountManager::new(std::slice::from_ref(&entry), json!(0.98), ManagerOptions::default());
    let account = manager.list()[0].clone();
    let (guard, requests) = answered_with(payload());
    let prober = Prober::new(manager.clone(), ProberOptions::default());
    prober.probe_all(false).await;
    assert_eq!((requests.get(), &prober.get_status()["accounts"][0]["status"]), (1, &json!("ok")));
    let reading = reset_reading(&account).unwrap();
    assert_eq!(reading.reset.unwrap()["grants"][0]["id"], "probe-spend-handle");
    assert!(reading.seen_at.is_some_and(|at| at > 0.0));
    drop(guard);
    let _none = override_fetch(|_, _| -> std::future::Ready<Result<FetchResponse>> {
        panic!("the panel's cache must not fetch")
    });
    let claude = ClaudeResetRedeemer::new(manager.clone(), ClaudeRedeemerOptions::default());
    let codex = ResetCreditRedeemer::new(manager.clone(), CodexRedeemerOptions::default());
    let actions = create_reset_actions(manager.clone(), claude, codex, None);
    assert_eq!(actions.cached(&account).unwrap().grants[0].id, "probe-spend-handle");

    // The way the server saves both files.
    crate::config::save_state(&json!({"quota": manager.export_quota_state()})).await.unwrap();
    crate::config::save_config(&mut json!({"accounts": [entry.clone()]})).await.unwrap();
    let state = std::fs::read_to_string(crate::config::get_state_path()).unwrap();
    let config = std::fs::read_to_string(crate::config::get_config_path()).unwrap();
    let saved = crate::js::parse(&state).unwrap();
    let quota = &saved["quota"][0]["quota"];
    assert_eq!((&quota["unified7d"], &quota["resetCredits"]["available"]), (&json!(0.35), &json!(2)));
    for handle in ["probe-spend-handle", "Probe gift", "cedar_ember", "grants", "\"credits\"", "\"retryAt\""] {
        assert!(!state.contains(handle) && !config.contains(handle), "{handle}");
    }
    let restarted = AccountManager::new(&[entry], json!(0.98), ManagerOptions::default());
    restarted.restore_quota_state(&saved["quota"]);
    assert_eq!(reset_reading(&restarted.list()[0]), None);
    drop(home);
}

// js: reset-readings.test.js:77
#[tokio::test(flavor = "local")]
async fn a_read_without_spend_leaves_what_is_known_of_it() {
    use crate::account_manager::{AccountManager, FallbackTier, ManagerOptions};
    use crate::oauth::normalize_usage_payload;
    for partial in [
        json!({}),
        json!({"extra_usage": {"is_enabled": false}}),
        json!({"spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2}}}),
    ] {
        let entry = subscription(json!({"allowExtraUsage": true, "maxSpend": 100}));
        let manager = AccountManager::new(&[entry], json!(0.98), ManagerOptions::default());
        let account = manager.list()[0].clone();
        let money = |amount: u32| json!({"amount_minor": amount, "currency": "GBP", "exponent": 2});
        let full = json!({"seven_day": {"utilization": 100},
            "extra_usage": {"is_enabled": true, "user_disabled": false, "disabled_reason": null},
            "spend": {"used": money(2300), "limit": money(5000)}});
        manager.apply_usage_data(0, &normalize_usage_payload(&full, crate::clock::now_ms()));
        let before = account.borrow().quota.spend.clone();
        assert!(before.is_some());
        let paid = || manager.fallback_tier(&account, None, None) == Some(FallbackTier::Paid);
        assert!(paid());

        let answer = with(with(payload(), json!({"seven_day": {"utilization": 100}})), partial);
        let (_guard, _) = answered_with(answer);
        let claude = ClaudeResetRedeemer::new(
            manager.clone(),
            ClaudeRedeemerOptions {
                claim_fn: Some(Rc::new(|_, _, _, _| {
                    let verdict = ClaimVerdict {
                        result: Some("reset".into()),
                        resets_left: Some(0),
                        cleared: vec!["five_hour".into()],
                        ..ClaimVerdict::default()
                    };
                    std::future::ready(Ok(verdict)).boxed_local()
                })),
                ..ClaudeRedeemerOptions::default()
            },
        );
        let codex = ResetCreditRedeemer::new(manager.clone(), CodexRedeemerOptions::default());
        let actions = create_reset_actions(manager.clone(), claude, codex, None);
        assert!(actions.redeem(&account, "probe-spend-handle", false).await.redeemed);
        assert_eq!(account.borrow().quota.spend, before);
        let (allowed, cap, weekly) = account.with(|a| (a.allow_extra_usage, a.max_spend, a.quota.unified_7d));
        assert_eq!((allowed, cap, weekly), (true, Some(100.0), Some(1.0)));
        assert!(paid());
    }
}

// js: reset-readings.test.js:66
#[tokio::test(flavor = "local")]
async fn status_reads_skip_spend_while_the_quota_probe_asks_for_the_full_payload() {
    let urls: Rc<RefCell<Vec<String>>> = Rc::default();
    let seen = urls.clone();
    let _guard = override_fetch(move |url, _| {
        seen.borrow_mut().push(url);
        std::future::ready(Ok(FetchResponse::json_body(200, &payload())))
    });
    let account = account_of(&json!({"accessToken": "fake"}), false, 0);
    fetch_claude_reset_status(&account, None).await.unwrap();
    fetch_usage("fake", None, None).await.unwrap();
    assert_eq!(
        *urls.borrow(),
        [
            "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1",
            "https://api.anthropic.com/api/oauth/usage?cedar_ember=1",
        ]
    );
}

// js: reset-readings.test.js:109
#[tokio::test(flavor = "local")]
async fn both_reset_endpoints_carry_retry_after_into_failed_readings() {
    let account = account_of(&json!({"accessToken": "fake", "accountId": "acct"}), false, 0);
    let dated = date::utc_string(crate::clock::now_ms() + 180_000.0);
    for codex in [false, true] {
        for retry in ["90", dated.as_str()] {
            let header = retry.to_string();
            let _guard = override_fetch(move |_, _| {
                let headers = [("retry-after", header.as_str())];
                std::future::ready(Ok(FetchResponse::new(429, headers, "")))
            });
            let before = crate::clock::now_ms();
            let failure = if codex {
                fetch_reset_credit_details(&account, None).await.unwrap_err()
            } else {
                fetch_claude_reset_status(&account, None).await.unwrap_err()
            };
            assert_eq!(failure.error, "HTTP 429");
            assert_eq!(failure.status, Some(429));
            let retry_at = failure.retry_at.expect("a retry time");
            if retry == "90" {
                assert!(retry_at >= before + 90_000.0 && retry_at <= crate::clock::now_ms() + 90_000.0);
            } else {
                assert_eq!(retry_at, date::parse(retry));
            }
        }
    }
}
