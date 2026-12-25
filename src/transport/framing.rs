//! What stands between a client's connection and hyper: the requests are followed byte by byte, so that what Node's
//! parser refuses is refused here too, and so that the server knows since when a request has been coming in.
//!
//! hyper takes several heads that another parser on the way (a reverse proxy, a load balancer) may read as a request of
//! another length: `Transfer-Encoding` beside `Content-Length`, either of them twice, a line that ends in a bare LF. Where
//! two parsers disagree on where a request ends, a client can smuggle one past the checks. It also takes any token for a
//! method, and what this program and an upstream make of `get` need not be the same.
//!
//! The bytes are not parsed for anyone: a refused request is made unreadable at the offending line, and hyper answers it
//! with the 400, after the answers of the requests before it.

use std::cell::Cell;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Instant;

use super::io::BoxIo;

/// `http.METHODS`: what Node's parser takes, in this spelling only.
const METHODS: [&str; 35] = [
    "ACL",
    "BIND",
    "CHECKOUT",
    "CONNECT",
    "COPY",
    "DELETE",
    "GET",
    "HEAD",
    "LINK",
    "LOCK",
    "M-SEARCH",
    "MERGE",
    "MKACTIVITY",
    "MKCALENDAR",
    "MKCOL",
    "MOVE",
    "NOTIFY",
    "OPTIONS",
    "PATCH",
    "POST",
    "PROPFIND",
    "PROPPATCH",
    "PURGE",
    "PUT",
    "QUERY",
    "REBIND",
    "REPORT",
    "SEARCH",
    "SOURCE",
    "SUBSCRIBE",
    "TRACE",
    "UNBIND",
    "UNLINK",
    "UNLOCK",
    "UNSUBSCRIBE",
];

/// A longer line is not kept: hyper's limit on a head is lower.
const MAX_LINE: usize = 64 * 1024;

/// The request that is coming in, as the connection's driver sees it.
#[derive(Default)]
pub(super) struct Receiving {
    /// When its first byte came; `None` between requests.
    pub since: Cell<Option<Instant>>,
    pub head_complete: Cell<bool>,
    /// A request was refused: the connection ends, whatever else the client sends.
    pub refused: Cell<bool>,
}

/// Where in the stream of requests the next byte belongs.
enum Place {
    Head,
    /// So many bytes of a body are left.
    Body(u64),
    ChunkSize,
    /// The chunk's data with the line end after it.
    Chunk(u64),
    Trailers,
    /// No longer followed: another protocol, or a request hyper is about to refuse.
    Unknown,
}

/// What the lines of a head said so far.
#[derive(Default)]
struct Head {
    /// The request line has been read.
    begun: bool,
    connect: bool,
    length: Option<u64>,
    transfer_encoding: bool,
    /// `chunked` is the last encoding named.
    chunked: bool,
    upgrade: bool,
    connection_upgrade: bool,
}

struct Follower {
    place: Place,
    line: Vec<u8>,
    head: Head,
    /// An upgrade request leaves HTTP; without that it is an ordinary one.
    takes_upgrades: bool,
    receiving: Rc<Receiving>,
}

impl Follower {
    /// Follow what was just read. A byte is changed only to have hyper refuse the request it is in.
    fn follow(&mut self, bytes: &mut [u8]) {
        let mut at = 0;
        while at < bytes.len() {
            let left = bytes.len() - at;
            match &mut self.place {
                Place::Unknown => return,
                Place::Body(rest) | Place::Chunk(rest) => {
                    let taken = (*rest).min(left as u64);
                    *rest -= taken;
                    at += taken as usize;
                    if *rest == 0 {
                        match self.place {
                            Place::Chunk(_) => self.place = Place::ChunkSize,
                            _ => self.finish(),
                        }
                    }
                }
                Place::Head | Place::ChunkSize | Place::Trailers => {
                    let end = bytes[at..].iter().position(|b| *b == b'\n').map(|n| at + n);
                    let part = &bytes[at..end.unwrap_or(bytes.len())];
                    if matches!(self.place, Place::Head)
                        && self.receiving.since.get().is_none()
                        && part.iter().any(|b| *b != b'\r')
                    {
                        self.receiving.since.set(Some(Instant::now()));
                    }
                    if self.line.len() + part.len() > MAX_LINE {
                        self.place = Place::Unknown;
                        return;
                    }
                    self.line.extend_from_slice(part);
                    let Some(end) = end else { return };
                    if !self.line_ends() {
                        // None of these lines may hold it.
                        bytes[end] = 0;
                        self.receiving.refused.set(true);
                        self.place = Place::Unknown;
                        return;
                    }
                    at = end + 1;
                }
            }
        }
    }

