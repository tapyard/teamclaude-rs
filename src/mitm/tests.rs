use std::cell::Cell;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use super::*;
use crate::account_manager::ManagerOptions;
use crate::config::{LiveConfig, live};
use crate::console::{self, Capture};
use crate::crypto::base64;
use crate::forward_target::allow_loopback_forward;
use crate::server::ProxyContext;
use crate::server::test_rig::{Calls, Rig, rig};
use crate::support::{FakeUpstream, Gate, RawClient, Reply, TempHome, closed_port, within};
use crate::sync_accounts::sync_accounts_from_disk;
use crate::transport::net::{LookupGuard, lookup_error, override_lookup};
use crate::x509::{CertChain, generate_cert_chain_for};

mod tunnelled;

const DAY: f64 = 24.0 * 3_600_000.0;
const CHATGPT: &str = "chatgpt.com";

/// A chain for these hosts, made once per test run: two RSA keys take a while without optimisation. `n` tells apart
/// chains that have to differ.
fn chain_n(hosts: &[&str], ca_days: u32, leaf_days: u32, n: u32) -> Arc<CertChain> {
    type Made = HashMap<(Vec<String>, u32, u32, u32), Arc<CertChain>>;
    static MADE: OnceLock<Mutex<Made>> = OnceLock::new();
    let hosts: Vec<String> = hosts.iter().map(|h| (*h).to_string()).collect();
    let mut made = MADE.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let make = || Arc::new(generate_cert_chain_for(&hosts, f64::from(ca_days), f64::from(leaf_days)).unwrap());
    made.entry((hosts.clone(), ca_days, leaf_days, n)).or_insert_with(make).clone()
}

fn chain(hosts: &[&str]) -> Arc<CertChain> {
    chain_n(hosts, 3650, 825, 0)
}

fn strings(hosts: &[&str]) -> Vec<String> {
    hosts.iter().map(|h| (*h).to_string()).collect()
}

const ANTHROPIC: [&str; 2] = ["api.anthropic.com", TEST_HOST];
const BOTH: [&str; 3] = ["api.anthropic.com", CHATGPT, TEST_HOST];

fn store(home: &TempHome, chain: &CertChain) {
    home.dir.write(CA_CERT, &chain.ca_cert_pem);
    home.dir.write(LEAF_CERT, &chain.leaf_cert_pem);
    home.dir.write(LEAF_KEY, &chain.leaf_key_pem);
}

// ── A client of the proxy ────────────────────────────────────

/// Send a CONNECT; the open tunnel, or the status line of a refusal.
async fn connect_with(port: u16, target: &str, authorization: Option<&str>) -> Result<TcpStream, String> {
    let mut client = RawClient::connect(port).await;
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(authorization) = authorization {
        request.push_str(&format!("Proxy-Authorization: {authorization}\r\n"));
    }
    client.send(format!("{request}\r\n")).await;
    let head = client.read_head().await.expect("an answer to the CONNECT");
    let status = head.split("\r\n").next().unwrap().to_string();
    if status == "HTTP/1.1 200 Connection Established" { Ok(client.stream) } else { Err(status) }
}

fn pin(name: &str) -> String {
    format!("Basic {}", base64(format!("{name}:")))
}

/// TLS over an open tunnel, trusting this CA only.
async fn tls_over(
    tunnel: TcpStream,
    host: &str,
    ca: &str,
    alpn: &[&str],
) -> Result<TlsStream<TcpStream>, std::io::Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca.as_bytes()).unwrap()).unwrap();
    let mut config = tls::client_config_for_tests(roots);
    config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
    let name = host.to_string().try_into().unwrap();
    within("the handshake", tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tunnel)).await
}

/// The names on the certificate a peer presented.
fn names(stream: &TlsStream<TcpStream>) -> Vec<String> {
    let der = &stream.get_ref().1.peer_certificates().unwrap()[0];
    let pem = format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", base64(der));
    Certificate::parse(&pem).unwrap().dns_names
}

fn alpn(stream: &TlsStream<TcpStream>) -> Option<&[u8]> {
    stream.get_ref().1.alpn_protocol()
}

/// One request over HTTP/2: the status, the headers and the body.
async fn ask_h2(
    tunnel: TlsStream<TcpStream>,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, http::HeaderMap, String) {
    #[derive(Clone)]
    struct Exec;
    impl<F: Future<Output: 'static> + 'static> hyper::rt::Executor<F> for Exec {
        fn execute(&self, future: F) {
            tokio::task::spawn_local(future);
        }
    }
    let io = hyper_util::rt::TokioIo::new(tunnel);
    let (mut send, connection) = hyper::client::conn::http2::handshake(Exec, io).await.unwrap();
    tokio::task::spawn_local(async move {
        let _ = connection.await;
    });
    let mut request = http::Request::builder().method(method).uri(format!("https://localhost{path}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = within("the answer", send.send_request(request.body(body.to_string()).unwrap())).await.unwrap();
    let (parts, mut incoming) = response.into_parts();
    let mut text = Vec::new();
    while let Some(frame) =
        std::future::poll_fn(|cx| http_body::Body::poll_frame(std::pin::Pin::new(&mut incoming), cx)).await
    {
        text.extend_from_slice(&frame.unwrap().into_data().unwrap_or_default());
    }
    (parts.status.as_u16(), parts.headers, String::from_utf8(text).unwrap())
}

// ── Certificate files ────────────────────────────────────────

// js: mitm.test.js:54
// js: mitm.test.js:220
// js: mitm-provider-hosts.test.js:92
// js: mitm-provider-hosts.test.js:112
#[tokio::test(flavor = "local")]
async fn a_chain_is_made_once_and_made_anew_before_it_runs_out() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempHome::new();
    let codex = json!({"accounts": [{"name": "c", "type": "oauth", "provider": "codex"}]});
    let first = ensure_certs(&mitm_hosts(&codex), false).await.unwrap();
    assert_eq!((&first.ca_path, first.ca_path.file_name().unwrap().to_str()), (&ca_cert_path(), Some(CA_CERT)));
    assert_eq!(Certificate::parse(&first.leaf_cert_pem).unwrap().dns_names, BOTH);
    let mode = |name: &str| std::fs::metadata(home.dir.join(name)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(CA_CERT), mode(LEAF_CERT), mode(LEAF_KEY)), (0o644, 0o644, 0o600));
    let same = ensure_certs(&strings(&["api.anthropic.com"]), false).await.unwrap();
    assert_eq!(same.leaf_cert_pem, first.leaf_cert_pem, "naming more than is needed is no shortfall");

    let short = chain_n(&ANTHROPIC, 3650, 5, 0);
    store(&home, &short);
    let renewed = ensure_certs(&strings(&["api.anthropic.com"]), false).await.unwrap();
    assert_ne!(renewed.leaf_cert_pem, short.leaf_cert_pem);
    let leaf = Certificate::parse(&renewed.leaf_cert_pem).unwrap();
    assert_eq!(leaf.dns_names, ANTHROPIC);
    assert!(leaf.valid_to - now_ms() > 300.0 * DAY);
    assert_eq!(home.dir.read(LEAF_CERT), renewed.leaf_cert_pem);
    assert_eq!(
        ensure_certs(&strings(&["api.anthropic.com"]), false).await.unwrap().leaf_cert_pem,
        renewed.leaf_cert_pem
    );
}

