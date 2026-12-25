//! Message threads: a continue goes to the account that holds the thread, and is refused where none is kept.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;

const SESSION: &str = "0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b";
const URL: &str = "/v1/messages?beta=true";

// ── An upstream that keeps no threads ────────────────────────

fn continuing() -> Value {
    json!({"model": "k3", "thread": {"type": "continue", "previous_message_id": "msg_1"},
        "messages": [{"role": "user", "content": "hi"}]})
}

async fn one_account(own_upstream: bool, config: Value) -> (FakeUpstream, Rc<AccountManager>, Proxy) {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let extra = if own_upstream { json!({"upstream": upstream.url()}) } else { json!({}) };
    let pool = pool(json!([api_key("zen", extra)]));
    let proxy = Proxy::start(&pool, &upstream.url(), config).await;
    (upstream, pool, proxy)
}

// js: message-threads-refusal.test.js:248
// js: message-threads-refusal.test.js:275
#[tokio::test(flavor = "local")]
async fn a_continue_is_answered_here_and_said_once() {
    let printed = console::capture();
    let (upstream, pool, proxy) = one_account(true, json!({"messageThreads": true})).await;
    for _ in 0..3 {
        let response = proxy.post(URL, &[("x-claude-code-session-id", SESSION)], &continuing()).await;
        assert_eq!(response.status, 400);
        assert_eq!(response.json()["error"]["details"]["error_code"], "thread_unsupported_request");
        assert_eq!(response.header("x-should-retry").as_deref(), Some("false"));
    }
    assert!(upstream.requests().is_empty());
    let starved: Vec<u64> = pool.session_tracker.borrow().sessions.values().map(|s| s.starved).collect();
    assert_eq!(starved, [0], "an answered request does not starve");
    let lines: Vec<String> =
        printed.lines().into_iter().filter(|l| l.contains("refusing message-thread continues")).collect();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("zen: ") && lines[0].contains("\"messageThreads\": true on the account"), "{lines:?}");
}

// js: message-threads-refusal.test.js:294
// js: message-threads-refusal.test.js:308
#[tokio::test(flavor = "local")]
async fn a_continue_to_an_upstream_that_keeps_them_goes_out_as_it_came() {
    let (upstream, _pool, proxy) = one_account(false, json!({"messageThreads": true})).await;
    let after_a_tool_call = json!({"model": "k3", "thread": {"type": "continue", "previous_message_id": "msg_1"},
        "messages": [
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "done"}]},
            {"role": "system", "content": [{"type": "text", "text": "a mid-conversation reminder"}]}]});
    for body in [continuing(), after_a_tool_call] {
        assert_eq!(proxy.post(URL, &[], &body).await.status, 200);
        let sent = upstream.requests().pop().unwrap().body;
        assert_eq!(sent, crate::js::stringify(&body));
    }
}

// js: message-threads-refusal.test.js:325
#[tokio::test(flavor = "local")]
async fn a_pool_on_a_third_party_is_told_which_setting_it_wants() {
    let printed = console::capture();
    let (upstream, _pool, proxy) = one_account(false, json!({"messageThreads": false})).await;
    assert_eq!(proxy.post(URL, &[], &continuing()).await.status, 400);
    assert!(upstream.requests().is_empty());
    assert!(printed.text().contains("at the top level of the config"), "{}", printed.text());
}

// ── One that does ────────────────────────────────────────────

/// Answers with `msg_1`, `msg_2`…, and knows a thread only by the key that made it.
async fn keeping(streams: bool) -> FakeUpstream {
    let threads: RefCell<HashMap<String, String>> = RefCell::default();
    let count = std::cell::Cell::new(0);
    FakeUpstream::start(move |req| {
        let (body, key) = (req.json(), token(req));
        let previous = body["thread"]["previous_message_id"].as_str().unwrap_or("");
        if body["thread"]["type"] == "continue" && threads.borrow().get(previous) != Some(&key) {
            let mut unknown = error("not_found_error", "No thread state");
            unknown["error"]["details"] = json!({"error_code": "thread_not_found"});
            return Reply::json(404, &unknown);
        }
        count.set(count.get() + 1);
        let id = format!("msg_{}", count.get());
        if !body["thread"].is_null() {
            threads.borrow_mut().insert(id.clone(), key);
        }
        let message = json!({"id": id, "type": "message", "role": "assistant", "content": [],
            "usage": {"input_tokens": 10, "output_tokens": 1}});
        if !streams {
            return Reply::json(200, &message);
        }
        Reply::sse()
            .event(&json!({"type": "message_start", "message": message}))
            .event(
                &json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
            )
            .event(&json!({"type": "message_stop"}))
            .end()
    })
    .await
}

fn keys(reversed: bool) -> Value {
    let mut accounts: Vec<Value> =
        (0..3).map(|i| api_key(&format!("a{i}"), json!({"id": format!("id-{i}")}))).collect();
    if reversed {
        accounts.reverse();
    }
    json!(accounts)
}

fn distributing(on: bool) -> ManagerOptions {
    ManagerOptions { distribute_sessions: json!(on), ..ManagerOptions::default() }
}

