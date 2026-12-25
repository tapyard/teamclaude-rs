//! Reading failures (`src/server.js`, 126–433, 2207–2232, 3991–4056): what an upstream's error body says, how a
//! failed connection reads, and whether a failure is about the account, the host or just the socket.
//!
//! Error bodies are read up to a bound: an alternate upstream is configurable, and deciding whether an account is to
//! blame must not make the proxy hold whatever that upstream cares to send.

use bytes::{Bytes, BytesMut};
use serde_json::json;

use super::stream::{read_with_idle_timeout, resolve_body_idle_timeout};
use crate::account_routing::is_routing_failure;
use crate::brand::env_number;
use crate::console_error;
use crate::error::{Error, Result};
use crate::js;
use crate::safe_text::safe_line;
use crate::transport::{ByteStream, Response, parse_url};

pub const OAUTH_ENTITLEMENT_ERROR_CODE: &str = "oauth_not_allowed_for_organization";
const OAUTH_VERIFICATION_ERROR_CODE: &str = "verification_required";
/// The token lacks a scope the endpoint wants.
const OAUTH_SCOPE_ERROR_CODE: &str = "oauth_scope_insufficient";

pub const ERROR_BODY_INSPECTION_LIMIT: f64 = 64.0 * 1024.0;

/// The largest answer that is held whole (`resolve_buffered_response_limit`), for the paths that read a body to its end
/// before relaying it. Per answer, like the cap on request bodies.
const BUFFERED_RESPONSE_LIMIT: f64 = 64.0 * 1024.0 * 1024.0;

/// `body?.error?.details?.error_code`. Only ever read by index: a mutable one panics on JSON of another shape.
fn has_error_code(body: &[u8], code: &str) -> bool {
    js::parse_bytes(body).is_ok_and(|parsed| parsed["error"]["details"]["error_code"] == code)
}

/// The organization's policy denies OAuth. Only the structured code counts, not the text or a general permission error.
pub fn is_oauth_entitlement_denied(body: &[u8]) -> bool {
    has_error_code(body, OAUTH_ENTITLEMENT_ERROR_CODE)
}

/// A 403 about the token's scopes, not the account: a `claude setup-token` token is for inference only, and Claude Code
/// calls endpoints that want `user:profile`.
pub fn is_oauth_scope_insufficient(body: &[u8]) -> bool {
    has_error_code(body, OAUTH_SCOPE_ERROR_CODE)
}

/// The same as a 401, which upstream words as `error.reason`.
pub fn is_oauth_scope_401(body: &[u8]) -> bool {
    js::parse_bytes(body).is_ok_and(|parsed| {
        let error = &parsed["error"];
        error["reason"] == OAUTH_SCOPE_ERROR_CODE || error["details"]["error_code"] == OAUTH_SCOPE_ERROR_CODE
    })
}

/// An identity check upstream wants of the account's owner; the token itself is valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationHold {
    /// Where to pass it, when upstream names a well-formed https link: this text reaches the log and the client.
    pub url: Option<String>,
}

/// The verification hold in a 403 body, `None` for any other refusal.
pub fn oauth_verification_hold(body: &[u8]) -> Option<VerificationHold> {
    let parsed = js::parse_bytes(body).ok()?;
    let details = &parsed["error"]["details"];
    if details["error_code"] != OAUTH_VERIFICATION_ERROR_CODE {
        return None;
    }
    let url = details["remediation_url"].as_str().and_then(|link| parse_url(link).ok());
    Some(VerificationHold { url: url.filter(|u| u.scheme() == "https").map(|u| u.to_string()) })
}

/// The message of an upstream error body: `error.message`, else the bare `detail` the Codex backend also answers with.
fn upstream_error_text(body: &[u8]) -> Option<String> {
    let parsed = js::parse_bytes(body).ok()?;
    let message = &parsed["error"]["message"];
    let message = if message.is_null() { &parsed["detail"] } else { message };
    message.as_str().map(str::to_string)
}

/// Upstream's own words for a refusal, bounded for status.
pub fn upstream_error_message(body: &[u8]) -> Option<String> {
    upstream_error_text(body).map(|message| safe_line(&message, 200)).filter(|message| !message.is_empty())
}

