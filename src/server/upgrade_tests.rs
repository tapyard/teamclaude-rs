use super::super::ProxyContext;
use super::super::test_rig::{KEY, Rig, rig_with};
use super::*;
use crate::account_manager::ManagerOptions;
use crate::console;
use crate::support::{FakeUpstream, RawClient, Reply, closed_port, eventually, within};
use crate::transport::ByteStream;
use serde_json::json;

const OWN: (&str, &str) = ("authorization", "Bearer client-own-token");
const ACCEPT: &str = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n";
const PATH: &str = "/v1/session_ingress/ws/abc";

fn proxy() -> Value {
    json!({"apiKey": "shared-key", "clientKeys": [{"name": "alice", "key": "alice-key"}]})
}

async fn server(config: Value, change: impl FnOnce(&mut ProxyContext)) -> Rig {
    rig_with(json!([]), config, ManagerOptions::default(), change).await
}

/// An upstream that answers a handshake with these bytes and sends back what comes after.
async fn answering(head: &str) -> FakeUpstream {
    let head = head.to_string();
    FakeUpstream::start(move |_| Reply::raw(head.clone())).await
}

async fn shake(client: &mut RawClient, path: &str, headers: &[(&str, &str)]) {
    let mut all = vec![
        ("connection", "Upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "test-ws-key"),
    ];
    all.extend_from_slice(headers);
    client.request("GET", path, &all, b"").await;
}

/// Everything a handshake gets until its connection closes.
async fn whole_answer(rig: &Rig, headers: &[(&str, &str)]) -> String {
    let mut client = RawClient::connect(rig.port).await;
    shake(&mut client, PATH, headers).await;
    String::from_utf8(client.read_to_end().await).unwrap()
}

// js: remote-control-relay.test.js:101
#[tokio::test(flavor = "local")]
async fn a_handshake_is_relayed_and_then_bytes_both_ways() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let rig = server(json!({"upstream": format!("http://127.0.0.1:{port}")}), |_| {}).await;
    let mut client = RawClient::connect(rig.port).await;
    // The first frame may come with the handshake.
    client
        .send(format!("GET {PATH} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n{}: {}\r\n\r\nearly", OWN.0, OWN.1))
        .await;
    let (stream, _) = listener.accept().await.unwrap();
    let mut far = RawClient::over(stream);
    let head = far.read_head().await.unwrap();
    assert!(head.contains("upgrade: websocket") && head.contains("authorization: Bearer client-own-token"), "{head}");
    far.send(format!("{ACCEPT}\r\nhello")).await;
    assert!(client.read_head().await.unwrap().starts_with("HTTP/1.1 101 Switching Protocols"));
    assert_eq!(client.read_exactly(5).await, b"hello");
    assert_eq!(far.read_exactly(5).await, b"early");
    client.send("ping").await;
    assert_eq!(far.read_exactly(4).await, b"ping");
    far.send("pong").await;
    assert_eq!(client.read_exactly(4).await, b"pong");
}

// js: remote-control-relay.test.js:148
#[tokio::test(flavor = "local")]
async fn either_side_that_dies_takes_the_other_with_it() {
    let _printed = console::capture();
    let upstream = FakeUpstream::start(|_| Reply::raw(format!("{ACCEPT}\r\n")).sleep(1).reset()).await;
    let rig = server(json!({"upstream": upstream.url()}), |_| {}).await;
    let mut client = RawClient::connect(rig.port).await;
    shake(&mut client, PATH, &[]).await;
    client.read_until("101 Switching Protocols").await;
    client.read_to_end().await;
    assert_eq!(rig.get("/teamclaude/quota", &[]).await.status, 200, "the proxy goes on");

    let upstream = FakeUpstream::start(|_| Reply::raw(format!("{ACCEPT}\r\n")).stall()).await;
    let rig = server(json!({"upstream": upstream.url()}), |_| {}).await;
    let mut client = RawClient::connect(rig.port).await;
    shake(&mut client, PATH, &[]).await;
    client.read_until("101 Switching Protocols").await;
    drop(client);
    upstream.all_closed().await;
}

#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_before_the_answer_ends_the_upstream_request() {
    let upstream = FakeUpstream::start(|_| Reply::hang()).await;
    let rig = server(json!({"upstream": upstream.url()}), |_| {}).await;
    let mut client = RawClient::connect(rig.port).await;
    shake(&mut client, PATH, &[]).await;
    upstream.received(1).await;
    drop(client);
    upstream.all_closed().await;
}

