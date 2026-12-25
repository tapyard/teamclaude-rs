//! Rollover routing over real requests: a roll that moved the traffic is spent only by a request that was served where
//! it went, whatever else is in flight.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::json;

use super::kit::*;
use crate::account_manager::tests::set_quota;

const WEEK: f64 = 7.0 * 24.0 * HOUR;
const OPUS: &str = "claude-opus-5";
const HAIKU: &str = "claude-haiku-4-5";

/// Both ways traffic can rest: on the shared cursor, and on a session's pin.
const PATHS: [(bool, Option<&str>); 2] = [(false, None), (true, Some("s1"))];

struct Fleet {
    pool: Rc<AccountManager>,
    proxy: Proxy,
    upstream: FakeUpstream,
}

fn refuses() -> Reply {
    Reply::json(403, &error("permission_error", "no"))
}

fn unauthorized() -> Reply {
    Reply::json(401, &json!({"type": "error", "error": {"type": "authentication_error"}}))
}

fn serves(name: &str) -> Reply {
    Reply::json(200, &json!({"account": name}))
}

/// Hold a reply back until the gate opens.
fn held(gate: &Gate, status: &str, body: &str) -> Reply {
    Reply::raw("").wait(gate).then_raw(format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    ))
}

type Renew = fn(&str) -> Result<Tokens, Error>;

/// `t-<name>` again for `r-<name>`.
fn renews(token: &str) -> Result<Tokens, Error> {
    Ok(tokens(&format!("t-{}", &token[2..]), token))
}

impl Fleet {
    /// The accounts' weeks reset 10, 20, 30… hours from now; `reply` gets the account and may touch the pool.
    async fn start(
        names: &[&str],
        distribute: bool,
        renew: Option<Renew>,
        reply: impl Fn(&str, &AccountManager) -> Reply + 'static,
    ) -> Self {
        let entries = names.iter().map(|n| oauth(n, json!({"refreshToken": format!("r-{n}")}))).collect();
        let options = ManagerOptions {
            distribute_sessions: json!(distribute),
            expiry_routing: json!({"enabled": true, "preempt": true}),
            refresh_fn: renew.and_then(refreshing),
            ..ManagerOptions::default()
        };
        let pool = pool_with(entries, options);
        for (i, account) in pool.list().iter().enumerate() {
            let reset = now_ms() + (10.0 + i as f64 * 10.0) * HOUR;
            set_quota(account, json!({"unified5h": 0.1, "unified7d": 0.4, "unified7dReset": reset}));
            account.update(|a| a.probing = false);
        }
        pool.select_active_account();
        let manager = pool.clone();
        let upstream = FakeUpstream::start(move |req| reply(token(req).trim_start_matches("t-"), &manager)).await;
        let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": null})).await;
        Self { pool, proxy, upstream }
    }

    async fn request(&self, prefix: &str, session: Option<&str>, model: &str) -> String {
        let headers: Vec<(&str, &str)> = session.map(|s| ("x-claude-code-session-id", s)).into_iter().collect();
        let body = json!({"model": model, "messages": []});
        let response = self.proxy.post(&format!("{prefix}/v1/messages"), &headers, &body).await;
        response.json()["account"].as_str().unwrap_or("nobody").to_string()
    }

    /// The account that served a request.
    async fn send(&self, session: Option<&str>) -> String {
        self.request("", session, OPUS).await
    }

    fn roll(&self, index: i64) {
        account(&self.pool, index).update(|a| *a.quota.unified_7d_reset.as_mut().unwrap() += WEEK);
    }
}

// js: expiry-rollover-server.test.js:189
#[tokio::test(flavor = "local")]
async fn a_request_that_came_in_during_the_move_cannot_spend_its_roll() {
    for (distribute, session) in PATHS {
        let release = Gate::new();
        let (gate, refused) = (release.clone(), Cell::new(false));
        let fleet = Fleet::start(&["a", "b"], distribute, None, move |name, _| {
            if name == "b" && !refused.replace(true) { held(&gate, "403", "{}") } else { serves(name) }
        })
        .await;
        assert_eq!(fleet.send(session).await, "a");
        fleet.roll(0);
        let sibling = async {
            fleet.upstream.received(2).await;
            assert_eq!(fleet.send(session).await, "b");
            release.open();
        };
        let (preempted, ()) = tokio::join!(fleet.send(session), sibling);
        assert_eq!(preempted, "a", "refused by b, back on a");
        assert_eq!(fleet.send(session).await, "b", "the roll is still owed");
    }
}

