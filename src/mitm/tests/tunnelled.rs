//! Requests over HTTP/2 inside a tunnel (`mitm-integration.test.js`, `mitm-pin.test.js`): what the forwarding path does
//! for any client, it does there too.

use super::*;
use crate::server::ActivityInfo;
use crate::support::{Received, eventually};
use crate::usage::db::{StoreOptions, open_usage_store};
use crate::usage::limits::WeeklyLimiter;

fn token(name: &str, token: &str, more: Value) -> Value {
    let mut account = json!({"name": name, "type": "oauth", "accessToken": token, "refreshToken": "r",
        "expiresAt": crate::clock::now_ms() + 3_600_000.0});
    account.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    account
}

/// The scene of `terminating`, whose context can be changed before the server is built.
async fn with_context(
    upstream: &FakeUpstream,
    accounts: Value,
    extra: Value,
    change: impl FnOnce(&mut ProxyContext),
) -> Terminating {
    let scene = scene(&["localhost"]);
    let ca = chain(&["localhost", "api.anthropic.com", CHATGPT, TEST_HOST]);
    store(&scene.home, &ca);
    let mut config = json!({"upstream": format!("http://localhost:{}", upstream.port), "accounts": accounts});
    config.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let rig = crate::server::test_rig::rig_with(accounts, config, ManagerOptions::default(), change).await;
    Terminating { rig, ca, target: format!("localhost:{}", upstream.port), scene }
}

impl Terminating {
    async fn ask(
        &self,
        pin: Option<&str>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, http::HeaderMap, String) {
        let tunnel = self.open(&["h2"], pin).await;
        ask_h2(tunnel, method, path, headers, body).await
    }

    async fn message(&self, pin: Option<&str>) -> (u16, http::HeaderMap, String) {
        let headers = [("authorization", "Bearer FAKE"), ("content-type", "application/json")];
        self.ask(pin, "POST", "/v1/messages", &headers, r#"{"model":"x"}"#).await
    }
}

fn header<'a>(headers: &'a http::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).map(|v| v.to_str().unwrap())
}

const OWN_UUID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

// js: mitm-integration.test.js:160
// js: mitm-integration.test.js:357
#[tokio::test(flavor = "local")]
async fn the_accounts_credential_and_uuid_go_out_and_its_quota_is_read() {
    let upstream = FakeUpstream::start(|req| {
        let saw = |name: &str| req.header(name).unwrap_or("none").to_string();
        let (auth, key, kind) = (saw("authorization"), saw("x-api-key"), saw("content-type"));
        let headers = [
            ("x-saw-auth", auth.as_str()),
            ("x-saw-xkey", key.as_str()),
            ("x-saw-ct", kind.as_str()),
            ("anthropic-ratelimit-unified-5h-utilization", "0.7"),
            ("content-type", "text/plain"),
        ];
        Reply::full(200, &headers, "upstream-ok")
    })
    .await;
    let account = token("acct@x", "REAL-TOKEN", json!({"accountUuid": OWN_UUID}));
    let t = terminating(&upstream, json!([account]), json!({})).await;
    let user = json!({"account_uuid": "11111111-2222-3333-4444-555555555555"}).to_string();
    let body = json!({"model": "x", "metadata": {"user_id": user}}).to_string();
    let headers = [("authorization", "Bearer FAKE"), ("x-api-key", "sk-fake"), ("content-type", "application/json")];
    let (status, seen, text) = t.ask(None, "POST", "/v1/messages", &headers, &body).await;
    assert_eq!((status, text.as_str()), (200, "upstream-ok"));
    assert_eq!(header(&seen, "x-saw-auth"), Some("Bearer REAL-TOKEN"));
    assert_eq!((header(&seen, "x-saw-xkey"), header(&seen, "x-saw-ct")), (Some("none"), Some("application/json")));
    assert_eq!(t.rig.manager.list()[0].borrow().quota.unified_5h, Some(0.7));
    let sent = upstream.requests()[0].json();
    let user = js::parse(sent["metadata"]["user_id"].as_str().unwrap()).unwrap();
    assert_eq!(user["account_uuid"], OWN_UUID);
}

