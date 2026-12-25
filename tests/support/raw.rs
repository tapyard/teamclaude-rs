//! A client that reads and writes bytes itself, and shorthands for whole requests.

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::upstream::fill;
use super::within;

/// A response read off a raw connection.
#[derive(Clone, Debug)]
pub struct RawResponse {
    pub status: u16,
    /// The head as received, without the blank line.
    pub head: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Whether the body ended the way its framing says; `false` when the connection was cut inside it.
    pub complete: bool,
}

impl RawResponse {
    /// All values of a header, joined.
    pub fn header(&self, name: &str) -> Option<String> {
        let values: Vec<&str> =
            self.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        teamrouter::js::parse_bytes(&self.body).unwrap_or_else(|e| panic!("{}: {}", e.message, self.text()))
    }
}

/// One connection to a loopback port, or another stream that is open already.
pub struct RawClient<S = TcpStream> {
    pub stream: S,
    buf: Vec<u8>,
}

impl RawClient {
    pub async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.expect("connect to a loopback port");
        let _ = stream.set_nodelay(true);
        Self::over(stream)
    }

    /// Hang up with a TCP reset.
    pub fn reset(self) {
        let _ = self.stream.set_zero_linger();
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> RawClient<S> {
    /// An open stream: TLS inside a tunnel, or the accepted end of a connection whose peer the test plays.
    pub fn over(stream: S) -> Self {
        Self { stream, buf: Vec::new() }
    }

    pub async fn send(&mut self, bytes: impl AsRef<[u8]>) {
        self.stream.write_all(bytes.as_ref()).await.expect("write to the server");
    }

    /// Write a request with a Host and, for a body, a content-length.
    pub async fn request(&mut self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) {
        let mut head = format!("{method} {path} HTTP/1.1\r\n");
        if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
            head.push_str("host: 127.0.0.1\r\n");
        }
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if !body.is_empty() {
            head.push_str(&format!("content-length: {}\r\n", body.len()));
        }
        head.push_str("\r\n");
        self.send(&[head.as_bytes(), body].concat()).await;
        self.stream.flush().await.expect("flush to the server");
    }

    async fn fill(&mut self) -> bool {
        within("bytes from the server", fill(&mut self.stream, &mut self.buf)).await
    }

    /// The next head: everything up to a blank line. `None` when the connection ends first.
    pub async fn read_head(&mut self) -> Option<String> {
        loop {
            if let Some(at) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.buf[..at]).into_owned();
                self.buf.drain(..at + 4);
                return Some(head);
            }
            if !self.fill().await {
                return None;
            }
        }
    }

    /// Exactly `n` further bytes, or fewer when the connection ends.
    pub async fn read_exactly(&mut self, n: usize) -> Vec<u8> {
        while self.buf.len() < n && self.fill().await {}
        let n = n.min(self.buf.len());
        self.buf.drain(..n).collect()
    }

    /// Read until the bytes seen since the last call contain `text`, and return them.
    pub async fn read_until(&mut self, text: &str) -> String {
        loop {
            let seen = String::from_utf8_lossy(&self.buf).into_owned();
            if seen.contains(text) {
                self.buf.clear();
                return seen;
            }
            assert!(self.fill().await, "the connection ended before {text:?}; got {seen:?}");
        }
    }

    /// Everything until the server closes.
    pub async fn read_to_end(&mut self) -> Vec<u8> {
        while self.fill().await {}
        std::mem::take(&mut self.buf)
    }

    /// One whole response; `None` when the connection closed without one.
    pub async fn read_response(&mut self) -> Option<RawResponse> {
        self.read_response_to("GET").await
    }

    /// `read_response` for a request with `method`, whose answer may carry no body.
    pub async fn read_response_to(&mut self, method: &str) -> Option<RawResponse> {
        let head = self.read_head().await?;
        let mut lines = head.split("\r\n");
        let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
        let headers: Vec<(String, String)> =
            lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.to_string(), v.trim().to_string())).collect();
        let mut response = RawResponse { status, head: head.clone(), headers, body: Vec::new(), complete: true };
        if method == "HEAD" || matches!(status, 101 | 204 | 304) {
            return Some(response);
        }
        if response.header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
            response.complete = self.read_chunks(&mut response.body).await;
        } else if let Some(length) = response.header("content-length").and_then(|v| v.parse::<usize>().ok()) {
            response.body = self.read_exactly(length).await;
            response.complete = response.body.len() == length;
        } else {
            response.body = self.read_to_end().await;
        }
        Some(response)
    }

    async fn read_chunks(&mut self, body: &mut Vec<u8>) -> bool {
        loop {
            let line_end = loop {
                if let Some(at) = self.buf.windows(2).position(|w| w == b"\r\n") {
                    break at;
                }
                if !self.fill().await {
                    return false;
                }
            };
            let line = String::from_utf8_lossy(&self.buf[..line_end]).into_owned();
            let Ok(size) = usize::from_str_radix(line.trim(), 16) else { return false };
            self.buf.drain(..line_end + 2);
            let chunk = self.read_exactly(size + 2).await;
            body.extend_from_slice(&chunk[..size.min(chunk.len())]);
            if chunk.len() < size + 2 {
                return false;
            }
            if size == 0 {
                return true;
            }
        }
    }
}

/// Send one request on a connection of its own. `None` when the server closed without answering.
pub async fn send(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Option<RawResponse> {
    let mut client = RawClient::connect(port).await;
    let mut all = headers.to_vec();
    if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("connection")) {
        all.push(("connection", "close"));
    }
    client.request(method, path, &all, body).await;
    client.read_response_to(method).await
}

pub async fn get(port: u16, path: &str, headers: &[(&str, &str)]) -> RawResponse {
    send(port, "GET", path, headers, b"").await.expect("an answer")
}

/// POST a JSON body.
pub async fn post(port: u16, path: &str, headers: &[(&str, &str)], body: &serde_json::Value) -> RawResponse {
    let mut all = vec![("content-type", "application/json")];
    all.extend_from_slice(headers);
    send(port, "POST", path, &all, teamrouter::js::stringify(body).as_bytes()).await.expect("an answer")
}