// js: upgrade-response-head.test.js:66
// js: upgrade-response-head.test.js:78
// js: overage-headers.test.js:552
#[tokio::test(flavor = "local")]
async fn a_relayed_head_is_well_formed_to_the_byte() {
    let _printed = console::capture();
    let forbidden = "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n";
    let overage = "anthropic-ratelimit-unified-overage-status: rejected\r\n";
    let refused = "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n";
    let accepted = "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\n\r\n";
    for (answer, expected) in [
        (format!("{forbidden}\r\n"), refused),
        (format!("{forbidden}{overage}\r\n"), refused),
        (format!("{ACCEPT}\r\n"), accepted),
    ] {
        let upstream = FakeUpstream::start(move |_| Reply::raw(answer.clone()).close()).await;
        let rig = server(json!({"upstream": upstream.url(), "stripOverageHeaders": true}), |_| {}).await;
        assert_eq!(whole_answer(&rig, &[]).await, expected);
    }
}

// js: overage-headers.test.js:378
// js: overage-headers.test.js:472
// js: overage-headers.test.js:480
// js: overage-headers.test.js:488
// js: overage-headers.test.js:496
#[tokio::test(flavor = "local")]
async fn a_handshakes_answer_loses_the_overage_family_when_asked() {
    let _printed = console::capture();
    let billing = "anthropic-ratelimit-unified-overage-disabled-reason: org_level_disabled\r\n\
        anthropic-ratelimit-unified-upgrade-paths: extra_usage\r\nanthropic-ratelimit-unified-5h-status: allowed\r\n\r\n";
    let refusal = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n";
    for (head, status) in [(ACCEPT, "HTTP/1.1 101 Switching Protocols"), (refusal, "HTTP/1.1 403 Forbidden")] {
        let answer = format!("{head}{billing}");
        let upstream = FakeUpstream::start(move |_| Reply::raw(answer.clone()).close()).await;
        for strip in [json!(true), Value::Null, json!(false)] {
            let config =
                json!({"proxy": {"apiKey": "tc-test"}, "upstream": upstream.url(), "stripOverageHeaders": strip});
            let text = whole_answer(&server(config, |_| {}).await, &[KEY, OWN]).await;
            assert!(text.starts_with(status), "{text}");
            assert!(text.contains("anthropic-ratelimit-unified-5h-status: allowed"));
            for name in ["overage-disabled-reason: org_level_disabled", "upgrade-paths: extra_usage"] {
                assert_eq!(text.contains(name), strip != true, "{strip} {name}");
            }
        }
    }
}

// ── The gate ─────────────────────────────────────────────────

fn gate(headers: &[(&str, &str)], remote: &str, proxy_config: &Value) -> (bool, Option<String>) {
    let mut req = Request::detached("GET", "/ws", headers.iter().copied().collect(), ByteStream::empty());
    req.socket.remote_address = Some(remote.into());
    let auth = resolve_upgrade_auth(&mut req, proxy_config, None);
    (auth.ok, auth.client)
}

const REFUSED: (bool, Option<String>) = (false, None);
const OPEN: (bool, Option<String>) = (true, None);
const LOCAL: &str = "127.0.0.1";
const REMOTE: &str = "203.0.113.7";

// js: upgrade-auth.test.js:18
// js: upgrade-auth.test.js:31
// js: upgrade-auth.test.js:52
#[test]
fn the_gate_takes_a_key_or_a_local_tool_and_no_page() {
    let alice = || (true, Some("alice".to_string()));
    for (headers, remote, expected) in [
        (vec![], REMOTE, REFUSED),
        (vec![("x-api-key", "shared-key")], REMOTE, OPEN),
        (vec![("x-api-key", "alice-key")], REMOTE, alice()),
        (vec![("x-api-key", "wrong")], REMOTE, REFUSED),
        (vec![], LOCAL, OPEN),
        (vec![("host", "127.0.0.1:3456"), ("origin", "https://attacker.example")], LOCAL, REFUSED),
        (vec![("host", "attacker.example:3456")], LOCAL, REFUSED),
        (vec![("host", "127.0.0.1:3456"), ("origin", "http://localhost:3456")], LOCAL, OPEN),
        (vec![("host", "localhost:3456")], LOCAL, OPEN),
        (vec![("host", "[::1]:3456"), ("origin", "http://[::1]:3456")], LOCAL, OPEN),
        (vec![("host", "127.0.0.1:3456"), ("origin", "not a url")], LOCAL, REFUSED),
        (
            vec![("host", "attacker.example"), ("origin", "https://attacker.example"), ("x-api-key", "alice-key")],
            LOCAL,
            alice(),
        ),
        // That header goes upstream, and offers as many guesses as it likes.
        (vec![("sec-websocket-protocol", "teamclaude, alice-key")], REMOTE, REFUSED),
        (vec![("sec-websocket-protocol", "alice-key")], REMOTE, REFUSED),
    ] {
        assert_eq!(gate(&headers, remote, &proxy()), expected, "{headers:?} from {remote}");
    }
    assert_eq!(gate(&[], REMOTE, &json!({})), OPEN, "no key configured");
    let mut bound = proxy();
    bound["host"] = json!("192.168.1.5");
    assert_eq!(gate(&[("host", "192.168.1.5:3456")], LOCAL, &bound), OPEN);
}

