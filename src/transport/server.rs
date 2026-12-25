//! The HTTP server: what `node:http` and `node:http2` are to the sample.
//!
//! hyper drives each connection; a handler sees Node's shapes. Its future runs as a task of its own, so it goes
//! on after the client has left, as an async listener does in Node, and finds out through `Response`:
//! `client_gone()`, `closed()`, a `write` that returns `false`.
//!
//! Upgrades and CONNECT requests are taken away from hyper: the handler gets the raw `Socket` and writes the
//! status line itself.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use futures_util::future::LocalBoxFuture;
use http::{HeaderMap, HeaderValue, StatusCode, Version};
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};

use super::body::{BodyQueue, ByteSource, ByteStream, OutgoingBody, QueueBody};
use super::framing::{Followed, Receiving};
use super::headers::Headers;
use super::io::{BoxIo, ListenerInfo, Socket, SocketInfo};
use crate::abort::{AbortController, AbortSignal};
use crate::clock;
use crate::crash_log::contained;
use crate::error::{Error, Result, errno_code};
use crate::js::date;

/// The head of a request larger than this is refused with 431 (Node's `--max-http-header-size`).
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 256;
/// Bytes hyper may hold per direction of a connection; the sample's default would be some 400 KiB.
const MAX_BUFFER: usize = 64 * 1024;
/// How long a destroyed connection may take to flush what was written before the destroy.
const DESTROY_FLUSH_MS: f64 = 100.0;
/// How long, after the last answer on a connection, unread request bytes are discarded before the close. A close
/// with unread bytes makes the kernel reset the connection, and the client may lose the answer.
const LINGER_MS: f64 = 500.0;
/// How long a client may take to send a whole request, and how long its head alone: Node's `requestTimeout` and
/// `headersTimeout`. Node looks every 30 seconds, so it lets a request run over by as much, and so do we.
const REQUEST_TIMEOUT_MS: f64 = 300_000.0 + TIMEOUT_CHECK_MS;
const HEADERS_TIMEOUT_MS: f64 = 60_000.0 + TIMEOUT_CHECK_MS;
const TIMEOUT_CHECK_MS: f64 = 30_000.0;
/// How soon to look again at a request that is late through no fault of its client.
const TIMEOUT_RECHECK_MS: f64 = 1_000.0;

/// A received request: the sample's `req`.
pub struct Request {
    pub method: String,
    /// `req.url` as the client wrote it: a path, or an absolute URL in a forward-proxy request, or `host:port` in
    /// a CONNECT. Handlers rewrite it, as the sample does.
    pub url: String,
    pub headers: Headers,
    /// The h2 `:authority`. Pseudo-headers are not in `headers`.
    pub authority: Option<String>,
    /// 1 or 2.
    pub http_version_major: u8,
    pub socket: SocketInfo,
    /// The client key this request authenticated with (`req.tcClient`).
    pub tc_client: Option<String>,
    pub body: ByteStream,
    conn: Option<Rc<ConnShared>>,
}

impl Request {
    /// A request without a connection, for tests of code that takes one.
    pub fn detached(method: &str, url: &str, headers: Headers, body: ByteStream) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers,
            authority: None,
            http_version_major: 1,
            socket: SocketInfo { remote_address: Some("127.0.0.1".into()), ..SocketInfo::default() },
            tc_client: None,
            body,
            conn: None,
        }
    }

    /// `req.destroy()`: cut the connection. An HTTP/2 connection carries other requests too, and loses only this one's
    /// stream, which is reset when the request is dropped with its body unread.
    pub fn destroy(&self) {
        if let Some(conn) = self.conn.as_ref().filter(|_| self.http_version_major < 2) {
            conn.destroy();
        }
    }

    /// Read the body whole.
    pub async fn read_body(&mut self) -> Result<Bytes> {
        std::mem::replace(&mut self.body, ByteStream::empty()).bytes().await
    }
}

/// A connection the client asked to switch away from HTTP: `(req, socket, head)`.
pub struct Handshake {
    pub request: Request,
    pub socket: Socket,
}

/// What a server does with what it receives.
pub trait Handler {
    /// `'request'`.
    fn request(self: Rc<Self>, req: Request, res: Response) -> LocalBoxFuture<'static, ()>;

    /// Whether there is an `'upgrade'` listener; without one an upgrade request is an ordinary request.
    fn takes_upgrades(&self) -> bool {
        false
    }

    /// `'upgrade'`.
    fn upgrade(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        Box::pin(handshake.socket.refuse("400 Bad Request"))
    }

