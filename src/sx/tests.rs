use std::cell::RefCell;

use super::*;
use crate::support::{ConnectProxy, FakeUpstream, Received, Reply, within};
use crate::transport::fetch::override_fetch;
use crate::upstream_fetch::{UpstreamOptions, upstream_fetch};
use crate::x509::{CertChain, generate_cert_chain};

fn localhost_chain() -> CertChain {
    generate_cert_chain(&["localhost".to_string()]).unwrap()
}

fn port_of_proxy(proxy: &ConnectProxy, credentials: Option<(&str, &str)>) -> SxProxy {
    SxProxy {
        host: "127.0.0.1".into(),
        port: proxy.port(),
        username: credentials.map(|c| c.0.into()),
        password: credentials.map(|c| c.1.into()),
        port_id: Value::Null,
    }
}

fn silent() -> SxManager {
    SxManager::new(|_| {})
}

// js: sx.test.js:44
#[tokio::test(flavor = "local")]
async fn the_tunnel_carries_end_to_end_tls_through_the_proxy() {
    let chain = localhost_chain();
    let upstream =
        FakeUpstream::start_tls(&chain.leaf_cert_pem, &chain.leaf_key_pem, |_| Reply::json(200, &json!({"ok": true})))
            .await;
    let proxy = ConnectProxy::with_auth(Some("user:pass")).await;
    let options = TlsOptions { ca: Some(chain.ca_cert_pem) };
    let target = port_of_proxy(&proxy, Some(("user", "pass")));
    let mut tls = tunnel_tls(&target, "localhost", upstream.port, &options).await.unwrap();
    tls.write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n").await.unwrap();
    let mut seen = Vec::new();
    while !seen.ends_with(b"{\"ok\":true}") {
        assert!(tls.read_buf(&mut seen).await.unwrap() > 0);
    }
    assert_eq!(proxy.targets(), [format!("localhost:{}", upstream.port)]);
    assert_eq!(proxy.auth().as_deref(), Some("user:pass"));
    assert_eq!(upstream.server_names(), [Some("localhost".to_string())]);
}

// js: sx.test.js:79
#[tokio::test(flavor = "local")]
async fn a_connect_answered_with_anything_but_200_is_refused() {
    let proxy = ConnectProxy::with_auth(Some("user:pass")).await;
    let err = connect_through_proxy(&ConnectTunnel {
        proxy_host: "127.0.0.1".into(),
        proxy_port: proxy.port(),
        auth: Some("user:WRONG".into()),
        target_host: "localhost".into(),
        target_port: 9,
        timeout_ms: 5000.0,
        label: "sx.org proxy".into(),
    })
    .await
    .err()
    .unwrap();
    assert_eq!(err.message, "sx.org proxy refused CONNECT: HTTP/1.1 407 Proxy Authentication Required");
}

#[tokio::test(flavor = "local")]
async fn a_proxy_that_hangs_up_or_stays_silent_is_an_error() {
    let tunnel = |port, timeout_ms| ConnectTunnel {
        proxy_host: "127.0.0.1".into(),
        proxy_port: port,
        auth: None,
        target_host: "x".into(),
        target_port: 1,
        timeout_ms,
        label: "p".into(),
    };
    let quitter = FakeUpstream::start(|_| Reply::default().close()).await;
    let err = within("the hang-up", connect_through_proxy(&tunnel(quitter.port, 60_000.0))).await.err().unwrap();
    assert_eq!(err.message, "p: connection closed before the CONNECT response");
    let silent = FakeUpstream::start(|_| Reply::hang()).await;
    let err = connect_through_proxy(&tunnel(silent.port, 50.0)).await.err().unwrap();
    assert_eq!(err.message, "p CONNECT timed out after 50ms");
}

