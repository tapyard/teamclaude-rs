//! The server in this process, in front of a fake upstream.

use serde_json::{Value, json};

use super::*;
use crate::account_manager::ManagerOptions;
use crate::config::live;
use crate::support::{FakeUpstream, Gate, RawClient, Received, Reply, get, post, within};
use crate::upstream_proxy::{ResolvedProxy, set_upstream_proxy};

const KEY: (&str, &str) = ("x-api-key", "k");

/// A listening proxy with one API-key account; its port.
async fn proxy(upstream: &str, change: impl FnOnce(&mut ProxyContext)) -> (Server, u16) {
    set_upstream_proxy(ResolvedProxy::default());
    let config = json!({"proxy": {"apiKey": "k"}, "upstream": upstream});
    let accounts = [json!({"name": "a", "type": "apikey", "apiKey": "sk-a"})];
    let manager = AccountManager::new(&accounts, json!(0.98), ManagerOptions::default());
    let mut context = ProxyContext::new(manager, live(config));
    change(&mut context);
    let server = create_proxy_server(context);
    let port = server.listen(0, "127.0.0.1").await.unwrap().port();
    (server, port)
}

fn message() -> Value {
    json!({"model": "claude-x", "messages": []})
}

#[tokio::test(flavor = "local")]
async fn a_request_goes_out_with_the_accounts_credential_and_without_ours() {
    let upstream =
        FakeUpstream::start(|_| Reply::json_with(200, &[("request-id", "r1"), ("connection", "x")], &json!({"ok": 1})))
            .await;
    let (_server, port) = proxy(&upstream.url(), |_| {}).await;
    let headers = [
        KEY,
        ("authorization", "Bearer client"),
        ("accept-encoding", "gzip"),
        ("x-forwarded-for", "10.0.0.9"),
        ("anthropic-version", "2023-06-01"),
        ("x-request-id", "mine-1"),
    ];
    let response = post(port, "/v1/messages?beta=true", &headers, &message()).await;
    assert_eq!((response.status, response.json()), (200, json!({"ok": 1})));
    assert_eq!(response.header("request-id").as_deref(), Some("r1"));
    assert_eq!(response.header("x-teamclaude-request-id").as_deref(), Some("mine-1"));
    let seen: &Received = &upstream.requests()[0];
    assert_eq!((seen.path.as_str(), seen.json()), ("/v1/messages?beta=true", message()));
    assert_eq!((seen.header("x-api-key"), seen.header("anthropic-version")), (Some("sk-a"), Some("2023-06-01")));
    for gone in ["authorization", "accept-encoding", "x-forwarded-for"] {
        assert_eq!(seen.header(gone), None, "{gone}");
    }
}

#[tokio::test(flavor = "local")]
async fn a_stream_is_relayed_as_it_arrives_and_a_cut_one_stays_cut() {
    let gate = Gate::new();
    let rest = gate.clone();
    let upstream = FakeUpstream::start(move |req| match req.path.as_str() {
        "/v1/cut" => Reply::sse().chunk("event: a\n\n").close(),
        _ => Reply::sse().chunk("event: a\n\n").wait(&rest).chunk("event: b\n\n").end(),
    })
    .await;
    let (_server, port) = proxy(&upstream.url(), |_| {}).await;
    let mut client = RawClient::connect(port).await;
    client.request("POST", "/v1/messages", &[KEY], b"{}").await;
    client.read_until("event: a").await;
    gate.open();
    client.read_until("event: b").await;

    let cut = post(port, "/v1/cut", &[KEY], &message()).await;
    assert_eq!((cut.text().as_str(), cut.complete), ("event: a\n\n", false));
}

#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_ends_the_upstream_request() {
    let upstream = FakeUpstream::start(|_| Reply::hang()).await;
    let (_server, port) = proxy(&upstream.url(), |_| {}).await;
    let mut client = RawClient::connect(port).await;
    client.request("POST", "/v1/messages", &[KEY], b"{}").await;
    upstream.received(1).await;
    drop(client);
    upstream.all_closed().await;
}

