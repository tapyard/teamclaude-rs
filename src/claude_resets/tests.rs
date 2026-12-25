//! Banked Claude resets. Nothing here reaches the network: a claim spends a real reset on a real account, so every
//! test injects its own answers or stubs `fetch`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

pub(crate) mod parked;

use super::*;
use crate::account_manager::{AccountStatus, ManagerOptions, ResetCredits};
use crate::config::{create_default_config, live};
use crate::support::{Gate, within};
use crate::transport::fetch::{FetchResponse, override_fetch};

pub(crate) const H: f64 = 3_600_000.0;
pub(crate) const DAY: f64 = 24.0 * H;

pub(crate) type EnsureFn = Rc<dyn Fn(i64) -> LocalBoxFuture<'static, Result<()>>>;

/// A real manager that renews no token: the sample's tests replace `ensureTokenFresh` with a no-op.
pub(crate) struct TestPool {
    pub am: Rc<AccountManager>,
    pub ensure: RefCell<EnsureFn>,
}

impl TestPool {
    pub(crate) fn new(am: Rc<AccountManager>) -> Rc<Self> {
        let ensure: EnsureFn = Rc::new(|_| std::future::ready(Ok(())).boxed_local());
        Rc::new(Self { am, ensure: RefCell::new(ensure) })
    }

    /// Answer every refresh with what `f` says.
    pub(crate) fn on_refresh<F>(&self, f: impl Fn(i64) -> F + 'static)
    where
        F: Future<Output = Result<()>> + 'static,
    {
        self.ensure.replace(Rc::new(move |index| f(index).boxed_local()));
    }
}

impl RedeemPool for TestPool {
    fn accounts(&self) -> Vec<AccountRef> {
        self.am.list()
    }

    fn ensure_token_fresh(self: Rc<Self>, index: i64) -> LocalBoxFuture<'static, Result<()>> {
        let ensure = self.ensure.borrow().clone();
        ensure(index)
    }

    fn unavailable_reason(&self, account: &AccountRef, model: Option<&str>) -> Option<&'static str> {
        RedeemPool::unavailable_reason(&*self.am, account, model)
    }

    fn weekly_bucket_for(&self, model: Option<&str>) -> String {
        self.am.weekly_bucket_for(model)
    }

    fn threshold_for(&self, bucket: &str, account: &AccountRef) -> f64 {
        RedeemPool::threshold_for(&*self.am, bucket, account)
    }

    fn weekly_parked_buckets(&self, account: &AccountRef, model: Option<&str>) -> Result<Option<Vec<String>>> {
        RedeemPool::weekly_parked_buckets(&*self.am, account, model)
    }

    fn apply_usage_data(&self, index: i64, usage: &Usage) -> Result<()> {
        RedeemPool::apply_usage_data(&*self.am, index, usage)
    }

    fn apply_codex_usage_data(&self, index: i64, usage: &CodexUsage) -> Result<()> {
        RedeemPool::apply_codex_usage_data(&*self.am, index, usage)
    }

    fn clear_rate_limited(&self, index: i64) {
        self.am.clear_rate_limited(index);
    }

    fn clear_upstream_rejected(&self, index: i64) {
        self.am.clear_upstream_rejected(index);
    }
}

pub(crate) fn manager(accounts: &[Value], threshold: Value) -> Rc<AccountManager> {
    AccountManager::new(accounts, threshold, ManagerOptions::default())
}

pub(crate) fn oauth(name: &str) -> Value {
    json!({
        "name": name, "type": "oauth", "accessToken": format!("t-{name}"), "refreshToken": "r",
        "expiresAt": now_ms() + H, "orgUuid": format!("org-{name}"),
    })
}

pub(crate) fn with(mut entry: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().into_iter().flatten() {
        entry[key] = value.clone();
    }
    entry
}

fn iso(ms: f64) -> String {
    date::iso_string(ms)
}

const LAUNCH: &str = "opus55-launch-promax-20260921";

fn first_grant() -> Value {
    json!({
        "id": LAUNCH, "label": "x", "resets_total": 1, "resets_left": 1,
        "clears": ["five_hour", "seven_day", "seven_day_overage_included"], "usable_now": true, "paused": false,
        "use_requires_limit": false, "ends_at": iso(now_ms() + 12.0 * DAY),
    })
}

/// The `cedar_ember` block of an account at its Fable limit holding one reset.
fn block_of(extra: Value, grant: Value) -> Value {
    let base = json!({
        "eligible": true, "ineligible_reason": null, "at_limit": true, "exhausted": ["seven_day_overage_included"],
        "next_grant_id": LAUNCH, "cooldown_until": null, "grants": [with(first_grant(), grant)],
    });
    with(base, extra)
}

