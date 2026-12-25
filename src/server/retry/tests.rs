use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::account_manager::ManagerOptions;
use crate::js::date::iso_string;
use crate::provider::Provider;
use crate::server::forward::tests::kit::{HOUR, api_key, oauth, pool, pool_with, refreshing, set_quota};
use crate::server::refusals::candidate_accounts;

const MINUTE: f64 = 60_000.0;
const DAY: f64 = 24.0 * HOUR;
const OPUS: Option<&str> = Some("claude-opus-5");
const FABLE: Option<&str> = Some("claude-fable-5");
const GPT: Option<&str> = Some("gpt-5.6-sol");

fn wait_among(pool: &AccountManager, accounts: Vec<AccountRef>, model: Option<&str>) -> f64 {
    let of = |account: AccountRef| Candidate { cordoned: account.with(|a| a.cordoned), account };
    let candidates: Vec<Candidate> = accounts.into_iter().map(of).collect();
    retry_wait(pool, &candidates, model, None).seconds
}

/// The wait with the whole pool as candidates.
fn wait(pool: &AccountManager, model: Option<&str>) -> f64 {
    wait_among(pool, pool.list(), model)
}

fn fleet(names: &[&str]) -> Rc<AccountManager> {
    pool(names.iter().map(|n| oauth(n, json!({}))).collect())
}

fn quota(pool: &AccountManager, index: i64, fields: Value) {
    set_quota(&pool.account(index).unwrap(), fields);
}

fn chatgpt(name: &str) -> Value {
    oauth(name, json!({"provider": "codex", "accountId": format!("acct-{name}")}))
}

fn codex_route(accounts: Value, listed: &[&str]) -> Rc<AccountManager> {
    let routes = json!([{"name": "codex", "match": ["gpt-*"], "accounts": listed}]);
    pool_with(accounts, ManagerOptions { routes, ..ManagerOptions::default() })
}

#[track_caller]
fn near(seconds: f64, expected_ms: f64) {
    let expected = (expected_ms / 1000.0).ceil();
    assert!((seconds - expected).abs() <= 2.0, "expected about {expected}s, got {seconds}s");
}

// js: exhaustion-retry-after.test.js:41
#[test]
fn a_spent_week_answers_with_its_own_reset() {
    let pool = codex_route(json!([chatgpt("one"), chatgpt("two")]), &["one", "two"]);
    for i in [0, 1] {
        quota(&pool, i, json!({"unified7d": 1, "unified7dReset": now_ms() + 3.0 * DAY, "resetsAt": null}));
    }
    near(wait_among(&pool, candidate_accounts(&pool, GPT, Provider::Codex), GPT), 3.0 * DAY);
}

// js: exhaustion-retry-after.test.js:53
// js: exhaustion-retry-after.test.js:193
#[test]
fn a_block_without_a_clock_is_worth_a_minute() {
    assert_eq!(wait(&fleet(&["a"]), OPUS), 60.0);
    // A hold that has ended holds nothing.
    let pool = fleet(&["a"]);
    pool.account(0).unwrap().update(|a| {
        a.rate_limited_until = Some(now_ms() - MINUTE);
        a.entitlement_denied_until = Some(now_ms() - HOUR);
    });
    assert_eq!(wait(&pool, OPUS), 60.0);
}

// js: exhaustion-retry-after.test.js:60
// js: exhaustion-retry-after.test.js:71
#[test]
fn a_window_speaks_only_for_a_block_of_its_own() {
    let pool = fleet(&["a"]);
    quota(
        &pool,
        0,
        json!({"unified5h": 0.12, "unified5hReset": now_ms() + MINUTE,
            "unified7d": 1, "unified7dReset": now_ms() + 2.0 * DAY}),
    );
    near(wait(&pool, OPUS), 2.0 * DAY);
    let pool = fleet(&["a"]);
    quota(&pool, 0, json!({"unified5h": 1, "unified5hReset": now_ms() + 2.0 * HOUR}));
    near(wait(&pool, OPUS), 2.0 * HOUR);
}

// js: exhaustion-retry-after.test.js:77
#[test]
fn the_threshold_of_rotation_is_the_one_that_counts() {
    let reading = || json!({"unified7d": 0.95, "unified7dReset": now_ms() + DAY});
    let thresholds = json!({"default": 0.98, "unified7d": 0.9});
    let strict = AccountManager::new(
        &[oauth("a", json!({}))],
        thresholds,
        ManagerOptions {
            refresh_fn: refreshing(|_| Err(crate::error::Error::new("no refresh"))),
            ..ManagerOptions::default()
        },
    );
    quota(&strict, 0, reading());
    near(wait(&strict, OPUS), DAY);
    let pool = fleet(&["a"]);
    quota(&pool, 0, reading());
    assert_eq!(wait(&pool, OPUS), 60.0);
}

