//! One account's own outgoing proxy (`src/account-routing.js`, `accounts[].routing`).
//!
//! Every connection opened for the account goes through it, on every attempt; neither the fleet's proxy nor sx.org
//! applies to that account. Schemes: http (CONNECT), socks4, socks4a, socks5, socks5h; with the bare form the
//! target's name is resolved here, with the suffixed one by the proxy. TLS is end to end in every case.

use std::net::IpAddr;
use std::rc::Rc;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::brand::env_number;
use crate::clock::{self, now_ms};
use crate::error::{Error, Result};
use crate::forward_target::v6_groups;
use crate::js::{self, decode_uri_component, encode_uri_component};
use crate::sx::{CONNECT_TIMEOUT_MS, ConnectTunnel, connect_through_proxy, handshake_over_tunnel};
use crate::transport::client::{Agent, port_of};
use crate::transport::io::Socket;
use crate::transport::tls::TlsOptions;
use crate::transport::{net, parse_url};
use crate::upstream_proxy::{TunnelTarget, has_scheme, written_port};

pub const ROUTING_SCHEMES: [&str; 5] = ["http", "socks4", "socks4a", "socks5", "socks5h"];

/// The code of every failure to open a connection through an account's routing. The socket error underneath (on
/// `cause`) cannot tell this case: ECONNREFUSED from the upstream is the same for every account, from one
/// account's proxy it says nothing about the others. Nothing was sent yet, so a retry elsewhere is safe.
pub const ROUTING_FAILED: &str = "TEAMCLAUDE_ROUTING_FAILED";

/// What an agent gives the tunnel, and then the TLS handshake over it. Shorter than the 30 s its callers allow
/// themselves, so that a dead proxy shows as ROUTING_FAILED and not as the caller's own timeout.
fn agent_timeout_ms() -> f64 {
    let set = env_number("ROUTING_TIMEOUT_MS");
    if set.is_nan() || set == 0.0 { 20_000.0 } else { set }
}

/// A parsed `accounts[].routing`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoutingProxy {
    /// One of `ROUTING_SCHEMES`.
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Parse a routing URL; a bare `host:port` is a CONNECT proxy. `None` for empty input and for `none` or `off`,
/// which is how the CLI, the TUI and the MCP tool spell "no routing".
pub fn parse_routing_url(value: &str) -> Result<Option<RoutingProxy>> {
    let raw = js::trim(value);
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    // These texts reach the log and the MCP reply, and the value holds the proxy's password.
    let shown = mask_routing_url(raw);
    let refused = |why: &str| Error::new(format!("{why}: {shown}"));
    let with_scheme = if has_scheme(raw) { raw.to_string() } else { format!("http://{raw}") };
    let url = parse_url(&with_scheme).map_err(|_| refused("invalid routing URL"))?;
    let protocol = url.scheme().to_string();
    if !ROUTING_SCHEMES.contains(&protocol.as_str()) {
        let known = ROUTING_SCHEMES.join(", ");
        return Err(refused(&format!("unsupported routing protocol \"{protocol}\" (one of {known})")));
    }
    let host = url.host_str().filter(|h| !h.is_empty()).ok_or_else(|| refused("routing URL has no host"))?;
    let port = match written_port(&with_scheme) {
        None if protocol == "http" => 8080,
        None => 1080,
        Some(text) => {
            text.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| refused("routing URL has an invalid port"))?
        }
    };
    let decoded = |part: Option<&str>| {
        part.filter(|p| !p.is_empty())
            .map(decode_uri_component)
            .transpose()
            .map_err(|_| refused("routing URL credentials have a malformed percent-escape (write a literal % as %25)"))
    };
    let (username, password) = (decoded(Some(url.username()))?, decoded(url.password())?);
    if password.is_some() && protocol.starts_with("socks4") {
        return Err(refused("SOCKS4 has no password authentication — use socks5 for user:pass auth"));
    }
    Ok(Some(RoutingProxy { protocol, host: net::unbracket(host).to_string(), port, username, password }))
}

/// A routing value as typed, password masked; for text that echoes input which may not parse. Cut at the last
/// `@`: an unescaped `@`, `/` or `#` inside a password is just the typo that makes a value unparseable.
pub fn mask_routing_url(value: &str) -> String {
    let Some(at) = value.rfind('@') else { return value.to_string() };
    let from = value.find("://").map_or(0, |i| i + 3);
    match value[from..].find(':').map(|i| i + from) {
        Some(colon) if colon < at => format!("{}:***{}", &value[..colon], &value[at..]),
        _ => value.to_string(),
    }
}

