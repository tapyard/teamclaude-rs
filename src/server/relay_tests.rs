use super::super::test_rig::{KEY, NOWHERE, Rig, api_keys, keyed, rig};
use super::*;
use crate::abort::AbortController;
use crate::clock::now_ms;
use crate::console;
use crate::forward_target::allow_loopback_forward;
use crate::support::{FakeUpstream, Gate, RawClient, Received, Reply, closed_port, eventually, within};
use crate::transport::net::override_lookup;

const OWN: (&str, &str) = ("authorization", "Bearer client-own-token");

async fn recording() -> FakeUpstream {
    FakeUpstream::start(|_| Reply::json(200, &json!({"ok": true}))).await
}

fn fleet() -> Value {
    json!([{"name": "a", "type": "oauth", "accessToken": "fleet-token", "refreshToken": "r", "expiresAt": now_ms() + 3_600_000.0}])
}

/// A proxy without a single account: whatever consults the pool fails.
async fn poolless(upstream: &FakeUpstream, proxy: Value) -> Rig {
    rig(json!([]), json!({"proxy": proxy, "upstream": upstream.url()})).await
}

fn last(upstream: &FakeUpstream) -> Received {
    upstream.requests().pop().unwrap()
}

/// A JSON body that arrived as sent, with the client's own credential, on the path as written.
fn assert_own(upstream: &FakeUpstream, path: &str, body: &str) {
    let seen = last(upstream);
    assert_eq!((seen.path.as_str(), seen.header("authorization")), (path, Some(OWN.1)), "{path}");
    assert_eq!(seen.body, body.as_bytes(), "{path}");
}

// js: oauth-client-credential.test.js:65
// js: oauth-client-credential.test.js:83
// js: artifact-frame-relay.test.js:54
// js: artifact-frame-relay.test.js:63
// js: artifact-frame-relay.test.js:78
// js: mcp-servers-relay.test.js:48
// js: remote-control-bridge-relay.test.js:85
#[tokio::test(flavor = "local")]
async fn the_clients_own_plane_keeps_its_credential_and_body() {
    let upstream = recording().await;
    let rig = poolless(&upstream, json!({})).await;
    for path in [
        "/api/oauth/profile",
        "/api/oauth/claude_cli/roles",
        "/api/oauth/files/abc",
        "/api/oauth/file_upload",
        "/api/claude_cli/bootstrap?entrypoint=cli",
        "/api/claude_code/policy_limits",
        "/api/claude_code_grove",
        "/api/claude_code_penguin_mode",
        "/mcp-registry/v0/servers?limit=100",
        "/api/web/domain_info?domain=example.com",
        "/api/frame/frames",
        "/api/frame/abc123",
        "/v1/mcp_servers?limit=1000&include_additional_installs=true",
        "/v1/mcp_servers/mcpsrv_abc",
        "/v1/environments/env_01/work/poll",
        "/v1/environments/env_01/work/poll?reclaim_older_than_ms=5000",
        "/v1/sessions?beta=true",
        "/v1/sessions/session_01",
    ] {
        assert_eq!(rig.get(path, &[OWN]).await.status, 200, "{path}");
        assert_own(&upstream, path, "");
    }
    let body = r#"{"jsonrpc":"2.0","id":1,"slug":"abc123"}"#;
    for path in [
        "/api/eval/sdk-test",
        "/api/eval-authed/sdk-test",
        "/api/artifacts/mcp",
        "/api/frame/deploy/prepare",
        "/api/frame/deploy/direct",
        "/v1/environments/bridge",
        "/v1/environments/env_01/work/work_01/ack",
        "/v1/environments/env_01/work/work_01/heartbeat",
        "/v1/environments/env_01/bridge/reconnect",
        "/v1/environments/bridge/env_01/offline",
        "/v1/sessions",
        "/v1/sessions/session_01/events",
        "/v2/session_ingress/shttp/mcp/session_01",
        "/v2/ccr-sessions/-/meta/mcp",
    ] {
        assert_eq!(rig.send("POST", path, &[OWN], body).await.status, 200, "{path}");
        assert_own(&upstream, path, body);
        assert_eq!(last(&upstream).method, "POST");
    }
}

// js: oauth-client-credential.test.js:105
#[tokio::test(flavor = "local")]
async fn a_preferred_gateway_gets_inference_and_no_policy_request() {
    let (upstream, gateway) = (recording().await, recording().await);
    let accounts = json!([{"name": "gateway", "type": "apikey", "apiKey": "gateway-key", "upstream": gateway.url()}]);
    let rig = rig(accounts, json!({"upstream": upstream.url()})).await;
    assert_eq!(rig.get("/api/claude_code/policy_limits", &[OWN]).await.status, 200);
    assert_own(&upstream, "/api/claude_code/policy_limits", "");
    assert!(gateway.requests().is_empty());
    let message = json!({"model": "test-model", "messages": []});
    assert_eq!(rig.post("/v1/messages", &[OWN], &message).await.status, 200);
    let seen = last(&gateway);
    assert_eq!((seen.header("x-api-key"), seen.header("authorization")), (Some("gateway-key"), None));
    assert_eq!(upstream.requests().len(), 1);
}