// js: mitm.test.js:207
// js: mitm.test.js:250
#[test]
fn a_chain_falls_short_for_a_missing_host_or_too_little_time() {
    let hosts = strings(&ANTHROPIC);
    let fresh = chain(&ANTHROPIC);
    let state = |ca: &CertChain, leaf: &CertChain, hosts: &[String]| {
        chain_shortfall(&ca.ca_cert_pem, &leaf.leaf_cert_pem, hosts, now_ms())
    };
    assert_eq!(state(&fresh, &fresh, &hosts), ChainState { signed: true, shortfall: None });
    let missing = state(&fresh, &fresh, &strings(&BOTH));
    assert_eq!(missing, ChainState { signed: true, shortfall: Some("does not name chatgpt.com".into()) });
    let late = now_ms() + (825.0 - 20.0) * DAY;
    assert!(!leaf_covers(&fresh.ca_cert_pem, &fresh.leaf_cert_pem, &hosts, late));
    for short in [chain_n(&ANTHROPIC, 3650, 10, 0), chain_n(&ANTHROPIC, 10, 825, 0)] {
        let shortfall = state(&short, &short, &hosts).shortfall.unwrap();
        assert!(shortfall.starts_with("expires on 20") && shortfall.len() == "expires on 2026-01-01".len());
        assert!(!leaf_covers(&short.ca_cert_pem, &short.leaf_cert_pem, &hosts, now_ms()));
    }
    let past = chain_shortfall(&fresh.ca_cert_pem, &fresh.leaf_cert_pem, &hosts, now_ms() + 900.0 * DAY);
    assert!(past.shortfall.unwrap().starts_with("expired on "));
    let other = chain_n(&ANTHROPIC, 3650, 825, 1);
    assert!(!state(&other, &fresh, &hosts).signed);
    assert_eq!(chain_shortfall("", "x", &hosts, 0.0).shortfall.as_deref(), Some("cannot be read"));
}

// js: mitm.test.js:262
// js: mitm.test.js:282
#[tokio::test(flavor = "local")]
async fn a_caller_that_keeps_gets_the_chain_a_proxy_may_be_presenting() {
    let home = TempHome::new();
    let stored = chain(&ANTHROPIC);
    store(&home, &stored);
    let anthropic = strings(&["api.anthropic.com"]);
    assert_eq!(ensure_certs(&anthropic, true).await.unwrap().renewal, None);
    let kept = ensure_certs(&strings(&["api.anthropic.com", CHATGPT]), true).await.unwrap();
    assert_eq!((&kept.ca_cert_pem, &kept.leaf_cert_pem), (&stored.ca_cert_pem, &stored.leaf_cert_pem));
    assert_eq!(kept.renewal.as_deref(), Some("does not name chatgpt.com"));

    let short = chain_n(&ANTHROPIC, 3650, 5, 0);
    store(&home, &short);
    let kept = ensure_certs(&anthropic, true).await.unwrap();
    assert_eq!(kept.ca_cert_pem, short.ca_cert_pem);
    assert!(kept.renewal.unwrap().starts_with("expires on "));
    let renewed = ensure_certs(&anthropic, false).await.unwrap();
    assert!(renewed.ca_cert_pem != short.ca_cert_pem && renewed.renewal.is_none());

    // A leaf that the stored CA did not sign is no chain any server presents.
    store(&home, &stored);
    home.dir.write(LEAF_CERT, &short.leaf_cert_pem);
    home.dir.write(LEAF_KEY, &short.leaf_key_pem);
    let replaced = ensure_certs(&anthropic, true).await.unwrap();
    assert!(replaced.ca_cert_pem != stored.ca_cert_pem && replaced.renewal.is_none());
    assert!(leaf_covers(&replaced.ca_cert_pem, &replaced.leaf_cert_pem, &strings(&ANTHROPIC), now_ms()));
}

// ── What a host is ───────────────────────────────────────────

fn claude(name: &str) -> Value {
    json!({"name": name, "type": "oauth", "accessToken": "t", "refreshToken": "r", "expiresAt": now_ms() + 3_600_000.0})
}

fn codex(name: &str) -> Value {
    let mut account = claude(name);
    account["provider"] = json!("codex");
    account
}

// js: mitm-provider-hosts.test.js:27
// js: mitm-provider-hosts.test.js:33
// js: mitm-provider-hosts.test.js:42
// js: mitm-provider-hosts.test.js:51
// js: mitm-provider-hosts.test.js:57
// js: mitm-provider-hosts.test.js:66
// js: mitm-provider-hosts.test.js:72
// js: mitm-provider-hosts.test.js:81
#[test]
fn a_host_is_intercepted_exactly_and_only_for_a_provider_in_use() {
    use crate::provider::Provider;
    let both = json!({"accounts": [claude("a"), codex("c")]});
    let anthropic = json!({"accounts": [claude("a")]});
    let terminal = json!({"proxy": {"terminalOnly": true}, "accounts": [claude("a"), codex("c")]});
    let only_codex = json!({"accounts": [codex("c")]});
    for (host, config, mode) in [
        (CHATGPT, &both, HostMode::Rewrite),
        ("api.anthropic.com", &both, HostMode::Rewrite),
        (CHATGPT, &terminal, HostMode::Tunnel),
        ("api.anthropic.com", &terminal, HostMode::Rewrite),
        (CHATGPT, &anthropic, HostMode::Tunnel),
        ("api.anthropic.com", &anthropic, HostMode::Rewrite),
        ("ab.chatgpt.com", &only_codex, HostMode::Tunnel),
        ("example.com", &only_codex, HostMode::Tunnel),
        (TEST_HOST, &only_codex, HostMode::Test),
    ] {
        assert_eq!(host_mode(host, config), mode, "{host}");
    }
    assert!(is_never_intercepted("ab.chatgpt.com"));
    for (host, provider) in [
        (CHATGPT, Some(Provider::Codex)),
        ("api.anthropic.com", Some(Provider::Anthropic)),
        ("ab.chatgpt.com", None),
        ("evil-chatgpt.com", None),
        ("chatgpt.com.evil.test", None),
        ("", None),
    ] {
        assert_eq!(provider_for_host(host), provider, "{host}");
    }
    assert_eq!(intercept_hosts_for(&anthropic["accounts"]), ["api.anthropic.com"]);
    assert_eq!(intercept_hosts_for(&both["accounts"]), ["api.anthropic.com", CHATGPT]);
    assert_eq!(mitm_hosts(&anthropic), ["api.anthropic.com"]);
    assert_eq!(mitm_hosts(&both), ["api.anthropic.com", CHATGPT]);
    let own = json!({"upstream": "https://proxy.internal.test", "accounts": [codex("c")]});
    assert_eq!(mitm_hosts(&own), ["proxy.internal.test", "api.anthropic.com", CHATGPT]);
}

// js: mitm.test.js:173
#[test]
fn an_authority_is_normalized_or_refused() {
    for (target, host, port) in [
        ("api.anthropic.com:443", "api.anthropic.com", 443),
        ("API.ANTHROPIC.COM:443", "api.anthropic.com", 443),
        ("api.anthropic.com.:443", "api.anthropic.com", 443),
        ("[::1]:8443", "::1", 8443),
        ("example.org", "example.org", 443),
        ("[::1]", "::1", 443),
        ("0x7f.1:80", "127.0.0.1", 80),
    ] {
        assert_eq!(parse_connect_authority(target), Some((host.to_string(), port)), "{target}");
    }
    for bad in [
        ":443",
        "",
        "host:0",
        "host:65536",
        "host:abc",
        "[::1",
        "a:b:c",
        "host/path:443",
        "ho st:443",
        "[]:443",
        "host:",
        "a@b:443",
        "x]:443",
        "[::1]x:443",
        "host:123456",
    ] {
        assert_eq!(parse_connect_authority(bad), None, "{bad}");
    }
}

