//! Answers that are held, relayed past the limit, or go quiet; clients that leave.

use serde_json::{Value, json};

use super::kit::*;
use crate::env;

const LIMIT: usize = 4096;
const HELD: &str = "TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES";

/// A proxy in front of one backend account whose upstream answers like this.
async fn through_backend(reply: Reply) -> (FakeUpstream, std::rc::Rc<AccountManager>, Proxy) {
    let upstream = FakeUpstream::start(move |_| reply.clone()).await;
    let pool = pool(json!([api_key("backend", json!({"upstream": upstream.url()}))]));
    let proxy = Proxy::start(&pool, "http://127.0.0.1:9", json!({})).await;
    (upstream, pool, proxy)
}

fn octets() -> Reply {
    Reply::chunked(200, &[("content-type", "application/octet-stream")])
}

fn request() -> Value {
    json!({"model": "m", "messages": []})
}

async fn posting(proxy: &Proxy) -> RawClient {
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[("x-api-key", "k"), ("connection", "close")], b"{}").await;
    client
}

// js: sse-parse-bounds.test.js:294
#[tokio::test(flavor = "local")]
async fn an_answer_past_the_limit_is_relayed_as_it_arrives() {
    let _env = env::scoped(&[(HELD, Some("4096"))]);
    let printed = console::capture();
    let has_bytes = Gate::new();
    let (first, last) = ("A".repeat(2 * LIMIT), "Z".repeat(LIMIT));
    let reply = octets().chunk(first).wait(&has_bytes).chunk(last).end();
    let (_upstream, _pool, proxy) = through_backend(reply).await;
    let mut client = posting(&proxy).await;
    let mut got = client.read_until("AAA").await;
    has_bytes.open();
    got.push_str(&String::from_utf8_lossy(&client.read_to_end().await));
    assert_eq!((got.matches('A').count(), got.matches('Z').count()), (2 * LIMIT, LIMIT));
    assert!(got.ends_with("\r\n0\r\n\r\n"), "a whole answer");
    let line = "\"backend\" is larger than 4096 bytes; relaying it as it arrives";
    assert!(printed.text().contains(line), "{}", printed.text());
}

// js: sse-parse-bounds.test.js:333
#[tokio::test(flavor = "local")]
async fn an_upstream_that_fails_past_the_limit_leaves_a_broken_answer() {
    let _env = env::scoped(&[(HELD, Some("4096"))]);
    let (_upstream, _pool, proxy) = through_backend(octets().chunk("a".repeat(2 * LIMIT)).close()).await;
    let response = proxy.post("/v1/messages", &[("x-api-key", "k")], &request()).await;
    assert_eq!((response.status, response.body.len(), response.complete), (200, 2 * LIMIT, false));
}

// js: sse-parse-bounds.test.js:365
#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_a_long_answer_ends_it_upstream() {
    let _env = env::scoped(&[(HELD, Some("4096"))]);
    let (upstream, _pool, proxy) = through_backend(octets().chunk("a".repeat(2 * LIMIT)).stall()).await;
    let activity = proxy.activity();
    let mut client = posting(&proxy).await;
    client.read_until("aaa").await;
    drop(client);
    upstream.all_closed().await;
    assert_eq!(ended(&activity, 1).await.status, Some(499));
}

// js: sse-parse-bounds.test.js:433
#[tokio::test(flavor = "local")]
async fn a_long_answer_is_not_read_for_usage() {
    let _env = env::scoped(&[(HELD, Some("4096"))]);
    let printed = console::capture();
    let line = "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":1000}}\n";
    let body = line.repeat((2 * LIMIT).div_ceil(line.len()));
    let (_upstream, pool, proxy) =
        through_backend(Reply::full(200, &[("content-type", "text/plain")], body.clone())).await;
    let response = proxy.get("/v1/files/file_1/content", &[("x-api-key", "k")]).await;
    assert_eq!(response.text(), body);
    assert!(printed.text().contains("is larger than 4096 bytes; relaying it as it arrives"));
    assert_eq!(account(&pool, 0).borrow().usage.total_output_tokens, 0.0);
}

// js: sse-parse-bounds.test.js:461
#[tokio::test(flavor = "local")]
async fn an_event_stream_is_never_too_large_to_hold() {
    let _env = env::scoped(&[(HELD, Some("16"))]);
    let printed = console::capture();
    let (_upstream, _pool, proxy) = through_backend(Reply::sse().event(&json!({"type": "message_stop"})).end()).await;
    assert_eq!(proxy.post("/v1/messages", &[("x-api-key", "k")], &request()).await.status, 200);
    assert!(!printed.text().contains("; relaying it as it arrives"), "{}", printed.text());
}

const BODY_TIMEOUT: &str = "TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS";
const HEAD_TIMEOUT: &str = "TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS";

/// A head and a few bytes, then nothing.
fn quiet() -> Reply {
    Reply::chunked(200, &[("content-type", "application/json")]).chunk("{\"type\":").stall()
}

// js: upstream-timeout.test.js:375
// js: upstream-timeout.test.js:394
#[tokio::test(flavor = "local")]
async fn a_held_answer_that_goes_quiet_is_cut_at_the_longer_deadline() {
    for (head, idle) in [("150", "300"), ("600", "600")] {
        let _env = env::scoped(&[(BODY_TIMEOUT, Some("300")), (HEAD_TIMEOUT, Some(head))]);
        let _clock = clock_of_timers();
        let printed = console::capture();
        let (upstream, pool, proxy) = through_backend(quiet()).await;
        let activity = proxy.activity();
        let mut client = posting(&proxy).await;
        upstream.received(1).await;
        eventually("the head", || account(&pool, 0).borrow().in_flight == 0).await;
        let (answer, ()) = tokio::join!(client.read_to_end(), pass_time(idle.parse().unwrap()));
        assert!(answer.is_empty(), "closed, without an answer that looks whole");
        ended(&activity, 1).await;
        let line = format!("Upstream error (account \"backend\"): upstream stream idle for {idle}ms");
        assert!(printed.text().contains(&line), "{}", printed.text());
    }
}