fn block() -> Value {
    block_of(json!({}), json!({}))
}

fn block_with(extra: Value) -> Value {
    block_of(extra, json!({}))
}

pub(crate) fn grant_block(grants: &[Value], extra: Value) -> Value {
    let grants: Vec<Value> = grants.iter().map(|g| with(first_grant(), g.clone())).collect();
    block_with(with(json!({"next_grant_id": "weekly", "grants": grants}), extra))
}

pub(crate) fn weekly_grant() -> Value {
    json!({"id": "weekly", "type": "weekly", "clears": ["five_hour", "seven_day", "seven_day_overage_included"]})
}

pub(crate) fn fable_grant() -> Value {
    json!({"id": "fable", "type": "full", "clears": ["seven_day_overage_included"]})
}

fn parsed(block: &Value) -> ResetStatus {
    parse_reset_status(block).expect("a status")
}

fn auto(block: &Value, now: f64) -> Option<String> {
    choose_auto_grant(parse_reset_status(block).as_ref(), now).map(|g| g.id)
}

fn fable_spent(account: &AccountRef, reset_in: f64) {
    account.update(|a| {
        a.quota.unified_5h = Some(0.1);
        a.quota.unified_7d = Some(0.5);
        a.quota.unified_7d_fable = Some(1.0);
        a.quota.unified_7d_fable_reset = Some(now_ms() + reset_in);
    });
}

/// Held after the 429 that brought word of its wall, as the proxy holds it, so it is out for a request that names no
/// model too.
fn held(account: &AccountRef) {
    account.update(|a| {
        a.status = AccountStatus::Throttled;
        a.rate_limited_until = Some(now_ms() + H);
    });
}

#[derive(Default)]
pub(crate) struct Calls {
    status: usize,
    pub claim: Vec<String>,
    pub grants: Vec<String>,
    keys: Vec<String>,
    logs: Vec<String>,
}

pub(crate) struct Harness {
    pub am: Rc<AccountManager>,
    pool: Rc<TestPool>,
    pub redeemer: Rc<ClaudeResetRedeemer>,
    pub calls: Rc<RefCell<Calls>>,
}

fn verdict(result: &str, resets_left: i64, cleared: &[&str]) -> ClaimVerdict {
    ClaimVerdict {
        result: Some(result.into()),
        resets_left: Some(resets_left),
        cleared: cleared.iter().map(|c| c.to_string()).collect(),
        ..ClaimVerdict::default()
    }
}

fn reset_verdict() -> ClaimVerdict {
    verdict("reset", 0, &["five_hour", "seven_day", "seven_day_overage_included"])
}

pub(crate) fn reading(utilization: f64) -> Option<crate::account_manager::WindowReading> {
    Some(crate::account_manager::WindowReading { utilization: Some(utilization), reset_at: None })
}

impl Harness {
    fn new(accounts: &[Value], config: Value) -> Self {
        Self::at(accounts, json!(0.98), config)
    }

    /// `new` at this switch threshold.
    fn at(accounts: &[Value], threshold: Value, config: Value) -> Self {
        let am = manager(accounts, threshold);
        for (i, account) in am.list().iter().enumerate() {
            fable_spent(account, (i + 1) as f64 * DAY);
            held(account);
        }
        let pool = TestPool::new(am.clone());
        let calls = Rc::new(RefCell::new(Calls::default()));
        let logged = calls.clone();
        let redeemer = ClaudeResetRedeemer::new(
            pool.clone(),
            ClaudeRedeemerOptions {
                config: Some(live(config)),
                log: Some(Rc::new(move |line| logged.borrow_mut().logs.push(line.to_string()))),
                ..ClaudeRedeemerOptions::default()
            },
        );
        let h = Self { am, pool, redeemer, calls };
        h.status(|_| block());
        h.claim(|_| Ok(reset_verdict()));
        h
    }

    fn armed(accounts: &[Value]) -> Self {
        Self::new(accounts, json!({"autoRedeemResets": true}))
    }

    /// The status read answers `block` and the account's own readings, zeroes once it was claimed on.
    fn status(&self, block: impl Fn(&AccountRef) -> Value + 'static) {
        let calls = self.calls.clone();
        self.redeemer.status_fn.replace(Rc::new(move |account, _| {
            calls.borrow_mut().status += 1;
            let claimed = calls.borrow().claim.contains(&account.name());
            let usage = account.with(|a| {
                let q = &a.quota;
                let of = |used: Option<f64>| reading(if claimed { 0.0 } else { used.unwrap_or(0.0) });
                Usage {
                    five_hour: of(q.unified_5h),
                    seven_day: of(q.unified_7d),
                    seven_day_fable: of(q.unified_7d_fable),
                    ..Usage::default()
                }
            });
            let read = StatusRead { reset: parse_reset_status(&block(account)), usage: Some(usage) };
            std::future::ready(Ok(read)).boxed_local()
        }));
    }

