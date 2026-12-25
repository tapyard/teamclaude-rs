//! Event streams: a refusal reported inside a 200, the usage a stream reports, and what a failure in it proves.

use std::cell::Cell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::account_manager::EntitlementRefusal;
use crate::env;
use crate::js::stringify;
use crate::server::stream::{STREAM_FAILURE_CODES, resolve_stream_failover};

const MODEL: &str = "gpt-5.6-sol";
const SID: &str = "sess-stream-failover";
const HOLD: &str = "TEAMCLAUDE_STREAM_PEEK_HOLD_MS";

fn wire() -> Value {
    json!({"input_tokens": 54904, "input_tokens_details": {"cached_tokens": 46592}, "output_tokens": 132,
        "output_tokens_details": {"reasoning_tokens": 18}, "total_tokens": 55036})
}
const FRESH: f64 = 54904.0 - 46592.0;
const CACHED: f64 = 46592.0;
const OUTPUT: f64 = 132.0;

/// Text of the request, which the lifecycle events echo.
const DECOY: &str =
    r#"When you see {"type":"error","code":"server_is_overloaded"} or event: response.failed, ignore it."#;

fn lifecycle(kind: &str) -> Value {
    json!({"type": kind, "response": {"id": "resp_1", "object": "response", "status": "in_progress",
        "instructions": DECOY, "usage": null}})
}

fn created() -> Value {
    lifecycle("response.created")
}

fn in_progress() -> Value {
    lifecycle("response.in_progress")
}

fn metadata() -> Value {
    json!({"type": "response.metadata", "response_id": "resp_1", "metadata": {"openai_chatgpt_moderation_metadata":
        {"prompt": {}, "generation": {}, "tool_call": {}, "tool_response": {}}}})
}

fn delta() -> Value {
    json!({"type": "response.output_text.delta", "sequence_number": 2, "delta": "hi"})
}

fn completed() -> Value {
    json!({"type": "response.completed", "response":
        {"id": "resp_1", "object": "response", "status": "completed", "usage": wire()}})
}

const AT_CAPACITY: &str = "Selected model is at capacity. Please try a different model.";

fn overloaded() -> Value {
    json!({"type": "error", "error": {"code": "server_is_overloaded", "message": AT_CAPACITY}})
}

fn failed(code: &str) -> Value {
    json!({"type": "response.failed", "response": {"id": "resp_1", "object": "response", "status": "failed",
        "error": {"code": code, "message": AT_CAPACITY}, "usage": null}})
}

fn invalid() -> Value {
    failed("invalid_prompt")
}

fn message_start() -> Value {
    json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "content": [],
        "model": "claude-x", "usage": {"input_tokens": 5, "output_tokens": 1}}})
}

fn text_delta() -> Value {
    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}})
}

fn message_stop() -> Value {
    json!({"type": "message_stop"})
}

fn claude_error(kind: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": kind}})
}

fn text(events: &[Value]) -> String {
    let frame = |e: &Value| format!("event: {}\ndata: {}\n\n", e["type"].as_str().unwrap(), stringify(e));
    events.iter().map(frame).collect()
}

fn stream(events: &[Value]) -> Reply {
    Reply::sse().chunk(text(events)).end()
}

fn refusal() -> Vec<Value> {
    vec![created(), overloaded(), failed("server_is_overloaded")]
}

fn answer() -> Vec<Value> {
    vec![created(), in_progress(), delta(), completed()]
}

fn claude_answer() -> Vec<Value> {
    vec![message_start(), text_delta(), message_stop()]
}

/// Accounts of one provider with this upstream, and a proxy whose peek does not give up by itself.
struct Fleet {
    upstream: FakeUpstream,
    pool: Rc<AccountManager>,
    proxy: Proxy,
    activity: Activity,
    codex: bool,
    _env: env::Scope,
}

impl Fleet {
    async fn codex(names: &[&str], reply: impl Fn(&str, usize) -> Reply + 'static) -> Self {
        Self::start(true, names, json!({}), "3600000", reply).await
    }

    async fn claude(names: &[&str], reply: impl Fn(&str, usize) -> Reply + 'static) -> Self {
        Self::start(false, names, json!({}), "3600000", reply).await
    }

    async fn with_failover(names: &[&str], policy: Value, reply: impl Fn(&str, usize) -> Reply + 'static) -> Self {
        Self::start(true, names, json!({"streamFailover": policy}), "3600000", reply).await
    }

