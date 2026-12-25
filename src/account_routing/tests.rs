use serde_json::json;
use tokio::net::TcpListener;
use url::Url;

use super::*;
use crate::support::{ConnectProxy, FakeUpstream, Reply, Socks4Proxy, Socks5Proxy, within};
use crate::sx::{SxManager, SxProxy};
use crate::transport::client::{self, ClientRequest};
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch, upstream_fetch};
use crate::upstream_proxy::{resolve_upstream_proxy_in, set_upstream_proxy};
use crate::x509::generate_cert_chain;

fn parse(value: &str) -> RoutingProxy {
    parse_routing_url(value).unwrap().unwrap()
}

fn routing(protocol: &str, host: &str, port: u16, username: Option<&str>, password: Option<&str>) -> RoutingProxy {
    RoutingProxy {
        protocol: protocol.into(),
        host: host.into(),
        port,
        username: username.map(Into::into),
        password: password.map(Into::into),
    }
}

fn refusal(value: &str) -> String {
    parse_routing_url(value).unwrap_err().message.clone()
}

// ── URL parsing ──────────────────────────────────────────────

// js: account-routing.test.js:18
#[test]
fn parses_every_scheme_with_defaults_and_auth() {
    for empty in ["", "  "] {
        assert_eq!(parse_routing_url(empty).unwrap(), None);
    }
    let host = "proxy.example.com";
    for (url, expected) in [
        ("http://proxy.example.com", routing("http", host, 8080, None, None)),
        ("http://bob:s3cret@proxy.example.com:3128", routing("http", host, 3128, Some("bob"), Some("s3cret"))),
        (
            "socks5h://alice:s3cret@proxy.example.com:1080",
            routing("socks5h", host, 1080, Some("alice"), Some("s3cret")),
        ),
        ("socks5://proxy.example.com", routing("socks5", host, 1080, None, None)),
        ("socks4://proxy.example.com:4145", routing("socks4", host, 4145, None, None)),
        ("socks4a://carol@proxy.example.com", routing("socks4a", host, 1080, Some("carol"), None)),
        ("proxy.example.com:3128", routing("http", host, 3128, None, None)),
        ("socks5://al%40ice:p%3Ass@proxy.example.com", routing("socks5", host, 1080, Some("al@ice"), Some("p:ss"))),
        ("http://proxy.example.com:80", routing("http", host, 80, None, None)),
        ("socks5://[::1]", routing("socks5", "::1", 1080, None, None)),
        ("socks5://[::1]:9", routing("socks5", "::1", 9, None, None)),
    ] {
        assert_eq!(parse(url), expected, "{url}");
    }
}

// js: account-routing.test.js:51
#[test]
fn refuses_unusable_input_with_a_named_reason() {
    assert!(refusal("https://proxy.example.com").contains("unsupported routing protocol \"https\""));
    assert!(refusal("ftp://proxy.example.com").contains("unsupported routing protocol \"ftp\""));
    assert!(refusal("http://").contains("invalid routing URL"));
    assert!(refusal("http://proxy.example.com:99999").contains("invalid routing URL"));
    assert!(refusal("socks5://proxy.example.com:0").contains("invalid port"));
    assert!(refusal("socks4://bob:s3cret@proxy.example.com").contains("SOCKS4 has no password"));
    assert!(refusal("not a url at all:8bad").contains("invalid routing URL"));
}

// js: account-routing.test.js:64
#[test]
fn none_and_off_are_no_routing_not_a_host() {
    for value in ["none", "None", " off ", "OFF"] {
        assert_eq!(parse_routing_url(value).unwrap(), None, "{value}");
    }
    assert_eq!(parse("localhost").host, "localhost");
    assert_eq!(parse("socks5://none:1080").host, "none", "with a scheme it is a host");
}

