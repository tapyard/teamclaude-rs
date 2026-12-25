use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::task::{Context, Poll};

use serde_json::json;

use super::*;
use crate::env;
use crate::server::errors::{Held, hold_body_within, resolve_buffered_response_limit};
use crate::server::forward::tests::kit::{Error as AnyError, account, api_key, oauth, pool};
use crate::transport::ByteSource;

// js: upstream-timeout.test.js:117
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_watchdog_ends_a_stream_that_goes_silent() {
    let (tx, mut stream) = ByteStream::channel();
    tx.send(Ok(Bytes::from_static(b"event: ping\n\n"))).unwrap();
    assert_eq!(read_with_idle_timeout(&mut stream, 200.0).await.unwrap().unwrap(), "event: ping\n\n");
    let err = read_with_idle_timeout(&mut stream, 200.0).await.unwrap().unwrap_err();
    assert!(err.is(BODY_TIMEOUT) && err.message.contains("idle for 200ms"), "{err:?}");
}

// js: upstream-timeout.test.js:148
#[tokio::test(flavor = "local", start_paused = true)]
async fn the_watchdog_leaves_a_slow_stream_alone() {
    let (tx, mut stream) = ByteStream::channel();
    clock::set_timeout(100.0, move || tx.send(Ok(Bytes::from_static(b"event: ok\n\n"))).unwrap());
    assert_eq!(read_with_idle_timeout(&mut stream, 500.0).await.unwrap().unwrap(), "event: ok\n\n");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_client_that_leaves_ends_the_relay_at_once() {
    let (tx, stream) = ByteStream::channel();
    let (res, mut client) = Response::detached();
    client.disconnect();
    let started = tokio::time::Instant::now();
    stream_response(stream, &res, None, None).await.unwrap();
    assert_eq!(started.elapsed().as_millis(), 0);
    assert!(tx.is_closed(), "the upstream's body was dropped");
}

/// Bodies that count how often they are asked, and note when they are dropped.
struct Counted {
    chunk: Bytes,
    left: usize,
    then: Vec<Bytes>,
    pulls: Rc<Cell<usize>>,
    dropped: Rc<Cell<bool>>,
}

impl ByteSource for Counted {
    fn poll_next(&mut self, _cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        self.pulls.set(self.pulls.get() + 1);
        if self.left > 0 {
            self.left -= 1;
            return Poll::Ready(Some(Ok(self.chunk.clone())));
        }
        Poll::Ready((!self.then.is_empty()).then(|| Ok(self.then.remove(0))))
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.dropped.set(true);
    }
}

type Watch = (Rc<Cell<usize>>, Rc<Cell<bool>>);

/// `n` times `chunk`, then these.
fn counted(chunk: impl Into<Bytes>, n: usize, then: &[&str]) -> (ByteStream, Watch) {
    let (pulls, dropped) = Watch::default();
    let then = then.iter().map(|s| Bytes::copy_from_slice(s.as_bytes())).collect();
    let source = Counted { chunk: chunk.into(), left: n, then, pulls: pulls.clone(), dropped: dropped.clone() };
    (ByteStream::new(source), (pulls, dropped))
}

fn body(parts: &'static [&'static str]) -> ByteStream {
    ByteStream::from_chunks(parts.iter().map(|p| Bytes::from_static(p.as_bytes())))
}

fn failing(first: &'static str, message: &str) -> ByteStream {
    let (tx, stream) = ByteStream::channel();
    tx.send(Ok(Bytes::from_static(first.as_bytes()))).unwrap();
    tx.send(Err(AnyError::new(message))).unwrap();
    stream
}

// ── Lines ────────────────────────────────────────────────────

fn scanning(scanner: &mut SseLineScanner, text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    scanner.push(text.as_bytes(), |line| lines.push(String::from_utf8(line.to_vec()).unwrap()));
    lines
}

// js: sse-parse-bounds.test.js:21
#[test]
fn lines_are_handed_out_as_they_are_complete() {
    let mut scanner = SseLineScanner::default();
    assert_eq!(scanning(&mut scanner, "event: ping\ndata: {}\n\nda"), ["event: ping", "data: {}", ""]);
    assert_eq!(scanning(&mut scanner, "ta: {\"a\":1}\n"), ["data: {\"a\":1}"]);
    assert_eq!(scanning(&mut scanner, "\nevent: x\ndata: {\"b\":2}"), ["", "event: x"]);
    let mut last = Vec::new();
    scanner.flush(|line| last = line.to_vec());
    assert_eq!((last.as_slice(), scanner.pending()), (&b"data: {\"b\":2}"[..], 0));
}

