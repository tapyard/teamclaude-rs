use super::*;
use crate::account_manager::WindowReading;
use crate::clock::now_ms;
use crate::codex_usage::normalize_codex_usage_payload;
use crate::oauth::normalize_usage_payload;
use crate::server::test_rig::{Rig, rig};
use crate::support::{FakeUpstream, RawClient, RawResponse, Reply};

const CLAUDE_TOKEN: &str = "sk-ant-oat01-claude-secret"; // gitleaks:allow
const CODEX_TOKEN: &str = "codex-access-secret";
const PROXY_KEY: &str = "tc-proxy-secret";
const CLIENT_KEY: &str = "tc-client-secret";
const HOUR: f64 = 3_600_000.0;

/// A proxy over an upstream that nothing may reach.
struct Api {
    rig: Rig,
    upstream: FakeUpstream,
}

fn keyed(more: Value) -> Value {
    let mut proxy = json!({"apiKey": PROXY_KEY, "clientKeys": [{"name": "ci", "key": CLIENT_KEY}]});
    proxy.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    proxy
}

async fn api(proxy: Value) -> Api {
    let accounts = json!([
        {"id": "id-claude", "name": "alice@example.com (Acme)", "type": "oauth", "accessToken": CLAUDE_TOKEN},
        {"id": "id-codex", "name": "bob@example.com", "type": "oauth", "provider": "codex", "accessToken": CODEX_TOKEN,
            "accountId": "chatgpt-account", "disabled": true},
        {"id": "id-apikey", "name": "api-fallback", "type": "apikey", "apiKey": "sk-ant-api03-secret"},
        {"id": "id-backend", "name": "relay", "type": "oauth", "accessToken": "relay-secret", "upstream": "https://relay.example"},
    ]);
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let config = json!({"proxy": proxy, "upstream": upstream.url(), "accounts": accounts});
    Api { rig: rig(accounts, config).await, upstream }
}

async fn reading() -> Api {
    api(keyed(json!({"cliproxyApi": "read"}))).await
}

const BEARER: (&str, &str) = ("authorization", "Bearer tc-proxy-secret");

impl Api {
    async fn files(&self, query: &str, headers: &[(&str, &str)]) -> RawResponse {
        self.rig.get(&format!("/v0/management/auth-files{query}"), headers).await
    }

    async fn call(&self, body: Value, headers: &[(&str, &str)]) -> RawResponse {
        self.rig.post("/v0/management/api-call", headers, &body).await
    }

    /// The `status_code` and the provider's payload.
    async fn usage(&self, index: &str, url: &str) -> (Value, Value) {
        let response = self.call(json!({"auth_index": index, "method": "GET", "url": url}), &[BEARER]).await;
        assert_eq!(response.status, 200, "{index}");
        let envelope = response.json();
        (envelope["status_code"].clone(), js::parse(envelope["body"].as_str().unwrap()).unwrap())
    }

    fn quota(&self, account: usize, change: impl FnOnce(&mut Quota)) {
        self.rig.manager.list()[account].update(|a| change(&mut a.quota));
    }
}

fn error(response: &RawResponse) -> String {
    response.json()["error"].as_str().unwrap().to_string()
}

// js: cliproxy-api.test.js:74
#[tokio::test(flavor = "local")]
async fn the_api_is_off_until_it_is_asked_for_and_never_forwards() {
    for setting in [Value::Null, json!("off"), json!(true), json!("full"), json!("READ")] {
        let api = api(keyed(json!({"cliproxyApi": setting}))).await;
        let call = json!({"auth_index": "id-claude", "method": "GET", "url": CLAUDE_USAGE_URL});
        for response in [api.files("", &[BEARER]).await, api.call(call, &[BEARER]).await] {
            assert_eq!(response.status, 404, "{setting}");
            assert!(error(&response).contains("proxy.cliproxyApi"));
        }
        assert!(api.upstream.requests().is_empty());
    }
}

