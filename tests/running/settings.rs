//! What a reload applies to the running server. The stub upstream or the status answer is the witness.

use serde_json::{Value, json};

use super::support::{FakeUpstream, RawResponse, Reply, Socks5Proxy, closed_port, get, post, send};
use super::{api_key, ask, edit_and_reload, oauth, on_disk, remove, said, serve, status};

const OPUS: &str = "claude-opus-5";

fn empty_message() -> Reply {
    Reply::json(200, &json!({"type": "message", "role": "assistant", "content": []}))
}

/// A config whose upstream answers nobody: a request succeeds only where an account has an upstream of its own.
async fn nowhere(accounts: Value) -> Value {
    json!({"proxy": {"apiKey": "tc-test"}, "upstream": format!("http://127.0.0.1:{}", closed_port().await), "accounts": accounts})
}

async fn continue_thread(port: u16) -> u16 {
    let body = json!({"model": "claude-test-model", "max_tokens": 1, "messages": [],
        "thread": {"type": "continue", "previous_message_id": "msg_1"}});
    post(port, "/v1/messages", &[], &body).await.status
}

// js: reload-account-fields.test.js:100
#[tokio::test(flavor = "local")]
async fn message_threads_of_an_account_are_set_and_removed() {
    let stub = FakeUpstream::start(|_| empty_message()).await;
    let server = serve(nowhere(json!([api_key("a@example.com", "k1")])).await).await;
    edit_and_reload(&server, |c| c["accounts"][0]["upstream"] = json!(stub.url())).await;
    assert_eq!(continue_thread(server.port).await, 400);
    assert!(stub.requests().is_empty());

    edit_and_reload(&server, |c| c["accounts"][0]["messageThreads"] = json!(true)).await;
    assert_eq!((continue_thread(server.port).await, stub.requests().len()), (200, 1));

    edit_and_reload(&server, |c| remove(&mut c["accounts"][0], "messageThreads")).await;
    assert_eq!((continue_thread(server.port).await, stub.requests().len()), (400, 1));
}

// js: reload-account-fields.test.js:128
// js: reload-account-fields.test.js:146
#[tokio::test(flavor = "local")]
async fn an_upstream_and_a_model_map_are_set_and_removed() {
    let stub = FakeUpstream::start(|_| empty_message()).await;
    let server = serve(nowhere(json!([api_key("a@example.com", "k1")])).await).await;
    edit_and_reload(&server, |c| {
        c["accounts"][0]["upstream"] = json!(stub.url());
        c["accounts"][0]["modelMap"] = json!({"claude-test-model": "mapped-test-model"});
    })
    .await;
    assert_eq!(ask(&server, "claude-test-model").await.status, 200);
    let seen = stub.requests();
    assert_eq!((seen.len(), seen[0].path.as_str()), (1, "/v1/messages"));
    assert_eq!(seen[0].json()["model"], "mapped-test-model");

    edit_and_reload(&server, |c| {
        remove(&mut c["accounts"][0], "upstream");
        remove(&mut c["accounts"][0], "modelMap");
    })
    .await;
    let body = br#"{"model":"claude-test-model","max_tokens":1,"messages":[]}"#;
    let answer = send(server.port, "POST", "/v1/messages", &[("content-type", "application/json")], body).await;
    assert!(answer.is_none_or(|r| r.status >= 500));
    assert_eq!(stub.requests().len(), 1);
}

// js: reload-account-fields.test.js:177
#[tokio::test(flavor = "local")]
async fn stripped_request_fields_are_set_and_removed() {
    let stub = FakeUpstream::start(|_| empty_message()).await;
    let server = serve(nowhere(json!([api_key("a@example.com", "k1")])).await).await;
    let body =
        json!({"model": "claude-test-model", "max_tokens": 1, "messages": [], "context_management": {"edits": []}});
    edit_and_reload(&server, |c| {
        c["accounts"][0]["upstream"] = json!(stub.url());
        c["accounts"][0]["stripRequestFields"] = json!(["context_management"]);
    })
    .await;
    assert_eq!(post(server.port, "/v1/messages", &[], &body).await.status, 200);
    assert_eq!(stub.requests()[0].json().get("context_management"), None);

    edit_and_reload(&server, |c| remove(&mut c["accounts"][0], "stripRequestFields")).await;
    assert_eq!(post(server.port, "/v1/messages", &[], &body).await.status, 200);
    assert!(stub.requests()[1].json().get("context_management").is_some());
}

