use std::rc::Rc;

use serde_json::json;

use super::*;
use crate::account_manager::{EntitlementRefusal, ManagerOptions};
use crate::server::forward::tests::kit::{HOUR, oauth, pool, pool_with, set_quota};
use crate::server::retry::retry_wait;

fn candidates(pool: &AccountManager, model: Option<&str>, provider: Provider) -> Vec<Candidate> {
    let of = |account: AccountRef| Candidate { cordoned: account.with(|a| a.cordoned), account };
    candidate_accounts(pool, model, provider).into_iter().map(of).collect()
}

/// The message of the 429 for a request of an Anthropic path.
fn said(pool: &AccountManager, model: Option<&str>, retry_after: f64) -> String {
    exhausted_message(&candidates(pool, model, Provider::Anthropic), model, retry_after)
}

fn fleet(names: &[&str]) -> Rc<AccountManager> {
    pool(names.iter().map(|n| oauth(n, json!({}))).collect())
}

fn with_off(names: &[&str], off: &str) -> Rc<AccountManager> {
    let mut accounts: Vec<Value> = names.iter().map(|n| oauth(n, json!({}))).collect();
    accounts.push(oauth(off, json!({"disabled": true})));
    pool(json!(accounts))
}

fn kill(pool: &AccountManager, places: impl IntoIterator<Item = i64>) {
    for i in places {
        pool.account(i).unwrap().update(|a| a.status = AccountStatus::Error);
    }
}

fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "no {part:?} in: {text}");
    }
}

fn lacks(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(!text.contains(part), "{part:?} in: {text}");
    }
}

// js: exhausted-message.test.js:20
#[test]
fn a_disabled_account_is_no_capacity_that_ran_out() {
    let message = said(&with_off(&["a", "b"], "c"), None, 60.0);
    has(&message, &["2 accounts", "1 more disabled"]);
    lacks(&message, &["3 accounts"]);
}

// js: exhausted-message.test.js:28
// js: exhausted-message.test.js:34
// js: exhausted-message.test.js:41
// js: exhausted-message.test.js:85
// js: exhausted-message.test.js:92
#[test]
fn the_message_names_the_model_and_the_wait() {
    has(&said(&fleet(&["a"]), Some("claude-fable-5"), 60.0), &["claude-fable-5"]);
    lacks(&said(&fleet(&["a"]), None, 60.0), &["for null", "for undefined", " for "]);
    let message = said(&fleet(&["a", "b"]), Some("claude-opus-4"), 60.0);
    has(&message, &["quota or rate limit", "resets in 60s"]);
    lacks(&message.to_lowercase(), &["exhausted"]);
    let message = said(&fleet(&["a"]), None, 30.0);
    has(&message, &["all 1 account are"]);
    lacks(&message, &["1 accounts"]);
    has(&said(&fleet(&["a"]), None, 0.0), &["Retry shortly"]);
}

// js: exhausted-message.test.js:51
// js: exhausted-message.test.js:64
#[test]
fn a_wait_is_written_in_the_unit_it_needs_and_rounded_up() {
    let (minute, hour, day) = (60.0, 3600.0, 86_400.0);
    for (seconds, text) in [
        (1.0, "1s"),
        (60.0, "60s"),
        (119.0, "119s"),
        (120.0, "2m"),
        (12.0 * minute, "12m"),
        (hour, "1h"),
        (3.0 * hour + 12.0 * minute, "3h 12m"),
        (day, "1d"),
        (2.0 * day + 3.0 * hour, "2d 3h"),
        (259_200.0, "3d"),
        (121.0, "3m"),
        (3.0 * hour + 11.0 * minute + 1.0, "3h 12m"),
        (2.0 * day + 2.0 * hour + 60.0, "2d 3h"),
        (59.0 * minute + 1.0, "1h"),
        (23.0 * hour + 59.0 * minute + 1.0, "1d"),
    ] {
        assert_eq!(format_wait(seconds), text, "{seconds}");
    }
}

/// The weekly window is spent for a bit less than so many hours.
fn spend_week(pool: &AccountManager, index: i64, ms: f64) {
    set_quota(&pool.account(index).unwrap(), json!({"unified7d": 1, "unified7dReset": now_ms() + ms}));
}

const TWO_DAYS_AND_A_BIT: f64 = 51.0 * HOUR - 30.0 * 60_000.0;