// js: mitm-upgrade-host.test.js:21
#[test]
fn an_upgrade_goes_where_its_host_says_or_nowhere() {
    let upstream = "http://127.0.0.1:4242";
    let anthropic = json!({"upstream": upstream, "accounts": []});
    let with_codex = json!({"upstream": upstream, "accounts": [codex("cx")]});
    let to = |host: Option<&str>, config: &Value| upgrade_upstream_for(host, config, upstream);
    assert_eq!(to(Some("127.0.0.1"), &anthropic).as_deref(), Some(upstream));
    assert_eq!(to(Some("127.0.0.1:443"), &anthropic).as_deref(), Some(upstream));
    for host in [CHATGPT, "CHATGPT.COM.:443"] {
        assert_eq!(to(Some(host), &with_codex).as_deref(), Some("https://chatgpt.com"), "{host}");
    }
    assert_eq!(to(Some("ab.chatgpt.com"), &with_codex), None);
    for host in [Some(CHATGPT), Some("evil.example"), Some("evil.example:443"), None, Some(""), Some("a b")] {
        assert_eq!(to(host, &anthropic), None, "{host:?}");
    }
    let default = json!({"accounts": []});
    let own = upgrade_upstream_for(Some("api.anthropic.com"), &default, DEFAULT_UPSTREAM);
    assert_eq!(own.as_deref(), Some(DEFAULT_UPSTREAM));
}

// ── Who asks ─────────────────────────────────────────────────

fn asking(authorization: Option<&str>) -> Headers {
    authorization.map(|value| ("proxy-authorization", value)).into_iter().collect()
}

fn basic(pair: &str) -> String {
    format!("Basic {}", base64(pair))
}

// js: connect-auth.test.js:13
// js: connect-auth.test.js:17
// js: connect-auth.test.js:23
// js: connect-auth.test.js:27
// js: connect-auth.test.js:31
// js: connect-auth.test.js:35
// js: client-usage.test.js:96
// js: client-usage.test.js:105
// js: reverse-proxy-loopback.test.js:48
#[test]
fn a_connect_needs_the_key_in_any_of_its_places_or_a_local_caller() {
    let keys = json!({"apiKey": "shared-key",
        "clientKeys": [{"name": "alice", "key": "alice-key"}, {"name": "bob", "key": "bob-key"}]});
    let remote = Some("203.0.113.7");
    let ask = |authorization: Option<&str>, from: Option<&str>, proxy: &Value| {
        let auth = resolve_connect_auth(&asking(authorization), from, proxy);
        (auth.ok, auth.client)
    };
    let (refused, unnamed) = ((false, None), (true, None));
    let named = |name: &str| (true, Some(name.to_string()));
    assert_eq!(ask(None, remote, &json!({})), unnamed, "no key: open");
    for local in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
        assert_eq!(ask(None, Some(local), &keys), unnamed);
    }
    for (authorization, expected) in [
        (None, refused.clone()),
        (Some("Bearer shared-key".to_string()), unnamed.clone()),
        (Some("bearer  bob-key ".into()), named("bob")),
        (Some("Bearer nope".into()), refused.clone()),
        (Some("Digest shared-key".into()), refused.clone()),
        (Some(basic("shared-key:")), unnamed.clone()),
        (Some(basic("x:shared-key")), unnamed.clone()),
        (Some(basic("alice-key:")), named("alice")),
        (Some(basic("x:alice-key")), named("alice")),
        // The username when the password is not the key.
        (Some(basic("alice-key:x")), named("alice")),
        (Some(basic("alice-key")), named("alice")),
        (Some(basic("wrong:")), refused.clone()),
    ] {
        assert_eq!(ask(authorization.as_deref(), remote, &keys), expected, "{authorization:?}");
    }
    let local = Some("127.0.0.1");
    assert_eq!(ask(Some(&basic("alice-key:")), local, &keys), named("alice"), "a key names a local caller too");
    let mut strict = keys.clone();
    strict["trustLoopback"] = json!(false);
    assert_eq!(ask(None, local, &strict), refused);
    assert_eq!(ask(Some("Bearer alice-key"), local, &strict), named("alice"));
    let forwarded = Headers::from([("x-forwarded-for", "203.0.113.7")]);
    assert!(!resolve_connect_auth(&forwarded, local, &keys).ok);

    // The upgrade gate refuses the same.
    let gate = |headers: Headers, proxy: &Value| {
        let mut req = Request::detached("GET", "/ws", headers, crate::transport::ByteStream::empty());
        let auth = crate::server::resolve_upgrade_auth(&mut req, proxy, None);
        (auth.ok, auth.client)
    };
    let host = ("host", "localhost:8484");
    let hop = ("x-forwarded-for", "203.0.113.7");
    assert_eq!(gate(Headers::from([host]), &keys), unnamed);
    assert_eq!(gate(Headers::from([host, hop]), &keys), refused);
    assert_eq!(gate(Headers::from([host]), &strict), refused);
    assert_eq!(gate(Headers::from([host, hop, ("x-api-key", "alice-key")]), &keys), named("alice"));
}

// js: mitm-pin.test.js:95
// js: mitm-pin.test.js:106
// js: mitm-pin.test.js:116
// js: mitm-pin.test.js:128
// js: mitm-pin.test.js:139
// js: client-usage.test.js:112
#[test]
fn the_username_is_a_pin_unless_it_is_a_key() {
    let pool = |names: &[&str]| {
        let accounts: Vec<Value> = names.iter().map(|n| json!({"name": n, "type": "apikey", "apiKey": "k"})).collect();
        AccountManager::new(&accounts, json!(0.98), ManagerOptions::default())
    };
    let people = pool(&["work", "personal", "me (Acme, Inc.)", "secret"]);
    let resolve =
        |authorization: Option<&str>, proxy: &Value| resolve_connect_pin(&asking(authorization), &people, proxy);
    let keyed = json!({"apiKey": "secret", "clientKeys": [{"name": "bob", "key": "bob-key"}]});
    let pinned = |pin: &str, pins: &[i64]| ConnectPin { pin: Some(pin.into()), pins: pins.to_vec(), error: None };
    for (user, proxy, expected) in [
        ("work:k", &keyed, pinned("work", &[0])),
        ("personal:", &json!({}), pinned("personal", &[1])),
        ("work,personal:", &json!({}), pinned("work,personal", &[0, 1])),
        ("me (Acme, Inc.):", &json!({}), pinned("me (Acme, Inc.)", &[2])),
        // A key wins over an account of its name.
        ("secret:", &keyed, ConnectPin::default()),
        ("bob-key:", &keyed, ConnectPin::default()),
    ] {
        assert_eq!(resolve(Some(&basic(user)), proxy), expected, "{user}");
    }
    for (user, shown) in
        [("1:", "\"1…\" (1 chars)"), ("typo:", "\"ty…\" (4 chars)"), ("work,typo:", "\"wo…\" (9 chars)")]
    {
        let refused = resolve(Some(&basic(user)), &keyed);
        assert_eq!((refused.pin, refused.pins.len()), (None, 0));
        assert_eq!(refused.error.unwrap(), format!("Unknown account pin {shown}"));
    }
    assert_eq!(resolve(None, &keyed), ConnectPin::default());
    assert_eq!(resolve(Some("Bearer secret"), &keyed), ConnectPin::default());
    assert_eq!(connect_pin_token(&asking(None)), None);
}