/// The model a Codex 400 says the account's ChatGPT plan does not serve. It is about the account: another plan may
/// serve the same body. The whole sentence is matched, since other answers can echo the client's text.
pub fn codex_unsupported_model(body: &[u8]) -> Option<String> {
    let message = upstream_error_text(body)?;
    let sentence = js::trim(&message);
    let model = sentence
        .strip_suffix('.')
        .unwrap_or(sentence)
        .strip_prefix("The '")?
        .strip_suffix("' model is not supported when using Codex with a ChatGPT account")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-');
    ((1..=64).contains(&model.len()) && model.bytes().all(plain)).then(|| model.to_string())
}

/// Whether a Content-Type names a JSON body; parameters are ignored.
pub fn is_json_content_type(value: Option<&str>) -> bool {
    let kind = value.unwrap_or("").split(';').next().unwrap_or("");
    js::trim(kind).eq_ignore_ascii_case("application/json")
}

/// An error body for diagnosis: `None` when it is longer than the inspection limit or the read failed, which silence
/// past the body's deadline counts as (the sample waits for ever). What is left unread is dropped.
pub async fn read_error_body(mut body: ByteStream) -> Option<Bytes> {
    let idle_ms = resolve_body_idle_timeout();
    let mut held = BytesMut::new();
    while let Some(chunk) = read_with_idle_timeout(&mut body, idle_ms).await {
        held.extend_from_slice(&chunk.ok()?);
        if held.len() as f64 > ERROR_BODY_INSPECTION_LIMIT {
            return None;
        }
    }
    Some(held.freeze())
}

/// `TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES`, a whole number of bytes, else 64 MiB.
pub fn resolve_buffered_response_limit() -> f64 {
    let set = env_number("UPSTREAM_MAX_HELD_BYTES");
    if js::is_safe_integer(set) && set > 0.0 { set } else { BUFFERED_RESPONSE_LIMIT }
}

/// The limit for a line of the log.
pub fn buffered_response_limit_label() -> String {
    let limit = resolve_buffered_response_limit();
    let mib = limit / (1024.0 * 1024.0);
    if js::number::is_integer(mib) {
        format!("{} MiB", js::to_string(mib))
    } else {
        format!("{} bytes", js::to_string(limit))
    }
}

/// A body read ahead.
#[derive(Debug)]
pub enum Held {
    /// It ended within the limit.
    Whole(Bytes),
    /// It outgrew the limit: what was read, then the rest of the same stream.
    Larger(ByteStream),
}

impl Held {
    pub fn whole(&self) -> Option<&Bytes> {
        match self {
            Self::Whole(bytes) => Some(bytes),
            Self::Larger(_) => None,
        }
    }

    /// As a body to relay.
    pub fn into_stream(self) -> ByteStream {
        match self {
            Self::Whole(bytes) => ByteStream::from_chunks([bytes]),
            Self::Larger(rest) => rest,
        }
    }
}

/// Read a body whole, up to `limit` bytes. Silence for `idle_ms` fails it as it fails a stream: nobody else reads an
/// answer that is held, so without the deadline a silent upstream would keep the request and its admission for ever.
pub async fn hold_body_within(mut body: ByteStream, limit: f64, idle_ms: f64) -> Result<Held> {
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut length = 0;
    while let Some(chunk) = read_with_idle_timeout(&mut body, idle_ms).await {
        let chunk = chunk?;
        length += chunk.len();
        chunks.push(chunk);
        if length as f64 > limit {
            return Ok(Held::Larger(body.preceded_by(chunks)));
        }
    }
    Ok(Held::Whole(if chunks.len() == 1 { chunks.remove(0) } else { chunks.concat().into() }))
}

/// `hold_body_within` the limit and the deadline of the passthroughs.
pub async fn hold_body(body: ByteStream) -> Result<Held> {
    hold_body_within(body, resolve_buffered_response_limit(), resolve_body_idle_timeout()).await
}

/// Answer a passthrough whose upstream answer outgrew the limit. The rest is dropped unread, which closes the upstream
/// connection. `at` names the path in the log.
pub fn refuse_oversized_response(res: &Response, rest: ByteStream, at: &str) {
    drop(rest);
    console_error!(
        "[TeamClaude] {at}: upstream answer larger than {}, not relayed (502)",
        buffered_response_limit_label()
    );
    if !res.headers_sent() && !res.client_gone() {
        let error = json!({"type": "proxy_error", "message": "Upstream response too large"});
        res.send_json(502, &json!({"type": "error", "error": error}));
    }
}