// js: oauth-client-credential.test.js:132
// js: oauth-client-credential.test.js:148
// js: oauth-client-credential.test.js:162
// js: oauth-client-credential.test.js:221
// js: oauth-client-credential.test.js:242
// js: oauth-client-credential.test.js:273
// js: remote-control-bridge-relay.test.js:131
#[tokio::test(flavor = "local")]
async fn the_boundary_of_the_plane_holds_in_every_spelling() {
    let upstream = recording().await;
    let rig = rig(fleet(), json!({"upstream": upstream.url()})).await;
    for path in ["/api/claude_code/policy_limits", "/api/web/domain_info?domain=example.com"] {
        assert_eq!(rig.get(path, &[]).await.status, 200);
        let seen = last(&upstream);
        assert_eq!((seen.path.as_str(), seen.header("authorization"), seen.header("x-api-key")), (path, None, None));
    }
    for path in [
        "/%61pi/oauth/profile",
        "/api/oauth%2fprofile",
        "/api/oauth%2Fprofile",
        "/%76%31/code/sessions/abc/worker/events/stream",
        "/%61pi/frame/deploy/prepare",
        "/%61pi/eval/sdk-test",
        "/api/eval-authed%2fsdk-test",
        "/api/claude_code%2fpolicy_limits",
        "/%61pi%5coauth/profile",
    ] {
        assert_eq!(rig.get(path, &[OWN]).await.status, 200, "{path}");
        assert_own(&upstream, path, "");
    }
    // The URL parser folds a backslash on the way out.
    for (path, sent) in [
        ("/api\\oauth\\profile", "/api/oauth/profile"),
        ("/api/oauth\\profile", "/api/oauth/profile"),
        ("/v1\\code/sessions/abc/worker/events/stream", "/v1/code/sessions/abc/worker/events/stream"),
    ] {
        assert_eq!(rig.get(path, &[OWN]).await.status, 200, "{path}");
        assert_own(&upstream, sent, "");
    }
    for path in [
        "/api/eval-other/sdk-test",
        "/api/claude_code/policy_limits_extra",
        "/api/claude_code_inference",
        "/api/web/domain_info_other",
        "/v1/messages",
        "/api/oauth%252fprofile",
        "/v1/sessionsX",
        "/v1/environmentsX/bridge",
        "/api/auth/trusted_devicesX",
    ] {
        assert_eq!(rig.get(path, &[OWN]).await.status, 200, "{path}");
        assert_eq!(last(&upstream).header("authorization"), Some("Bearer fleet-token"), "{path}");
    }
}

// js: oauth-client-credential.test.js:345
// js: oauth-client-credential.test.js:360
// js: oauth-client-credential.test.js:380
// js: oauth-client-credential.test.js:395
#[tokio::test(flavor = "local")]
async fn the_control_plane_goes_to_the_pool_only_by_the_exact_setting() {
    let upstream = recording().await;
    let pool = rig(fleet(), json!({"proxy": {"controlPlane": "pool"}, "upstream": upstream.url()})).await;
    for path in [
        "/api/claude_cli/bootstrap?entrypoint=cli",
        "/api/claude_code/policy_limits",
        "/api/claude_code_grove",
        "/api/claude_code_penguin_mode",
        "/api/eval/sdk-test",
        "/api/eval-authed/sdk-test",
        "/mcp-registry/v0/servers?limit=100",
        "/api/web/domain_info?domain=example.com",
    ] {
        assert_eq!(pool.get(path, &[OWN]).await.status, 200, "{path}");
        assert_eq!(last(&upstream).header("authorization"), Some("Bearer fleet-token"), "{path}");
    }
    let body = r#"{"attributes":{"id":"test-client"}}"#;
    assert_eq!(pool.send("POST", "/api/eval/sdk-test", &[OWN], body).await.status, 200);
    let seen = last(&upstream);
    assert_eq!((seen.header("authorization"), &seen.body[..]), (Some("Bearer fleet-token"), body.as_bytes()));
    let no_pool = poolless(&upstream, json!({"controlPlane": "pool"})).await;
    for path in ["/api/oauth/profile", "/v1/code/sessions/abc/worker/events/stream", "/v1/mcp_servers?limit=1000"] {
        assert_eq!(no_pool.get(path, &[OWN]).await.status, 200, "{path}");
        assert_own(&upstream, path, "");
    }
    for setting in [json!("client"), json!("Pool"), json!(true)] {
        let rig = poolless(&upstream, json!({"controlPlane": setting})).await;
        assert_eq!(rig.get("/api/claude_cli/bootstrap", &[OWN]).await.status, 200, "{setting}");
        assert_own(&upstream, "/api/claude_cli/bootstrap", "");
    }
}