// js: exhausted-message.test.js:73
#[test]
fn days_are_said_as_days() {
    let pool = fleet(&["a"]);
    spend_week(&pool, 0, TWO_DAYS_AND_A_BIT);
    let model = Some("claude-opus-5");
    let candidates = candidates(&pool, model, Provider::Anthropic);
    let wait = retry_wait(&pool, &candidates, model, None).seconds;
    has(&exhausted_message(&candidates, model, wait), &["resets in 2d 3h."]);
}

fn routed(accounts: Vec<Value>, pattern: &str, listed: &[&str]) -> Rc<AccountManager> {
    let routes = json!([{"name": "route", "match": [pattern], "accounts": listed}]);
    pool_with(json!(accounts), ManagerOptions { routes, ..ManagerOptions::default() })
}

fn chatgpt(name: &str, off: bool) -> Value {
    oauth(name, json!({"provider": "codex", "accountId": format!("acct-{name}"), "disabled": off}))
}

const GPT: Option<&str> = Some("gpt-5.6-sol");

// js: exhausted-message.test.js:104
// js: exhausted-message.test.js:145
#[test]
fn only_the_accounts_a_codex_request_could_use_are_counted() {
    let mut accounts = vec![chatgpt("one", false), chatgpt("two", false)];
    accounts.extend((0..10).map(|i| oauth(&format!("claude-{i}"), json!({}))));
    let pool = routed(accounts, "gpt-*", &["one", "two"]);
    let message = exhausted_message(&candidates(&pool, GPT, Provider::Codex), GPT, 60.0);
    has(&message, &["all 2 accounts"]);
    lacks(&message, &["12 accounts", "disabled"]);

    let off = oauth("claude-1", json!({"disabled": true}));
    let pool = routed(vec![chatgpt("one", false), chatgpt("two", true), off], "gpt-*", &["one", "two"]);
    let message = exhausted_message(&candidates(&pool, GPT, Provider::Codex), GPT, 60.0);
    has(&message, &["all 1 account ", "(1 more disabled)"]);
}

// js: exhausted-message.test.js:115
// js: exhausted-message.test.js:265
#[test]
fn a_routes_list_is_the_pool() {
    let accounts = || ["a", "b", "c"].map(|n| oauth(n, json!({}))).to_vec();
    let pool = routed(accounts(), "*fable*", &["b"]);
    has(&said(&pool, Some("claude-fable-5"), 60.0), &["all 1 account "]);
    has(&said(&pool, Some("claude-opus-5"), 60.0), &["all 3 accounts"]);
    kill(&pool, [0]);
    let message = said(&pool, Some("claude-fable-5"), 60.0);
    has(&message, &["all 1 account "]);
    lacks(&message, &["\"a\"", "re-login", "route"]);
}

// js: exhausted-message.test.js:126
// js: exhausted-message.test.js:138
#[test]
fn nobody_eligible_is_no_exhaustion() {
    let pool = routed(vec![chatgpt("one", false)], "gpt-*", &["one"]);
    let message = said(&pool, GPT, 60.0);
    has(&message, &["no configured account is eligible"]);
    lacks(&message, &["0 account", "resets in"]);

    let pool = with_off(&[], "a");
    pool.add_account(&oauth("b", json!({"disabled": true})));
    let message = said(&pool, None, 60.0);
    has(&message, &["every account eligible for it is disabled (2)"]);
    lacks(&message, &["0 account"]);
}

const FABLE: Option<&str> = Some("claude-fable-5-1");

// js: exhausted-message.test.js:173
#[test]
fn a_dead_login_is_named_apart_from_a_spent_quota() {
    let pool = fleet(&["john", "jpeg340"]);
    spend_week(&pool, 0, TWO_DAYS_AND_A_BIT);
    kill(&pool, [1]);
    let message = said(&pool, FABLE, 60.0);
    has(
        &message,
        &[
            "for claude-fable-5-1: account \"jpeg340\" needs re-login (run: teamrouter login); 1 account is at its quota or rate limit.",
        ],
    );
    lacks(&message, &["all 2 accounts", "\"john\""]);
}