// js: account-routing.test.js:71
#[test]
fn a_refused_url_never_echoes_its_password() {
    for value in [
        "ftp://alice:s3cret@proxy.example.com:21",
        "socks5://alice:s3cret@proxy.example.com:0",
        "socks5://alice:s3cret@proxy.example.com:99999",
        "socks4://alice:s3cret@proxy.example.com:1080",
        "socks5://alice:s3%zzcret@proxy.example.com:1080",
        "socks5://alice:s3c#ret@proxy.example.com:1080",
        "socks5://alice:s3cret@",
    ] {
        let message = refusal(value);
        assert!(!message.contains("s3c") && !message.contains("cret"), "{value} → {message}");
        assert!(message.contains("alice:***@"), "{value} → {message}");
    }
    assert!(refusal("socks5://alice:s3%zzcret@proxy.example.com:1080").contains("malformed percent-escape"));
}

// js: account-routing.test.js:94
#[test]
fn a_password_is_masked_even_when_the_value_does_not_parse() {
    for (value, masked) in [
        ("socks5h://alice:s3cret@proxy.example.com:1080", "socks5h://alice:***@proxy.example.com:1080"),
        ("alice:s3cret@proxy.example.com:3128", "alice:***@proxy.example.com:3128"),
        ("socks5://alice:s3c@ret@host:1080", "socks5://alice:***@host:1080"),
        ("socks5://alice:s3c/r#et@host:1080", "socks5://alice:***@host:1080"),
        ("socks4a://alice@host:1080", "socks4a://alice@host:1080"),
        ("proxy.example.com:3128", "proxy.example.com:3128"),
        ("none", "none"),
        ("", ""),
    ] {
        assert_eq!(mask_routing_url(value), masked);
    }
}

// js: account-routing.test.js:105
#[test]
fn a_routing_round_trips_and_describes_itself_masked() {
    let full = "socks5h://alice:s3cret@proxy.example.com:1080";
    assert_eq!(routing_to_url(&parse(full)), full);
    assert_eq!(describe_routing(&parse(full)), "socks5h://alice:***@proxy.example.com:1080");
    let bare = "http://proxy.example.com:3128";
    assert_eq!((routing_to_url(&parse(bare)), describe_routing(&parse(bare))), (bare.into(), bare.into()));
    let userid = parse("socks4a://alice@proxy.example.com");
    assert_eq!(describe_routing(&userid), "socks4a://alice@proxy.example.com:1080", "no password is invented");
}

// ── Through the proxies ──────────────────────────────────────

async fn json_origin() -> FakeUpstream {
    FakeUpstream::start(|req| Reply::json(200, &json!({"ok": true, "path": req.path}))).await
}

fn plain(host: &str, port: u16) -> TunnelTarget {
    TunnelTarget { host: host.into(), port, tls: false, tls_options: TlsOptions::default() }
}

/// GET through an agent; the status and the JSON.
async fn get_via(url: &str, agent: Agent) -> (u16, serde_json::Value) {
    let res = client::request(ClientRequest::get(Url::parse(url).unwrap(), agent)).await.unwrap();
    (res.status, res.body.json().await.unwrap())
}

async fn connect_error(url: &str, host: &str, port: u16) -> String {
    connect_through_routing(&parse(url), host, port, 5000.0, "account routing proxy")
        .await
        .err()
        .unwrap()
        .message
        .clone()
}

// js: account-routing.test.js:256
#[tokio::test(flavor = "local")]
async fn socks5h_gives_the_proxy_the_hostname() {
    let origin = json_origin().await;
    let proxy = Socks5Proxy::start().await;
    let agent =
        routing_agent(&parse(&format!("socks5h://127.0.0.1:{}", proxy.port())), plain("localhost", origin.port));
    let got = get_via(&format!("http://localhost:{}/v1/messages", origin.port), agent).await;
    assert_eq!(got, (200, json!({"ok": true, "path": "/v1/messages"})));
    let seen = proxy.seen();
    assert_eq!((seen.atyp, seen.host.as_str(), seen.port), (3, "localhost", origin.port));
    assert_eq!(seen.methods, [0], "no authentication offered without credentials");
}