// js: remote-control-bridge-relay.test.js:105
#[tokio::test(flavor = "local")]
async fn a_device_enrolls_under_the_clients_login_despite_pool_mode_and_a_pin() {
    let upstream = recording().await;
    let manager = AccountManager::new(&[], json!(0.98), crate::account_manager::ManagerOptions::default());
    let config = json!({"proxy": {"controlPlane": "pool"}, "upstream": upstream.url()});
    let context = Rc::new(super::super::ProxyContext::new(manager, crate::config::live(config)));
    let body = r#"{"display_name":"Claude Code test device"}"#;
    for path in
        ["/api/auth/trusted_devices", "/api/auth/trusted_devices?beta=true", "/api/auth/trusted_devices/device_01"]
    {
        let headers = Headers::from([OWN, ("content-type", "application/json"), ("content-length", "42")]);
        let req = Request::detached("POST", path, headers, ByteStream::from_chunks([body]));
        let (res, mut client) = Response::detached();
        super::super::handle_tunnelled(context.clone(), req, res, Some("must-not-be-consulted"), None).await;
        assert_eq!(client.head().await.unwrap().0, 200, "{path}");
        assert_own(&upstream, path, body);
    }
}

// js: remote-control-relay.test.js:30
// js: remote-control-relay.test.js:63
// js: remote-control-relay.test.js:203
#[tokio::test(flavor = "local")]
async fn a_relayed_stream_moves_at_once_and_dies_with_its_upstream() {
    let gate = Gate::new();
    let held = gate.clone();
    let upstream = FakeUpstream::start(move |req| match req.path.as_str() {
        "/v1/code/whole" => Reply::sse().chunk("event: ping\n\n").end(),
        _ => Reply::sse().chunk("event: hello\n\n").wait(&held).reset(),
    })
    .await;
    let rig = poolless(&upstream, json!({})).await;
    let whole = rig.get("/v1/code/whole", &[OWN]).await;
    assert_eq!((whole.status, whole.text().as_str(), whole.complete), (200, "event: ping\n\n", true));

    let mut client = RawClient::connect(rig.port).await;
    // The request goes on while the answer streams: its body has not come yet.
    client.send("POST /v1/code/sessions/abc/worker/events/stream HTTP/1.1\r\nhost: x\r\ntransfer-encoding: chunked\r\n\r\n2\r\n{}\r\n").await;
    client.send("0\r\n\r\n").await;
    client.read_until("event: hello").await;
    gate.open();
    let rest = String::from_utf8(client.read_to_end().await).unwrap();
    assert!(!rest.contains("0\r\n\r\n"), "cut, not ended: {rest:?}");
}

#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_a_relay_closes_the_upstream() {
    let _printed = console::capture();
    let upstream = FakeUpstream::start(|req| match req.path.as_str() {
        "/v1/code/open" => Reply::sse().chunk("event: hello\n\n").stall(),
        _ => Reply::hang(),
    })
    .await;
    let rig = poolless(&upstream, json!({})).await;
    for (n, path) in ["/v1/code/open", "/v1/code/silent"].into_iter().enumerate() {
        let mut client = RawClient::connect(rig.port).await;
        client.request("GET", path, &[OWN], b"").await;
        upstream.received(n + 1).await;
        if n == 0 {
            client.read_until("event: hello").await;
        }
        drop(client);
        upstream.all_closed().await;
    }
}

#[tokio::test(flavor = "local")]
async fn a_get_goes_without_a_body_and_without_the_length_of_one() {
    let upstream = recording().await;
    let rig = poolless(&upstream, json!({})).await;
    allow_loopback_forward(&rig.server.info());
    for path in ["/v1/code/a".to_string(), format!("{}/plain", upstream.url())] {
        assert_eq!(rig.send("GET", &path, &[], "GET /smuggled HTTP/1.1\r\n\r\n").await.status, 200);
        let seen = last(&upstream);
        assert!(seen.header("content-length").is_none() && seen.body.is_empty(), "{path}");
        assert_eq!(rig.send("DELETE", &path, &[], "").await.status, 200);
        assert!(last(&upstream).header("transfer-encoding").is_none(), "{path}");
    }
    assert!(upstream.requests().iter().all(|r| r.path != "/smuggled"));
}

