//! A scriptable stand-in for a provider.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;

use bytes::Bytes;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use super::Gate;

/// A request as it arrived.
#[derive(Clone, Debug)]
pub struct Received {
    pub method: String,
    /// The request target as written.
    pub path: String,
    /// In order, names as written.
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// Which connection it came on, counted from 0.
    pub connection: usize,
}

impl Received {
    /// The first value of a header, whatever its case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        teamrouter::js::parse_bytes(&self.body).expect("a JSON request body")
    }
}

#[derive(Clone)]
enum Step {
    /// These bytes exactly.
    Raw(Bytes),
    /// One chunk of a chunked body.
    Chunk(Bytes),
    /// Wait for the test.
    Wait(Gate),
    Sleep(u64),
    /// Say nothing until the client leaves.
    Stall,
    /// Close with a TCP reset.
    Reset,
    /// Close.
    Close,
}

/// What to answer: a sequence of steps. Without an explicit close the connection is kept.
#[derive(Clone, Default)]
pub struct Reply {
    steps: Vec<Step>,
}

impl Reply {
    fn head(status: u16, headers: &[(&str, &str)], framing: &str) -> Bytes {
        let mut head = format!("HTTP/1.1 {status} Status\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(framing);
        head.push_str("\r\n");
        head.into()
    }

    /// A whole answer with a content-length.
    pub fn full(status: u16, headers: &[(&str, &str)], body: impl Into<Bytes>) -> Self {
        let body = body.into();
        let head = Self::head(status, headers, &format!("content-length: {}\r\n", body.len()));
        Self { steps: vec![Step::Raw(head), Step::Raw(body)] }
    }

    pub fn json(status: u16, body: &Value) -> Self {
        Self::json_with(status, &[], body)
    }

    /// JSON with further headers, such as quota ones.
    pub fn json_with(status: u16, headers: &[(&str, &str)], body: &Value) -> Self {
        let mut all = vec![("content-type", "application/json")];
        all.extend_from_slice(headers);
        Self::full(status, &all, teamrouter::js::stringify(body))
    }

    /// The head of a chunked answer; add `chunk`s and finish with `end`, `stall`, `reset` or `close`.
    pub fn chunked(status: u16, headers: &[(&str, &str)]) -> Self {
        Self { steps: vec![Step::Raw(Self::head(status, headers, "transfer-encoding: chunked\r\n"))] }
    }

    /// The head of an event stream.
    pub fn sse() -> Self {
        Self::chunked(200, &[("content-type", "text/event-stream")])
    }

    /// Bytes sent as they are, head included.
    pub fn raw(bytes: impl Into<Bytes>) -> Self {
        Self { steps: vec![Step::Raw(bytes.into())] }
    }

    /// Never answer.
    pub fn hang() -> Self {
        Self::default().stall()
    }

    fn with(mut self, step: Step) -> Self {
        self.steps.push(step);
        self
    }

    pub fn chunk(self, data: impl Into<Bytes>) -> Self {
        self.with(Step::Chunk(data.into()))
    }

    /// `event: <type>` with `data` as JSON, the way both providers write their streams.
    pub fn event(self, data: &Value) -> Self {
        let kind = data["type"].as_str().unwrap_or("message");
        self.chunk(format!("event: {kind}\ndata: {}\n\n", teamrouter::js::stringify(data)))
    }

    /// Hold here until the gate opens.
    pub fn wait(self, gate: &Gate) -> Self {
        self.with(Step::Wait(gate.clone()))
    }

    pub fn sleep(self, ms: u64) -> Self {
        self.with(Step::Sleep(ms))
    }

    /// The last chunk of a chunked answer.
    pub fn end(self) -> Self {
        self.with(Step::Raw(Bytes::from_static(b"0\r\n\r\n")))
    }

    pub fn stall(self) -> Self {
        self.with(Step::Stall)
    }

    pub fn reset(self) -> Self {
        self.with(Step::Reset)
    }

    pub fn close(self) -> Self {
        self.with(Step::Close)
    }

    /// `chunk` with raw bytes between chunks, or a broken frame.
    pub fn then_raw(self, bytes: impl Into<Bytes>) -> Self {
        self.with(Step::Raw(bytes.into()))
    }
}

struct State {
    requests: RefCell<Vec<Received>>,
    connections: Cell<usize>,
    open: Cell<usize>,
    server_names: RefCell<Vec<Option<String>>>,
    changed: Notify,
}

/// A server on a loopback port of its own. It stops when dropped.
pub struct FakeUpstream {
    pub port: u16,
    scheme: &'static str,
    state: Rc<State>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Script = Rc<dyn Fn(&Received) -> Reply>;

impl FakeUpstream {
    /// `script` gives the answer to each request.
    pub async fn start(script: impl Fn(&Received) -> Reply + 'static) -> Self {
        Self::launch(Rc::new(script), None).await
    }

