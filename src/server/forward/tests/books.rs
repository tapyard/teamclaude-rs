//! What a request is entered as: the spend of a client key and its limit, the usage per key and per label, the row of
//! the activity log.

use std::cell::{Cell, RefCell};
use std::process::{Command, Stdio};
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::client_usage::{ClientUsageTracker, UsageDimensionTracker};
use crate::usage::db::{Store, StoreOptions, open_usage_store};

const SONNET: &str = "claude-sonnet-5-5";

// ── The weekly limit of a key ────────────────────────────────

/// Every reply costs $0.007 at the price of Sonnet.
struct Limited {
    upstream: FakeUpstream,
    proxy: Proxy,
}

impl Limited {
    async fn start(client_keys: Value) -> Self {
        Self::of(client_keys, json!({}), false, None).await
    }

    /// `remapped`: the account's `modelMap` is emptied while the reply runs.
    async fn of(client_keys: Value, account: Value, remapped: bool, store: Option<Rc<Store>>) -> Self {
        let pool = pool(json!([api_key("acct", account)]));
        let running = pool.clone();
        let upstream = FakeUpstream::start(move |_| {
            if remapped {
                running.list()[0].update(|a| a.model_map = json!({}));
            }
            let usage = json!({"input_tokens": 1000, "output_tokens": 500});
            Reply::json(200, &json!({"type": "message", "model": SONNET, "usage": usage}))
        })
        .await;
        let config = json!({"proxy": {"apiKey": "tc-shared", "clientKeys": client_keys}});
        let proxy = Proxy::with(&pool, &upstream.url(), config, |c| {
            if let Some(store) = store {
                c.usage_store = store;
            }
        })
        .await;
        Self { upstream, proxy }
    }

    async fn call(&self, key: &str) -> RawResponse {
        self.proxy.post("/v1/messages", &[("x-api-key", key)], &json!({"model": SONNET, "messages": []})).await
    }

    async fn statuses(&self, key: &str, times: usize) -> Vec<u16> {
        let mut statuses = Vec::new();
        for _ in 0..times {
            statuses.push(self.call(key).await.status);
        }
        statuses
    }
}

fn agent(weekly_usd: Value) -> Value {
    json!({"name": "agent", "key": "tc-agent", "weeklyUsd": weekly_usd})
}

fn unlimited_agent() -> Value {
    json!({"name": "agent", "key": "tc-agent"})
}

// js: usage-weekly-limit-server.test.js:67
// js: usage-weekly-limit-server.test.js:81
#[tokio::test(flavor = "local")]
async fn a_key_is_served_until_its_replies_reach_the_figure() {
    let laptop = json!({"name": "laptop", "key": "tc-laptop"});
    let limited = Limited::start(json!([agent(json!(0.01)), laptop])).await;
    assert_eq!(limited.statuses("tc-agent", 2).await, [200, 200], "under the figure at each admission");
    let refused = limited.call("tc-agent").await;
    assert_eq!((refused.status, &refused.json()["error"]["type"]), (403, &json!("permission_error")));
    let message = refused.json()["error"]["message"].as_str().unwrap().to_string();
    let when = message.strip_prefix("weekly spending limit of $0.01 reached (spent $0.01); it resets at ").unwrap();
    assert!(when.len() == 24 && when.ends_with("T00:00:00.000Z"), "{message}");
    assert_eq!(limited.upstream.requests().len(), 2, "it is refused before any account");
    for unlimited in ["tc-laptop", "tc-shared"] {
        assert_eq!(limited.statuses(unlimited, 3).await, [200; 3]);
    }
}

// js: usage-weekly-limit-server.test.js:90
#[tokio::test(flavor = "local")]
async fn a_key_whose_figure_cannot_be_read_is_refused() {
    let limited = Limited::start(json!([agent(json!("200"))])).await;
    let refused = limited.call("tc-agent").await;
    assert_eq!(refused.status, 403);
    assert!(refused.text().contains("not a number"), "{}", refused.text());
    assert!(limited.upstream.requests().is_empty());
}

