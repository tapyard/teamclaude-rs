//! Node's global `fetch`, as far as the sample leans on it: redirects are followed, a failed connection is a
//! `TypeError: fetch failed` with the reason on `cause`, an aborted signal rejects with its reason.
//!
//! It is the control plane's client (sign-in, profile, quota endpoints, sx.org). Requests carry undici's own
//! headers except `accept-encoding`: nothing here decompresses, so nothing asks for compression.

use std::cell::RefCell;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::future::LocalBoxFuture;
use serde_json::Value;

use super::body::{ByteSource, ByteStream};
use super::client::{self, Agent, ClientRequest, Pool, RequestBody};
use super::headers::Headers;
use super::parse_url;
use super::tls::TlsOptions;
use crate::abort::{AbortSignal, aborted};
use crate::error::{Error, Result};

/// undici's keep-alive.
const KEEP_ALIVE_MS: f64 = 4_000.0;
/// undici's limit on opening a connection. A refresh relies on it: a grant that was never sent is tried again.
const CONNECT_TIMEOUT_MS: f64 = 10_000.0;
const MAX_REDIRECTS: usize = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Redirect {
    #[default]
    Follow,
    /// Hand the 3xx to the caller.
    Manual,
    Error,
}

/// The second argument of `fetch`.
#[derive(Clone, Default)]
pub struct FetchOptions {
    /// `GET` when empty.
    pub method: String,
    pub headers: Headers,
    /// A string body: without a content-type it is sent as `text/plain;charset=UTF-8`.
    pub body: Option<Bytes>,
    pub signal: Option<AbortSignal>,
    pub redirect: Redirect,
}

impl FetchOptions {
    /// `{ method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }`.
    pub fn post_json(body: &Value) -> Self {
        Self {
            method: "POST".into(),
            headers: Headers::from([("content-type", "application/json")]),
            body: Some(crate::js::stringify(body).into()),
            ..Self::default()
        }
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.set(name, value);
        self
    }

    /// `signal: AbortSignal.timeout(ms)`.
    pub fn with_timeout(mut self, ms: f64) -> Self {
        self.signal = Some(AbortSignal::timeout(ms));
        self
    }

    pub fn method_or_get(&self) -> &str {
        if self.method.is_empty() { "GET" } else { &self.method }
    }
}

/// A `Response`: also what `upstream_fetch` returns.
#[derive(Debug)]
pub struct FetchResponse {
    pub status: u16,
    pub status_text: String,
    /// Several values of one name are joined.
    pub headers: Headers,
    pub body: ByteStream,
    /// Where the answer came from, after redirects.
    pub url: String,
}

impl FetchResponse {
    /// A response made up by a stub.
    pub fn new(status: u16, headers: impl Into<Headers>, body: impl Into<Bytes>) -> Self {
        Self {
            status,
            status_text: String::new(),
            headers: headers.into(),
            body: ByteStream::from_chunks([body.into()]),
            url: String::new(),
        }
    }

    /// `Response.json(value)`.
    pub fn json_body(status: u16, value: &Value) -> Self {
        Self::new(status, [("content-type", "application/json")], crate::js::stringify(value))
    }

    /// `res.ok`.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// `res.headers.get(name)`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)
    }

    /// `await res.text()`.
    pub async fn text(self) -> Result<String> {
        self.body.text().await
    }

    /// `await res.json()`.
    pub async fn json(self) -> Result<Value> {
        self.body.json().await
    }
}

/// A stand-in for the network, `globalThis.fetch = …`.
pub type FetchFn = Rc<dyn Fn(String, FetchOptions) -> LocalBoxFuture<'static, Result<FetchResponse>>>;

thread_local! {
    static OVERRIDE: RefCell<Option<FetchFn>> = const { RefCell::new(None) };
    static AGENT: Agent = Agent::Pool(Pool::with_connect_timeout(
        TlsOptions::default(),
        Some(KEEP_ALIVE_MS),
        Some(CONNECT_TIMEOUT_MS),
    ));
}

/// Answer every `fetch` of this thread with `f` until the guard is dropped. Tests only.
#[must_use = "fetch is restored when the guard is dropped"]
pub fn override_fetch<F, Fut>(f: F) -> FetchGuard
where
    F: Fn(String, FetchOptions) -> Fut + 'static,
    Fut: Future<Output = Result<FetchResponse>> + 'static,
{
    let stub: FetchFn = Rc::new(move |url, options| Box::pin(f(url, options)));
    FetchGuard { previous: OVERRIDE.replace(Some(stub)) }
}

pub struct FetchGuard {
    previous: Option<FetchFn>,
}

impl Drop for FetchGuard {
    fn drop(&mut self) {
        OVERRIDE.set(self.previous.take());
    }
}

