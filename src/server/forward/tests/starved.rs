//! How many requests in a row a session got nothing for.

use std::cell::Cell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::session_tracker::SessionTracker;

const SID: &str = "sess-starved";
const MESSAGES: &str = "/v1/messages";
const COUNT_TOKENS: &str = "/v1/messages/count_tokens";

/// API keys in front of `reply`, for the session `SID`.
struct Fleet {
    upstream: FakeUpstream,
    pool: Rc<AccountManager>,
    proxy: Proxy,
}

impl Fleet {
    async fn start(accounts: usize, reply: impl Fn(&Received) -> Reply + 'static) -> Self {
        let upstream = FakeUpstream::start(reply).await;
        let pool = pool((0..accounts).map(|i| api_key(&format!("a{i}"), json!({}))).collect());
        let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
        Self { upstream, pool, proxy }
    }

    async fn post(&self, times: usize, path: &str) {
        let body = crate::js::stringify(&json!({"model": "claude-opus-5", "messages": []}));
        let headers = [("content-type", "application/json"), ("x-claude-code-session-id", SID)];
        for _ in 0..times {
            self.proxy.try_send("POST", path, &headers, body.as_bytes()).await;
        }
    }

    fn starved(&self) -> u64 {
        starved(&self.pool, SID)
    }

    /// The row of the session in the readout.
    fn row(&self) -> Value {
        let stats = self.pool.session_tracker.borrow_mut().stats(now_ms(), true);
        stats["items"].as_array().unwrap().iter().find(|row| row["id"] == SID).unwrap().clone()
    }
}

fn boom() -> Reply {
    Reply::json(500, &json!({"error": "boom"}))
}

/// Two 500s, then `then`.
async fn primed(then: Reply) -> Fleet {
    let count = Cell::new(0);
    let fleet = Fleet::start(1, move |_| {
        count.set(count.get() + 1);
        if count.get() <= 2 { boom() } else { then.clone() }
    })
    .await;
    fleet.post(2, MESSAGES).await;
    assert_eq!(fleet.starved(), 2);
    fleet
}

// js: session-starved.test.js:94
#[tokio::test(flavor = "local")]
async fn a_token_count_neither_starves_nor_rescues() {
    let failing = Rc::new(Cell::new(false));
    let fails = failing.clone();
    let fleet = Fleet::start(1, move |req| {
        if req.path.contains("count_tokens") {
            Reply::json(200, &json!({"input_tokens": 42}))
        } else if fails.get() {
            boom()
        } else {
            ok()
        }
    })
    .await;
    fleet.post(6, COUNT_TOKENS).await;
    assert_eq!(fleet.starved(), 0);
    failing.set(true);
    for _ in 0..6 {
        fleet.post(1, COUNT_TOKENS).await;
        fleet.post(1, MESSAGES).await;
    }
    assert_eq!(fleet.starved(), 6);
}

// js: session-starved.test.js:123
// js: session-starved.test.js:147
#[tokio::test(flavor = "local")]
async fn an_answer_ends_the_count_an_error_about_the_request_and_one_without_usage_too() {
    let invalid = json!({"type": "error", "error": {"type": "invalid_request_error"}});
    for reply in [Reply::json(400, &invalid), ok()] {
        let fleet = primed(reply).await;
        fleet.post(6, MESSAGES).await;
        assert_eq!(fleet.starved(), 0);
        assert_eq!(fleet.row()["tokens"], json!({}), "that no usage was reported is another question");
    }
}

// js: session-starved.test.js:140
// js: session-starved.test.js:178
// js: session-starved.test.js:184
#[tokio::test(flavor = "local")]
async fn a_client_that_gets_nothing_starves_once_per_request() {
    // A 401 is about a credential the client never sees.
    let rejected = json!({"type": "error", "error": {"type": "authentication_error"}});
    let fleet = Fleet::start(1, move |_| Reply::json(401, &rejected)).await;
    fleet.post(3, MESSAGES).await;
    assert_eq!(fleet.starved(), 3);

    let fleet = Fleet::start(2, |_| boom()).await;
    fleet.post(3, MESSAGES).await;
    assert_eq!(fleet.starved(), 3);
    assert!(fleet.row()["requests"].as_f64().unwrap() > 3.0, "attempts are counted apart");

    let fleet = Fleet::start(2, |_| ok()).await;
    fleet.pool.set_disabled(0, true);
    fleet.pool.set_disabled(1, true);
    fleet.post(3, MESSAGES).await;
    assert_eq!((fleet.starved(), fleet.row()["requests"].as_f64()), (3, Some(0.0)));
    assert!(fleet.upstream.requests().is_empty());
}

fn begun() -> Reply {
    Reply::sse().event(&json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}))
}

// js: session-starved.test.js:164
#[tokio::test(flavor = "local")]
async fn a_stream_that_dies_starves_though_it_reported_usage() {
    let fleet = Fleet::start(1, |_| begun().close()).await;
    let activity = fleet.proxy.activity();
    fleet.post(3, MESSAGES).await;
    ended(&activity, 3).await;
    assert_eq!(fleet.starved(), 3);
    let row = fleet.row();
    let reports: f64 = row["tokens"].as_object().unwrap().values().map(|t| t["reports"].as_f64().unwrap()).sum();
    assert_eq!(reports, 3.0);
}

// js: session-starved.test.js:195
#[tokio::test(flavor = "local")]
async fn a_client_that_walks_away_neither_starves_nor_was_answered() {
    let fleet = Fleet::start(1, |_| begun().stall()).await;
    starve(&fleet.pool, SID);
    starve(&fleet.pool, SID);
    let activity = fleet.proxy.activity();
    for n in 1..=3 {
        let mut client = RawClient::connect(fleet.proxy.port).await;
        client.request("POST", MESSAGES, &[("x-claude-code-session-id", SID)], b"{\"model\":\"claude-opus-5\"}").await;
        client.read_until("message_start").await;
        drop(client);
        ended(&activity, n).await;
    }
    assert_eq!(fleet.starved(), 2);
}

// js: session-starved.test.js:236
#[test]
fn the_maximum_of_the_pool_is_that_of_the_sessions_still_trying() {
    let mut tracker = SessionTracker::new();
    let now = 1_000_000.0;
    for _ in 0..4 {
        tracker.begin_request(SID, now, None);
        tracker.record_outcome(SID, false, now);
        tracker.end_request(SID, now);
    }
    assert_eq!(tracker.stats(now, false)["starvedMax"].as_f64(), Some(4.0));
    assert_eq!(tracker.stats(now + 5.0 * 60_000.0, false)["starvedMax"].as_f64(), Some(0.0));
}

// js: session-starved.test.js:253
#[test]
fn an_outcome_told_early_leaves_an_open_request_open() {
    let pool = pool(json!([api_key("a0", json!({}))]));
    let session = || {
        let tracker = pool.session_tracker.borrow();
        let session = &tracker.sessions[SID];
        (session.in_flight, session.starved)
    };
    pool.begin_session(Some(SID), None);
    pool.record_outcome(Some(SID), Some(false));
    assert_eq!(session(), (1, 1));
    pool.record_outcome(Some(SID), None);
    assert_eq!(session(), (1, 1));
    pool.end_session(Some(SID), Some(true));
    assert_eq!(session(), (0, 0));
}