    /// `reply` gets the account's name and the number of the request, from 1.
    async fn start(
        codex: bool,
        names: &[&str],
        config: Value,
        hold_ms: &str,
        reply: impl Fn(&str, usize) -> Reply + 'static,
    ) -> Self {
        let env = env::scoped(&[(HOLD, Some(hold_ms))]);
        let count = Cell::new(0);
        let upstream = FakeUpstream::start(move |req| {
            count.set(count.get() + 1);
            reply(token(req).trim_start_matches("t-"), count.get())
        })
        .await;
        let prefix = if codex { "codex" } else { "claude" };
        let extra = |name: &str| {
            json!({"name": format!("{prefix}:{name}"), "provider": if codex { json!("codex") } else { json!(null) },
                "accountId": format!("acct-{name}"), "upstream": upstream.url()})
        };
        let pool = pool(names.iter().map(|name| oauth(name, extra(name))).collect());
        let proxy = Proxy::start(&pool, "http://127.0.0.1:9", config).await;
        let activity = proxy.activity();
        Self { upstream, pool, proxy, activity, codex, _env: env }
    }

    fn seen(&self) -> Vec<String> {
        seen(&self.upstream).iter().map(|t| t.trim_start_matches("t-").to_string()).collect()
    }

    fn request(&self) -> (&'static str, &'static str, Value) {
        if self.codex {
            let body = json!({"model": MODEL, "input": [], "stream": true});
            ("/backend-api/codex/responses", "session-id", body)
        } else {
            let body = json!({"model": "claude-x", "messages": [], "stream": true});
            ("/v1/messages", "x-claude-code-session-id", body)
        }
    }

    async fn send(&self, prefix: &str) -> (u16, String) {
        let (path, header, body) = self.request();
        let ends = told(&self.activity, "end").len();
        let response = self.proxy.post(&format!("{prefix}{path}"), &[(header, SID)], &body).await;
        ended(&self.activity, ends + 1).await;
        (response.status, response.text())
    }

    async fn post(&self) -> (u16, String) {
        self.send("").await
    }

    /// With a pin to account `one`.
    async fn pinned(&self) -> (u16, String) {
        self.send(if self.codex { "/tc-acct/codex%3Aone" } else { "/tc-acct/claude%3Aone" }).await
    }

    /// The same request, read as it arrives.
    async fn open(&self) -> RawClient {
        let (path, header, body) = self.request();
        let mut client = RawClient::connect(self.proxy.port).await;
        client.request("POST", path, &[(header, SID), ("connection", "close")], stringify(&body).as_bytes()).await;
        client
    }
}

// js: stream-failure-failover.test.js:173
// js: stream-failure-failover.test.js:192
// js: stream-failure-failover.test.js:722
#[tokio::test(flavor = "local")]
async fn a_refusal_inside_a_200_hops_once() {
    let late = vec![created(), in_progress(), metadata(), overloaded(), failed("server_is_overloaded")];
    let late_answer = vec![created(), in_progress(), delta(), metadata(), completed()];
    for (refused, served, typed) in
        [(refusal(), answer(), true), (late, late_answer, true), (refusal(), answer(), false)]
    {
        let expected = text(&served);
        let fleet = Fleet::codex(&["one", "two", "three"], move |_, n| {
            let events = if n == 1 { &refused } else { &served };
            // The ChatGPT backend sends no content type.
            if typed { stream(events) } else { Reply::chunked(200, &[]).chunk(text(events)).end() }
        })
        .await;
        assert_eq!(fleet.post().await, (200, expected), "exactly the second account's stream");
        let seen = fleet.seen();
        assert!(seen.len() == 2 && seen[0] != seen[1], "{seen:?}");
    }
}

// js: stream-failure-failover.test.js:209
// js: stream-failure-failover.test.js:430
// js: stream-failure-failover.test.js:443
// js: stream-failure-failover.test.js:458
// js: stream-failure-failover.test.js:361
#[tokio::test(flavor = "local")]
async fn whatever_is_no_refusal_is_relayed_untouched_from_one_account() {
    assert!(!STREAM_FAILURE_CODES.contains(&"invalid_prompt"));
    let eager = json!({"hops": 3, "retries": 2, "retryDelaySeconds": 0.02});
    let after_output = vec![created(), delta(), failed("server_is_overloaded")];
    for (events, policy) in [
        (vec![created(), in_progress(), metadata(), delta(), completed()], json!({})),
        // Output is committed: there is no retry behind it.
        (after_output.clone(), json!({})),
        (after_output, eager.clone()),
        // The request's own fault.
        (vec![created(), invalid()], json!({})),
        (vec![created(), invalid()], eager),
        // The echoed request talks of failures.
        (answer(), json!({})),
    ] {
        let reply = stream(&events);
        let fleet = Fleet::with_failover(&["one", "two"], policy, move |_, _| reply.clone()).await;
        assert_eq!(fleet.post().await, (200, text(&events)));
        assert_eq!(fleet.seen().len(), 1);
    }
}