    /// `'connect'`. Without a listener Node closes the connection.
    fn connect(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        drop(handshake);
        Box::pin(async {})
    }
}

/// A `Handler` for requests only, from a closure.
pub struct HandlerFn<F>(pub F);

impl<F, Fut> Handler for HandlerFn<F>
where
    F: Fn(Request, Response) -> Fut,
    Fut: Future<Output = ()> + 'static,
{
    fn request(self: Rc<Self>, req: Request, res: Response) -> LocalBoxFuture<'static, ()> {
        Box::pin((self.0)(req, res))
    }
}

struct Head {
    status: u16,
    headers: Headers,
}

struct ResponseState {
    /// Headers set before the head is written (`res.setHeader`).
    pending: RefCell<Headers>,
    /// Written, not yet handed to the connection (see `write_head`).
    written: RefCell<Option<Head>>,
    head: RefCell<Option<oneshot::Sender<Head>>>,
    status: Cell<u16>,
    headers_sent: Cell<bool>,
    ended: Cell<bool>,
    destroyed: Cell<bool>,
    queue: Rc<BodyQueue>,
    conn: Option<Rc<ConnShared>>,
    http2: bool,
}

/// The answer to a request: the sample's `res`. Clones share the one answer.
///
/// Dropping every clone without `end` cuts the connection, so a handler that fails half-way never leaves a client
/// waiting.
#[derive(Clone)]
pub struct Response(Rc<ResponseState>);

impl Response {
    /// Returns the answer's head receiver too.
    fn new(conn: Option<Rc<ConnShared>>, http2: bool) -> (Self, oneshot::Receiver<Head>) {
        let (tx, rx) = oneshot::channel();
        let state = ResponseState {
            pending: RefCell::default(),
            written: RefCell::new(None),
            head: RefCell::new(Some(tx)),
            status: Cell::new(200),
            headers_sent: Cell::new(false),
            ended: Cell::new(false),
            destroyed: Cell::new(false),
            queue: BodyQueue::new(),
            conn,
            http2,
        };
        (Self(Rc::new(state)), rx)
    }

    /// A response without a connection, and the other end of it; for tests of code that takes one.
    pub fn detached() -> (Self, DetachedResponse) {
        let (response, head) = Self::new(None, false);
        let body = QueueBody::new(response.0.queue.clone());
        (response, DetachedResponse { head, body: Some(OutgoingBody::Queue(body)) })
    }

    /// `res.setHeader(name, value)`.
    pub fn set_header(&self, name: &str, value: impl Into<String>) {
        self.0.pending.borrow_mut().set(name, value);
    }

    /// `res.headersSent`.
    pub fn headers_sent(&self) -> bool {
        self.0.headers_sent.get()
    }

    /// `res.writableEnded`.
    pub fn writable_ended(&self) -> bool {
        self.0.ended.get()
    }

    /// `res.statusCode`.
    pub fn status_code(&self) -> u16 {
        self.0.status.get()
    }

    /// The client left, or the answer was destroyed, before it was sent whole (`clientGone(res)`).
    pub fn client_gone(&self) -> bool {
        self.0.destroyed.get() || self.0.queue.aborted.get()
    }

    /// `res.writeHead(status, headers)`. Headers set before are merged in, these win. A second head is ignored
    /// (the sample guards every one with `headersSent`; Node would throw).
    ///
    /// As in Node, an HTTP/1 head leaves with the first bytes of the body or with `end`: an answer destroyed
    /// before that reaches the client as a closed connection, which it retries, not as a broken 200. HTTP/2 sends
    /// it at once.
    pub fn write_head(&self, status: u16, headers: impl Into<Headers>) {
        if self.0.headers_sent.replace(true) {
            return;
        }
        self.0.status.set(status);
        let mut merged = self.0.pending.take();
        for (name, values) in headers.into().entries() {
            merged.set_all(name, values.to_vec());
        }
        *self.0.written.borrow_mut() = Some(Head { status, headers: merged });
        if self.0.http2 {
            self.flush_headers();
        }
    }

    /// `res.flushHeaders()`.
    pub fn flush_headers(&self) {
        self.write_head(self.0.status.get(), Headers::new());
        if let Some(head) = self.0.written.borrow_mut().take()
            && let Some(tx) = self.0.head.borrow_mut().take()
        {
            let _ = tx.send(head);
        }
    }