#[tokio::test(flavor = "local")]
async fn the_gates_stand_in_front_of_everything() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "")).await;
    let (_server, port) = proxy(&upstream.url(), |context| {
        context.config.borrow_mut()["proxy"]["trustLoopback"] = json!(false);
    })
    .await;
    let refused = post(port, "/v1/messages", &[("x-api-key", "wrong")], &message()).await;
    assert_eq!((refused.status, &refused.json()["error"]["type"]), (401, &json!("authentication_error")));
    assert_eq!(get(port, "/teamclaude/status", &[]).await.status, 401);

    // Admitted for being local only: neither a page of another origin nor a rebound name.
    let (_server, port) = proxy(&upstream.url(), |_| {}).await;
    assert_eq!(get(port, "/teamclaude/status", &[]).await.status, 200);
    for header in [("origin", "https://evil.example"), ("host", "evil.example")] {
        assert_eq!(post(port, "/v1/messages", &[header], &message()).await.status, 403, "{header:?}");
    }
    let csrf = post(port, "/teamrouter/reload", &[KEY, ("origin", "https://evil.example")], &json!({})).await;
    assert_eq!(csrf.status, 403);
    assert!(csrf.text().contains("cross-origin"));
    assert_eq!(post(port, "/v1/../api", &[KEY], &message()).await.status, 400);
    assert!(upstream.requests().is_empty());
}

#[tokio::test(flavor = "local")]
async fn unknown_control_routes_and_the_dashboard_are_a_local_404() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "")).await;
    let (_server, port) = proxy(&upstream.url(), |_| {}).await;
    for path in
        ["/teamclaude/dashboard", "/teamrouter/dashboard", "/teamclaude/x", "/teamrouter", "/%74eamrouter/reload"]
    {
        let response = get(port, path, &[KEY]).await;
        assert_eq!(response.status, 404, "{path}");
        assert_eq!(response.json()["error"], "unknown teamrouter control route (check the path and the method)");
    }
    assert!(upstream.requests().is_empty());
}

#[tokio::test(flavor = "local")]
async fn a_draining_proxy_refuses_new_requests_and_finishes_the_old() {
    let gate = Gate::new();
    let rest = gate.clone();
    let upstream = FakeUpstream::start(move |_| Reply::sse().chunk("a").wait(&rest).chunk("b").end()).await;
    let drain = DrainState::new();
    let shared = drain.clone();
    let (_server, port) = proxy(&upstream.url(), move |context| context.drain = shared).await;
    let mut old = RawClient::connect(port).await;
    old.request("POST", "/v1/messages", &[KEY], b"{}").await;
    upstream.received(1).await;
    drain.start();
    let refused = post(port, "/v1/messages", &[KEY], &message()).await;
    assert_eq!((refused.status, refused.header("retry-after").as_deref()), (503, Some("5")));
    assert_eq!(refused.json()["error"]["details"]["error_code"], "draining");
    assert_eq!(get(port, "/teamclaude/status", &[KEY]).await.json()["drain"]["inFlight"], 1);
    gate.open();
    assert_eq!(old.read_response().await.unwrap().text(), "ab");
    assert!(within("the drain", drain.wait_for_idle(f64::INFINITY)).await);
}

#[tokio::test(flavor = "local")]
async fn an_unreachable_upstream_closes_the_connection_for_the_client_to_retry() {
    let printed = crate::console::capture();
    let dead = crate::support::closed_port().await;
    let (_server, port) = proxy(&format!("http://127.0.0.1:{dead}"), |_| {}).await;
    let mut client = RawClient::connect(port).await;
    client.request("POST", "/v1/messages", &[KEY], b"{}").await;
    assert!(client.read_to_end().await.is_empty());
    let expected = format!("Upstream error (account \"a\"): connect ECONNREFUSED 127.0.0.1:{dead}");
    assert!(printed.text().contains(&expected), "{}", printed.text());
}

// ── Bodies ───────────────────────────────────────────────────