// js: exhausted-message.test.js:184
#[test]
fn the_wait_is_that_of_the_accounts_worth_waiting_for() {
    let pool = with_off(&["john", "jpeg340"], "off");
    spend_week(&pool, 0, TWO_DAYS_AND_A_BIT);
    spend_week(&pool, 1, 5.0 * 60_000.0);
    kill(&pool, [1]);
    let model = Some("claude-opus-5");
    let candidates = candidates(&pool, model, Provider::Anthropic);
    let message = exhausted_message(&candidates, model, retry_wait(&pool, &candidates, model, None).seconds);
    let end = "needs re-login (run: teamrouter login); 1 account is at its quota or rate limit. Quota resets in 2d 3h. (1 more disabled)";
    assert!(message.ends_with(end), "{message}");
}

// js: exhausted-message.test.js:197
// js: exhausted-message.test.js:205
// js: exhausted-message.test.js:216
#[test]
fn dead_logins_promise_no_reset() {
    let pool = fleet(&["a", "b", "c"]);
    kill(&pool, [1]);
    let message = said(&pool, None, 0.0);
    has(&message, &["account \"b\" needs re-login"]);
    assert!(message.ends_with("2 accounts are at their quota or rate limit. Retry shortly."), "{message}");

    let pool = with_off(&["a", "b"], "c");
    kill(&pool, [0, 1]);
    let message = said(&pool, FABLE, 60.0);
    let end = "accounts \"a\", \"b\" need re-login (run: teamrouter login), and no other account is eligible for it. (1 more disabled)";
    assert!(message.ends_with(end), "{message}");
    lacks(&message, &["resets in", "Retry shortly", "quota or rate limit"]);

    let pool = fleet(&["solo"]);
    kill(&pool, [0]);
    let message = said(&pool, None, 60.0);
    has(&message, &[": account \"solo\" needs re-login"]);
    lacks(&message, &["resets in"]);
}

// js: exhausted-message.test.js:225
// js: exhausted-message.test.js:234
#[test]
fn at_most_three_dead_logins_are_named() {
    let pool = fleet(&["a", "b", "c", "d", "e", "spent"]);
    kill(&pool, 0..5);
    let message = said(&pool, None, 60.0);
    has(&message, &["accounts \"a\", \"b\", \"c\" and 2 more need re-login"]);
    lacks(&message, &["\"d\"", "\"e\""]);
    assert!(message.ends_with("; 1 account is at its quota or rate limit. Quota resets in 60s."), "{message}");

    let pool = fleet(&["a", "b", "c"]);
    kill(&pool, 0..3);
    let message = said(&pool, None, 60.0);
    has(&message, &["accounts \"a\", \"b\", \"c\" need re-login"]);
    lacks(&message, &["more need"]);
}

// js: exhausted-message.test.js:245
// js: exhausted-message.test.js:255
#[test]
fn a_denied_organization_is_waited_for_and_not_signed_in_to() {
    let deny = |pool: &AccountManager| {
        pool.mark_entitlement_denied(1, EntitlementRefusal { seconds: Some(300.0), ..Default::default() })
    };
    let pool = fleet(&["a", "b"]);
    deny(&pool);
    let model = Some("claude-opus-5");
    assert_eq!(pool.unavailable_reason(&pool.account(1).unwrap(), model, None), Some("entitlement"));
    let message = said(&pool, model, 60.0);
    lacks(&message, &["re-login", "teamrouter login"]);
    assert!(message.ends_with("all 2 accounts are at their quota or rate limit. Quota resets in 60s."), "{message}");

    let pool = fleet(&["dead", "denied"]);
    kill(&pool, [0]);
    deny(&pool);
    let message = said(&pool, None, 60.0);
    has(&message, &["account \"dead\" needs re-login"]);
    lacks(&message, &["\"denied\""]);
    assert!(message.ends_with("1 account is at its quota or rate limit. Quota resets in 60s."), "{message}");
}

/// The message about accounts as they are, whatever a manager would say of them.
fn about(accounts: &[(&str, AccountStatus, Option<f64>)], model: Option<&str>, retry_after: f64) -> String {
    let list: Vec<Candidate> = accounts
        .iter()
        .map(|(name, status, unreachable_until)| {
            let (status, routing_failed_until) = (*status, *unreachable_until);
            let account = Account { name: (*name).into(), status, routing_failed_until, ..Account::default() };
            Candidate { account: AccountRef::new(account), cordoned: false }
        })
        .collect();
    exhausted_message(&list, model, retry_after)
}

use AccountStatus::{Active, Error as Dead};