    /// `res.write(chunk)`, and wait for `'drain'` when the client is slower. `false` when the client is gone.
    pub async fn write(&self, chunk: impl Into<Bytes>) -> bool {
        self.push(chunk.into());
        self.0.queue.drained().await;
        !self.client_gone()
    }

    /// `res.write(chunk)` without waiting.
    pub fn push(&self, chunk: Bytes) {
        if self.0.ended.get() {
            return;
        }
        self.flush_headers();
        self.0.queue.push(chunk);
    }

    /// Wait for `'drain'`, when what was pushed is more than the client has taken, or for the end of the answer.
    pub async fn drained(&self) {
        self.0.queue.drained().await;
    }

    /// `res.end()`.
    pub fn end(&self) {
        if self.0.ended.replace(true) {
            return;
        }
        if !self.0.headers_sent.get() && !self.0.http2 {
            // Node knows the length here, and only here.
            self.set_header("content-length", "0");
        }
        self.flush_headers();
        self.0.queue.finish(false);
    }

    /// `res.end(body)`.
    pub fn end_with(&self, body: impl Into<Bytes>) {
        if !self.0.ended.get() {
            self.push(body.into());
            self.end();
        }
    }

    /// `res.writeHead(status, { 'Content-Type': 'application/json' }); res.end(JSON.stringify(body))`.
    pub fn send_json(&self, status: u16, body: &serde_json::Value) {
        self.write_head(status, [("content-type", "application/json")]);
        self.end_with(crate::js::stringify(body));
    }

    /// `res.destroy()`: cut the connection, leaving the answer visibly unfinished.
    pub fn destroy(&self) {
        if self.0.queue.closed.get() || self.0.destroyed.replace(true) {
            return;
        }
        // Without a head the connection just closes.
        drop(self.0.head.borrow_mut().take());
        self.0.queue.finish(true);
        if let Some(conn) = self.0.conn.as_ref().filter(|_| !self.0.http2) {
            conn.destroy();
        }
    }

    /// A signal that aborts with `reason` when the client goes away before the answer is complete, and not when the
    /// answer ends or is destroyed on this side. Whatever a handler waits on takes it, so that a departed client
    /// keeps neither a timer nor an upstream connection alive.
    pub fn departure_signal(&self, reason: Error) -> AbortSignal {
        let controller = AbortController::new();
        let signal = controller.signal();
        // Holds the queue and not the response, whose last clone has to be the handler's.
        let queue = self.0.queue.clone();
        tokio::task::spawn_local(async move {
            queue.wait_closed().await;
            if queue.departed() {
                controller.abort_with(reason);
            }
        });
        signal
    }

    /// `'close'`: resolves once the answer was sent whole or the client is gone.
    pub async fn closed(&self) {
        self.0.queue.wait_closed().await;
    }
}

impl Drop for ResponseState {
    fn drop(&mut self) {
        if !self.ended.get() && !self.destroyed.get() {
            self.queue.finish(true);
        }
    }
}

/// The client's end of `Response::detached`.
pub struct DetachedResponse {
    head: oneshot::Receiver<Head>,
    body: Option<OutgoingBody>,
}

impl DetachedResponse {
    /// The status and headers, once written.
    pub async fn head(&mut self) -> Option<(u16, Headers)> {
        (&mut self.head).await.ok().map(|h| (h.status, h.headers))
    }

    /// The body until its end; an answer that was destroyed gives an error.
    pub async fn body(&mut self) -> Result<Bytes> {
        let mut all = Vec::new();
        while let Some(chunk) = self.next().await {
            all.extend_from_slice(&chunk?);
        }
        Ok(all.into())
    }

    pub async fn next(&mut self) -> Option<Result<Bytes>> {
        let body = self.body.as_mut()?;
        let frame = poll_fn(|cx| http_body::Body::poll_frame(Pin::new(&mut *body), cx)).await;
        if frame.is_none() {
            self.body = None;
        }
        frame.map(|f| f.map(|f| f.into_data().unwrap_or_default()))
    }

    /// The client goes away.
    pub fn disconnect(&mut self) {
        self.body = None;
    }
}

/// A connection as its requests, its responses and its server see it.
struct ConnShared {
    waker: RefCell<Option<Waker>>,
    graceful: Cell<bool>,
    destroy: Cell<bool>,
    abort: Cell<bool>,
    /// The current request's body has not been read to its end.
    unread: Cell<bool>,
    /// The body of the current request cannot be decoded.
    malformed: Cell<bool>,
    /// Set while a handler waits for more of the current request's body; each request has its own.
    awaited: RefCell<Rc<Cell<bool>>>,
    /// The answer to the current request: whether its head was handed over, and what tells when it is over.
    answer_begun: Cell<bool>,
    answer: RefCell<Option<Rc<BodyQueue>>>,
    /// The request is waiting for its connection.
    handover: RefCell<Option<(Request, HandshakeKind)>>,
}