// ── Tunnels, through the real server ─────────────────────────

/// What a test resolves names to; every other name is unknown.
type Addresses = Rc<RefCell<HashMap<String, IpAddr>>>;

/// A config directory, the log, and names that lead to this machine.
struct Scene {
    home: TempHome,
    printed: Capture,
    addresses: Addresses,
    _lookup: LookupGuard,
}

fn scene(hosts: &[&str]) -> Scene {
    let addresses: Addresses =
        Rc::new(RefCell::new(hosts.iter().map(|h| ((*h).to_string(), "127.0.0.1".parse().unwrap())).collect()));
    let known = addresses.clone();
    let lookup = override_lookup(Rc::new(move |host| {
        let found = known.borrow().get(&host).copied();
        Box::pin(async move { found.map(|ip| vec![ip]).ok_or_else(|| lookup_error(&host, "ENOTFOUND")) })
    }));
    Scene { home: TempHome::new(), printed: console::capture(), addresses, _lookup: lookup }
}

impl Scene {
    fn lines(&self, part: &str) -> Vec<String> {
        self.printed.lines().into_iter().filter(|l| l.contains(part)).collect()
    }
}

/// The real server with loopback targets admitted.
async fn server_for(config: Value) -> Rig {
    let rig = rig(config["accounts"].clone(), config).await;
    allow_loopback_forward(&rig.server.info());
    rig
}

fn plain(upstream: &str) -> Value {
    json!({"proxy": {"apiKey": "k"}, "upstream": upstream, "accounts": [{"name": "k", "type": "apikey", "apiKey": "sk"}]})
}