/// The bodies that are read for what they say of the account: the sample waits for them without an end.
#[tokio::test(flavor = "local")]
async fn an_error_body_that_goes_quiet_is_acted_on_without_it() {
    let _env = env::scoped(&[
        (BODY_TIMEOUT, Some("300")),
        (HEAD_TIMEOUT, Some("300")),
        ("TEAMCLAUDE_HEADERLESS_429_RETRY_DELAY_MS", Some("0")),
    ]);
    for (status, kind, answered) in
        [(401, "application/json", 502), (401, "text/html", 502), (403, "text/html", 502), (429, "text/html", 429)]
    {
        let _clock = clock_of_timers();
        let reply = Reply::chunked(status, &[("content-type", kind)]).chunk("<ht").stall();
        let (upstream, pool, proxy) = through_backend(reply).await;
        let mut client = posting(&proxy).await;
        upstream.received(1).await;
        eventually("the head", || account(&pool, 0).borrow().in_flight == 0).await;
        let (response, ()) = tokio::join!(client.read_response(), pass_time(301.0));
        assert_eq!(response.unwrap().status, answered, "{status} {kind}");
        upstream.all_closed().await;
    }
}

/// The sample's parser answers for itself. A failure of ours it is not.
#[tokio::test(flavor = "local")]
async fn a_chunked_body_that_makes_no_sense_is_the_clients_mistake() {
    let (upstream, _pool, proxy) = through_backend(ok()).await;
    let activity = proxy.activity();
    let mut client = RawClient::connect(proxy.port).await;
    let head = "POST /v1/messages HTTP/1.1\r\nhost: 127.0.0.1\r\nx-api-key: k\r\ntransfer-encoding: chunked\r\n\r\n";
    client.send(format!("{head}2\r\n{{\"\r\nnot a size\r\n")).await;
    assert_eq!(client.read_response().await.unwrap().status, 400);
    assert_eq!(ended(&activity, 1).await.status, Some(499), "as for a client that leaves in the middle");
    assert!(upstream.requests().is_empty());
}

// ── Clients that leave ───────────────────────────────────────

// js: client-disconnect.test.js:56
#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_in_a_hold_is_not_waited_for() {
    let printed = console::capture();
    let upstream = FakeUpstream::start(|_| ok()).await;
    let pool = pool(json!([api_key("test", json!({}))]));
    // Nobody can serve, and nothing says until when.
    account(&pool, 0).update(|a| a.disabled = true);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}, "holdSeconds": 120})).await;
    let activity = proxy.activity();
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[], b"{}").await;
    eventually("the hold", || printed.text().contains("holding connection")).await;
    assert_eq!(told(&activity, "start").len(), 1);
    drop(client);
    assert_eq!(ended(&activity, 1).await.status, Some(499));
    assert!(upstream.requests().is_empty());
}

// js: client-disconnect.test.js:70
#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_before_the_head_cancels_the_upstream_request() {
    let upstream = FakeUpstream::start(|_| Reply::hang()).await;
    let pool = pool(json!([api_key("test", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let activity = proxy.activity();
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[], b"{}").await;
    upstream.received(1).await;
    drop(client);
    upstream.all_closed().await;
    let end = ended(&activity, 1).await;
    assert_eq!((end.status, end.account.as_deref()), (Some(499), Some("test")));
    assert_eq!(status_of(&pool, 0), AccountStatus::Active);
    assert_eq!(account(&pool, 0).borrow().in_flight, 0);
}

/// Each attempt writes the UUID of its own account into the body as it came, and repairs that.
#[tokio::test(flavor = "local")]
async fn every_attempt_starts_from_the_body_as_it_came() {
    let uuid = |n: u8| format!("{n}{n}{n}{n}{n}{n}{n}{n}-2222-4333-8444-555555555555");
    let upstream = FakeUpstream::start(|req| match token(req).as_str() {
        "t-one" => Reply::json(500, &error("api_error", "x")),
        _ => ok(),
    })
    .await;
    let logins = json!([oauth("one", json!({"accountUuid": uuid(1)})), oauth("two", json!({"accountUuid": uuid(2)}))]);
    let proxy = Proxy::start(&pool(logins), &upstream.url(), json!({})).await;
    let body = |uuid: &str, orphan: &str| {
        let user = crate::js::stringify(&json!({"device_id": "d", "account_uuid": uuid, "session_id": "s"}));
        crate::js::stringify(&json!({"model": "claude-x", "metadata": {"user_id": user}, "messages": ["O", "end"]}))
            .replace("\"O\",", orphan)
    };
    let orphan = r#"{"role":"assistant","content":[{"type":"tool_use","id":"x"}]},"#;
    let answer = proxy.try_send("POST", "/v1/messages", &[], body(&uuid(9), orphan).as_bytes()).await.unwrap();
    assert_eq!(answer.status, 200);
    let sent: Vec<(String, String)> =
        upstream.requests().iter().map(|r| (token(r), String::from_utf8(r.body.to_vec()).unwrap())).collect();
    assert_eq!(sent, [("t-one".into(), body(&uuid(1), "")), ("t-two".into(), body(&uuid(2), ""))]);
    let lengths: Vec<_> = upstream.requests().iter().map(|r| r.header("content-length").unwrap().parse()).collect();
    assert_eq!(lengths, [Ok(sent[0].1.len()), Ok(sent[1].1.len())]);
}