// js: reload-account-routing.test.js:120
#[tokio::test(flavor = "local")]
async fn an_accounts_proxy_is_set_and_removed() {
    let stub = FakeUpstream::start(|_| empty_message()).await;
    let socks = Socks5Proxy::start().await;
    let config =
        json!({"proxy": {"apiKey": "tc-test"}, "upstream": stub.url(), "accounts": [api_key("a@example.com", "k1")]});
    let server = serve(config).await;
    assert_eq!(ask(&server, "claude-test-model").await.status, 200);
    let paths =
        |stub: &FakeUpstream| stub.requests().iter().map(|r| format!("{} {}", r.method, r.path)).collect::<Vec<_>>();
    assert_eq!((paths(&stub).len(), socks.connections()), (1, 0), "{:?}\n{}", paths(&stub), server.output());

    let routing = format!("socks5://127.0.0.1:{}", socks.port());
    edit_and_reload(&server, |c| c["accounts"][0]["routing"] = json!(routing)).await;
    assert_eq!(ask(&server, "claude-test-model").await.status, 200);
    assert_eq!((stub.requests().len(), socks.connections()), (2, 1));
    let seen = socks.seen();
    assert_eq!((seen.host.as_str(), seen.port), ("127.0.0.1", stub.port));

    edit_and_reload(&server, |c| remove(&mut c["accounts"][0], "routing")).await;
    assert_eq!(ask(&server, "claude-test-model").await.status, 200);
    assert_eq!((stub.requests().len(), socks.connections()), (3, 1));
}

// js: reload-account-routing.test.js:149
#[tokio::test(flavor = "local")]
async fn a_proxy_carries_its_own_account_only() {
    let stub = FakeUpstream::start(|_| empty_message()).await;
    let socks = Socks5Proxy::start().await;
    let accounts = json!([api_key("plain@example.com", "k1"), api_key("routed@example.com", "k2")]);
    let server = serve(json!({"proxy": {"apiKey": "tc-test"}, "upstream": stub.url(), "accounts": accounts})).await;
    let routing = format!("socks5://127.0.0.1:{}", socks.port());
    edit_and_reload(&server, |c| c["accounts"][1]["routing"] = json!(routing)).await;
    let body = json!({"model": "claude-test-model", "max_tokens": 1, "messages": []});
    for (path, through) in [
        ("/tc-acct/routed%40example.com/v1/messages", 1),
        ("/tc-acct/plain%40example.com/v1/messages", 1),
        ("/v1/messages", 1),
    ] {
        assert_eq!(post(server.port, path, &[], &body).await.status, 200, "{path}");
        assert_eq!(socks.connections(), through, "{path}");
    }
    assert_eq!(stub.requests().len(), 3);
}

// js: reload-compact-before-switch.test.js:38
#[tokio::test(flavor = "local")]
async fn compact_before_switch_is_turned_on_and_off() {
    let server = serve(nowhere(json!([api_key("a@example.com", "k1")])).await).await;
    let off = json!({"enabled": false, "asked": 0});
    let on = |margin: f64, cooldown: u32| json!({"enabled": true, "margin": margin, "minBodyBytes": 400_000, "cooldownSeconds": cooldown, "asked": 0});
    assert_eq!(status(&server).await["compactBeforeSwitch"], off);
    for (setting, shown) in [
        (json!(true), on(0.04, 1800)),
        // A bad field takes its default, a bad value is off and no error.
        (json!({"margin": 0.1, "minBodyBytes": "big", "cooldownSeconds": 60}), on(0.1, 60)),
        (json!("yes"), off.clone()),
        (json!(true), on(0.04, 1800)),
    ] {
        edit_and_reload(&server, |c| c["compactBeforeSwitch"] = setting).await;
        assert_eq!(status(&server).await["compactBeforeSwitch"], shown);
    }
    edit_and_reload(&server, |c| remove(c, "compactBeforeSwitch")).await;
    assert_eq!(status(&server).await["compactBeforeSwitch"], off);
}

const EVENT_LOG: &str = "/api/event_logging/v2/batch";

