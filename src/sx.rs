//! The sx.org residential proxy, a way round 429s that key on this host's address (`src/sx.js`), and the CONNECT
//! tunnel every other outgoing proxy is built on.
//!
//! TLS ends at the upstream, never at the proxy, which relays ciphertext. Without an API key, or in mode `off`,
//! everything here is dormant.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use bytes::Bytes;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::clock::{self, now_ms};
use crate::crypto::base64;
use crate::error::{Error, Result};
use crate::transport::fetch::{FetchOptions, FetchResponse, fetch};
use crate::transport::io::{BoxIo, Socket};
use crate::transport::tls::{self, TlsOptions};
use crate::transport::{net, parse_url};
use crate::{env, js};

/// Residential exits can be slow to establish.
pub const CONNECT_TIMEOUT_MS: f64 = 30_000.0;
const DEFAULT_SX_BASE: &str = "https://api.sx.org";
/// A silent api.sx.org must not hold up a reload.
const SX_TIMEOUT_MS: f64 = 15_000.0;
const SX_MAX_REPLY_BYTES: usize = 1 << 20;

/// The API base. The key travels in the URL, so an override has to be https, or http to this machine; one that is
/// set but not acceptable is an error, never replaced by the default, which would send the key somewhere its
/// owner did not mean.
pub fn sx_base() -> Result<String> {
    let Some(raw) = env::var("SX_API_BASE").filter(|v| !v.is_empty()) else { return Ok(DEFAULT_SX_BASE.into()) };
    let acceptable = parse_url(&raw).is_ok_and(|u| {
        let host = u.host_str().unwrap_or("");
        let loopback = host == "localhost"
            || host == "[::1]"
            || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
        u.scheme() == "https" || (u.scheme() == "http" && loopback)
    });
    if acceptable {
        return Ok(raw.strip_suffix('/').unwrap_or(&raw).to_string());
    }
    Err(Error::new(format!(
        "refusing to call sx.org: SX_API_BASE={} must be https:// (plain http:// is allowed for loopback only), since the API key rides in the URL. Fix or unset it; it is not replaced by {DEFAULT_SX_BASE}",
        js::json::quote(&raw)
    )))
}

async fn sx_json(res: FetchResponse) -> Result<Value> {
    let declared = res.header("content-length").map_or(f64::NAN, js::parse_number);
    let too_large = || Error::new("sx.org reply too large");
    if declared.is_finite() && declared > SX_MAX_REPLY_BYTES as f64 {
        return Err(too_large());
    }
    let mut body = res.body;
    let mut all = Vec::new();
    while let Some(chunk) = body.next().await {
        all.extend_from_slice(&chunk?);
        if all.len() > SX_MAX_REPLY_BYTES {
            return Err(too_large());
        }
    }
    js::parse_bytes(&all)
}

fn sx_url(path: &str, api_key: &str, params: &[(&str, &str)]) -> Result<String> {
    let mut url = parse_url(&format!("{}{path}", sx_base()?))?;
    url.query_pairs_mut().append_pair("apiKey", api_key).extend_pairs(params);
    Ok(url.into())
}

async fn sx_get(path: &str, api_key: &str, params: &[(&str, &str)]) -> Result<Value> {
    let options = FetchOptions::default().with_header("accept", "application/json").with_timeout(SX_TIMEOUT_MS);
    sx_json(fetch(&sx_url(path, api_key, params)?, options).await?).await
}

async fn sx_post(path: &str, api_key: &str, body: &Value) -> Result<Value> {
    let options = FetchOptions::post_json(body).with_header("accept", "application/json").with_timeout(SX_TIMEOUT_MS);
    sx_json(fetch(&sx_url(path, api_key, &[])?, options).await?).await
}

/// What a CONNECT tunnel needs to know.
#[derive(Clone, Debug)]
pub struct ConnectTunnel {
    pub proxy_host: String,
    pub proxy_port: u16,
    /// `user:password`.
    pub auth: Option<String>,
    pub target_host: String,
    pub target_port: u16,
    pub timeout_ms: f64,
    /// Names the proxy in errors.
    pub label: String,
}

/// Open a CONNECT tunnel through an HTTP proxy; the socket is still plain.
pub async fn connect_through_proxy(tunnel: &ConnectTunnel) -> Result<Socket> {
    let label = &tunnel.label;
    match clock::with_timeout(tunnel.timeout_ms, open_tunnel(tunnel)).await {
        Some(result) => result,
        None => Err(Error::new(format!("{label} CONNECT timed out after {}ms", js::to_string(tunnel.timeout_ms)))),
    }
}

