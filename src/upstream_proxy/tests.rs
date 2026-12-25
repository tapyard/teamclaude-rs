use serde_json::json;

use super::*;
use crate::support::{ConnectProxy, FakeUpstream, Reply};
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch, upstream_fetch};

fn proxy(host: &str, port: u16, username: Option<&str>, password: Option<&str>) -> Proxy {
    Proxy { host: host.into(), port, username: username.map(Into::into), password: password.map(Into::into) }
}

fn parse(value: &str) -> Proxy {
    parse_proxy_url(value).unwrap().unwrap()
}

fn resolve(config: &Value, vars: &[(&str, &str)]) -> ResolvedProxy {
    resolve_upstream_proxy_in(config, &|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_string()))
        .unwrap()
}

// ── Parsing ──────────────────────────────────────────────────

// js: upstream-proxy.test.js:16
#[test]
fn parses_the_forms_people_write() {
    assert_eq!(parse("http://host:3128"), proxy("host", 3128, None, None));
    assert_eq!(parse("host:3128"), proxy("host", 3128, None, None));
    assert_eq!(parse("http://u:p@host:8080"), proxy("host", 8080, Some("u"), Some("p")));
    assert_eq!(parse("http://host").port, 8080);
    assert_eq!(parse_proxy_url("").unwrap(), None);
}

#[test]
fn port_80_is_what_it_says() {
    // `URL.port` is empty for it, and the sample then takes 8080.
    assert_eq!(parse("http://host:80").port, 80);
    assert_eq!(parse("u:p@[::1]:80").port, 80);
    assert_eq!(parse("http://[::1]").port, 8080);
}

// js: upstream-proxy.test.js:28
#[test]
fn credentials_survive_percent_encoding() {
    let parsed = parse("http://user%40corp:p%40ss%3Aword@host:3128");
    assert_eq!((parsed.username.as_deref(), parsed.password.as_deref()), (Some("user@corp"), Some("p@ss:word")));
    assert_eq!(parse(&proxy_to_url(&parsed)), parsed);
}

// js: upstream-proxy.test.js:35
#[test]
fn a_wrong_protocol_is_named() {
    let message = |value: &str| parse_proxy_url(value).unwrap_err().message.clone();
    assert!(message("socks5://host:1080").contains("unsupported proxy protocol \"socks5\""));
    let https = message("https://u:p@host");
    assert!(https.contains("unsupported proxy protocol \"https\"") && https.contains("use http://"));
    assert!(!https.contains("u:p@"), "the password stays out of the log");
    assert!(message("http://host:99999").contains("invalid proxy URL"));
    assert!(message("http://host:0").contains("invalid port"));
}

// js: upstream-proxy.test.js:46
#[test]
fn describe_masks_the_password() {
    assert_eq!(describe_proxy(Some(&parse("http://u:secret@host:3128"))), "http://u:***@host:3128");
    assert_eq!(describe_proxy(None), "none");
}

// js: upstream-proxy.test.js:55
#[test]
fn no_proxy_matches_suffixes_on_label_boundaries() {
    for (host, list, expected) in [
        ("api.anthropic.com", "anthropic.com", true),
        ("api.anthropic.com", ".anthropic.com", true),
        ("api.anthropic.com", "example.com,anthropic.com", true),
        ("api.anthropic.com", "example.com", false),
        ("api.anthropic.com", "*", true),
        ("localhost", "localhost:8080", true),
        ("notanthropic.com", "anthropic.com", false),
        ("anthropic.com.", " Anthropic.com. , ", true),
        ("x", " , ", false),
    ] {
        assert_eq!(bypasses_proxy(host, Some(list)), expected, "{host} against {list}");
    }
}

// ── Precedence ───────────────────────────────────────────────

// js: upstream-proxy.test.js:68
#[test]
fn the_config_wins_over_the_environment() {
    let r = resolve(&json!({"upstreamProxy": "cfg:1"}), &[("HTTPS_PROXY", "http://env:2")]);
    assert_eq!((r.source.as_str(), r.proxy.unwrap().host.as_str()), ("config", "cfg"));
}

// js: upstream-proxy.test.js:76
#[test]
fn the_environment_is_honoured_when_the_config_says_nothing() {
    let r = resolve(&json!({}), &[("HTTPS_PROXY", "http://env:3128")]);
    assert_eq!((r.source.as_str(), r.proxy.unwrap().port), ("env:HTTPS_PROXY", 3128));
    assert_eq!(resolve(&json!({}), &[("all_proxy", "http://e:1")]).source, "env:all_proxy");
    assert_eq!(resolve(&json!({}), &[]).proxy, None);
}

// js: upstream-proxy.test.js:84
#[test]
fn false_opts_out_of_the_environment() {
    let r = resolve(&json!({"upstreamProxy": false}), &[("HTTPS_PROXY", "http://env:2")]);
    assert_eq!((r.proxy, r.source.as_str()), (None, "disabled"));
}