// js: reload-event-logging-blocklist.test.js:115
// js: reload-event-logging-blocklist.test.js:138
// js: reload-event-logging-blocklist.test.js:160
#[tokio::test(flavor = "local")]
async fn event_logging_and_the_blocklist_change_and_fall_back_to_their_defaults() {
    let stub = FakeUpstream::start(|_| empty_message()).await;
    let server = serve(json!({"proxy": {"apiKey": "tc-test"}, "upstream": stub.url(), "eventLogging": "hide",
        "blockedModels": [], "accounts": [api_key("a@example.com", "k1")]}))
    .await;
    let telemetry = async || post(server.port, EVENT_LOG, &[], &json!({"events": []})).await.status;
    assert_eq!((telemetry().await, stub.requests().len()), (200, 1), "hide forwards");
    edit_and_reload(&server, |c| c["eventLogging"] = json!("block")).await;
    assert_eq!((telemetry().await, stub.requests().len()), (200, 1), "block answers here");
    edit_and_reload(&server, |c| c["eventLogging"] = json!("show")).await;
    assert_eq!((telemetry().await, stub.requests().len()), (200, 2));
    assert_eq!(stub.requests()[1].path, EVENT_LOG);

    assert_eq!(ask(&server, "claude-zz-blocked").await.status, 200);
    assert_eq!(stub.requests()[2].json()["model"], "claude-zz-blocked");
    edit_and_reload(&server, |c| c["blockedModels"] = json!(["*zz-blocked*"])).await;
    let refused = ask(&server, "claude-zz-blocked").await;
    let error = json!({"type": "invalid_request_error",
        "message": "Model \"claude-zz-blocked\" is blocked by teamrouter (matched \"*zz-blocked*\")."});
    assert_eq!((refused.status, refused.json()["error"].clone()), (400, error));
    assert_eq!(status(&server).await["blockedModels"], json!(["*zz-blocked*"]));
    edit_and_reload(&server, |c| c["eventLogging"] = json!("block")).await;
    telemetry().await;
    assert_eq!(stub.requests().len(), 3);

    edit_and_reload(&server, |c| {
        remove(c, "eventLogging");
        remove(c, "blockedModels");
    })
    .await;
    assert_eq!(telemetry().await, 200);
    assert_eq!(ask(&server, "claude-zz-blocked").await.status, 200);
    let paths: Vec<String> = stub.requests()[3..].iter().map(|r| r.path.clone()).collect();
    assert_eq!(paths, [EVENT_LOG, "/v1/messages"]);
    assert_eq!(status(&server).await["blockedModels"], json!([]));
}

// js: reload-stream-failover.test.js:30
#[tokio::test(flavor = "local")]
async fn stream_failover_gets_its_retry() {
    let hits = std::rc::Rc::new(std::cell::Cell::new(0));
    let round = hits.clone();
    let stub = FakeUpstream::start(move |_| {
        round.set(round.get() + 1);
        if round.get() == 1 {
            return Reply::sse()
                .event(&json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}))
                .end();
        }
        let message = json!({"id": "msg_1", "type": "message", "role": "assistant", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 0}});
        Reply::sse()
            .event(&json!({"type": "message_start", "message": message}))
            .event(&json!({"type": "message_stop"}))
            .end()
    })
    .await;
    let config =
        json!({"proxy": {"apiKey": "tc-test"}, "upstream": stub.url(), "accounts": [api_key("a@example.com", "k1")]});
    let server = serve(config).await;
    let body = json!({"model": "claude-x", "max_tokens": 1, "messages": [], "stream": true});
    let refused = post(server.port, "/v1/messages", &[], &body).await.text();
    assert!(refused.starts_with("event: error\n") && refused.contains("overloaded_error"), "{refused}");
    assert_eq!(hits.get(), 1);

    edit_and_reload(&server, |c| c["streamFailover"] = json!({"retries": 1, "retryDelaySeconds": 0.02})).await;
    hits.set(0);
    let answered = post(server.port, "/v1/messages", &[], &body).await.text();
    assert!(
        answered.starts_with("event: message_start\n") && answered.ends_with("\"message_stop\"}\n\n"),
        "{answered}"
    );
    assert_eq!(hits.get(), 2);
}

// js: reload-strip-overage-headers.test.js:59
#[tokio::test(flavor = "local")]
async fn overage_headers_are_stripped_and_let_through_again() {
    const OVERAGE: &str = "anthropic-ratelimit-unified-overage-disabled-reason";
    const PLAN: &str = "anthropic-ratelimit-unified-5h-status";
    let stub = FakeUpstream::start(|_| {
        Reply::json_with(200, &[(OVERAGE, "org_level_disabled"), (PLAN, "allowed")], &json!({}))
    })
    .await;
    let server = serve(json!({"proxy": {"apiKey": "tc-test"}, "upstream": stub.url(), "stripOverageHeaders": false,
        "accounts": [api_key("a@example.com", "k1")]}))
    .await;
    let kept = Some("org_level_disabled");
    for (setting, overage) in
        [(Some(false), kept), (Some(true), None), (Some(false), kept), (Some(true), None), (None, kept)]
    {
        edit_and_reload(&server, |c| match setting {
            Some(on) => c["stripOverageHeaders"] = json!(on),
            None => remove(c, "stripOverageHeaders"),
        })
        .await;
        let answer = ask(&server, "claude-test").await;
        assert_eq!(answer.header(OVERAGE).as_deref(), overage, "{setting:?}");
        assert_eq!(answer.header(PLAN).as_deref(), Some("allowed"));
    }
}