/// What went wrong on a failed connect, worth printing: the reasons per address of an AggregateError (its own
/// message is empty), looked for one level down too, else the message of the cause, else its own.
pub fn describe_connect_error(err: &Error) -> String {
    let reasons =
        |e: &Error| -> Vec<String> { e.errors.iter().map(|c| c.message.clone()).filter(|m| !m.is_empty()).collect() };
    let cause = err.cause.as_ref();
    let mut found = reasons(err);
    if found.is_empty() {
        found = cause.map(reasons).unwrap_or_default();
    }
    if !found.is_empty() {
        return found.join("; ");
    }
    cause.map(|c| c.message.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| err.message.clone())
}

/// Failures of a socket: a retry can succeed where another account cannot help.
const SOCKET_TRANSIENT: [&str; 7] = [
    "ECONNRESET",
    "ECONNREFUSED",
    "ETIMEDOUT",
    "EPIPE",
    "UND_ERR_CONNECT_TIMEOUT",
    "TEAMCLAUDE_HEADERS_TIMEOUT",
    "TEAMCLAUDE_BODY_TIMEOUT",
];

/// Failures of the host that is dialled, the same for every account that dials it.
const HOST_TRANSIENT: [&str; 5] = ["ENOTFOUND", "EAI_AGAIN", "EHOSTUNREACH", "ENETUNREACH", "ENETDOWN"];

