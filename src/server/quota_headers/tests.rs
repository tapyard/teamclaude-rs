use serde_json::json;

use super::*;
use crate::account_manager::WindowReading;
use crate::server::forward::tests::kit::{
    FakeUpstream, HOUR, Proxy, RawResponse, Reply, account, api_key, now_ms, pool, set_quota,
};

const P: &str = "anthropic-ratelimit-unified-";

fn seconds(ms: f64) -> String {
    js::to_string((ms / 1000.0).floor())
}

fn window(utilization: f64, reset_at: Option<f64>) -> Option<WindowReading> {
    Some(WindowReading { utilization: Some(utilization), reset_at })
}

/// 52% of the 5-hour window, 12% of the week, 5% of the month.
fn backend(now: f64) -> BackendQuota {
    BackendQuota {
        label: "Plan".into(),
        text: "5h 52%".into(),
        utilization: Some(0.52),
        at: now,
        five_hour: window(0.52, Some(now + 2.0 * HOUR)),
        weekly: window(0.12, Some(now + 72.0 * HOUR)),
        monthly: window(0.05, Some(now + 480.0 * HOUR)),
    }
}

fn pairs(headers: &Headers) -> Vec<(String, String)> {
    headers.iter().map(|(name, value)| (name.trim_start_matches(P).to_string(), value)).collect()
}

fn expected(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
}

// js: backend-quota-headers.test.js:18
// js: backend-quota-headers.test.js:28
// js: backend-quota-headers.test.js:36
#[test]
fn a_live_window_is_stated_as_a_share_and_a_reset() {
    let now = now_ms();
    let all = backend(now);
    let (five, week) = (seconds(now + 2.0 * HOUR), seconds(now + 72.0 * HOUR));
    assert_eq!(
        pairs(&backend_quota_headers(Some(&all), now)),
        expected(&[
            ("5h-utilization", "0.52"),
            ("5h-reset", &five),
            ("7d-utilization", "0.12"),
            ("7d-reset", &week),
            ("status", "allowed"),
        ])
    );
    let stale = BackendQuota { five_hour: window(0.3, None), weekly: window(0.4, Some(now - 1.0)), ..all.clone() };
    assert!(backend_quota_headers(Some(&stale), now).is_empty(), "not even a status");
    let week_only = BackendQuota { five_hour: None, ..all.clone() };
    let headers = backend_quota_headers(Some(&week_only), now);
    assert_eq!(headers.get(&format!("{P}5h-utilization")), None);
    assert_eq!(headers.get(&format!("{P}7d-utilization")), Some("0.12"));
    let month_only = BackendQuota { five_hour: None, weekly: None, ..all };
    assert!(backend_quota_headers(Some(&month_only), now).is_empty());
    assert!(backend_quota_headers(None, now).is_empty());
}

// js: backend-quota-headers.test.js:117
#[test]
fn a_reload_copies_the_three_settings() {
    for (config, strip, synthesize) in [
        (json!({"synthesizeQuotaHeaders": true}), false, true),
        (json!({"stripOverageHeaders": true}), true, false),
        (json!({"synthesizeQuotaHeaders": "yes"}), false, false),
        (json!({}), false, false),
    ] {
        let flags =
            json!({"stripOverageHeaders": strip, "synthesizeQuotaHeaders": synthesize, "poolQuotaHeaders": false});
        assert_eq!(reloaded_header_flags(&config), flags, "{config}");
    }
}

/// One request to a backend whose windows were probed.
async fn through_backend(config: Value, status: u16, headers: &'static [(&str, &str)]) -> RawResponse {
    let upstream = FakeUpstream::start(move |_| Reply::json_with(status, headers, &json!({"ok": true}))).await;
    let pool = pool(json!([api_key("kimi", json!({"upstream": upstream.url()}))]));
    account(&pool, 0).update(|a| a.quota.backend = Some(backend(now_ms())));
    let proxy = Proxy::start(&pool, "", config).await;
    let response = proxy.ask("x").await;
    assert_eq!(response.status, status);
    // What the client was told is no reading of the account's.
    let stated = headers.iter().find(|(name, _)| name.ends_with("5h-utilization"));
    let own = stated.map(|(_, value)| value.parse().unwrap());
    assert_eq!(account(&pool, 0).borrow().quota.unified_5h, own);
    response
}

fn stated(response: &RawResponse, name: &str) -> Option<String> {
    response.header(&format!("{P}{name}"))
}