// js: cliproxy-api.test.js:86
#[tokio::test(flavor = "local")]
async fn the_management_key_is_a_proxy_key_and_only_here() {
    let api = api(keyed(json!({"cliproxyApi": "read", "trustLoopback": false}))).await;
    const WRONG: (&str, &str) = ("authorization", "Bearer tc-wrong");
    let management = |key: &'static str| ("X-Management-Key", key);
    for (headers, status) in [
        (vec![], 401),
        (vec![WRONG], 401),
        (vec![BEARER], 200),
        (vec![("authorization", "Bearer tc-client-secret")], 200),
        (vec![management(PROXY_KEY)], 200),
        (vec![("x-api-key", PROXY_KEY)], 200),
        // The explicit header is the key, ahead of a bearer; an empty one shows nothing.
        (vec![management("tc-wrong"), BEARER], 401),
        (vec![management(PROXY_KEY), WRONG], 200),
        (vec![management(""), BEARER], 200),
        (vec![management(""), WRONG], 401),
    ] {
        assert_eq!(api.files("", &headers).await.status, status, "{headers:?}");
    }
    let call = json!({"auth_index": "id-claude", "method": "GET", "url": CLAUDE_USAGE_URL});
    assert_eq!(api.call(call, &[WRONG]).await.status, 401);
    for elsewhere in [management(PROXY_KEY), WRONG] {
        assert_eq!(api.rig.get("/teamclaude/status", &[elsewhere]).await.status, 401);
    }
    assert!(api.upstream.requests().is_empty());
}

// js: cliproxy-api.test.js:118
#[tokio::test(flavor = "local")]
async fn without_a_proxy_key_only_this_machine_is_served() {
    let anything = ("authorization", "Bearer anything");
    let open = api(json!({"cliproxyApi": "read"})).await;
    assert_eq!(open.files("", &[anything]).await.status, 200);
    let forwarded = open.files("", &[anything, ("x-forwarded-for", "203.0.113.7")]).await;
    assert_eq!(forwarded.status, 403);
    assert!(error(&forwarded).contains("CLIProxyAPI-compatible usage API serves only this machine"));
    let strict = api(json!({"trustLoopback": false, "cliproxyApi": "read"})).await;
    assert_eq!(strict.files("", &[anything]).await.status, 403);
}

// js: cliproxy-api.test.js:130
#[tokio::test(flavor = "local")]
async fn the_list_names_subscriptions_without_a_credential() {
    let api = reading().await;
    api.quota(1, |q| q.plan_type = Some("pro".into()));
    let response = api.files("", &[BEARER]).await;
    for secret in [CLAUDE_TOKEN, CODEX_TOKEN, "chatgpt-account", "relay-secret", "sk-ant-api03-secret"] {
        assert!(!response.text().contains(secret), "{secret}");
    }
    let mut listed = response.json();
    assert!(listed.as_object_mut().unwrap().remove("observed_at").unwrap().is_string());
    let expected = json!({"files": [
        {"id": "id-claude", "auth_index": "id-claude", "name": "alice@example.com (Acme)", "type": "claude", "provider": "claude",
            "label": "alice@example.com (Acme)", "email": "alice@example.com", "status": "active", "disabled": false},
        {"id": "id-codex", "auth_index": "id-codex", "name": "bob@example.com", "type": "codex", "provider": "codex",
            "label": "bob@example.com", "email": "bob@example.com", "status": "disabled", "disabled": true,
            "id_token": {"plan_type": "pro"}},
    ]});
    assert_eq!((response.status, js::stringify(&listed)), (200, js::stringify(&expected)));
}

fn window(utilization: f64, reset_at: f64) -> WindowReading {
    WindowReading { utilization: Some(utilization), reset_at: Some(reset_at) }
}

/// The families of `limits` with their percentages.
fn limits(usage: &Value) -> Vec<(String, f64)> {
    let name = |l: &Value| l["scope"]["model"]["display_name"].as_str().unwrap().to_string();
    usage["limits"].as_array().unwrap().iter().map(|l| (name(l), l["percent"].as_f64().unwrap())).collect()
}