// js: sse-parse-bounds.test.js:33
// js: sse-parse-bounds.test.js:51
// js: sse-parse-bounds.test.js:58
#[test]
fn a_line_past_the_bound_is_dropped_and_the_next_is_read() {
    let mut scanner = SseLineScanner::new(1024);
    for _ in 0..100 {
        assert!(scanning(&mut scanner, &"a".repeat(300)).is_empty());
        assert!(scanner.pending() <= 1024);
    }
    assert_eq!(scanner.pending(), 0, "dropped, not kept");
    assert_eq!(scanning(&mut scanner, "tail-of-the-long-line\ndata: {\"after\":true}\n"), ["data: {\"after\":true}"]);
    scanner.flush(|line| panic!("{line:?}"));

    let mut scanner = SseLineScanner::new(16);
    assert_eq!(scanning(&mut scanner, &format!("{}\nshort\n", "x".repeat(40))), ["short"]);
    // Counted as the sample counts, not in bytes.
    assert_eq!(scanning(&mut scanner, "шестнадцать букв\n"), ["шестнадцать букв"]);
    const { assert!(SSE_MAX_LINE_CHARS >= 1 << 20) };
}

// ── The relay ────────────────────────────────────────────────

/// A sink that writes down what it is told.
#[derive(Default)]
struct Told {
    usage: RefCell<Vec<(f64, f64)>>,
    totals: RefCell<Vec<Value>>,
}

/// Relay to a client that takes everything; the bytes it got.
async fn relayed(stream: ByteStream, told: &Told) -> usize {
    let pool = pool(json!([api_key("a", json!({}))]));
    let (res, mut client) = Response::detached();
    let on_usage = |input: f64, output: f64| told.usage.borrow_mut().push((input, output));
    let on_totals = |usage: &Value| told.totals.borrow_mut().push(usage.clone());
    let sink = UsageSink {
        manager: &pool,
        account: &account(&pool, 0),
        pin_key: None,
        model: None,
        on_usage: Some(&on_usage),
        on_message: None,
        on_totals: Some(&on_totals),
    };
    let reading = async {
        let mut length = 0;
        while let Some(chunk) = client.next().await {
            length += chunk.unwrap().len();
        }
        length
    };
    let (relayed, length) = tokio::join!(stream_response(stream, &res, None, Some(sink)), reading);
    relayed.unwrap();
    assert!(res.writable_ended());
    length
}

// js: sse-parse-bounds.test.js:69
#[tokio::test(flavor = "local")]
async fn a_stream_without_a_line_end_is_relayed_whole_and_not_kept() {
    let tail = "\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\n";
    let (stream, _) = counted(vec![b'a'; 1 << 20], 48, &[tail]);
    let told = Told::default();
    assert_eq!(relayed(stream, &told).await, 48 * (1 << 20) + tail.len());
    assert_eq!(*told.totals.borrow(), [json!({"output_tokens": 7})], "what follows the long line is read");
}

// js: sse-parse-bounds.test.js:102
#[tokio::test(flavor = "local")]
async fn usage_is_read_line_by_line_wherever_the_chunks_break() {
    let text = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\nevent: ping\ndata: {\"type\":\"ping\"}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":500}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let told = Told::default();
    let parts = [&text[..37], &text[37..90], &text[90..]].map(|p| Bytes::copy_from_slice(p.as_bytes()));
    relayed(ByteStream::from_chunks(parts), &told).await;
    assert_eq!(*told.usage.borrow(), [(12.0, 0.0), (0.0, 500.0)]);
    assert_eq!(*told.totals.borrow(), [json!({"input_tokens": 12, "output_tokens": 500})]);
}