/// The refusal comes while nothing of the body was sent, on each route that reads one.
#[tokio::test(flavor = "local")]
async fn a_body_that_says_it_is_too_large_is_refused_before_it_is_read() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let config = json!({"proxy": {"apiKey": "k", "maxBodyBytes": 100_000}, "upstream": upstream.url()});
    let (_server, port) = proxy(&upstream.url(), |context| context.config = live(config)).await;
    for path in ["/v1/messages", "/v1/oauth/token", "/teamclaude/session-pin"] {
        let mut client = RawClient::connect(port).await;
        client
            .send(format!("POST {path} HTTP/1.1\r\nhost: 127.0.0.1\r\nx-api-key: k\r\ncontent-length: 100001\r\n\r\n"))
            .await;
        let head = client.read_head().await.expect("an answer");
        assert!(head.starts_with("HTTP/1.1 413 "), "{path}: {head}");
        assert!(head.contains("connection: close"), "{path}: {head}");
    }
    assert!(upstream.requests().is_empty());
}

#[tokio::test(flavor = "local")]
async fn large_bodies_take_turns_while_small_ones_pass_and_none_is_refused() {
    let gate = Gate::new();
    let held = gate.clone();
    let upstream = FakeUpstream::start(move |request| {
        if request.header("x-hold").is_none() {
            return Reply::json(200, &json!({}));
        }
        Reply::raw("").wait(&held).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
    })
    .await;
    let mut room = None;
    let (_server, port) = proxy(&upstream.url(), |context| room = Some(context.large_bodies.clone())).await;
    let room = room.unwrap();
    let all = room.free();
    let large = json!({"model": "claude-x", "messages": [], "pad": "x".repeat(9 << 20)});

    // Held while upstream has not answered, given back with the answer.
    let task = tokio::task::spawn_local({
        let large = large.clone();
        async move { post(port, "/v1/messages", &[KEY, ("x-hold", "1")], &large).await.status }
    });
    within("the first upload", upstream.received(1)).await;
    assert_eq!(room.free(), all - 10);
    gate.open();
    assert_eq!(within("the first answer", task).await.unwrap(), 200);
    assert_eq!(room.free(), all);

    // No room left: a small body goes through, a large one waits and then goes in all the same.
    let taken = room.take_all();
    assert_eq!(post(port, "/v1/messages", &[KEY], &message()).await.status, 200);
    let waiting = tokio::task::spawn_local({
        let large = large.clone();
        async move { post(port, "/v1/messages", &[KEY], &large).await.status }
    });
    // Within the minute that nginx gives a server to take the next bytes.
    crate::support::pass_time(44_000.0).await;
    assert_eq!(upstream.requests().len(), 2);
    crate::support::pass_time(2_000.0).await;
    assert_eq!(within("the answer after the wait", waiting).await.unwrap(), 200);

    // Room given back is taken at once.
    let waiting = tokio::task::spawn_local(async move { post(port, "/v1/messages", &[KEY], &large).await.status });
    drop(taken);
    assert_eq!(within("the answer after its turn", waiting).await.unwrap(), 200);
    assert_eq!(room.free(), all);
}

/// An upstream that keeps its answer until the gate opens.
async fn held_upstream(gate: &Gate) -> FakeUpstream {
    let held = gate.clone();
    FakeUpstream::start(move |_| Reply::raw("").wait(&held).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}"))
        .await
}

fn nine_mib() -> Value {
    json!({"model": "claude-x", "messages": [], "pad": "x".repeat(9 << 20)})
}

