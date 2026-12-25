//! Relaying a response body (`src/server.js`, 4306–4545 and 6428–6795): `streamResponse`, the SSE usage scanner,
//! the body-idle deadline, the peek for a failure inside a 200 stream.

use bytes::Bytes;
use serde_json::{Map, Value};

use super::request_logs::BodyLog;
use crate::account_manager::{Account, AccountManager, AccountRef};
use crate::brand::env_number;
use crate::clock::{self, MAX_TIMER_MS};
use crate::error::{Error, Result};
use crate::js::{self, truthy};
use crate::model::includes;
use crate::provider::default_headers_timeout_for;
use crate::responses_usage::{is_responses_body, normalize_responses_usage, responses_event_usage};
use crate::transport::{ByteStream, Response};
use crate::upstream_fetch::resolve_headers_timeout;

pub const BODY_TIMEOUT: &str = "TEAMCLAUDE_BODY_TIMEOUT";
const DEFAULT_BODY_IDLE_TIMEOUT_MS: f64 = 120_000.0;

/// How long a body may be silent (`TEAMROUTER_UPSTREAM_BODY_TIMEOUT_MS`). The head's deadline ends with the head;
/// without this one a connection that dies in mid-stream would hang the read for ever.
pub fn resolve_body_idle_timeout() -> f64 {
    let set = env_number("UPSTREAM_BODY_TIMEOUT_MS");
    if set > 0.0 { set.min(MAX_TIMER_MS) } else { DEFAULT_BODY_IDLE_TIMEOUT_MS }
}

/// The next chunk, or a transient `TEAMCLAUDE_BODY_TIMEOUT` when none comes within `ms`.
pub async fn read_with_idle_timeout(body: &mut ByteStream, ms: f64) -> Option<Result<Bytes>> {
    match clock::with_timeout(ms, body.next()).await {
        Some(next) => next,
        None => Some(Err(Error::coded(BODY_TIMEOUT, format!("upstream stream idle for {}ms", js::to_string(ms))))),
    }
}

/// How long the forward path's held answer may be silent: the longer of the body's deadline and the head's. An answer
/// that is not a stream is silent for as long as the model generates, and a backend may spend that time after its head
/// as well as before it.
pub fn resolve_held_answer_idle_timeout(account: &Account) -> f64 {
    let head = resolve_headers_timeout(None, default_headers_timeout_for(account));
    resolve_body_idle_timeout().max(head).min(MAX_TIMER_MS)
}

// ── Lines of an event stream ─────────────────────────────────

/// The longest line the scanner keeps while it waits for the end of it, in UTF-16 units: far above any real event.
pub const SSE_MAX_LINE_CHARS: usize = 1 << 20;

/// Hands out complete lines as they arrive and keeps only the unfinished one, up to a limit: an upstream that never
/// ends a line must not grow the proxy's memory. A line that outgrows it is dropped up to its end, and with it only the
/// figures it may have carried, since the bytes themselves were relayed before.
pub struct SseLineScanner {
    partial: Vec<u8>,
    /// Inside a line already judged too long.
    dropping: bool,
    max_chars: usize,
}

impl Default for SseLineScanner {
    fn default() -> Self {
        Self::new(SSE_MAX_LINE_CHARS)
    }
}

/// The UTF-16 length of UTF-8 bytes.
fn utf16_units(bytes: &[u8]) -> usize {
    bytes.iter().map(|b| usize::from(b & 0xc0 != 0x80) + usize::from(*b >= 0xf0)).sum()
}

impl SseLineScanner {
    pub fn new(max_chars: usize) -> Self {
        Self { partial: Vec::new(), dropping: false, max_chars }
    }

    fn too_long(&self, line: &[u8]) -> bool {
        // As many units as bytes at the most, so the count is needed only near the limit.
        line.len() > self.max_chars && utf16_units(line) > self.max_chars
    }

    pub fn push(&mut self, bytes: &[u8], mut on_line: impl FnMut(&[u8])) {
        let mut rest = bytes;
        while let Some(end) = rest.iter().position(|b| *b == b'\n') {
            let (line, after) = (&rest[..end], &rest[end + 1..]);
            if !self.dropping {
                if self.partial.is_empty() {
                    if !self.too_long(line) {
                        on_line(line);
                    }
                } else {
                    self.partial.extend_from_slice(line);
                    if !self.too_long(&self.partial) {
                        on_line(&self.partial);
                    }
                }
            }
            self.partial.clear();
            self.dropping = false;
            rest = after;
        }
        if self.dropping {
            return;
        }
        self.partial.extend_from_slice(rest);
        if self.too_long(&self.partial) {
            self.partial = Vec::new();
            self.dropping = true;
        }
    }

