//! Accounts parked at our own switch threshold, which upstream reports below its limit: which reset clears what parks
//! them, whom it goes to, and how refusals that come together share an attempt.

use super::*;
use crate::account_manager::tests::set_quota;
use crate::clock;

pub(crate) const OPUS: &str = "claude-opus-4-7";
pub(crate) const FABLE: &str = "claude-fable-5-1";
const SONNET: &str = "claude-sonnet-4-6";
const HAIKU: &str = "claude-haiku-4-5";

/// The readings of the account with this name.
type Readings = Rc<dyn Fn(&str) -> Value>;

pub(crate) struct Setup {
    pub accounts: Vec<Value>,
    pub quota: Readings,
    /// What the status read reports instead.
    pub upstream: Value,
    pub grants: Vec<Value>,
    pub block: Value,
    pub threshold: Value,
}

/// One account `a` with these readings over 10% of the session and half the week, holding a weekly reset.
pub(crate) fn parked(quota: Value) -> Setup {
    Setup {
        accounts: vec![oauth("a")],
        quota: Rc::new(move |_| quota.clone()),
        upstream: json!({}),
        grants: vec![weekly_grant()],
        block: json!({}),
        threshold: json!(0.98),
    }
}

fn parked_each(quota: impl Fn(&str) -> Value + 'static) -> Setup {
    Setup { quota: Rc::new(quota), ..parked(json!({})) }
}

/// Not at an upstream limit.
fn below() -> Value {
    json!({"at_limit": false, "exhausted": []})
}

fn in_days(days: f64) -> Value {
    json!(now_ms() + days * DAY)
}

fn scoped_opus(utilization: f64, reset_in: f64) -> Value {
    json!({"opus": {"utilization": utilization, "resetAt": now_ms() + reset_in}})
}

impl Setup {
    pub(crate) fn of(mut self, names: &[&str]) -> Self {
        self.accounts = names.iter().map(|name| oauth(name)).collect();
        self
    }

    pub(crate) fn holding(mut self, grants: &[Value]) -> Self {
        self.grants = grants.to_vec();
        self
    }

    fn block(mut self, extra: Value) -> Self {
        self.block = extra;
        self
    }

    fn threshold(mut self, threshold: Value) -> Self {
        self.threshold = threshold;
        self
    }

    pub(crate) fn start(self) -> Harness {
        let h = Harness::at(&self.accounts, self.threshold, json!({"autoRedeemResets": true}));
        let quota = self.quota;
        let readings = move |name: &str| with(json!({"unified5h": 0.1, "unified7d": 0.5}), quota(name));
        for account in h.am.list() {
            let read = readings(&account.name());
            let mut fields =
                with(read.clone(), json!({"unified5hReset": now_ms() + H, "unified7dReset": in_days(3.0)}));
            for bucket in ["unified7dFable", "unified7dSonnet"] {
                if !read[bucket].is_null() {
                    fields[format!("{bucket}Reset")] = in_days(3.0);
                }
            }
            account.update(|a| {
                a.status = AccountStatus::Active;
                a.rate_limited_until = None;
                (a.quota.unified_7d_fable, a.quota.unified_7d_fable_reset) = (None, None);
            });
            set_quota(&account, fields);
        }
        let (calls, upstream) = (h.calls.clone(), self.upstream);
        let block = grant_block(&self.grants, with(below(), self.block));
        h.redeemer.status_fn.replace(Rc::new(move |account, _| {
            calls.borrow_mut().status += 1;
            let q = if calls.borrow().claim.is_empty() {
                with(readings(&account.name()), upstream.clone())
            } else {
                json!({"unified5h": 0, "unified7d": 0, "unified7dFable": 0})
            };
            let of = |bucket: &str| q[bucket].as_f64().and_then(reading);
            let usage = Usage {
                five_hour: of("unified5h"),
                seven_day: of("unified7d"),
                seven_day_fable: of("unified7dFable"),
                seven_day_sonnet: of("unified7dSonnet"),
                ..Usage::default()
            };
            let read = StatusRead { reset: parse_reset_status(&block), usage: Some(usage) };
            std::future::ready(Ok(read)).boxed_local()
        }));
        h.claim(|_| Ok(verdict("reset", 0, &[])));
        h
    }
}