// js: mitm.test.js:67
// js: mitm.test.js:186
#[tokio::test(flavor = "local")]
async fn the_test_host_is_answered_here_and_a_bad_target_refused() {
    let scene = scene(&[]);
    let chain = chain(&ANTHROPIC);
    store(&scene.home, &chain);
    let rig = server_for(plain(DEFAULT_UPSTREAM)).await;
    for (target, path) in [("www.example.org:443", "/hello"), ("WWW.EXAMPLE.ORG.:443", "/upper")] {
        let tunnel = connect_with(rig.port, target, None).await.unwrap();
        let mut client =
            RawClient::over(tls_over(tunnel, TEST_HOST, &chain.ca_cert_pem, &["h2", "http/1.1"]).await.unwrap());
        assert_eq!(alpn(&client.stream), Some(&b"http/1.1"[..]));
        client.request("GET", path, &[("host", TEST_HOST), ("connection", "close")], b"").await;
        let answer = client.read_response().await.unwrap();
        assert_eq!((answer.status, answer.complete), (200, true));
        assert_eq!(answer.text(), format!(r#"{{"teamclaude":"mitm-proxy-ok","host":"{TEST_HOST}","path":"{path}"}}"#));
    }
    for target in [":443", "example.org:0"] {
        let refused = connect_with(rig.port, target, None).await.unwrap_err();
        assert!(refused.starts_with("HTTP/1.1 400 "), "{target}: {refused}");
    }
}

// js: mitm.test.js:96
// js: mitm-pin.test.js:289
#[tokio::test(flavor = "local")]
async fn another_host_is_tunnelled_byte_for_byte_whatever_the_username() {
    let _scene = scene(&["localhost"]);
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = echo.local_addr().unwrap().port();
    tokio::task::spawn_local(async move {
        while let Ok((mut stream, _)) = echo.accept().await {
            let (mut read, mut write) = stream.split();
            let _ = tokio::io::copy(&mut read, &mut write).await;
        }
    });
    let rig = server_for(plain(DEFAULT_UPSTREAM)).await;
    let mut client = RawClient::over(connect_with(rig.port, &format!("127.0.0.1:{port}"), None).await.unwrap());
    client.send("PING").await;
    assert_eq!(client.read_exactly(4).await, b"PING");
    drop(client);

    // A pin that would be refused for Anthropic. The first bytes may come with the CONNECT; and a client that is done
    // sending still gets the rest.
    let mut client = RawClient::connect(rig.port).await;
    let typo = pin("typo");
    client
        .send(format!("CONNECT localhost:{port} HTTP/1.1\r\nHost: x\r\nProxy-Authorization: {typo}\r\n\r\nearly"))
        .await;
    assert_eq!(client.read_head().await.unwrap(), "HTTP/1.1 200 Connection Established");
    client.stream.shutdown().await.unwrap();
    assert_eq!(client.read_to_end().await, b"early");
}

// js: mitm.test.js:138
// js: mitm.test.js:156
// js: connect-error-message.test.js:171
// js: mitm-integration.test.js:493
#[tokio::test(flavor = "local")]
async fn a_tunnel_that_cannot_be_is_refused_with_a_status_and_a_reason() {
    let trap = FakeUpstream::start(|_| Reply::full(200, &[], "")).await;
    let scene = scene(&["localhost", "alias.example"]);
    let rig = rig(json!([]), plain(DEFAULT_UPSTREAM)).await;
    let theirs = trap.port;
    let own = format!("127.0.0.1:{}", rig.port);
    for target in [
        format!("127.0.0.1:{theirs}"),
        format!("127.1.2.3:{theirs}"),
        format!("localhost:{theirs}"),
        format!("alias.example:{theirs}"),
        format!("[::1]:{theirs}"),
        format!("0.0.0.0:{theirs}"),
        format!("[::ffff:127.0.0.1]:{theirs}"),
        "169.254.169.254:80".into(),
        "[fe80::1]:80".into(),
        own.clone(),
    ] {
        let refused = connect_with(rig.port, &target, None).await.unwrap_err();
        assert_eq!(refused, "HTTP/1.1 403 Forbidden", "{target}");
    }
    assert_eq!(trap.connections(), 0);
    allow_loopback_forward(&rig.server.info());
    assert_eq!(connect_with(rig.port, &own, None).await.unwrap_err(), "HTTP/1.1 403 Forbidden", "a loop");
    assert_eq!(scene.lines("that is this proxy's own listener").len(), 1);

    let dead = closed_port().await;
    let failed = connect_with(rig.port, &format!("localhost:{dead}"), None).await.unwrap_err();
    assert_eq!(failed, "HTTP/1.1 502 Bad Gateway");
    let _two = override_lookup(Rc::new(|_| {
        Box::pin(async { Ok(vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()]) })
    }));
    connect_with(rig.port, &format!("two.test:{dead}"), None).await.unwrap_err();
    let reasons = format!("connect ECONNREFUSED 127.0.0.2:{dead}; connect ECONNREFUSED 127.0.0.3:{dead}");
    assert_eq!(scene.lines(&format!("tunnel two.test:{dead} failed: {reasons}")).len(), 1);
}

#[tokio::test(flavor = "local")]
async fn a_connect_from_elsewhere_needs_the_key() {
    let _scene = scene(&[]);
    let rig = server_for(plain(DEFAULT_UPSTREAM)).await;
    let mut client = rig.remote().await;
    client.send("CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: x\r\n\r\n").await;
    let answer = String::from_utf8(client.read_to_end().await).unwrap();
    let expected = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"teamclaude\"\r\nConnection: close\r\n\r\n";
    assert_eq!(answer, expected);
}

// ── Requests inside a tunnel ─────────────────────────────────

/// A proxy whose upstream is `http://localhost:<port>`, so that the tunnel to it is terminated.
struct Terminating {
    rig: Rig,
    ca: Arc<CertChain>,
    target: String,
    scene: Scene,
}

async fn terminating(upstream: &FakeUpstream, accounts: Value, extra: Value) -> Terminating {
    let scene = scene(&["localhost"]);
    let ca = chain(&["localhost", "api.anthropic.com", CHATGPT, TEST_HOST]);
    store(&scene.home, &ca);
    let mut config = json!({"upstream": format!("http://localhost:{}", upstream.port), "accounts": accounts});
    config.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let rig = server_for(config).await;
    Terminating { rig, ca, target: format!("localhost:{}", upstream.port), scene }
}

impl Terminating {
    async fn open(&self, alpn: &[&str], authorization: Option<&str>) -> TlsStream<TcpStream> {
        let tunnel = connect_with(self.rig.port, &self.target, authorization).await.unwrap();
        tls_over(tunnel, "localhost", &self.ca.ca_cert_pem, alpn).await.unwrap()
    }
}

// js: mitm-integration.test.js:326
// js: mitm-integration.test.js:883
// js: mitm-pin.test.js:170
#[tokio::test(flavor = "local")]
async fn a_request_in_a_tunnel_is_served_by_the_pool_over_both_protocols() {
    let upstream = FakeUpstream::start(|req| {
        let auth = req.header("authorization").unwrap_or("none").to_string();
        Reply::full(200, &[("x-saw-auth", auth.as_str())], [b"echo:", &req.body[..]].concat())
    })
    .await;
    let t = terminating(&upstream, json!([claude("first"), claude("second")]), json!({})).await;
    let mut client = RawClient::over(t.open(&["http/1.1"], None).await);
    assert_eq!(alpn(&client.stream), Some(&b"http/1.1"[..]));
    let headers = [("authorization", "Bearer FAKE"), ("x-api-key", "sk"), ("content-type", "application/json")];
    // One connection, held as long as the proxy's own port holds one.
    for _ in 0..3 {
        client.request("POST", "/v1/messages", &headers, br#"{"model":"y"}"#).await;
        let answer = client.read_response().await.unwrap();
        assert_eq!((answer.status, answer.text().as_str()), (200, r#"echo:{"model":"y"}"#));
        assert_eq!(answer.header("x-saw-auth").as_deref(), Some("Bearer t"));
        assert_eq!(answer.header("keep-alive").as_deref(), Some("timeout=120"));
    }
    assert_eq!(upstream.requests()[0].header("x-api-key"), None);
    let tunnel = t.open(&["h2", "http/1.1"], None).await;
    assert_eq!(alpn(&tunnel), Some(&b"h2"[..]));
    let (status, headers, body) = ask_h2(tunnel, "POST", "/v1/messages", &[], r#"{"model":"x"}"#).await;
    assert_eq!(
        (status, headers["x-saw-auth"].to_str().unwrap(), body.as_str()),
        (200, "Bearer t", r#"echo:{"model":"x"}"#)
    );
}

// js: mitm-alpn.test.js:21
// js: mitm-alpn.test.js:28
#[tokio::test(flavor = "local")]
async fn http1_only_takes_h2_off_the_table_and_only_when_it_is_true() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "")).await;
    let t = terminating(&upstream, json!([claude("a")]), json!({})).await;
    for (setting, agreed) in [
        (Value::Null, "h2"),
        (json!("true"), "h2"),
        (json!(1), "h2"),
        (json!(false), "h2"),
        // The setting is read for each tunnel.
        (json!(true), "http/1.1"),
    ] {
        t.rig.config.borrow_mut()["mitm"] = json!({"http1Only": setting});
        let tunnel = t.open(&["h2", "http/1.1"], None).await;
        assert_eq!(alpn(&tunnel), Some(agreed.as_bytes()), "{setting}");
    }
    let tunnel = connect_with(t.rig.port, &t.target, None).await.unwrap();
    assert!(tls_over(tunnel, "localhost", &t.ca.ca_cert_pem, &["h2"]).await.is_err());
}

// js: mitm-integration.test.js:214
// js: mitm-proxy-key-bearer.test.js:83
// js: mitm-proxy-key-bearer.test.js:87
#[tokio::test(flavor = "local")]
async fn relays_in_a_tunnel_drop_our_key_and_the_hops_headers() {
    let upstream = FakeUpstream::start(|req| {
        let auth = req.header("authorization").unwrap_or("none").to_string();
        let headers = [
            ("keep-alive", "timeout=5"),
            ("upgrade", "h2c"),
            ("proxy-connection", "keep-alive"),
            ("te", "gzip"),
            ("trailer", "x-checksum"),
            ("http2-settings", "AAMAAABkAAQAoAAAAAIAAAAA"),
            ("x-saw-auth", auth.as_str()),
        ];
        Reply::json_with(200, &headers, &json!({"access_token": "new"}))
    })
    .await;
    let t = terminating(&upstream, json!([claude("a")]), json!({"proxy": {"apiKey": "tc-proxy-key"}})).await;
    let key = Some("Bearer tc-proxy-key");
    for (method, path, bearer, sent) in [
        ("POST", "/v1/oauth/token", "Bearer x", "none"),
        ("GET", "/v1/code/whoami", "Bearer tc-proxy-key", "none"),
        ("GET", "/v1/code/whoami", "Bearer client-own-token", "Bearer client-own-token"),
    ] {
        let tunnel = t.open(&["h2"], key).await;
        let (status, headers, body) = ask_h2(tunnel, method, path, &[("authorization", bearer)], "").await;
        assert_eq!((status, body.as_str()), (200, r#"{"access_token":"new"}"#), "{path}");
        assert_eq!(headers["x-saw-auth"], sent, "{path} {bearer}");
        for name in ["keep-alive", "upgrade", "proxy-connection", "te", "trailer", "http2-settings", "connection"] {
            assert!(!headers.contains_key(name), "{path}: {name}");
        }
    }
}

// js: mitm-drain.test.js:37
#[tokio::test(flavor = "local")]
async fn a_draining_proxy_refuses_what_comes_through_a_tunnel() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "{}")).await;
    let t = terminating(&upstream, json!([claude("a")]), json!({"proxy": {"apiKey": "tc-test"}})).await;
    let mut client = RawClient::over(t.open(&["http/1.1"], None).await);
    assert_eq!(t.rig.post("/teamclaude/drain", &[], &json!({})).await.status, 200);
    client.request("POST", "/v1/messages", &[], br#"{"model":"x","messages":[]}"#).await;
    let answer = client.read_response().await.unwrap();
    assert_eq!((answer.status, answer.header("retry-after").as_deref()), (503, Some("5")));
    assert_eq!(answer.header("connection").as_deref(), Some("close"));
    let error = &answer.json()["error"];
    assert_eq!((&error["type"], &error["details"]["error_code"]), (&json!("overloaded_error"), &json!("draining")));
    assert!(upstream.requests().is_empty());
    assert_eq!(t.rig.get("/teamclaude/status", &[]).await.json()["drain"]["inFlight"], 0);
}

#[tokio::test(flavor = "local")]
async fn a_target_that_is_no_path_or_a_connect_goes_nowhere_inside_a_tunnel() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "{}")).await;
    let t = terminating(&upstream, json!([claude("a")]), json!({})).await;
    for target in ["http://evil.example/x", "evil.example", "*"] {
        let mut client = RawClient::over(t.open(&["http/1.1"], None).await);
        client.send(format!("GET {target} HTTP/1.1\r\nhost: localhost\r\n\r\n")).await;
        client.stream.flush().await.unwrap();
        assert_eq!(client.read_response().await.unwrap().status, 400, "{target}");
    }
    assert!(upstream.requests().is_empty());
}