// js: account-routing.test.js:274
#[tokio::test(flavor = "local")]
async fn socks5_resolves_here_and_sends_an_address() {
    let origin = json_origin().await;
    let proxy = Socks5Proxy::start().await;
    let agent =
        routing_agent(&parse(&format!("socks5://127.0.0.1:{}", proxy.port())), plain("origin.test", origin.port));
    // What `localhost` resolves to depends on the machine; a name of our own does not.
    let _lookup = net::override_lookup(Rc::new(|host| {
        assert_eq!(host, "origin.test");
        Box::pin(async { Ok(vec!["127.0.0.1".parse().unwrap()]) })
    }));
    assert_eq!(get_via(&format!("http://origin.test:{}/x", origin.port), agent).await.0, 200);
    let seen = proxy.seen();
    assert_eq!((seen.atyp, seen.host.as_str(), seen.port), (1, "127.0.0.1", origin.port));
}

// js: account-routing.test.js:294
#[tokio::test(flavor = "local")]
async fn socks5_offers_and_passes_credentials() {
    let origin = json_origin().await;
    let proxy = Socks5Proxy::with_auth("alice", "s3cret").await;
    let url = format!("socks5://alice:s3cret@127.0.0.1:{}", proxy.port());
    let agent = routing_agent(&parse(&url), plain("127.0.0.1", origin.port));
    assert_eq!(get_via(&format!("{}/y", origin.url()), agent).await.0, 200);
    assert_eq!((proxy.seen().auth.as_deref(), proxy.seen().methods), (Some("alice:s3cret"), vec![0, 2]));
}

// js: account-routing.test.js:309
#[tokio::test(flavor = "local")]
async fn a_socks5_authentication_failure_rejects() {
    let proxy = Socks5Proxy::with_auth("alice", "s3cret").await;
    let message = connect_error(&format!("socks5://alice:WRONG@127.0.0.1:{}", proxy.port()), "127.0.0.1", 9).await;
    assert!(message.contains("SOCKS5 authentication failed"), "{message}");
}

// js: account-routing.test.js:321
#[tokio::test(flavor = "local")]
async fn a_socks5_refusal_names_its_code() {
    let proxy = Socks5Proxy::refusing(5).await;
    let message = connect_error(&format!("socks5://127.0.0.1:{}", proxy.port()), "127.0.0.1", 9).await;
    assert_eq!(message, "account routing proxy: SOCKS5 CONNECT to 127.0.0.1:9 failed — connection refused");
}

/// A server that answers each thing it reads with the next of `replies` and then holds the connection.
async fn scripted(replies: &'static [&'static [u8]]) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::task::spawn_local(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 1024];
        for reply in replies {
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(reply).await;
        }
        let _ = stream.read(&mut buf).await;
    });
    port
}

// js: account-routing.test.js:333
#[tokio::test(flavor = "local")]
async fn a_socks5_refusal_is_read_before_the_reply_is_sized() {
    let port = scripted(&[&[5, 0], &[5, 2, 0, 0]]).await;
    let message = connect_error(&format!("socks5h://127.0.0.1:{port}"), "example.com", 443).await;
    assert!(
        message.contains("SOCKS5 CONNECT to example.com:443 failed — connection not allowed by ruleset"),
        "{message}"
    );
}

// js: account-routing.test.js:354
#[tokio::test(flavor = "local")]
async fn an_answer_that_is_not_socks4_is_named() {
    let port = scripted(&[b"HTTP/1.1 400 Bad Request\r\n\r\n"]).await;
    let message = connect_error(&format!("socks4://127.0.0.1:{port}"), "127.0.0.1", 9).await;
    assert!(message.contains("not a SOCKS4 proxy (reply version 72)"), "{message}");
}

#[tokio::test(flavor = "local")]
async fn a_proxy_that_hangs_up_or_stays_silent_is_an_error() {
    let quitter = FakeUpstream::start(|_| Reply::default()).await;
    drop(quitter);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("socks5://127.0.0.1:{port}");
    let (message, _) = tokio::join!(connect_error(&url, "127.0.0.1", 9), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.read(&mut [0; 16]).await;
    });
    assert_eq!(message, "account routing proxy: connection closed during the SOCKS5 handshake");
    let silent = connect_through_routing(&parse(&url), "127.0.0.1", 9, 50.0, "p").await.err().unwrap();
    assert_eq!(silent.message, "p SOCKS5 handshake timed out after 50ms");
}