// js: mitm-integration.test.js:280
#[tokio::test(flavor = "local")]
async fn an_answer_with_http2_settings_is_relayed_without_them_on_every_path() {
    let upstream = FakeUpstream::start(|req| {
        if req.path == "/api/profile-required" && req.header("authorization") != Some("Bearer client-own-token") {
            let details =
                json!({"error_code": "oauth_scope_insufficient", "required_scopes": ["user:profile"], "match": "any"});
            let message = "OAuth token does not meet scope requirement user:profile";
            let error = json!({"type": "permission_error", "message": message, "details": details});
            return Reply::json(403, &json!({"type": "error", "error": error}));
        }
        let path = req.path.clone();
        let headers = [("http2-settings", "AAMAAABkAAQAoAAAAAIAAAAA"), ("x-saw-path", path.as_str())];
        Reply::json_with(200, &headers, &json!({"ok": true}))
    })
    .await;
    let t = terminating(&upstream, json!([token("acct@x", "REAL-TOKEN", json!({}))]), json!({})).await;
    for (method, path) in [
        ("POST", "/v1/messages"),
        ("POST", "/v1/oauth/token"),
        ("GET", "/api/oauth/profile"),
        ("GET", "/api/profile-required"),
    ] {
        let headers = [("content-type", "application/json"), ("authorization", "Bearer client-own-token")];
        let body = if method == "POST" { r#"{"model":"x","messages":[]}"# } else { "" };
        let (status, seen, text) = t.ask(None, method, path, &headers, body).await;
        assert_eq!((status, text.as_str(), header(&seen, "x-saw-path")), (200, r#"{"ok":true}"#, Some(path)));
        assert_eq!(header(&seen, "http2-settings"), None, "{path}");
    }
    // The pooled token first, then the client's own.
    let auth = |r: &Received| r.header("authorization").unwrap().to_string();
    let scoped: Vec<String> = upstream.requests()[3..].iter().map(auth).collect();
    assert_eq!(scoped, ["Bearer REAL-TOKEN", "Bearer client-own-token"]);
}

// js: mitm-integration.test.js:384
#[tokio::test(flavor = "local")]
async fn a_spent_account_hands_the_request_to_the_next_unseen() {
    let upstream = FakeUpstream::start(|req| {
        let auth = req.header("authorization").unwrap().to_string();
        if auth == "Bearer TOK-A" {
            let reset = js::to_string((crate::clock::now_ms() / 1000.0).floor() + 3600.0);
            let headers = [
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-7d-status", "rejected"),
                ("anthropic-ratelimit-unified-7d-utilization", "1.0"),
                ("anthropic-ratelimit-unified-7d-reset", reset.as_str()),
                ("retry-after", "3600"),
            ];
            return Reply::json_with(429, &headers, &json!({"type": "error", "error": {"type": "rate_limit_error"}}));
        }
        Reply::full(200, &[("content-type", "text/plain")], "served-by-B")
    })
    .await;
    let accounts = json!([token("A", "TOK-A", json!({})), token("B", "TOK-B", json!({}))]);
    let t = terminating(&upstream, accounts, json!({})).await;
    let (status, _, text) = t.message(None).await;
    assert_eq!((status, text.as_str()), (200, "served-by-B"));
    let seen: Vec<_> = upstream.requests().iter().map(|r| r.header("authorization").unwrap().to_string()).collect();
    assert_eq!(seen, ["Bearer TOK-A", "Bearer TOK-B"]);
    assert_eq!(t.rig.manager.list()[0].borrow().status, crate::account_manager::AccountStatus::Throttled);
}

// js: mitm-integration.test.js:426
// js: mitm-integration.test.js:462
#[tokio::test(flavor = "local")]
async fn the_activity_hooks_and_the_request_log_see_it() {
    let upstream = FakeUpstream::start(|_| Reply::full(201, &[("content-type", "text/plain")], "ok")).await;
    let logs = crate::support::TempDir::new();
    let accounts = json!([token("acct@x", "REAL-TOKEN", json!({}))]);
    let t = terminating(&upstream, accounts, json!({"logDir": logs.path()})).await;
    type Event = (&'static str, u64, ActivityInfo);
    let events: Rc<RefCell<Vec<Event>>> = Rc::default();
    let into = |kind: &'static str| {
        let events = events.clone();
        Rc::new(move |id: u64, info: &ActivityInfo| events.borrow_mut().push((kind, id, info.clone())))
    };
    t.rig.hooks.on_request_start.set(into("start"));
    t.rig.hooks.on_request_routed.set(into("routed"));
    t.rig.hooks.on_request_end.set(into("end"));
    assert_eq!(t.message(None).await.0, 201);
    eventually("the request ends", || events.borrow().iter().any(|e| e.0 == "end")).await;
    let events = events.borrow().clone();
    let of = |kind: &str| events.iter().find(|e| e.0 == kind).map(|e| (e.1, e.2.clone())).unwrap();
    let ((id, start), (_, routed), (ended, end)) = (of("start"), of("routed"), of("end"));
    assert_eq!((start.method.as_deref(), start.path.as_deref()), (Some("POST"), Some("/v1/messages")));
    assert_eq!((routed.account.as_deref(), ended), (Some("acct@x"), id));
    assert_eq!((end.status, end.model.as_deref()), (Some(201), Some("x")));

    let read = || {
        let file = std::fs::read_dir(logs.path())
            .unwrap()
            .flatten()
            .find(|f| f.path().extension().is_some_and(|e| e == "log"));
        file.map(|f| std::fs::read_to_string(f.path()).unwrap()).unwrap_or_default()
    };
    eventually("the answer is in the log", || read().contains("RESPONSE 201")).await;
    assert!(read().contains("=== REQUEST (account: acct@x,"), "{}", read());
}

/// One stream over HTTP/2 whose client can leave: the connection, and the answer under way.
async fn begin(
    t: &Terminating,
) -> (
    hyper::client::conn::http2::SendRequest<String>,
    tokio::task::JoinHandle<Option<http::Response<hyper::body::Incoming>>>,
) {
    #[derive(Clone)]
    struct Exec;
    impl<F: Future<Output: 'static> + 'static> hyper::rt::Executor<F> for Exec {
        fn execute(&self, future: F) {
            tokio::task::spawn_local(future);
        }
    }
    let io = hyper_util::rt::TokioIo::new(t.open(&["h2"], None).await);
    let (mut send, connection) = hyper::client::conn::http2::handshake(Exec, io).await.unwrap();
    tokio::task::spawn_local(async move {
        let _ = connection.await;
    });
    let body = json!({"model": "claude-opus-5", "messages": [], "stream": true}).to_string();
    let request = http::Request::builder().method("POST").uri("https://localhost/v1/messages");
    let request = request.header("content-type", "application/json").body(body).unwrap();
    let answer = send.send_request(request);
    (send, tokio::task::spawn_local(async move { answer.await.ok() }))
}

/// A request on the same connection, answered by the proxy itself: when it is, the proxy has read all sent before it.
async fn overtake(send: &mut hyper::client::conn::http2::SendRequest<String>) {
    let request = http::Request::builder().uri("https://localhost/v1/../x").body(String::new()).unwrap();
    within("the proxy reads the cancel", send.send_request(request)).await.unwrap();
}

// js: mitm-integration.test.js:541
#[tokio::test(flavor = "local")]
async fn a_client_that_cancels_spends_no_further_account() {
    let gone = Gate::new();
    let release = gone.clone();
    let upstream = FakeUpstream::start(move |_| {
        Reply::raw("").wait(&release).then_raw(
            "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 1\r\n\
             anthropic-ratelimit-unified-7d-status: rejected\r\ncontent-length: 2\r\n\r\n{}",
        )
    })
    .await;
    let accounts: Value = ["a", "b", "c", "d"].iter().map(|n| token(n, &format!("t-{n}"), json!({}))).collect();
    let t = terminating(&upstream, accounts, json!({})).await;
    let ended = Gate::new();
    let end = ended.clone();
    t.rig.hooks.on_request_end.set(Rc::new(move |_, info: &ActivityInfo| {
        if info.path.as_deref() == Some("/v1/messages") {
            end.open();
        }
    }));
    let (mut send, answer) = begin(&t).await;
    upstream.received(1).await;
    assert!(!ended.is_open());
    answer.abort();
    let _ = answer.await;
    overtake(&mut send).await;
    gone.open();
    within("the request ends", ended.opened()).await;
    assert_eq!(upstream.requests().len(), 1, "every further account is quota for a client that is gone");
}

/// Each stream of the connection is a request of its own.
#[tokio::test(flavor = "local")]
async fn a_request_past_the_size_limit_ends_its_own_stream_only() {
    let more = Gate::new();
    let rest = more.clone();
    let upstream = FakeUpstream::start(move |_| {
        let event = |n: u32| json!({"type": "ping", "n": n});
        Reply::sse().event(&event(0)).wait(&rest).event(&event(1)).end()
    })
    .await;
    let limit = json!({"proxy": {"maxBodyBytes": 1000}});
    let t = terminating(&upstream, json!([token("a", "t", json!({}))]), limit).await;
    let (mut send, answer) = begin(&t).await;
    let mut body = within("the answer", answer).await.unwrap().unwrap().into_body();
    let mut frame = async || {
        let next = std::future::poll_fn(|cx| http_body::Body::poll_frame(std::pin::Pin::new(&mut body), cx));
        within("the stream beside it", next).await.map(|f| f.unwrap().into_data().unwrap())
    };
    assert!(frame().await.unwrap().ends_with(b"\"n\":0}\n\n"));

    let large = http::Request::builder().method("POST").uri("https://localhost/v1/messages");
    // More than the windows let through at once: the client is still sending when it is refused.
    let refused = within("the refusal", send.send_request(large.body("x".repeat(1 << 20)).unwrap())).await.unwrap();
    assert_eq!(refused.status(), 413);
    // A connection that is cut has a moment to send what was written before.
    tokio::task::yield_now().await;
    crate::support::pass_time(1000.0).await;

    more.open();
    assert!(frame().await.unwrap().ends_with(b"\"n\":1}\n\n"));
    // To its end, which a frame without bytes may say.
    while let Some(last) = frame().await {
        assert!(last.is_empty());
    }
    overtake(&mut send).await;
    assert_eq!(upstream.requests().len(), 1);
}

// js: mitm-integration.test.js:755
// js: mitm-integration.test.js:860
#[tokio::test(flavor = "local")]
async fn a_stream_the_client_cancels_ends_the_request_and_the_read_upstream() {
    let left = Gate::new();
    let rest = left.clone();
    let event = |n: u32| json!({"type": "ping", "n": n});
    let upstream = FakeUpstream::start(move |_| {
        // Further events wait for a client that has left; without the cancel upstream this would never end.
        Reply::sse().event(&event(0)).wait(&rest).event(&event(1)).event(&event(2)).stall()
    })
    .await;
    let t = terminating(&upstream, json!([token("a", "t", json!({}))]), json!({})).await;
    let ends: Calls = Calls::default();
    let log = ends.clone();
    t.rig.hooks.on_request_end.set(Rc::new(move |_, info: &ActivityInfo| {
        if info.path.as_deref() == Some("/v1/messages") {
            log.push(info.status.unwrap_or(0));
        }
    }));
    let (mut send, answer) = begin(&t).await;
    let mut body = within("the answer", answer).await.unwrap().unwrap().into_body();
    let frame = std::future::poll_fn(|cx| http_body::Body::poll_frame(std::pin::Pin::new(&mut body), cx));
    let first = within("the first event", frame).await.unwrap().unwrap().into_data().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("\"n\":0"));
    assert_eq!(ends.len(), 0, "cancelled in the middle");
    drop(body);
    overtake(&mut send).await;
    within("the read upstream is given up", upstream.all_closed()).await;
    left.open();
    eventually("the request ends", || ends.len() > 0).await;
    assert_eq!(ends.all(), [json!(499)]);
}

// js: mitm-integration.test.js:930
#[tokio::test(flavor = "local")]
async fn a_request_in_a_tunnel_is_one_row_of_the_usage_history() {
    let usage = json!({"model": "served-model", "usage": {"input_tokens": 3, "output_tokens": 5}});
    let upstream = FakeUpstream::start(move |_| Reply::json(200, &usage)).await;
    let dir = crate::support::TempDir::new();
    let history = open_usage_store(StoreOptions { path: dir.join("usage.db"), ..StoreOptions::default() });
    let kept = history.clone();
    let accounts = json!([token("acct@x", "REAL-TOKEN", json!({}))]);
    let t = with_context(&upstream, accounts, json!({}), |context| context.usage_store = kept).await;
    assert_eq!(t.message(None).await.0, 200);
    let rows = || {
        let sql = "SELECT dc.label, da.label, dm.label, u.status, u.input, u.output FROM usage u
            JOIN dim dc ON dc.id = u.caller_id AND dc.kind = 'caller'
            JOIN dim da ON da.id = u.account_id AND da.kind = 'account'
            JOIN dim dm ON dm.id = u.model_id AND dm.kind = 'model'";
        let db = history.db.borrow();
        let mut query = db.as_ref().unwrap().prepare(sql).unwrap();
        let read = |r: &rusqlite::Row| {
            Ok(json!([
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?
            ]))
        };
        query.query_map([], read).unwrap().map(Result::unwrap).collect::<Vec<Value>>()
    };
    eventually("the row is written", || !rows().is_empty()).await;
    // The model asked for, not the one the answer names.
    assert_eq!(rows(), [json!(["(open)", "acct@x", "x", 200, 3, 5])]);
}

// js: mitm-integration.test.js:978
#[tokio::test(flavor = "local")]
async fn a_client_key_over_its_weekly_limit_is_refused_in_a_tunnel() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "{}")).await;
    let mut limiter = WeeklyLimiter::new();
    limiter.book("agent", 10_000.0, crate::clock::now_ms());
    let keys = json!({"apiKey": "tc-shared", "clientKeys": [{"name": "agent", "key": "tc-agent", "weeklyUsd": 0.01}]});
    let accounts = json!([token("acct@x", "REAL-TOKEN", json!({}))]);
    let change = |context: &mut ProxyContext| context.limiter = Rc::new(RefCell::new(limiter));
    let t = with_context(&upstream, accounts, json!({"proxy": keys}), change).await;
    let key = format!("Basic {}", base64(":tc-agent"));
    let (status, _, text) = t.message(Some(&key)).await;
    assert_eq!(status, 403);
    let error = js::parse(&text).unwrap();
    assert!(error["error"]["message"].as_str().unwrap().contains("weekly spending limit of $0.01 reached"), "{text}");
    assert!(upstream.requests().is_empty());
}