// js: exhaustion-retry-after.test.js:91
// js: exhaustion-retry-after.test.js:102
#[test]
fn a_family_waits_for_the_later_of_its_two_weeks() {
    let pool = fleet(&["a"]);
    quota(
        &pool,
        0,
        json!({"unified7dFable": 1, "unified7dFableReset": now_ms() + 2.0 * DAY,
            "unified7d": 0.2, "unified7dReset": now_ms() + 6.0 * DAY}),
    );
    near(wait(&pool, FABLE), 2.0 * DAY);
    assert_eq!(wait(&pool, OPUS), 60.0);
    quota(
        &pool,
        0,
        json!({"unified7dFable": 1, "unified7dFableReset": now_ms() + DAY,
            "unified7d": 1, "unified7dReset": now_ms() + 5.0 * DAY}),
    );
    near(wait(&pool, FABLE), 5.0 * DAY);
}

// js: exhaustion-retry-after.test.js:115
#[test]
fn a_learned_window_blocks_like_any_other() {
    let pool = fleet(&["a"]);
    quota(
        &pool,
        0,
        json!({"unified7d": 0.3, "unified7dReset": now_ms() + 6.0 * DAY,
            "scopedWeekly": {"opus": {"utilization": 1, "resetAt": now_ms() + 12.0 * HOUR}}}),
    );
    near(wait(&pool, OPUS), 12.0 * HOUR);
}

// js: exhaustion-retry-after.test.js:126
#[test]
fn a_token_window_answers_while_it_is_what_runs_out() {
    let pool = pool(json!([api_key("k", json!({}))]));
    let resets_at = iso_string(now_ms() + 5.0 * MINUTE);
    quota(&pool, 0, json!({"tokensLimit": 100, "tokensRemaining": 90, "resetsAt": resets_at}));
    pool.account(0).unwrap().update(|a| a.rate_limited_until = Some(now_ms() + MINUTE));
    near(wait(&pool, None), MINUTE);
    quota(&pool, 0, json!({"tokensRemaining": 1}));
    near(wait(&pool, None), 5.0 * MINUTE);
}

// js: exhaustion-retry-after.test.js:138
#[test]
fn an_account_is_blocked_until_its_last_block_ends() {
    let pool = pool(json!([chatgpt("one")]));
    quota(&pool, 0, json!({"unified7d": 1, "unified7dReset": now_ms() + 3.0 * DAY}));
    pool.account(0).unwrap().update(|a| a.rate_limited_until = Some(now_ms() + HOUR));
    near(wait(&pool, GPT), 3.0 * DAY);
}

// js: exhaustion-retry-after.test.js:148
// js: exhaustion-retry-after.test.js:155
// js: exhaustion-retry-after.test.js:169
// js: exhaustion-retry-after.test.js:178
#[test]
fn the_pool_is_back_when_the_first_account_is() {
    let spent = || {
        let pool = fleet(&["a", "b"]);
        quota(&pool, 0, json!({"unified7d": 1, "unified7dReset": now_ms() + 3.0 * DAY}));
        pool
    };
    let pool = spent();
    quota(&pool, 1, json!({"unified5h": 1, "unified5hReset": now_ms() + HOUR}));
    near(wait(&pool, OPUS), HOUR);
    // One that only this request has given up on may serve the next.
    let pool = spent();
    assert_eq!(pool.unavailable_reason(&pool.account(1).unwrap(), OPUS, None), None);
    assert_eq!(wait(&pool, OPUS), 60.0);
    quota(&pool, 1, json!({"unifiedStatus": "rejected"}));
    assert_eq!(wait(&pool, OPUS), 60.0);
    // And does not lengthen a shorter wait.
    let pool = fleet(&["a", "b"]);
    pool.account(0).unwrap().update(|a| a.rate_limited_until = Some(now_ms() + 20_000.0));
    near(wait(&pool, OPUS), 20_000.0);
}

