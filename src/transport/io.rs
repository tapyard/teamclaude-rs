//! Byte streams under HTTP: plain TCP, TLS, and a connection taken over from the HTTP layer.

use std::cell::Cell;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// A duplex byte stream.
pub trait Io: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> Io for T {}

pub type BoxIo = Box<dyn Io>;

/// What the sample reads off a `net.Socket` beside its bytes. Stays the peer's own through TLS and MITM layers.
#[derive(Clone, Debug, Default)]
pub struct SocketInfo {
    /// `socket.remoteAddress`: an address without port or brackets.
    pub remote_address: Option<String>,
    pub remote_port: u16,
    pub local_address: Option<String>,
    pub local_port: u16,
    /// The listener that accepted the connection (`socket.server`), when one did.
    pub listener: Option<Rc<ListenerInfo>>,
}

/// The part of a listening server that a connection it accepted can ask about.
#[derive(Debug, Default)]
pub struct ListenerInfo {
    /// `server.address().port`.
    pub port: Cell<u16>,
    /// Test hook of forward_target.rs (`allowLoopbackForward`).
    pub loopback_forward_allowed: Cell<bool>,
}

impl SocketInfo {
    pub fn of(stream: &TcpStream, listener: Option<Rc<ListenerInfo>>) -> Self {
        let split = |addr: io::Result<SocketAddr>| match addr {
            Ok(addr) => (Some(addr.ip().to_string()), addr.port()),
            Err(_) => (None, 0),
        };
        let (remote_address, remote_port) = split(stream.peer_addr());
        let (local_address, local_port) = split(stream.local_addr());
        Self { remote_address, remote_port, local_address, local_port, listener }
    }
}

const HUNG_UP_BUFFER: usize = 64 * 1024;

/// A raw connection: what `'upgrade'` and `'connect'` listeners receive. Bytes read ahead of the hand-over
/// (Node's `head`) come first when reading. Dropping it is `socket.destroy()`.
pub struct Socket {
    io: BoxIo,
    head: Bytes,
    pub info: SocketInfo,
}

impl Socket {
    pub fn new(io: BoxIo, head: Bytes, info: SocketInfo) -> Self {
        Self { io, head, info }
    }

    /// A connected TCP stream.
    pub fn from_tcp(stream: TcpStream) -> Self {
        let info = SocketInfo::of(&stream, None);
        Self::new(Box::new(stream), Bytes::new(), info)
    }

    /// `socket.unshift(bytes)`.
    pub fn unshift(&mut self, bytes: Bytes) {
        self.head = if self.head.is_empty() { bytes } else { [bytes, self.head.clone()].concat().into() };
    }

    /// `socket.write(text)`, errors ignored: the callers write a last status line to a client that may be gone.
    pub async fn write_text(&mut self, text: &str) {
        let _ = self.io.write_all(text.as_bytes()).await;
        let _ = self.io.flush().await;
    }

    /// Answer with a bare status line and close: `HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n`.
    pub async fn refuse(self, status_line: &str) {
        self.end_with(&format!("HTTP/1.1 {status_line}\r\nConnection: close\r\n\r\n")).await;
    }

    /// Write a last text and close.
    pub async fn end_with(mut self, text: &str) {
        self.write_text(text).await;
        let _ = self.io.shutdown().await;
    }

    /// Resolves when the peer hangs up; for a wait during which nobody reads. What the peer sends meanwhile stays for
    /// the next read; past `HUNG_UP_BUFFER` of that no more is taken, and a hang-up goes unnoticed.
    pub async fn hung_up(&mut self) {
        let mut chunk = [0; 1024];
        while self.head.len() < HUNG_UP_BUFFER {
            match self.io.read(&mut chunk).await {
                Ok(n) if n > 0 => self.head = [&self.head[..], &chunk[..n]].concat().into(),
                _ => return,
            }
        }
        std::future::pending().await
    }
}

impl AsyncRead for Socket {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.head.is_empty() {
            return Pin::new(&mut self.io).poll_read(cx, buf);
        }
        let n = self.head.len().min(buf.remaining());
        buf.put_slice(&self.head[..n]);
        self.head.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Socket {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

/// How a `splice` treats the first side's end of stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstEnd {
    /// Drop both at once (the WebSocket relay, which reacts to `'end'`).
    Close,
    /// Pass it on as a half-close and keep relaying the answer (a CONNECT tunnel, whose client may finish its
    /// request and wait).
    HalfClose,
}

/// Relay bytes between two connections until the pair is done, then drop both: when the second side ends, when
/// either fails, when the first side ends (see `FirstEnd`), or, with `idle_ms`, when both are silent that long.
pub async fn splice(first: Socket, second: Socket, on_first_end: FirstEnd, idle_ms: Option<f64>) -> SpliceEnd {
    let activity = Cell::new(tokio::time::Instant::now());
    let (mut first_read, mut first_write) = tokio::io::split(first);
    let (mut second_read, mut second_write) = tokio::io::split(second);
    let idle = async {
        let Some(ms) = idle_ms else { return std::future::pending().await };
        let limit = crate::clock::duration(ms);
        loop {
            tokio::time::sleep_until(activity.get() + limit).await;
            if activity.get() + limit <= tokio::time::Instant::now() {
                return;
            }
        }
    };
    let forward = async {
        let clean = pump(&mut first_read, &mut second_write, &activity).await;
        if clean && on_first_end == FirstEnd::HalfClose {
            let _ = second_write.shutdown().await;
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        () = forward => SpliceEnd::First,
        _ = pump(&mut second_read, &mut first_write, &activity) => SpliceEnd::Second,
        () = idle => SpliceEnd::Idle,
    }
}

/// Which side ended a `splice`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpliceEnd {
    First,
    Second,
    Idle,
}

/// Copy until `from` ends (true) or either side fails (false).
async fn pump(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    activity: &Cell<tokio::time::Instant>,
) -> bool {
    let mut buf = vec![0; 16 * 1024];
    loop {
        match from.read(&mut buf).await {
            Ok(0) => return true,
            Err(_) => return false,
            Ok(n) => {
                activity.set(tokio::time::Instant::now());
                if to.write_all(&buf[..n]).await.is_err() || to.flush().await.is_err() {
                    return false;
                }
                activity.set(tokio::time::Instant::now());
            }
        }
    }
}