// js: sx.test.js:90
#[tokio::test(flavor = "local")]
async fn upstream_fetch_goes_through_the_proxy_and_reads_like_fetch() {
    let chain = localhost_chain();
    let upstream = FakeUpstream::start_tls(&chain.leaf_cert_pem, &chain.leaf_key_pem, |req| match req.path.as_str() {
        "/sse" => Reply::raw("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
            .then_raw("data: one\n\n")
            .then_raw("data: two\n\n")
            .close(),
        _ => Reply::json_with(200, &[("x-test", "yes")], &json!({"hello": "world"})),
    })
    .await;
    let proxy = ConnectProxy::start().await;
    let mut sx = silent();
    sx.tls_options.ca = Some(chain.ca_cert_pem);
    sx.api_key.replace(Some("k".into()));
    sx.proxy.replace(Some(port_of_proxy(&proxy, None)));
    let sx = Rc::new(sx);

    let options = UpstreamOptions {
        method: "POST".into(),
        headers: [("content-type", "application/json")].into(),
        body: Some("{}".into()),
        ..UpstreamOptions::default()
    };
    let res = upstream_fetch(&format!("{}/json", upstream.url()), options, Some(&sx), true).await.unwrap();
    assert_eq!((res.status, res.header("x-test"), res.header("X-Test")), (200, Some("yes"), Some("yes")));
    assert!(res.headers.names().any(|n| n == "content-type"));
    assert_eq!(res.json().await.unwrap(), json!({"hello": "world"}));
    assert_eq!(proxy.targets(), [format!("localhost:{}", upstream.port)]);

    let url = format!("{}/sse", upstream.url());
    let sse = upstream_fetch(&url, UpstreamOptions::default(), Some(&sx), true).await.unwrap();
    assert_eq!(sse.header("content-type"), Some("text/event-stream"));
    assert_eq!(sse.text().await.unwrap(), "data: one\n\ndata: two\n\n");
}

// js: sx.test.js:143
#[tokio::test(flavor = "local")]
async fn upstream_fetch_is_direct_unless_the_attempt_asks_for_sx() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({"direct": true}))).await;
    let res = upstream_fetch(&upstream.url(), UpstreamOptions::default(), None, true).await.unwrap();
    assert_eq!(res.json().await.unwrap(), json!({"direct": true}));
    let sx = silent();
    sx.api_key.replace(Some("k".into()));
    // Would fail through this one.
    sx.proxy.replace(Some(SxProxy { host: "127.0.0.1".into(), port: 1, ..SxProxy::default() }));
    let res = upstream_fetch(&upstream.url(), UpstreamOptions::default(), Some(&Rc::new(sx)), false).await.unwrap();
    assert_eq!(res.status, 200);
}

// js: sx.test.js:158
#[test]
fn routing_decisions_follow_the_mode() {
    let sx = silent();
    sx.api_key.replace(Some("k".into()));
    sx.proxy.replace(Some(SxProxy { host: "h".into(), port: 1, ..SxProxy::default() }));
    let decisions = || (sx.use_by_default(), sx.use_on_429(), sx.use_for_connect());

    sx.mode.set(SxMode::Always);
    assert_eq!(decisions(), (true, true, true));
    sx.mode.set(SxMode::On429);
    assert_eq!(decisions(), (false, true, false), "direct until a 429 is seen");
    sx.note_rate_limited(10.0);
    assert!(sx.use_for_connect(), "through sx inside the window");
    sx.mode.set(SxMode::Off);
    assert_eq!(decisions(), (false, false, false));
    sx.mode.set(SxMode::Always);
    sx.proxy.replace(None);
    assert_eq!(decisions(), (false, false, false), "nothing goes through a port that is not there");
}

/// The sx.org API, and the environment pointing at it.
async fn sx_api(answer: impl Fn(&Received) -> Value + 'static) -> (FakeUpstream, env::Scope) {
    let api = FakeUpstream::start(move |req| Reply::json(200, &answer(req))).await;
    let scope = env::scoped(&[("SX_API_BASE", Some(&api.url()))]);
    (api, scope)
}

fn path_of(req: &Received) -> &str {
    req.path.split('?').next().unwrap()
}

// js: sx.test.js:179
#[tokio::test(flavor = "local")]
async fn mode_off_keeps_the_key_and_turning_on_provisions() {
    let (_api, _env) = sx_api(|req| match path_of(req) {
        "/v2/proxy/ports" => json!({"success": true, "message": {"proxies": [
            {"id": 7, "status": 1, "proxy": "9.9.9.9:1080", "login": "u", "password": "p"}]}}),
        _ => json!({"success": false}),
    })
    .await;
    let sx = silent();
    assert!(sx.configure(Some("KEY"), SxMode::Off).await.ok);
    assert_eq!((sx.mode.get(), sx.api_key.borrow().as_deref()), (SxMode::Off, Some("KEY")));
    assert!(!sx.is_provisioned());
    assert!(sx.set_mode(SxMode::Always).await.ok);
    assert!(sx.is_provisioned());
    let expected = SxProxy {
        host: "9.9.9.9".into(),
        port: 1080,
        username: Some("u".into()),
        password: Some("p".into()),
        port_id: json!(7),
    };
    assert_eq!(sx.get_proxy(), Some(expected));
}

// js: sx.test.js:215
#[tokio::test(flavor = "local")]
async fn an_active_port_is_reused() {
    let (api, _env) = sx_api(|req| match path_of(req) {
        "/v2/proxy/ports" => json!({"success": true, "message": {"proxies": [
            {"id": 1, "status": 2, "proxy": "dead:1", "login": "x", "password": "y"},
            {"id": 2, "status": 1, "proxy": "1.2.3.4:9999", "login": "alice", "password": "secret"}]}}),
        _ => json!({"success": false}),
    })
    .await;
    let sx = silent();
    assert!(sx.configure(Some("KEY"), SxMode::Always).await.ok);
    let expected = SxProxy {
        host: "1.2.3.4".into(),
        port: 9999,
        username: Some("alice".into()),
        password: Some("secret".into()),
        port_id: json!(2),
    };
    assert_eq!(sx.get_proxy(), Some(expected));
    assert!(sx.is_provisioned());
    assert_eq!(api.requests()[0].path, "/v2/proxy/ports?apiKey=KEY&per_page=50");
}