#[derive(Clone, Copy)]
enum HandshakeKind {
    Upgrade,
    Connect,
}

impl ConnShared {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            waker: RefCell::new(None),
            graceful: Cell::new(false),
            destroy: Cell::new(false),
            abort: Cell::new(false),
            unread: Cell::new(false),
            malformed: Cell::new(false),
            awaited: RefCell::default(),
            answer_begun: Cell::new(false),
            answer: RefCell::new(None),
            handover: RefCell::new(None),
        })
    }

    /// An answer is still on its way out.
    fn answering(&self) -> bool {
        self.answer.borrow().as_ref().is_some_and(|answer| !answer.closed.get())
    }

    fn signal(&self, flag: &Cell<bool>) {
        flag.set(true);
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }

    fn destroy(&self) {
        self.signal(&self.destroy);
    }
}

/// How long a connection may sit without a request, and what else a server tunes.
#[derive(Clone, Copy, Debug)]
pub struct ServerOptions {
    /// `server.keepAliveTimeout`, advertised in `Keep-Alive`. Also the limit for receiving a request's head.
    pub keep_alive_timeout_ms: f64,
}

impl Default for ServerOptions {
    fn default() -> Self {
        // Node's own 5 seconds.
        Self { keep_alive_timeout_ms: 5_000.0 }
    }
}

/// The protocol of a connection handed to `Server::serve`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Http1,
    Http2,
}

struct ServerShared {
    handler: Rc<dyn Handler>,
    options: ServerOptions,
    listener: Rc<ListenerInfo>,
    address: Cell<Option<SocketAddr>>,
    connections: RefCell<HashMap<u64, Rc<ConnShared>>>,
    next_id: Cell<u64>,
    closing: Cell<bool>,
    accepting: RefCell<Option<tokio::task::AbortHandle>>,
    changed: Notify,
}

/// A listening server; clones share it. It keeps running when the handles are dropped, until `close`.
#[derive(Clone)]
pub struct Server(Rc<ServerShared>);

impl Server {
    pub fn new(handler: Rc<dyn Handler>, options: ServerOptions) -> Self {
        Self(Rc::new(ServerShared {
            handler,
            options,
            listener: Rc::default(),
            address: Cell::new(None),
            connections: RefCell::default(),
            next_id: Cell::new(0),
            closing: Cell::new(false),
            accepting: RefCell::new(None),
            changed: Notify::new(),
        }))
    }