// js: mitm-pin.test.js:216
// js: mitm-pin.test.js:265
#[tokio::test(flavor = "local")]
async fn a_pin_that_names_nobody_is_refused_at_the_connect() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "{}")).await;
    let t = terminating(&upstream, json!([claude("a"), claude("b")]), json!({})).await;
    for unknown in ["nosuch", "a,nosuch"] {
        let refused = connect_with(t.rig.port, &t.target, Some(&pin(unknown))).await.unwrap_err();
        assert_eq!(refused, "HTTP/1.1 407 Proxy Authentication Required", "{unknown}");
    }
    assert_eq!(t.scene.lines("CONNECT localhost: Unknown account pin ").len(), 2);
}

/// The answer to an upgrade sent over a tunnel; the head, and the open channel.
async fn upgrade(
    t: &Terminating,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> (String, RawClient<TlsStream<TcpStream>>) {
    let mut client = RawClient::over(t.open(&["http/1.1"], None).await);
    let mut all = vec![
        ("host", host),
        ("upgrade", "websocket"),
        ("connection", "Upgrade"),
        ("authorization", "Bearer client-own-token"),
    ];
    all.extend_from_slice(headers);
    client.request("GET", path, &all, b"").await;
    (client.read_head().await.unwrap(), client)
}

const WS: &str = "/v1/session_ingress/ws/abc";

// js: mitm-upgrade-host.test.js:103
// js: mitm-upgrade-host.test.js:118
// js: mitm-upgrade-host.test.js:134
// js: mitm-upgrade-host.test.js:152
// js: overage-headers.test.js:697
// js: overage-headers.test.js:705
// js: chatgpt-passthrough.test.js:203
#[tokio::test(flavor = "local")]
async fn an_upgrade_in_a_tunnel_is_relayed_to_its_own_host_or_refused() {
    let upstream = FakeUpstream::start(|_| {
        Reply::raw(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             anthropic-ratelimit-unified-overage-disabled-reason: org_level_disabled\r\n\
             anthropic-ratelimit-unified-upgrade-paths: extra_usage\r\n\
             anthropic-ratelimit-unified-5h-status: allowed\r\n\r\nhello",
        )
    })
    .await;
    let extra = json!({"mitm": {"http1Only": true}, "stripOverageHeaders": true,
        "proxy": {"usageDimensions": [{"name": "project", "header": "x-tc-project"}]}});
    let t = terminating(&upstream, json!([claude("a"), codex("c")]), extra).await;
    let sent = [
        ("x-tc-project", "private/repo"),
        ("x-tc-other", "kept"),
        ("proxy-authorization", "Basic cHJveHk6a2V5"),
        ("keep-alive", "timeout=5"),
        ("sec-websocket-key", "test-ws-key"),
        ("sec-websocket-version", "13"),
    ];
    let (head, mut channel) = upgrade(&t, &t.target, WS, &sent).await;
    assert!(head.starts_with("HTTP/1.1 101 Switching Protocols") && !head.contains("overage"), "{head}");
    assert!(!head.contains("upgrade-paths") && head.contains("anthropic-ratelimit-unified-5h-status: allowed"));
    assert_eq!(channel.read_exactly(5).await, b"hello");
    let seen = &upstream.requests()[0];
    assert_eq!((seen.header("host"), seen.path.as_str()), (Some(t.target.as_str()), WS));
    for (name, value) in [
        ("authorization", Some("Bearer client-own-token")),
        ("x-tc-project", None),
        ("x-tc-other", Some("kept")),
        ("proxy-authorization", None),
        ("keep-alive", None),
        ("upgrade", Some("websocket")),
        ("connection", Some("Upgrade")),
        ("sec-websocket-key", Some("test-ws-key")),
        ("sec-websocket-version", Some("13")),
    ] {
        assert_eq!(seen.header(name), value, "{name}");
    }

    let (head, mut channel) = upgrade(&t, "evil.example", WS, &[]).await;
    assert!(head.starts_with("HTTP/1.1 421 "), "{head}");
    assert!(channel.read_to_end().await.is_empty());
    assert_eq!(t.scene.lines("refusing a WebSocket Upgrade for host \"evil.example\"").len(), 1);
    // Codex inference would run on the client's own login; refused, the client falls back to HTTPS.
    let (head, _) = upgrade(&t, CHATGPT, "/backend-api/codex/responses", &[]).await;
    assert!(head.starts_with("HTTP/1.1 501 "), "{head}");
    assert_eq!(t.scene.lines("refusing a codex WebSocket for /backend-api/codex/responses").len(), 1);
    assert_eq!(upstream.requests().len(), 1);

    t.rig.config.borrow_mut()["stripOverageHeaders"] = Value::Null;
    let (head, _) = upgrade(&t, &t.target, WS, &[]).await;
    assert!(
        head.contains("overage-disabled-reason: org_level_disabled") && head.contains("upgrade-paths: extra_usage")
    );
}

#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_ends_its_tunnel() {
    let upstream = FakeUpstream::start(|_| Reply::sse().chunk("event: a\n\n").stall()).await;
    let t = terminating(&upstream, json!([claude("a")]), json!({})).await;
    let mut client = RawClient::over(t.open(&["http/1.1"], None).await);
    client.request("GET", "/v1/code/stream", &[], b"").await;
    client.read_until("event: a").await;
    assert_eq!(t.rig.server.connection_count(), 1, "the tunnel is a connection of the proxy");
    drop(client);
    upstream.all_closed().await;
    crate::support::eventually("the tunnel to end", || t.rig.server.connection_count() == 0).await;
}

// ── A host that a reload starts intercepting ─────────────────

fn keyed(name: &str, more: Value) -> Value {
    let mut account =
        json!({"id": format!("id-{name}"), "name": name, "type": "apikey", "apiKey": format!("k-{name}")});
    account.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    account
}

fn subscription(name: &str, more: Value) -> Value {
    let mut account = claude(name);
    account["id"] = json!(format!("id-{name}"));
    account.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    account
}

fn codex_key(name: &str) -> Value {
    keyed(name, json!({"provider": "codex"}))
}

fn anthropic_only() -> Value {
    json!([keyed("claude-a", json!({}))])
}

fn with_codex() -> Value {
    json!([keyed("claude-a", json!({})), codex_key("codex-c")])
}

fn fleet(accounts: Value) -> Value {
    json!({"proxy": {}, "upstream": DEFAULT_UPSTREAM, "accounts": accounts})
}

/// What a login and `POST /teamclaude/reload` do.
async fn reload_with(config: &LiveConfig, manager: &AccountManager, accounts: Value) {
    let mut disk = config.borrow().clone();
    disk["accounts"] = accounts;
    sync_accounts_from_disk(&disk, config, manager).await;
}

/// The real chatgpt.com, with a certificate of its own.
struct StandIn {
    upstream: FakeUpstream,
    ca: Arc<CertChain>,
}

const REAL: &str = "the real host";

async fn stand_in() -> StandIn {
    let ca = chain(&[CHATGPT]);
    let upstream = FakeUpstream::start_tls(&ca.leaf_cert_pem, &ca.leaf_key_pem, |_| Reply::full(200, &[], REAL)).await;
    StandIn { upstream, ca }
}