/// `fetch(url, options)`.
pub async fn fetch(url: &str, options: FetchOptions) -> Result<FetchResponse> {
    let stub = OVERRIDE.with_borrow(Clone::clone);
    if let Some(stub) = stub {
        return stub(url.to_string(), options).await;
    }
    let mut target = parse_url(url)
        .map_err(|cause| Error::type_error(format!("Failed to parse URL from {url}")).with_cause(cause))?;
    let failed = |cause: Error| Error::type_error("fetch failed").with_cause(cause);
    let signal = options.signal.clone();
    let mut method = options.method_or_get().to_ascii_uppercase();
    let mut headers = options.headers;
    let mut body = options.body;
    if body.is_some() && !headers.contains("content-type") {
        headers.set("content-type", "text/plain;charset=UTF-8");
    }
    for (name, value) in
        [("accept", "*/*"), ("accept-language", "*"), ("sec-fetch-mode", "cors"), ("user-agent", "node")]
    {
        if !headers.contains(name) {
            headers.set(name, value);
        }
    }
    for _ in 0..=MAX_REDIRECTS {
        let request = client::request(ClientRequest {
            url: target.clone(),
            method: method.clone(),
            headers: headers.clone(),
            body: body.clone().map_or(RequestBody::Empty, |body| RequestBody::Full(body.into())),
            agent: AGENT.with(Clone::clone),
            lookup: None,
        });
        let response = tokio::select! {
            biased;
            reason = aborted(signal.as_ref()) => return Err(reason),
            response = request => response.map_err(failed)?,
        };
        let location = matches!(response.status, 301 | 302 | 303 | 307 | 308)
            .then(|| response.headers.get("location"))
            .flatten()
            .and_then(|l| target.join(l).ok());
        match (options.redirect, location) {
            (Redirect::Follow, Some(next)) => {
                if response.status == 303 || (matches!(response.status, 301 | 302) && method == "POST") {
                    method = if method == "HEAD" { "HEAD".into() } else { "GET".into() };
                    body = None;
                    headers.retain(|name| !name.starts_with("content-"));
                }
                if next.origin() != target.origin() {
                    headers.retain(|name| !matches!(name, "authorization" | "cookie" | "proxy-authorization" | "host"));
                }
                target = next;
            }
            (Redirect::Error, Some(_)) => return Err(failed(Error::new("unexpected redirect"))),
            _ => {
                return Ok(FetchResponse {
                    status: response.status,
                    status_text: response.status_text,
                    headers: response.headers.flattened(),
                    body: abort_with(response.body, signal, |reason| reason),
                    url: target.to_string(),
                });
            }
        }
    }
    Err(failed(Error::new("redirect count exceeded")))
}

/// End `body` with an error once `signal` aborts; `error` turns the reason into what the reader sees.
pub fn abort_with(body: ByteStream, signal: Option<AbortSignal>, error: fn(Error) -> Error) -> ByteStream {
    match signal {
        None => body,
        Some(signal) => ByteStream::new(Abortable {
            body: Some(body),
            aborted: Box::pin(async move { signal.wait().await }),
            error,
        }),
    }
}

struct Abortable {
    body: Option<ByteStream>,
    aborted: Pin<Box<dyn Future<Output = Error>>>,
    error: fn(Error) -> Error,
}