/// Whether to close the connection for the client to retry, instead of failing over to the next account.
/// `other_host_available`: an untried account would dial another host.
pub fn is_transient_upstream_error(err: &Error, other_host_available: bool) -> bool {
    // Read first: the socket error of one account's own proxy is on its cause and says nothing of the others.
    if is_routing_failure(err) {
        return false;
    }
    if err.name == "TimeoutError" || err.name == "AbortError" {
        return true;
    }
    let cause = err.cause.as_ref();
    let children = err.errors.iter().chain(cause.into_iter().flat_map(|c| c.errors.iter()));
    let codes: Vec<&str> = std::iter::once(err).chain(cause).chain(children).filter_map(Error::code).collect();
    if codes.iter().any(|c| SOCKET_TRANSIENT.contains(c)) {
        return true;
    }
    if codes.iter().any(|c| HOST_TRANSIENT.contains(c)) {
        return !other_host_available;
    }
    err.message.contains("fetch failed")
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;
    use crate::account_routing::ROUTING_FAILED;
    use crate::transport::net;

    // js: connect-error-message.test.js:64
    // js: connect-error-message.test.js:78
    #[tokio::test(flavor = "local")]
    async fn a_real_failed_connect_is_described_by_its_reasons() {
        let port = crate::support::closed_port().await;
        let single = net::connect("127.0.0.1", port, None).await.unwrap_err();
        assert_ne!(single.name, "AggregateError");
        assert_eq!(describe_connect_error(&single), format!("connect ECONNREFUSED 127.0.0.1:{port}"));

        let _lookup = net::override_lookup(Rc::new(|_| {
            Box::pin(async { Ok(vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()]) })
        }));
        let every = net::connect("two.test", port, None).await.unwrap_err();
        assert_eq!((every.message.as_str(), every.errors.len()), ("", 2));
        assert_eq!(
            describe_connect_error(&every),
            format!("connect ECONNREFUSED 127.0.0.2:{port}; connect ECONNREFUSED 127.0.0.3:{port}")
        );
        assert_eq!(
            describe_connect_error(&Error::type_error("fetch failed").with_cause(every)),
            format!("connect ECONNREFUSED 127.0.0.2:{port}; connect ECONNREFUSED 127.0.0.3:{port}")
        );
    }

    // js: connect-error-message.test.js:86
    // js: connect-error-message.test.js:95
    #[test]
    fn a_wrapper_is_described_by_its_cause_and_a_plain_error_by_itself() {
        let refused = Error::coded("ECONNREFUSED", "connect ECONNREFUSED 127.0.0.1:1");
        let wrapped = Error::type_error("fetch failed").with_cause(refused);
        assert_eq!(describe_connect_error(&wrapped), "connect ECONNREFUSED 127.0.0.1:1");
        assert_eq!(describe_connect_error(&Error::new("boom")), "boom");
    }

    // js: routing-failover.test.js:170
    #[test]
    fn socket_host_and_routing_failures_are_told_apart() {
        let coded = |code: &'static str| Error::coded(code, "x");
        assert!(is_transient_upstream_error(&coded("ECONNRESET"), true));
        assert!(is_transient_upstream_error(&Error::aggregate(vec![coded("ECONNREFUSED")]), true));
        assert!(is_transient_upstream_error(&coded("ENOTFOUND"), false));
        assert!(!is_transient_upstream_error(&coded("ENOTFOUND"), true));
        let routing = coded(ROUTING_FAILED).with_cause(coded("ECONNREFUSED"));
        assert!(!is_transient_upstream_error(&routing, false));
        assert!(!is_transient_upstream_error(&coded(ROUTING_FAILED), false));
        assert!(!is_transient_upstream_error(&Error::new("odd"), false));
        assert!(is_transient_upstream_error(&Error::timeout(), true));
    }

    // js: upstream-error-classification.test.js:15
    // js: upstream-error-classification.test.js:25
    // js: upstream-error-classification.test.js:35
    // js: upstream-error-classification.test.js:41
    // js: upstream-error-classification.test.js:80
    #[test]
    fn a_failure_of_the_connection_is_transient_and_one_of_the_host_while_no_other_can_be_dialled() {
        for (code, with_another_host) in
            SOCKET_TRANSIENT.map(|c| (c, true)).into_iter().chain(HOST_TRANSIENT.map(|c| (c, false)))
        {
            assert!(is_transient_upstream_error(&Error::coded(code, code), false), "{code}");
            assert_eq!(is_transient_upstream_error(&Error::coded(code, code), true), with_another_host, "{code}");
        }
        for name in ["TimeoutError", "AbortError"] {
            assert!(is_transient_upstream_error(&Error::new("x").with_name(name), false));
        }
        assert!(!is_transient_upstream_error(&Error::coded("EACCES", "EACCES"), false));
        assert!(!is_transient_upstream_error(&Error::new("something else"), false));
    }

    // js: upstream-error-classification.test.js:51
    // js: upstream-error-classification.test.js:64
    #[test]
    fn the_code_is_read_from_a_wrapper_and_from_an_aggregate() {
        let child = || Error::coded("ENOTFOUND", "ENOTFOUND");
        for wrapped in [
            Error::type_error("fetch failed").with_cause(child()),
            Error::new("boom").with_cause(child()),
            Error::aggregate(vec![child()]),
            Error::new("boom").with_cause(Error::aggregate(vec![child()])),
        ] {
            assert!(is_transient_upstream_error(&wrapped, false), "{wrapped:?}");
            assert!(!is_transient_upstream_error(&wrapped, true), "{wrapped:?}");
        }
        assert!(is_transient_upstream_error(&Error::type_error("fetch failed"), false));
    }

    #[test]
    fn a_body_of_another_shape_says_nothing_and_breaks_nothing() {
        for body in [
            "{\"error\":\"forbidden\"}",
            "\"x\"",
            "[]",
            "1",
            "null",
            "{\"error\":[1]}",
            "{\"error\":{\"details\":7}}",
            "",
            "{",
        ] {
            let body = body.as_bytes();
            assert!(
                !is_oauth_entitlement_denied(body) && !is_oauth_scope_insufficient(body) && !is_oauth_scope_401(body)
            );
            assert_eq!((oauth_verification_hold(body), upstream_error_message(body)), (None, None));
            assert_eq!(codex_unsupported_model(body), None);
        }
    }

    // js: server-403.test.js:964
    #[test]
    fn a_verification_hold_keeps_only_an_https_link() {
        let hold = |url: serde_json::Value| {
            let body = json!({"error": {"details": {"error_code": "verification_required", "remediation_url": url}}});
            oauth_verification_hold(js::stringify(&body).as_bytes()).unwrap().url
        };
        let portal = "https://portal.anthropic.com/verify?org=x";
        assert_eq!(hold(json!(portal)).as_deref(), Some(portal));
        for url in [
            json!("javascript:alert(1)"),
            json!("http://portal.anthropic.com/verify"),
            json!("not a url\nforged log line"),
            json!(42),
        ] {
            assert_eq!(hold(url.clone()), None, "{url}");
        }
    }
}