// js: account-routing.test.js:370
#[tokio::test(flavor = "local")]
async fn socks4a_sends_the_domain_behind_the_marker() {
    let origin = json_origin().await;
    let proxy = Socks4Proxy::start().await;
    let url = format!("socks4a://carol@127.0.0.1:{}", proxy.port());
    let agent = routing_agent(&parse(&url), plain("localhost", origin.port));
    assert_eq!(get_via(&format!("http://localhost:{}/z", origin.port), agent).await.0, 200);
    let seen = proxy.seen();
    assert_eq!((seen.domain.as_deref(), seen.userid.as_str()), (Some("localhost"), "carol"));
    assert_eq!((seen.host.as_str(), seen.port), ("localhost", origin.port));
}

// js: account-routing.test.js:387
#[tokio::test(flavor = "local")]
async fn socks4_sends_an_ipv4_literal_as_the_address() {
    let origin = json_origin().await;
    let proxy = Socks4Proxy::start().await;
    let agent = routing_agent(&parse(&format!("socks4://127.0.0.1:{}", proxy.port())), plain("127.0.0.1", origin.port));
    assert_eq!(get_via(&format!("{}/w", origin.url()), agent).await.0, 200);
    let seen = proxy.seen();
    assert_eq!((seen.domain, seen.host.as_str(), seen.port), (None, "127.0.0.1", origin.port));
}

// js: account-routing.test.js:405
#[tokio::test(flavor = "local")]
async fn http_routing_is_a_connect_tunnel_with_basic_auth() {
    let origin = json_origin().await;
    let proxy = ConnectProxy::start().await;
    let url = format!("http://bob:s3cret@127.0.0.1:{}", proxy.port());
    let agent = routing_agent(&parse(&url), plain("127.0.0.1", origin.port));
    assert_eq!(get_via(&format!("{}/c", origin.url()), agent).await.0, 200);
    assert_eq!(proxy.targets(), [format!("127.0.0.1:{}", origin.port)]);
    assert_eq!(proxy.auth().as_deref(), Some("bob:s3cret"));
}

// js: account-routing.test.js:436
#[tokio::test(flavor = "local")]
async fn tls_is_end_to_end_through_socks5() {
    let chain = generate_cert_chain(&["localhost".to_string()]).unwrap();
    let upstream =
        FakeUpstream::start_tls(&chain.leaf_cert_pem, &chain.leaf_key_pem, |_| Reply::json(200, &json!({"ok": true})))
            .await;
    let proxy = Socks5Proxy::with_auth("alice", "s3cret").await;
    let url = format!("socks5h://alice:s3cret@127.0.0.1:{}", proxy.port());
    let target = TunnelTarget {
        tls: true,
        tls_options: TlsOptions { ca: Some(chain.ca_cert_pem) },
        ..plain("localhost", upstream.port)
    };
    let got = get_via(&format!("{}/tls", upstream.url()), routing_agent(&parse(&url), target)).await;
    assert_eq!(got, (200, json!({"ok": true})));
    assert_eq!((proxy.seen().host.as_str(), proxy.seen().port), ("localhost", upstream.port));
    assert_eq!(upstream.server_names(), [Some("localhost".to_string())]);
}

// ── The check before a routing is saved ──────────────────────