    /// Record each claim and answer what `answer` says of the nth.
    fn claim(&self, answer: impl Fn(usize) -> Result<ClaimVerdict> + 'static) {
        let calls = self.calls.clone();
        self.redeemer.claim_fn.replace(Rc::new(move |account, grant, request, _| {
            let n = {
                let mut calls = calls.borrow_mut();
                calls.claim.push(account.name());
                calls.grants.push(grant.to_string());
                calls.keys.push(request.to_string());
                calls.claim.len()
            };
            std::future::ready(answer(n)).boxed_local()
        }));
    }

    async fn pool_dry(&self) -> ClaudeRedeemResult {
        self.for_model(None).await
    }

    fn for_model(&self, model: Option<&str>) -> LocalBoxFuture<'static, ClaudeRedeemResult> {
        self.redeemer.maybe_redeem_for_pool(&self.am.list(), model)
    }

    pub(crate) fn claimed(&self) -> Vec<String> {
        self.calls.borrow().claim.clone()
    }

    pub(crate) fn grants(&self) -> Vec<String> {
        self.calls.borrow().grants.clone()
    }

    fn reads(&self) -> usize {
        self.calls.borrow().status
    }

    fn log(&self, at: usize) -> String {
        self.calls.borrow().logs[at].clone()
    }
}

// js: claude-resets.test.js:63
#[test]
fn the_reset_block_parses_and_validates_the_next_grant_id() {
    let status = parsed(&block());
    assert!(status.eligible && status.at_limit);
    assert_eq!(status.exhausted, ["seven_day_overage_included"]);
    assert_eq!(status.next_grant_id.as_deref(), Some(LAUNCH));
    assert_eq!(parsed(&block_with(json!({"next_grant_id": null}))).next_grant_id, None);
    let unlisted = parsed(&block_with(json!({"next_grant_id": "someone-else"})));
    assert_eq!(unlisted.next_grant_id, None, "a next id naming no listed grant is not trusted");
    assert_eq!(parse_reset_status(&Value::Null), None);
    assert_eq!(parse_reset_status(&json!({"eligible": "yes"})), None);
}

// js: claude-resets.test.js:74
#[test]
fn auto_choice_ranks_fable_before_session_before_weekly_without_changing_the_status() {
    let status = parsed(&grant_block(
        &[
            weekly_grant(),
            json!({"id": "session", "type": "session", "clears": ["five_hour"]}),
            with(fable_grant(), json!({"clears": ["five_hour", "seven_day_overage_included"]})),
        ],
        json!({"exhausted": ["five_hour"]}),
    ));
    let before = status.clone();
    assert_eq!(choose_auto_grant(Some(&status), now_ms()).map(|g| g.id).as_deref(), Some("fable"));
    assert_eq!(status, before);
    let mut without = status;
    without.grants.retain(|g| g.id != "fable");
    assert_eq!(choose_auto_grant(Some(&without), now_ms()).map(|g| g.id).as_deref(), Some("session"));
}

// js: claude-resets.test.js:86
#[test]
fn auto_choice_requires_one_grant_to_cover_every_exhausted_limit() {
    let now = now_ms();
    assert_eq!(auto(&grant_block(&[fable_grant()], json!({"exhausted": ["seven_day"]})), now), None);
    let both = json!({"exhausted": ["seven_day", "seven_day_overage_included"]});
    assert_eq!(auto(&grant_block(&[fable_grant(), weekly_grant()], both), now).as_deref(), Some("weekly"));
    let separate = grant_block(
        &[fable_grant(), json!({"id": "sonnet", "clears": ["seven_day_sonnet"]})],
        json!({"exhausted": ["seven_day_overage_included", "seven_day_sonnet"]}),
    );
    assert_eq!(auto(&separate, now), None, "two partial grants cannot cover the wall together");
}

