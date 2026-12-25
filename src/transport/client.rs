//! The HTTP/1.1 client: `http.request` with an agent.
//!
//! `request` sends one request and resolves with the response head; the body is a `ByteStream`. Dropping either
//! future or body closes the connection, which is `req.destroy()`. A body read to its end gives the connection
//! back to its agent.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::error::Error as _;
use std::future::poll_fn;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::future::LocalBoxFuture;
use http::{HeaderValue, Method, Uri};
use hyper::body::Incoming;
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use url::Url;

use super::body::{ByteSource, ByteStream, OutgoingBody, Parts};
use super::headers::Headers;
use super::io::{BoxIo, Socket, SocketInfo};
use super::net::{self, Lookup};
use super::tls::{self, TlsOptions};
use crate::clock;
use crate::error::{Error, Result};
use crate::js;

/// Largest response head accepted; Node's client has the same limit as its server.
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 256;
const MAX_BUFFER: usize = 64 * 1024;
/// How long a kept connection may take to say it is ready again before it is dropped for a new one.
const REUSE_WAIT_MS: f64 = 50.0;

/// Opens a connection to one fixed target, TLS included (an agent's `createConnection`).
pub type Dialer = Rc<dyn Fn() -> LocalBoxFuture<'static, Result<BoxIo>>>;

/// Where a request gets its connection from.
#[derive(Clone)]
pub enum Agent {
    /// Kept-alive connections, one pool per origin.
    Pool(Rc<Pool>),
    /// A new connection for this request only: the tunnels, each of which leads to one target.
    Once(Dialer),
}

impl Agent {
    /// A pool with default TLS.
    pub fn pool() -> Self {
        Self::Pool(Pool::new(TlsOptions::default(), None))
    }
}

/// `new http.Agent({ keepAlive: true })` for both schemes.
pub struct Pool {
    tls: TlsOptions,
    /// How long an idle connection is kept; until the server closes it when not given.
    max_idle_ms: Option<f64>,
    /// How long a new connection may take, TLS included; for ever when not given.
    connect_timeout_ms: Option<f64>,
    idle: RefCell<HashMap<String, Vec<Idle>>>,
    /// A purge of expired connections is on its way.
    purging: Cell<bool>,
}

struct Idle {
    connection: Connection,
    expires: Option<Instant>,
}

impl Idle {
    fn usable(&self) -> bool {
        !self.connection.sender.is_closed() && self.expires.is_none_or(|at| at > Instant::now())
    }
}

impl Pool {
    pub fn new(tls: TlsOptions, max_idle_ms: Option<f64>) -> Rc<Self> {
        Self::with_connect_timeout(tls, max_idle_ms, None)
    }

    /// A pool whose connections are given up when they take longer than `connect_timeout_ms` to open.
    pub fn with_connect_timeout(
        tls: TlsOptions,
        max_idle_ms: Option<f64>,
        connect_timeout_ms: Option<f64>,
    ) -> Rc<Self> {
        let (idle, purging) = (RefCell::default(), Cell::new(false));
        Rc::new(Self { tls, max_idle_ms, connect_timeout_ms, idle, purging })
    }

    /// Open a connection. Past the limit the error is undici's: it proves that no request was sent.
    async fn dial(&self, url: &Url, lookup: Option<&Lookup>) -> Result<BoxIo> {
        let dialing = dial(url, &self.tls, lookup);
        let Some(ms) = self.connect_timeout_ms else { return dialing.await };
        clock::with_timeout(ms, dialing).await.unwrap_or_else(|| {
            let host = url.host_str().unwrap_or("");
            let message = format!(
                "Connect Timeout Error (attempted address: {host}:{}, timeout: {}ms)",
                port_of(url),
                js::to_string(ms)
            );
            Err(Error::coded("UND_ERR_CONNECT_TIMEOUT", message).with_name("ConnectTimeoutError"))
        })
    }

    /// The most recently used idle connection to `origin`, if one is still good.
    async fn take(&self, origin: &str) -> Option<Connection> {
        loop {
            let idle = {
                let mut all = self.idle.borrow_mut();
                let list = all.get_mut(origin)?;
                let idle = list.pop();
                if list.is_empty() {
                    all.remove(origin);
                }
                idle?
            };
            if !idle.usable() {
                continue;
            }
            let mut connection = idle.connection;
            if let Some(Ok(())) = clock::with_timeout(REUSE_WAIT_MS, connection.sender.ready()).await {
                connection.in_use.set(true);
                return Some(connection);
            }
        }
    }