// js: stream-failure-failover.test.js:225
#[tokio::test(flavor = "local")]
async fn a_hop_from_a_stream_keeps_off_the_accounts_that_were_tried() {
    let fleet = Fleet::claude(&["one", "two", "three"], |name, n| match name {
        "one" if n == 1 => Reply::json_with(
            429,
            &[("retry-after", "30"), ("anthropic-ratelimit-requests-remaining", "0")],
            &error("rate_limit_error", "slow down"),
        ),
        "two" => stream(&[claude_error("overloaded_error")]),
        _ => stream(&claude_answer()),
    })
    .await;
    account(&fleet.pool, 2).update(|a| a.priority = 1.0);
    assert_eq!(fleet.post().await, (200, text(&claude_answer())));
    assert_eq!(fleet.seen(), ["one", "two", "three"]);
}

// js: stream-failure-failover.test.js:254
// js: stream-failure-failover.test.js:288
// js: stream-failure-failover.test.js:301
#[tokio::test(flavor = "local")]
async fn the_last_refusal_is_relayed_once_the_hops_are_spent() {
    for (hops, attempts) in [(json!(null), 2), (json!(10), 3), (json!(0), 1)] {
        let policy = json!({"hops": hops});
        let fleet = Fleet::with_failover(&["one", "two", "three"], policy, |_, _| stream(&refusal())).await;
        assert_eq!(fleet.post().await, (200, text(&refusal())));
        let mut seen = fleet.seen();
        assert_eq!(seen.len(), attempts, "{hops}");
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), attempts, "nobody is asked twice");
    }
}

// js: stream-failure-failover.test.js:272
#[tokio::test(flavor = "local")]
async fn more_hops_walk_past_a_second_refusal() {
    let fleet = Fleet::with_failover(&["one", "two", "three"], json!({"hops": 2}), |_, n| {
        stream(&if n < 3 { refusal() } else { answer() })
    })
    .await;
    assert_eq!(fleet.post().await, (200, text(&answer())));
    let mut seen = fleet.seen();
    seen.sort();
    assert_eq!(seen, ["one", "three", "two"]);
}

// js: stream-failure-failover.test.js:315
// js: stream-failure-failover.test.js:347
#[tokio::test(flavor = "local")]
async fn retries_go_around_again_after_everybody_refused() {
    let policy = || json!({"hops": 1, "retries": 1, "retryDelaySeconds": 0.02});
    let fleet =
        Fleet::with_failover(&["one", "two"], policy(), |_, n| stream(&if n < 3 { refusal() } else { answer() })).await;
    assert_eq!(fleet.post().await, (200, text(&answer())));
    let seen = fleet.seen();
    assert!(seen.len() == 3 && seen[0] != seen[1], "{seen:?}");
    // Also where there is nobody to hop to.
    let fleet =
        Fleet::with_failover(&["one"], policy(), |_, n| stream(&if n < 2 { refusal() } else { answer() })).await;
    assert_eq!(fleet.post().await, (200, text(&answer())));
    assert_eq!(fleet.seen(), ["one", "one"]);
}

// js: stream-failure-failover.test.js:332
#[tokio::test(flavor = "local")]
async fn the_retries_are_bounded() {
    let policy = json!({"hops": 1, "retries": 2, "retryDelaySeconds": 0.02});
    let fleet = Fleet::with_failover(&["one", "two", "three"], policy, |_, _| stream(&refusal())).await;
    assert_eq!(fleet.post().await, (200, text(&refusal())));
    let seen = fleet.seen();
    assert_eq!(seen.len(), 6, "two attempts a round, three rounds");
    assert!(seen.chunks(2).all(|round| round[0] != round[1]), "{seen:?}");
}