// js: claude-resets.test.js:93
#[test]
fn auto_choice_spends_the_sooner_expiring_grant_before_the_next_one_with_no_expiry_last() {
    let now = now_ms();
    let soon = with(fable_grant(), json!({"id": "soon", "ends_at": iso(now + H)}));
    let later = with(fable_grant(), json!({"id": "later", "ends_at": iso(now + DAY)}));
    let no_expiry = with(fable_grant(), json!({"id": "no-expiry", "ends_at": null}));
    for next in ["later", "no-expiry"] {
        let block = grant_block(&[no_expiry.clone(), later.clone(), soon.clone()], json!({"next_grant_id": next}));
        assert_eq!(auto(&block, now).as_deref(), Some("soon"));
    }
    let block = grant_block(&[no_expiry, later], json!({"next_grant_id": "no-expiry"}));
    assert_eq!(auto(&block, now).as_deref(), Some("later"));
    for ends_at in [Value::Null, json!(iso(now + H))] {
        let tied = grant_block(
            &[
                with(fable_grant(), json!({"id": "first", "ends_at": ends_at})),
                with(fable_grant(), json!({"id": "next", "ends_at": ends_at})),
            ],
            json!({"next_grant_id": "next"}),
        );
        assert_eq!(auto(&tied, now).as_deref(), Some("next"));
    }
}

// js: claude-resets.test.js:108
#[test]
fn auto_choice_needs_no_next_grant_id_but_an_eligible_status_and_a_usable_grant() {
    let now = now_ms();
    assert_eq!(choose_auto_grant(None, now), None);
    assert_eq!(auto(&block_with(json!({"eligible": false})), now), None);
    assert_eq!(auto(&block_with(json!({"grants": []})), now), None);
    let unnamed = grant_block(&[fable_grant()], json!({"next_grant_id": null}));
    assert_eq!(auto(&unnamed, now).as_deref(), Some("fable"));
    for grant in
        [json!({"resets_left": 0}), json!({"usable_now": false}), json!({"paused": true}), json!({"ends_at": iso(now)})]
    {
        assert_eq!(auto(&block_of(json!({}), grant.clone()), now), None, "{grant}");
    }
}

fn account_of(entry: Value) -> AccountRef {
    AccountRef::new(crate::account_manager::make_account(&entry, 0, None))
}

// js: claude-resets.test.js:119
#[tokio::test(flavor = "local")]
async fn the_claim_posts_the_org_scoped_body_and_reads_the_verdict_from_the_body() {
    let seen = Rc::new(RefCell::new(None));
    let recorded = seen.clone();
    let guard = override_fetch(move |url, options| {
        recorded.replace(Some((url, options)));
        let body = json!({"result": "reset", "resets_left": 0, "cleared": ["five_hour"],
            "cooldown_until": "2026-10-10T09:08:22+00:00"});
        std::future::ready(Ok(FetchResponse::json_body(200, &body)))
    });
    let account = account_of(json!({"accessToken": "tok", "orgUuid": "org-1"}));
    let answer = claim_claude_reset(&account, "g_1", "req-1", None).await.unwrap();
    {
        let seen = seen.borrow();
        let (url, options) = seen.as_ref().unwrap();
        assert_eq!(url, "https://api.anthropic.com/api/organizations/org-1/reset_rate_limits");
        assert_eq!(options.method, "POST");
        let body: Value = js::parse_bytes(options.body.as_ref().unwrap()).unwrap();
        assert_eq!(body, json!({"program": "cedar_ember", "grant_id": "g_1", "request_id": "req-1"}));
        assert_eq!(options.headers.get("authorization"), Some("Bearer tok"));
    }
    assert_eq!(answer.result.as_deref(), Some("reset"));
    assert_eq!(answer.cleared, ["five_hour"]);
    drop(guard);
    let _guard = override_fetch(|_, _| std::future::ready(Ok(FetchResponse::new(502, Headers::new(), ""))));
    let bad = claim_claude_reset(&account, "g_1", "r", None).await.unwrap_err();
    assert_eq!((bad.message.as_str(), bad.status), ("HTTP 502", Some(502)));
    let nameless = account_of(json!({"accessToken": "tok"}));
    assert!(claim_claude_reset(&nameless, "g", "r", None).await.unwrap_err().message.contains("identity"));
    let other = account_of(json!({"accessToken": "tok", "orgUuid": "o"}));
    assert!(claim_claude_reset(&other, "BAD ID", "r", None).await.unwrap_err().message.contains("malformed"));
}

// js: claude-resets.test.js:137
#[tokio::test(flavor = "local")]
async fn off_by_default_a_config_that_never_mentions_the_switch_spends_nothing() {
    assert_eq!(create_default_config()["autoRedeemResets"], json!(false));
    let h = Harness::new(&[oauth("a")], create_default_config());
    let result = h.pool_dry().await;
    assert!(!result.redeemed && result.reason.contains("switched off"));
    assert_eq!(h.reads() + h.claimed().len(), 0);
}