// js: cliproxy-api.test.js:158
#[tokio::test(flavor = "local")]
async fn a_claude_call_is_answered_in_the_endpoints_shape_from_the_tracked_quota() {
    let api = reading().await;
    let (session, week) = (now_ms() + HOUR, now_ms() + 72.0 * HOUR);
    api.quota(0, |q| {
        (q.unified_5h, q.unified_5h_reset) = (Some(0.44), Some(session));
        (q.unified_7d, q.unified_7d_reset) = (Some(0.18), Some(week));
        // Fable from the probe's list, Sonnet from response headers alone.
        q.scoped_weekly.insert("fable".into(), window(0.95, week));
        (q.unified_7d_sonnet, q.unified_7d_sonnet_reset) = (Some(0.3), Some(week));
    });
    let call = json!({"auth_index": "id-claude", "method": "GET", "url": format!("{CLAUDE_USAGE_URL}?cedar_ember=1"),
        "header": {"Authorization": "Bearer $TOKEN$", "anthropic-beta": "oauth-2025-04-20"}});
    let response = api.call(call, &[BEARER]).await;
    let envelope = response.json();
    assert_eq!((response.status, &envelope["status_code"]), (200, &json!(200)));
    assert_eq!(envelope["header"], json!({"Content-Type": ["application/json"]}));
    let body = envelope["body"].as_str().unwrap();
    assert!(!body.contains(CLAUDE_TOKEN));
    let usage = js::parse(body).unwrap();
    assert_eq!(usage["five_hour"], json!({"utilization": 44, "resets_at": iso_string(session)}));
    assert_eq!(usage["seven_day"], json!({"utilization": 18, "resets_at": iso_string(week)}));
    assert_eq!(limits(&usage), [("Sonnet".into(), 30.0), ("Fable".into(), 95.0)]);
    assert!(usage["limits"].as_array().unwrap().iter().all(|l| l["kind"] == "weekly_scoped"));

    // Our own reader of that endpoint reads it back into what it was made from.
    let parsed = normalize_usage_payload(&usage, now_ms());
    assert_eq!(parsed.five_hour, Some(window(0.44, session.trunc())));
    assert_eq!(parsed.seven_day, Some(window(0.18, week.trunc())));
    assert_eq!(parsed.scoped_weekly.get("fable"), Some(&window(0.95, week.trunc())));
    assert_eq!(parsed.seven_day_sonnet, Some(window(0.3, week.trunc())));
    assert!(api.upstream.requests().is_empty());
}

// js: cliproxy-api.test.js:198
#[tokio::test(flavor = "local")]
async fn a_codex_call_is_answered_in_its_shape() {
    let api = reading().await;
    let second = (now_ms() / 1000.0).floor();
    let (session, week) = (second + 3600.0, second + 72.0 * 3600.0);
    api.quota(1, |q| {
        (q.unified_5h, q.unified_5h_reset) = (Some(0.25), Some(session * 1000.0));
        (q.unified_7d, q.unified_7d_reset) = (Some(0.6), Some(week * 1000.0));
        q.plan_type = Some("plus".into());
    });
    let (_, usage) = api.usage("id-codex", CODEX_USAGE_URL).await;
    let expected = json!({"plan_type": "plus", "rate_limit": {
        "primary_window": {"used_percent": 25, "reset_at": session as i64, "limit_window_seconds": 18_000},
        "secondary_window": {"used_percent": 60, "reset_at": week as i64, "limit_window_seconds": 604_800},
    }});
    assert_eq!(usage, expected);
    let parsed = normalize_codex_usage_payload(&usage);
    assert_eq!(parsed.five_hour, Some(window(0.25, session * 1000.0)));
    assert_eq!(parsed.seven_day, Some(window(0.6, week * 1000.0)));
}