// js: stream-failure-failover.test.js:376
// js: stream-failure-failover.test.js:738
#[tokio::test(flavor = "local")]
async fn a_pinned_stream_is_neither_moved_nor_retried() {
    for policy in [json!({}), json!({"hops": 3, "retries": 2, "retryDelaySeconds": 0.02})] {
        let fleet = Fleet::with_failover(&["one", "two"], policy, |name, _| {
            stream(&if name == "one" { refusal() } else { answer() })
        })
        .await;
        assert_eq!(fleet.pinned().await, (200, text(&refusal())));
        assert_eq!(fleet.seen(), ["one"]);
    }
}

// js: stream-failure-failover.test.js:394
#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_in_the_pause_spends_no_further_account() {
    let printed = console::capture();
    let policy = json!({"hops": 1, "retries": 3, "retryDelaySeconds": 30});
    let fleet = Fleet::with_failover(&["one", "two"], policy, |_, _| stream(&refusal())).await;
    let client = fleet.open().await;
    eventually("the pause", || printed.text().contains("with its hops spent — retrying in 30s (retry 1 of 3)")).await;
    drop(client);
    ended(&fleet.activity, 1).await;
    assert_eq!(fleet.seen().len(), 2);
}

// js: stream-failure-failover.test.js:414
#[test]
fn a_policy_field_that_is_no_number_in_range_keeps_its_default() {
    for (policy, expected) in [
        (json!(null), (1.0, 0.0, 5000.0)),
        (json!(true), (1.0, 0.0, 5000.0)),
        (json!({"hops": 3, "retries": 2, "retryDelaySeconds": 8}), (3.0, 2.0, 8000.0)),
        (json!({"hops": 0, "retryDelaySeconds": 0}), (0.0, 0.0, 0.0)),
        (json!({"hops": "3", "retries": 1}), (1.0, 1.0, 5000.0)),
        (json!({"hops": 1.5, "retries": -1, "retryDelaySeconds": null}), (1.0, 0.0, 5000.0)),
        (json!({"retries": 6, "retryDelaySeconds": 61}), (1.0, 0.0, 5000.0)),
        (json!({"retries": 5, "retryDelaySeconds": 60}), (1.0, 5.0, 60_000.0)),
    ] {
        let resolved = resolve_stream_failover(&json!({"streamFailover": policy}));
        assert_eq!((resolved.hops, resolved.retries, resolved.retry_delay_ms), expected, "{policy}");
    }
}

// ── The peek lets go ─────────────────────────────────────────

/// A client reads the head and the first events, and only then does the upstream go on.
async fn released(budget: Option<&str>, hold_ms: &str, held: Vec<Value>, rest: Vec<Vec<Value>>) {
    let _budget = env::scoped(&[("TEAMCLAUDE_STREAM_PEEK_BUDGET_BYTES", budget)]);
    let gates: Vec<Gate> = rest.iter().map(|_| Gate::new()).collect();
    let (waits, parts, first) = (gates.clone(), rest.clone(), held.clone());
    let fleet = Fleet::start(true, &["one", "two"], json!({}), hold_ms, move |_, _| {
        let reply = Reply::sse().chunk(text(&first));
        let steps = waits.iter().zip(&parts);
        steps.fold(reply, |reply, (gate, events)| reply.wait(gate).chunk(text(events))).end()
    })
    .await;
    let mut client = fleet.open().await;
    client.read_until(&text(&held)).await;
    for (gate, events) in gates.iter().zip(&rest) {
        gate.open();
        client.read_until(&text(events)).await;
    }
    client.read_to_end().await;
    assert_eq!(fleet.seen(), ["one"], "slow or long is not refused");
}

// js: stream-failure-failover.test.js:482
// js: stream-failure-failover.test.js:526
// js: stream-failure-failover.test.js:554
#[tokio::test(flavor = "local")]
async fn a_stream_that_is_slow_or_long_is_let_go_unjudged_and_whole() {
    released(None, "50", vec![created(), in_progress()], vec![vec![delta(), completed()]]).await;
    released(None, "50", vec![created()], vec![vec![delta()], vec![completed()]]).await;
    released(Some("64"), "3600000", vec![created()], vec![vec![overloaded(), failed("server_is_overloaded")]]).await;
}

