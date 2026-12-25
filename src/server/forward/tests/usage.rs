//! What a request costs and what the activity log is told: usage, its account and session, the error's type, the
//! history.

use std::cell::Cell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::js::date::iso_string;
use crate::server::forward::Booked;
use crate::server::stream::{UsageSink, extract_usage_from_body, stream_response};
use crate::transport::{ByteStream, Response};
use crate::usage::db::{Store, StoreOptions, open_usage_store};
use crate::usage_label::cache_usage_label;

/// One request of one API key against this answer: the end of its row, and the client's answer.
async fn answered(reply: Reply) -> (ActivityInfo, RawResponse) {
    let upstream = FakeUpstream::start(move |_| reply.clone()).await;
    let pool = pool(json!([api_key("a", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let response = proxy.ask("claude-x").await;
    (ended(&activity, 1).await, response)
}

// js: activity-cache-usage.test.js:55
// js: activity-cache-usage.test.js:63
// js: activity-cache-usage.test.js:73
#[tokio::test(flavor = "local")]
async fn the_row_ends_with_the_usage_of_the_answer() {
    let usage = json!({"input_tokens": 7, "cache_read_input_tokens": 3000, "cache_creation_input_tokens": 0, "output_tokens": 2});
    let whole = Reply::json(200, &json!({"type": "message", "id": "msg_1", "usage": usage}));
    let start = json!({"input_tokens": 1000, "cache_read_input_tokens": 180_000, "cache_creation_input_tokens": 3000});
    let stream = Reply::sse()
        .event(&json!({"type": "message_start", "message": {"id": "msg_2", "usage": start}}))
        .event(&json!({"type": "message_delta", "usage": {"output_tokens": 5}}))
        .event(&json!({"type": "message_stop"}))
        .end();
    let missing = Reply::json(404, &json!({"type": "error", "error": {"type": "not_found_error"}}));
    for (reply, label) in [(whole, "cache r3k w0 in7"), (stream, "cache r180k w3k in1k"), (missing, "")] {
        let (end, _) = answered(reply).await;
        assert_eq!(cache_usage_label(end.cache_usage.as_ref().unwrap_or(&Value::Null)), label);
    }
}

// js: activity-error-type.test.js:69
// js: activity-error-type.test.js:83
// js: activity-error-type.test.js:90
// js: activity-error-type.test.js:100
// js: activity-error-type.test.js:106
// js: activity-error-type.test.js:113
#[tokio::test(flavor = "local")]
async fn the_row_names_the_type_of_an_error_and_nothing_of_its_text() {
    let mut unknown_thread = error("not_found_error", "No thread state");
    unknown_thread["error"]["details"] = json!({"error_code": "thread_not_found"});
    let utf8 = &[("content-type", "application/json; charset=utf-8")];
    let json_text = crate::js::stringify;
    let long = json!({"error": {"type": "not_found_error"}, "pad": "x".repeat(70 * 1024)});
    let secret = "messages.0: MY-PRIVATE-DIARY-ENTRY";
    let not_found = json!({"error": {"type": "not_found_error"}});
    for (reply, status, expected) in [
        (Reply::full(404, utf8, json_text(&unknown_thread)), 404, Some("thread_not_found")),
        (Reply::json(400, &error("invalid_request_error", secret)), 400, Some("invalid_request_error")),
        (
            Reply::json_with(429, &[("x-should-retry", "false")], &error("rate_limit_error", "m")),
            429,
            Some("rate_limit_error"),
        ),
        (Reply::json(529, &error("overloaded_error", "m")), 529, Some("overloaded_error")),
        (Reply::full(502, &[("content-type", "text/html")], "<html>Bad Gateway</html>"), 502, None),
        (Reply::full(404, &[("content-type", "application/json")], ""), 404, None),
        (Reply::full(404, &[("content-type", "text/plain")], json_text(&not_found)), 404, None),
        // A success is never labelled, and a long error is not read.
        (
            Reply::json(200, &merged(not_found.clone(), json!({"type": "message", "usage": {"input_tokens": 1}}))),
            200,
            None,
        ),
        (Reply::json(404, &long), 404, None),
    ] {
        let (end, response) = answered(reply).await;
        assert_eq!((end.status, end.error_type.as_deref()), (Some(status), expected));
        assert_eq!(response.status, status);
        assert!(!format!("{end:?}").contains("MY-PRIVATE-DIARY-ENTRY"));
        if expected == Some("thread_not_found") {
            assert_eq!(response.text(), json_text(&unknown_thread), "the client gets the same bytes");
        }
        if response.body.len() > 70_000 {
            assert_eq!(response.text(), json_text(&long));
        }
    }
}

// ── The books of an account with a credit ────────────────────

fn credited() -> Rc<AccountManager> {
    let start = iso_string(now_ms() - 240.0 * HOUR)[..10].to_string();
    pool(json!([api_key("credit-key", json!({"credit": {"amount": 200, "cycleStart": start}}))]))
}

/// 10 cents.
fn whole_reply() -> Reply {
    Reply::json(
        200,
        &json!({"type": "message", "id": "msg_1", "model": "claude-opus-5-5", "content": [], "usage": {
            "input_tokens": 1000, "output_tokens": 2000, "cache_read_input_tokens": 100_000,
            "cache_creation_input_tokens": 6000,
            "cache_creation": {"ephemeral_5m_input_tokens": 4000, "ephemeral_1h_input_tokens": 2000}}}),
    )
}

/// 7.6 cents.
fn streamed_reply() -> Reply {
    Reply::sse()
        .event(&json!({"type": "message_start", "message": {"id": "msg_2", "usage": {
            "input_tokens": 500, "output_tokens": 1, "cache_read_input_tokens": 200_000,
            "cache_creation_input_tokens": 10_000,
            "cache_creation": {"ephemeral_5m_input_tokens": 10_000, "ephemeral_1h_input_tokens": 0}}}}))
        .event(&json!({"type": "message_delta", "usage": {"output_tokens": 3000}}))
        .event(&json!({"type": "message_stop"}))
        .end()
}

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const UNKNOWN: &str = "claude-nonexistent-9";

/// Requests for these models, `claude-sonnet-5-5` as a stream.
async fn serve(pool: &Rc<AccountManager>, models: &[&str]) {
    let upstream =
        FakeUpstream::start(|req| if req.json()["model"] == SONNET { streamed_reply() } else { whole_reply() }).await;
    let proxy = Proxy::start(pool, &upstream.url(), json!({"proxy": {}})).await;
    let activity = proxy.activity();
    for (n, model) in models.iter().enumerate() {
        assert_eq!(proxy.ask(model).await.status, 200);
        ended(&activity, n + 1).await;
    }
}

fn spent(pool: &AccountManager) -> f64 {
    account(pool, 0).borrow().credit_state["local"]["spentMinor"].as_f64().unwrap()
}

fn credit(pool: &AccountManager) -> Value {
    pool.credit_status(&account(pool, 0), now_ms()).unwrap()
}

// js: api-credit-local.test.js:160
// js: api-credit-local.test.js:180
#[tokio::test(flavor = "local")]
async fn replies_are_priced_into_the_local_estimate() {
    let pool = credited();
    serve(&pool, &[OPUS]).await;
    assert!((spent(&pool) - 10.0).abs() < 1e-9, "{}", spent(&pool));
    serve(&pool, &[SONNET]).await;
    assert!((spent(&pool) - 17.6).abs() < 1e-9, "{}", spent(&pool));
    let status = credit(&pool);
    for (field, expected) in [
        ("source", json!("local")),
        ("estimate", json!(true)),
        ("upperBound", json!(true)),
        ("incomplete", Value::Null),
        ("error", Value::Null),
    ] {
        assert_eq!(status[field], expected, "{field}");
    }
    let number = |field: &str| status[field].as_f64().unwrap();
    assert_eq!((number("replies"), number("spentMinor"), number("remainingMinor")), (2.0, 18.0, 19_982.0));
    for field in ["asOf", "trackedSince", "lastReplyAt"] {
        assert!(crate::js::truthy(&status[field]), "{field}");
    }

    let pool = credited();
    serve(&pool, &[OPUS, UNKNOWN, UNKNOWN]).await;
    let status = credit(&pool);
    assert_eq!((status["replies"].as_f64(), status["spentMinor"].as_f64()), (Some(3.0), Some(10.0)));
    let incomplete =
        json!({"replies": 2, "models": [{"model": UNKNOWN, "replies": 2, "reason": "no price for this model"}]});
    assert!(crate::js::value::deep_equal(&status["incomplete"], &incomplete), "{status}");
}

// js: api-credit-local.test.js:190
#[tokio::test(flavor = "local")]
async fn the_estimate_survives_a_restart() {
    let pool = credited();
    serve(&pool, &[OPUS, SONNET, UNKNOWN]).await;
    let before = credit(&pool);
    let saved = crate::js::parse(&crate::js::stringify(&pool.export_quota_state())).unwrap();
    let restarted = credited();
    assert_eq!(credit(&restarted)["spentMinor"].as_f64(), Some(0.0));
    restarted.restore_quota_state(&saved);
    let after = credit(&restarted);
    assert!((spent(&restarted) - 17.6).abs() < 1e-9);
    for field in [
        "spentMinor",
        "remainingMinor",
        "replies",
        "trackedSince",
        "lastReplyAt",
        "cycleStart",
        "cycleEnd",
        "incomplete",
    ] {
        assert!(crate::js::value::deep_equal(&after[field], &before[field]), "{field}: {after} {before}");
    }
    serve(&restarted, &[OPUS]).await;
    assert!((spent(&restarted) - 27.6).abs() < 1e-9);
}

// js: api-credit-local.test.js:223
#[tokio::test(flavor = "local")]
async fn without_a_credit_nothing_is_booked_and_nothing_shown() {
    let pool = pool(json!([api_key("plain", json!({}))]));
    serve(&pool, &[OPUS]).await;
    assert!(!crate::js::truthy(&account(&pool, 0).borrow().credit_state["local"]));
    assert_eq!(pool.credit_status(&account(&pool, 0), now_ms()), None);
    assert_eq!(pool.get_status(false)["accounts"][0].get("credit"), None);
    assert_eq!(pool.get_quota_summary()["accounts"][0].get("credit"), None);
}

// ── Whose usage it is ────────────────────────────────────────

const READ: f64 = 377_127.0;

fn claude_usage() -> Value {
    json!({"input_tokens": 2, "cache_read_input_tokens": READ, "cache_creation_input_tokens": 1092, "output_tokens": 714})
}

fn reply(streams: bool, gate: Option<&Gate>) -> Reply {
    let usage = claude_usage();
    if !streams {
        let body = json!({"type": "message", "content": [], "usage": usage});
        return gate.map_or_else(|| Reply::json(200, &body), |gate| late(gate, &body));
    }
    let start = merged(usage, json!({"output_tokens": 1}));
    let begun = Reply::sse().event(&json!({"type": "message_start", "message": {"usage": start}}));
    let held = if let Some(gate) = gate { begun.wait(gate) } else { begun };
    held.event(&json!({"type": "message_delta", "usage": {"output_tokens": 714}})).end()
}

fn turn(model: &str, streams: bool) -> Value {
    json!({"model": model, "stream": streams, "messages": []})
}

// js: usage-attribution.test.js:95
// js: usage-attribution.test.js:110
// js: usage-attribution.test.js:199
#[tokio::test(flavor = "local")]
async fn usage_goes_to_the_session_that_asked_and_the_week_of_its_model() {
    for streams in [false, true] {
        let upstream = FakeUpstream::start(move |_| reply(streams, None)).await;
        let pool = pool(json!([api_key("a", json!({}))]));
        let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
        let activity = proxy.activity();
        proxy.turn("sess-1", &turn("claude-opus-5", streams)).await;
        proxy.turn("sess-f", &turn("claude-fable-5", streams)).await;
        ended(&activity, 2).await;
        let tracker = pool.session_tracker.borrow();
        let t = &tracker.sessions["sess-1"].tokens["unified7d"];
        assert_eq!((t.cache_read, t.cache_creation, t.input, t.output), (READ, 1092.0, 2.0, 714.0));
        assert_eq!((t.context, t.reports), (READ + 1094.0, 1.0));
        let fable = &tracker.sessions["sess-f"].tokens;
        assert_eq!((fable.len(), fable["unified7dFable"].cache_read), (1, READ));
        assert!(!tracker.sessions.contains_key("sess-never-seen"));
        let account = account(&pool, 0);
        assert_eq!(account.borrow().usage.by_bucket["unified7dFable"].cache_read_tokens, READ);
        assert_eq!(account.borrow().usage.total_cache_read_tokens, 2.0 * READ);
    }
}

// js: usage-attribution.test.js:140
#[tokio::test(flavor = "local")]
async fn a_report_is_charged_to_the_account_that_served_and_not_to_the_current_one() {
    for streams in [false, true] {
        let release = Gate::new();
        let (gate, refused) = (release.clone(), Cell::new(false));
        let upstream = FakeUpstream::start(move |req| {
            if req.header("x-claude-code-session-id") == Some("sess-held") {
                return reply(streams, Some(&gate));
            }
            if refused.replace(true) {
                return reply(false, None);
            }
            Reply::json_with(
                429,
                &[("retry-after", "1"), ("anthropic-ratelimit-unified-7d-status", "rejected")],
                &json!({}),
            )
        })
        .await;
        let pool = pool(json!([api_key("a", json!({})), api_key("b", json!({}))]));
        let proxy = Proxy::start(&pool, &upstream.url(), json!({"proxy": {}})).await;
        let activity = proxy.activity();
        let held = turn("claude-opus-5", streams);
        let second = async {
            upstream.received(1).await;
            let served = pool.current_index.get();
            assert_eq!(proxy.turn("sess-free", &turn("claude-opus-5", false)).await.status, 200);
            assert_ne!(pool.current_index.get(), served, "the pool moved on");
            release.open();
        };
        let (first, ()) = tokio::join!(proxy.turn("sess-held", &held), second);
        assert_eq!(first.status, 200);
        ended(&activity, 2).await;
        for account in pool.list() {
            let a = account.borrow();
            assert_eq!((a.usage.total_output_tokens, a.usage.total_cache_read_tokens), (714.0, READ), "{}", a.name);
        }
    }
}

// ── The Responses API ────────────────────────────────────────

const SID: &str = "sess-responses";
const FRESH: f64 = 54_904.0 - 46_592.0;
const CACHED: f64 = 46_592.0;

fn wire() -> Value {
    json!({"input_tokens": 54_904, "input_tokens_details": {"cached_tokens": 46_592}, "output_tokens": 132,
        "output_tokens_details": {"reasoning_tokens": 18}, "total_tokens": 55_036})
}

fn created() -> Value {
    json!({"type": "response.created", "response": {"id": "resp_1", "object": "response", "status": "in_progress", "usage": null}})
}

fn delta() -> Value {
    json!({"type": "response.output_text.delta", "delta": "hi"})
}

fn completed() -> Value {
    json!({"type": "response.completed", "response": {"id": "resp_1", "object": "response", "status": "completed", "usage": wire()}})
}

fn streaming(events: &[Value]) -> Reply {
    events.iter().fold(Reply::sse(), |reply, event| reply.event(event)).end()
}

fn whole(usage: Value) -> Value {
    json!({"id": "resp_1", "object": "response", "status": "completed", "output": [], "usage": usage})
}

/// `(input, output, cache read, cache creation)` of the account, and `(context, reports)` of the session.
type Turn = ((f64, f64, f64, f64), Option<(f64, f64)>);

async fn codex_turn(reply: Reply, streams: bool) -> (Turn, RawResponse) {
    let upstream = FakeUpstream::start(move |_| reply.clone()).await;
    let codex = json!({"provider": "codex", "accountId": "acct-one", "upstream": upstream.url()});
    let pool = pool(json!([oauth("codex:one", codex)]));
    let proxy = Proxy::start(&pool, "", json!({"proxy": {}})).await;
    let activity = proxy.activity();
    let body = json!({"model": "gpt-5.6-sol", "input": [], "stream": streams});
    let response = proxy.post("/backend-api/codex/responses", &[("session-id", SID)], &body).await;
    ended(&activity, 1).await;
    let usage = account(&pool, 0).borrow().usage.clone();
    let tracker = pool.session_tracker.borrow();
    let session = tracker.sessions[SID].tokens.get("unified7d").map(|t| (t.context, t.reports));
    let totals = (
        usage.total_input_tokens,
        usage.total_output_tokens,
        usage.total_cache_read_tokens,
        usage.total_cache_creation_tokens,
    );
    ((totals, session), response)
}

const BOOKED: Turn = ((FRESH, 132.0, CACHED, 0.0), Some((54_904.0, 1.0)));
const NOTHING: Turn = ((0.0, 0.0, 0.0, 0.0), None);

// js: responses-usage.test.js:214
// js: responses-usage.test.js:223
// js: responses-usage.test.js:238
// js: responses-usage.test.js:249
// js: responses-usage.test.js:261
#[tokio::test(flavor = "local")]
async fn a_streamed_codex_turn_is_booked_once_at_its_end() {
    let junk = Reply::sse()
        .chunk(": keep-alive\n\n")
        .chunk("data: {\"type\":\"response.completed\",\"response\":{\"usage\":\n\n")
        .chunk("data: not json at all\n\n")
        .chunk(format!("data: {}\n\n", crate::js::stringify(&completed())))
        .end();
    for (reply, expected) in [
        (streaming(&[created(), delta(), delta(), completed()]), BOOKED),
        (streaming(&[created(), delta(), delta()]), NOTHING),
        (streaming(&[created(), delta(), completed(), completed()]), BOOKED),
        (junk, BOOKED),
    ] {
        assert_eq!(codex_turn(reply, true).await.0, expected);
    }
}

// js: responses-usage.test.js:280
// js: responses-usage.test.js:314
// js: responses-usage.test.js:324
// js: responses-usage.test.js:343
#[tokio::test(flavor = "local")]
async fn a_codex_answer_without_a_content_type_is_what_was_asked_for() {
    let events = [created(), delta(), completed()];
    let untyped = events
        .iter()
        .fold(Reply::chunked(200, &[("cache-control", "no-cache")]), |reply, event| reply.event(event))
        .end();
    let (turn, response) = codex_turn(untyped, true).await;
    assert_eq!(turn, BOOKED);
    assert_eq!(response.header("content-type").as_deref(), Some("text/event-stream"));
    assert!(response.text().contains("response.completed"));

    let text = crate::js::stringify(&whole(wire()));
    let (turn, response) = codex_turn(Reply::full(200, &[], text), false).await;
    assert_eq!((turn, response.header("content-type")), (BOOKED, None));
    assert_eq!(codex_turn(Reply::json(200, &whole(wire())), false).await.0, BOOKED);
    // Figures that make no sense book nothing, rather than what Anthropic's would mean.
    let nonsense = whole(json!({"input_tokens": -5, "output_tokens": -1}));
    assert_eq!(codex_turn(Reply::json(200, &nonsense), false).await.0, NOTHING);
}

// js: responses-usage.test.js:361
#[tokio::test(flavor = "local")]
async fn an_anthropic_answer_is_booked_as_it_states_it() {
    let upstream = FakeUpstream::start(|_| reply(false, None)).await;
    let pool = pool(json!([oauth("claude-1", json!({"upstream": upstream.url()}))]));
    let proxy = Proxy::start(&pool, "", json!({"proxy": {}})).await;
    proxy.turn(SID, &turn("claude-opus-4-5", false)).await;
    let usage = account(&pool, 0).borrow().usage.clone();
    assert_eq!((usage.total_input_tokens, usage.total_output_tokens), (2.0, 714.0));
    assert_eq!((usage.total_cache_read_tokens, usage.total_cache_creation_tokens), (READ, 1092.0));
}

// ── The history ──────────────────────────────────────────────

/// `[input, cache read, cache write, output]` as the history takes them; `None` when nothing was told.
async fn row_of(body: Option<&Value>, events: &[Value]) -> Option<[f64; 4]> {
    let row = std::cell::RefCell::new(None);
    let on_totals = |usage: &Value| {
        let mut booked = Booked::default();
        booked.book(usage);
        row.replace(Some([booked.input, booked.cache_read, booked.cache_write, booked.output]));
    };
    booked_of(body, events, Some(&on_totals)).await;
    row.take()
}

/// What the account is booked with, `[input, output]`, when an answer of one of the two kinds has gone by.
async fn booked_of(body: Option<&Value>, events: &[Value], on_totals: Option<&dyn Fn(&Value)>) -> [f64; 2] {
    let pool = pool(json!([api_key("a", json!({}))]));
    let account = account(&pool, 0);
    let sink = UsageSink {
        manager: &pool,
        account: &account,
        pin_key: None,
        model: None,
        on_usage: None,
        on_message: None,
        on_totals,
    };
    if let Some(body) = body {
        extract_usage_from_body(crate::js::stringify(body).as_bytes(), sink);
    } else {
        let text: String = events.iter().map(|e| format!("event: x\ndata: {}\n\n", crate::js::stringify(e))).collect();
        let (res, mut client) = Response::detached();
        let relay = stream_response(ByteStream::from_chunks([text.clone()]), &res, None, Some(sink));
        let (relayed, read) = tokio::join!(relay, client.body());
        assert_eq!((relayed.unwrap(), read.unwrap()), (None, text.into()));
    }
    account.with(|a| [a.usage.total_input_tokens, a.usage.total_output_tokens])
}

// js: usage-wiring.test.js:36
// js: usage-wiring.test.js:83
#[tokio::test(flavor = "local")]
async fn the_account_is_booked_when_no_history_listens() {
    let body = json!({"usage": {"input_tokens": 1, "output_tokens": 1}});
    assert_eq!(booked_of(Some(&body), &[], None).await, [1.0, 1.0]);
    let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}});
    assert_eq!(booked_of(None, &[start], None).await, [1.0, 0.0]);
}

// js: usage-wiring.test.js:18
// js: usage-wiring.test.js:30
// js: usage-wiring.test.js:66
// js: usage-wiring.test.js:76
#[tokio::test(flavor = "local")]
async fn the_history_takes_what_was_booked() {
    let usage =
        json!({"input_tokens": 3, "output_tokens": 5, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 1});
    let body = json!({"model": "claude-haiku-4-5", "usage": usage});
    assert_eq!(row_of(Some(&body), &[]).await, Some([3.0, 2.0, 1.0, 5.0]));
    assert_eq!(row_of(Some(&json!({"model": "m"})), &[]).await, None);
    let start = json!({"input_tokens": 7, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 50});
    let events = [
        json!({"type": "message_start", "message": {"usage": start}}),
        json!({"type": "message_delta", "usage": {"output_tokens": 11}}),
    ];
    assert_eq!(row_of(None, &events).await, Some([7.0, 900.0, 50.0, 11.0]));
    assert_eq!(row_of(None, &[json!({"type": "ping"})]).await, None);
}

fn history(sessions: bool) -> Rc<Store> {
    open_usage_store(StoreOptions { path: ":memory:".into(), sessions, ..StoreOptions::default() })
}

type HistoryRow = (String, String, i64, i64, Option<String>, Option<String>);

/// `(caller, account, status, tokens, session, request id)` of every row.
fn rows(store: &Store) -> Vec<HistoryRow> {
    let sql = "SELECT dc.label, da.label, u.status, u.tokens, u.session_id, u.request_id FROM usage u
        JOIN dim dc ON dc.id = u.caller_id AND dc.kind = 'caller' JOIN dim da ON da.id = u.account_id AND da.kind = 'account'";
    store
        .with_db(|db| {
            let mut statement = db.prepare(sql).unwrap();
            let read = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?));
            Ok(statement.query_map([], read).unwrap().map(Result::unwrap).collect())
        })
        .unwrap()
}