    /// The last line, when the stream ended without a line end.
    pub fn flush(&mut self, on_line: impl FnOnce(&[u8])) {
        let partial = std::mem::take(&mut self.partial);
        if !self.dropping && !js::trim(&String::from_utf8_lossy(&partial)).is_empty() {
            on_line(&partial);
        }
        self.dropping = false;
    }

    /// Bytes kept now.
    #[cfg(test)]
    fn pending(&self) -> usize {
        self.partial.len()
    }
}

/// The JSON of a `data:` line.
fn event_data(line: &[u8]) -> Option<Result<Value>> {
    line.strip_prefix(b"data: ").map(js::parse_bytes)
}

// ── A failure reported inside a 200 ──────────────────────────

/// The events of a Responses stream before any output. The Responses API answers 200 and reports "the model is at
/// capacity" as an event, so the head of a stream is read before its headers go out: up to the first event that is not
/// one of these, the request can still go to another account.
const SSE_UNCOMMITTED_EVENTS: [&str; 4] =
    ["response.created", "response.queued", "response.in_progress", "response.metadata"];

/// The failures that name the provider or the account, not the request: worth a hop to another account.
pub const STREAM_FAILURE_CODES: [&str; 4] =
    ["server_is_overloaded", "server_error", "rate_limit_exceeded", "overloaded_error"];

/// Whether a failure reported in a stream would have been a 5xx or a 429 as a status: then nothing was delivered.
pub fn is_provider_failure(code: &str) -> bool {
    STREAM_FAILURE_CODES.contains(&code) || matches!(code, "api_error" | "timeout_error" | "rate_limit_error")
}

const DEFAULT_STREAM_PEEK_BUDGET_BYTES: f64 = 256.0 * 1024.0;
const DEFAULT_STREAM_PEEK_HOLD_MS: f64 = 10_000.0;

/// How much of a stream `peek_stream_failure` holds back, and for how long. A slow first token is no failure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeekBounds {
    pub budget_bytes: f64,
    pub hold_ms: f64,
}

/// `TEAMROUTER_STREAM_PEEK_BUDGET_BYTES` and `TEAMROUTER_STREAM_PEEK_HOLD_MS`, else the defaults.
pub fn resolve_stream_peek_bounds() -> PeekBounds {
    let or = |set: f64, default: f64| if set > 0.0 { set } else { default };
    PeekBounds {
        budget_bytes: or(env_number("STREAM_PEEK_BUDGET_BYTES"), DEFAULT_STREAM_PEEK_BUDGET_BYTES),
        hold_ms: or(env_number("STREAM_PEEK_HOLD_MS"), DEFAULT_STREAM_PEEK_HOLD_MS),
    }
}

/// `config.streamFailover`: what a failure inside a stream may spend before it is relayed. Hops to other accounts, and
/// once those have refused too, waits followed by another round.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamFailover {
    pub hops: f64,
    pub retries: f64,
    pub retry_delay_ms: f64,
}

impl Default for StreamFailover {
    fn default() -> Self {
        Self { hops: 1.0, retries: 0.0, retry_delay_ms: 5000.0 }
    }
}

/// A field that is not a number in range keeps its default, so that a slip in one leaves the others on.
pub fn resolve_stream_failover(config: &Value) -> StreamFailover {
    let raw = &config["streamFailover"];
    let default = StreamFailover::default();
    let within = |key: &str, max: f64| raw[key].as_f64().filter(|v| *v >= 0.0 && *v <= max);
    let whole = |key: &str, max: f64| within(key, max).filter(|v| v.fract() == 0.0);
    StreamFailover {
        hops: whole("hops", js::number::MAX_SAFE_INTEGER).unwrap_or(default.hops),
        retries: whole("retries", 5.0).unwrap_or(default.retries),
        retry_delay_ms: within("retryDelaySeconds", 60.0).map_or(default.retry_delay_ms, |s| s * 1000.0),
    }
}