// js: claude-resets.test.js:145
#[tokio::test(flavor = "local")]
async fn the_switch_is_read_live_off_the_shared_config() {
    let config = live(json!({"autoRedeemResets": true}));
    let h = Harness::armed(&[oauth("a"), oauth("b")]);
    let redeemer = ClaudeResetRedeemer::new(
        h.pool.clone(),
        ClaudeRedeemerOptions { config: Some(config.clone()), ..ClaudeRedeemerOptions::default() },
    );
    redeemer.status_fn.replace(h.redeemer.status_fn.borrow().clone());
    redeemer.claim_fn.replace(h.redeemer.claim_fn.borrow().clone());
    config.borrow_mut()["autoRedeemResets"] = json!(false);
    assert!(!redeemer.maybe_redeem_for_pool(&h.am.list(), None).await.redeemed);
    assert_eq!(h.claimed().len(), 0);
}

// js: claude-resets.test.js:153
#[tokio::test(flavor = "local")]
async fn armed_one_reset_is_spent_on_the_account_that_would_wait_longest_and_it_is_re_read() {
    let h = Harness::armed(&[oauth("soon"), oauth("late"), oauth("mid")]);
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.claimed(), ["mid"]);
    let accounts = h.am.list();
    assert_eq!(accounts[2].borrow().quota.unified_7d_fable, Some(0.0), "the quota was re-applied from the fresh read");
    assert!(accounts[0].with(|a| blocked_until(a, now_ms(), |_| 1.0)) > 0.0);
}

// js: claude-resets.test.js:166
#[tokio::test(flavor = "local")]
async fn a_long_lived_account_is_never_asked_for_a_reset() {
    let alone = Harness::armed(&[with(oauth("year"), json!({"longLived": true}))]);
    let none = alone.pool_dry().await;
    assert!(!none.redeemed);
    assert_eq!(none.reason, "no Claude account holds a usable reset");
    assert_eq!(alone.reads() + alone.claimed().len(), 0);
    assert_eq!(alone.redeemer.fleet_hold_until(), 0.0);

    // The second account has the longer wait, so it would be the one chosen if it were a candidate.
    let h = Harness::armed(&[oauth("b"), with(oauth("year"), json!({"longLived": true}))]);
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.claimed(), ["b"]);
}

// js: claude-resets.test.js:181
#[tokio::test(flavor = "local")]
async fn a_fable_only_wall_spends_a_held_fable_grant_even_when_next_is_weekly() {
    let h = Harness::armed(&[oauth("a")]);
    h.status(|_| grant_block(&[weekly_grant(), fable_grant()], json!({})));
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.grants(), ["fable"]);
    assert!(h.log(0).contains("Redeeming a banked Claude Fable reset on \"a\""), "{}", h.log(0));
}

// js: claude-resets.test.js:188
#[tokio::test(flavor = "local")]
async fn a_weekly_wall_with_only_a_fable_grant_declines() {
    let h = Harness::armed(&[oauth("a")]);
    h.status(|_| grant_block(&[fable_grant()], json!({"next_grant_id": "fable", "exhausted": ["seven_day"]})));
    let result = h.pool_dry().await;
    assert!(!result.redeemed);
    assert_eq!(result.reason, "its reset does not clear seven_day");
    assert_eq!(h.claimed().len(), 0);
}

// js: claude-resets.test.js:196
#[tokio::test(flavor = "local")]
async fn a_weekly_wall_spends_the_weekly_grant_not_a_cheaper_fable_grant() {
    let h = Harness::armed(&[oauth("a")]);
    h.status(|_| {
        grant_block(&[fable_grant(), weekly_grant()], json!({"next_grant_id": "fable", "exhausted": ["seven_day"]}))
    });
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.grants(), ["weekly"]);
    assert!(h.log(0).contains("Redeeming a banked Claude weekly reset"), "{}", h.log(0));
}

// js: claude-resets.test.js:203
#[tokio::test(flavor = "local")]
async fn two_fable_grants_spend_the_sooner_expiring_one() {
    let h = Harness::armed(&[oauth("a")]);
    h.status(|_| {
        grant_block(
            &[
                with(fable_grant(), json!({"id": "later", "ends_at": iso(now_ms() + DAY)})),
                with(fable_grant(), json!({"id": "soon", "ends_at": iso(now_ms() + H)})),
            ],
            json!({"next_grant_id": "later"}),
        )
    });
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.grants(), ["soon"]);
}

// js: claude-resets.test.js:212
#[tokio::test(flavor = "local")]
async fn a_blocked_cheaper_grant_is_skipped_for_a_covering_weekly_grant() {
    let blocked = [
        json!({"paused": true}),
        json!({"usable_now": false}),
        json!({"resets_left": 0}),
        json!({"ends_at": iso(now_ms() - H)}),
    ];
    for blocked in blocked {
        let h = Harness::armed(&[oauth("a")]);
        let cheaper = with(fable_grant(), blocked.clone());
        h.status(move |_| grant_block(&[cheaper.clone(), weekly_grant()], json!({"next_grant_id": "fable"})));
        assert!(h.pool_dry().await.redeemed, "{blocked}");
        assert_eq!(h.grants(), ["weekly"]);
    }
}