    /// A server from a closure, `http.createServer((req, res) => …)`.
    pub fn from_fn<F, Fut>(f: F) -> Self
    where
        F: Fn(Request, Response) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        Self::new(Rc::new(HandlerFn(f)), ServerOptions::default())
    }

    /// `server.listen(port, host)`. The error is Node's: `listen EADDRINUSE: address already in use 127.0.0.1:80`.
    pub async fn listen(&self, port: u16, host: &str) -> Result<SocketAddr> {
        let failed = |err: &std::io::Error| {
            let code = errno_code(err);
            let text = if code == "EADDRINUSE" { "address already in use" } else { "cannot listen on" };
            Error::coded(code, format!("listen {code}: {text} {host}:{port}"))
        };
        let ip = *super::net::lookup(host).await?.first().ok_or_else(|| super::net::lookup_error(host, "ENOTFOUND"))?;
        let listener = TcpListener::bind((ip, port)).await.map_err(|e| failed(&e))?;
        let address = listener.local_addr().map_err(|e| failed(&e))?;
        self.0.address.set(Some(address));
        self.0.listener.port.set(address.port());
        let server = self.clone();
        let task = tokio::task::spawn_local(async move { server.accept(listener).await });
        self.0.accepting.replace(Some(task.abort_handle()));
        Ok(address)
    }

    async fn accept(self, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let info = SocketInfo::of(&stream, Some(self.0.listener.clone()));
                    self.serve(Box::new(stream), info, Protocol::Http1);
                }
                // Out of descriptors, or a connection that died in the queue: neither ends the server.
                Err(err) => {
                    if !matches!(errno_code(&err), "ECONNABORTED" | "EINTR") {
                        crate::console_error!("[TeamRouter] Server error: accept {}", errno_code(&err));
                        clock::sleep(100.0).await;
                    }
                }
            }
        }
    }

    /// `server.address()`.
    pub fn address(&self) -> Option<SocketAddr> {
        self.0.address.get()
    }

    /// The port it listens on, 0 before `listen`.
    pub fn port(&self) -> u16 {
        self.0.listener.port.get()
    }

    /// What connections of this server show as `socket.server`.
    pub fn info(&self) -> Rc<ListenerInfo> {
        self.0.listener.clone()
    }

    /// Serve an open connection: `server.emit('connection', socket)`.
    pub fn serve(&self, io: BoxIo, info: SocketInfo, protocol: Protocol) {
        tokio::task::spawn_local(contained(self.serving(io, info, protocol)));
    }

    /// `serve` in the caller's task: resolves when the connection is over, and cuts it when dropped.
    pub fn serving(&self, io: BoxIo, info: SocketInfo, protocol: Protocol) -> impl Future<Output = ()> + 'static {
        let conn = ConnShared::new();
        conn.graceful.set(self.0.closing.get());
        let id = self.0.next_id.get();
        self.0.next_id.set(id + 1);
        self.0.connections.borrow_mut().insert(id, conn.clone());
        let shared = self.0.clone();
        let registered = Registered { server: shared.clone(), id };
        async move {
            let _registered = registered;
            let service = Service { server: shared.clone(), conn: conn.clone(), info, protocol };
            match protocol {
                Protocol::Http1 => drive_http1(io, service, &shared, &conn).await,
                Protocol::Http2 => drive_http2(io, service, &conn).await,
            }
        }
    }

    /// `server.close()` and `closeIdleConnections()`: no new connections, idle ones are closed, busy ones after
    /// the answer they are on.
    pub fn close(&self) {
        self.0.closing.set(true);
        if let Some(accepting) = self.0.accepting.borrow_mut().take() {
            accepting.abort();
        }
        for conn in self.0.connections.borrow().values() {
            conn.signal(&conn.graceful);
        }
        self.0.changed.notify_waiters();
    }

    /// `server.closeAllConnections()`: cut them where they are.
    pub fn close_all_connections(&self) {
        for conn in self.0.connections.borrow().values() {
            conn.signal(&conn.abort);
        }
    }

    pub fn connection_count(&self) -> usize {
        self.0.connections.borrow().len()
    }

    /// `'close'`: resolves once `close` was called and the last connection is gone.
    pub async fn closed(&self) {
        loop {
            let changed = self.0.changed.notified();
            if self.0.closing.get() && self.connection_count() == 0 {
                return;
            }
            changed.await;
        }
    }
}

struct Registered {
    server: Rc<ServerShared>,
    id: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.server.connections.borrow_mut().remove(&self.id);
        self.server.changed.notify_waiters();
    }
}

enum Outcome {
    /// hyper is done with the connection.
    Finished,
    /// The connection now belongs to a handshake.
    HandedOver,
    /// The client's request cannot be served: to be told so with this status line, when nothing was answered yet.
    Refused(&'static str),
    /// Cut.
    Destroyed,
}

/// Drive a connection until it is over, watching for what the rest of the server asks of it.
async fn drive<C>(
    conn: &mut C,
    shared: &ConnShared,
    mut overdue: Overdue,
    mut poll: impl FnMut(&mut C, &mut Context<'_>) -> Poll<()>,
    mut graceful: impl FnMut(&mut C),
) -> Outcome {
    let mut shutting_down = false;
    let mut deadline: Option<Pin<Box<tokio::time::Sleep>>> = None;
    poll_fn(|cx| {
        *shared.waker.borrow_mut() = Some(cx.waker().clone());
        if shared.abort.get() {
            return Poll::Ready(Outcome::Destroyed);
        }
        if shared.malformed.get() {
            return Poll::Ready(Outcome::Refused("400 Bad Request"));
        }
        if shared.graceful.get() && !shutting_down {
            shutting_down = true;
            graceful(conn);
        }
        let finished = poll(conn, cx).is_ready();
        if shared.handover.borrow().is_some() {
            return Poll::Ready(Outcome::HandedOver);
        }
        if finished {
            return Poll::Ready(Outcome::Finished);
        }
        if shared.destroy.get() {
            let sleep = deadline.get_or_insert_with(|| Box::pin(tokio::time::sleep(clock::duration(DESTROY_FLUSH_MS))));
            if sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Outcome::Destroyed);
            }
        }
        if overdue.poll(shared, cx) {
            return Poll::Ready(Outcome::Refused("408 Request Timeout"));
        }
        Poll::Pending
    })
    .await
}