/// The code of the failure an event reports: `response.error.code`, `error.code`, `code`, or Anthropic's `error.type`.
fn stream_failure_code(data: &Value) -> Option<String> {
    let places = [&data["response"]["error"]["code"], &data["error"]["code"], &data["code"], &data["error"]["type"]];
    places.into_iter().find(|v| !v.is_null())?.as_str().map(str::to_string)
}

/// The head of a stream, read before its headers reach the client.
#[derive(Debug)]
pub struct PeekedStream {
    /// One of `STREAM_FAILURE_CODES`, when that is how the stream began.
    pub failure_code: Option<String>,
    /// What was read, then the rest of the same stream. Dropped, it cancels it.
    pub body: ByteStream,
}

/// Read a stream up to its first event that decides, or up to a bound. Order decides, not presence: a failure after
/// output has no retry behind it. Events are judged by their parsed `type` alone, since the lifecycle ones echo the
/// whole request back.
pub async fn peek_stream_failure(mut stream: ByteStream, bounds: PeekBounds) -> PeekedStream {
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut held = 0;
    let mut verdict: Option<Option<String>> = None;
    let mut scanner = SseLineScanner::default();
    let deadline = clock::now_ms() + bounds.hold_ms;
    while verdict.is_none() && (held as f64) < bounds.budget_bytes {
        let left = deadline - clock::now_ms();
        if left <= 0.0 {
            break;
        }
        match clock::with_timeout(left, stream.next()).await {
            Some(Some(Ok(chunk))) => {
                scanner.push(&chunk, |line| {
                    if verdict.is_none()
                        && let Some(data) = event_data(line)
                    {
                        verdict = data.map_or(Some(None), |data| judge(&data));
                    }
                });
                held += chunk.len();
                chunks.push(chunk);
            }
            // The relay's first read after what was held reports the same failure.
            Some(Some(Err(err))) => {
                let (tx, failed) = ByteStream::channel();
                let _ = tx.send(Err(err));
                stream = failed;
                break;
            }
            Some(None) | None => break,
        }
    }
    PeekedStream { failure_code: verdict.flatten(), body: stream.preceded_by(chunks) }
}

/// `None` while the stream has not committed to anything, else the failure worth a hop.
fn judge(event: &Value) -> Option<Option<String>> {
    let kind = event["type"].as_str().unwrap_or("");
    if SSE_UNCOMMITTED_EVENTS.contains(&kind) {
        return None;
    }
    let code = if matches!(kind, "response.failed" | "error") { stream_failure_code(event) } else { None };
    Some(code.filter(|code| STREAM_FAILURE_CODES.contains(&code.as_str())))
}

// ── The relay ────────────────────────────────────────────────

/// Where the usage an answer reports is booked, and who else hears of it.
#[derive(Clone, Copy)]
pub struct UsageSink<'a> {
    pub manager: &'a AccountManager,
    /// The serving account itself: a stream runs for minutes, and a removal renumbers the rest meanwhile.
    pub account: &'a AccountRef,
    /// The session's pin key.
    pub pin_key: Option<&'a str>,
    pub model: Option<&'a str>,
    /// Told input and output tokens as they settle.
    pub on_usage: Option<&'a dyn Fn(f64, f64)>,
    /// Told the id of the message the answer is.
    pub on_message: Option<&'a dyn Fn(&str)>,
    /// Told the usage that was booked, once.
    pub on_totals: Option<&'a dyn Fn(&Value)>,
}

impl UsageSink<'_> {
    fn settle(&self, input: &Value, output: &Value) {
        let (input, output) = (input.as_f64().unwrap_or(0.0), output.as_f64().unwrap_or(0.0));
        self.manager.update_usage(self.account.index(), input, output);
        if let Some(tell) = self.on_usage {
            tell(input, output);
        }
    }

    fn book(&self, usage: &Value) {
        self.manager.record_token_usage(self.account.index(), self.pin_key, self.model, usage);
        if let Some(tell) = self.on_totals {
            tell(usage);
        }
    }

    fn message(&self, id: &Value) {
        if let (Some(tell), Some(id)) = (self.on_message, id.as_str()) {
            tell(id);
        }
    }
}