// js: control-plane-reload.test.js:15
#[tokio::test(flavor = "local")]
async fn the_control_plane_moves_between_the_clients_login_and_the_pool() {
    let stub = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let config =
        json!({"proxy": {"apiKey": "tc-test"}, "upstream": stub.url(), "accounts": [api_key("a@example.com", "k1")]});
    let server = serve(config).await;
    let own = (Some("Bearer client-own-token".to_string()), None);
    let pooled = (None, Some("k1".to_string()));
    for (setting, sent) in [(None, own.clone()), (Some("pool"), pooled), (None, own)] {
        edit_and_reload(&server, |c| match setting {
            Some(mode) => c["proxy"]["controlPlane"] = json!(mode),
            None => remove(&mut c["proxy"], "controlPlane"),
        })
        .await;
        get(server.port, "/api/claude_cli/bootstrap", &[("authorization", "Bearer client-own-token")]).await;
        let last = stub.requests().pop().unwrap();
        let credential = |name: &str| last.header(name).map(str::to_string);
        assert_eq!((credential("authorization"), credential("x-api-key")), sent, "{setting:?}");
    }
}

// js: adaptive-reload.test.js:69
#[tokio::test(flavor = "local")]
async fn adaptive_scoring_changes_and_a_bad_block_leaves_it() {
    let mut config = nowhere(json!([api_key("a@example.com", "k1")])).await;
    config["distributeSessions"] = json!("adaptive");
    let server = serve(config).await;
    let scoring = async || status(&server).await["sessions"]["scoring"].clone();
    assert_eq!(scoring().await, "burndown");
    for (scored, shown) in [("pressure", "pressure"), ("soonest", "pressure")] {
        edit_and_reload(&server, |c| c["adaptiveDistribution"] = json!({"scoring": scored})).await;
        assert_eq!(scoring().await, shown, "{scored}");
    }
    said(&server, "[TeamRouter] Bad adaptiveDistribution setting in ").await;
    edit_and_reload(&server, |c| remove(c, "adaptiveDistribution")).await;
    assert_eq!(scoring().await, "burndown");
}

// js: advisor-eligibility.test.js:314
#[tokio::test(flavor = "local")]
async fn advisor_eligibility_is_read_at_the_start_and_on_a_reload() {
    let mut config = nowhere(json!([api_key("a@example.com", "k1")])).await;
    config["advisorEligibility"] = json!("prefer");
    let server = serve(config).await;
    let mode = async || status(&server).await["advisorEligibility"].clone();
    assert_eq!(mode().await, "prefer");
    for wanted in ["strict", "prefer"] {
        edit_and_reload(&server, |c| c["advisorEligibility"] = json!(wanted)).await;
        assert_eq!(mode().await, wanted);
    }
    edit_and_reload(&server, |c| remove(c, "advisorEligibility")).await;
    assert_eq!(mode().await, "strict");
}

async fn opus(port: u16, path: &str) -> RawResponse {
    let answer = post(port, path, &[], &json!({"model": OPUS, "max_tokens": 1, "messages": []})).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    answer
}

/// The credentials the stub saw, in order.
fn credentials(stub: &FakeUpstream) -> Vec<String> {
    let of = |r: &super::support::Received| r.header("authorization").or(r.header("x-api-key")).unwrap().to_string();
    stub.requests().iter().map(of).collect()
}

// js: extra-usage-priority.test.js:805
#[tokio::test(flavor = "local")]
async fn extra_usage_is_permitted_and_preferred_independently() {
    let stub = FakeUpstream::start(|req| {
        let spent = [("anthropic-ratelimit-unified-7d-utilization", "1")];
        let headers = if req.header("authorization").is_some() { &spent[..] } else { &[] };
        Reply::json_with(200, headers, &json!({"ok": true}))
    })
    .await;
    let mut subscription = oauth("subscription");
    subscription["allowExtraUsage"] = json!(true);
    let mut key = api_key("api", "api-key");
    key["priority"] = json!(100);
    let server = serve(json!({"proxy": {"apiKey": "test"}, "upstream": stub.url(), "quotaProbeSeconds": 0,
        "accounts": [subscription, key]}))
    .await;
    opus(server.port, "/v1/messages").await;
    opus(server.port, "/v1/messages").await;
    for (field, set) in
        [("allowExtraUsage", false), ("allowExtraUsage", true), ("preferExtraUsage", true), ("preferExtraUsage", false)]
    {
        edit_and_reload(&server, |c| match set {
            true => c["accounts"][0][field] = json!(true),
            false => remove(&mut c["accounts"][0], field),
        })
        .await;
        opus(server.port, "/v1/messages").await;
    }
    let expected = ["Bearer t-subscription", "api-key", "api-key", "api-key", "Bearer t-subscription", "api-key"];
    assert_eq!(credentials(&stub), expected, "{}", server.output());
}