// js: cliproxy-api.test.js:235
// js: cliproxy-api.test.js:250
// js: cliproxy-api.test.js:277
#[tokio::test(flavor = "local")]
async fn fresh_past_and_unmetered_windows_are_told_apart() {
    let api = reading().await;
    let week = now_ms() + 72.0 * HOUR;
    // Response headers moved Fable on since the probe read it.
    api.quota(0, |q| {
        (q.unified_5h, q.unified_5h_reset) = (Some(0.1), Some(now_ms() + HOUR));
        q.scoped_weekly.insert("fable".into(), window(0.2, week));
        q.scoped_weekly.insert("opus".into(), window(0.4, week));
        (q.unified_7d_fable, q.unified_7d_fable_reset, q.unified_7d_fable_seen_at) =
            (Some(0.97), Some(week), Some(now_ms()));
    });
    let (_, usage) = api.usage("id-claude", CLAUDE_USAGE_URL).await;
    assert_eq!(limits(&usage), [("Fable".into(), 97.0), ("Opus".into(), 40.0)]);

    // Read hours ago, reset since: idle, as the provider sends a window that has not started.
    let past = now_ms() - 1000.0;
    let spent = |q: &mut Quota| {
        (q.unified_5h, q.unified_5h_reset) = (Some(0.9), Some(past));
        (q.unified_7d, q.unified_7d_reset) = (Some(0.5), Some(past));
    };
    api.quota(0, |q| {
        *q = Quota { weekly_window_stated: Some(true), ..Quota::default() };
        spent(q);
    });
    let (status, usage) = api.usage("id-claude", CLAUDE_USAGE_URL).await;
    let idle = json!({"utilization": 0, "resets_at": null});
    assert_eq!((status, &usage), (json!(200), &json!({"five_hour": idle, "seven_day": idle, "limits": []})));
    let untouched = WindowReading { utilization: Some(0.0), reset_at: None };
    assert_eq!(normalize_usage_payload(&usage, now_ms()).five_hour, Some(untouched));
    api.quota(1, |q| {
        q.session_window_stated = Some(true);
        spent(q);
    });
    let (_, usage) = api.usage("id-codex", CODEX_USAGE_URL).await;
    let idle = |seconds: u32| json!({"used_percent": 0, "reset_at": null, "limit_window_seconds": seconds});
    assert_eq!(usage["rate_limit"], json!({"primary_window": idle(18_000), "secondary_window": idle(604_800)}));

    // Not metered by the plan: null.
    let ahead = now_ms() + 24.0 * HOUR;
    api.quota(0, |q| {
        *q = Quota { weekly_window_stated: Some(false), ..Quota::default() };
        (q.unified_5h, q.unified_5h_reset) = (Some(0.2), Some(ahead));
    });
    let (_, usage) = api.usage("id-claude", CLAUDE_USAGE_URL).await;
    assert_eq!((&usage["seven_day"], usage["five_hour"]["utilization"].as_f64()), (&Value::Null, Some(20.0)));
    api.quota(0, |q| {
        *q = Quota { weekly_window_stated: Some(true), session_window_stated: Some(false), ..Quota::default() };
        (q.unified_7d, q.unified_7d_reset) = (Some(0.4), Some(ahead));
    });
    let (_, usage) = api.usage("id-claude", CLAUDE_USAGE_URL).await;
    assert_eq!((&usage["five_hour"], usage["seven_day"]["utilization"].as_f64()), (&Value::Null, Some(40.0)));
    api.quota(1, |q| {
        *q = Quota { session_window_stated: Some(false), ..Quota::default() };
        (q.unified_7d, q.unified_7d_reset) = (Some(0.3), Some(ahead));
    });
    let (_, usage) = api.usage("id-codex", CODEX_USAGE_URL).await;
    assert_eq!(usage["rate_limit"]["primary_window"]["limit_window_seconds"], 604_800);
    assert_eq!(usage["rate_limit"]["secondary_window"], Value::Null);
}

// js: cliproxy-api.test.js:299
#[tokio::test(flavor = "local")]
async fn an_account_nobody_can_vouch_for_is_unreadable_and_not_idle() {
    let api = reading().await;
    for (index, url) in [("id-claude", CLAUDE_USAGE_URL), ("id-codex", CODEX_USAGE_URL)] {
        let (status, usage) = api.usage(index, url).await;
        assert!(status == 503 && usage["error"].is_string(), "{index}");
    }
    api.quota(0, |q| {
        (q.unified_5h, q.unified_5h_reset, q.weekly_window_stated) = (Some(0.1), Some(now_ms() + HOUR), Some(true));
    });
    api.rig.manager.list()[0].update(|a| a.status = AccountStatus::Error);
    let (status, usage) = api.usage("id-claude", CLAUDE_USAGE_URL).await;
    assert!(status == 401 && usage.get("five_hour").is_none());
    assert_eq!(api.files("", &[BEARER]).await.json()["files"][0]["status"], "error");
}