// js: backend-quota-headers.test.js:86
// js: backend-quota-headers.test.js:98
// js: backend-quota-headers.test.js:106
// js: backend-quota-headers.test.js:124
#[tokio::test(flavor = "local")]
async fn a_backends_windows_are_stated_when_asked_for_and_not_stated_by_itself() {
    let on = || json!({"synthesizeQuotaHeaders": true});
    let response = through_backend(on(), 200, &[]).await;
    assert_eq!(stated(&response, "5h-utilization").as_deref(), Some("0.52"));
    assert!(stated(&response, "7d-reset").is_some());
    assert_eq!(stated(&response, "status").as_deref(), Some("allowed"));

    // Off, or an error, about which the proxy has no verdict.
    for (config, status) in [(json!({}), 200), (json!({"synthesizeQuotaHeaders": false}), 200), (on(), 400)] {
        let response = through_backend(config, status, &[]).await;
        assert_eq!((stated(&response, "5h-utilization"), stated(&response, "status")), (None, None));
    }

    let own: &[(&str, &str)] = &[
        ("anthropic-ratelimit-unified-status", "allowed_warning"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.9"),
    ];
    let response = through_backend(on(), 200, own).await;
    assert_eq!(stated(&response, "5h-utilization").as_deref(), Some("0.9"));
    assert_eq!(stated(&response, "status").as_deref(), Some("allowed_warning"));
    assert_eq!(stated(&response, "7d-utilization"), None);
}

// ── The pool in place of the account ─────────────────────────

/// An account about to reach its 5-hour cap.
fn near_cap(now: f64) -> Headers {
    let (hour, days) = (seconds(now + HOUR), seconds(now + 48.0 * HOUR));
    [
        ("status", "allowed_warning"),
        ("5h-status", "allowed_warning"),
        ("5h-utilization", "0.995"),
        ("5h-reset", &hour),
        ("5h-surpassed-threshold", "0.9"),
        ("7d-status", "allowed"),
        ("7d-utilization", "0.4"),
        ("7d-reset", &days),
        ("grace-5h-utilization", "0.1"),
        ("representative-claim", "five_hour"),
    ]
    .iter()
    .map(|(name, value)| (format!("{P}{name}"), value.to_string()))
    .collect()
}

// js: pool-quota-headers.test.js:26
// js: pool-quota-headers.test.js:46
// js: pool-quota-headers.test.js:55
#[test]
fn each_stated_window_takes_the_pools_reading() {
    let now = now_ms();
    let reading = |utilization: f64, hours: f64| PoolReading { utilization, reset_at: now + hours * HOUR };
    let mut headers = near_cap(now);
    headers.set("content-type", "application/json");
    let pool = [("5h", reading(0.2, 3.0)), ("7d", reading(0.1, 72.0)), ("7d_oi", reading(0.3, 72.0))];
    pool_quota_headers(&mut headers, &pool.into_iter().collect());
    let (five, week) = (seconds(now + 3.0 * HOUR), seconds(now + 72.0 * HOUR));
    assert_eq!(
        pairs(&headers),
        expected(&[
            ("status", "allowed"),
            ("5h-status", "allowed"),
            ("5h-utilization", "0.2"),
            ("5h-reset", &five),
            ("7d-status", "allowed"),
            ("7d-utilization", "0.1"),
            ("7d-reset", &week),
            ("representative-claim", "five_hour"),
            ("content-type", "application/json"),
        ]),
        "a window upstream did not state is not added"
    );

    // One that nobody has read loses its reading.
    let mut headers = near_cap(now);
    pool_quota_headers(&mut headers, &[("7d", reading(0.1, 72.0))].into_iter().collect());
    let get = |name: &str| headers.get(&format!("{P}{name}"));
    assert_eq!((get("5h-utilization"), get("5h-reset"), get("5h-status")), (None, None, Some("allowed")));
    assert_eq!(get("7d-utilization"), Some("0.1"));

    let mut headers = Headers::from([("anthropic-ratelimit-unified-status", "rejected")]);
    pool_quota_headers(&mut headers, &IndexMap::new());
    assert_eq!(headers.get("anthropic-ratelimit-unified-status"), Some("rejected"));
}

// js: pool-quota-headers.test.js:118
// js: pool-quota-headers.test.js:128
// js: pool-quota-headers.test.js:135
// js: pool-quota-headers.test.js:141
#[tokio::test(flavor = "local")]
async fn the_client_sees_the_pool_while_rotation_can_still_help() {
    let on = || json!({"poolQuotaHeaders": true});
    for (accounts, config, path, pooled) in [
        (2, on(), "/v1/messages", true),
        (1, on(), "/v1/messages", false),
        (2, json!({}), "/v1/messages", false),
        (2, on(), "/tc-acct/a/v1/messages", false),
    ] {
        let now = now_ms();
        let headers: Vec<(String, String)> = near_cap(now).iter().map(|(n, v)| (n.to_string(), v)).collect();
        let upstream = FakeUpstream::start(move |_| {
            let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
            Reply::json_with(200, &headers, &json!({"ok": true}))
        })
        .await;
        let entry =
            |name: &str, priority: u32| api_key(name, json!({"upstream": upstream.url(), "priority": priority}));
        let pool = pool([entry("a", 0), entry("b", 1)].into_iter().take(accounts).collect());
        if accounts == 2 {
            let idle = json!({"unified5h": 0.2, "unified5hReset": now + 3.0 * HOUR,
                "unified7d": 0.1, "unified7dReset": now + 72.0 * HOUR});
            set_quota(&account(&pool, 1), idle);
        }
        let proxy = Proxy::start(&pool, "", config).await;
        let response = proxy.post(path, &[], &json!({"model": "x", "messages": []})).await;
        let seen = |name: &str| stated(&response, name);
        if pooled {
            assert_eq!(seen("status").as_deref(), Some("allowed"));
            assert_eq!(seen("5h-utilization").as_deref(), Some("0.2"));
            assert_eq!((seen("5h-surpassed-threshold"), seen("grace-5h-utilization")), (None, None));
        } else {
            assert_eq!(seen("status").as_deref(), Some("allowed_warning"), "{path} {accounts}");
            assert_eq!(seen("5h-utilization").as_deref(), Some("0.995"));
            assert_eq!(seen("5h-surpassed-threshold").as_deref(), Some("0.9"));
        }
        assert_eq!(account(&pool, 0).borrow().quota.unified_5h, Some(0.995), "its own is on record");
    }
}