impl StandIn {
    fn target(&self) -> String {
        format!("{CHATGPT}:{}", self.upstream.port)
    }

    /// What a client that trusts only the real host's CA gets through the proxy.
    async fn through(&self, port: u16) -> String {
        let tunnel = connect_with(port, &self.target(), None).await.unwrap();
        let mut client = RawClient::over(tls_over(tunnel, CHATGPT, &self.ca.ca_cert_pem, &[]).await.unwrap());
        client.request("GET", "/", &[], b"").await;
        client.read_response().await.unwrap().text()
    }

    /// The names on the certificate a client of the proxy's CA is shown, or the refusal.
    async fn names(&self, port: u16, ca: &str, account: Option<&str>) -> Result<Vec<String>, String> {
        let tunnel = connect_with(port, &self.target(), account.map(pin).as_deref()).await?;
        Ok(names(&tls_over(tunnel, CHATGPT, ca, &[]).await.map_err(|e| e.to_string())?))
    }
}

// js: mitm-provider-hosts.test.js:282
#[tokio::test(flavor = "local")]
async fn a_host_the_leaf_does_not_name_is_tunnelled_after_a_reload() {
    let real = stand_in().await;
    let scene = scene(&[CHATGPT]);
    let ours = chain(&ANTHROPIC);
    store(&scene.home, &ours);
    let rig = server_for(fleet(anthropic_only())).await;
    reload_with(&rig.config, &rig.manager, with_codex()).await;
    assert_eq!(host_mode(CHATGPT, &rig.config.borrow()), HostMode::Rewrite);
    // The leaf is read only now, and is still the one under the CA that running clients trust.
    let tunnel = connect_with(rig.port, "api.anthropic.com:443", None).await.unwrap();
    let shown = names(&tls_over(tunnel, "api.anthropic.com", &ours.ca_cert_pem, &[]).await.unwrap());
    assert_eq!(shown, ANTHROPIC);
    assert_eq!(scene.home.dir.read(CA_CERT), ours.ca_cert_pem);
    for _ in 0..2 {
        assert_eq!(real.through(rig.port).await, REAL);
    }
    let said = scene.lines("tunnelling chatgpt.com");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("own login, until the proxy restarts"));
}

// js: mitm-provider-hosts.test.js:318
// js: mitm-provider-hosts.test.js:432
#[tokio::test(flavor = "local")]
async fn a_host_the_leaf_names_is_intercepted_also_after_it_was_gone() {
    let real = stand_in().await;
    let scene = scene(&[CHATGPT, TEST_HOST]);
    let ours = chain(&BOTH);
    store(&scene.home, &ours);
    let rig = server_for(fleet(with_codex())).await;
    assert_eq!(real.names(rig.port, &ours.ca_cert_pem, None).await.unwrap(), BOTH);
    let tunnel = connect_with(rig.port, &format!("{TEST_HOST}:{}", real.upstream.port), None).await.unwrap();
    let mut client = RawClient::over(tls_over(tunnel, TEST_HOST, &ours.ca_cert_pem, &[]).await.unwrap());
    client.request("GET", "/", &[], b"").await;
    assert!(client.read_response().await.unwrap().text().contains("mitm-proxy-ok"));

    reload_with(&rig.config, &rig.manager, anthropic_only()).await;
    assert_eq!(host_mode(CHATGPT, &rig.config.borrow()), HostMode::Tunnel);
    assert_eq!(real.through(rig.port).await, REAL);
    reload_with(&rig.config, &rig.manager, with_codex()).await;
    assert_eq!(real.names(rig.port, &ours.ca_cert_pem, None).await.unwrap(), BOTH);
    assert!(scene.lines("tunnelling").is_empty());
}

// js: mitm-provider-hosts.test.js:342
// js: mitm-provider-hosts.test.js:370
#[tokio::test(flavor = "local")]
async fn a_host_a_reload_adds_is_intercepted_when_the_leaf_names_it() {
    let real = stand_in().await;
    let scene = scene(&[CHATGPT]);
    // From an earlier start that had a Codex account; or made by `teamclaude env` after the reload, since the server
    // reads its leaf at the first intercepted CONNECT.
    for stored_first in [true, false] {
        let ours = chain(&BOTH);
        for name in [CA_CERT, LEAF_CERT, LEAF_KEY] {
            let _ = std::fs::remove_file(scene.home.dir.join(name));
        }
        if stored_first {
            store(&scene.home, &ours);
        }
        let rig = server_for(fleet(anthropic_only())).await;
        reload_with(&rig.config, &rig.manager, with_codex()).await;
        if !stored_first {
            store(&scene.home, &ours);
        }
        let env = ensure_certs(&mitm_hosts(&fleet(with_codex())), true).await.unwrap();
        assert_eq!((env.renewal, &env.ca_cert_pem), (None, &ours.ca_cert_pem));
        assert_eq!(real.names(rig.port, &ours.ca_cert_pem, None).await.unwrap(), BOTH);
        // A pin is judged only when the leaf does not name the host.
        assert_eq!(real.names(rig.port, &ours.ca_cert_pem, Some("codex-c")).await.unwrap(), BOTH);
    }
    assert!(scene.lines("tunnelling").is_empty() && scene.lines("refused").is_empty());
}

// js: mitm-provider-hosts.test.js:400
#[tokio::test(flavor = "local")]
async fn a_pin_the_pool_would_serve_there_is_refused_and_not_tunnelled() {
    let real = stand_in().await;
    let scene = scene(&[CHATGPT]);
    store(&scene.home, &chain(&ANTHROPIC));
    let others = [
        subscription("claude-o", json!({})),
        keyed("gw", json!({"upstream": "https://gateway.test"})),
        json!({"id": "id-backend", "name": "backend", "type": "oauth", "accessToken": "t", "upstream": "https://backend.test"}),
    ];
    let list = |more: &[Value]| {
        let mut all = vec![keyed("claude-a", json!({}))];
        all.extend(others.iter().chain(more).cloned());
        Value::Array(all)
    };
    let rig = server_for(fleet(list(&[]))).await;
    let added = [
        codex_key("codex-c"),
        subscription("codex-o", json!({"provider": "codex"})),
        subscription("codex-x", json!({"provider": "codex", "disabled": true})),
    ];
    reload_with(&rig.config, &rig.manager, list(&added)).await;
    let ask = async |account: &str| real.names(rig.port, &real.ca.ca_cert_pem, Some(account)).await;
    let refused = ["codex-c", "codex-o", "codex-x", "gw", "codex-c,claude-o", "claude-a,gw"];
    for account in refused {
        assert_eq!(ask(account).await.unwrap_err(), "HTTP/1.1 503 Service Unavailable", "{account}");
    }
    assert_eq!(ask("no-such-account").await.unwrap_err(), "HTTP/1.1 407 Proxy Authentication Required");
    for account in ["claude-o", "claude-a", "backend"] {
        assert_eq!(ask(account).await.unwrap(), [CHATGPT], "{account}");
    }
    assert_eq!(scene.lines("refused for pin").len(), refused.len());
}