/// Watches for a request that takes the client too long to send. Not armed for HTTP/2, as in Node.
#[derive(Default)]
struct Overdue {
    receiving: Option<Rc<Receiving>>,
    timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Overdue {
    fn poll(&mut self, shared: &ConnShared, cx: &mut Context<'_>) -> bool {
        let Some(receiving) = &self.receiving else { return false };
        loop {
            let Some(since) = receiving.since.get() else {
                self.timer = None;
                return false;
            };
            let in_body = receiving.head_complete.get();
            let limit = since + clock::duration(if in_body { REQUEST_TIMEOUT_MS } else { HEADERS_TIMEOUT_MS });
            let now = tokio::time::Instant::now();
            let mut at = limit;
            if now >= limit {
                // It is the client that is waited for only while a handler wants more of the body, or when the next
                // request has begun after the last answer. An upload is not cut for an upstream that does not take it,
                // nor a long answer for what the client sent ahead, whose time begins after that answer.
                match in_body {
                    true if shared.awaited.borrow().get() => return true,
                    true => at = now + clock::duration(TIMEOUT_RECHECK_MS),
                    false if !shared.answering() => return true,
                    false => {
                        receiving.since.set(Some(now));
                        continue;
                    }
                }
            }
            let timer = self.timer.get_or_insert_with(|| Box::pin(tokio::time::sleep_until(at)));
            if timer.deadline() > at || timer.as_mut().poll(cx).is_ready() {
                timer.as_mut().reset(at);
                if timer.as_mut().poll(cx).is_ready() {
                    continue;
                }
            }
            return false;
        }
    }
}

async fn drive_http1(io: BoxIo, service: Service, server: &Rc<ServerShared>, shared: &Rc<ConnShared>) {
    let info = service.info.clone();
    let (io, receiving) = Followed::new(io, server.handler.takes_upgrades());
    let mut conn = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        // Runs from the end of the last answer, so it is the keep-alive timeout too. Node allows a second more
        // than it advertises.
        .header_read_timeout(clock::duration(server.options.keep_alive_timeout_ms + 1_000.0))
        .auto_date_header(false)
        .max_headers(MAX_HEADERS)
        .max_header_size(MAX_HEADER_BYTES)
        .max_buf_size(MAX_BUFFER)
        .serve_connection(TokioIo::new(io), service);
    let outcome = drive(
        &mut conn,
        shared,
        Overdue { receiving: Some(receiving.clone()), timer: None },
        |conn, cx| conn.poll_without_shutdown(cx).map(|_| ()),
        |conn| Pin::new(conn).graceful_shutdown(),
    )
    .await;
    match outcome {
        Outcome::Destroyed => {}
        Outcome::Finished => {
            let mut io = conn.into_parts().io.into_inner().into_inner();
            if io.shutdown().await.is_ok() && (shared.unread.get() || receiving.refused.get()) {
                linger(io).await;
            }
        }
        Outcome::Refused(status) => {
            let begun = receiving.head_complete.get() && shared.answer_begun.get();
            // The handler learns that its client is gone when hyper's half is dropped here.
            let mut io = conn.into_parts().io.into_inner().into_inner();
            if !begun {
                let answer = format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n");
                let answering = async { io.write_all(answer.as_bytes()).await.is_ok() && io.shutdown().await.is_ok() };
                if clock::with_timeout(LINGER_MS, answering).await == Some(true) {
                    linger(io).await;
                }
            }
        }
        Outcome::HandedOver => {
            // The head was read only after the previous answer was handed to the socket, so nothing of ours is
            // left in hyper's write buffer.
            let parts = conn.into_parts();
            let handover = shared.handover.borrow_mut().take();
            if let Some((request, kind)) = handover {
                let socket = Socket::new(parts.io.into_inner().into_inner(), parts.read_buf, info);
                let handler = server.handler.clone();
                let handshake = Handshake { request, socket };
                match kind {
                    HandshakeKind::Upgrade => handler.upgrade(handshake).await,
                    HandshakeKind::Connect => handler.connect(handshake).await,
                }
            }
        }
    }
}

/// Give a client that is still sending a moment to read the answer before the close.
async fn linger(mut io: BoxIo) {
    let mut scratch = [0; 4096];
    let discard = async { while matches!(io.read(&mut scratch).await, Ok(n) if n > 0) {} };
    clock::with_timeout(LINGER_MS, discard).await;
}

#[derive(Clone)]
struct LocalExecutor;

impl<F: Future + 'static> hyper::rt::Executor<F> for LocalExecutor {
    fn execute(&self, future: F) {
        tokio::task::spawn_local(async move {
            future.await;
        });
    }
}