/// A chunked body may grow to the cap, and that much room is made for it; once it is whole, its size is known.
#[tokio::test(flavor = "local")]
async fn a_chunked_body_gives_back_the_room_it_did_not_need() {
    let gate = Gate::new();
    let upstream = held_upstream(&gate).await;
    let mut room = None;
    let (_server, port) = proxy(&upstream.url(), |context| room = Some(context.large_bodies.clone())).await;
    let room = room.unwrap();
    let all = room.free();
    let mut client = RawClient::connect(port).await;
    client.send("POST /v1/messages HTTP/1.1\r\nhost: x\r\nx-api-key: k\r\ntransfer-encoding: chunked\r\n\r\n").await;
    let body = crate::js::stringify(&nine_mib());
    client.send(format!("{:x}\r\n{body}\r\n", body.len())).await;
    crate::support::eventually("the room for a body of any size", || room.free() == all - 64).await;
    client.send("0\r\n\r\n").await;
    within("the upload", upstream.received(1)).await;
    assert_eq!(room.free(), all - 10);
    gate.open();
    assert_eq!(within("the answer", client.read_response()).await.unwrap().status, 200);
    assert_eq!(room.free(), all);
}

/// The room counts what is held: a body patched for its account shares the bytes of the one that came, a body that was
/// written anew does not.
#[tokio::test(flavor = "local")]
async fn a_copy_of_a_body_takes_room_of_its_own() {
    let uuid = |n: u8| format!("{n}{n}{n}{n}{n}{n}{n}{n}-2222-4333-8444-555555555555");
    let claude = json!({"name": "c", "type": "oauth", "accessToken": "t", "accountUuid": uuid(1)});
    let other = json!({"name": "o", "type": "apikey", "apiKey": "k", "modelMap": {"claude-x": "other"}});
    for (account, held) in [(claude, 10), (other, 20)] {
        let gate = Gate::new();
        let upstream = held_upstream(&gate).await;
        let mut room = None;
        let (_server, port) = proxy(&upstream.url(), |context| {
            context.manager =
                AccountManager::new(std::slice::from_ref(&account), json!(0.98), ManagerOptions::default());
            room = Some(context.large_bodies.clone());
        })
        .await;
        let room = room.unwrap();
        let all = room.free();
        let mut body = nine_mib();
        body["metadata"] = json!({"user_id": crate::js::stringify(&json!({"account_uuid": uuid(2)}))});
        let asking = tokio::task::spawn_local(async move { post(port, "/v1/messages", &[KEY], &body).await.status });
        within("the upload", upstream.received(1)).await;
        assert_eq!(all - room.free(), held, "{account}");
        assert!(crate::js::stringify(&upstream.requests()[0].json()).contains(&uuid(if held == 10 { 1 } else { 2 })));
        gate.open();
        assert_eq!(within("the answer", asking).await.unwrap(), 200);
        assert_eq!(room.free(), all);
    }
}

/// The streams of an HTTP/2 connection share one window, and a body that waits unread would fill it.
#[tokio::test(flavor = "local")]
async fn a_large_body_does_not_hold_up_the_other_requests_of_its_http2_connection() {
    #[derive(Clone)]
    struct Exec;
    impl<F: Future<Output: 'static> + 'static> hyper::rt::Executor<F> for Exec {
        fn execute(&self, future: F) {
            tokio::task::spawn_local(future);
        }
    }
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let mut room = None;
    let (server, _) = proxy(&upstream.url(), |context| room = Some(context.large_bodies.clone())).await;
    let room = room.unwrap();
    let _taken = room.take_all();
    let (near, far) = tokio::io::duplex(64 * 1024);
    let info = crate::transport::SocketInfo { remote_address: Some("127.0.0.1".into()), ..Default::default() };
    server.serve(Box::new(far), info, crate::transport::server::Protocol::Http2);
    let io = hyper_util::rt::TokioIo::new(near);
    let (mut send, connection) = hyper::client::conn::http2::handshake(Exec, io).await.unwrap();
    tokio::task::spawn_local(connection);
    let mut ask = |body: &Value| {
        let request = http::Request::post("http://127.0.0.1/v1/messages").header("x-api-key", "k");
        send.send_request(request.body(crate::js::stringify(body)).unwrap())
    };
    let large = ask(&nine_mib());
    let small = ask(&message());
    let (large, small) = within("both answers", futures_util::future::join(large, small)).await;
    assert_eq!((large.unwrap().status().as_u16(), small.unwrap().status().as_u16()), (200, 200));
    assert_eq!(room.free(), 0);
}