// js: claude-resets.test.js:220
#[tokio::test(flavor = "local")]
async fn one_dry_pool_costs_one_reset() {
    let h = Harness::armed(&[oauth("a"), oauth("b")]);
    assert!(h.pool_dry().await.redeemed);
    let again = h.pool_dry().await;
    assert!(!again.redeemed && again.reason.contains("holding off"));
    assert_eq!(h.claimed().len(), 1);
}

// js: claude-resets.test.js:228
#[tokio::test(flavor = "local")]
async fn concurrent_refusals_share_one_attempt() {
    let h = Harness::armed(&[oauth("a"), oauth("b")]);
    let (x, y) = tokio::join!(h.for_model(None), h.for_model(None));
    assert!(x.redeemed && y.redeemed);
    assert_eq!(h.claimed().len(), 1);
}

// js: claude-resets.test.js:235
#[tokio::test(flavor = "local")]
async fn nothing_is_spent_where_the_reset_would_not_return_the_account_to_service() {
    let h = Harness::armed(&[oauth("a")]);
    h.status(|_| block_with(json!({"exhausted": ["seven_day_overage_included", "seven_day_sonnet"]})));
    let result = h.pool_dry().await;
    assert!(!result.redeemed && result.reason.contains("does not clear seven_day_sonnet"));
    assert_eq!(h.claimed().len(), 0);
}

// js: claude-resets.test.js:242
#[tokio::test(flavor = "local")]
async fn an_account_not_at_a_limit_holding_nothing_or_ineligible_is_passed_over() {
    let blocks = [
        block_with(json!({"at_limit": false, "exhausted": []})),
        block_of(json!({}), json!({"resets_left": 0})),
        block_with(json!({"eligible": false, "ineligible_reason": "tier"})),
    ];
    for block in blocks {
        let h = Harness::armed(&[oauth("a")]);
        let answered = block.clone();
        h.status(move |_| answered.clone());
        assert!(!h.pool_dry().await.redeemed, "{block}");
        assert_eq!(h.claimed().len(), 0);
    }
}

// js: claude-resets.test.js:250
#[tokio::test(flavor = "local")]
async fn an_exempt_disabled_orgless_or_empty_handed_account_is_never_asked() {
    let h = Harness::armed(&[
        with(oauth("ex"), json!({"autoRedeemReset": false})),
        with(oauth("off"), json!({"disabled": true})),
        with(oauth("noorg"), json!({"orgUuid": null})),
        oauth("zero"),
    ]);
    h.am.list()[3].update(|a| {
        a.quota.reset_credits =
            Some(ResetCredits { available: 0.0, applicable: Some(0.0), seen_at: now_ms(), ..ResetCredits::default() });
    });
    assert!(!h.pool_dry().await.redeemed);
    assert_eq!(h.reads() + h.claimed().len(), 0);
}

// js: claude-resets.test.js:257
#[tokio::test(flavor = "local")]
async fn upstream_declining_spends_nothing_and_moves_on() {
    let h = Harness::armed(&[oauth("a"), oauth("b")]);
    h.claim(|n| {
        Ok(if n == 1 { verdict("not_limited", 1, &[]) } else { verdict("reset", 0, &["seven_day_overage_included"]) })
    });
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.claimed().len(), 2);
}

fn hang_up() -> Error {
    Error::new("socket hang up")
}

/// A redeemer's clock the test moves.
fn clock_of(redeemer: &ClaudeResetRedeemer) -> Rc<Cell<f64>> {
    let at = Rc::new(Cell::new(now_ms()));
    let read = at.clone();
    redeemer.now.replace(Rc::new(move || read.get()));
    at
}

// js: claude-resets.test.js:264
#[tokio::test(flavor = "local")]
async fn no_verdict_holds_the_fleet_and_the_next_attempt_replays_the_same_request_id() {
    let h = Harness::armed(&[oauth("a")]);
    let fail = Rc::new(Cell::new(true));
    let failing = fail.clone();
    h.claim(move |_| {
        if failing.get() { Err(hang_up()) } else { Ok(verdict("already_used", 0, &["seven_day_overage_included"])) }
    });
    let at = clock_of(&h.redeemer);
    let first = h.pool_dry().await;
    assert!(!first.redeemed && first.reason.contains("may still have gone through"));
    assert!(h.pool_dry().await.reason.contains("holding off"));
    fail.set(false);
    at.set(at.get() + 31.0 * 60_000.0);
    let later = h.pool_dry().await;
    assert!(later.redeemed, "already_used for our own key means it went through");
    let keys = h.calls.borrow().keys.clone();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
}