// js: switch-on-session-reset.test.js:93
#[tokio::test(flavor = "local")]
async fn switch_on_session_reset_is_read_at_the_start_and_on_a_reload() {
    const HOUR: f64 = 3_600_000.0;
    let of_a = std::cell::Cell::new(0);
    let stub = FakeUpstream::start(move |req| {
        let at = |ms: f64| ((teamrouter::clock::now_ms() + ms) / 1000.0).floor().to_string();
        let on_a = req.header("authorization") == Some("Bearer t-a");
        of_a.set(of_a.get() + u32::from(on_a));
        let (u5, r5, u7, r7) = match (on_a, of_a.get()) {
            (true, 1) => ("0.99", at(HOUR), "0.5", at(6.0 * HOUR)),
            (true, _) => ("0.5", at(-60_000.0), "0.5", at(6.0 * HOUR)),
            (false, _) => ("0.2", at(4.0 * HOUR), "0.1", at(58.0 * HOUR)),
        };
        let headers = [
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", u5),
            ("anthropic-ratelimit-unified-5h-reset", r5.as_str()),
            ("anthropic-ratelimit-unified-7d-utilization", u7),
            ("anthropic-ratelimit-unified-7d-reset", r7.as_str()),
        ];
        Reply::json_with(200, &headers, &json!({"type": "message", "role": "assistant", "content": []}))
    })
    .await;
    let server = serve(json!({"proxy": {"apiKey": "test"}, "upstream": stub.url(), "quotaProbeSeconds": 0,
        "switchOnSessionReset": false, "accounts": [oauth("b"), oauth("a")]}))
    .await;
    // `a` is spent, `b`'s week is learned, `b` stays; then `a`'s window has reset, and with the setting off `b` stays.
    for path in ["/tc-acct/a/v1/messages", "/v1/messages", "/v1/messages", "/tc-acct/a/v1/messages", "/v1/messages"] {
        opus(server.port, path).await;
    }
    edit_and_reload(&server, |c| remove(c, "switchOnSessionReset")).await;
    opus(server.port, "/tc-acct/a/v1/messages").await;
    opus(server.port, "/v1/messages").await;
    let seen: Vec<String> = credentials(&stub).iter().map(|c| c.replace("Bearer t-", "")).collect();
    assert_eq!(seen, ["a", "b", "b", "a", "b", "a", "a"], "{}", server.output());
}

// js: codex-reset-strategy.test.js:669
#[tokio::test(flavor = "local")]
async fn a_reset_credit_limit_that_reads_as_off_is_named() {
    let server =
        serve(json!({"proxy": {"apiKey": "tc-test"}, "autoRedeemMaxShare": 50, "accounts": [api_key("a", "k-a")]}))
            .await;
    said(
        &server,
        "autoRedeemMaxShare is 50, which is not a fraction strictly between 0 and 1, so the cohort share cap is off",
    )
    .await;
    edit_and_reload(&server, |c| {
        c["autoRedeemMaxShare"] = json!(0.5);
        c["autoRedeemMaxPerDay"] = json!("2/day");
    })
    .await;
    said(&server, "autoRedeemMaxPerDay is \"2/day\", which is not a whole number above 0, so the per-day cap is off")
        .await;
}

// js: config-entry-ids.test.js:90
#[tokio::test(flavor = "local")]
async fn a_row_without_an_id_has_one_on_disk_after_the_reload_that_picks_it_up() {
    let server = serve(nowhere(json!([api_key("a", "k1")])).await).await;
    super::edit(&server, |c| c["accounts"].as_array_mut().unwrap().push(api_key("b", "k2")));
    assert_eq!(super::reload(&server).await["added"], 1);
    let ids = |config: &Value| [config["accounts"][0]["id"].clone(), config["accounts"][1]["id"].clone()];
    let minted = ids(&on_disk(&server));
    assert!(minted.iter().all(|id| id.as_str().is_some_and(|id| !id.is_empty())), "{minted:?}");
    super::reload(&server).await;
    assert_eq!(ids(&on_disk(&server)), minted);
}