    fn give_back(self: &Rc<Self>, origin: &str, connection: Connection, hint_ms: Option<f64>) {
        connection.in_use.set(false);
        let max_age = match (self.max_idle_ms, hint_ms) {
            (Some(own), Some(hint)) => Some(own.min(hint)),
            (own, hint) => own.or(hint),
        };
        let expires = max_age.map(|ms| Instant::now() + clock::duration(ms));
        self.purge();
        self.idle.borrow_mut().entry(origin.to_string()).or_default().push(Idle { connection, expires });
        if let Some(ms) = max_age {
            self.purge_after(ms);
        }
    }

    fn purge(&self) {
        self.idle.borrow_mut().retain(|_, list| {
            list.retain(Idle::usable);
            !list.is_empty()
        });
    }

    /// Close connections when they expire, not at the next request: on a small machine an idle TLS session is
    /// worth its memory only while it may be used.
    fn purge_after(self: &Rc<Self>, ms: f64) {
        if self.purging.replace(true) {
            return;
        }
        let pool = Rc::downgrade(self);
        clock::set_timeout(ms + 1.0, move || {
            let Some(pool) = pool.upgrade() else { return };
            pool.purging.set(false);
            pool.purge();
            let next = pool.idle.borrow().values().flatten().filter_map(|i| i.expires).min();
            if let Some(at) = next {
                pool.purge_after(at.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0);
            }
        });
    }

    /// Idle connections held now.
    pub fn idle_count(&self) -> usize {
        self.idle.borrow().values().flatten().filter(|i| i.usable()).count()
    }
}

/// What a request carries.
#[derive(Debug, Default)]
pub enum RequestBody {
    #[default]
    Empty,
    Full(Parts),
    /// Relayed as it arrives (`req.pipe(upstreamReq)`).
    Stream(ByteStream),
}

/// One request (`http.request(url, { method, headers, agent, lookup })`).
pub struct ClientRequest {
    pub url: Url,
    pub method: String,
    pub headers: Headers,
    pub body: RequestBody,
    pub agent: Agent,
    /// Resolver for a direct connection, such as the guarded one of forward_target.rs.
    pub lookup: Option<Lookup>,
}

impl ClientRequest {
    pub fn get(url: Url, agent: Agent) -> Self {
        Self { url, method: "GET".into(), headers: Headers::new(), body: RequestBody::Empty, agent, lookup: None }
    }
}

/// The head of a response, and its body.
pub struct ClientResponse {
    pub status: u16,
    /// The reason phrase as received.
    pub status_text: String,
    pub headers: Headers,
    pub body: ByteStream,
    /// On a 101: the connection, once the switch is complete.
    pub upgrade: Option<Upgrade>,
}

/// The pending hand-over of a connection that answered 101.
pub struct Upgrade(oneshot::Receiver<Socket>);

impl Upgrade {
    pub async fn socket(self) -> Result<Socket> {
        self.0.await.map_err(|_| hang_up())
    }
}

/// A connection with hyper's half that sends. Dropped, it closes.
struct Connection {
    sender: SendRequest<OutgoingBody>,
    driver: AbortHandle,
    /// The bare connection, once hyper is done with it while a request was on it: after a 101 that is the switch.
    socket: Option<oneshot::Receiver<Socket>>,
    in_use: Rc<Cell<bool>>,
}

impl Connection {
    fn into_upgrade(mut self) -> Option<Upgrade> {
        self.socket.take().map(Upgrade)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // A connection switched to another protocol lives on in its `Socket`.
        if self.socket.is_some() {
            self.driver.abort();
        }
    }
}

fn hang_up() -> Error {
    Error::coded("ECONNRESET", "socket hang up")
}