impl Harness {
    pub(crate) fn spends(&self, model: &str) -> LocalBoxFuture<'static, ClaudeRedeemResult> {
        self.for_model(Some(model))
    }

    /// Why a reset is not spent for `model`; it has to be refused.
    async fn declined(&self, model: &str) -> String {
        let result = self.spends(model).await;
        assert!(!result.redeemed);
        result.reason
    }

    fn unavailable(&self, index: usize, model: &str) -> Option<&'static str> {
        self.am.unavailable_reason(&self.am.list()[index], Some(model), None)
    }

    /// Hold every account as after a 429.
    fn all_held(self) -> Self {
        self.am.list().iter().for_each(held);
        self
    }

    /// Change what the status read answers.
    fn reads_as(&self, change: impl Fn(&AccountRef, StatusRead) -> StatusRead + 'static) {
        let read = self.redeemer.status_fn.borrow().clone();
        let change = Rc::new(change);
        self.redeemer.status_fn.replace(Rc::new(move |account, timeout| {
            let (answer, change, account) = (read(account, timeout), change.clone(), account.clone());
            async move { Ok(change(&account, answer.await?)) }.boxed_local()
        }));
    }

    fn quota(&self, index: usize, fields: Value) {
        set_quota(&self.am.list()[index], fields);
    }

    /// The shared week of `late` ends in `days`, that of the others in one.
    fn late_ends_in(&self, days: f64) {
        for account in self.am.list() {
            let left = if account.name() == "late" { days } else { 1.0 };
            set_quota(&account, json!({"unified7dReset": in_days(left)}));
        }
    }

    fn declines(&self) -> Vec<String> {
        self.calls.borrow().logs.iter().filter(|l| l.contains("banked reset not redeemed")).cloned().collect()
    }
}

fn session_grant() -> Value {
    with(fable_grant(), json!({"clears": ["five_hour", "seven_day_overage_included"]}))
}

fn at_the_limit_only() -> Value {
    with(weekly_grant(), json!({"use_requires_limit": true}))
}

// ── Which reset ──────────────────────────────────────────────

// js: claude-resets.test.js:444
// js: claude-resets.test.js:454
// js: claude-resets.test.js:460
// js: claude-resets.test.js:467
#[tokio::test(flavor = "local")]
async fn a_parked_account_spends_the_cheapest_grant_that_clears_every_parking_reading() {
    let h = parked(json!({"unified7d": 0.985})).holding(&[session_grant(), weekly_grant()]).start();
    assert_eq!(h.unavailable(0, OPUS), Some("quota"));
    assert!(h.spends(OPUS).await.redeemed);
    assert_eq!(h.grants(), ["weekly"]);
    assert_eq!(h.am.list()[0].borrow().quota.unified_7d, Some(0.0), "read again after the claim");
    assert_eq!(h.unavailable(0, OPUS), None);

    let h = parked(json!({"unified7dFable": 0.99})).holding(&[weekly_grant(), fable_grant()]).start();
    assert!(h.spends(FABLE).await.redeemed);
    assert_eq!(h.grants(), ["fable"]);

    let h = parked(json!({"unified7d": 0.99, "unified7dFable": 0.4})).holding(&[fable_grant()]).start();
    assert_eq!(h.declined(FABLE).await, "its reset does not clear seven_day");
    assert_eq!(h.claimed().len(), 0);

    let both = json!({"unified7d": 0.99, "unified7dFable": 0.99});
    let h = parked(both).holding(&[fable_grant(), weekly_grant()]).start();
    assert!(h.spends(FABLE).await.redeemed);
    assert_eq!(h.grants(), ["weekly"]);
}

// js: claude-resets.test.js:473
#[tokio::test(flavor = "local")]
async fn a_grant_that_leaves_the_five_hour_wall_standing_is_not_spent() {
    let quota = json!({"unified5h": 0.99, "unified7dFable": 0.99});
    let kept = parked(quota.clone()).holding(&[fable_grant()]).start();
    assert_eq!(kept.declined(FABLE).await, "its reset does not clear five_hour");
    let spent = parked(quota).holding(&[fable_grant(), session_grant()]).start();
    assert!(spent.spends(FABLE).await.redeemed);
    assert_eq!(spent.grants(), ["fable"]);
}

fn at_five_hours() -> Value {
    json!({"at_limit": true, "exhausted": ["five_hour"]})
}