    /// The same over TLS, for the certificate and key given as PEM.
    pub async fn start_tls(cert: &str, key: &str, script: impl Fn(&Received) -> Reply + 'static) -> Self {
        let config = teamrouter::transport::tls::server_config(cert, key, &["http/1.1"]).expect("a server certificate");
        Self::launch(Rc::new(script), Some(config)).await
    }

    async fn launch(script: Script, tls: Option<std::sync::Arc<rustls::ServerConfig>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback port");
        let port = listener.local_addr().expect("a bound address").port();
        let state = Rc::new(State {
            requests: RefCell::default(),
            connections: Cell::new(0),
            open: Cell::new(0),
            server_names: RefCell::default(),
            changed: Notify::new(),
        });
        let shared = state.clone();
        let scheme = if tls.is_some() { "https" } else { "http" };
        let task = tokio::task::spawn_local(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let _ = stream.set_nodelay(true);
                let id = shared.connections.replace(shared.connections.get() + 1);
                shared.open.set(shared.open.get() + 1);
                let (state, script, tls) = (shared.clone(), script.clone(), tls.clone());
                connections.spawn_local(async move {
                    match tls {
                        None => serve(stream, &state, &script, id).await,
                        Some(config) => {
                            if let Ok(accepted) = teamrouter::transport::tls::accept(Box::new(stream), config).await {
                                state.server_names.borrow_mut().push(accepted.server_name);
                                serve(TlsStream(accepted.io), &state, &script, id).await;
                            }
                        }
                    }
                    state.open.set(state.open.get() - 1);
                    state.changed.notify_waiters();
                });
            }
        });
        Self { port, scheme, state, task }
    }

    /// `http://127.0.0.1:<port>`; for TLS the name is `localhost`.
    pub fn url(&self) -> String {
        let host = if self.scheme == "https" { "localhost" } else { "127.0.0.1" };
        format!("{}://{host}:{}", self.scheme, self.port)
    }

    pub fn requests(&self) -> Vec<Received> {
        self.state.requests.borrow().clone()
    }

    /// Connections accepted so far.
    pub fn connections(&self) -> usize {
        self.state.connections.get()
    }

    /// The name each TLS client asked for (SNI).
    pub fn server_names(&self) -> Vec<Option<String>> {
        self.state.server_names.borrow().clone()
    }

    /// Connections open now.
    pub fn open_connections(&self) -> usize {
        self.state.open.get()
    }

    async fn until(&self, what: &str, condition: impl Fn(&State) -> bool) {
        super::within(what, async {
            loop {
                let changed = self.state.changed.notified();
                if condition(&self.state) {
                    return;
                }
                changed.await;
            }
        })
        .await;
    }

    /// Wait until `n` requests have arrived in all.
    pub async fn received(&self, n: usize) {
        self.until("requests at the fake upstream", |s| s.requests.borrow().len() >= n).await;
    }