// js: claude-resets.test.js:280
#[tokio::test(flavor = "local")]
async fn no_verdict_on_one_account_spends_no_sibling_in_the_same_refusal() {
    let h = Harness::armed(&[oauth("a"), oauth("b")]);
    h.claim(|_| Err(hang_up()));
    h.pool_dry().await;
    assert_eq!(h.claimed().len(), 1);
}

/// A claim that removes the account it was made on before it answers.
fn claim_removing(h: &Harness, answer: impl Fn() -> Result<ClaimVerdict> + 'static) {
    let (am, calls) = (h.am.clone(), h.calls.clone());
    h.claim(move |_| {
        let last = calls.borrow().claim.last().cloned().unwrap_or_default();
        let index = am.list().iter().position(|a| a.name() == last).expect("the claimed account");
        am.remove_account(index as i64);
        answer()
    });
}

fn verdicts() -> [fn() -> Result<ClaimVerdict>; 2] {
    [|| Ok(verdict("reset", 0, &["seven_day_overage_included"])), || Err(hang_up())]
}

// js: claude-resets.test.js:288
#[tokio::test(flavor = "local")]
async fn a_claim_on_an_account_removed_in_flight_still_holds_the_rest_off() {
    for answer in verdicts() {
        let h = Harness::armed(&[oauth("a"), oauth("b")]);
        claim_removing(&h, answer);
        h.pool_dry().await;
        let names: Vec<String> = h.am.list().iter().map(AccountRef::name).collect();
        assert_eq!(names, ["a"], "b, which waits longest, was claimed on and removed");
        let next = h.pool_dry().await;
        assert!(!next.redeemed && next.reason.contains("holding off"));
        assert_eq!(h.claimed(), ["b"]);
    }
}

// js: claude-resets.test.js:304
#[tokio::test(flavor = "local")]
async fn a_claim_on_the_only_account_still_holds_off_one_added_after_it() {
    for answer in verdicts() {
        let h = Harness::armed(&[oauth("b")]);
        claim_removing(&h, answer);
        h.pool_dry().await;
        assert_eq!(h.am.list().len(), 0);
        h.am.add_account(&oauth("c"));
        fable_spent(&h.am.list()[0], DAY);
        held(&h.am.list()[0]);
        let next = h.pool_dry().await;
        assert!(!next.redeemed && next.reason.contains("holding off"));
        assert_eq!(h.claimed(), ["b"]);
    }
}

// js: claude-resets.test.js:320
#[tokio::test(flavor = "local")]
async fn a_five_hour_wall_alone_is_never_worth_a_grant() {
    let h = Harness::armed(&[oauth("a")]);
    h.status(|_| block_with(json!({"exhausted": ["five_hour"]})));
    let result = h.pool_dry().await;
    assert!(!result.redeemed && result.reason.contains("no weekly limit"));
    assert_eq!(h.claimed().len(), 0);
}

// js: claude-resets.test.js:327
#[tokio::test(flavor = "local")]
async fn a_cooldown_upstream_already_reports_is_honoured_without_a_claim() {
    let h = Harness::armed(&[oauth("a")]);
    let until = iso(now_ms() + H);
    h.status(move |_| block_with(json!({"cooldown_until": until})));
    let result = h.pool_dry().await;
    assert!(!result.redeemed && result.reason.contains("cooldown"));
    assert_eq!(h.claimed().len(), 0);
}

// js: claude-resets.test.js:335
#[tokio::test(flavor = "local")]
async fn a_reset_that_landed_also_lifts_a_stored_upstream_rejection() {
    let h = Harness::armed(&[oauth("a")]);
    h.am.list()[0].update(|a| {
        a.quota.unified_status = Some("rejected".into());
        a.quota.unified_status_seen_at = Some(now_ms());
    });
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.am.list()[0].borrow().quota.unified_status, None);
}

// js: claude-resets.test.js:342
#[tokio::test(flavor = "local")]
async fn the_fleet_hold_is_saved_with_the_quota_state() {
    let h = Harness::armed(&[oauth("a"), oauth("b")]);
    h.claim(|_| Err(hang_up()));
    h.pool_dry().await;
    let saved = h.am.export_quota_state();
    // A fresh process: new manager, new redeemer, nothing held in memory.
    let next = Harness::armed(&[oauth("a"), oauth("b")]);
    next.am.restore_quota_state(&saved);
    let result = next.pool_dry().await;
    assert!(!result.redeemed && result.reason.contains("holding off"), "{}", result.reason);
    assert_eq!(next.claimed().len(), 0);
}

