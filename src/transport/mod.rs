//! The network layer: servers, connections, TLS, proxies, the pooled client.
//!
//! Everything above it is written against Node's shapes (`Request`, `Response`, `Headers`, `ByteStream`), not
//! against hyper.

pub mod body;
pub mod client;
pub mod fetch;
mod framing;
pub mod headers;
pub mod io;
pub mod net;
pub mod server;
pub mod tls;

#[cfg(test)]
mod tests;

pub use body::{ByteSource, ByteStream, Parts};
pub use headers::Headers;
pub use io::{BoxIo, Socket, SocketInfo};
pub use server::{Handler, Handshake, Request, Response, Server, ServerOptions};

use crate::error::{Error, Result};

/// `new URL(text)`.
pub fn parse_url(text: &str) -> Result<url::Url> {
    url::Url::parse(text).map_err(|_| Error::type_error("Invalid URL").with_code("ERR_INVALID_URL"))
}