async fn open_tunnel(tunnel: &ConnectTunnel) -> Result<Socket> {
    let ConnectTunnel { target_host, target_port, label, .. } = tunnel;
    let mut stream = net::connect(&tunnel.proxy_host, tunnel.proxy_port, None).await?;
    let mut head = format!("CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n");
    if let Some(auth) = &tunnel.auth {
        head.push_str(&format!("Proxy-Authorization: Basic {}\r\n", base64(auth)));
    }
    head.push_str("Proxy-Connection: keep-alive\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;

    let mut buf = Vec::new();
    let end = loop {
        // The sample waits out the whole timeout when the proxy hangs up here (docs/differences.md).
        if stream.read_buf(&mut buf).await? == 0 {
            return Err(Error::coded("ECONNRESET", format!("{label}: connection closed before the CONNECT response")));
        }
        match buf.windows(4).position(|w| w == b"\r\n\r\n") {
            Some(at) => break at,
            None if buf.len() > 65_536 => return Err(Error::new(format!("{label} CONNECT response too large"))),
            None => {}
        }
    };
    let status_line = js::string::latin1_decode(buf[..end].split(|b| *b == b'\r').next().unwrap_or(&[]));
    let code = status_line
        .strip_prefix("HTTP/")
        .and_then(|rest| rest.split_once(char::is_whitespace))
        .map(|(_, rest)| rest.trim_start().chars().take(3).collect::<String>());
    if code.as_deref() != Some("200") {
        return Err(Error::new(format!("{label} refused CONNECT: {status_line}")));
    }
    let mut socket = Socket::from_tcp(stream);
    socket.unshift(Bytes::copy_from_slice(&buf[end + 4..]));
    Ok(socket)
}

/// Complete a TLS handshake over an open tunnel. Bounded on its own: a proxy can answer 200 and then go quiet.
pub async fn handshake_over_tunnel(
    socket: Socket,
    server_name: &str,
    options: &TlsOptions,
    timeout_ms: f64,
) -> Result<BoxIo> {
    match clock::with_timeout(timeout_ms, tls::connect(Box::new(socket), server_name, options)).await {
        Some(result) => result,
        None => Err(Error::new(format!(
            "TLS handshake with {server_name} through the tunnel timed out after {}ms",
            js::to_string(timeout_ms)
        ))),
    }
}

/// CONNECT through `proxy`, then TLS to the target.
pub async fn tunnel_tls(proxy: &SxProxy, target_host: &str, target_port: u16, options: &TlsOptions) -> Result<BoxIo> {
    let socket = connect_through_proxy(&ConnectTunnel {
        proxy_host: proxy.host.clone(),
        proxy_port: proxy.port,
        auth: proxy.username.as_ref().map(|user| format!("{user}:{}", proxy.password.as_deref().unwrap_or(""))),
        target_host: target_host.into(),
        target_port,
        timeout_ms: CONNECT_TIMEOUT_MS,
        label: "sx.org proxy".into(),
    })
    .await?;
    handshake_over_tunnel(socket, target_host, options, CONNECT_TIMEOUT_MS).await
}

/// When traffic goes through sx.org.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SxMode {
    Off,
    /// Only after a 429.
    On429,
    Always,
}

impl SxMode {
    /// Every mode as the config spells it.
    pub const NAMES: [&'static str; 3] = ["off", "429", "always"];

    /// The config's word for a mode; anything unknown, or nothing, is `always`.
    pub fn parse(name: Option<&str>) -> Self {
        match name {
            Some("off") => Self::Off,
            Some("429") => Self::On429,
            _ => Self::Always,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On429 => "429",
            Self::Always => "always",
        }
    }
}

/// A provisioned port.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SxProxy {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub port_id: Value,
}

/// Either shape of the API: `{ proxy: "host:port", … }` in the list, `{ server, port, … }` for a new one.
fn parse_port(p: &Value) -> SxProxy {
    let (host, port) = match p["proxy"].as_str().and_then(|s| s.rsplit_once(':')) {
        Some((host, port)) => (host.to_string(), port.to_string()),
        None => (js::string_of(&p["server"]), js::string_of(&p["port"])),
    };
    let text = |v: &Value| (!v.is_null()).then(|| js::string_of(v));
    SxProxy {
        host,
        port: js::parse_int(&port, 10) as u16,
        username: text(&p["login"]),
        password: text(&p["password"]),
        port_id: p["id"].clone(),
    }
}

/// How `configure` or `set_mode` went.
#[derive(Clone, Debug, PartialEq)]
pub struct SxOutcome {
    pub ok: bool,
    pub error: Option<String>,
    pub mode: SxMode,
    pub proxy: Option<SxProxy>,
}

/// The sx.org key and the port provisioned with it, shared by the request path, the MITM handler and the TUI, so
/// that a change applies live.
pub struct SxManager {
    log: Rc<dyn Fn(&str)>,
    pub api_key: RefCell<Option<String>>,
    pub proxy: RefCell<Option<SxProxy>>,
    pub mode: Cell<SxMode>,
    /// End of the window in which a recent 429 counts, for mode `429`.
    rate_limited_until: Cell<f64>,
    /// Tests reach a self-signed upstream through this.
    pub tls_options: TlsOptions,
}