// js: claude-resets.test.js:483
// js: claude-resets.test.js:502
#[tokio::test(flavor = "local")]
async fn at_an_upstream_wall_the_readings_that_park_the_account_have_to_be_cleared_too() {
    let walled = json!({"unified5h": 1, "unified7d": 0.99});
    let h = parked(walled.clone()).block(at_five_hours()).holding(&[at_the_limit_only()]).start();
    assert!(h.spends(OPUS).await.redeemed);
    assert_eq!(h.grants(), ["weekly"], "at an upstream limit, a grant that needs one may be used");

    let alone = parked(json!({"unified5h": 1})).block(at_five_hours()).start();
    assert_eq!(alone.declined(OPUS).await, "no weekly limit is exhausted");
    let session = json!({"id": "session", "type": "session", "clears": ["five_hour"]});
    let partial = parked(walled).block(at_five_hours()).holding(&[session]).start();
    assert_eq!(partial.declined(OPUS).await, "its reset does not clear seven_day");
    assert_eq!(alone.claimed().len() + partial.claimed().len(), 0);

    let fable_wall = json!({"at_limit": true, "exhausted": ["seven_day_overage_included"]});
    let spent = json!({"unified7d": 0.99, "unified7dFable": 1});
    for model in [OPUS, FABLE] {
        let both = parked(spent.clone()).block(fable_wall.clone()).holding(&[fable_grant(), weekly_grant()]).start();
        assert!(both.spends(model).await.redeemed, "{model}");
        assert_eq!((both.grants(), both.unavailable(0, model)), (vec!["weekly".to_string()], None));
        let only = parked(spent.clone()).block(fable_wall.clone()).holding(&[fable_grant()]).start();
        assert_eq!(only.declined(model).await, "its reset does not clear seven_day");
        assert_eq!(only.claimed().len(), 0);
    }
    let scoped = parked(json!({"unified7d": 1, "scopedWeekly": scoped_opus(0.99, 3.0 * DAY)}))
        .block(json!({"at_limit": true, "exhausted": ["seven_day"]}))
        .start();
    assert_eq!(scoped.declined(OPUS).await, "no reset is known to clear its scopedWeekly reading");
    assert_eq!(scoped.claimed().len(), 0);
}

// js: claude-resets.test.js:523
#[tokio::test(flavor = "local")]
async fn a_reset_lifts_the_hold_of_a_429_that_the_five_hour_wall_brought() {
    let walled = json!({"unified5h": 1, "unified7d": 0.99});
    let h = parked(walled.clone()).block(at_five_hours()).start();
    h.am.mark_rate_limited(0, 3600.0);
    assert_eq!(h.unavailable(0, OPUS), Some("throttled"));
    assert!(h.spends(OPUS).await.redeemed);
    assert_eq!((h.claimed(), h.unavailable(0, OPUS)), (vec!["a".to_string()], None));

    let held = parked(json!({"unified5h": 1})).block(at_five_hours()).start();
    held.am.mark_rate_limited(0, 3600.0);
    assert_eq!(held.declined(OPUS).await, "no weekly limit is exhausted");

    // The week that parked it is over, and nothing newer was read.
    let lapsed = parked(walled).block(at_five_hours()).start();
    lapsed.quota(0, json!({"unified7dReset": now_ms() - 1.0}));
    lapsed.am.mark_rate_limited(0, 3600.0);
    lapsed.reads_as(|_, read| StatusRead { usage: None, ..read });
    assert_eq!(lapsed.declined(OPUS).await, "no weekly limit is exhausted");
    assert_eq!(held.claimed().len() + lapsed.claimed().len(), 0);

    let family = parked(json!({"unified7dFable": 0.99})).holding(&[fable_grant()]).start();
    family.am.mark_rate_limited(0, 3600.0);
    assert!(family.spends(FABLE).await.redeemed);
    assert_eq!(family.grants(), ["fable"]);
}

// js: claude-resets.test.js:561
// js: claude-resets.test.js:615
// js: claude-resets.test.js:622
// js: claude-resets.test.js:629
#[tokio::test(flavor = "local")]
async fn a_reading_no_grant_clears_and_a_grant_that_needs_the_upstream_limit_spend_nothing() {
    let scoped = parked(json!({"unified7d": 0.99, "scopedWeekly": scoped_opus(0.99, 3.0 * DAY)})).start();
    assert_eq!(scoped.declined(OPUS).await, "no reset is known to clear its scopedWeekly reading");
    let sonnet = parked(json!({"unified7dSonnet": 0.99})).start();
    assert_eq!(sonnet.declined(SONNET).await, "no reset is known to clear its unified7dSonnet reading");
    assert_eq!(scoped.claimed().len() + sonnet.claimed().len(), 0);
    // A limit upstream does not name is not one that is known to be reached.
    for block in [json!({}), json!({"at_limit": true})] {
        let h = parked(json!({"unified7d": 0.99})).block(block).holding(&[at_the_limit_only()]).start();
        assert!(h.declined(OPUS).await.contains("only be used at the upstream limit"));
        assert_eq!(h.claimed().len(), 0);
    }
}