// js: claude-resets.test.js:354
#[tokio::test(flavor = "local")]
async fn the_fleet_hold_survives_a_restart_that_no_longer_has_its_account() {
    for answer in verdicts() {
        let h = Harness::armed(&[oauth("a"), oauth("b")]);
        h.claim(move |_| answer());
        h.pool_dry().await;
        assert_eq!(h.claimed(), ["b"], "b, which waits longest, was claimed on");
        let saved = h.am.export_quota_state();
        // b is removed while the proxy is stopped, so the next start has only a.
        let next = Harness::armed(&[oauth("a")]);
        next.am.restore_quota_state(&saved);
        let result = next.pool_dry().await;
        assert!(!result.redeemed && result.reason.contains("holding off"), "{}", result.reason);
        assert_eq!(next.claimed().len(), 0);
    }
}

// js: claude-resets.test.js:370
#[tokio::test(flavor = "local")]
async fn a_shorter_hold_armed_inside_a_longer_one_saves_the_longer_on_every_account() {
    const MIN: f64 = 60_000.0;
    let h = Harness::armed(&[oauth("a")]);
    h.claim(|n| if n == 1 { Ok(verdict("reset", 1, &["seven_day_overage_included"])) } else { Err(hang_up()) });
    let at = clock_of(&h.redeemer);
    assert!(h.pool_dry().await.redeemed);
    let fleet_until = h.redeemer.fleet_hold_until();
    h.am.add_account(&oauth("b"));
    at.set(at.get() + 5.0 * MIN);
    let options = GrantOptions { manual: true, ..GrantOptions::default() };
    let manual = h.redeemer.redeem_grant(&h.am.list()[0], LAUNCH, options).await;
    assert!(manual.uncertain);
    let holds: Vec<_> = h.am.list().iter().map(|a| a.borrow().quota.claude_reset_hold_until).collect();
    assert_eq!(holds, [Some(fleet_until), Some(fleet_until)]);
    h.am.remove_account(0);
    let saved = h.am.export_quota_state();
    let next = Harness::armed(&[oauth("b")]);
    let later = at.get() + 35.0 * MIN;
    next.redeemer.now.replace(Rc::new(move || later));
    next.am.restore_quota_state(&saved);
    let result = next.pool_dry().await;
    assert!(!result.redeemed && result.reason.contains("holding off"), "{}", result.reason);
    assert_eq!(next.claimed().len(), 0);
}

// js: claude-resets.test.js:392
#[tokio::test(flavor = "local")]
async fn a_codex_row_or_a_third_party_backend_is_never_a_candidate() {
    let h = Harness::armed(&[
        with(oauth("cx"), json!({"provider": "codex", "accountId": "x"})),
        with(oauth("nano"), json!({"upstream": "https://api.nano-gpt.com/api"})),
    ]);
    assert!(!h.pool_dry().await.redeemed);
    assert_eq!(h.reads() + h.claimed().len(), 0);
}

#[tokio::test(flavor = "local")]
async fn a_claim_is_recorded_though_nobody_waits_for_it() {
    let h = Harness::armed(&[oauth("a")]);
    let answered = Gate::new();
    let release = answered.clone();
    let claims = h.calls.clone();
    h.redeemer.claim_fn.replace(Rc::new(move |account, _, _, _| {
        claims.borrow_mut().claim.push(account.name());
        let release = release.clone();
        async move {
            release.opened().await;
            Ok(reset_verdict())
        }
        .boxed_local()
    }));
    let attempt = h.for_model(None);
    crate::support::eventually("the claim is sent", || h.claimed().len() == 1).await;
    drop(attempt);
    let options = GrantOptions { manual: true, ..GrantOptions::default() };
    let direct = h.redeemer.redeem_grant(&h.am.list()[0], LAUNCH, options).await;
    assert_eq!(direct.reason, "an automatic reset is in progress");
    answered.open();
    crate::support::eventually("the hold is armed", || h.redeemer.fleet_hold_until() > now_ms()).await;
    assert!(h.pool_dry().await.reason.contains("holding off"));
    assert_eq!(h.claimed().len(), 1);

    // A claim made by hand is recorded the same way.
    let h = Harness::armed(&[oauth("a")]);
    h.claim(|_| Ok(reset_verdict()));
    let options = GrantOptions { manual: true, ..GrantOptions::default() };
    drop(h.redeemer.redeem_grant(&h.am.list()[0], LAUNCH, options));
    crate::support::eventually("the hold is armed", || h.redeemer.fleet_hold_until() > now_ms()).await;
}