    /// Take the line that has just ended; `false` refuses the request.
    fn line_ends(&mut self) -> bool {
        let line = std::mem::take(&mut self.line);
        let accepted = match self.place {
            Place::ChunkSize => self.chunk_size(&line),
            Place::Trailers => {
                if line.iter().all(|b| *b == b'\r') {
                    self.finish();
                }
                true
            }
            _ => self.head_line(&line),
        };
        // The allocation serves the next line.
        self.line = line;
        self.line.clear();
        accepted
    }

    /// hyper checks the line itself, and one it will refuse ends the following. What it lets through is white space after
    /// the size.
    fn chunk_size(&mut self, line: &[u8]) -> bool {
        let digits = line.iter().take_while(|b| b.is_ascii_hexdigit()).count();
        let size = std::str::from_utf8(&line[..digits]).ok().and_then(|hex| u64::from_str_radix(hex, 16).ok());
        self.place = match size {
            Some(0) => Place::Trailers,
            Some(size) => size.checked_add(2).map_or(Place::Unknown, Place::Chunk),
            None => Place::Unknown,
        };
        !matches!(line.get(digits), Some(b' ' | b'\t'))
    }

    fn head_line(&mut self, line: &[u8]) -> bool {
        let head = &mut self.head;
        if !head.begun && line.iter().all(|b| *b == b'\r') {
            // Empty lines before a request are skipped, by Node as well.
            return true;
        }
        let Some(line) = line.strip_suffix(b"\r") else { return false };
        if !head.begun {
            head.begun = true;
            let method = line.split(|b| *b == b' ').next().unwrap_or_default();
            head.connect = method == b"CONNECT";
            return METHODS.iter().any(|known| known.as_bytes() == method);
        }
        if line.is_empty() {
            self.head_ends();
            return true;
        }
        let Some(colon) = line.iter().position(|b| *b == b':') else { return true };
        let (name, value) = (&line[..colon], line[colon + 1..].trim_ascii());
        let named = |other: &str| name.eq_ignore_ascii_case(other.as_bytes());
        if named("content-length") {
            if head.length.is_some() || head.transfer_encoding {
                return false;
            }
            // What is no number hyper refuses.
            head.length = Some(std::str::from_utf8(value).ok().and_then(|n| n.parse().ok()).unwrap_or(0));
        } else if named("transfer-encoding") {
            if head.length.is_some() || head.chunked {
                return false;
            }
            head.transfer_encoding = true;
            let last = value.rsplit(|b| *b == b',').next().unwrap_or_default();
            head.chunked = last.trim_ascii().eq_ignore_ascii_case(b"chunked");
        } else if named("upgrade") {
            head.upgrade = true;
        } else if named("connection") {
            head.connection_upgrade |=
                value.split(|b| *b == b',').any(|option| option.trim_ascii().eq_ignore_ascii_case(b"upgrade"));
        }
        true
    }

    fn head_ends(&mut self) {
        let head = std::mem::take(&mut self.head);
        self.receiving.head_complete.set(true);
        if head.connect || (self.takes_upgrades && head.upgrade && head.connection_upgrade) {
            // The connection leaves HTTP, and nothing more is awaited of the request.
            self.receiving.since.set(None);
            self.place = Place::Unknown;
        } else if head.chunked {
            self.place = Place::ChunkSize;
        } else if head.transfer_encoding {
            // A request without an end, which hyper refuses.
            self.place = Place::Unknown;
        } else {
            match head.length {
                Some(length) if length > 0 => self.place = Place::Body(length),
                _ => self.finish(),
            }
        }
    }

    /// The request is here whole.
    fn finish(&mut self) {
        self.receiving.since.set(None);
        self.receiving.head_complete.set(false);
        self.place = Place::Head;
    }
}

/// A client's connection with its requests followed.
pub(super) struct Followed {
    io: BoxIo,
    follower: Follower,
}

impl Followed {
    pub fn new(io: BoxIo, takes_upgrades: bool) -> (Self, Rc<Receiving>) {
        let receiving = Rc::new(Receiving::default());
        let follower = Follower {
            place: Place::Head,
            line: Vec::new(),
            head: Head::default(),
            takes_upgrades,
            receiving: receiving.clone(),
        };
        (Self { io, follower }, receiving)
    }

    pub fn into_inner(self) -> BoxIo {
        self.io
    }
}