// ── Whether the account is parked ────────────────────────────

// js: claude-resets.test.js:554
// js: claude-resets.test.js:570
// js: claude-resets.test.js:578
// js: claude-resets.test.js:606
#[tokio::test(flavor = "local")]
async fn only_an_account_parked_by_its_week_is_worth_a_reset() {
    let at = parked(json!({"unified7d": 0.98})).start();
    assert_eq!(at.unavailable(0, OPUS), Some("quota"));
    assert!(at.spends(OPUS).await.redeemed);

    let session = parked(json!({"unified5h": 0.99})).start();
    assert_eq!(session.unavailable(0, OPUS), Some("quota"), "the server would offer this account");
    let short = parked(json!({"unified7d": 0.97})).start().all_held();
    let failed = parked(json!({"unified7d": 0.99})).start();
    failed.am.list()[0].update(|a| a.status = AccountStatus::Error);
    assert_eq!(failed.unavailable(0, OPUS), Some("error"));
    for h in [session, short, failed] {
        assert!(h.declined(OPUS).await.contains("not at a usage limit"));
        assert_eq!(h.claimed().len(), 0);
    }
}

// js: claude-resets.test.js:585
#[tokio::test(flavor = "local")]
async fn the_threshold_is_the_accounts_own_or_the_buckets() {
    let quota = || json!({"unified7d": 0.92});
    let own = with(oauth("a"), json!({"switchThreshold": 0.9}));
    assert!(Setup { accounts: vec![own], ..parked(quota()) }.start().spends(OPUS).await.redeemed);
    assert!(!parked(quota()).start().all_held().spends(OPUS).await.redeemed);

    let threshold = json!({"default": 0.98, "unified7dFable": 0.9});
    let per_bucket = || parked(json!({"unified7dFable": 0.92})).threshold(threshold.clone()).start();
    assert!(per_bucket().spends(FABLE).await.redeemed);
    let opus = per_bucket().all_held().declined(OPUS).await;
    assert!(opus.contains("not at a usage limit"), "the Fable bucket does not park an Opus request: {opus}");
}

// js: claude-resets.test.js:600
#[tokio::test(flavor = "local")]
async fn a_parked_account_that_opted_out_is_never_asked() {
    let out = with(oauth("a"), json!({"autoRedeemReset": false}));
    let h = Setup { accounts: vec![out], ..parked(json!({"unified7d": 0.99})) }.start();
    assert!(!h.spends(OPUS).await.redeemed);
    assert_eq!(h.reads() + h.claimed().len(), 0);
}

// js: claude-resets.test.js:636
#[tokio::test(flavor = "local")]
async fn the_parked_verdict_is_judged_on_the_fresh_read() {
    let h = Setup { upstream: json!({"unified7d": 0.4}), ..parked(json!({"unified7d": 0.99})) }.start();
    assert!(!h.spends(OPUS).await.redeemed);
    assert_eq!(h.claimed().len(), 0);
    assert_eq!(h.am.list()[0].borrow().quota.unified_7d, Some(0.4));
    assert_eq!(h.unavailable(0, OPUS), None, "the account is back in rotation on what upstream says");
}

// ── Which account ────────────────────────────────────────────

// js: claude-resets.test.js:645
// js: claude-resets.test.js:654
#[tokio::test(flavor = "local")]
async fn the_reset_goes_to_the_account_that_would_wait_longest() {
    let h = parked(json!({"unified7d": 0.99})).of(&["soon", "late"]).start();
    h.quota(1, json!({"unified7dReset": in_days(5.0)}));
    assert!(h.spends(OPUS).await.redeemed);
    assert_eq!(h.claimed(), ["late"]);
    assert!(h.declined(OPUS).await.contains("holding off"));
    assert_eq!(h.claimed().len(), 1);

    for (threshold, own) in [(0.9, json!({})), (0.98, json!({"switchThreshold": 0.9}))] {
        for order in [["soon", "late"], ["late", "soon"]] {
            let accounts = order.iter().map(|name| with(oauth(name), own.clone())).collect();
            let setup = Setup { accounts, ..parked(json!({"unified7d": 0.92})) };
            let h = setup.threshold(json!(threshold)).start();
            h.late_ends_in(6.0);
            assert!(h.spends(OPUS).await.redeemed);
            assert_eq!(h.claimed(), ["late"], "{threshold} {order:?}");
        }
    }
    let h = parked(json!({"unified7d": 0.92})).of(&["soon", "late"]).threshold(json!(0.9)).start();
    h.late_ends_in(6.0);
    assert!(h.pool_dry().await.redeemed);
    assert_eq!(h.claimed(), ["late"]);
}