/// The routing as a URL to store, credentials included. Never for a log; see `describe_routing`.
pub fn routing_to_url(routing: &RoutingProxy) -> String {
    let auth = match (&routing.username, &routing.password) {
        (Some(user), Some(password)) => format!("{}:{}@", encode_uri_component(user), encode_uri_component(password)),
        (Some(user), None) => format!("{}@", encode_uri_component(user)),
        _ => String::new(),
    };
    format!("{}://{auth}{}:{}", routing.protocol, routing.host, routing.port)
}

/// The routing with its password masked, for logs and the TUI.
pub fn describe_routing(routing: &RoutingProxy) -> String {
    let auth = match (&routing.username, &routing.password) {
        (Some(user), Some(_)) => format!("{user}:***@"),
        (Some(user), None) => format!("{user}@"),
        _ => String::new(),
    };
    format!("{}://{auth}{}:{}", routing.protocol, routing.host, routing.port)
}

// ── SOCKS5 (RFC 1928 and 1929) ───────────────────────────────

struct Target<'a> {
    host: &'a str,
    port: u16,
    label: &'a str,
}

fn socks5_error(code: u8) -> String {
    match code {
        1 => "general failure".into(),
        2 => "connection not allowed by ruleset".into(),
        3 => "network unreachable".into(),
        4 => "host unreachable".into(),
        5 => "connection refused".into(),
        6 => "TTL expired".into(),
        7 => "command not supported".into(),
        8 => "address type not supported".into(),
        _ => format!("code {code}"),
    }
}

/// ATYP, address and port of the CONNECT request.
async fn socks5_address(protocol: &str, target: &Target<'_>) -> Result<Vec<u8>> {
    let Target { host, port, label } = target;
    let mut out = Vec::new();
    if protocol == "socks5h" {
        let length = u8::try_from(host.len())
            .map_err(|_| Error::new(format!("{label}: target hostname too long for SOCKS5")))?;
        out.extend([3, length]);
        out.extend(host.as_bytes());
    } else {
        let ip = match net::parse_ip(host) {
            Some(ip) => ip,
            None => first_address(host, |_| true).await.map_err(|err| {
                Error::new(format!(
                    "{label}: local DNS lookup of {host} failed (use socks5h to resolve at the proxy): {}",
                    err.message
                ))
            })?,
        };
        match ip {
            IpAddr::V4(ip) => {
                out.push(1);
                out.extend(ip.octets());
            }
            IpAddr::V6(ip) => {
                out.push(4);
                // A zone id means nothing to a remote proxy, a mapped address goes as its two hex groups.
                let groups = v6_groups(&ip.to_string()).unwrap_or(ip.segments());
                out.extend(groups.iter().flat_map(|g| g.to_be_bytes()));
            }
        }
    }
    out.extend(port.to_be_bytes());
    Ok(out)
}

async fn first_address(host: &str, wanted: impl Fn(&IpAddr) -> bool) -> Result<IpAddr> {
    let found = net::lookup(host).await?;
    found.into_iter().find(wanted).ok_or_else(|| net::lookup_error(host, "ENOTFOUND"))
}

/// Bytes read from a proxy during a handshake. More may arrive than one reply holds; the rest belongs to the
/// tunnel.
struct Conversation<'a> {
    stream: TcpStream,
    buf: Vec<u8>,
    closed: &'a dyn Fn() -> Error,
}

impl Conversation<'_> {
    async fn need(&mut self, n: usize) -> Result<()> {
        while self.buf.len() < n {
            if self.stream.read_buf(&mut self.buf).await? == 0 {
                return Err((self.closed)());
            }
        }
        Ok(())
    }

    async fn take(&mut self, n: usize) -> Result<Vec<u8>> {
        self.need(n).await?;
        Ok(self.buf.drain(..n).collect())
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        Ok(self.stream.write_all(bytes).await?)
    }

    fn into_socket(self) -> Socket {
        let mut socket = Socket::from_tcp(self.stream);
        socket.unshift(Bytes::from(self.buf));
        socket
    }
}