// js: usage-weekly-limit-server.test.js:110
#[tokio::test(flavor = "local")]
async fn a_new_figure_applies_at_once_to_the_week_already_spent() {
    let limited = Limited::start(json!([unlimited_agent()])).await;
    let edit = |keys: Value| limited.proxy.config.borrow_mut()["proxy"]["clientKeys"] = keys;
    assert_eq!(limited.statuses("tc-agent", 2).await, [200, 200]);
    edit(json!([agent(json!(0.01))]));
    assert_eq!(limited.call("tc-agent").await.status, 403);
    edit(json!([unlimited_agent()]));
    assert_eq!(limited.call("tc-agent").await.status, 200);
}

// js: usage-weekly-limit-server.test.js:122
// js: usage-weekly-limit-server.test.js:130
#[tokio::test(flavor = "local")]
async fn a_reply_costs_what_the_model_it_was_sent_as_costs() {
    for remapped in [false, true] {
        let mapped = json!({"modelMap": {SONNET: "claude-opus-4-1"}});
        // As Opus 4.1 one reply is $0.0525.
        let limited = Limited::of(json!([agent(json!(0.05))]), mapped, remapped, None).await;
        assert_eq!(limited.statuses("tc-agent", 2).await, [200, 403], "{remapped}");
        assert_eq!(limited.upstream.requests().len(), 1);
    }
}

// js: usage-weekly-limit-server.test.js:139
#[tokio::test(flavor = "local")]
async fn the_history_keeps_the_cost_and_the_refusal() {
    let store = open_usage_store(StoreOptions { path: ":memory:".into(), ..StoreOptions::default() });
    let limited = Limited::of(json!([agent(json!(0.01))]), json!({}), false, Some(store.clone())).await;
    let activity = limited.proxy.activity();
    limited.statuses("tc-agent", 3).await;
    limited.call("tc-shared").await;
    ended(&activity, 4).await;
    let rows: Vec<(i64, i64, i64)> = store
        .with_db(|db| {
            let mut query = db.prepare("SELECT status, cost_micro, capped FROM usage ORDER BY rowid").unwrap();
            let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            Ok(rows.map(Result::unwrap).collect())
        })
        .unwrap();
    assert_eq!(rows, [(200, 7000, 0), (200, 7000, 0), (403, 0, 1), (200, 0, 0)]);
}

// ── Usage per key and per label ──────────────────────────────

fn keyed() -> Value {
    json!({"apiKey": "shared-key",
        "clientKeys": [{"name": "alice", "key": "alice-key"}, {"name": "bob", "key": "bob-key"}]})
}

async fn using() -> FakeUpstream {
    FakeUpstream::start(|req| {
        if req.path == "/stream" {
            let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 100}}});
            let delta = json!({"type": "message_delta", "usage": {"output_tokens": 40}});
            return Reply::sse().event(&start).event(&delta).end();
        }
        Reply::json(200, &json!({"ok": true, "usage": {"input_tokens": 7, "output_tokens": 3}}))
    })
    .await
}

// js: client-usage.test.js:148
// js: client-usage.test.js:177
#[tokio::test(flavor = "local")]
async fn tokens_are_booked_to_the_key_that_authenticated() {
    let upstream = using().await;
    let pool = pool(json!([api_key("acct", json!({}))]));
    let tracker = Rc::new(RefCell::new(ClientUsageTracker::default()));
    let shared = tracker.clone();
    let proxy = Proxy::with(&pool, &upstream.url(), json!({"proxy": keyed()}), |c| c.client_usage = Some(shared)).await;
    let activity = proxy.activity();
    let body = json!({"model": "x", "messages": []});
    // A wrong key passes from this machine, and is nobody's.
    for (path, key) in [
        ("/v1/messages", Some("alice-key")),
        ("/stream", Some("alice-key")),
        ("/v1/messages", Some("shared-key")),
        ("/v1/messages", Some("wrong-key")),
        ("/v1/messages", None),
    ] {
        let headers: Vec<(&str, &str)> = key.map(|key| ("x-api-key", key)).into_iter().collect();
        assert_eq!(proxy.post(path, &headers, &body).await.status, 200);
    }
    ended(&activity, 5).await;
    let booked = tracker.borrow_mut().export();
    assert_eq!(booked.as_object().unwrap().keys().collect::<Vec<_>>(), ["alice"]);
    let alice = |field: &str| booked["alice"][field].as_f64().unwrap();
    assert_eq!((alice("requests"), alice("inputTokens"), alice("outputTokens")), (2.0, 107.0, 43.0));
    let usage = account(&pool, 0).borrow().usage.clone();
    assert_eq!((usage.total_input_tokens, usage.total_output_tokens), (128.0, 52.0));
}