// js: claude-resets.test.js:671
#[tokio::test(flavor = "local")]
async fn the_ranking_reads_what_bars_the_refused_model() {
    for order in [["soon", "late"], ["late", "soon"]] {
        let threshold = json!({"default": 0.98, "unified7dFable": 0.9});
        let h = parked(json!({"unified7d": 0.92, "unified7dFable": 0.5})).of(&order).threshold(threshold).start();
        h.late_ends_in(6.0);
        assert!(h.spends(FABLE).await.redeemed);
        assert_eq!(h.claimed(), ["late"], "the threshold of the bucket, {order:?}");

        // Another family's window says nothing.
        let quota = |name: &str| {
            let fable = if name == "soon" { json!({"unified7dFable": 0.99}) } else { json!({}) };
            with(json!({"unified7d": 0.99}), fable)
        };
        let h = parked_each(quota).of(&order).start();
        h.late_ends_in(3.0);
        let soon = order.iter().position(|name| *name == "soon").unwrap();
        h.quota(soon, json!({"unified7dFableReset": in_days(6.0)}));
        assert!(h.spends(OPUS).await.redeemed);
        assert_eq!(h.claimed(), ["late"], "{order:?}");
    }
    let session = |name: &str| json!({"unified7d": 0.99, "unified5h": if name == "a" { 0.99 } else { 0.1 }});
    let h = parked_each(session).of(&["a", "b"]).start();
    h.quota(0, json!({"unified7dReset": now_ms() + H, "unified5hReset": now_ms() + 4.0 * H}));
    h.quota(1, json!({"unified7dReset": now_ms() + 2.0 * H}));
    assert!(h.spends(OPUS).await.redeemed);
    assert_eq!(h.claimed(), ["a"], "the five-hour window counts too");
}

// ── What a pass holds for ────────────────────────────────────

// js: claude-resets.test.js:702
// js: claude-resets.test.js:977
#[tokio::test(flavor = "local")]
async fn a_decline_is_said_once_per_cooldown_and_an_account_without_a_reset_not_at_all() {
    let h = parked(json!({"unified7d": 0.99})).holding(&[fable_grant()]).start();
    let at = clock_of(&h.redeemer);
    for _ in 0..3 {
        h.declined(OPUS).await;
    }
    let line = "[TeamClaude] Account \"a\": banked reset not redeemed: its reset does not clear seven_day";
    assert_eq!(h.declines(), [line]);
    assert_eq!(h.reads(), 1, "the account is not even read again inside its cooldown");
    at.set(at.get() + 31.0 * 60_000.0);
    h.declined(OPUS).await;
    assert_eq!((h.declines().len(), h.claimed().len()), (2, 0));

    let none = with(weekly_grant(), json!({"resets_left": 0}));
    let h = parked(json!({"unified7d": 0.99})).holding(&[none]).start();
    h.declined(OPUS).await;
    assert_eq!(h.calls.borrow().logs, Vec::<String>::new());
}

// js: claude-resets.test.js:715
// js: claude-resets.test.js:735
#[tokio::test(flavor = "local")]
async fn a_pass_answers_only_for_the_bucket_and_the_family_it_was_made_for() {
    let quota = || json!({"unified5h": 0.99, "unified7dFable": 0.99});
    let after = parked(quota()).start();
    assert!(after.declined(OPUS).await.contains("not at a usage limit"));
    assert!(after.spends(FABLE).await.redeemed);
    let together = parked(quota()).start();
    let (opus, fable) = tokio::join!(together.spends(OPUS), together.spends(FABLE));
    assert!(!opus.redeemed && fable.redeemed, "{}", fable.reason);
    assert_eq!((after.claimed(), together.claimed()), (vec!["a".to_string()], vec!["a".to_string()]));

    let routed = parked(quota()).start();
    routed.am.set_routes(&json!([{"name": "opus-on-fable", "match": ["claude-opus-4-7"], "bucket": "unified7dFable"}]));
    assert!(routed.declined("claude-opus-4-6").await.contains("not at a usage limit"));
    assert!(routed.spends("claude-opus-4-7").await.redeemed);
    let scoped = parked(json!({"unified7d": 0.99, "scopedWeekly": scoped_opus(0.99, 3.0 * DAY)})).start();
    assert!(scoped.declined(OPUS).await.contains("scopedWeekly"));
    assert!(scoped.spends(HAIKU).await.redeemed);
    let uncovered = parked(json!({"unified7d": 0.92, "unified7dFable": 0.99}))
        .holding(&[fable_grant()])
        .threshold(json!({"default": 0.98, "unified7d": 0.9}))
        .start();
    assert_eq!(uncovered.declined(OPUS).await, "its reset does not clear seven_day");
    assert!(uncovered.spends(FABLE).await.redeemed);
}