/// Open an HTTP/1.1 session on a connected stream.
async fn handshake(io: BoxIo) -> Result<Connection> {
    let (sender, mut conn) = http1::Builder::new()
        .max_headers(MAX_HEADERS)
        .max_header_size(MAX_HEADER_BYTES)
        .max_buf_size(MAX_BUFFER)
        .handshake::<_, OutgoingBody>(TokioIo::new(io))
        .await
        .map_err(|e| describe(&e, false))?;
    let in_use = Rc::new(Cell::new(true));
    let busy = in_use.clone();
    let (tx, socket) = oneshot::channel();
    let driver = tokio::task::spawn_local(async move {
        let done = poll_fn(|cx| conn.poll_without_shutdown(cx)).await;
        // An idle connection the server closed is let go at once, not with its pool entry.
        if done.is_ok() && busy.get() {
            let parts = conn.into_parts();
            let _ = tx.send(Socket::new(parts.io.into_inner(), parts.read_buf, SocketInfo::default()));
        }
    });
    Ok(Connection { sender, driver: driver.abort_handle(), socket: Some(socket), in_use })
}

/// The port of a URL, with the scheme's default.
pub fn port_of(url: &Url) -> u16 {
    url.port_or_known_default().unwrap_or(80)
}

async fn dial(url: &Url, tls: &TlsOptions, lookup: Option<&Lookup>) -> Result<BoxIo> {
    let host = url.host_str().unwrap_or("");
    let stream = net::connect(host, port_of(url), lookup).await?;
    if url.scheme() == "http" { Ok(Box::new(stream)) } else { tls::connect(Box::new(stream), host, tls).await }
}

/// Send a request and wait for the head of its response.
pub async fn request(req: ClientRequest) -> Result<ClientResponse> {
    let ClientRequest { url, method, headers, body, agent, lookup } = req;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return Err(Error::type_error("Invalid URL").with_code("ERR_INVALID_URL"));
    }
    let origin = url.origin().ascii_serialization();
    let mut message = build(&url, &method, headers, body, matches!(agent, Agent::Pool(_)))?;
    loop {
        let (mut connection, reused) = match &agent {
            Agent::Once(dialer) => (handshake(dialer().await?).await?, false),
            Agent::Pool(pool) => match pool.take(&origin).await {
                Some(connection) => (connection, true),
                None => (handshake(pool.dial(&url, lookup.as_ref()).await?).await?, false),
            },
        };
        let response = match connection.sender.try_send_request(message).await {
            Ok(response) => response,
            Err(mut failure) => {
                // The kept connection was closed under us before a byte was sent: not the request's failure.
                if let Some(unsent) = failure.take_message().filter(|_| reused) {
                    message = unsent;
                    continue;
                }
                return Err(describe(&failure.into_error(), false));
            }
        };
        let (parts, incoming) = response.into_parts();
        let headers = Headers::from_received(&parts.headers);
        let status_text = match parts.extensions.get::<hyper::ext::ReasonPhrase>() {
            Some(reason) => String::from_utf8_lossy(reason.as_bytes()).into_owned(),
            None => parts.status.canonical_reason().unwrap_or("").to_string(),
        };
        let status = parts.status.as_u16();
        let mut upgrade = None;
        let body = if status == 101 {
            upgrade = connection.into_upgrade();
            ByteStream::empty()
        } else {
            let kept = match &agent {
                // A server that keeps it for no longer than the answer takes to get here is not asked twice.
                Agent::Pool(pool) => match keep_alive_hint(&headers) {
                    Some(ms) if ms <= 0.0 => None,
                    max_age_ms => Some(KeepFor { pool: pool.clone(), origin, max_age_ms }),
                },
                Agent::Once(_) => None,
            };
            let mut body = ResponseBody { incoming: Some(incoming), connection: Some(connection), kept };
            body.release_if_complete();
            ByteStream::new(body)
        };
        return Ok(ClientResponse { status, status_text, headers, body, upgrade });
    }
}

/// The server's own word on how long it keeps the connection, less a second for the way.
fn keep_alive_hint(headers: &Headers) -> Option<f64> {
    let value = headers.get("keep-alive")?;
    let seconds = value.split(',').find_map(|part| part.trim().strip_prefix("timeout="))?;
    seconds.parse::<u32>().ok().map(|s| f64::from(s) * 1000.0 - 1000.0)
}