// js: client-usage.test.js:339
#[tokio::test(flavor = "local")]
async fn a_label_is_booked_here_and_not_sent_on() {
    let upstream = using().await;
    let pool = pool(json!([api_key("acct", json!({}))]));
    let tracker = Rc::new(RefCell::new(UsageDimensionTracker::default()));
    let shared = tracker.clone();
    let labels = json!({"usageDimensions": [{"name": "project", "header": "x-teamclaude-project"}]});
    let config = json!({"proxy": merged(keyed(), labels)});
    let proxy = Proxy::with(&pool, &upstream.url(), config, |c| c.dimension_usage = Some(shared)).await;
    let activity = proxy.activity();
    let headers = [("x-teamclaude-project", "skaile-dev"), ("x-teamclaude-other", "kept")];
    proxy.post("/v1/messages", &headers, &json!({"model": "x", "messages": []})).await;
    ended(&activity, 1).await;
    assert_eq!(tracker.borrow_mut().export()["project"]["skaile-dev"]["inputTokens"].as_f64(), Some(7.0));
    let sent = &upstream.requests()[0];
    assert_eq!((sent.header("x-teamclaude-project"), sent.header("x-teamclaude-other")), (None, Some("kept")));
}

// ── The row of the activity log ──────────────────────────────

const NOWHERE: &str = "http://127.0.0.1:1";

async fn one_key(upstream: &str, config: Value) -> Proxy {
    Proxy::start(&pool(json!([api_key("alice@example.com", json!({}))])), upstream, config).await
}

/// Counts the statuses its rows ended with, each end failing after that.
fn failing_ends(proxy: &Proxy, failures: usize) -> Rc<RefCell<Vec<Option<u16>>>> {
    let ends = Rc::new(RefCell::new(Vec::new()));
    let log = ends.clone();
    proxy.hooks.on_request_end.set(Rc::new(move |_, info| {
        log.borrow_mut().push(info.status);
        assert!(log.borrow().len() > failures, "the activity pane failed");
    }));
    ends
}

// js: activity-entries.test.js:82
#[tokio::test(flavor = "local")]
async fn a_request_cut_off_in_its_body_closes_its_row() {
    let _printed = console::capture();
    let proxy = one_key(NOWHERE, json!({"proxy": {}})).await;
    let activity = proxy.activity();
    let mut client = RawClient::connect(proxy.port).await;
    client.send("POST /v1/messages HTTP/1.1\r\nhost: x\r\ncontent-length: 100\r\n\r\n{\"model\":\"claude-").await;
    eventually("the row", || told(&activity, "start").len() == 1).await;
    drop(client);
    assert_eq!(ended(&activity, 1).await.status, Some(499));
    let ids: Vec<(&str, u64)> = activity.borrow().iter().map(|(kind, id, _)| (*kind, *id)).collect();
    assert_eq!(ids, [("start", ids[0].1), ("end", ids[0].1)]);
}

// js: activity-entries.test.js:111
#[tokio::test(flavor = "local")]
async fn a_row_whose_start_failed_half_way_is_closed_with_the_clients_status() {
    let _printed = console::capture();
    let proxy = one_key(NOWHERE, json!({"proxy": {}})).await;
    let open = Rc::new(RefCell::new(Vec::new()));
    let (opened, closed) = (open.clone(), open.clone());
    proxy.hooks.on_request_start.set(Rc::new(move |id, _| {
        opened.borrow_mut().push((id, None));
        panic!("the row was drawn, the rest was not");
    }));
    proxy.hooks.on_request_end.set(Rc::new(move |id, info| closed.borrow_mut().push((id, info.status))));
    assert_eq!(proxy.ask("claude-opus-5").await.status, 502);
    let rows = open.borrow();
    assert_eq!((rows.len(), rows[1]), (2, (rows[0].0, Some(502))));
}