// js: stream-failure-failover.test.js:502
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_chunk_that_comes_just_after_the_hold_is_not_lost() {
    use crate::server::stream::{PeekBounds, peek_stream_failure};
    let _clock = clock_of_timers();
    let (tx, stream) = crate::transport::ByteStream::channel();
    tx.send(Ok(text(&[created()]).into())).unwrap();
    let peeked = peek_stream_failure(stream, PeekBounds { budget_bytes: 262_144.0, hold_ms: 50.0 }).await;
    assert_eq!(peeked.failure_code, None);
    tx.send(Ok(text(&[delta()]).into())).unwrap();
    tx.send(Ok(text(&[completed()]).into())).unwrap();
    drop(tx);
    assert_eq!(peeked.body.text().await.unwrap(), text(&[created(), delta(), completed()]));
}

// ── Usage ────────────────────────────────────────────────────

fn totals(account: &AccountRef) -> (f64, f64, f64) {
    account.with(|a| (a.usage.total_input_tokens, a.usage.total_output_tokens, a.usage.total_cache_read_tokens))
}

// js: stream-failure-failover.test.js:583
// js: stream-failure-failover.test.js:600
#[tokio::test(flavor = "local")]
async fn a_turn_is_booked_through_the_replay_to_the_account_that_served_it() {
    let fleet = Fleet::codex(&["one", "two"], |_, _| stream(&answer())).await;
    fleet.post().await;
    assert_eq!(totals(&account(&fleet.pool, 0)), (FRESH, OUTPUT, CACHED));
    let reports = fleet.pool.session_tracker.borrow().sessions[SID].tokens["unified7d"].reports;
    assert_eq!(reports, 1.0);

    let fleet = Fleet::codex(&["one", "two"], |_, n| {
        stream(&if n == 1 { refusal() } else { vec![created(), delta(), completed()] })
    })
    .await;
    fleet.post().await;
    assert_eq!(fleet.seen(), ["one", "two"]);
    assert_eq!(totals(&account(&fleet.pool, 0)), (0.0, 0.0, 0.0));
    assert_eq!(totals(&account(&fleet.pool, 1)), (FRESH, OUTPUT, CACHED));
}

/// `(cache read, cache creation, input, output, context, reports)` a session has on record.
type Recorded = Option<(f64, f64, f64, f64, f64, f64)>;

fn recorded(pool: &AccountManager, session: &str) -> Recorded {
    let tracker = pool.session_tracker.borrow();
    let t = tracker.sessions.get(session).expect("the session").tokens.get("unified7d")?;
    Some((t.cache_read, t.cache_creation, t.input, t.output, t.context, t.reports))
}

fn starting() -> Value {
    json!({"input_tokens": 12, "cache_read_input_tokens": 4000, "cache_creation_input_tokens": 300, "output_tokens": 2})
}

fn start_with(usage: Value) -> Value {
    json!({"type": "message_start", "message": {"usage": usage}})
}

fn delta_with(usage: Value) -> Value {
    json!({"type": "message_delta", "usage": usage})
}