// js: claude-resets.test.js:760
// js: claude-resets.test.js:914
#[tokio::test(flavor = "local")]
async fn refusals_judged_on_the_same_readings_share_a_pass_and_an_attempt() {
    let after = parked(json!({"unified5h": 0.99})).start();
    assert!(after.declined(OPUS).await.contains("not at a usage limit"));
    after.declined(HAIKU).await;
    assert_eq!((after.reads(), after.declines().len()), (1, 1));
    for model in [HAIKU, OPUS] {
        let together = parked(json!({"unified5h": 0.99})).start();
        let (one, other) = tokio::join!(together.spends(OPUS), together.spends(model));
        assert!(!one.redeemed && !other.redeemed);
        assert_eq!((one.reason, together.reads()), (other.reason, 1));
    }
    let routed = parked(json!({"unified5h": 0.99, "scopedWeekly": scoped_opus(0.2, 3.0 * DAY)})).start();
    routed.am.set_routes(&json!([{"name": "opus-on-fable", "match": ["claude-opus-4-7"], "bucket": "unified7dFable"}]));
    routed.declined(OPUS).await;
    routed.declined(FABLE).await;
    assert_eq!(routed.reads(), 1);
}

/// The scoped bucket of Opus, as a read brings it.
fn learned(utilization: f64) -> indexmap::IndexMap<String, crate::account_manager::WindowReading> {
    let window =
        crate::account_manager::WindowReading { utilization: Some(utilization), reset_at: Some(now_ms() + 3.0 * DAY) };
    [("opus".to_string(), window)].into_iter().collect()
}

/// An account whose scoped Opus week is first heard of in the read of the attempt itself.
fn scoped_first_seen() -> Harness {
    let h = parked(json!({"unified7d": 0.99})).start();
    let calls = h.calls.clone();
    h.reads_as(move |_, mut read| {
        if let Some(usage) = read.usage.as_mut().filter(|_| calls.borrow().claim.is_empty()) {
            usage.scoped_weekly = learned(0.99);
        }
        read
    });
    h
}

const SCOPED: &str = "no reset is known to clear its scopedWeekly reading";

// js: claude-resets.test.js:796
// js: claude-resets.test.js:805
#[tokio::test(flavor = "local")]
async fn a_bucket_first_seen_in_the_attempts_own_read_keys_its_pass() {
    let h = scoped_first_seen();
    assert_eq!(h.declined(OPUS).await, SCOPED);
    assert!(h.am.list()[0].borrow().quota.scoped_weekly.contains_key("opus"));
    assert!(h.spends(HAIKU).await.redeemed);
    assert_eq!(h.claimed(), ["a"]);

    let h = scoped_first_seen();
    let (opus, haiku) = tokio::join!(h.spends(OPUS), h.spends(HAIKU));
    assert_eq!(opus.reason, SCOPED);
    assert!(haiku.redeemed, "{}", haiku.reason);
    assert_eq!(h.claimed(), ["a"]);
}

// js: claude-resets.test.js:815
#[tokio::test(flavor = "local")]
async fn a_refusal_that_joins_is_matched_on_what_the_attempts_reads_say_of_its_own_model() {
    let h = parked(json!({"unified7d": 0.99})).of(&["a", "b"]).start();
    h.quota(0, json!({"unified7dReset": in_days(5.0)}));
    let calls = h.calls.clone();
    h.reads_as(move |account, mut read| {
        let first = account.name() == "a" && calls.borrow().claim.is_empty();
        if let Some(usage) = read.usage.as_mut().filter(|_| first) {
            (usage.seven_day, usage.scoped_weekly) = (reading(0.5), learned(0.99));
        }
        read
    });
    let (haiku, opus) = tokio::join!(h.spends(HAIKU), h.spends(OPUS));
    assert_eq!((haiku.available, haiku.account.as_deref()), (true, Some("a")));
    assert!(h.unavailable(0, OPUS).is_some());
    assert_eq!((opus.redeemed, opus.account.as_deref()), (true, Some("b")), "{}", opus.reason);
    assert_eq!(h.claimed(), ["b"]);
}