// js: activity-entries.test.js:140
// js: activity-entries.test.js:327
#[tokio::test(flavor = "local")]
async fn an_end_that_fails_is_not_told_twice() {
    let _printed = console::capture();
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let served = one_key(&upstream.url(), json!({"proxy": {}})).await;
    let ends = failing_ends(&served, 1);
    assert_eq!(served.ask("claude-opus-5").await.status, 200);
    eventually("the end", || !ends.borrow().is_empty()).await;
    // The next request is past whatever the first one still had to do.
    served.ask("claude-opus-5").await;
    eventually("the second end", || ends.borrow().len() >= 2).await;
    assert_eq!(*ends.borrow(), [Some(200), Some(200)]);

    let blocked = one_key(NOWHERE, json!({"proxy": {}, "blockedModels": ["*fable*"]})).await;
    let ends = failing_ends(&blocked, 1);
    assert_eq!(blocked.ask("claude-fable-5").await.status, 400);
    assert_eq!(*ends.borrow(), [Some(400)]);
}

// js: activity-entries.test.js:169
#[tokio::test(flavor = "local")]
async fn hooks_that_always_fail_cost_the_client_nothing() {
    let _printed = console::capture();
    let proxy = one_key(NOWHERE, json!({"proxy": {}})).await;
    let ends = Rc::new(Cell::new(0));
    let count = ends.clone();
    proxy.hooks.on_request_start.set(Rc::new(|_, _| panic!("on open")));
    proxy.hooks.on_request_end.set(Rc::new(move |_, _| {
        count.set(count.get() + 1);
        panic!("on close");
    }));
    for n in 1..=2 {
        assert_eq!(proxy.ask("claude-opus-5").await.status, 502, "and the server goes on");
        assert_eq!(ends.get(), n);
    }
}

/// Set for a child process of `a_console_that_fails_costs_the_client_nothing`.
const CHILD: &str = "TC_FAILING_CONSOLE";

/// Runs in the child only, since it takes the standard error away from under the test.
#[tokio::test(flavor = "local")]
async fn failing_console_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let proxy = one_key(NOWHERE, json!({"proxy": {}})).await;
    let open = Rc::new(Cell::new(0));
    let (opened, closed) = (open.clone(), open.clone());
    proxy.hooks.on_request_start.set(Rc::new(move |_, _| {
        opened.set(opened.get() + 1);
        panic!("TUI render failed");
    }));
    proxy.hooks.on_request_end.set(Rc::new(move |_, _| {
        closed.set(closed.get() - 1);
        panic!("TUI render failed");
    }));
    let _console = on_line(|_| panic!("TUI render failed"));
    let status = proxy.ask("claude-opus-5").await.status;
    assert_eq!((status, open.get()), (502, 0));
    proxy.hooks.get_status_extra.set(Rc::new(|| panic!("the status hook failed")));
    assert_eq!(proxy.get("/teamclaude/status", &[]).await.status, 502);
}

// js: activity-entries.test.js:284
// js: activity-entries.test.js:301
// js: activity-entries.test.js:314
#[test]
fn a_console_that_fails_costs_the_client_nothing() {
    let child = || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "server::forward::tests::books::failing_console_child", "--nocapture"]);
        command.env(CHILD, "1").stdout(Stdio::null()).stderr(Stdio::piped());
        command.spawn().unwrap()
    };
    let output = child().wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    let control = "[TeamRouter] Unhandled error: the status hook failed";
    for line in [
        "[TeamRouter] Unhandled error: the handler",
        "[TeamRouter] activity hook failed while closing a request",
        control,
    ] {
        assert!(said.contains(line), "no {line:?} in: {said}");
    }
    // Nor does a standard error that nobody reads.
    let mut deaf = child();
    drop(deaf.stderr.take());
    assert!(deaf.wait().unwrap().success());
}
