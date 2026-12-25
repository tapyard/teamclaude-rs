//! Sessions and conversations: how a request is told to belong to one, where it goes, and the request to compact.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::compact_before_switch::{CompactAsks, MAX_COMPACT_ASKS, SESSION_GAP_MS};
use crate::server::listener::client_session_id;
use crate::transport::Headers;

const UUID: &str = "0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b";

// ── The id of a session ──────────────────────────────────────

// js: session-id-ingress.test.js:72
// js: session-id-ingress.test.js:108
#[test]
fn a_session_id_is_a_plain_tag() {
    let long = "x".repeat(128);
    let longer = "x".repeat(129);
    let claude = "x-claude-code-session-id";
    for (headers, expected) in [
        (vec![(claude, UUID)], Some(UUID)),
        (vec![(claude, "sess_1.a-b")], Some("sess_1.a-b")),
        (vec![(claude, long.as_str())], Some(long.as_str())),
        (vec![(claude, longer.as_str())], None),
        (vec![(claude, "")], None),
        (vec![(claude, "a/b")], None),
        (vec![(claude, "a\u{85}b")], None),
        (vec![(claude, "a, b")], None),
        (vec![], None),
        (vec![("session-id", UUID)], Some(UUID)),
        (vec![("session-id", "a/b")], None),
        (vec![("session-id", "a, b")], None),
        (vec![(claude, "sess-1"), ("session-id", UUID)], Some("sess-1")),
        (vec![(claude, "a/b"), ("session-id", UUID)], None),
    ] {
        let headers: Headers = headers.into_iter().collect();
        assert_eq!(client_session_id(&headers), expected, "{headers:?}");
    }
}