// js: exhausted-message.test.js:278
// js: exhausted-message.test.js:286
#[test]
fn plain_records_are_enough_and_a_name_cannot_forge_a_line() {
    let message = about(&[("ev\nil\x1b[2J", Dead, None), ("ok", Active, None)], None, 60.0);
    lacks(&message, &["\n", "\x1b"]);
    has(&message, &["account \"ev il\" needs re-login"]);

    let off = Account { name: "z".into(), disabled: true, status: Dead, ..Account::default() };
    let list = ["x", "y"].map(|name| {
        let status = if name == "x" { Dead } else { Active };
        AccountRef::new(Account { name: name.into(), status, ..Account::default() })
    });
    let list: Vec<Candidate> =
        list.into_iter().chain([AccountRef::new(off)]).map(|account| Candidate { account, cordoned: false }).collect();
    assert_eq!(
        exhausted_message(&list, Some("m"), 90.0),
        "No account can serve this request for m: account \"x\" needs re-login (run: teamrouter login); 1 account is at its quota or rate limit. Quota resets in 90s. (1 more disabled)"
    );
}

// js: exhausted-message.test.js:294
#[test]
fn an_account_whose_proxy_is_down_is_no_spent_quota() {
    let routed = ("routed@example.com", Active, Some(now_ms() + 20_000.0));
    assert_eq!(
        about(&[routed], None, 20.0),
        "No account can serve this request: account \"routed@example.com\" cannot reach its routing proxy (see: teamrouter routing <name>), and no other account is eligible for it."
    );
    assert_eq!(
        about(&[routed, ("full", Active, None)], Some("claude-opus-5"), 300.0),
        "No account can serve this request for claude-opus-5: account \"routed@example.com\" cannot reach its routing proxy (see: teamrouter routing <name>); 1 account is at its quota or rate limit. Quota resets in 5m."
    );
    assert_eq!(
        about(&[("dead", Dead, None), routed], None, 20.0),
        "No account can serve this request: account \"dead\" needs re-login (run: teamrouter login); account \"routed@example.com\" cannot reach its routing proxy (see: teamrouter routing <name>), and no other account is eligible for it."
    );
    has(&about(&[("was", Active, Some(now_ms() - 1.0))], None, 60.0), &["at their quota or rate limit"]);
}

// js: account-cordon.test.js:172
#[test]
fn a_refusal_of_a_pool_out_of_service_names_the_cordon() {
    let cordoned = fleet(&["a0", "a1"]);
    cordoned.set_cordoned(0, true);
    cordoned.set_cordoned(1, true);
    let all = candidates(&cordoned, Some("claude-opus-5"), Provider::Anthropic);
    assert_eq!(
        exhausted_message(&all, Some("claude-opus-5"), 60.0),
        "No account can serve this request for claude-opus-5: every account eligible for it is cordoned (2), and a cordoned account takes no new conversations (teamrouter uncordon <account> puts one back)."
    );
    assert_eq!(exhausted_details(&all, 60.0, None)["error_code"], "no_eligible_account");
    cordoned.set_cordoned(1, false);
    cordoned.set_disabled(1, true);
    has(&said(&cordoned, None, 60.0), &["cordoned (1) or disabled (1)"]);

    let spent = fleet(&["a0", "a1"]);
    spent.account(0).unwrap().update(|a| a.status = AccountStatus::Exhausted);
    spent.set_cordoned(1, true);
    has(&said(&spent, None, 60.0), &["all 1 account (1 cordoned) are at their quota or rate limit"]);

    // The wait is not that of a cordoned account.
    let waiting = fleet(&["a0", "a1"]);
    waiting.mark_rate_limited(0, 10.0);
    waiting.mark_rate_limited(1, 3600.0);
    waiting.set_cordoned(0, true);
    assert!(retry_wait(&waiting, &candidates(&waiting, None, Provider::Anthropic), None, None).seconds > 600.0);
}

// js: account-refusal.test.js:338
#[test]
fn a_refused_account_is_named_apart_from_one_that_needs_a_login() {
    let pool = fleet(&["a", "b"]);
    for (index, code) in [(0, "account_on_hold"), (1, "refresh_rejected")] {
        pool.account(index).unwrap().update(|a| {
            a.status = AccountStatus::Error;
            a.error_reason = Some(crate::account_manager::ErrorReason { code: code.into(), ..Default::default() });
        });
    }
    let message = said(&pool, None, 0.0);
    has(&message, &["account \"a\" was refused by upstream (see: teamrouter status)", "account \"b\" needs re-login"]);
}