// js: mitm-provider-hosts.test.js:457
#[tokio::test(flavor = "local")]
async fn a_fallback_that_the_policy_refuses_is_not_reported_as_a_tunnel() {
    let real = stand_in().await;
    let scene = scene(&[CHATGPT]);
    store(&scene.home, &chain(&ANTHROPIC));
    let rig = server_for(fleet(anthropic_only())).await;
    reload_with(&rig.config, &rig.manager, with_codex()).await;
    let resolve = |ip: &str| scene.addresses.borrow_mut().insert(CHATGPT.into(), ip.parse().unwrap());
    resolve("0.0.0.0");
    let refused = connect_with(rig.port, &real.target(), None).await.unwrap_err();
    assert_eq!(refused, "HTTP/1.1 403 Forbidden");
    resolve("127.0.0.1");
    let own = connect_with(rig.port, &format!("{CHATGPT}:{}", rig.port), None).await.unwrap_err();
    assert_eq!(own, "HTTP/1.1 403 Forbidden", "a loop, seen after the dial");
    assert!(scene.lines("tunnelling").is_empty());
    assert_eq!(real.through(rig.port).await, REAL);
    assert_eq!(scene.lines("tunnelling chatgpt.com").len(), 1);
}

// ── The CONNECT handler over a leaf the test controls ────────

struct ConnectsOnly(Rc<ConnectHandler>);

impl Handler for ConnectsOnly {
    fn request(self: Rc<Self>, _req: Request, res: Response) -> LocalBoxFuture<'static, ()> {
        res.end();
        Box::pin(async {})
    }

    fn connect(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        Box::pin(self.0.clone().handle(handshake))
    }
}

/// A server for CONNECT alone; its log.
async fn connects(config: &LiveConfig, manager: Rc<AccountManager>, ensure_leaf: EnsureLeaf) -> (u16, Calls) {
    let log = Calls::default();
    let lines = log.clone();
    let handler = ConnectHandler::new(ConnectOptions {
        context: Rc::new(ProxyContext::new(manager, config.clone())),
        ensure_leaf,
        leaf_hosts: Some(strings(&["api.anthropic.com"])),
        log: Rc::new(move |line| lines.push(line)),
    });
    let server = Server::new(Rc::new(ConnectsOnly(handler)), ServerOptions::default());
    allow_loopback_forward(&server.info());
    (server.listen(0, "127.0.0.1").await.unwrap().port(), log)
}

fn manager_of(accounts: &Value) -> Rc<AccountManager> {
    AccountManager::new(accounts.as_array().unwrap(), json!(0.98), ManagerOptions::default())
}

fn leaf_of(chain: &CertChain) -> Rc<Leaf> {
    Leaf::new(chain.leaf_cert_pem.clone(), chain.leaf_key_pem.clone())
}

// js: mitm-provider-hosts.test.js:488
#[tokio::test(flavor = "local")]
async fn a_leaf_that_cannot_be_loaded_is_one_that_names_nothing() {
    let real = stand_in().await;
    let _scene = scene(&[CHATGPT]);
    // The config has a row the pool was not given, so a place in one list is another account in the other.
    let mut rows = vec![json!({"id": "id-nt", "name": "no-token", "type": "oauth", "provider": "codex"})];
    rows.extend(with_codex().as_array().unwrap().clone());
    let config = live(fleet(Value::Array(rows)));
    let (loads, leaf) = (Rc::new(Cell::new(0)), Rc::new(RefCell::new(None::<Rc<Leaf>>)));
    let (count, held) = (loads.clone(), leaf.clone());
    let ensure: EnsureLeaf = Rc::new(move || {
        count.set(count.get() + 1);
        let leaf = held.borrow().clone();
        Box::pin(async move { leaf.ok_or_else(|| Error::new("EROFS: read-only file system")) })
    });
    let (port, log) = connects(&config, manager_of(&with_codex()), ensure).await;
    let lines = |part: &str| -> Vec<String> {
        log.all().iter().filter_map(Value::as_str).filter(|l| l.contains(part)).map(str::to_string).collect()
    };
    assert_eq!(real.through(port).await, REAL);
    let refused = real.names(port, &real.ca.ca_cert_pem, Some("codex-c")).await.unwrap_err();
    assert_eq!((refused.as_str(), loads.get()), ("HTTP/1.1 503 Service Unavailable", 2));
    for said in ["tunnelling chatgpt.com", "refused for pin"] {
        assert!(lines(said)[0].contains("this proxy's certificate could not be loaded (EROFS"), "{said}");
    }
    // Once it loads, that it does not name the host is a reason of its own.
    leaf.replace(Some(leaf_of(&chain(&ANTHROPIC))));
    assert_eq!(real.through(port).await, REAL);
    let said = lines("tunnelling chatgpt.com");
    assert!(said.len() == 2 && said[1].contains("does not name it"), "{said:?}");
}

// js: mitm-provider-hosts.test.js:537
#[tokio::test(flavor = "local")]
async fn a_pin_is_judged_before_the_leaf_loads() {
    let real = stand_in().await;
    let _scene = scene(&[CHATGPT]);
    let claude_o = subscription("claude-o", json!({}));
    let rows = |names: &[&str]| -> Value {
        names
            .iter()
            .map(|n| {
                if *n == "claude-o" {
                    claude_o.clone()
                } else if n.starts_with("codex") {
                    codex_key(n)
                } else {
                    keyed(n, json!({}))
                }
            })
            .collect()
    };
    let leaf = leaf_of(&chain(&ANTHROPIC));
    for (account, after) in [
        ("codex-c", rows(&["claude-a", "claude-o", "codex-d"])),
        ("codex-c,codex-d", rows(&["claude-a", "codex-c", "claude-o"])),
    ] {
        let accounts = rows(&["claude-a", "codex-c", "claude-o", "codex-d"]);
        let config = live(fleet(accounts.clone()));
        let manager = manager_of(&accounts);
        let (entered, release) = (Gate::new(), Gate::new());
        let (enter, held, leaf) = (entered.clone(), release.clone(), leaf.clone());
        let ensure: EnsureLeaf = Rc::new(move || {
            enter.open();
            let (held, leaf) = (held.clone(), leaf.clone());
            Box::pin(async move {
                held.opened().await;
                Ok(leaf)
            })
        });
        let (port, _log) = connects(&config, manager.clone(), ensure).await;
        let reload = async {
            entered.opened().await;
            reload_with(&config, &manager, after).await;
            let now = resolve_connect_pin(&asking(Some(&pin(account))), &manager, &json!({}));
            assert!(now.error.is_some(), "the reload took {account} away");
            release.open();
        };
        let asked = real.names(port, &real.ca.ca_cert_pem, Some(account));
        let (answer, ()) = within("the CONNECT", async { tokio::join!(asked, reload) }).await;
        assert_eq!(answer.unwrap_err(), "HTTP/1.1 503 Service Unavailable", "{account}");
    }
    assert_eq!(real.upstream.connections(), 0);
}

#[tokio::test(flavor = "local")]
async fn a_leaf_is_loaded_once_and_a_failure_is_not_remembered() {
    let home = TempHome::new();
    let source = leaf_source(strings(&["api.anthropic.com"]));
    // A file where the directory should be: nothing can be written.
    let blocked = home.dir.write("file", "x");
    let scope = crate::env::scoped(&[("TEAMCLAUDE_CONFIG", blocked.join("config.json").to_str())]);
    assert!(source().await.is_err());
    drop(scope);
    store(&home, &chain(&ANTHROPIC));
    let (one, two) = tokio::join!(source(), source());
    let one = one.unwrap();
    assert!(Rc::ptr_eq(&one, &two.unwrap()));
    let config = one.server_config(false).unwrap();
    assert!(Arc::ptr_eq(&config, &one.server_config(false).unwrap()), "one TLS configuration for all");
    assert_eq!(one.server_config(true).unwrap().alpn_protocols, [b"http/1.1".to_vec()]);
}