// js: usage-server.test.js:33
#[tokio::test(flavor = "local")]
async fn a_refusal_of_an_empty_pool_is_one_row_without_tokens() {
    let store = history(false);
    let shared = store.clone();
    let proxy = Proxy::with(&pool(json!([])), "https://api.anthropic.com", json!({}), |c| c.usage_store = shared).await;
    let activity = proxy.activity();
    assert_eq!(proxy.ask("x").await.status, 429);
    ended(&activity, 1).await;
    assert_eq!(rows(&store), [("(local)".into(), "(unknown)".into(), 429, 0, None, None)]);
}

// js: usage-server.test.js:59
#[tokio::test(flavor = "local")]
async fn a_stream_that_dies_after_its_200_is_a_502_of_its_account() {
    let started = json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}});
    let upstream = FakeUpstream::start(move |_| Reply::sse().event(&started).close()).await;
    let store = history(false);
    let shared = store.clone();
    let pool = pool(json!([api_key("a", json!({}))]));
    let proxy = Proxy::with(&pool, &upstream.url(), json!({"proxy": {}}), |c| c.usage_store = shared).await;
    let activity = proxy.activity();
    let response = proxy.post("/v1/messages", &[], &json!({"model": "x", "stream": true, "messages": []})).await;
    assert_eq!((response.status, response.complete), (200, false));
    ended(&activity, 1).await;
    assert_eq!(rows(&store), [("(open)".into(), "a".into(), 502, 10, None, None)]);
}

// js: usage-sessions.test.js:229
// js: usage-sessions.test.js:233
#[tokio::test(flavor = "local")]
async fn the_ids_of_a_request_are_kept_only_when_asked_for() {
    let (session, request) = ("3f6b2a4e-1c9d-4e8a-9b7f-0a1b2c3d4e5f", "req_011CAbcDefGhiJklMnoPqr");
    for sessions in [true, false] {
        let upstream = FakeUpstream::start(move |_| {
            let usage = json!({"input_tokens": 10, "output_tokens": 5});
            Reply::json_with(200, &[("request-id", request)], &json!({"type": "message", "usage": usage}))
        })
        .await;
        let store = history(sessions);
        let shared = store.clone();
        let pool = pool(json!([api_key("a", json!({}))]));
        let proxy = Proxy::with(&pool, &upstream.url(), json!({"proxy": {}}), |c| c.usage_store = shared).await;
        let activity = proxy.activity();
        assert_eq!(proxy.turn(session, &json!({"model": "x", "messages": []})).await.status, 200);
        ended(&activity, 1).await;
        let id = |id: &str| sessions.then(|| id.to_string());
        assert_eq!(rows(&store), [("(open)".into(), "a".into(), 200, 15, id(session), id(request))]);
    }
}