// js: account-routing.test.js:460
#[tokio::test(flavor = "local")]
async fn the_check_finishes_the_handshake_and_sends_no_request() {
    let chain = generate_cert_chain(&["localhost".to_string()]).unwrap();
    let upstream =
        FakeUpstream::start_tls(&chain.leaf_cert_pem, &chain.leaf_key_pem, |_| Reply::full(200, &[], "")).await;
    let proxy = Socks5Proxy::with_auth("alice", "s3cret").await;
    let routing = parse(&format!("socks5h://alice:s3cret@127.0.0.1:{}", proxy.port()));
    let trusting = TlsOptions { ca: Some(chain.ca_cert_pem) };
    let ok = check_routing(&routing, &format!("{}/v1/messages", upstream.url()), 10_000.0, &trusting).await;
    assert!(ok.ok && ok.ms.unwrap() >= 0.0, "{ok:?}");
    assert_eq!(ok.host, format!("localhost:{}", upstream.port));
    assert_eq!(proxy.seen().host, "localhost", "asked for by name");
    upstream.all_closed().await;
    assert!(upstream.requests().is_empty());

    // What a proxy that intercepts TLS looks like from here.
    let untrusted = check_routing(&routing, &upstream.url(), 10_000.0, &TlsOptions::default()).await;
    assert!(!untrusted.ok && untrusted.error.unwrap().contains("unable to verify"));
}

// js: account-routing.test.js:488
#[tokio::test(flavor = "local")]
async fn the_check_answers_with_a_masked_reason() {
    let proxy = Socks5Proxy::with_auth("alice", "s3cret").await;
    let origin = json_origin().await;
    let port = proxy.port();
    let check = async |password: &str| {
        let routing = parse(&format!("socks5://alice:{password}@127.0.0.1:{port}"));
        check_routing(&routing, &origin.url(), 10_000.0, &TlsOptions::default()).await
    };
    assert_eq!(
        check("wr0ng").await.error.unwrap(),
        format!("account routing proxy socks5://alice:***@127.0.0.1:{port}: SOCKS5 authentication failed")
    );
    assert!(check("s3cret").await.ok);
}

// js: account-routing.test.js:503
#[tokio::test(flavor = "local")]
async fn the_check_answers_an_unparseable_url_the_same_way() {
    let result = check_routing(&parse("socks5://127.0.0.1:1"), "not a url", 10_000.0, &TlsOptions::default()).await;
    assert!(!result.ok);
    assert_eq!(result.host, "not a url");
    assert_eq!(result.error.unwrap(), "account routing proxy socks5://127.0.0.1:1: Invalid URL");
}

// js: account-routing.test.js:512
#[tokio::test(flavor = "local")]
async fn an_ipv6_target_goes_to_socks_as_an_address_and_to_connect_in_brackets() {
    let socks = Socks5Proxy::refusing(5).await;
    let via_socks = parse(&format!("socks5://127.0.0.1:{}", socks.port()));
    for (target, expected) in [("[::1]", "0:0:0:0:0:0:0:1"), ("[::ffff:127.0.0.1]", "0:0:0:0:0:ffff:7f00:1")] {
        let _ = connect_through_routing(&via_socks, target, 9, 3000.0, "p").await;
        assert_eq!((socks.seen().atyp, socks.seen().host.as_str()), (4, expected));
    }
    let connect = ConnectProxy::with_auth(Some("nobody:passes")).await;
    let via_connect = parse(&format!("http://127.0.0.1:{}", connect.port()));
    let _ = connect_through_routing(&via_connect, "[::1]", 9, 3000.0, "p").await;
    assert_eq!(connect.targets(), ["[::1]:9"]);
}

// ── One account's proxy beats the fleet's ────────────────────

fn routed(url: &str) -> UpstreamOptions {
    UpstreamOptions { headers_timeout_ms: Some(8000.0), routing: Some(parse(url)), ..UpstreamOptions::default() }
}

// js: account-routing.test.js:565
#[tokio::test(flavor = "local")]
async fn account_routing_wins_over_the_fleet_proxy() {
    let origin = json_origin().await;
    let fleet = ConnectProxy::start().await;
    let socks = Socks5Proxy::start().await;
    let config = json!({"upstreamProxy": format!("127.0.0.1:{}", fleet.port())});
    set_upstream_proxy(resolve_upstream_proxy_in(&config, &|_| None).unwrap());
    let options = routed(&format!("socks5://127.0.0.1:{}", socks.port()));
    let res = upstream_fetch(&format!("{}/routed", origin.url()), options, None, false).await.unwrap();
    assert_eq!(res.status, 200);
    assert_eq!((socks.seen().host.as_str(), socks.seen().port), ("127.0.0.1", origin.port));
    assert!(fleet.targets().is_empty());
}