fn build(
    url: &Url,
    method: &str,
    mut headers: Headers,
    body: RequestBody,
    keep_alive: bool,
) -> Result<http::Request<OutgoingBody>> {
    let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes()).map_err(|_| {
        Error::type_error(format!("Method must be a valid HTTP token [\"{method}\"]"))
            .with_code("ERR_INVALID_HTTP_TOKEN")
    })?;
    let mut target = url.path().to_string();
    if let Some(query) = url.query() {
        target.push('?');
        target.push_str(query);
    }
    let uri = Uri::try_from(target).map_err(|_| {
        Error::type_error("Request path contains unescaped characters").with_code("ERR_UNESCAPED_CHARACTERS")
    })?;
    let body = match body {
        RequestBody::Empty => OutgoingBody::Empty,
        RequestBody::Full(body) => body.into(),
        RequestBody::Stream(stream) => OutgoingBody::Stream(stream),
    };
    // The length said is that of the body sent, whatever the caller's headers say: the server would take the next request
    // on the connection for what is missing, and what is too much for a request. Of a stream only the caller knows it;
    // hyper sends no more than was said, and cuts the connection when there is less.
    let length = match &body {
        OutgoingBody::Empty => match method {
            Method::GET | Method::HEAD => None,
            Method::DELETE | Method::OPTIONS | Method::TRACE => headers.contains("content-length").then_some(0),
            _ => Some(0),
        },
        OutgoingBody::Parts(parts) => Some(parts.iter().map(Bytes::len).sum()),
        _ => headers.get("content-length").and_then(|n| n.parse().ok()),
    };
    match length {
        Some(length) => headers.set("content-length", length.to_string()),
        None => drop(headers.remove("content-length")),
    }
    if !matches!(body, OutgoingBody::Stream(_)) {
        headers.remove("transfer-encoding");
    }
    let mut map = headers.to_map()?;
    if !map.contains_key(http::header::HOST) {
        let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
        let host =
            HeaderValue::from_str(host).map_err(|_| Error::type_error("Invalid URL").with_code("ERR_INVALID_URL"))?;
        map.insert(http::header::HOST, host);
    }
    if !map.contains_key(http::header::CONNECTION) {
        let value = if keep_alive { "keep-alive" } else { "close" };
        map.insert(http::header::CONNECTION, HeaderValue::from_static(value));
    }
    let mut message = http::Request::new(body);
    *message.method_mut() = method;
    *message.uri_mut() = uri;
    *message.headers_mut() = map;
    Ok(message)
}

struct KeepFor {
    pool: Rc<Pool>,
    origin: String,
    max_age_ms: Option<f64>,
}

struct ResponseBody {
    incoming: Option<Incoming>,
    connection: Option<Connection>,
    kept: Option<KeepFor>,
}

impl ResponseBody {
    /// Whole: the connection goes back to the pool, or closes.
    fn release_if_complete(&mut self) {
        if self.incoming.as_ref().is_some_and(http_body::Body::is_end_stream) {
            self.release();
        }
    }

    fn release(&mut self) {
        self.incoming = None;
        if let (Some(connection), Some(kept)) = (self.connection.take(), self.kept.take()) {
            kept.pool.give_back(&kept.origin, connection, kept.max_age_ms);
        }
    }
}

impl ByteSource for ResponseBody {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        loop {
            let Some(incoming) = &mut self.incoming else { return Poll::Ready(None) };
            match http_body::Body::poll_frame(Pin::new(incoming), cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(frame))) => {
                    self.release_if_complete();
                    if let Ok(data) = frame.into_data() {
                        return Poll::Ready(Some(Ok(data)));
                    }
                }
                Poll::Ready(Some(Err(err))) => {
                    self.incoming = None;
                    self.connection = None;
                    return Poll::Ready(Some(Err(describe(&err, true))));
                }
                Poll::Ready(None) => {
                    self.release();
                    return Poll::Ready(None);
                }
            }
        }
    }
}

/// A transport failure in Node's words. `in_body`: after the head.
fn describe(err: &hyper::Error, in_body: bool) -> Error {
    let mut source = err.source();
    while let Some(cause) = source {
        if let Some(own) = cause.downcast_ref::<Error>() {
            return own.clone();
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if let Some(own) = io.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
                return own.clone();
            }
            if io.raw_os_error().is_some() {
                return Error::syscall(if err.is_body_write_aborted() { "write" } else { "read" }, io);
            }
        }
        source = cause.source();
    }
    if err.is_parse() {
        return if err.to_string().contains("too large") {
            Error::coded("HPE_HEADER_OVERFLOW", "Parse Error: Header overflow")
        } else {
            Error::coded("HPE_INVALID_CONSTANT", format!("Parse Error: {err}"))
        };
    }
    if in_body { Error::coded("ECONNRESET", "aborted") } else { hang_up() }
}