// js: exhaustion-retry-after.test.js:184
// js: exhaustion-retry-after.test.js:220
#[test]
fn an_account_that_does_not_come_back_by_itself_does_not_count() {
    let pool = fleet(&["a", "b"]);
    quota(&pool, 0, json!({"unified7d": 1, "unified7dReset": now_ms() + 3.0 * DAY}));
    pool.account(1).unwrap().update(|a| a.status = AccountStatus::Error);
    near(wait(&pool, OPUS), 3.0 * DAY);
    pool.account(1).unwrap().update(|a| (a.status, a.disabled) = (AccountStatus::Active, true));
    quota(&pool, 1, json!({"unified5h": 1, "unified5hReset": now_ms() + MINUTE}));
    near(wait(&pool, OPUS), 3.0 * DAY);
}

// js: exhaustion-retry-after.test.js:201
#[test]
fn a_denied_organization_has_a_clock() {
    let pool = fleet(&["a"]);
    pool.account(0).unwrap().update(|a| a.entitlement_denied_until = Some(now_ms() + 10.0 * MINUTE));
    near(wait(&pool, OPUS), 10.0 * MINUTE);
}

// js: exhaustion-retry-after.test.js:209
#[test]
fn an_account_of_another_provider_times_nothing() {
    let pool = codex_route(json!([chatgpt("one"), oauth("claude-1", json!({}))]), &["one"]);
    quota(&pool, 0, json!({"unified7d": 1, "unified7dReset": now_ms() + 3.0 * DAY}));
    quota(&pool, 1, json!({"unified5h": 1, "unified5hReset": now_ms() + MINUTE}));
    near(wait_among(&pool, candidate_accounts(&pool, GPT, Provider::Codex), GPT), 3.0 * DAY);
}

// js: exhaustion-retry-after.test.js:320
#[test]
fn whatever_gates_a_request_also_times_it() {
    let at = |ms: f64| json!(now_ms() + ms);
    let text = |ms: f64| json!(iso_string(now_ms() + ms));
    // The model, whether it is an API key, what blocks, what relieves it, until when.
    let cases = [
        (OPUS, false, json!({"unified5h": 1, "unified5hReset": at(2.0 * HOUR)}), json!({"unified5h": 0.2}), 2.0 * HOUR),
        (OPUS, false, json!({"unified7d": 1, "unified7dReset": at(3.0 * DAY)}), json!({"unified7d": 0.2}), 3.0 * DAY),
        (
            FABLE,
            false,
            json!({"unified7dFable": 1.01, "unified7dFableReset": at(4.0 * DAY)}),
            json!({"unified7dFable": 0.2}),
            4.0 * DAY,
        ),
        (
            Some("claude-sonnet-4-5"),
            false,
            json!({"unified7dSonnet": 1, "unified7dSonnetReset": at(5.0 * DAY)}),
            json!({"unified7dSonnet": 0.2}),
            5.0 * DAY,
        ),
        (
            FABLE,
            false,
            json!({"unified7d": 1, "unified7dReset": at(5.0 * DAY), "unified7dFable": 0.2,
                "unified7dFableReset": at(HOUR)}),
            json!({"unified7d": 0.2}),
            5.0 * DAY,
        ),
        (
            OPUS,
            false,
            json!({"unified7d": 0.3, "unified7dReset": at(6.0 * DAY),
                "scopedWeekly": {"opus": {"utilization": 1, "resetAt": at(12.0 * HOUR)}}}),
            json!({"scopedWeekly": {"opus": {"utilization": 0.2, "resetAt": at(12.0 * HOUR)}}}),
            12.0 * HOUR,
        ),
        (
            None,
            true,
            json!({"tokensLimit": 100, "tokensRemaining": 1, "resetsAt": text(5.0 * MINUTE)}),
            json!({"tokensRemaining": 90}),
            5.0 * MINUTE,
        ),
        (
            None,
            true,
            json!({"requestsLimit": 100, "requestsRemaining": 1, "resetsAt": text(20.0 * MINUTE)}),
            json!({"requestsRemaining": 90}),
            20.0 * MINUTE,
        ),
    ];
    for (model, key, blocks, spare, until) in cases {
        let entry = if key { api_key("k", json!({})) } else { oauth("a", json!({})) };
        let pool = pool(json!([entry]));
        quota(&pool, 0, blocks.clone());
        let reason = |pool: &AccountManager| pool.unavailable_reason(&pool.account(0).unwrap(), model, None);
        assert_eq!(reason(&pool), Some("quota"), "{blocks}");
        near(wait(&pool, model), until);
        quota(&pool, 0, spare);
        assert_eq!(reason(&pool), None, "{blocks}");
        assert_eq!(wait(&pool, model), 60.0, "{blocks}");
    }
}