/// The usage of one stream, merged across its reports and booked once, when it ends in whatever way: a stream that
/// died after `message_start` has still spent the input it reported. One without usage books nothing.
///
/// `message_start` states the input side, with a placeholder for the output; the figures of `message_delta` cover the
/// whole message and take the place of the earlier ones. A Responses stream reports both sides once, at its end.
struct StreamUsage<'a> {
    sink: UsageSink<'a>,
    merged: Map<String, Value>,
    /// The one terminal event of a Responses turn was counted; a repeated one is not.
    settled: bool,
    /// The first failure the stream reported: its code, or the type of the event.
    failed: Option<String>,
}

impl StreamUsage<'_> {
    fn line(&mut self, line: &[u8]) {
        let Some(Ok(data)) = event_data(line) else { return };
        let kind = data["type"].as_str().unwrap_or("");
        if self.failed.is_none() && matches!(kind, "error" | "response.failed") {
            self.failed = Some(stream_failure_code(&data).unwrap_or_else(|| kind.to_string()));
        }
        if kind == "message_start" {
            self.sink.message(&data["message"]["id"]);
        }
        if kind == "message_start" && truthy(&data["message"]["usage"]) {
            let usage = &data["message"]["usage"];
            self.sink.settle(&usage["input_tokens"], &Value::Null);
            self.merge(usage);
        } else if kind == "message_delta" && truthy(&data["usage"]) {
            self.sink.settle(&Value::Null, &data["usage"]["output_tokens"]);
            self.merge(&data["usage"]);
        } else if !self.settled
            && let Some(usage) = responses_event_usage(&data)
        {
            self.settled = true;
            self.sink.settle(&usage["input_tokens"], &usage["output_tokens"]);
            self.merge(&usage);
        }
    }

    fn merge(&mut self, usage: &Value) {
        if let Value::Object(usage) = usage {
            self.merged.extend(usage.clone());
        }
    }
}

impl Drop for StreamUsage<'_> {
    fn drop(&mut self) {
        if !self.merged.is_empty() {
            self.sink.book(&Value::Object(std::mem::take(&mut self.merged)));
        }
    }
}

/// Relay a body to the client as it arrives, no faster than the client and the log's disk take it, and end the answer.
/// The head must have been written. `usage` is `None` for a body that is not an event stream: it may hold lines that
/// look like one's.
///
/// Returns the failure the stream itself reported. An error leaves the answer unfinished: the caller destroys it, since
/// a clean end would look like a whole one.
pub async fn stream_response(
    mut body: ByteStream,
    res: &Response,
    mut log: Option<&mut BodyLog>,
    usage: Option<UsageSink<'_>>,
) -> Result<Option<String>> {
    let idle_ms = resolve_body_idle_timeout();
    let mut scanner = SseLineScanner::default();
    let mut usage = usage.map(|sink| StreamUsage { sink, merged: Map::new(), settled: false, failed: None });
    loop {
        let next = tokio::select! {
            biased;
            // A client that leaves while the upstream is silent must not hold the connection until the deadline.
            () = res.closed() => break,
            next = read_with_idle_timeout(&mut body, idle_ms) => next,
        };
        let Some(chunk) = next else { break };
        let chunk = chunk?;
        res.push(chunk.clone());
        if let Some(log) = log.as_deref_mut() {
            log.chunk(&chunk);
            log.drained().await;
        }
        if let Some(usage) = &mut usage {
            scanner.push(&chunk, |line| usage.line(line));
        }
        drop(chunk);
        res.drained().await;
        if res.client_gone() {
            break;
        }
    }
    if let Some(usage) = &mut usage {
        scanner.flush(|line| usage.line(line));
    }
    res.end();
    Ok(usage.and_then(|mut usage| usage.failed.take()))
}

/// The usage of an answer that was held whole.
pub fn extract_usage_from_body(body: &[u8], sink: UsageSink<'_>) {
    // A download or a batch's results can be tens of megabytes of JSON, and several times that parsed.
    if !includes(body, "\"usage\"") && !includes(body, "\"message\"") {
        return;
    }
    let Ok(json) = js::parse_bytes(body) else { return };
    if json["type"] == "message" {
        sink.message(&json["id"]);
    }
    let usage = &json["usage"];
    if !truthy(usage) {
        return;
    }
    // A Responses body whose figures are unusable books nothing rather than being read as Anthropic's.
    let usage = if is_responses_body(&json) { normalize_responses_usage(usage) } else { Some(usage.clone()) };
    if let Some(usage) = usage {
        sink.settle(&usage["input_tokens"], &usage["output_tokens"]);
        sink.book(&usage);
    }
}

#[cfg(test)]
mod tests;