// js: expiry-rollover-server.test.js:230
#[tokio::test(flavor = "local")]
async fn a_chain_through_two_accounts_still_owes_its_roll() {
    for (distribute, session) in PATHS {
        let refused = RefCell::new(Vec::new());
        let fleet = Fleet::start(&["a", "b", "c"], distribute, None, move |name, _| {
            if name == "a" || refused.borrow().contains(&name.to_string()) {
                return serves(name);
            }
            refused.borrow_mut().push(name.to_string());
            refuses()
        })
        .await;
        assert_eq!(fleet.send(session).await, "a");
        fleet.roll(0);
        assert_eq!(fleet.send(session).await, "a", "through b and c and back");
        assert_eq!(seen(&fleet.upstream), ["t-a", "t-b", "t-c", "t-a"]);
        assert_ne!(fleet.send(session).await, "a");
    }
}

// js: expiry-rollover-server.test.js:268
// js: expiry-rollover-server.test.js:301
#[tokio::test(flavor = "local")]
async fn a_retry_on_the_same_account_moves_nothing_and_reads_it() {
    for (distribute, session) in PATHS {
        for rolls_meanwhile in [false, true] {
            let rejected = Cell::new(false);
            let fleet = Fleet::start(&["a", "b"], distribute, Some(renews), move |name, pool| {
                if name != "b" || rejected.replace(true) {
                    return serves(name);
                }
                if rolls_meanwhile {
                    // Nothing has read b yet, so this is no roll to answer.
                    account(pool, 1).update(|a| *a.quota.unified_7d_reset.as_mut().unwrap() += WEEK);
                }
                unauthorized()
            })
            .await;
            assert_eq!(fleet.send(session).await, "a");
            fleet.roll(0);
            assert_eq!(fleet.send(session).await, "b");
            assert_eq!(seen(&fleet.upstream), ["t-a", "t-b", "t-b"], "one 401 and one renewal");
            assert_eq!(fleet.send(session).await, "b");
            fleet.roll(1);
            assert_ne!(fleet.send(session).await, "b", "b was read, so its next roll counts");
        }
    }
}

// js: expiry-rollover-server.test.js:344
#[tokio::test(flavor = "local")]
async fn a_chain_answers_the_roll_that_started_it() {
    for (distribute, session) in PATHS {
        let done = RefCell::new(Vec::new());
        let fleet = Fleet::start(&["a", "b", "c", "d"], distribute, None, move |name, pool| {
            if !matches!(name, "b" | "c") || done.borrow().contains(&name.to_string()) {
                return serves(name);
            }
            done.borrow_mut().push(name.to_string());
            if name == "c" {
                return refuses();
            }
            account(pool, 1).update(|a| a.quota.unified_7d_reset = Some(now_ms() + 400.0 * HOUR));
            Reply::json_with(429, &[("retry-after", "1")], &error("rate_limit_error", "slow down"))
        })
        .await;
        assert_eq!(fleet.send(session).await, "a");
        account(&fleet.pool, 0).update(|a| a.quota.unified_7d_reset = Some(now_ms() + 500.0 * HOUR));
        assert_ne!(fleet.send(session).await, "a");
        assert!(seen(&fleet.upstream).contains(&"t-b".to_string()));
        assert_ne!(fleet.send(session).await, "a");
        fleet.roll(1);
        assert_ne!(fleet.send(session).await, "b");
    }
}

// js: expiry-rollover-server.test.js:399
#[tokio::test(flavor = "local")]
async fn an_account_that_serves_none_of_its_arrivals_leaves_the_roll_owed() {
    for (distribute, session) in PATHS {
        let release = Gate::new();
        let (gate, attempts) = (release.clone(), Cell::new(0));
        let fleet = Fleet::start(&["a", "b"], distribute, None, move |name, _| {
            if name != "b" || attempts.get() == 3 {
                return serves(name);
            }
            attempts.set(attempts.get() + 1);
            held(&gate, "403", "{}")
        })
        .await;
        assert_eq!(fleet.send(session).await, "a");
        fleet.roll(0);
        let after = async |n| {
            fleet.upstream.received(n).await;
            fleet.send(session).await
        };
        let opening = async {
            fleet.upstream.received(4).await;
            release.open();
        };
        let (one, two, three, ()) = tokio::join!(fleet.send(session), after(2), after(3), opening);
        assert_eq!([one, two, three], ["a", "a", "a"]);
        assert_eq!(fleet.send(session).await, "b");
    }
}