impl SxManager {
    pub fn new(log: impl Fn(&str) + 'static) -> Self {
        Self {
            log: Rc::new(log),
            api_key: RefCell::new(None),
            proxy: RefCell::new(None),
            mode: Cell::new(SxMode::Always),
            rate_limited_until: Cell::new(0.0),
            tls_options: TlsOptions::default(),
        }
    }

    pub fn is_provisioned(&self) -> bool {
        self.api_key.borrow().is_some() && self.proxy.borrow().is_some()
    }

    pub fn get_proxy(&self) -> Option<SxProxy> {
        self.proxy.borrow().clone()
    }

    /// The first attempt of a request: only `always` goes this way before anything has failed.
    pub fn use_by_default(&self) -> bool {
        self.is_provisioned() && self.mode.get() == SxMode::Always
    }

    /// A retry after a 429.
    pub fn use_on_429(&self) -> bool {
        self.is_provisioned() && self.mode.get() != SxMode::Off
    }

    /// A MITM connection carries many requests, so mode `429` takes this way only for a while after one.
    pub fn use_for_connect(&self) -> bool {
        self.use_on_429() && (self.mode.get() == SxMode::Always || self.is_recently_rate_limited())
    }

    pub fn note_rate_limited(&self, seconds: f64) {
        self.rate_limited_until.set(now_ms() + seconds.clamp(1.0, 300.0) * 1000.0);
    }

    pub fn is_recently_rate_limited(&self) -> bool {
        now_ms() < self.rate_limited_until.get()
    }

    fn outcome(&self, ok: bool, error: Option<String>) -> SxOutcome {
        SxOutcome { ok, error, mode: self.mode.get(), proxy: self.get_proxy() }
    }

    /// Set the key and the mode, and provision unless the mode is `off`.
    pub async fn configure(&self, api_key: Option<&str>, mode: SxMode) -> SxOutcome {
        self.mode.set(mode);
        let Some(key) = api_key.filter(|k| !k.is_empty()) else {
            self.disable();
            return self.outcome(false, Some("no API key".into()));
        };
        self.api_key.replace(Some(key.into()));
        if mode == SxMode::Off {
            self.proxy.replace(None);
            return self.outcome(true, None);
        }
        self.ensure_proxy().await
    }

    /// Switch the mode and keep the key; provision when turning on without a port.
    pub async fn set_mode(&self, mode: SxMode) -> SxOutcome {
        self.mode.set(mode);
        if mode == SxMode::Off {
            self.proxy.replace(None);
        } else if self.api_key.borrow().is_some() && self.proxy.borrow().is_none() {
            return self.ensure_proxy().await;
        }
        self.outcome(true, None)
    }

    /// Forget the key.
    pub fn disable(&self) {
        self.api_key.replace(None);
        self.proxy.replace(None);
    }

    async fn ensure_proxy(&self) -> SxOutcome {
        match self.provision().await {
            Ok(proxy) => {
                (self.log)(&format!("[TeamRouter] sx.org proxy ready: {}:{}", proxy.host, proxy.port));
                self.proxy.replace(Some(proxy));
                self.outcome(true, None)
            }
            Err(err) => {
                self.proxy.replace(None);
                (self.log)(&format!("[TeamRouter] sx.org provisioning failed: {}", err.message));
                self.outcome(false, Some(err.message.clone()))
            }
        }
    }

    /// Balance and traffic of the sx.org account, or `None`.
    pub async fn get_balance(&self) -> Option<Value> {
        let key = self.api_key.borrow().clone()?;
        sx_get("/v2/user/balance", &key, &[]).await.ok().filter(|r| js::truthy(&r["success"]))
    }

    /// Reuse an active port, else create a residential US one.
    pub async fn provision(&self) -> Result<SxProxy> {
        let key = self.api_key.borrow().clone().ok_or_else(|| Error::new("sx.org API key not set"))?;
        let list = sx_get("/v2/proxy/ports", &key, &[("per_page", "50")]).await?;
        let active = list["message"]["proxies"].as_array().into_iter().flatten().find(|p| {
            p["status"].as_f64() == Some(1.0) && ["login", "password", "proxy"].iter().all(|k| js::truthy(&p[k]))
        });
        if let Some(port) = active {
            return Ok(parse_port(port));
        }
        // type_id 1 is residential.
        let wanted = json!({"country_code": "US", "proxy_type_id": 1, "type_id": 1});
        let created = sx_post("/v2/proxy/create-port", &key, &wanted).await?;
        if !js::truthy(&created["success"]) || !js::truthy(&created["data"]) {
            let detail = if js::truthy(&created["errors"]) {
                js::stringify(&created["errors"])
            } else if js::truthy(&created["message"]) {
                js::string_of(&created["message"])
            } else {
                js::stringify(&created)
            };
            return Err(Error::new(format!("sx.org create-port failed: {detail}")));
        }
        Ok(parse_port(&created["data"]))
    }
}

#[cfg(test)]
mod tests;