// js: sx.test.js:236
#[tokio::test(flavor = "local")]
async fn a_port_is_created_when_there_is_none() {
    let (api, _env) = sx_api(|req| match (path_of(req), req.method.as_str()) {
        ("/v2/proxy/ports", _) => json!({"success": true, "message": {"proxies": []}}),
        ("/v2/proxy/create-port", "POST") => json!({"success": true, "data":
            {"id": 42, "server": "5.6.7.8", "port": 8080, "login": "bob", "password": "pw"}}),
        _ => json!({"success": false}),
    })
    .await;
    let sx = silent();
    assert!(sx.configure(Some("KEY"), SxMode::Always).await.ok);
    assert_eq!(api.requests()[1].json(), json!({"country_code": "US", "proxy_type_id": 1, "type_id": 1}));
    let expected = SxProxy {
        host: "5.6.7.8".into(),
        port: 8080,
        username: Some("bob".into()),
        password: Some("pw".into()),
        port_id: json!(42),
    };
    assert_eq!(sx.get_proxy(), Some(expected));
}

// js: sx.test.js:259
#[tokio::test(flavor = "local")]
async fn a_failed_provisioning_is_reported_and_leaves_it_off() {
    let (_api, _env) = sx_api(|req| match path_of(req) {
        "/v2/proxy/ports" => json!({"success": true, "message": {"proxies": []}}),
        _ => json!({"success": false, "errors": {"country_code": ["required"]}}),
    })
    .await;
    let lines: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = lines.clone();
    let sx = SxManager::new(move |line| log.borrow_mut().push(line.to_string()));
    let outcome = sx.configure(Some("KEY"), SxMode::Always).await;
    assert!(!outcome.ok && !sx.is_provisioned());
    assert_eq!(outcome.error.unwrap(), "sx.org create-port failed: {\"country_code\":[\"required\"]}");
    assert!(lines.borrow()[0].starts_with("[TeamRouter] sx.org provisioning failed: "));
}

// js: sx.test.js:280
#[tokio::test(flavor = "local")]
async fn the_tls_handshake_over_a_tunnel_is_bounded() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stream = tokio::net::TcpStream::connect(silent.local_addr().unwrap()).await.unwrap();
    let (mut accepted, _) = silent.accept().await.unwrap();
    let err = handshake_over_tunnel(Socket::from_tcp(stream), "localhost", &TlsOptions::default(), 200.0).await;
    assert_eq!(err.err().unwrap().message, "TLS handshake with localhost through the tunnel timed out after 200ms");
    let mut rest = Vec::new();
    within("the tunnel to be dropped", accepted.read_to_end(&mut rest)).await.unwrap();
}

// js: sx.test.js:299
#[test]
fn the_api_base_must_be_https_or_loopback_http() {
    let base = |value: Option<&str>| {
        let _env = env::scoped(&[("SX_API_BASE", value)]);
        sx_base()
    };
    assert_eq!(base(None).unwrap(), "https://api.sx.org");
    assert_eq!(base(Some("https://mock.example/")).unwrap(), "https://mock.example");
    assert_eq!(base(Some("http://127.0.0.1:4321")).unwrap(), "http://127.0.0.1:4321");
    assert_eq!(base(Some("http://localhost:4321")).unwrap(), "http://localhost:4321");
    for bad in ["http://api.sx.org", "http://10.0.0.5:80", "ftp://x", "not a url"] {
        let message = base(Some(bad)).unwrap_err().message.clone();
        assert!(message.contains(&format!("SX_API_BASE=\"{bad}\" must be https")), "{message}");
    }
}

// js: sx.test.js:311
#[tokio::test(flavor = "local")]
async fn a_base_that_is_not_acceptable_sends_nothing_anywhere() {
    let sent: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = sent.clone();
    let _fetch = override_fetch(move |url, _| {
        log.borrow_mut().push(url);
        async { Err(Error::type_error("fetch failed")) }
    });
    let _env = env::scoped(&[("SX_API_BASE", Some("http://sx.example.net"))]);
    let sx = silent();
    let outcome = sx.configure(Some("KEY"), SxMode::Always).await;
    assert!(!outcome.ok && !sx.is_provisioned());
    assert!(outcome.error.unwrap().contains("SX_API_BASE"));
    assert_eq!(sx.get_balance().await, None);
    assert!(sent.borrow().is_empty());
}