/// Two accounts, `a` with a scoped Opus week that ends in five seconds. While `b` is read, ten go by and `then` runs,
/// once; `b` has nothing but a Fable reset.
fn expiring(then: impl Fn(&Harness) + 'static) -> Rc<Harness> {
    let h = Rc::new(parked(json!({"unified7d": 0.99})).of(&["a", "b"]).start());
    h.quota(0, json!({"unified7dReset": in_days(5.0), "scopedWeekly": scoped_opus(0.99, 5000.0)}));
    let (own, passed, read) = (Rc::downgrade(&h), Cell::new(false), h.redeemer.status_fn.borrow().clone());
    h.redeemer.status_fn.replace(Rc::new(move |account, timeout| {
        let is_b = account.name() == "b";
        if is_b && !passed.replace(true) {
            // The test's own guard puts the clock back.
            std::mem::forget(clock::freeze(now_ms() + 10_000.0));
            then(&own.upgrade().unwrap());
        }
        let answer = read(account, timeout);
        async move {
            let read = answer.await?;
            let fable = parse_reset_status(&grant_block(&[fable_grant()], below()));
            Ok(if is_b { StatusRead { reset: fable, ..read } } else { read })
        }
        .boxed_local()
    }));
    h
}

// js: claude-resets.test.js:836
// js: claude-resets.test.js:859
#[tokio::test(flavor = "local")]
async fn a_decline_made_on_a_bucket_that_ran_out_meanwhile_answers_no_other_model() {
    let _clock = clock::freeze(now_ms());
    let h = expiring(|h| {
        h.am.refresh_expired_quotas(None, None, None);
    });
    let (opus, haiku) = tokio::join!(h.spends(OPUS), h.spends(HAIKU));
    assert_eq!(opus.reason, "its reset does not clear seven_day");
    assert!(!h.am.list()[0].borrow().quota.scoped_weekly.contains_key("opus"));
    assert!(haiku.redeemed, "{}", haiku.reason);
    assert_eq!(h.claimed(), ["a"]);

    // The same for a refusal that joins once the bucket is gone.
    let late = Rc::new(RefCell::new(None));
    let joined = late.clone();
    let h = expiring(move |h| {
        h.am.refresh_expired_quotas(Some(HAIKU), Some(&Default::default()), None);
        assert!(!h.am.list()[0].borrow().quota.scoped_weekly.contains_key("opus"));
        joined.replace(Some(h.spends(HAIKU)));
    });
    assert_eq!(h.spends(OPUS).await.reason, "its reset does not clear seven_day");
    let late = late.take().expect("the refusal joined while the attempt ran").await;
    assert!(late.redeemed, "{}", late.reason);
    assert_eq!(h.claimed(), ["a"]);
}

// js: claude-resets.test.js:753
#[tokio::test(flavor = "local")]
async fn a_pass_that_does_not_turn_on_the_model_holds_the_account_for_every_model() {
    let h = Harness::armed(&[oauth("a")]);
    h.status(|_| block_with(json!({"exhausted": ["seven_day_overage_included", "seven_day_sonnet"]})));
    assert!(h.declined(OPUS).await.contains("does not clear seven_day_sonnet"));
    h.declined(FABLE).await;
    assert_eq!(h.reads(), 1, "upstream's own wall is the same for every model, so the account is not read again");
}

// ── The attempt itself ───────────────────────────────────────

// js: claude-resets.test.js:888
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_token_refresh_that_outlives_the_budget_is_left_behind() {
    let h = parked(json!({"unified7d": 0.99})).start();
    let finish = Gate::new();
    let refresh = finish.clone();
    h.pool.on_refresh(move |_| {
        let refresh = refresh.clone();
        async move {
            refresh.opened().await;
            Ok(())
        }
    });
    let settled = within("the budget", h.spends(OPUS)).await;
    assert!(settled.reason.contains("budget"), "{}", settled.reason);
    assert_eq!(h.reads(), 0, "nothing is read on a token the attempt never got");
    finish.open();
    tokio::task::yield_now().await;
    assert_eq!(h.claimed().len(), 0, "a refresh that lands late does not reach the claim");
    // A refresh that fails is that account's answer, not the walk's: the next account is still asked.
    let failing = parked(json!({"unified7d": 0.99})).of(&["a", "b"]).start();
    failing.quota(0, json!({"unified7dReset": in_days(6.0)}));
    failing
        .pool
        .on_refresh(|index| async move { if index == 0 { Err(Error::new("refresh refused")) } else { Ok(()) } });
    let next = failing.spends(OPUS).await;
    assert!(next.redeemed, "{}", next.reason);
    assert_eq!(failing.claimed(), ["b"]);
}