async fn drive_http2(io: BoxIo, service: Service, shared: &Rc<ConnShared>) {
    let mut conn = hyper::server::conn::http2::Builder::new(LocalExecutor)
        .timer(TokioTimer::new())
        .auto_date_header(false)
        .max_header_list_size(MAX_HEADER_BYTES as u32)
        .max_send_buf_size(MAX_BUFFER)
        .serve_connection(TokioIo::new(io), service);
    drive(
        &mut conn,
        shared,
        Overdue::default(),
        |conn, cx| Pin::new(conn).poll(cx).map(|_| ()),
        |conn| Pin::new(conn).graceful_shutdown(),
    )
    .await;
}

struct Service {
    server: Rc<ServerShared>,
    conn: Rc<ConnShared>,
    info: SocketInfo,
    protocol: Protocol,
}

type HyperResponse = http::Response<OutgoingBody>;

/// Why hyper gets no response: it closes the connection (h1) or resets the stream (h2).
#[derive(Debug)]
struct NoResponse;

impl std::fmt::Display for NoResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("response destroyed")
    }
}

impl std::error::Error for NoResponse {}

impl hyper::service::Service<http::Request<Incoming>> for Service {
    type Response = HyperResponse;
    type Error = NoResponse;
    type Future = LocalBoxFuture<'static, Result<HyperResponse, NoResponse>>;

    fn call(&self, req: http::Request<Incoming>) -> Self::Future {
        let http2 = self.protocol == Protocol::Http2;
        let (parts, incoming) = req.into_parts();
        let headers = Headers::from_received(&parts.headers);
        let version = parts.version;
        if version == Version::HTTP_11 && !headers.contains("host") {
            return Box::pin(async { Ok(bare_response(StatusCode::BAD_REQUEST)) });
        }
        let has_connection_option =
            |option: &str| headers.get_or_empty("connection").split(',').any(|o| o.trim().eq_ignore_ascii_case(option));
        let keep_alive = match version {
            Version::HTTP_11 => !has_connection_option("close"),
            _ => has_connection_option("keep-alive"),
        };
        let kind = if parts.method == http::Method::CONNECT && !http2 {
            Some(HandshakeKind::Connect)
        } else if !http2
            && self.server.handler.takes_upgrades()
            && headers.contains("upgrade")
            && has_connection_option("upgrade")
        {
            Some(HandshakeKind::Upgrade)
        } else {
            None
        };
        self.conn.unread.set(!http_body::Body::is_end_stream(&incoming));
        self.conn.answer_begun.set(false);
        let awaited = Rc::new(Cell::new(false));
        self.conn.awaited.replace(awaited.clone());
        let head_request = parts.method == http::Method::HEAD;
        let request = Request {
            method: parts.method.as_str().to_string(),
            url: request_target(&parts.uri, http2),
            authority: if http2 { parts.uri.authority().map(|a| a.to_string()) } else { None },
            headers,
            http_version_major: if http2 { 2 } else { 1 },
            socket: self.info.clone(),
            tc_client: None,
            body: ByteStream::new(RequestBody { incoming: Some(incoming), conn: self.conn.clone(), awaited }),
            conn: Some(self.conn.clone()),
        };
        if let Some(kind) = kind {
            // `drive` picks this up as soon as this poll returns and takes the connection from hyper.
            *self.conn.handover.borrow_mut() = Some((request, kind));
            return Box::pin(std::future::pending());
        }

        let (response, head) = Response::new(Some(self.conn.clone()), http2);
        self.conn.answer.replace(Some(response.0.queue.clone()));
        let conn = self.conn.clone();
        let mut waiting = AwaitingHead { queue: Some(response.0.queue.clone()) };
        tokio::task::spawn_local(contained(self.server.handler.clone().request(request, response)));
        let server = self.server.clone();
        Box::pin(async move {
            let head = head.await.map_err(|_| NoResponse)?;
            let queue = waiting.queue.take().ok_or(NoResponse)?;
            conn.answer_begun.set(true);
            let framing = Framing {
                http2,
                keep_alive: keep_alive && !server.closing.get(),
                timeout_ms: server.options.keep_alive_timeout_ms,
            };
            let mut response = http::Response::new(if head_request {
                queue.close(false);
                OutgoingBody::Empty
            } else {
                OutgoingBody::Queue(QueueBody::new(queue))
            });
            *response.status_mut() = StatusCode::from_u16(head.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            // Where `STATUS_CODES` differs from the names hyper has.
            let reason: Option<&'static [u8]> = match (head.status, response.status().canonical_reason()) {
                (418, _) => Some(b"I'm a Teapot"),
                (509, _) => Some(b"Bandwidth Limit Exceeded"),
                (_, None) => Some(b"unknown"),
                _ => None,
            };
            if let Some(reason) = reason {
                response.extensions_mut().insert(hyper::ext::ReasonPhrase::from_static(reason));
            }
            *response.headers_mut() = framing.headers(head.headers);
            Ok(response)
        })
    }
}