// js: upstream-proxy.test.js:90
#[test]
fn proxy_for_host_applies_no_proxy() {
    set_upstream_proxy(resolve(&json!({"upstreamProxy": "p:3128", "noProxy": "internal.example"}), &[]));
    assert_eq!(proxy_for_host("api.anthropic.com").unwrap().host, "p");
    assert_eq!(proxy_for_host("svc.internal.example"), None);
}

// js: upstream-proxy.test.js:98
#[test]
fn an_unset_proxy_falls_back_to_the_environment_on_first_read() {
    reset_upstream_proxy();
    let _env = env::scoped(&[("HTTPS_PROXY", Some("http://fallback:3128"))]);
    assert_eq!(proxy_for_host("api.anthropic.com").unwrap().host, "fallback");
}

// ── The server is not its own proxy (self-proxy.test.js) ─────

const MITM_SHELL: [(&str, &str); 2] =
    [("HTTPS_PROXY", "http://127.0.0.1:3456"), ("NO_PROXY", "localhost,127.0.0.1,::1")];

fn listener(host: &str) -> ListenAddress {
    ListenAddress { host: host.into(), port: 3456 }
}

// js: self-proxy.test.js:20
#[test]
fn a_proxy_that_is_our_own_listener_is_ignored() {
    let r = resolve(&json!({"proxy": {"port": 3456}}), &MITM_SHELL);
    assert_eq!((r.proxy.as_ref(), r.source.as_str()), (None, "self"));
    let (ignored, source) = r.ignored.as_ref().unwrap();
    assert_eq!((ignored.port, source.as_str()), (3456, "env:HTTPS_PROXY"));
    assert_eq!(
        describe_self_proxy(&r).unwrap(),
        "ignored http://127.0.0.1:3456 from HTTPS_PROXY — that address is this server"
    );
}

// js: self-proxy.test.js:30
#[test]
fn every_spelling_of_our_loopback_listener_is_recognised() {
    for host in ["127.0.0.1", "localhost", "LocalHost.", "[::1]", "::1", "127.0.0.2"] {
        assert!(is_self_proxy(host, 3456, Some(&listener("127.0.0.1"))), "{host}");
    }
}

// js: self-proxy.test.js:37
#[test]
fn a_real_proxy_that_resembles_ours_is_left_alone() {
    for (host, port) in [("127.0.0.1", 3128), ("proxy.corp.example", 3456), ("192.168.1.10", 3456)] {
        assert!(!is_self_proxy(host, port, Some(&listener("127.0.0.1"))), "{host}:{port}");
    }
}

// js: self-proxy.test.js:50
#[test]
fn a_wildcard_bind_recognises_loopback() {
    assert!(is_self_proxy("127.0.0.1", 3456, Some(&listener("0.0.0.0"))));
    assert!(is_self_proxy("::1", 3456, Some(&listener("::"))));
    assert!(!is_self_proxy("10.0.0.4", 3456, Some(&listener("0.0.0.0"))));
}

// js: self-proxy.test.js:57
#[test]
fn the_listener_follows_the_rule_the_server_binds_with() {
    let none = |_: &str| None;
    assert_eq!(local_listener_in(&json!({"proxy": {"port": 3456}}), &none), Some(listener("127.0.0.1")));
    let wide = json!({"proxy": {"port": 3456, "host": "0.0.0.0"}});
    assert_eq!(local_listener_in(&wide, &none), Some(listener("0.0.0.0")));
    let env = |name: &str| (name == "TEAMCLAUDE_HOST").then(|| "127.0.0.1".to_string());
    assert_eq!(local_listener_in(&wide, &env), Some(listener("127.0.0.1")));
}

// js: self-proxy.test.js:67
#[test]
fn a_config_without_a_port_claims_nothing() {
    assert_eq!(local_listener_in(&json!({}), &|_| None), None);
    assert!(!is_self_proxy("127.0.0.1", 3456, None));
    let r = resolve(&json!({}), &MITM_SHELL);
    assert_eq!((r.source.as_str(), r.proxy.unwrap().port), ("env:HTTPS_PROXY", 3456));
}

// js: self-proxy.test.js:75
#[test]
fn a_self_pointing_value_in_the_config_is_dropped_too() {
    let r = resolve(&json!({"proxy": {"port": 3456}, "upstreamProxy": "http://localhost:3456"}), &[]);
    assert_eq!((r.proxy.as_ref(), r.source.as_str()), (None, "self"));
    assert!(describe_self_proxy(&r).unwrap().contains("from the config"));
}

// js: self-proxy.test.js:82
#[test]
fn an_ordinary_resolution_has_nothing_to_report() {
    let r = resolve(&json!({"proxy": {"port": 3456}}), &[("HTTPS_PROXY", "http://p:3128")]);
    assert_eq!(describe_self_proxy(&r), None);
    assert_eq!(describe_self_proxy(&ResolvedProxy { source: "none".into(), ..ResolvedProxy::default() }), None);
}

// js: self-proxy.test.js:87
#[test]
fn proxy_for_host_goes_direct_once_the_self_proxy_is_dropped() {
    set_upstream_proxy(resolve(&json!({"proxy": {"port": 3456}}), &MITM_SHELL));
    assert_eq!(proxy_for_host("api.anthropic.com"), None);
}

