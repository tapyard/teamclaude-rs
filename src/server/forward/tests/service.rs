//! Which account serves in the cases that need the whole path: a cordon, a session's pin, extra usage, what an answer
//! records about its account.

use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;

const OPUS: &str = "claude-opus-5";
const SESSION: &str = "5f0c1d2e-3a4b-4c5d-8e6f-7a8b9c0d1e2f";

// ── A cordon ─────────────────────────────────────────────────

struct Fleet {
    upstream: FakeUpstream,
    pool: Rc<AccountManager>,
    proxy: Proxy,
}

impl Fleet {
    async fn start(accounts: usize, distribute: bool) -> Self {
        let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
        let accounts = (0..accounts).map(|i| api_key(&format!("a{i}"), json!({}))).collect();
        let options = ManagerOptions { distribute_sessions: json!(distribute), ..ManagerOptions::default() };
        let pool = pool_with(accounts, options);
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        Self { upstream, pool, proxy }
    }

    /// A turn of the conversation that opens with `first`; `grown` when it is not the first one.
    async fn post(&self, first: &str, grown: bool) -> RawResponse {
        let mut messages = vec![json!({"role": "user", "content": first})];
        if grown {
            messages.push(json!({"role": "assistant", "content": "turn 0"}));
            messages.push(json!({"role": "user", "content": "turn 1"}));
        }
        self.proxy.turn(SESSION, &json!({"model": OPUS, "messages": messages})).await
    }

    /// Who served such a turn.
    async fn server(&self, first: &str, grown: bool) -> String {
        assert_eq!(self.post(first, grown).await.status, 200);
        seen(&self.upstream).pop().unwrap()
    }
}

// js: account-cordon.test.js:62
#[tokio::test(flavor = "local")]
async fn a_cordoned_account_keeps_its_conversation_and_gets_no_new_one() {
    let fleet = Fleet::start(2, false).await;
    assert_eq!(fleet.server("the running one", false).await, "sk-a0");
    fleet.pool.set_cordoned(0, true);
    assert_eq!(fleet.server("a new one", false).await, "sk-a1");
    assert_eq!(fleet.server("the running one", true).await, "sk-a0");
    assert_eq!(fleet.server("a new one", true).await, "sk-a1");
    let untagged = json!({"model": OPUS, "messages": [{"role": "user", "content": "untagged"}]});
    assert_eq!(fleet.proxy.post("/v1/messages", &[], &untagged).await.status, 200);
    assert_eq!(seen(&fleet.upstream).last().unwrap(), "sk-a1");
    fleet.pool.set_cordoned(0, false);
    fleet.pool.set_current_account(0);
    assert_eq!(fleet.server("after the uncordon", false).await, "sk-a0");
}

// js: account-cordon.test.js:83
#[tokio::test(flavor = "local")]
async fn with_distribution_on_a_cordon_is_the_same() {
    let fleet = Fleet::start(3, true).await;
    for first in ["one", "two", "three"] {
        fleet.server(first, false).await;
    }
    let cordoned = seen(&fleet.upstream)[0].clone();
    fleet.pool.set_cordoned(cordoned["sk-a".len()..].parse().unwrap(), true);
    for first in ["four", "five", "six", "seven"] {
        assert_ne!(fleet.server(first, false).await, cordoned);
    }
    assert_eq!(fleet.server("one", true).await, cordoned);
}

// js: account-cordon.test.js:96
#[tokio::test(flavor = "local")]
async fn what_moves_a_conversation_moves_it_off_a_cordoned_account_too() {
    for spent in [true, false] {
        let fleet = Fleet::start(2, false).await;
        fleet.server("running", false).await;
        fleet.pool.set_cordoned(0, true);
        if spent {
            account(&fleet.pool, 0).update(|a| a.status = AccountStatus::Exhausted);
        } else {
            account(&fleet.pool, 1).update(|a| a.priority = -1.0);
        }
        assert_eq!(fleet.server("running", true).await, "sk-a1");
    }
}