// js: sse-parse-bounds.test.js:398
#[tokio::test(flavor = "local")]
async fn a_relay_reads_no_further_than_its_client_takes_and_drops_the_rest_with_it() {
    // Chunks above the high-water mark of the connection, so that the first one has to be waited for.
    let (stream, (pulls, dropped)) = counted(vec![b'x'; 32 * 1024], 1000, &[]);
    let held = hold_body_within(stream, 3.0 * 32.0 * 1024.0, 1000.0).await.unwrap();
    let Held::Larger(rest) = held else { panic!("it is past the limit") };
    let held_pulls = pulls.get();
    let (res, mut client) = Response::detached();
    let relay = tokio::task::spawn_local({
        let res = res.clone();
        async move { stream_response(rest, &res, None, None).await }
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(pulls.get() <= held_pulls + 1, "{} reads for a client that takes nothing", pulls.get());
    assert!(!dropped.get());
    client.disconnect();
    relay.await.unwrap().unwrap();
    assert!(dropped.get());
}

// js: upstream-timeout.test.js:17
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_client_that_leaves_ends_a_silent_upstream_at_once() {
    let (tx, stream) = ByteStream::channel();
    let (res, mut client) = Response::detached();
    let relay = stream_response(stream, &res, None, None);
    let leaving = async {
        tokio::task::yield_now().await;
        client.disconnect();
    };
    let started = tokio::time::Instant::now();
    let (relayed, ()) = tokio::join!(relay, leaving);
    relayed.unwrap();
    assert_eq!(started.elapsed().as_millis(), 0);
    assert!(tx.is_closed());
}

// js: mitm-integration.test.js:835
#[tokio::test(flavor = "local")]
async fn a_chunk_that_comes_in_the_turn_the_client_cancels_is_neither_sent_nor_read() {
    let pool = pool(json!([api_key("a", json!({}))]));
    let messages = RefCell::new(Vec::new());
    let on_message = |id: &str| messages.borrow_mut().push(id.to_string());
    let sink = UsageSink {
        manager: &pool,
        account: &account(&pool, 0),
        pin_key: None,
        model: None,
        on_usage: None,
        on_message: Some(&on_message),
        on_totals: None,
    };
    let chunk =
        |n: u32| Bytes::from(format!("data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"{n}\"}}}}\n\n"));
    let (tx, stream) = ByteStream::channel();
    let (res, mut client) = Response::detached();
    let relay = stream_response(stream, &res, None, Some(sink));
    tokio::pin!(relay);
    let mut turn = async || std::future::poll_fn(|cx| Poll::Ready(relay.as_mut().poll(cx))).await;
    assert!(turn().await.is_pending(), "it waits on the upstream");
    tx.send(Ok(chunk(0))).unwrap();
    assert!(turn().await.is_pending());
    assert_eq!(client.next().await.unwrap().unwrap(), chunk(0));
    assert!(turn().await.is_pending());
    // The read is answered, and the client leaves before the relay runs again.
    tx.send(Ok(chunk(1))).unwrap();
    client.disconnect();
    let Poll::Ready(relayed) = turn().await else { panic!("the relay waits on a client that left") };
    relayed.unwrap();
    assert_eq!(*messages.borrow(), ["0"]);
    assert!(tx.is_closed(), "the upstream read was let go");
}

// js: upstream-timeout.test.js:454
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_idle_deadline_past_the_timers_range_is_the_longest_one() {
    let _env = env::scoped(&[("TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS", Some("99999999999"))]);
    assert_eq!(resolve_body_idle_timeout(), 2_147_483_647.0);
    let (tx, stream) = ByteStream::channel();
    let (res, mut client) = Response::detached();
    let feeding = async {
        for n in 0..3 {
            clock::sleep(20.0).await;
            tx.send(Ok(format!("event: ping\ndata: {{\"n\":{n}}}\n\n").into())).unwrap();
        }
        drop(tx);
    };
    let (relayed, (), got) = tokio::join!(stream_response(stream, &res, None, None), feeding, client.body());
    relayed.unwrap();
    assert_eq!(got.unwrap().len(), 3 * "event: ping\ndata: {\"n\":0}\n\n".len());
}

// ── Holding a body ───────────────────────────────────────────

// js: sse-parse-bounds.test.js:151
// js: sse-parse-bounds.test.js:188
#[tokio::test(flavor = "local")]
async fn a_body_within_the_limit_is_held_whole_and_a_longer_one_is_replayed() {
    let whole = async |stream, limit| match hold_body_within(stream, limit, 1000.0).await.unwrap() {
        Held::Whole(bytes) => Ok(bytes),
        Held::Larger(rest) => Err(rest),
    };
    assert_eq!(whole(body(&["ab", "cd"]), 4.0).await.unwrap(), "abcd", "exactly the limit is within it");
    assert_eq!(whole(ByteStream::empty(), 4.0).await.unwrap(), "");
    let rest = whole(body(&["ab", "cd", "ef", "gh"]), 3.0).await.unwrap_err();
    assert_eq!(rest.text().await.unwrap(), "abcdefgh");
}

// js: sse-parse-bounds.test.js:167
#[tokio::test(flavor = "local")]
async fn holding_stops_at_the_limit_and_dropping_the_replay_ends_the_upstream() {
    let (stream, (pulls, dropped)) = counted("0", 1000, &[]);
    let Held::Larger(mut rest) = hold_body_within(stream, 5.0, 1000.0).await.unwrap() else { panic!("held") };
    assert_eq!(pulls.get(), 6);
    for _ in 0..12 {
        assert_eq!(rest.next().await.unwrap().unwrap(), "0");
    }
    assert_eq!(pulls.get(), 12, "what was held comes first");
    drop(rest);
    assert!(dropped.get());
}

// js: sse-parse-bounds.test.js:197
// js: upstream-timeout.test.js:257
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_read_that_fails_or_goes_quiet_fails_the_hold() {
    let err = hold_body_within(failing("ab", "socket reset"), 1024.0, 1000.0).await.unwrap_err();
    assert_eq!(err.message, "socket reset");
    let (tx, quiet) = ByteStream::channel();
    tx.send(Ok(Bytes::from_static(b"{\"a\":"))).unwrap();
    let err = hold_body_within(quiet, 1024.0, 100.0).await.unwrap_err();
    assert!(err.is(BODY_TIMEOUT) && err.message.contains("idle for 100ms"), "{err:?}");
    assert!(tx.is_closed(), "the upstream's body was dropped");
}

// js: sse-parse-bounds.test.js:214
#[test]
fn the_hold_limit_is_a_whole_number_of_bytes() {
    let limit = |value: Option<&str>| {
        let _env = env::scoped(&[("TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES", value)]);
        resolve_buffered_response_limit()
    };
    for value in [
        None,
        Some(""),
        Some("0"),
        Some("-1"),
        Some("abc"),
        Some("64MiB"),
        Some("0.5"),
        Some("1.5"),
        Some("4096.7"),
        Some("Infinity"),
        Some("-Infinity"),
        Some("1e400"),
        Some("1e20"),
        Some("9007199254740993"),
    ] {
        assert_eq!(limit(value), 67_108_864.0, "{value:?}");
    }
    for (value, expected) in [
        ("1", 1.0),
        ("4096", 4096.0),
        ("0x1000", 4096.0),
        ("1e3", 1000.0),
        (" 4096 ", 4096.0),
        ("9007199254740991", 9_007_199_254_740_991.0),
    ] {
        assert_eq!(limit(Some(value)), expected, "{value}");
    }
}

// js: upstream-timeout.test.js:279
#[test]
fn an_answer_is_held_for_the_longer_of_the_two_deadlines() {
    let pool = pool(json!([api_key("a", json!({})), oauth("c", json!({"provider": "codex"}))]));
    let wait = |index: i64, body: Option<&str>, head: Option<&str>| {
        let _env = env::scoped(&[
            ("TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS", body),
            ("TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS", head),
        ]);
        account(&pool, index).with(resolve_held_answer_idle_timeout)
    };
    let (claude, codex) = (0, 1);
    assert_eq!(wait(claude, None, None), 120_000.0);
    assert_eq!(wait(codex, None, None), 300_000.0, "its provider's longer deadline");
    assert_eq!(wait(claude, Some("300"), None), 120_000.0);
    assert_eq!(wait(codex, Some("600000"), None), 600_000.0);
    assert_eq!(wait(codex, Some("300"), Some("900000")), 900_000.0, "the operator's replaces the provider's");
    assert_eq!(wait(claude, Some("300"), Some("200")), 300.0);
    assert_eq!(wait(claude, Some("300"), Some("99999999999")), 2_147_483_647.0);
}

#[test]
fn the_peek_bounds_and_the_body_idle_limit_come_from_the_environment() {
    let read = |value: Option<&str>| {
        let _env = crate::env::scoped(&[
            ("TEAMCLAUDE_STREAM_PEEK_BUDGET_BYTES", value),
            ("TEAMCLAUDE_STREAM_PEEK_HOLD_MS", value),
            ("TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS", value),
        ]);
        let bounds = resolve_stream_peek_bounds();
        (bounds.budget_bytes, bounds.hold_ms, resolve_body_idle_timeout())
    };
    let defaults = (DEFAULT_STREAM_PEEK_BUDGET_BYTES, DEFAULT_STREAM_PEEK_HOLD_MS, DEFAULT_BODY_IDLE_TIMEOUT_MS);
    assert_eq!(read(None), defaults);
    assert_eq!(read(Some("4096")), (4096.0, 4096.0, 4096.0));
    for unusable in ["", "0", "-5", "soon"] {
        assert_eq!(read(Some(unusable)), defaults, "{unusable}");
    }
    // A timer holds no more than this.
    assert_eq!(read(Some("1e12")).2, crate::clock::MAX_TIMER_MS);
}