// ── End to end ───────────────────────────────────────────────

fn patient() -> UpstreamOptions {
    UpstreamOptions { headers_timeout_ms: Some(8000.0), ..UpstreamOptions::default() }
}

fn use_proxy(proxy: &ConnectProxy, credentials: &str, no_proxy: Option<&str>) {
    let url = format!("http://{credentials}127.0.0.1:{}", proxy.port());
    set_upstream_proxy(resolve(&json!({"upstreamProxy": url, "noProxy": no_proxy}), &[]));
}

async fn echo() -> FakeUpstream {
    FakeUpstream::start(|req| Reply::json(200, &json!({"ok": true, "path": req.path}))).await
}

// js: upstream-proxy.test.js:140
#[tokio::test(flavor = "local")]
async fn a_request_is_tunneled_through_the_configured_proxy() {
    let origin = echo().await;
    let proxy = ConnectProxy::start().await;
    use_proxy(&proxy, "", None);
    let res = upstream_fetch(&format!("{}/v1/messages", origin.url()), patient(), None, false).await.unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(res.json().await.unwrap(), json!({"ok": true, "path": "/v1/messages"}));
    assert_eq!(proxy.targets(), [format!("127.0.0.1:{}", origin.port)]);
}

// js: upstream-proxy.test.js:166
#[tokio::test(flavor = "local")]
async fn proxy_credentials_are_offered() {
    let origin = echo().await;
    let proxy = ConnectProxy::start().await;
    use_proxy(&proxy, "bob:s3cret@", None);
    upstream_fetch(&origin.url(), patient(), None, false).await.unwrap();
    assert_eq!(proxy.auth().as_deref(), Some("bob:s3cret"));
}

// js: upstream-proxy.test.js:185
#[tokio::test(flavor = "local")]
async fn control_plane_calls_are_tunneled_too() {
    let origin = FakeUpstream::start(|_| Reply::json(200, &json!({"access_token": "a"}))).await;
    let proxy = ConnectProxy::start().await;
    use_proxy(&proxy, "", None);
    let options = UpstreamOptions { method: "POST".into(), body: Some("{}".into()), ..patient() };
    let res = proxy_fetch(&format!("{}/oauth/token", origin.url()), options).await.unwrap();
    assert!(res.ok());
    assert_eq!(res.json().await.unwrap(), json!({"access_token": "a"}));
    assert_eq!(proxy.targets().len(), 1);
}

// js: upstream-proxy.test.js:208
#[tokio::test(flavor = "local")]
async fn a_bypassed_host_goes_direct() {
    let origin = FakeUpstream::start(|_| Reply::full(200, &[], "direct")).await;
    let proxy = ConnectProxy::start().await;
    use_proxy(&proxy, "", Some("127.0.0.1"));
    let res = upstream_fetch(&origin.url(), patient(), None, false).await.unwrap();
    assert_eq!(res.text().await.unwrap(), "direct");
    assert!(proxy.targets().is_empty());
}

// js: upstream-proxy.test.js:228
#[tokio::test(flavor = "local")]
async fn an_abort_signal_cancels_a_tunneled_request() {
    let origin = FakeUpstream::start(|_| Reply::hang()).await;
    let proxy = ConnectProxy::start().await;
    use_proxy(&proxy, "", None);
    let signal = Some(crate::abort::AbortSignal::timeout(150.0));
    let options = UpstreamOptions { signal, ..UpstreamOptions::default() };
    let err = proxy_fetch(&origin.url(), options).await.unwrap_err();
    assert_eq!(err.name, "TimeoutError");
}

// js: upstream-proxy.test.js:249
#[tokio::test(flavor = "local")]
async fn a_refused_connect_names_the_upstream_proxy() {
    let proxy = FakeUpstream::start(|_| Reply::raw("HTTP/1.1 403 Forbidden\r\n\r\n").close()).await;
    set_upstream_proxy(resolve(&json!({"upstreamProxy": format!("127.0.0.1:{}", proxy.port)}), &[]));
    let err = upstream_fetch("http://198.51.100.7:443/x", patient(), None, false).await.unwrap_err();
    assert_eq!(err.message, "upstream proxy refused CONNECT: HTTP/1.1 403 Forbidden");
}

// js: self-proxy.test.js:118
#[tokio::test(flavor = "local")]
async fn a_request_does_not_loop_back_through_our_own_port() {
    let origin = echo().await;
    let own = ConnectProxy::start().await;
    let url = format!("http://127.0.0.1:{}", own.port());
    set_upstream_proxy(resolve(&json!({"proxy": {"port": own.port()}}), &[("HTTPS_PROXY", url.as_str())]));
    let res = upstream_fetch(&format!("{}/v1/messages", origin.url()), patient(), None, false).await.unwrap();
    assert_eq!(res.json().await.unwrap(), json!({"ok": true, "path": "/v1/messages"}));
    assert!(own.targets().is_empty());
}