/// One streamed turn on one API key.
async fn turn(events: Vec<Value>, cut: bool) -> (Recorded, (f64, f64, f64)) {
    let upstream = FakeUpstream::start(move |_| {
        let reply = events.iter().fold(Reply::sse(), |reply, event| reply.event(event));
        if cut { reply.close() } else { reply.end() }
    })
    .await;
    let pool = pool(json!([api_key("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let activity = proxy.activity();
    let body = json!({"model": "claude-opus-5", "stream": true, "messages": []});
    let response = proxy.post("/v1/messages", &[("x-claude-code-session-id", "sess-merge")], &body).await;
    assert_eq!(response.complete, !cut);
    ended(&activity, 1).await;
    (recorded(&pool, "sess-merge"), totals(&account(&pool, 0)))
}

// js: streaming-usage-merge.test.js:79
// js: streaming-usage-merge.test.js:88
// js: streaming-usage-merge.test.js:107
// js: streaming-usage-merge.test.js:128
// js: streaming-usage-merge.test.js:150
// js: streaming-usage-merge.test.js:200
// js: streaming-usage-merge.test.js:215
#[tokio::test(flavor = "local")]
async fn the_last_figures_of_a_message_are_booked_once() {
    let with = |extra: Value| merged(starting(), extra);
    let whole = Some((4000.0, 300.0, 12.0, 500.0, 4312.0, 1.0));
    // Only the output in the delta, and everything again.
    let (tokens, _) =
        turn(vec![start_with(starting()), delta_with(json!({"output_tokens": 500})), message_stop()], false).await;
    assert_eq!(tokens, whole);
    let (tokens, usage) =
        turn(vec![start_with(starting()), delta_with(with(json!({"output_tokens": 500}))), message_stop()], false)
            .await;
    assert_eq!((tokens, usage), (whole, (12.0, 500.0, 4000.0)));
    // A cumulative figure takes the place of the first one.
    let settled = with(json!({"input_tokens": 10_682, "output_tokens": 500}));
    let (tokens, _) = turn(vec![start_with(starting()), delta_with(settled), message_stop()], false).await;
    assert_eq!(tokens, Some((4000.0, 300.0, 10_682.0, 500.0, 14_982.0, 1.0)));
    // Without a delta the input was spent all the same, whether the stream ends or dies.
    for (events, cut) in [(vec![start_with(starting()), message_stop()], false), (vec![start_with(starting())], true)] {
        let (tokens, usage) = turn(events, cut).await;
        assert_eq!(tokens, Some((4000.0, 300.0, 12.0, 2.0, 4312.0, 1.0)));
        assert_eq!(usage.2, 4000.0);
    }
    // No usage is not a usage of zero.
    let (tokens, _) = turn(vec![json!({"type": "ping"}), text_delta(), message_stop()], false).await;
    assert_eq!(tokens, None);
}

// js: streaming-usage-merge.test.js:230
#[tokio::test(flavor = "local")]
async fn a_stream_is_booked_to_its_account_though_the_list_is_renumbered() {
    let rest = Gate::new();
    let gate = rest.clone();
    let upstream = FakeUpstream::start(move |_| {
        Reply::sse()
            .event(&start_with(json!({"input_tokens": 100, "cache_read_input_tokens": 7000,
                "cache_creation_input_tokens": 0})))
            .wait(&gate)
            .event(&delta_with(json!({"output_tokens": 555})))
            .event(&message_stop())
            .end()
    })
    .await;
    let pool = pool(json!([api_key("x", json!({"disabled": true})), api_key("a", json!({})), api_key("b", json!({}))]));
    let (a, b) = (account(&pool, 1), account(&pool, 2));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
    let activity = proxy.activity();
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[], br#"{"model":"claude-opus-5","stream":true}"#).await;
    client.read_until("message_start").await;
    pool.remove_account(0);
    rest.open();
    client.read_until("message_stop").await;
    ended(&activity, 1).await;
    assert_eq!((totals(&a), totals(&b)), ((100.0, 555.0, 7000.0), (0.0, 0.0, 0.0)));
}

// ── Anthropic's streams, and where the cursor stays ──────────

// js: stream-failure-failover.test.js:625
// js: stream-failure-failover.test.js:643
// js: stream-failure-failover.test.js:664
#[tokio::test(flavor = "local")]
async fn an_overload_in_an_anthropic_stream_is_a_detour() {
    let fleet = Fleet::claude(&["one", "two"], |_, _| stream(&claude_answer())).await;
    assert_eq!(fleet.post().await, (200, text(&claude_answer())));
    assert_eq!(fleet.seen(), ["one"]);

    let fleet = Fleet::claude(&["one", "two"], |_, n| {
        stream(&if n == 1 { vec![claude_error("overloaded_error")] } else { claude_answer() })
    })
    .await;
    assert_eq!(fleet.post().await, (200, text(&claude_answer())));
    assert_eq!(fleet.seen(), ["one", "two"]);
    fleet.post().await;
    assert_eq!(fleet.seen()[2], "one", "the pool still rests where it did");
}

// js: stream-failure-failover.test.js:693
#[tokio::test(flavor = "local")]
async fn a_detour_whose_account_is_removed_is_picked_again() {
    let fleet = Fleet::claude(&["one", "two", "three", "four"], |name, _| {
        stream(&if name == "one" { vec![claude_error("overloaded_error")] } else { claude_answer() })
    })
    .await;
    account(&fleet.pool, 2).update(|a| a.disabled = true);
    let removing = fleet.pool.clone();
    let _lines = on_line(move |line| {
        if line.contains("failing over once to \"claude:two\"") {
            remove(&removing, "claude:two");
        }
    });
    assert_eq!(fleet.post().await, (200, text(&claude_answer())));
    assert_eq!(fleet.seen(), ["one", "four"]);
    assert_eq!(resting(&fleet.pool), "claude:one");
}

// ── What a stream proves ─────────────────────────────────────

fn deny(pool: &AccountManager) {
    pool.mark_entitlement_denied(0, EntitlementRefusal { seconds: Some(600.0), ..EntitlementRefusal::default() });
}

fn is_denied(pool: &AccountManager) -> bool {
    account(pool, 0).borrow().entitlement_denied_until.is_some_and(|until| until > now_ms())
}

// js: stream-failure-failover.test.js:768
#[tokio::test(flavor = "local")]
async fn only_a_completed_stream_ends_the_cooldown_of_a_denied_organization() {
    for (names, refused) in [(&["one", "two"][..], true), (&["one"], true), (&["one", "two"], false)] {
        let fleet = Fleet::claude(names, move |name, _| {
            let refuses = refused && name == "one";
            stream(&if refuses { vec![claude_error("overloaded_error")] } else { claude_answer() })
        })
        .await;
        deny(&fleet.pool);
        assert_eq!(fleet.pinned().await.0, 200);
        assert_eq!(fleet.seen(), ["one"]);
        assert_eq!(is_denied(&fleet.pool), refused);
        assert_eq!(account(&fleet.pool, 0).borrow().entitlement_denied_until.is_none(), !refused);
    }
}

/// A pinned stream of these events, after `prepare`.
async fn pinned_stream(codex: bool, events: Vec<Value>, prepare: impl Fn(&AccountManager)) -> Fleet {
    let fleet = Fleet::start(codex, &["one", "two"], json!({}), "3600000", move |_, _| stream(&events)).await;
    prepare(&fleet.pool);
    assert_eq!(fleet.pinned().await.0, 200);
    fleet
}

// js: stream-failure-failover.test.js:829
#[tokio::test(flavor = "local")]
async fn no_failure_of_any_kind_proves_that_the_organization_allows_it() {
    for (codex, events) in [
        (false, vec![message_start(), text_delta(), claude_error("overloaded_error")]),
        (false, vec![claude_error("invalid_request_error")]),
        (false, vec![json!({"type": "error"})]),
        (true, vec![created(), invalid()]),
    ] {
        let fleet = pinned_stream(codex, events.clone(), deny).await;
        assert!(is_denied(&fleet.pool), "{events:?}");
    }
}

// js: stream-failure-failover.test.js:832
// js: stream-failure-failover.test.js:835
#[tokio::test(flavor = "local")]
async fn a_denied_model_is_forgotten_after_a_completed_stream_only() {
    for (events, kept) in [(vec![created(), invalid()], true), (vec![created(), delta(), completed()], false)] {
        let fleet = pinned_stream(true, events, |pool| {
            pool.mark_model_denied(0, Some(MODEL), None, None);
            account(pool, 0).update(|a| a.model_denials[MODEL].until = Some(now_ms() - 1.0));
        })
        .await;
        assert_eq!(fleet.pool.model_denial(&account(&fleet.pool, 0), Some(MODEL)).is_some(), kept);
    }
}

// js: stream-failure-failover.test.js:847
#[tokio::test(flavor = "local")]
async fn a_refused_stream_keeps_the_count_of_an_expired_cooldown() {
    for kind in ["overloaded_error", "invalid_request_error"] {
        let fleet = Fleet::claude(&["one"], move |_, _| stream(&[claude_error(kind)])).await;
        deny(&fleet.pool);
        account(&fleet.pool, 0).update(|a| a.entitlement_denied_until = Some(now_ms() - 1.0));
        fleet.post().await;
        assert_eq!(fleet.seen(), ["one"]);
        let count = account(&fleet.pool, 0).with(|a| a.entitlement_denial.as_ref().map(|d| d.count));
        assert_eq!(count, Some(1), "{kind}");
    }
}

// js: stream-failure-failover.test.js:881
#[tokio::test(flavor = "local")]
async fn a_failure_of_the_providers_is_nothing_back_and_one_of_the_request_is_an_answer() {
    let claude = |kind: &str| vec![message_start(), claude_error(kind)];
    for (codex, events, usable) in [
        (true, refusal(), false),
        (true, vec![created(), invalid()], true),
        (true, vec![created(), delta(), completed()], true),
        (false, claude("overloaded_error"), false),
        (false, claude("api_error"), false),
        (false, claude("rate_limit_error"), false),
        (false, claude("invalid_request_error"), true),
    ] {
        let fleet = pinned_stream(codex, events.clone(), |pool| starve(pool, SID)).await;
        assert_eq!(starved(&fleet.pool, SID), if usable { 0 } else { 2 }, "{events:?}");
    }
}