// js: account-cordon.test.js:189
#[tokio::test(flavor = "local")]
async fn a_conversation_kept_on_a_cordoned_account_waits_for_that_account() {
    let fleet = Fleet::start(2, false).await;
    fleet.server("running", false).await;
    fleet.pool.set_cordoned(0, true);
    fleet.pool.set_disabled(1, true);
    account(&fleet.pool, 0).update(|a| {
        a.status = AccountStatus::Throttled;
        a.rate_limited_until = Some(now_ms() + HOUR);
    });
    let response = fleet.post("running", true).await;
    assert_eq!(response.status, 429);
    for wrong in ["no_eligible_account", "is cordoned"] {
        assert!(!response.text().contains(wrong), "{}", response.text());
    }
}

// ── The pin of a session ─────────────────────────────────────

// js: session-pin.test.js:103
// js: session-pin.test.js:121
#[tokio::test(flavor = "local")]
async fn a_launch_pin_wins_over_the_sessions_and_a_pin_to_nobody_is_a_404() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &message())).await;
    let pool = pool(json!([api_key("a", json!({})), api_key("b", json!({})), api_key("c", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let headers = [("x-api-key", "k"), ("x-claude-code-session-id", SESSION)];
    let body = json!({"model": "claude-sonnet-4-6", "max_tokens": 1, "messages": []});
    pool.session_pins.borrow_mut().set(SESSION, Some("b"), now_ms());
    proxy.post("/tc-acct/c/v1/messages", &headers, &body).await;
    proxy.post("/v1/messages", &headers, &body).await;
    assert_eq!(seen(&upstream), ["sk-c", "sk-b"]);

    pool.session_pins.borrow_mut().set(SESSION, Some("ghost"), now_ms());
    let response = proxy.post("/v1/messages", &headers, &body).await;
    assert_eq!(response.status, 404);
    let message = response.json()["error"]["message"].as_str().unwrap().to_string();
    assert!(message.contains("Unknown account pin \"ghost\" (session pin"), "{message}");
    assert_eq!(upstream.requests().len(), 2, "nothing reached upstream");
}

// ── Extra usage ──────────────────────────────────────────────

// js: extra-usage-fallback.test.js:585
// js: extra-usage-fallback.test.js:600
#[tokio::test(flavor = "local")]
async fn a_refused_probe_hops_to_the_account_that_may_bill() {
    let quota = [
        ("retry-after", "3600"),
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-7d-status", "rejected"),
        ("anthropic-ratelimit-unified-7d-utilization", "1.0"),
    ];
    let rate = [("retry-after", "30"), ("anthropic-ratelimit-unified-status", "allowed")];
    for headers in [&quota[..], &rate[..]] {
        let refusal = Reply::json_with(429, headers, &error("rate_limit_error", "quota"));
        let upstream =
            FakeUpstream::start(
                move |req| {
                    if token(req) == "t-a" { refusal.clone() } else { Reply::json(200, &message()) }
                },
            )
            .await;
        let paid = oauth("paid", json!({"allowExtraUsage": true, "priority": 1}));
        let pool = pool(json!([oauth("a", json!({})), paid]));
        set_quota(&account(&pool, 0), json!({"unified7d": 0.99}));
        set_quota(&account(&pool, 1), json!({"unified7d": 1}));
        let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
        assert_eq!(proxy.ask(OPUS).await.status, 200);
        assert_eq!(seen(&upstream), ["t-a", "t-paid"]);
    }
}

// ── What an answer records ───────────────────────────────────

// js: outside-spend.test.js:290
#[tokio::test(flavor = "local")]
async fn an_account_is_busy_from_dispatch_to_the_end_of_the_stream() {
    let release = Gate::new();
    let gate = release.clone();
    let upstream = FakeUpstream::start(move |_| {
        Reply::sse().event(&json!({"type": "ping"})).wait(&gate).event(&json!({"type": "message_stop"})).end()
    })
    .await;
    let pool = pool(json!([api_key("k", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let account = account(&pool, 0);
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[], b"{\"model\":\"claude-opus-5\",\"stream\":true}").await;
    client.read_until("ping").await;
    {
        let a = account.borrow();
        assert_eq!((a.usage.total_requests, a.in_flight, a.activity_open), (1, 0, 1));
    }
    release.open();
    client.read_until("message_stop").await;
    eventually("the end of the activity", || account.borrow().activity_open == 0).await;
    assert_eq!(account.borrow().activity_seq, 1);
}

// js: claude-session-window.test.js:308
#[tokio::test(flavor = "local")]
async fn only_a_served_answer_says_whether_the_plan_has_a_session_window() {
    let reset = crate::js::to_string(((now_ms() + 72.0 * HOUR) / 1000.0).floor());
    let first = std::cell::Cell::new(true);
    let upstream = FakeUpstream::start(move |_| {
        let headers = [
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.4"),
            ("anthropic-ratelimit-unified-7d-reset", reset.as_str()),
            ("anthropic-ratelimit-unified-status", "allowed"),
        ];
        let refused = first.replace(false);
        let body: Value = if refused { error("invalid_request_error", "bad") } else { message() };
        Reply::json_with(if refused { 400 } else { 200 }, &headers, &body)
    })
    .await;
    let pool = pool(json!([oauth("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    for (status, stated) in [(400, None), (200, Some(false))] {
        assert_eq!(proxy.ask(OPUS).await.status, status);
        let quota = account(&pool, 0).borrow().quota.clone();
        assert_eq!((quota.unified_7d, quota.session_window_stated), (Some(0.4), stated));
    }
}

// js: quota-seen-at.test.js:204
#[tokio::test(flavor = "local")]
async fn each_reading_carries_the_time_it_was_taken() {
    let upstream = FakeUpstream::start(|req| {
        let headers = if req.path.starts_with("/backend-api/codex") {
            [("x-codex-primary-used-percent", "35"), ("x-codex-primary-window-minutes", "10080")]
        } else {
            [
                ("anthropic-ratelimit-unified-5h-utilization", "0.2"),
                ("anthropic-ratelimit-unified-7d-utilization", "0.4"),
            ]
        };
        Reply::json_with(200, &headers, &json!({}))
    })
    .await;
    let codex = json!({"provider": "codex", "accountId": "codex-id", "upstream": upstream.url()});
    let pool = pool(json!([
        oauth("claude", json!({"accountUuid": "p1"})),
        oauth("idle", json!({"accountUuid": "p2"})),
        oauth("codex", codex),
    ]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let before = now_ms();
    proxy.ask("claude-sonnet-5").await;
    proxy.post("/backend-api/codex/responses", &[], &json!({"model": "gpt-5.6-sol", "input": []})).await;
    let after = now_ms();
    let status = pool.get_status(false);
    let reading = |index: usize, bucket: &str| {
        let quota = &status["accounts"][index]["quota"];
        let seen_at = &quota[format!("{bucket}SeenAt")];
        assert_eq!(quota[bucket].is_null(), seen_at.is_null(), "{index} {bucket}");
        assert!(seen_at.as_f64().is_none_or(|at| (before..=after).contains(&at)), "{index} {bucket}: {seen_at}");
        quota[bucket].as_f64()
    };
    assert_eq!((reading(0, "unified5h"), reading(0, "unified7d")), (Some(0.2), Some(0.4)));
    assert_eq!((reading(1, "unified5h"), reading(1, "unified7d")), (None, None));
    assert_eq!((reading(2, "unified5h"), reading(2, "unified7d")), (None, Some(0.35)));
}

// ── The headers about paid overage ───────────────────────────

const OVERAGE: [(&str, &str); 7] = [
    ("anthropic-ratelimit-unified-overage-status", "rejected"),
    ("anthropic-ratelimit-unified-overage-disabled-reason", "org_level_disabled"),
    ("anthropic-ratelimit-unified-overage-reset", "1893456000"),
    ("anthropic-ratelimit-unified-overage-in-use", "false"),
    ("anthropic-ratelimit-unified-overage-period-monthly-utilization", "0"),
    ("anthropic-ratelimit-unified-overage-period-channel-utilization", "0"),
    ("anthropic-ratelimit-unified-upgrade-paths", "extra_usage"),
];

const PLAN: [(&str, &str); 8] = [
    ("anthropic-ratelimit-unified-status", "allowed"),
    ("anthropic-ratelimit-unified-5h-status", "allowed"),
    ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
    ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
    ("anthropic-ratelimit-unified-7d-utilization", "0.9"),
    ("anthropic-ratelimit-unified-7d_oi-utilization", "0.55"),
    ("anthropic-ratelimit-unified-representative-claim", "five_hour"),
    ("anthropic-ratelimit-unified-fallback-percentage", "0.5"),
];

fn assert_overage(response: &RawResponse, stripped: bool) {
    for (name, value) in OVERAGE {
        assert_eq!(response.header(name).as_deref(), (!stripped).then_some(value), "{name}");
    }
    for (name, value) in PLAN {
        assert_eq!(response.header(name).as_deref(), Some(value), "{name}");
    }
}

// js: overage-headers.test.js:124
#[test]
fn the_overage_family_is_its_prefix_and_the_upgrade_paths() {
    let is = crate::server::quota_headers::is_overage_header;
    assert!(OVERAGE.iter().all(|(name, _)| is(name)));
    assert!(is("Anthropic-RateLimit-Unified-Overage-Status"));
    assert!(!PLAN.iter().any(|(name, _)| is(name)));
    assert!(!is("retry-after") && !is("anthropic-ratelimit-unified-overage"));
}

// js: overage-headers.test.js:132
// js: overage-headers.test.js:171
#[tokio::test(flavor = "local")]
async fn the_overage_headers_stay_here_only_when_asked() {
    for (config, stripped) in [
        (json!({"stripOverageHeaders": true}), true),
        (json!({}), false),
        (json!({"stripOverageHeaders": false}), false),
    ] {
        let upstream =
            FakeUpstream::start(|_| Reply::json_with(200, &[&OVERAGE[..], &PLAN].concat(), &message())).await;
        let pool = pool(json!([oauth("a", json!({}))]));
        let proxy = Proxy::start(&pool, &upstream.url(), config).await;
        assert_overage(&proxy.ask("x").await, stripped);
        // The account reads them before they are taken out.
        let quota = account(&pool, 0).borrow().quota.clone();
        assert_eq!((quota.unified_5h, quota.unified_7d, quota.unified_7d_fable), (Some(0.42), Some(0.9), Some(0.55)));
    }
}

// js: overage-headers.test.js:726
#[tokio::test(flavor = "local")]
async fn a_request_keeps_the_setting_it_was_dispatched_with() {
    let _env = crate::env::scoped(&[("TEAMCLAUDE_STREAM_PEEK_HOLD_MS", Some("3600000"))]);
    for dispatched in [false, true] {
        let config: Rc<std::cell::RefCell<Option<crate::config::LiveConfig>>> = Rc::default();
        let (shared, first) = (config.clone(), std::cell::Cell::new(true));
        let upstream = FakeUpstream::start(move |_| {
            let headers = [&[("content-type", "text/event-stream")][..], &OVERAGE, &PLAN].concat();
            let reply = Reply::chunked(200, &headers);
            if first.replace(false) {
                // A reload while the first attempt runs.
                shared.borrow().as_ref().unwrap().borrow_mut()["stripOverageHeaders"] = json!(!dispatched);
                return reply.event(&error("overloaded_error", "Overloaded")).end();
            }
            let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}});
            reply.event(&start).event(&json!({"type": "message_stop"})).end()
        })
        .await;
        let own = |name: &str| oauth(name, json!({"accountId": format!("acct-{name}"), "upstream": upstream.url()}));
        let pool = pool(json!([own("one"), own("two")]));
        let proxy = Proxy::start(&pool, "", json!({"stripOverageHeaders": dispatched})).await;
        config.replace(Some(proxy.config.clone()));
        let ask = || async {
            proxy.post("/v1/messages", &[], &json!({"model": "claude-x", "messages": [], "stream": true})).await
        };
        let hopped = ask().await;
        assert_eq!((hopped.status, seen(&upstream)), (200, vec!["t-one".to_string(), "t-two".to_string()]));
        assert_overage(&hopped, dispatched);
        assert_overage(&ask().await, !dispatched);
    }
}