// js: expiry-rollover-server.test.js:440
#[tokio::test(flavor = "local")]
async fn a_retry_that_rests_without_being_served_confirms_nothing() {
    for (distribute, session) in PATHS {
        let hits = Rc::new(Cell::new(0));
        let count = hits.clone();
        let fleet = Fleet::start(&["a", "b"], distribute, Some(renews), move |name, _| {
            if name != "b" {
                return serves(name);
            }
            count.set(count.get() + 1);
            match count.get() {
                1 | 3 => unauthorized(),
                4 => refuses(),
                _ => serves(name),
            }
        })
        .await;
        // The second 401 comes right after the first renewal and is renewed all the same.
        account(&fleet.pool, 1).update(|a| a.last_refresh_at = None);
        assert_eq!(fleet.send(session).await, "a");
        fleet.roll(0);
        assert_eq!(fleet.send(session).await, "b");
        assert_eq!(fleet.send(session).await, "a");
        assert_eq!(hits.get(), 4);
        assert_eq!(fleet.send(session).await, "b");
    }
}

// js: expiry-rollover-server.test.js:477
#[tokio::test(flavor = "local")]
async fn only_a_request_that_selected_its_account_confirms_a_stay() {
    for (distribute, session) in PATHS {
        for pinned in [true, false] {
            let release = Gate::new();
            let (gate, attempts) = (release.clone(), Cell::new(0));
            let fleet = Fleet::start(&["a", "b"], distribute, None, move |name, _| {
                if name != "b" || attempts.get() == 2 {
                    return serves(name);
                }
                attempts.set(attempts.get() + 1);
                held(&gate, "403", "{}")
            })
            .await;
            assert_eq!(fleet.send(session).await, "a");
            fleet.roll(0);
            let second = async {
                fleet.upstream.received(2).await;
                fleet.send(session).await
            };
            let third = async {
                fleet.upstream.received(3).await;
                let prefix = if pinned { "/tc-acct/b" } else { "" };
                assert_eq!(fleet.request(prefix, session, OPUS).await, "b");
                release.open();
            };
            let (first, second, ()) = tokio::join!(fleet.send(session), second, third);
            assert_eq!((first.as_str(), second.as_str()), ("a", "a"));
            let a = account(&fleet.pool, 0);
            let owed = match session {
                Some(session) => fleet.pool.pin_rolled_over(session, &a, Some(OPUS)),
                None => fleet.pool.current_rolled_over(&a, Some(OPUS)),
            };
            assert_eq!(owed, pinned, "a pin consults no reading");
            assert_eq!(fleet.send(session).await, if pinned { "b" } else { "a" });
        }
    }
}

// js: expiry-rollover-server.test.js:532
#[tokio::test(flavor = "local")]
async fn falling_back_onto_a_rolled_scoped_window_still_finds_the_roll() {
    let release = Gate::new();
    let (gate, refused) = (release.clone(), Cell::new(false));
    let fleet = Fleet::start(&["a", "b", "c"], false, None, move |name, _| {
        if name == "b" && !refused.replace(true) { held(&gate, "403", "{}") } else { serves(name) }
    })
    .await;
    let pool = &fleet.pool;
    let a = account(pool, 0);
    set_quota(&a, json!({"scopedWeekly": {"opus": {"utilization": 0.9, "resetAt": now_ms() + 15.0 * HOUR}}}));
    assert!(pool.set_current_account(0));
    assert_eq!(fleet.request("", None, HAIKU).await, "a");
    assert_eq!(pool.governing_window(&a, Some(OPUS)).window, "scoped:opus");
    let reading = || pool.current_obs.borrow().as_ref().unwrap().borrow().clone();
    let read_on_a = reading().windows;
    a.update(|a| *a.quota.scoped_weekly["opus"].reset_at.as_mut().unwrap() += WEEK);
    let sibling = async {
        fleet.upstream.received(2).await;
        for index in [1, 2] {
            set_quota(&account(pool, index), json!({"unified7d": 0.99}));
        }
        fleet.roll(0);
        assert_eq!(fleet.request("", None, HAIKU).await, "a");
        release.open();
    };
    tokio::join!(fleet.send(None), sibling);
    assert_eq!((reading().idx, reading().windows), (Some(0), read_on_a));
    assert!(pool.current_rolled_over(&a, Some(OPUS)));
}