impl AsyncRead for Followed {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.io).poll_read(cx, buf);
        if matches!(read, Poll::Ready(Ok(()))) {
            self.follower.follow(&mut buf.filled_mut()[before..]);
        }
        read
    }
}

impl AsyncWrite for Followed {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Follow `text` given in pieces of `size` bytes: what hyper gets, the state afterwards.
    fn followed(text: &str, size: usize) -> (String, Rc<Receiving>, Follower) {
        let (io, _) = tokio::io::duplex(1);
        let (Followed { mut follower, .. }, receiving) = Followed::new(Box::new(io), true);
        let mut bytes = text.as_bytes().to_vec();
        for piece in bytes.chunks_mut(size) {
            follower.follow(piece);
        }
        (String::from_utf8(bytes).unwrap(), receiving, follower)
    }

    const GET: &str = "GET / HTTP/1.1\r\nHost: x\r\n\r\n";

    #[test]
    fn what_node_takes_goes_through_unchanged_and_is_followed_to_its_end() {
        for request in [
            GET.to_string(),
            format!("\r\n\n{GET}"),
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\nget /\nx\r\n\r\n".into(),
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5;a=b\r\nget \n\r\n0\r\nX-T: 1\r\n\r\n".into(),
            "POST / HTTP/1.1\r\nTransfer-Encoding: gzip\r\nTransfer-Encoding: x, Chunked \r\n\r\n1\r\n\n\r\n0\r\n\r\n"
                .into(),
            "M-SEARCH * HTTP/1.1\r\nHost: x\r\nX: get / HTTP/1.1\r\nConnection: upgrade\r\n\r\n".into(),
        ] {
            for size in 1..=request.len() {
                // Twice, since the second shows where the first was taken to end.
                let twice = format!("{request}{request}");
                let (given, receiving, follower) = followed(&twice, size);
                assert_eq!(given, twice);
                assert!(matches!(follower.place, Place::Head) && receiving.since.get().is_none(), "{request:?} {size}");
                assert!(!receiving.refused.get());
            }
        }
    }

    #[test]
    fn a_request_that_node_refuses_is_made_unreadable_and_nothing_after_it_is_looked_at() {
        for (bad, at) in [
            ("get / HTTP/1.1\r\n", 0),
            ("Get / HTTP/1.1\r\n", 0),
            ("FETCH / HTTP/1.1\r\n", 0),
            ("GET / HTTP/1.1\n", 0),
            ("GET / HTTP/1.1\r\nHost: x\n\r\n", 1),
            ("GET / HTTP/1.1\r\nHost: x\r\n\n", 2),
            ("POST / HTTP/1.1\r\nContent-Length: 1\r\ncontent-length: 1\r\n\r\n", 2),
            ("POST / HTTP/1.1\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n", 2),
            ("POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\nCONTENT-LENGTH: 1\r\n\r\n", 2),
            ("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1 \r\na\r\n0\r\n\r\n", 3),
            ("POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\nTransfer-Encoding: chunked\r\n\r\n", 2),
        ] {
            let text = format!("{GET}{bad}{GET}");
            let line_end = GET.len() + bad.match_indices('\n').nth(at).unwrap().0;
            let mut expected = text.clone();
            expected.replace_range(line_end..=line_end, "\0");
            for size in [1, 7, text.len()] {
                let (given, receiving, _) = followed(&text, size);
                assert_eq!(given, expected, "{bad:?}");
                assert!(receiving.refused.get());
            }
        }
    }

    #[test]
    fn a_connection_that_leaves_http_is_not_followed_any_further() {
        for head in [
            "GET /ws HTTP/1.1\r\nHost: x\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n",
            "CONNECT x:443 HTTP/1.1\r\nHost: x:443\r\n\r\n",
        ] {
            let text = format!("{head}\u{1}binary\n\n{}", "get\n");
            let (given, receiving, _) = followed(&text, 5);
            assert_eq!(given, text);
            assert!(receiving.since.get().is_none() && !receiving.refused.get());
        }
    }

    #[test]
    fn a_request_is_being_received_from_its_first_byte_to_its_last() {
        for (part, complete) in [
            ("G", false),
            ("GET / HTTP/1.1\r\nHost", false),
            ("POST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nab", true),
            ("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n", true),
        ] {
            let (_, receiving, _) = followed(&format!("{GET}{part}"), 3);
            assert!(receiving.since.get().is_some(), "{part:?}");
            assert_eq!(receiving.head_complete.get(), complete, "{part:?}");
        }
        assert!(followed("\r\n", 1).1.since.get().is_none());
    }
}