struct Threads {
    upstream: FakeUpstream,
    pool: Rc<AccountManager>,
    proxy: Proxy,
}

impl Threads {
    async fn start(streams: bool, distribute: bool) -> Self {
        let upstream = keeping(streams).await;
        let pool = pool_with(keys(false), distributing(distribute));
        let proxy = Proxy::start(&pool, &upstream.url(), json!({"messageThreads": true})).await;
        Self { upstream, pool, proxy }
    }

    /// The status and the id of the message that answered.
    async fn post(&self, session: &str, fields: Value) -> (u16, String) {
        let body = merged(json!({"model": "claude-opus-5", "system": [{"type": "text", "text": "shared"}]}), fields);
        let headers = [("x-api-key", "k"), ("x-claude-code-session-id", session)];
        let response = self.proxy.post(URL, &headers, &body).await;
        let text = response.text();
        let id = text.split_once("\"id\":\"").map(|(_, rest)| rest.split('"').next().unwrap().to_string());
        (response.status, id.unwrap_or_default())
    }

    async fn create(&self, opening: &str) -> (u16, String) {
        let messages = json!([{"role": "user", "content": opening}]);
        self.post(SESSION, json!({"thread": {"type": "create"}, "messages": messages})).await
    }

    async fn go_on(&self, session: &str, previous: &str) -> (u16, String) {
        let delta = json!([
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]},
            {"role": "system", "content": [{"type": "text", "text": "directive"}]}]);
        let thread = json!({"type": "continue", "previous_message_id": previous});
        self.post(session, json!({"thread": thread, "messages": delta})).await
    }

    fn owner(&self, session: &str, id: &str) -> Option<(String, Option<String>)> {
        self.pool.thread_owner(Some(session), Some(id))
    }

    /// `(client session, conversation)` of each row of the readout.
    fn conversations(&self) -> Vec<(Value, Value)> {
        let status = self.pool.get_status(true);
        let items = status["sessions"]["items"].as_array().unwrap();
        items.iter().map(|i| (i["session"].clone(), i["conversation"].clone())).collect()
    }
}

// js: message-threads-routing.test.js:117
#[tokio::test(flavor = "local")]
async fn a_continue_goes_to_the_account_of_its_thread_also_after_a_restart() {
    for streams in [false, true] {
        let threads = Threads::start(streams, true).await;
        let (status, alpha) = threads.create("task alpha").await;
        assert_eq!((status, threads.create("task beta").await.0), (200, 200));
        let key = seen(&threads.upstream)[0].clone();
        let owner = threads.owner(SESSION, &alpha);
        assert!(owner.is_some());
        let mut previous = alpha;
        for turn in 0..3 {
            let (status, id) = threads.go_on(SESSION, &previous).await;
            assert_eq!((status, seen(&threads.upstream).pop().unwrap()), (200, key.clone()), "turn {turn}");
            previous = id;
        }
        // The saved affinity names accounts, not places.
        let saved = threads.pool.export_affinity_state();
        let fresh = pool_with(keys(true), distributing(true));
        fresh.restore_affinity_state(&saved);
        let Threads { upstream, .. } = threads;
        let proxy = Proxy::start(&fresh, &upstream.url(), json!({"messageThreads": true})).await;
        let threads = Threads { upstream, pool: fresh, proxy };
        let (status, id) = threads.go_on(SESSION, &previous).await;
        assert_eq!((status, seen(&threads.upstream).pop().unwrap()), (200, key));
        assert_eq!(threads.owner(SESSION, &id), owner);
        assert_eq!(threads.owner("other-client", &id), None);
    }
}

// js: message-threads-routing.test.js:147
// js: message-threads-routing.test.js:158
#[tokio::test(flavor = "local")]
async fn the_turns_of_a_thread_are_one_conversation() {
    for distribute in [true, false] {
        let threads = Threads::start(false, distribute).await;
        let (_, mut id) = threads.create("task alpha").await;
        for _ in 0..3 {
            id = threads.go_on(SESSION, &id).await.1;
        }
        assert_eq!(threads.conversations().len(), 1, "{:?}", threads.conversations());
        let delta = threads.upstream.requests()[1].json();
        assert_eq!(delta["messages"][0]["content"][0]["type"], "tool_result");
    }
}

// js: message-threads-routing.test.js:168
// js: message-threads-routing.test.js:179
#[tokio::test(flavor = "local")]
async fn a_continue_that_cannot_be_placed_belongs_to_its_session_alone() {
    let threads = Threads::start(false, true).await;
    threads.go_on(SESSION, "msg_from_before_a_restart").await;
    assert_eq!(threads.conversations(), [(json!(SESSION), Value::Null)]);

    // Another client's message is as unknown.
    let threads = Threads::start(false, true).await;
    let (_, alpha) = threads.create("task alpha").await;
    threads.go_on("another-session", &alpha).await;
    let conversations = threads.conversations();
    assert!(conversations.contains(&(json!("another-session"), Value::Null)), "{conversations:?}");
    assert_eq!(conversations.iter().filter(|(session, _)| session == SESSION).count(), 1);
}