// js: cliproxy-api.test.js:321
#[tokio::test(flavor = "local")]
async fn the_list_is_narrowed_and_paged_as_cliproxyapi_does() {
    let api = reading().await;
    let list = async |query: &str| api.files(query, &[BEARER]).await;
    let ids = |body: &Value| -> Vec<String> {
        body["files"].as_array().unwrap().iter().map(|f| f["auth_index"].as_str().unwrap().into()).collect()
    };
    for (query, found) in [
        ("?auth_index=id-codex", vec!["id-codex"]),
        ("?name=alice@example.com%20(Acme)", vec!["id-claude"]),
        ("?name=id-claude", vec!["id-claude"]),
        ("?auth_index=nope", vec![]),
    ] {
        assert_eq!(ids(&list(query).await.json()), found, "{query}");
    }
    assert!(list("").await.json().get("total").is_none());
    for (query, found, page, more) in [
        ("?page_size=1", vec!["id-claude"], 1, true),
        ("?page=2&page_size=1", vec!["id-codex"], 2, false),
        ("?page=5&page_size=1", vec![], 5, false),
    ] {
        let body = list(query).await.json();
        assert_eq!(ids(&body), found, "{query}");
        assert_eq!(
            (&body["total"], &body["page"], &body["page_size"], &body["has_more"]),
            (&json!(2), &json!(page), &json!(1), &json!(more))
        );
    }
    assert_eq!(list("?page=1").await.json()["page_size"], 50);
    for bad in ["?page=0", "?page=x", "?page_size=-1", "?page_size=1.5"] {
        let refused = list(bad).await;
        assert!(refused.status == 400 && error(&refused).contains("positive integer"), "{bad}");
    }
}

// js: cliproxy-api.test.js:351
#[tokio::test(flavor = "local")]
async fn a_websocket_handshake_under_the_prefix_goes_nowhere() {
    let api = reading().await;
    for (path, key) in [
        ("/v0/management/auth-files", ("X-Management-Key", PROXY_KEY)),
        ("/v0/management/api-call", BEARER),
        ("/v0/%6danagement/auth-files", ("x-api-key", PROXY_KEY)),
    ] {
        let mut client = RawClient::connect(api.rig.port).await;
        client.request("GET", path, &[("connection", "Upgrade"), ("upgrade", "websocket"), key], b"").await;
        let answer = String::from_utf8(client.read_to_end().await).unwrap();
        assert!(answer.starts_with("HTTP/1.1 404 "), "{path}: {answer}");
    }
    assert_eq!(api.upstream.connections(), 0);
}

// js: cliproxy-api.test.js:388
#[tokio::test(flavor = "local")]
async fn an_api_call_answers_the_usage_urls_and_relays_nothing() {
    let api = reading().await;
    let credits = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
    let consume = format!("{credits}/consume");
    for (index, method, url, status) in [
        ("id-claude", "GET", "https://api.anthropic.com/v1/messages", 403),
        ("id-claude", "GET", "https://attacker.example/api/oauth/usage", 403),
        ("id-claude", "GET", "https://api.anthropic.com/api/oauth/usage/../profile", 403),
        ("id-claude", "POST", CLAUDE_USAGE_URL, 403),
        ("id-claude", "GET", "http://api.anthropic.com/api/oauth/usage", 400),
        ("id-claude", "GET", "https://user:pw@api.anthropic.com/api/oauth/usage", 400), // gitleaks:allow
        ("id-codex", "GET", CLAUDE_USAGE_URL, 403),
        ("id-claude", "GET", CODEX_USAGE_URL, 403),
        ("id-apikey", "GET", CLAUDE_USAGE_URL, 404),
        ("id-backend", "GET", CLAUDE_USAGE_URL, 404),
        ("nope", "GET", CLAUDE_USAGE_URL, 404),
        ("", "GET", CLAUDE_USAGE_URL, 404),
        ("id-codex", "GET", credits, 501),
        ("id-codex", "POST", &consume, 501),
        ("id-claude", "", CLAUDE_USAGE_URL, 400),
    ] {
        let mut body = json!({"url": url, "data": "{}"});
        for (key, value) in [("auth_index", index), ("method", method)] {
            if !value.is_empty() {
                body[key] = json!(value);
            }
        }
        let refused = api.call(body, &[BEARER]).await;
        assert_eq!(refused.status, status, "{index} {method} {url}");
        assert!(refused.json()["error"].is_string() && refused.json().get("status_code").is_none());
    }
    let send = async |method: &str, path: &str, body: &str| {
        api.rig.send(method, &format!("/v0/management{path}"), &[BEARER], body).await.status
    };
    assert_eq!(send("POST", "/api-call", "{not json").await, 400);
    assert_eq!(send("POST", "/reset-quota", r#"{"auth_index":"id-codex"}"#).await, 501);
    for path in ["/config", "", "/auth-files/../config"] {
        assert_eq!(send("GET", path, "").await, 404, "{path}");
    }
    assert_eq!(send("POST", "/auth-files", "").await, 404, "the wrong verb is ours too");
    assert!(api.upstream.requests().is_empty());
}