// js: upgrade-auth.test.js:71
// js: server-auth.test.js:143
// js: server-auth.test.js:150
// js: server-auth.test.js:157
// js: server-auth.test.js:240
#[tokio::test(flavor = "local")]
async fn a_remote_handshake_needs_the_key_and_leaves_it_here() {
    let printed = console::capture();
    let upstream = answering(&format!("{ACCEPT}\r\n")).await;
    let rig = server(json!({"proxy": proxy(), "upstream": upstream.url()}), |_| {}).await;
    let mut refused = rig.remote().await;
    shake(&mut refused, PATH, &[]).await;
    let answer = String::from_utf8(refused.read_to_end().await).unwrap();
    assert!(answer.starts_with("HTTP/1.1 401 Unauthorized"));
    assert_eq!(upstream.connections(), 0);
    let logged = "WebSocket upgrade refused (no proxy key) from 203.0.113.9 for /v1/session_ingress/ws/abc";
    assert!(printed.text().contains(logged));

    let hop =
        [("proxy-authorization", "Basic cHJveHk6a2V5"), ("keep-alive", "timeout=5"), ("x-forwarded-for", "1.2.3.4")];
    for (key, authorization, sent) in [
        (None, "Bearer shared-key", None),
        (Some("shared-key"), OWN.1, Some(OWN.1)),
        (Some("alice-key"), OWN.1, Some(OWN.1)),
    ] {
        let mut client = rig.remote().await;
        let mut headers = vec![("authorization", authorization)];
        headers.extend(key.map(|key| ("x-api-key", key)));
        headers.extend(hop);
        shake(&mut client, PATH, &headers).await;
        assert!(client.read_head().await.unwrap().starts_with("HTTP/1.1 101 "));
        let seen = upstream.requests().pop().unwrap();
        assert_eq!(seen.header("authorization"), sent);
        for name in ["x-api-key", "proxy-authorization", "keep-alive", "x-forwarded-for"] {
            assert_eq!(seen.header(name), None, "{name}");
        }
        assert!(seen.headers.iter().all(|(_, v)| !v.contains("shared-key") && !v.contains("alice-key")));
        for (name, value) in [
            ("upgrade", "websocket"),
            ("connection", "Upgrade"),
            ("sec-websocket-key", "test-ws-key"),
            ("sec-websocket-version", "13"),
        ] {
            assert_eq!(seen.header(name), Some(value));
        }
    }
}

// ── The target ───────────────────────────────────────────────

// js: upgrade-target.test.js:19
#[test]
fn only_a_path_is_relayed_and_only_to_the_upstream() {
    let ported = "http://127.0.0.1:4999";
    let href = |upstream: &str, url: &str| upgrade_target(upstream, url).map(|u| u.to_string());
    assert_eq!(href(ported, PATH).unwrap(), format!("{ported}{PATH}"));
    assert_eq!(upgrade_target(ported, "/ws?x=1").unwrap().query(), Some("x=1"));
    for url in ["http://x/", "//evil.example/p", "/\\evil.example/p", "\\\\evil.example/p", "evil.example/p", "*", ""] {
        assert_eq!(href(ported, url), None, "{url}");
    }
    assert_eq!(href("https://api.anthropic.com:443", "http://x/"), None);
    let behind = href("https://gateway.example/anthropic", "/v1/ws");
    assert_eq!(behind.as_deref(), Some("https://gateway.example/anthropic/v1/ws"));
    assert_eq!(href("not a url", "/v1/ws"), None);
}