async fn socks5(proxy: &RoutingProxy, target: Target<'_>) -> Result<Socket> {
    let label = target.label;
    let fail = |why: String| Error::new(format!("{label}: {why}"));
    let closed = || fail("connection closed during the SOCKS5 handshake".into());
    let stream = net::connect(&proxy.host, proxy.port, None).await?;
    let mut proxy_side = Conversation { stream, buf: Vec::new(), closed: &closed };
    let address = socks5_address(&proxy.protocol, &target).await?;
    proxy_side.send(if proxy.username.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] }).await?;

    let greeting = proxy_side.take(2).await?;
    if greeting[0] != 5 {
        return Err(fail(format!("not a SOCKS5 proxy (greeting version {})", greeting[0])));
    }
    match (greeting[1], &proxy.username) {
        (0, _) => {}
        (2, Some(user)) => {
            let password = proxy.password.as_deref().unwrap_or("");
            let (Ok(user_len), Ok(password_len)) = (u8::try_from(user.len()), u8::try_from(password.len())) else {
                return Err(fail("SOCKS5 credentials exceed 255 bytes".into()));
            };
            let credentials = [&[1, user_len], user.as_bytes(), &[password_len], password.as_bytes()].concat();
            proxy_side.send(&credentials).await?;
            if proxy_side.take(2).await?[1] != 0 {
                return Err(fail("SOCKS5 authentication failed".into()));
            }
        }
        (0xff, user) => {
            let hint = if user.is_some() { "" } else { " (it may require credentials)" };
            return Err(fail(format!("SOCKS5 proxy accepts no offered authentication method{hint}")));
        }
        (method, _) => return Err(fail(format!("SOCKS5 proxy chose unsupported auth method 0x{method:x}"))),
    }

    proxy_side.send(&[&[5, 1, 0], &address[..]].concat()).await?;
    // The verdict is read before the reply is sized by its address type: a proxy that refuses owes no valid
    // address, and some send type 0 or stop after the code.
    proxy_side.need(2).await?;
    if proxy_side.buf[0] != 5 {
        return Err(fail(format!("not a SOCKS5 proxy (reply version {})", proxy_side.buf[0])));
    }
    let code = proxy_side.buf[1];
    if code != 0 {
        let why = socks5_error(code);
        return Err(fail(format!("SOCKS5 CONNECT to {}:{} failed — {why}", target.host, target.port)));
    }
    proxy_side.need(4).await?;
    let length = match proxy_side.buf[3] {
        1 => 4 + 4 + 2,
        4 => 4 + 16 + 2,
        3 => {
            proxy_side.need(5).await?;
            5 + usize::from(proxy_side.buf[4]) + 2
        }
        other => return Err(fail(format!("SOCKS5 reply has unknown address type {other}"))),
    };
    proxy_side.take(length).await?;
    Ok(proxy_side.into_socket())
}

// ── SOCKS4 and SOCKS4a ───────────────────────────────────────

async fn socks4(proxy: &RoutingProxy, target: Target<'_>) -> Result<Socket> {
    let Target { host, port, label } = target;
    let fail = |why: String| Error::new(format!("{label}: {why}"));
    let closed = || fail("connection closed during the SOCKS4 handshake".into());
    let stream = net::connect(&proxy.host, proxy.port, None).await?;
    let mut proxy_side = Conversation { stream, buf: Vec::new(), closed: &closed };
    let mut request = vec![4, 1];
    request.extend(port.to_be_bytes());
    let by_name = proxy.protocol == "socks4a";
    if by_name {
        // 0.0.0.x says that a domain follows.
        request.extend([0, 0, 0, 1]);
    } else {
        let ip = match host.parse::<std::net::Ipv4Addr>() {
            Ok(ip) => ip,
            Err(_) => match first_address(host, IpAddr::is_ipv4).await {
                Ok(IpAddr::V4(ip)) => ip,
                Ok(IpAddr::V6(_)) => return Err(fail(format!("SOCKS4 needs an IPv4 target, not {host}"))),
                Err(err) => {
                    return Err(fail(format!(
                        "SOCKS4 needs an IPv4 target and local DNS lookup of {host} failed (use socks4a to resolve at the proxy): {}",
                        err.message
                    )));
                }
            },
        };
        request.extend(ip.octets());
    }
    request.extend(proxy.username.as_deref().unwrap_or("").as_bytes());
    request.push(0);
    if by_name {
        request.extend(host.as_bytes());
        request.push(0);
    }
    proxy_side.send(&request).await?;

    let reply = proxy_side.take(8).await?;
    // An HTTP proxy that answers "HTTP/1.1 400" would otherwise read as a result code.
    if reply[0] != 0 {
        return Err(fail(format!("not a SOCKS4 proxy (reply version {})", reply[0])));
    }
    let why = match reply[1] {
        0x5a => return Ok(proxy_side.into_socket()),
        0x5b => "request rejected or failed".into(),
        0x5c => "identd unreachable at the client".into(),
        0x5d => "identd reports a different user id".into(),
        code => format!("code {code}"),
    };
    Err(fail(format!("SOCKS4 CONNECT to {host}:{port} failed — {why}")))
}