impl ByteSource for Abortable {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        let Some(body) = &mut self.body else { return Poll::Ready(None) };
        if let Poll::Ready(reason) = self.aborted.as_mut().poll(cx) {
            self.body = None;
            return Poll::Ready(Some(Err((self.error)(reason))));
        }
        let next = body.poll_next(cx);
        if matches!(next, Poll::Ready(None)) {
            self.body = None;
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::abort::AbortController;
    use crate::support::{FakeUpstream, Gate, Reply, closed_port, pass_time, within};

    #[tokio::test(flavor = "local")]
    async fn sends_undicis_headers_and_reads_json() {
        let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({"ok": 1}))).await;
        let res =
            fetch(&upstream.url(), FetchOptions::post_json(&json!({"a": 1})).with_header("X-B", "2")).await.unwrap();
        assert!(res.ok());
        assert_eq!(res.json().await.unwrap(), json!({"ok": 1}));
        let seen = &upstream.requests()[0];
        assert_eq!((seen.method.as_str(), seen.json()), ("POST", json!({"a": 1})));
        for (name, value) in
            [("user-agent", "node"), ("accept", "*/*"), ("x-b", "2"), ("content-type", "application/json")]
        {
            assert_eq!(seen.header(name), Some(value));
        }
    }

    #[tokio::test(flavor = "local")]
    async fn follows_redirects_without_carrying_credentials_to_another_origin() {
        let other = FakeUpstream::start(|_| Reply::full(200, &[], "there")).await;
        let elsewhere = other.url();
        let upstream = FakeUpstream::start(move |req| match req.path.as_str() {
            "/same" => Reply::full(302, &[("location", "/away")], ""),
            _ => Reply::full(307, &[("location", &elsewhere)], ""),
        })
        .await;
        let options = FetchOptions { method: "POST".into(), body: Some("x".into()), ..FetchOptions::default() }
            .with_header("authorization", "Bearer t");
        let res = fetch(&format!("{}/same", upstream.url()), options.clone()).await.unwrap();
        assert_eq!(res.url, format!("{}/", other.url()));
        let second = &upstream.requests()[1];
        assert_eq!(
            (second.method.as_str(), second.body.len(), second.header("authorization")),
            ("GET", 0, Some("Bearer t"))
        );
        assert_eq!(other.requests()[0].header("authorization"), None);
        let manual = FetchOptions { redirect: Redirect::Manual, ..options };
        assert_eq!(fetch(&format!("{}/same", upstream.url()), manual).await.unwrap().status, 302);
    }

    #[tokio::test(flavor = "local")]
    async fn failures_and_aborts_read_as_in_node() {
        let port = closed_port().await;
        let err = fetch(&format!("http://127.0.0.1:{port}"), FetchOptions::default()).await.unwrap_err();
        assert_eq!((err.name.as_ref(), err.message.as_str()), ("TypeError", "fetch failed"));
        assert!(err.cause.as_ref().unwrap().is("ECONNREFUSED"));
        assert!(fetch("nope", FetchOptions::default()).await.unwrap_err().message.contains("nope"));

        let upstream = FakeUpstream::start(|req| match req.path.as_str() {
            "/hang" => Reply::hang(),
            _ => Reply::chunked(200, &[]).chunk("a").stall(),
        })
        .await;
        let err =
            fetch(&format!("{}/hang", upstream.url()), FetchOptions::default().with_timeout(20.0)).await.unwrap_err();
        assert_eq!(err.name, "TimeoutError");
        let controller = AbortController::new();
        let options = FetchOptions { signal: Some(controller.signal()), ..FetchOptions::default() };
        let mut res = fetch(&upstream.url(), options).await.unwrap();
        assert_eq!(res.body.next().await.unwrap().unwrap(), "a");
        controller.abort();
        assert_eq!(res.body.next().await.unwrap().unwrap_err().name, "AbortError");
        assert!(res.body.next().await.is_none());
        upstream.all_closed().await;
    }

    #[tokio::test(flavor = "local")]
    async fn a_connection_that_does_not_open_is_given_up_after_ten_seconds() {
        // It accepts and then says nothing, so the TLS handshake never ends.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = silent.local_addr().unwrap().port();
        let url = format!("https://127.0.0.1:{port}/");
        let trying = tokio::task::spawn_local(async move { fetch(&url, FetchOptions::default()).await });
        let _held = within("the connection to arrive", silent.accept()).await.unwrap();
        assert!(!trying.is_finished());
        pass_time(CONNECT_TIMEOUT_MS + 1.0).await;
        let err = within("the attempt to end", trying).await.unwrap().unwrap_err();
        assert_eq!((err.name.as_ref(), err.message.as_str()), ("TypeError", "fetch failed"));
        let cause = err.cause.as_ref().unwrap();
        assert_eq!((cause.name.as_ref(), cause.code()), ("ConnectTimeoutError", Some("UND_ERR_CONNECT_TIMEOUT")));
        let address = format!("(attempted address: 127.0.0.1:{port}, timeout: 10000ms)");
        assert!(cause.message.ends_with(&address), "{}", cause.message);

        // The limit is on the connection alone: a server that takes long to answer is waited for.
        let gate = Gate::new();
        let held = gate.clone();
        let upstream = FakeUpstream::start(move |_| {
            Reply::raw("").wait(&held).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nlate")
        })
        .await;
        let url = upstream.url();
        let slow = tokio::task::spawn_local(async move { fetch(&url, FetchOptions::default()).await?.text().await });
        upstream.received(1).await;
        pass_time(CONNECT_TIMEOUT_MS * 3.0).await;
        gate.open();
        assert_eq!(within("the answer", slow).await.unwrap().unwrap(), "late");
    }

    #[tokio::test(flavor = "local")]
    async fn a_stub_answers_instead_of_the_network() {
        let _guard = override_fetch(async |url, options: FetchOptions| {
            Ok(FetchResponse::json_body(200, &json!({"url": url, "method": options.method_or_get()})))
        });
        let body = fetch("https://api.example/x", FetchOptions::default()).await.unwrap().json().await.unwrap();
        assert_eq!(body, json!({"url": "https://api.example/x", "method": "GET"}));
    }
}