// js: claude-resets.test.js:922
// js: claude-resets.test.js:933
#[tokio::test(flavor = "local")]
async fn another_refusals_answer_counts_only_for_an_account_this_one_was_offered() {
    let one = parked(json!({"unified7d": 0.99})).start();
    let (opus, fable) = tokio::join!(one.spends(OPUS), one.spends(FABLE));
    assert!(opus.redeemed && fable.redeemed, "a reset that landed answers this refusal too");
    assert_eq!(one.claimed(), ["a"]);

    // `x` can serve on a fresh read, but this refusal was not offered it.
    let x_is_fresh = |name: &str| json!({"unified7d": if name == "x" { 0.5 } else { 0.99 }});
    let joined = parked_each(x_is_fresh).of(&["x", "y", "z"]).start();
    joined.quota(0, json!({"unified7d": 0.99, "unified7dReset": in_days(6.0)}));
    let early = parked_each(x_is_fresh).of(&["x", "z"]).start();
    for h in [joined, early] {
        let last = h.am.list().last().cloned().unwrap();
        let (opus, haiku) = tokio::join!(h.spends(OPUS), h.redeemer.maybe_redeem_for_pool(&[last], Some(HAIKU)));
        assert_eq!((opus.available, opus.account.as_deref()), (true, Some("x")));
        assert_eq!((haiku.redeemed, haiku.account.as_deref()), (true, Some("z")), "{}", haiku.reason);
        assert_eq!(h.claimed(), ["z"]);
    }

    let waited = parked(json!({"unified7d": 0.99})).of(&["y", "z"]).start();
    let accounts = waited.am.list();
    let (opus, fable) = tokio::join!(
        waited.redeemer.maybe_redeem_for_pool(&accounts[..1], Some(OPUS)),
        waited.redeemer.maybe_redeem_for_pool(&accounts[1..], Some(FABLE)),
    );
    assert!(opus.redeemed);
    assert!(!fable.redeemed && fable.reason.contains("holding off"), "{}", fable.reason);
    assert_eq!(waited.claimed(), ["y"]);

    let readings = parked(json!({"unified7d": 0.99, "unified7dFable": 0.99}));
    let other = Setup { upstream: json!({"unified7d": 0.5}), ..readings }.start();
    let (opus, fable) = tokio::join!(other.spends(OPUS), other.spends(FABLE));
    assert!(opus.available && fable.redeemed, "{}", fable.reason);
    assert_eq!(other.claimed(), ["a"]);
}

/// Two accounts parked on the shared week; `x` ranks first on a stale reading, and its fresh read shows the week well
/// short of the threshold.
pub(crate) fn stale_fleet() -> Harness {
    let quota = |name: &str| {
        if name == "x" { json!({"unified7d": 0.5, "unified7dFable": 0.3}) } else { json!({"unified7d": 0.99}) }
    };
    let h = parked_each(quota).of(&["y", "x"]).start();
    h.quota(1, json!({"unified7d": 0.99, "unified7dReset": in_days(6.0)}));
    h
}

// js: claude-resets.test.js:1012
#[tokio::test(flavor = "local")]
async fn a_stale_account_with_no_reset_of_its_own_ends_the_walk_once_it_can_serve() {
    for own in [
        grant_block(&[with(weekly_grant(), json!({"resets_left": 0}))], below()),
        block_with(json!({"eligible": false, "ineligible_reason": "tier"})),
    ] {
        let h = stale_fleet();
        h.reads_as(move |account, read| {
            let reset = if account.name() == "x" { parse_reset_status(&own) } else { read.reset };
            StatusRead { reset, usage: read.usage }
        });
        let result = h.spends(OPUS).await;
        assert!(result.available, "{}", result.reason);
        assert_eq!(h.claimed(), Vec::<String>::new(), "the pool was not dry: no reset is spent on y");
    }
}

// js: claude-resets.test.js:1044
#[tokio::test(flavor = "local")]
async fn a_refusal_that_waited_on_another_models_walk_sees_what_that_walk_re_read() {
    let h = stale_fleet();
    let (opus, fable) = tokio::join!(h.spends(OPUS), h.spends(FABLE));
    assert!(opus.available && fable.available, "{}", fable.reason);
    assert_eq!((h.claimed().len(), h.reads()), (0, 1), "the Fable refusal needs no read of its own");
}