// js: account-routing.test.js:588
#[tokio::test(flavor = "local")]
async fn account_routing_wins_over_sx_even_on_a_retry() {
    let origin = json_origin().await;
    let fleet = ConnectProxy::start().await;
    let socks = Socks5Proxy::start().await;
    let sx = SxManager::new(|_| {});
    sx.api_key.replace(Some("k".into()));
    sx.proxy.replace(Some(SxProxy { host: "127.0.0.1".into(), port: fleet.port(), ..SxProxy::default() }));
    let options = routed(&format!("socks5h://127.0.0.1:{}", socks.port()));
    let res = upstream_fetch(&format!("{}/retry", origin.url()), options, Some(&Rc::new(sx)), true).await.unwrap();
    assert_eq!((res.status, socks.seen().port), (200, origin.port));
    assert!(fleet.targets().is_empty());
}

// js: account-routing.test.js:612
#[tokio::test(flavor = "local")]
async fn control_plane_calls_go_through_account_routing() {
    let origin = FakeUpstream::start(|_| Reply::json(200, &json!({"access_token": "a"}))).await;
    let proxy = Socks5Proxy::with_auth("alice", "s3cret").await;
    let options = UpstreamOptions {
        method: "POST".into(),
        body: Some("{}".into()),
        ..routed(&format!("socks5://alice:s3cret@127.0.0.1:{}", proxy.port()))
    };
    let res = proxy_fetch(&format!("{}/oauth/token", origin.url()), options).await.unwrap();
    assert!(res.ok());
    assert_eq!(res.json().await.unwrap(), json!({"access_token": "a"}));
    assert_eq!((proxy.seen().auth.as_deref(), proxy.seen().port), (Some("alice:s3cret"), origin.port));
}

// js: routing-failover.test.js:125
#[tokio::test(flavor = "local")]
async fn a_failed_tunnel_is_a_routing_failure_with_its_cause() {
    let port = crate::support::closed_port().await;
    let options = routed(&format!("socks5h://alice:s3cret@127.0.0.1:{port}"));
    let err = within("the refusal", upstream_fetch("http://127.0.0.1:1/", options, None, false)).await.unwrap_err();
    assert!(is_routing_failure(&err) && err.cause.as_ref().unwrap().is("ECONNREFUSED"), "{err:?}");
    assert_eq!(
        err.message,
        format!("account routing proxy socks5h://alice:***@127.0.0.1:{port}: connect ECONNREFUSED 127.0.0.1:{port}")
    );
}

// js: routing-failover.test.js:142
#[tokio::test(flavor = "local")]
async fn refused_credentials_are_a_routing_failure_that_names_the_proxy_once() {
    let port = scripted(&[&[5, 2], &[1, 1]]).await;
    let options = routed(&format!("socks5://alice:wrong@127.0.0.1:{port}"));
    let err = within("the refusal", upstream_fetch("http://127.0.0.1:9/", options, None, false)).await.unwrap_err();
    assert!(is_routing_failure(&err), "{err:?}");
    assert!(err.message.contains("SOCKS5 authentication failed") && !err.message.contains("wrong"), "{}", err.message);
    assert_eq!(err.message.matches("account routing proxy").count(), 1);
}

#[test]
fn the_tunnel_budget_comes_from_the_environment() {
    let budget = |value| {
        let _env = crate::env::scoped(&[("TEAMCLAUDE_ROUTING_TIMEOUT_MS", value)]);
        agent_timeout_ms()
    };
    assert_eq!(budget(None), 20_000.0);
    assert_eq!(budget(Some("150")), 150.0);
    for unusable in ["", "0", "soon"] {
        assert_eq!(budget(Some(unusable)), 20_000.0, "{unusable}");
    }
}