// js: chatgpt-passthrough.test.js:27
#[test]
fn a_foreign_hosts_other_requests_pass_through_and_nothing_else() {
    let claude = json!({"name": "a", "type": "oauth", "accessToken": "T-a"});
    let codex = json!({"name": "c", "type": "oauth", "accessToken": "T-c", "provider": "codex", "accountId": "acct-c"});
    let config = json!({"upstream": "https://api.anthropic.com", "accounts": [claude, codex]});
    let manager = |accounts: Value| {
        AccountManager::new(
            accounts.as_array().unwrap(),
            json!(0.98),
            crate::account_manager::ManagerOptions::default(),
        )
    };
    let nobody = manager(json!([]));
    let origin = |authority: Option<&str>, url: &str| client_passthrough_origin(authority, url, &config, &nobody);
    for (authority, url) in [
        ("chatgpt.com", "/backend-api/wham/accounts/check"),
        ("chatgpt.com:443", "/backend-api/ps/plugins/featured"),
        ("CHATGPT.COM.", "/backend-api/wham/settings/user"),
    ] {
        assert_eq!(origin(Some(authority), url).as_deref(), Some("https://chatgpt.com"), "{authority}{url}");
    }
    for (authority, url) in [
        (Some("chatgpt.com"), "/backend-api/codex/responses"),
        (Some("chatgpt.com"), "/backend-api/codex"),
        (Some("api.anthropic.com"), "/v1/messages"),
        (Some("api.anthropic.com"), "/backend-api/wham/accounts/check"),
        (Some("127.0.0.1:3456"), "/backend-api/wham/accounts/check"),
        (None, "/backend-api/wham/accounts/check"),
        (Some(""), "/x"),
        (Some("a b"), "/x"),
        (Some("ab.chatgpt.com"), "/x"),
        (Some("chatgpt.com.evil.test"), "/x"),
    ] {
        assert_eq!(origin(authority, url), None, "{authority:?}{url}");
    }
    let check = "/backend-api/wham/accounts/check";
    let without = json!({"accounts": [claude]});
    assert_eq!(client_passthrough_origin(Some("chatgpt.com"), check, &without, &nobody), None);
    let mut behind = codex.clone();
    behind["upstream"] = json!("http://127.0.0.1:4000");
    let gateway = manager(json!([claude, behind]));
    let origin = client_passthrough_origin(Some("chatgpt.com"), check, &config, &gateway);
    assert_eq!(origin.as_deref(), Some("http://127.0.0.1:4000"));
}

// js: chatgpt-passthrough.test.js:90
// js: chatgpt-passthrough.test.js:113
#[tokio::test(flavor = "local")]
async fn a_codex_clients_other_calls_reach_its_host_with_its_own_login() {
    let upstream = recording().await;
    let accounts = json!([
        {"name": "a", "type": "oauth", "accessToken": "T-a"},
        {"name": "c", "type": "oauth", "accessToken": "T-c", "provider": "codex", "accountId": "acct-c", "upstream": upstream.url()},
    ]);
    let config = json!({"upstream": NOWHERE, "accounts": accounts,
        "proxy": {"apiKey": "tc-test", "usageDimensions": [{"name": "project", "header": "x-tc-project"}]}});
    let rig = rig(accounts, config).await;
    let headers = [
        KEY,
        ("host", "chatgpt.com"),
        OWN,
        ("chatgpt-account-id", "client-acct"),
        ("x-tc-project", "private/repo"),
        ("x-tc-other", "kept"),
    ];
    assert_eq!(rig.get("/backend-api/wham/accounts/check", &headers).await.status, 200);
    assert_own(&upstream, "/backend-api/wham/accounts/check", "");
    let seen = last(&upstream);
    assert_eq!((seen.header("chatgpt-account-id"), seen.header("x-tc-project")), (Some("client-acct"), None));
    assert_eq!((seen.header("x-tc-other"), seen.header("x-api-key")), (Some("kept"), None));
    let body = r#"{"theme":"dark"}"#;
    let post = [KEY, ("host", "chatgpt.com:443"), OWN];
    assert_eq!(rig.send("POST", "/backend-api/wham/settings/user", &post, body).await.status, 200);
    assert_own(&upstream, "/backend-api/wham/settings/user", body);
}