/// Open a tunnel through a routing proxy to a target.
pub async fn connect_through_routing(
    proxy: &RoutingProxy,
    target_host: &str,
    target_port: u16,
    timeout_ms: f64,
    label: &str,
) -> Result<Socket> {
    // An IPv6 literal comes bracketed out of a URL; CONNECT wants the brackets, SOCKS the address.
    let bare = net::unbracket(target_host);
    if proxy.protocol == "http" {
        let is_v6 = net::parse_ip(bare).is_some_and(|ip| ip.is_ipv6());
        return connect_through_proxy(&ConnectTunnel {
            proxy_host: proxy.host.clone(),
            proxy_port: proxy.port,
            auth: proxy.username.as_ref().map(|user| format!("{user}:{}", proxy.password.as_deref().unwrap_or(""))),
            target_host: if is_v6 { format!("[{bare}]") } else { bare.to_string() },
            target_port,
            timeout_ms,
            label: label.to_string(),
        })
        .await;
    }
    let target = Target { host: bare, port: target_port, label };
    let (version, opened) = if proxy.protocol.starts_with("socks5") {
        (5, clock::with_timeout(timeout_ms, socks5(proxy, target)).await)
    } else {
        (4, clock::with_timeout(timeout_ms, socks4(proxy, target)).await)
    };
    opened.unwrap_or_else(|| {
        Err(Error::new(format!("{label} SOCKS{version} handshake timed out after {}ms", js::to_string(timeout_ms))))
    })
}

/// The default budget of `connect_through_routing` in the sample.
pub const ROUTING_CONNECT_TIMEOUT_MS: f64 = CONNECT_TIMEOUT_MS;

fn label_for(routing: &RoutingProxy) -> String {
    format!("account routing proxy {}", describe_routing(routing))
}

/// What `check_routing` found.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutingCheck {
    pub ok: bool,
    /// The host that was dialled, with its port when it is not the default; the text as given when it is no URL.
    pub host: String,
    pub ms: Option<f64>,
    pub error: Option<String>,
}

/// Prove that a routing works before anything depends on it: tunnel to `url`'s host, finish the TLS handshake,
/// hang up. No request is sent. The answer is never an `Err`: a check is a question.
pub async fn check_routing(routing: &RoutingProxy, url: &str, timeout_ms: f64, tls: &TlsOptions) -> RoutingCheck {
    let started = now_ms();
    let label = label_for(routing);
    let mut host = url.to_string();
    let result = async {
        let target = parse_url(url)?;
        let name = target.host_str().unwrap_or("");
        host = target.port().map_or_else(|| name.to_string(), |port| format!("{name}:{port}"));
        let socket = connect_through_routing(routing, name, port_of(&target), timeout_ms, &label).await?;
        if target.scheme() != "http" {
            handshake_over_tunnel(socket, name, tls, timeout_ms).await?;
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => RoutingCheck { ok: true, host, ms: Some(now_ms() - started), error: None },
        Err(err) => {
            RoutingCheck { ok: false, host, ms: None, error: Some(routing_failure(err, &label).message.clone()) }
        }
    }
}

/// An agent whose connections are tunnels through one account's proxy; each serves one request.
pub fn routing_agent(routing: &RoutingProxy, target: TunnelTarget) -> Agent {
    routing_agent_with(routing, target, agent_timeout_ms())
}

/// `routing_agent` with its own budget for the tunnel and for the handshake.
pub fn routing_agent_with(routing: &RoutingProxy, target: TunnelTarget, timeout_ms: f64) -> Agent {
    let routing = routing.clone();
    // Which proxy it was: a fleet may have several.
    let label = label_for(&routing);
    Agent::Once(Rc::new(move || {
        let (routing, target, label) = (routing.clone(), target.clone(), label.clone());
        Box::pin(async move {
            let opened = async {
                let socket = connect_through_routing(&routing, &target.host, target.port, timeout_ms, &label).await?;
                if target.tls {
                    handshake_over_tunnel(socket, &target.host, &target.tls_options, timeout_ms).await
                } else {
                    Ok(Box::new(socket) as _)
                }
            };
            opened.await.map_err(|err| routing_failure(err, &label))
        })
    }))
}

/// Wrap a failure to connect as `ROUTING_FAILED`, the original on `cause`.
fn routing_failure(err: Error, label: &str) -> Error {
    let several: Vec<&str> = err.errors.iter().map(|e| e.message.as_str()).filter(|m| !m.is_empty()).collect();
    let reason = if several.is_empty() { err.message.clone() } else { several.join("; ") };
    let message = if reason.starts_with(label) { reason } else { format!("{label}: {reason}") };
    Error::coded(ROUTING_FAILED, message).with_cause(err)
}

/// Whether a failure is, or wraps, a `ROUTING_FAILED`.
pub fn is_routing_failure(err: &Error) -> bool {
    err.is(ROUTING_FAILED) || err.cause.as_ref().is_some_and(|c| c.is(ROUTING_FAILED))
}

#[cfg(test)]
mod tests;