// js: upgrade-target.test.js:42
#[tokio::test(flavor = "local")]
async fn a_crafted_target_is_refused_and_a_plain_one_relayed_after_it() {
    let printed = console::capture();
    let upstream = answering(&format!("{ACCEPT}\r\n")).await;
    let rig = server(json!({"proxy": {}, "upstream": upstream.url()}), |_| {}).await;
    for (target, status) in [("http://x/", "400"), ("//evil.example/p", "400"), (PATH, "101")] {
        let mut client = RawClient::connect(rig.port).await;
        shake(&mut client, target, &[]).await;
        let head = client.read_head().await.unwrap();
        assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{target}: {head}");
        assert_eq!(upstream.connections(), usize::from(status == "101"));
    }
    assert!(printed.text().contains("request target \"http://x/\" is not a path on the upstream"));
}

// ── Whose channel it is ──────────────────────────────────────

// js: upgrade-attribution.test.js:77
// js: upgrade-attribution.test.js:102
// js: upgrade-attribution.test.js:115
#[tokio::test(flavor = "local")]
async fn a_channel_is_booked_to_its_client_once_it_is_open() {
    let printed = console::capture();
    let lines = |part: &str| printed.lines().into_iter().filter(|l| l.contains(part)).collect::<Vec<_>>();
    let tracker = Rc::new(RefCell::new(ClientUsageTracker::default()));
    let alice = ("x-api-key", "alice-key");
    let refusing =
        answering("HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}").await;
    let used = tracker.clone();
    let rig = server(json!({"proxy": proxy(), "upstream": refusing.url()}), |c| c.client_usage = Some(used)).await;
    let answer = whole_answer(&rig, &[alice]).await;
    assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n") && answer.contains("content-type: application/json"));
    assert!(!answer.contains("content-length"), "no body is relayed");
    assert_eq!(tracker.borrow_mut().export(), json!({}));
    assert_eq!(
        lines("refused by upstream"),
        [format!("[TeamRouter] [alice] WebSocket {PATH} refused by upstream (403)")]
    );

    let upstream = answering(&format!("{ACCEPT}\r\n")).await;
    let used = tracker.clone();
    let rig = server(json!({"proxy": proxy(), "upstream": upstream.url()}), |c| c.client_usage = Some(used)).await;
    let mut nobody = RawClient::connect(rig.port).await;
    shake(&mut nobody, PATH, &[]).await;
    nobody.read_head().await.unwrap();
    eventually("the first line", || !lines("connected").is_empty()).await;
    assert_eq!(lines("connected"), [format!("[TeamRouter] WebSocket {PATH} connected")]);
    assert_eq!(tracker.borrow_mut().export(), json!({}));

    let mut client = RawClient::connect(rig.port).await;
    shake(&mut client, PATH, &[alice]).await;
    client.read_head().await.unwrap();
    eventually("the second line", || lines("connected").len() == 2).await;
    assert_eq!(lines("connected")[1], format!("[TeamRouter] [alice] WebSocket {PATH} connected"));
    let booked = tracker.borrow_mut().export()["alice"].clone();
    let count =
        |v: &Value| ["requests", "connections", "inputTokens", "outputTokens"].map(|key| v[key].as_f64().unwrap());
    assert_eq!(count(&booked), [0.0, 1.0, 0.0, 0.0], "a connection and no request");
    assert!(booked["lastUsed"].is_string() || booked["lastUsed"].is_number());
    for window in ["5h", "24h"] {
        assert_eq!(count(&booked["windows"][window]), [0.0, 1.0, 0.0, 0.0]);
    }
    drop(client);
    eventually("the closed line", || !lines("closed (").is_empty()).await;
    let closed = lines("closed (").remove(0);
    assert!(closed.starts_with(&format!("[TeamRouter] [alice] WebSocket {PATH} closed (")) && closed.ends_with("s)"));
}

#[tokio::test(flavor = "local")]
async fn an_unreachable_upstream_closes_the_handshake_and_is_logged() {
    let printed = console::capture();
    let dead = format!("http://127.0.0.1:{}", closed_port().await);
    let rig = server(json!({"upstream": dead}), |_| {}).await;
    assert_eq!(within("the close", whole_answer(&rig, &[])).await, "");
    assert!(printed.text().contains("Remote Control WebSocket relay error: connect ECONNREFUSED"));
}