// js: mitm-pin.test.js:148
// js: mitm-pin.test.js:193
#[tokio::test(flavor = "local")]
async fn each_tunnel_is_served_by_the_account_it_is_pinned_to() {
    let upstream = FakeUpstream::start(|req| {
        let auth = req.header("authorization").unwrap_or("none").to_string();
        Reply::full(200, &[("x-saw-auth", auth.as_str())], "")
    })
    .await;
    let accounts = json!([token("first", "TOKEN-A", json!({})), token("second", "TOKEN-B", json!({}))]);
    let t = terminating(&upstream, accounts, json!({})).await;
    let (first, second) = (pin("first"), pin("second"));
    // The second is not what the rotation would pick, and both tunnels are open at once.
    let (a, b) = tokio::join!(t.message(Some(&first)), t.message(Some(&second)));
    assert_eq!(header(&a.1, "x-saw-auth"), Some("Bearer TOKEN-A"));
    assert_eq!(header(&b.1, "x-saw-auth"), Some("Bearer TOKEN-B"));
}

// js: mitm-pin.test.js:237
#[tokio::test(flavor = "local")]
async fn a_tunnel_pinned_to_a_list_moves_on_from_an_account_that_cannot_pay() {
    let upstream = FakeUpstream::start(|req| {
        let key = req.header("x-api-key").unwrap_or("none").to_string();
        if key == "KEY-a" {
            let error = json!({"type": "billing_error", "message": "Billing is unavailable."});
            return Reply::json(400, &json!({"type": "error", "error": error}));
        }
        Reply::full(200, &[("x-saw-key", key.as_str())], "")
    })
    .await;
    let credit =
        |name: &str| json!({"name": name, "type": "apikey", "apiKey": format!("KEY-{name}"), "disabled": true});
    let accounts = json!([token("plan", "TOKEN-P", json!({})), credit("a"), credit("b")]);
    let t = terminating(&upstream, accounts, json!({})).await;
    let (status, seen, _) = t.message(Some(&pin("a,b"))).await;
    assert_eq!((status, header(&seen, "x-saw-key")), (200, Some("KEY-b")));
    let keys: Vec<_> = upstream.requests().iter().map(|r| r.header("x-api-key").unwrap().to_string()).collect();
    assert_eq!(keys, ["KEY-a", "KEY-b"]);
}