    /// Wait until every connection is closed.
    pub async fn all_closed(&self) {
        self.until("connections of the fake upstream to close", |s| s.open.get() == 0).await;
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin {
    fn reset(&self) {}
}
impl Stream for TcpStream {
    fn reset(&self) {
        let _ = self.set_zero_linger();
    }
}

struct TlsStream(teamrouter::transport::BoxIo);

impl AsyncRead for TlsStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl Stream for TlsStream {}

async fn serve(mut stream: impl Stream, state: &State, script: &Script, connection: usize) {
    let mut buf = Vec::new();
    while let Some(request) = read_request(&mut stream, &mut buf, connection).await {
        state.requests.borrow_mut().push(request.clone());
        state.changed.notify_waiters();
        let reply = script(&request);
        for step in reply.steps {
            let done = perform(&mut stream, step);
            if !done.await {
                return;
            }
        }
    }
}

/// `false` when the connection is over.
async fn perform(stream: &mut impl Stream, step: Step) -> bool {
    match step {
        Step::Raw(bytes) => stream.write_all(&bytes).await.is_ok() && stream.flush().await.is_ok(),
        Step::Chunk(data) => {
            let mut frame = format!("{:x}\r\n", data.len()).into_bytes();
            frame.extend_from_slice(&data);
            frame.extend_from_slice(b"\r\n");
            stream.write_all(&frame).await.is_ok() && stream.flush().await.is_ok()
        }
        Step::Wait(gate) => until_gone(stream, gate.opened()).await,
        Step::Sleep(ms) => until_gone(stream, tokio::time::sleep(std::time::Duration::from_millis(ms))).await,
        Step::Stall => until_gone(stream, std::future::pending()).await,
        Step::Reset => {
            stream.reset();
            false
        }
        Step::Close => {
            let _ = stream.shutdown().await;
            false
        }
    }
}

/// Wait for `future`, but not past the client: `false` when it hung up first.
async fn until_gone(stream: &mut impl Stream, future: impl Future<Output = ()>) -> bool {
    let mut scratch = [0; 1024];
    tokio::pin!(future);
    loop {
        tokio::select! {
            () = &mut future => return true,
            read = stream.read(&mut scratch) => if !matches!(read, Ok(n) if n > 0) { return false },
        }
    }
}

async fn read_request(stream: &mut impl Stream, buf: &mut Vec<u8>, connection: usize) -> Option<Received> {
    let head_end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if !fill(stream, buf).await {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    buf.drain(..head_end + 4);
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let (method, path) = (request_line.next()?.to_string(), request_line.next()?.to_string());
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.to_string(), v.trim().to_string())).collect();
    let mut request = Received { method, path, headers, body: Bytes::new(), connection };
    if request.header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        request.body = read_chunked(stream, buf).await?.into();
    } else if let Some(length) = request.header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        while buf.len() < length {
            if !fill(stream, buf).await {
                return None;
            }
        }
        request.body = buf.drain(..length).collect::<Vec<u8>>().into();
    }
    Some(request)
}

async fn read_chunked(stream: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = loop {
            if let Some(at) = buf.windows(2).position(|w| w == b"\r\n") {
                break at;
            }
            if !fill(stream, buf).await {
                return None;
            }
        };
        let size = usize::from_str_radix(String::from_utf8_lossy(&buf[..line_end]).trim(), 16).ok()?;
        while buf.len() < line_end + 2 + size + 2 {
            if !fill(stream, buf).await {
                return None;
            }
        }
        body.extend_from_slice(&buf[line_end + 2..line_end + 2 + size]);
        buf.drain(..line_end + 2 + size + 2);
        if size == 0 {
            return Some(body);
        }
    }
}

/// Read more; `false` at the end of the stream.
pub(super) async fn fill(stream: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> bool {
    matches!(stream.read_buf(buf).await, Ok(n) if n > 0)
}