// js: expiry-rollover-server.test.js:607
#[tokio::test(flavor = "local")]
async fn a_probe_reads_the_account_it_moves_to() {
    let fleet = Fleet::start(&["a", "b"], false, None, |name, _| serves(name)).await;
    assert_eq!(fleet.send(None).await, "a");
    set_quota(&account(&fleet.pool, 0), json!({"unified7d": 0.99}));
    set_quota(&account(&fleet.pool, 1), json!({"unified7d": 0.985}));
    assert_eq!(fleet.send(None).await, "b", "the pool is past its threshold");
    for index in [0, 1] {
        set_quota(&account(&fleet.pool, index), json!({"unified7d": 0.4}));
    }
    fleet.roll(1);
    assert_ne!(fleet.send(None).await, "b");
}

// js: expiry-rollover-server.test.js:637
#[tokio::test(flavor = "local")]
async fn a_roll_nobody_watched_for_is_not_owed() {
    let fleet = Fleet::start(&["a", "b"], false, None, |name, _| serves(name)).await;
    fleet.pool.set_expiry_routing(&json!({"enabled": false}));
    assert_eq!(fleet.send(None).await, "a");
    fleet.roll(0);
    assert_eq!(fleet.send(None).await, "a");
    fleet.pool.set_expiry_routing(&json!({"enabled": true, "preempt": true}));
    assert_eq!(fleet.send(None).await, "a");
    fleet.roll(0);
    assert_ne!(fleet.send(None).await, "a");
}

// js: expiry-rollover-server.test.js:668
#[tokio::test(flavor = "local")]
async fn with_the_feature_off_nothing_is_written_down() {
    let fleet = Fleet::start(&["a", "b"], true, None, |name, _| serves(name)).await;
    let session = Some("s1");
    fleet.pool.set_expiry_routing(&json!({"enabled": false}));
    assert_eq!(fleet.send(session).await, "a");
    fleet.roll(0);
    let (one, two, three) = tokio::join!(fleet.send(session), fleet.send(session), fleet.send(session));
    assert_eq!([one, two, three], ["a", "a", "a"]);
    assert_eq!(fleet.send(session).await, "a");
    assert!(!seen(&fleet.upstream).contains(&"t-b".to_string()));
    assert!(fleet.pool.current_obs.borrow().is_none());
    let refs = fleet.pool.session_tracker.borrow_mut().refs_for("s1", "unified7d", false, now_ms());
    assert!(refs.is_none());
    assert_eq!(fleet.pool.observed_generation(session, Some(OPUS)), None);
}

// js: expiry-reclaim.test.js:396
#[tokio::test(flavor = "local")]
async fn a_pin_is_never_reclaimed() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &message())).await;
    let reclaim = json!({"enabled": true, "tolerance": 1.5, "reclaimHours": 6});
    let keyed = |name: &str| api_key(name, json!({"orgUuid": "org-one"}));
    let pool = pool_with(
        json!([keyed("p"), keyed("a")]),
        ManagerOptions { distribute_sessions: json!(true), expiry_routing: reclaim, ..ManagerOptions::default() },
    );
    set_quota(&account(&pool, 0), json!({"unified7d": 0.5, "unified7dReset": now_ms() + 100.0 * HOUR}));
    set_quota(&account(&pool, 1), json!({"unified7d": 0.2, "unified7dReset": now_ms() + 3.0 * HOUR}));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let session = "3f2a1b9c-0000-4000-8000-0000000006a3";
    let headers = [("x-api-key", "k"), ("x-claude-code-session-id", session)];
    let body = json!({"model": OPUS, "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
    pool.session_pins.borrow_mut().set(session, Some("p"), now_ms());
    for _ in 0..3 {
        proxy.post("/v1/messages", &headers, &body).await;
    }
    pool.session_pins.borrow_mut().set(session, None, now_ms());
    for _ in 0..3 {
        proxy.post("/tc-acct/p/v1/messages", &headers, &body).await;
    }
    assert_eq!(seen(&upstream), ["sk-p"; 6]);
    for _ in 0..2 {
        proxy.post("/v1/messages", &headers, &body).await;
    }
    assert_eq!(seen(&upstream)[6..], ["sk-a", "sk-a"], "without a pin the conversation is reclaimed");
}