/// Held while the head is awaited: hyper drops it when the client leaves first.
struct AwaitingHead {
    queue: Option<Rc<BodyQueue>>,
}

impl Drop for AwaitingHead {
    fn drop(&mut self) {
        if let Some(queue) = &self.queue {
            queue.close(true);
        }
    }
}

fn bare_response(status: StatusCode) -> HyperResponse {
    let mut response = http::Response::new(OutgoingBody::Empty);
    *response.status_mut() = status;
    response.headers_mut().insert(http::header::CONNECTION, HeaderValue::from_static("close"));
    response
}

/// `req.url`. h2 has no request line; Node gives the `:path`.
fn request_target(uri: &http::Uri, http2: bool) -> String {
    if http2 { uri.path_and_query().map_or_else(|| "/".into(), |p| p.as_str().into()) } else { uri.to_string() }
}

/// What Node adds to, and h2 forbids in, a response head.
struct Framing {
    http2: bool,
    keep_alive: bool,
    timeout_ms: f64,
}

impl Framing {
    fn headers(&self, headers: Headers) -> HeaderMap {
        let mut map = headers.to_map().unwrap_or_else(|err| {
            // Node throws from writeHead here; the values the program sets itself are all valid, and those relayed
            // came out of a parser.
            crate::console_error!("[TeamRouter] response header dropped: {}", err.message);
            HeaderMap::new()
        });
        if !map.contains_key("date") {
            // An HTTP date is plain ASCII.
            if let Ok(value) = HeaderValue::from_str(&date::utc_string(clock::now_ms())) {
                map.insert(http::header::DATE, value);
            }
        }
        if self.http2 {
            for name in ["connection", "keep-alive", "proxy-connection", "transfer-encoding", "upgrade"] {
                map.remove(name);
            }
        } else if !map.contains_key("connection") {
            if self.keep_alive {
                map.insert(http::header::CONNECTION, HeaderValue::from_static("keep-alive"));
                let seconds = (self.timeout_ms / 1000.0).floor() as u64;
                if seconds > 0
                    && let Ok(value) = HeaderValue::from_str(&format!("timeout={seconds}"))
                {
                    map.insert("keep-alive", value);
                }
            } else {
                map.insert(http::header::CONNECTION, HeaderValue::from_static("close"));
            }
        }
        map
    }
}

struct RequestBody {
    incoming: Option<Incoming>,
    conn: Rc<ConnShared>,
    awaited: Rc<Cell<bool>>,
}

impl ByteSource for RequestBody {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        loop {
            let Some(incoming) = &mut self.incoming else { return Poll::Ready(None) };
            let next = http_body::Body::poll_frame(Pin::new(incoming), cx);
            self.awaited.set(next.is_pending());
            match next {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        return Poll::Ready(Some(Ok(data)));
                    }
                }
                Poll::Ready(Some(Err(err))) => {
                    self.incoming = None;
                    if is_malformed(&err) {
                        self.conn.signal(&self.conn.malformed);
                    }
                    // What `for await (const chunk of req)` rejects with when the client cancels mid-body.
                    return Poll::Ready(Some(Err(Error::coded("ECONNRESET", "aborted"))));
                }
                Poll::Ready(None) => {
                    self.incoming = None;
                    self.conn.unread.set(false);
                    return Poll::Ready(None);
                }
            }
        }
    }
}

impl Drop for RequestBody {
    fn drop(&mut self) {
        self.awaited.set(false);
    }
}

/// Whether a body failed over what the client sent, not over its connection.
fn is_malformed(err: &hyper::Error) -> bool {
    let cause = std::error::Error::source(err).and_then(|cause| cause.downcast_ref::<std::io::Error>());
    cause.is_some_and(|io| matches!(io.kind(), std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData))
}