// js: session-id-ingress.test.js:52
// js: session-id-ingress.test.js:63
// js: session-id-ingress.test.js:101
#[tokio::test(flavor = "local")]
async fn a_malformed_id_is_no_session() {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let pool = pool(json!([api_key("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let (over, far_over) = ("x".repeat(129), "x".repeat(2000));
    for id in [UUID, "sess-1", "a b", &over, "id\u{85}", &far_over] {
        let headers = [("x-api-key", "k"), ("x-claude-code-session-id", id)];
        let body = json!({"model": "claude-sonnet-4-6", "messages": []});
        assert_eq!(proxy.post("/v1/messages", &headers, &body).await.status, 200, "{id}");
    }
    let headers = [("x-api-key", "k"), ("session-id", UUID), ("originator", "codex_cli_rs")];
    proxy.post("/v1/messages", &headers, &json!({"model": "claude-sonnet-4-6"})).await;
    let started: Vec<Option<String>> = told(&activity, "start").into_iter().map(|info| info.session_id).collect();
    let id = |id: &str| Some(id.to_string());
    assert_eq!(started, [id(UUID), id("sess-1"), None, None, None, None, id(UUID)]);
    assert_eq!(pool.session_tracker.borrow().sessions.keys().collect::<Vec<_>>(), [UUID, "sess-1"]);
}

// ── Conversations ────────────────────────────────────────────

/// A turn of the conversation that begins with `first`, after `turns` answers.
fn grown(first: &str, turns: usize) -> Value {
    let mut messages = vec![json!({"role": "user", "content": first})];
    for turn in 0..turns {
        messages.push(json!({"role": "assistant", "content": format!("turn {turn}")}));
        messages.push(json!({"role": "user", "content": "go on"}));
    }
    json!({"model": "claude-opus-5",
        "system": [{"type": "text", "text": "one system prompt, shared by every agent"}],
        "tools": [{"name": "Bash", "input_schema": {"type": "object"}}], "messages": messages})
}

async fn three_keys(distribute: bool) -> (FakeUpstream, Rc<AccountManager>, Proxy) {
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let options = ManagerOptions { distribute_sessions: json!(distribute), ..ManagerOptions::default() };
    let pool = pool_with(["a0", "a1", "a2"].iter().map(|n| api_key(n, json!({}))).collect(), options);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    (upstream, pool, proxy)
}

fn distinct(tokens: &[String]) -> usize {
    tokens.iter().collect::<HashSet<_>>().len()
}

// js: conversation-distribution.test.js:66
// js: conversation-distribution.test.js:127
#[tokio::test(flavor = "local")]
async fn a_fan_out_under_one_session_spreads_only_with_distribution_on() {
    for distribute in [true, false] {
        let (upstream, _pool, proxy) = three_keys(distribute).await;
        for first in ["orchestrate the review", "review auth", "review routing", "review quota"] {
            assert_eq!(proxy.turn(UUID, &grown(first, 0)).await.status, 200);
        }
        assert_eq!(distinct(&seen(&upstream)) > 1, distribute, "{:?}", seen(&upstream));
    }
}

// js: conversation-distribution.test.js:79
// js: conversation-distribution.test.js:93
#[tokio::test(flavor = "local")]
async fn a_conversation_stays_where_it_is_as_it_grows() {
    let (upstream, _pool, proxy) = three_keys(true).await;
    for turn in 0..5 {
        proxy.turn(UUID, &grown("the one conversation", turn)).await;
    }
    assert_eq!(distinct(&seen(&upstream)), 1);

    let (upstream, _pool, proxy) = three_keys(true).await;
    for turn in 0..3 {
        for who in ["task alpha", "task beta"] {
            proxy.turn(UUID, &grown(who, turn)).await;
        }
    }
    let seen = seen(&upstream);
    let of = |who: usize| seen.iter().skip(who).step_by(2).cloned().collect::<Vec<_>>();
    assert_eq!((distinct(&of(0)), distinct(&of(1))), (1, 1), "{seen:?}");
    assert_ne!(seen[0], seen[1], "each agent has its own");
}

fn sessions(pool: &AccountManager) -> Vec<Value> {
    pool.get_status(true)["sessions"]["items"].as_array().unwrap().clone()
}

// js: conversation-distribution.test.js:114
// js: conversation-distribution.test.js:139
#[tokio::test(flavor = "local")]
async fn the_readout_names_the_session_of_a_conversation() {
    let (_upstream, pool, proxy) = three_keys(true).await;
    for first in ["review auth", "review routing"] {
        proxy.turn(UUID, &grown(first, 0)).await;
    }
    let items = sessions(&pool);
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i["session"] == UUID));
    assert_ne!(items[0]["conversation"], items[1]["conversation"]);

    // A body that names no conversation pins by the session.
    let (_upstream, pool, proxy) = three_keys(true).await;
    for input in ["one", "two"] {
        proxy.turn(UUID, &json!({"model": "gpt-6", "instructions": "be nice", "input": input})).await;
    }
    let items = sessions(&pool);
    assert_eq!((items.len(), &items[0]["id"]), (1, &json!(UUID)));
}

// ── Compacting before a switch ───────────────────────────────

const OPUS: &str = "claude-opus-4-5";

struct Compacting {
    upstream: FakeUpstream,
    pool: Rc<AccountManager>,
    proxy: Proxy,
    activity: Activity,
    /// What the record of the asks takes for the time.
    clock: Rc<std::cell::Cell<f64>>,
}

/// One request of a conversation: its session, how it opens, how long it is, where it goes.
#[derive(Clone, Copy)]
struct Ask {
    session: Option<&'static str>,
    opening: &'static str,
    pad: usize,
    path: &'static str,
}

const ASK: Ask = Ask { session: Some("sess-1"), opening: "first task", pad: 6000, path: "/v1/messages" };

fn long(pad: usize) -> Ask {
    Ask { pad, ..ASK }
}

impl Ask {
    fn body(&self) -> Value {
        json!({"model": OPUS, "max_tokens": 16, "messages": [
            {"role": "user", "content": self.opening}, {"role": "assistant", "content": "x".repeat(self.pad)}]})
    }
}

impl Compacting {
    /// The upstream answers with these readings of the 5-hour window and the week, by account.
    async fn start(config: Value, quota: &[(&'static str, f64, f64)]) -> Self {
        Self::with(config, quota, json!([oauth("a", json!({})), oauth("b", json!({}))]), false).await
    }

    async fn with(config: Value, quota: &[(&'static str, f64, f64)], accounts: Value, distribute: bool) -> Self {
        let quota: HashMap<&str, (f64, f64)> = quota.iter().map(|(name, five, week)| (*name, (*five, *week))).collect();
        let upstream = FakeUpstream::start(move |req| {
            let token = token(req);
            let reset = ((now_ms() + 4.0 * HOUR) / 1000.0).floor().to_string();
            let (five, week) = quota.get(token.trim_start_matches("t-")).copied().unwrap_or((f64::NAN, f64::NAN));
            let mut headers = Vec::new();
            let (five_text, week_text) = (five.to_string(), week.to_string());
            for (window, share, text) in [("5h", five, &five_text), ("7d", week, &week_text)] {
                if !share.is_nan() {
                    headers.push((format!("anthropic-ratelimit-unified-{window}-utilization"), text.clone()));
                    headers.push((format!("anthropic-ratelimit-unified-{window}-reset"), reset.clone()));
                }
            }
            let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
            Reply::json_with(200, &headers, &message())
        })
        .await;
        let options = ManagerOptions { distribute_sessions: json!(distribute), ..ManagerOptions::default() };
        let pool = pool_with(accounts, options);
        let clock = Rc::new(std::cell::Cell::new(1_000_000.0));
        let time = clock.clone();
        pool.compact_asks.replace(CompactAsks::new(Rc::new(move || time.get()), MAX_COMPACT_ASKS));
        let proxy = Proxy::start(&pool, &upstream.url(), config).await;
        let activity = proxy.activity();
        Self { upstream, pool, proxy, activity, clock }
    }

    async fn send(&self, ask: Ask) -> RawResponse {
        self.send_through(&self.proxy, ask).await
    }

    async fn send_through(&self, proxy: &Proxy, ask: Ask) -> RawResponse {
        let headers: Vec<(&str, &str)> = ask.session.map(|s| ("x-claude-code-session-id", s)).into_iter().collect();
        proxy.post(ask.path, &headers, &ask.body()).await
    }

    async fn status(&self, ask: Ask) -> u16 {
        self.send(ask).await.status
    }

    /// The accounts the upstream was reached with.
    fn hits(&self) -> Vec<String> {
        seen(&self.upstream).iter().map(|t| t.trim_start_matches("t-").to_string()).collect()
    }
}

const NAN: f64 = f64::NAN;

fn on() -> Value {
    json!({"compactBeforeSwitch": {"minBodyBytes": 2000}})
}

// js: compact-before-switch-server.test.js:108
#[tokio::test(flavor = "local")]
async fn a_long_conversation_near_the_threshold_is_asked_to_compact_once() {
    let printed = console::capture();
    let fleet = Compacting::start(on(), &[("a", 0.95, NAN)]).await;
    assert_eq!(fleet.status(ASK).await, 200);
    assert_eq!(fleet.hits(), ["a"]);
    let pool = &fleet.pool;
    let load = || {
        let mut tracker = pool.session_tracker.borrow_mut();
        let (pins, recent) = (tracker.live_pins(now_ms()), tracker.recent_requests_for(0, now_ms()));
        (pool.current_index.get(), pins, recent, account(pool, 0).borrow().quota.clone())
    };
    let before = load();
    assert_eq!(before.3.unified_5h, Some(0.95));

    let asked = fleet.send(long(8000)).await;
    assert_eq!((asked.status, fleet.hits().len()), (400, 1));
    assert_eq!(load(), before, "nothing moved and nothing was counted");
    assert_eq!(asked.header("content-type").as_deref(), Some("application/json"));
    assert_eq!(asked.header("x-should-retry").as_deref(), Some("false"));
    assert_eq!(asked.header("request-id"), None);
    let bytes = crate::js::stringify(&long(8000).body()).len();
    let tokens = bytes.div_ceil(4);
    let text = asked.text();
    let start = format!(
        "{{\"type\":\"error\",\"error\":{{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: {tokens} tokens > "
    );
    let maximum = text.strip_prefix(&start).unwrap_or_else(|| panic!("{text}")).strip_suffix(" maximum\"}}").unwrap();
    assert!(maximum.parse::<usize>().unwrap() < tokens);

    // The compaction itself, and the conversation it makes.
    assert_eq!(fleet.status(long(8200)).await, 200);
    assert_eq!(fleet.status(Ask { opening: "summary of the above", ..long(3000) }).await, 200);
    assert_eq!(fleet.hits(), ["a", "a", "a"]);
    assert_eq!(pool.compact_asks.borrow().asked, 1);
    let row = told(&fleet.activity, "end").into_iter().find(|info| info.status == Some(400)).unwrap();
    assert_eq!(row.account.as_deref(), Some("(compact before switch: a)"));
    assert_eq!(row.session_id.as_deref(), Some("sess-1"));
    let lines: Vec<String> = printed.lines().into_iter().filter(|l| l.contains("compactBeforeSwitch")).collect();
    assert_eq!(lines.len(), 1);
    let line = "Asked session sess-1 to compact before \"a\" switches: unified5h is at 95%, switch threshold 98%";
    assert!(lines[0].contains(line), "{}", lines[0]);
}

// js: compact-before-switch-server.test.js:159
// js: compact-before-switch-server.test.js:172
// js: compact-before-switch-server.test.js:180
#[tokio::test(flavor = "local")]
async fn only_a_long_body_inside_the_margin_is_asked() {
    for (five, week, pad, status, hits) in [
        (0.2, 0.96, 8000, 400, &["a"][..]),
        // Forwarded, and a week that has just become known moves it.
        (0.9, 0.9, 8000, 200, &["a", "b"]),
        (0.95, NAN, 500, 200, &["a", "a"]),
        // At the threshold it is too late: the request rotates.
        (0.99, NAN, 8000, 200, &["a", "b"]),
    ] {
        let fleet = Compacting::start(on(), &[("a", five, week)]).await;
        fleet.send(ASK).await;
        assert_eq!(fleet.status(long(pad)).await, status, "{five} {week} {pad}");
        assert_eq!(fleet.hits(), hits);
    }
}

// js: compact-before-switch-server.test.js:188
// js: compact-before-switch-server.test.js:202
#[tokio::test(flavor = "local")]
async fn a_pin_a_token_count_and_a_key_are_never_asked() {
    let fleet = Compacting::start(on(), &[("a", 0.95, NAN)]).await;
    fleet.send(ASK).await;
    assert_eq!(fleet.status(Ask { path: "/tc-acct/a/v1/messages", ..long(8000) }).await, 200);
    let pin = |account| fleet.pool.session_pins.borrow_mut().set("sess-1", account, now_ms());
    pin(Some("a"));
    assert_eq!(fleet.status(long(8000)).await, 200);
    pin(None);
    assert_eq!(fleet.status(Ask { path: "/v1/messages/count_tokens", ..long(8000) }).await, 200);
    assert_eq!(fleet.status(Ask { session: None, ..long(8000) }).await, 200);
    assert_eq!(fleet.hits().len(), 5);
    assert_eq!(fleet.status(long(8000)).await, 400, "the completion of a session is");
    assert_eq!(fleet.hits().len(), 5);

    let keys = json!([api_key("a", json!({"apiKey": "t-a"})), api_key("b", json!({"apiKey": "t-b"}))]);
    let fleet = Compacting::with(on(), &[("a", 0.95, NAN)], keys, false).await;
    fleet.send(ASK).await;
    assert_eq!(account(&fleet.pool, 0).borrow().quota.unified_5h, Some(0.95));
    assert_eq!(fleet.status(long(8000)).await, 200);
    assert_eq!(fleet.hits().len(), 2);
}

// js: compact-before-switch-server.test.js:220
#[tokio::test(flavor = "local")]
async fn the_live_config_switches_it_on_and_off() {
    let fleet = Compacting::start(json!({}), &[("a", 0.95, NAN)]).await;
    let set = |value: Value| fleet.proxy.config.borrow_mut()["compactBeforeSwitch"] = value;
    fleet.send(ASK).await;
    assert_eq!(fleet.status(long(8000)).await, 200);
    for off in [json!(false), json!("yes"), json!(1), json!(null)] {
        set(off.clone());
        assert_eq!(fleet.status(long(8000)).await, 200, "{off}");
    }
    assert_eq!(fleet.hits().len(), 6);
    assert!(fleet.pool.compact_asks.borrow().conversations.is_empty());
    set(json!({"minBodyBytes": 2000}));
    assert_eq!(fleet.status(long(8000)).await, 400);
    let second = |pad| Ask { session: Some("sess-2"), opening: "second task", ..long(pad) };
    fleet.send(second(6000)).await;
    fleet.proxy.config.borrow_mut().as_object_mut().unwrap().shift_remove("compactBeforeSwitch");
    assert_eq!(fleet.status(second(8000)).await, 200);
    assert_eq!(fleet.hits().len(), 8);
}

// js: compact-before-switch-server.test.js:246
#[tokio::test(flavor = "local")]
async fn it_is_asked_again_only_after_its_cooldowns() {
    let config = json!({"compactBeforeSwitch": {"minBodyBytes": 2000, "cooldownSeconds": 600}});
    let fleet = Compacting::start(config, &[("a", 0.95, NAN)]).await;
    let summary = |pad| Ask { opening: "summary", ..long(pad) };
    let advance = |ms: f64| fleet.clock.set(fleet.clock.get() + ms);
    fleet.send(ASK).await;
    assert_eq!(fleet.status(long(8000)).await, 400);
    assert_eq!(fleet.status(long(20_000)).await, 200);
    assert_eq!(fleet.status(summary(9000)).await, 200);
    assert_eq!(fleet.status(summary(9000)).await, 200, "inside the gap of the session");
    advance(SESSION_GAP_MS);
    assert_eq!(fleet.status(summary(5000)).await, 200, "smaller than what was asked");
    assert_eq!(fleet.hits().len(), 5);
    assert_eq!(fleet.status(summary(9000)).await, 400, "grown back to it");
    advance(600_000.0);
    assert_eq!(fleet.status(long(8000)).await, 400, "the first conversation, after its cooldown");
    assert_eq!(fleet.hits().len(), 5);
}

// js: compact-before-switch-server.test.js:267
#[tokio::test(flavor = "local")]
async fn with_distribution_only_the_conversation_on_the_spent_account_is_asked() {
    let accounts = json!([oauth("a", json!({})), oauth("b", json!({}))]);
    let quota = [("a", 0.2, NAN), ("b", 0.96, NAN)];
    let fleet = Compacting::with(on(), &quota, accounts, true).await;
    let one = Ask { opening: "one", ..ASK };
    let two = Ask { session: Some("sess-2"), opening: "two", ..ASK };
    fleet.send(one).await;
    // Its conversation is busy, so the second goes elsewhere.
    let placed = fleet.pool.session_tracker.borrow().sessions.keys().next().unwrap().clone();
    fleet.pool.begin_session(Some(&placed), None);
    fleet.send(two).await;
    assert_ne!(fleet.hits()[0], fleet.hits()[1]);
    let (near, far) = if fleet.hits()[0] == "b" { (one, two) } else { (two, one) };
    assert_eq!(fleet.status(Ask { pad: 8000, ..far }).await, 200);
    assert_eq!(fleet.hits()[2..], ["a"]);
    assert_eq!(fleet.status(Ask { pad: 8000, ..near }).await, 400);
    assert_eq!(fleet.hits().len(), 3);
    assert_eq!(fleet.status(Ask { pad: 8200, ..near }).await, 200);
    assert_eq!(fleet.hits()[3..], ["b"]);
}

// js: compact-before-switch-server.test.js:300
#[tokio::test(flavor = "local")]
async fn every_listener_of_the_pool_knows_who_was_asked() {
    let fleet = Compacting::start(on(), &[("a", 0.95, NAN)]).await;
    let second = Proxy::start(&fleet.pool, &fleet.upstream.url(), on()).await;
    fleet.send(ASK).await;
    assert_eq!(fleet.status(long(8000)).await, 400);
    assert_eq!(fleet.send_through(&second, long(8200)).await.status, 200);
    assert_eq!(fleet.hits(), ["a", "a"]);
}