// js: chatgpt-passthrough.test.js:133
// js: chatgpt-passthrough.test.js:150
#[tokio::test(flavor = "local")]
async fn codex_inference_and_the_anthropic_host_stay_the_pools() {
    let (codex, anthropic) = (recording().await, recording().await);
    let accounts = json!([
        {"name": "a", "type": "oauth", "accessToken": "T-a", "expiresAt": now_ms() + 3_600_000.0},
        {"name": "c", "type": "oauth", "accessToken": "T-c", "expiresAt": now_ms() + 3_600_000.0, "provider": "codex",
            "accountId": "acct-c", "upstream": codex.url()},
    ]);
    let config = json!({"upstream": anthropic.url(), "accounts": accounts, "proxy": {"apiKey": "tc-test"}});
    let rig = rig(accounts, config).await;
    let ask = async |host: &str, path: &str| {
        let headers = [KEY, ("host", host), OWN];
        rig.send("POST", path, &headers, r#"{"model":"m","input":[]}"#).await.status
    };
    assert_eq!(ask("chatgpt.com", "/backend-api/codex/responses").await, 200);
    let seen = last(&codex);
    assert_eq!((seen.header("authorization"), seen.header("chatgpt-account-id")), (Some("Bearer T-c"), Some("acct-c")));
    assert_eq!(ask("api.anthropic.com", "/backend-api/wham/accounts/check").await, 200);
    assert_eq!(last(&anthropic).header("authorization"), Some("Bearer T-a"));
    assert_eq!((codex.requests().len(), anthropic.requests().len()), (1, 1));
}

// ── The proxy's own key ──────────────────────────────────────

/// The status of a request from another machine, and what the upstream saw as `Authorization`.
async fn remote(rig: &Rig, path: &str, headers: &[(&str, &str)]) -> u16 {
    let mut client = rig.remote().await;
    let (method, body): (_, &[u8]) =
        if path == "/v1/messages" { ("POST", br#"{"model":"claude-opus-5","messages":[]}"#) } else { ("GET", b"") };
    client.request(method, path, headers, body).await;
    client.read_response().await.unwrap().status
}

// js: server-auth.test.js:65
// js: server-auth.test.js:75
// js: server-auth.test.js:85
// js: server-auth.test.js:173
// js: server-auth.test.js:190
// js: server-auth.test.js:206
// js: server-auth.test.js:218
#[tokio::test(flavor = "local")]
async fn our_key_stops_here_and_the_clients_bearer_goes_on() {
    let upstream = recording().await;
    let proxy = json!({"apiKey": "sk-ant-oat-proxy-key", "clientKeys": [{"name": "agent", "key": "tc-agent", "scope": "inference"}]});
    let keyed = rig(fleet(), json!({"proxy": proxy, "upstream": upstream.url()})).await;
    const BEARER: (&str, &str) = ("authorization", "Bearer sk-ant-oat-proxy-key");
    const HEADER: (&str, &str) = ("x-api-key", "sk-ant-oat-proxy-key");
    const AGENT: (&str, &str) = ("authorization", "Bearer tc-agent");
    const POOLED: Option<&str> = Some("Bearer fleet-token");
    let relay = "/v1/code/whoami";
    for (path, headers, sent) in [
        ("/v1/messages", vec![BEARER], POOLED),
        ("/v1/messages", vec![HEADER], POOLED),
        ("/v1/messages", vec![AGENT], POOLED),
        // Shown both ways: a relay would carry it upstream.
        (relay, vec![HEADER, BEARER], None),
        (relay, vec![HEADER, OWN], Some(OWN.1)),
        (relay, vec![AGENT], None),
    ] {
        let before = upstream.requests().len();
        assert_eq!(remote(&keyed, path, &headers).await, 200, "{path} {headers:?}");
        assert_eq!(upstream.requests().len(), before + 1);
        assert_eq!(last(&upstream).header("authorization"), sent, "{path} {headers:?}");
    }
    let before = upstream.requests().len();
    assert_eq!(remote(&keyed, "/v1/messages", &[("authorization", "Bearer wrong-key")]).await, 401);
    assert_eq!(remote(&keyed, "/teamclaude/status", &[AGENT]).await, 403);
    assert_eq!(upstream.requests().len(), before);
    // With no key configured nothing is ours.
    let open = rig(fleet(), json!({"proxy": {}, "upstream": upstream.url()})).await;
    assert_eq!(remote(&open, relay, &[OWN]).await, 200);
    assert_eq!(last(&upstream).header("authorization"), Some(OWN.1));
}

// ── Absolute-form requests ───────────────────────────────────

/// A proxy that may forward to this machine, for a target that stands in for a remote host.
async fn forwarding(proxy: Value) -> Rig {
    let rig = rig(json!([]), json!({"proxy": proxy, "upstream": NOWHERE})).await;
    allow_loopback_forward(&rig.server.info());
    rig
}

// js: http-forward-proxy.test.js:36
// js: http-forward-proxy.test.js:55
// js: http-forward-proxy.test.js:77
#[tokio::test(flavor = "local")]
async fn an_absolute_request_goes_to_the_host_it_names() {
    let _printed = console::capture();
    let target = FakeUpstream::start(|req| {
        let echo = json!({"method": req.method, "echo": String::from_utf8_lossy(&req.body)});
        Reply::json_with(201, &[("x-served-by", "target")], &echo)
    })
    .await;
    let rig = forwarding(json!({})).await;
    let headers =
        [("proxy-connection", "keep-alive"), ("x-forwarded-for", "10.0.0.1"), ("proxy-authorization", "Basic eA==")];
    let got = rig.send("POST", &format!("{}/hello?x=1", target.url()), &headers, "payload-123").await;
    assert_eq!((got.status, got.header("x-served-by").as_deref()), (201, Some("target")));
    assert_eq!(got.json(), json!({"method": "POST", "echo": "payload-123"}));
    let seen = last(&target);
    assert_eq!((seen.path.as_str(), seen.header("host")), ("/hello?x=1", Some(&target.url()[7..])));
    for (name, _) in headers {
        assert_eq!(seen.header(name), None, "{name}");
    }
    let dead = rig.get(&format!("http://127.0.0.1:{}/", closed_port().await), &[]).await;
    assert!(dead.status == 502 && dead.text().contains("proxy_error"));
}

// js: http-forward-proxy.test.js:103
#[tokio::test(flavor = "local")]
async fn a_forward_consumes_our_key_and_no_other() {
    let _printed = console::capture();
    let target = recording().await;
    let clients = json!([{"name": "agent", "key": "tc-client"}]);
    let strict = |mut proxy: Value| {
        proxy["trustLoopback"] = json!(false);
        proxy
    };
    for (proxy, shown, sent) in [
        (strict(json!({"apiKey": "tc-shared"})), Some("tc-shared"), Ok(None)),
        (strict(json!({"apiKey": "tc-shared", "clientKeys": clients})), Some("tc-client"), Ok(None)),
        (strict(json!({"clientKeys": clients})), Some("tc-client"), Ok(None)),
        (json!({"apiKey": "tc-shared"}), Some("tc-shared"), Ok(None)),
        (json!({"apiKey": "tc-shared"}), Some("destination-key"), Ok(Some("destination-key"))),
        (json!({}), Some("destination-key"), Ok(Some("destination-key"))),
        (json!({"clientKeys": [{"name": "", "key": "x"}]}), Some("destination-key"), Ok(Some("destination-key"))),
        (json!({"apiKey": "tc-shared"}), None, Ok(None)),
        (strict(json!({"apiKey": "tc-shared"})), Some("wrong-key"), Err(401)),
    ] {
        let case = format!("{proxy} {shown:?}");
        let rig = forwarding(proxy).await;
        let mut headers = vec![("x-application-header", "preserved")];
        headers.extend(shown.map(|key| ("x-api-key", key)));
        let before = target.requests().len();
        let got = rig.get(&format!("{}/credential-test", target.url()), &headers).await;
        match sent {
            Ok(key) => {
                assert_eq!((got.status, target.requests().len()), (200, before + 1), "{case}");
                let seen = last(&target);
                assert_eq!(
                    (seen.header("x-api-key"), seen.header("x-application-header")),
                    (key, Some("preserved")),
                    "{case}"
                );
            }
            Err(status) => assert_eq!((got.status, target.requests().len()), (status, before), "{case}"),
        }
    }
}

// js: http-forward-proxy.test.js:139
// js: http-forward-proxy.test.js:159
// js: http-forward-proxy.test.js:176
#[tokio::test(flavor = "local")]
async fn a_forward_never_reaches_this_machine() {
    let printed = console::capture();
    let trap = recording().await;
    let rig = rig(json!([]), keyed(NOWHERE)).await;
    let (theirs, ours) = (trap.port, rig.port);
    let alias = override_lookup(Rc::new(|_| Box::pin(async { Ok(vec!["127.0.0.1".parse().unwrap()]) })));
    for target in [
        format!("http://127.0.0.1:{theirs}/x"),
        format!("http://localhost:{theirs}/x"),
        format!("http://[::1]:{theirs}/x"),
        format!("http://0.0.0.0:{theirs}/x"),
        // A name for this machine, which only its address gives away.
        format!("http://alias.example:{theirs}/x"),
        format!("http://127.0.0.1:{ours}/teamclaude/status"),
        "http://169.254.169.254/latest/meta-data/".to_string(),
    ] {
        let refused = rig.get(&target, &[]).await;
        assert_eq!(refused.status, 403, "{target}");
        assert!(refused.text().contains("refused") && !refused.text().contains("accounts"), "{target}");
    }
    drop(alias);
    assert_eq!(trap.connections(), 0);
    assert!(printed.text().contains(&format!("HTTP forward to alias.example:{theirs} refused")));
}

// js: connect-error-message.test.js:101
// js: connect-error-message.test.js:135
#[tokio::test(flavor = "local")]
async fn a_host_whose_every_address_refuses_is_logged_with_its_reasons() {
    let port = closed_port().await;
    let _two = override_lookup(Rc::new(|_| {
        Box::pin(async { Ok(vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()]) })
    }));
    let reasons = format!("connect ECONNREFUSED 127.0.0.2:{port}; connect ECONNREFUSED 127.0.0.3:{port}");
    let printed = console::capture();
    let upstream = format!("http://two.test:{port}");
    let rig = rig(api_keys(&["alice"]), json!({"proxy": {}, "upstream": upstream})).await;
    allow_loopback_forward(&rig.server.info());
    let mut client = RawClient::connect(rig.port).await;
    client.request("POST", "/v1/messages", &[], b"{}").await;
    assert!(client.read_to_end().await.is_empty());
    assert!(printed.text().contains(&format!("Upstream error (account \"alice\"): {reasons}")), "{}", printed.text());
    assert_eq!(rig.get(&format!("{upstream}/x"), &[]).await.status, 502);
    assert!(
        printed.text().contains(&format!("HTTP forward to two.test:{port} failed: {reasons}")),
        "{}",
        printed.text()
    );
}

// ── Billing headers of the serving organization ──────────────

const OVERAGE: [(&str, &str); 7] = [
    ("anthropic-ratelimit-unified-overage-status", "rejected"),
    ("anthropic-ratelimit-unified-overage-disabled-reason", "org_level_disabled"),
    ("anthropic-ratelimit-unified-overage-reset", "1"),
    ("anthropic-ratelimit-unified-overage-in-use", "false"),
    ("anthropic-ratelimit-unified-overage-period-monthly-utilization", "0"),
    ("anthropic-ratelimit-unified-overage-period-channel-utilization", "0"),
    ("anthropic-ratelimit-unified-upgrade-paths", "extra_usage"),
];
const PLAN: [(&str, &str); 7] = [
    ("anthropic-ratelimit-unified-status", "allowed"),
    ("anthropic-ratelimit-unified-5h-status", "allowed"),
    ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
    ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
    ("anthropic-ratelimit-unified-7d_oi-utilization", "0.55"),
    ("anthropic-ratelimit-unified-representative-claim", "five_hour"),
    ("anthropic-ratelimit-unified-fallback-percentage", "0.5"),
];

// js: overage-headers.test.js:212
// js: overage-headers.test.js:231
// js: overage-headers.test.js:250
// js: overage-headers.test.js:356
// js: overage-headers.test.js:536
// js: overage-headers.test.js:544
#[tokio::test(flavor = "local")]
async fn every_relay_strips_the_overage_family_only_when_asked() {
    let upstream = FakeUpstream::start(|_| {
        let headers: Vec<(&str, &str)> = OVERAGE.into_iter().chain(PLAN).collect();
        Reply::json_with(200, &headers, &json!({"ok": true}))
    })
    .await;
    for strip in [json!(true), Value::Null, json!(false)] {
        let rig = rig(json!([]), json!({"upstream": upstream.url(), "stripOverageHeaders": strip})).await;
        allow_loopback_forward(&rig.server.info());
        let answers = [
            rig.get("/v1/code/sessions/abc/worker/events/stream", &[OWN]).await,
            rig.post("/v1/oauth/token", &[], &json!({"grant_type": "refresh_token"})).await,
            rig.get(&format!("{}/v1/messages", upstream.url()), &[]).await,
        ];
        for answer in answers {
            assert_eq!(answer.status, 200);
            for (name, value) in OVERAGE {
                let expected = (strip != true).then_some(value);
                assert_eq!(answer.header(name).as_deref(), expected, "{strip} {name}");
            }
            for (name, value) in PLAN {
                assert_eq!(answer.header(name).as_deref(), Some(value), "{name}");
            }
        }
    }
}

// ── Token exchange ───────────────────────────────────────────

// js: overage-headers.test.js:313
// js: overage-headers.test.js:330
#[tokio::test(flavor = "local")]
async fn a_token_answer_comes_without_the_upstreams_trailer() {
    let upstream = FakeUpstream::start(|req| match &req.body[..] {
        b"{}" => Reply::chunked(200, &[("content-type", "application/json"), ("trailer", "x-checksum")])
            .chunk("{\"access_token\":1")
            .chunk("}")
            .then_raw("0\r\nx-checksum: abc\r\n\r\n"),
        _ => Reply::raw("HTTP/1.1 204 No Content\r\ntrailer: x-checksum\r\n\r\n"),
    })
    .await;
    let rig = poolless(&upstream, json!({})).await;
    let empty = rig.post("/v1/oauth/token", &[], &json!({"grant_type": "refresh_token"})).await;
    assert_eq!((empty.status, empty.header("trailer")), (204, None));
    let mut old = RawClient::connect(rig.port).await;
    old.send("POST /v1/oauth/token HTTP/1.0\r\nHost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}")
        .await;
    let answer = old.read_response().await.unwrap();
    assert_eq!((answer.status, answer.header("trailer"), answer.text().as_str()), (200, None, "{\"access_token\":1}"));
}

#[tokio::test(flavor = "local")]
async fn a_token_exchange_carries_three_headers_and_is_bounded_both_ways() {
    let printed = console::capture();
    let upstream = FakeUpstream::start(|req| match req.header("accept") {
        Some("large") => Reply::full(200, &[], "x".repeat(200)),
        _ => Reply::json_with(200, &[("set-cookie", "a=1"), ("x-teamclaude-request-id", "theirs")], &json!({"ok": 1})),
    })
    .await;
    let proxy = json!({"apiKey": "tc-test", "maxBodyBytes": 100, "usageDimensions": [{"name": "agent", "header": "user-agent"}]});
    let rig = poolless(&upstream, proxy).await;
    let headers = [KEY, OWN, ("user-agent", "label"), ("accept", "a/b"), ("x-request-id", "mine")];
    let answer = rig.send("POST", "/v1/oauth/token", &headers, "grant=1").await;
    assert_eq!((answer.status, answer.header("set-cookie").as_deref()), (200, Some("a=1")));
    assert_eq!(answer.header("x-teamclaude-request-id").as_deref(), Some("mine"));
    let seen = last(&upstream);
    assert_eq!((seen.header("authorization"), seen.header("x-api-key")), (None, None));
    assert_eq!((seen.header("accept"), seen.header("user-agent")), (Some("a/b"), Some("node")));
    assert_eq!(rig.send("POST", "/v1/oauth/token", &[KEY], &"x".repeat(101)).await.status, 413);
    assert_eq!(upstream.requests().len(), 1);
    let _limit = crate::env::scoped(&[("TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES", Some("100"))]);
    let large = rig.send("POST", "/v1/oauth/token", &[KEY, ("accept", "large")], "x").await;
    assert!(large.status == 502 && large.text().contains("Upstream response too large"));
    assert!(printed.text().contains("Token refresh passthrough: upstream answer larger than 100 bytes"));
}

#[tokio::test(flavor = "local")]
async fn a_scope_retry_says_what_became_of_it() {
    let printed = console::capture();
    let upstream = FakeUpstream::start(|req| match req.path.as_str() {
        "/hang" => Reply::hang(),
        _ => Reply::json_with(207, &[("request-id", "up-1"), ("connection", "x")], &json!({"mine": true})),
    })
    .await;
    let strip = IndexSet::from(["x-tc-project".to_string()]);
    let controller = AbortController::new();
    let signal = controller.signal();
    let how = || ClientRetry { sx: None, use_sx: false, signal: &signal, strip_overage: false, strip: &strip };
    let request = |path: &str| {
        let headers = Headers::from([OWN, ("x-api-key", "ours"), ("x-tc-project", "p"), ("accept-encoding", "br")]);
        Request::detached("GET", path, headers, ByteStream::empty())
    };
    let (res, mut client) = Response::detached();
    let done = relay_on_client_credential(&request("/api/x"), &res, &upstream.url(), how()).await;
    assert_eq!(done, ClientRetried { status: 207, abandoned: false, upstream_request_id: Some("up-1".into()) });
    let (status, headers) = client.head().await.unwrap();
    assert_eq!((status, headers.get("connection")), (207, None));
    assert_eq!(client.body().await.unwrap(), "{\"mine\":true}");
    let seen = last(&upstream);
    assert_eq!(seen.header("authorization"), Some(OWN.1));
    for gone in ["x-api-key", "x-tc-project", "accept-encoding"] {
        assert_eq!(seen.header(gone), None, "{gone}");
    }

    let (res, mut client) = Response::detached();
    let dead = format!("http://127.0.0.1:{}", closed_port().await);
    let failed = relay_on_client_credential(&request("/api/x"), &res, &dead, how()).await;
    assert_eq!((failed.status, client.head().await.unwrap().0), (502, 502));
    assert!(printed.text().contains("Client-credential relay error: connect ECONNREFUSED"));

    let (res, _client) = Response::detached();
    let hanging = request("/hang");
    let url = upstream.url();
    let relay = relay_on_client_credential(&hanging, &res, &url, how());
    let leave = async {
        eventually("the request", || upstream.requests().len() == 2).await;
        controller.abort_with(super::super::listener::client_gone_error());
    };
    let (gone, ()) = within("the retry", async { tokio::join!(relay, leave) }).await;
    assert_eq!(gone, ClientRetried { status: 499, abandoned: true, upstream_request_id: None });
    assert!(!res.headers_sent());
}
