//! The outgoing proxy of the whole host (`src/upstream-proxy.js`): the plain corporate case, where nothing gets
//! out except through an HTTP CONNECT proxy.
//!
//! Not `config.proxy`, which is the local server, and not `config.sx`, a paid provider with a routing policy of
//! its own. When a request is sent through sx.org, or an account has a proxy of its own, this one does not apply.

use std::cell::RefCell;
use std::net::Ipv4Addr;
use std::rc::Rc;

use serde_json::Value;

use crate::account_routing::mask_routing_url;
use crate::brand::env_var_in;
use crate::env;
use crate::error::{Error, Result};
use crate::js::{self, decode_uri_component, encode_uri_component};
use crate::sx::{CONNECT_TIMEOUT_MS, ConnectTunnel, connect_through_proxy, handshake_over_tunnel};
use crate::transport::client::Agent;
use crate::transport::parse_url;
use crate::transport::tls::TlsOptions;

/// An HTTP CONNECT proxy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Whether `s` starts with `scheme://`.
pub(crate) fn has_scheme(s: &str) -> bool {
    s.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    })
}

/// The port as written after the host of a URL with a scheme: `None` when there is none, or an empty one.
/// `URL.port` hides a port that equals the scheme's default, so `http://proxy:80` would become port 8080.
pub(crate) fn written_port(url: &str) -> Option<&str> {
    let authority = url.split_once("://").map_or(url, |(_, rest)| rest).split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, rest)| rest);
    let port = if host_port.starts_with('[') {
        host_port.rsplit_once("]:").map(|(_, port)| port)
    } else {
        host_port.rsplit_once(':').map(|(_, port)| port)
    };
    port.filter(|p| !p.is_empty())
}

/// Parse a proxy URL: `http://host:port`, with or without `user:pass@`, or a bare `host:port`. `None` for empty
/// input; an error for a value that cannot be used, so that a typo shows at start-up.
pub fn parse_proxy_url(value: &str) -> Result<Option<Proxy>> {
    let raw = js::trim(value);
    if raw.is_empty() {
        return Ok(None);
    }
    // These texts reach the log, and the value may hold the proxy's password.
    let shown = mask_routing_url(raw);
    let with_scheme = if has_scheme(raw) { raw.to_string() } else { format!("http://{raw}") };
    let url = parse_url(&with_scheme).map_err(|_| Error::new(format!("invalid proxy URL: {shown}")))?;
    match url.scheme() {
        "http" => {}
        // Nothing here speaks TLS to the proxy: the credentials would go out in the clear to port 443.
        "https" => {
            return Err(Error::new(format!(
                "unsupported proxy protocol \"https\" (TLS to the proxy itself is not supported; use http://host:port — the tunnel through it is still end-to-end TLS): {shown}"
            )));
        }
        other => return Err(Error::new(format!("unsupported proxy protocol \"{other}\" (only http): {shown}"))),
    }
    let host = url.host_str().filter(|h| !h.is_empty());
    let host = host.ok_or_else(|| Error::new(format!("proxy URL has no host: {shown}")))?;
    let port = match written_port(&with_scheme) {
        None => 8080,
        Some(text) => text
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| Error::new(format!("proxy URL has an invalid port: {shown}")))?,
    };
    let decoded = |part: Option<&str>| part.filter(|p| !p.is_empty()).map(decode_uri_component).transpose();
    Ok(Some(Proxy {
        host: host.to_string(),
        port,
        username: decoded(Some(url.username()))?,
        password: decoded(url.password())?,
    }))
}

/// The proxy as a URL to store, credentials included. Never for a log or the screen; see `describe_proxy`.
pub fn proxy_to_url(proxy: &Proxy) -> String {
    let auth = match (&proxy.username, &proxy.password) {
        (Some(user), Some(password)) => format!("{}:{}@", encode_uri_component(user), encode_uri_component(password)),
        (Some(user), None) => format!("{}@", encode_uri_component(user)),
        _ => String::new(),
    };
    format!("http://{auth}{}:{}", proxy.host, proxy.port)
}

/// The proxy with its password masked, for logs and the TUI.
pub fn describe_proxy(proxy: Option<&Proxy>) -> String {
    let Some(proxy) = proxy else { return "none".into() };
    let auth = proxy.username.as_ref().map_or_else(String::new, |user| format!("{user}:***@"));
    format!("http://{auth}{}:{}", proxy.host, proxy.port)
}

/// `NO_PROXY` as everyone implements it: a comma-separated list of suffixes on label boundaries, a leading dot
/// and a port ignored, `*` for everything.
pub fn bypasses_proxy(hostname: &str, no_proxy: Option<&str>) -> bool {
    let Some(no_proxy) = no_proxy.filter(|_| !hostname.is_empty()) else { return false };
    let host = hostname.to_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    no_proxy.split(',').any(|raw| {
        let entry = js::trim(raw).to_lowercase();
        let entry = match entry.rsplit_once(':') {
            Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => entry.as_str(),
        };
        let entry = entry.strip_prefix('.').unwrap_or(entry);
        let entry = entry.strip_suffix('.').unwrap_or(entry);
        entry == "*" || (!entry.is_empty() && (host == entry || host.ends_with(&format!(".{entry}"))))
    })
}

// ── Self-proxy guard ─────────────────────────────────────────
//
// `teamclaude env` exports an HTTPS_PROXY that points at this very server, so a server or a command started from
// that shell inherits itself as its outgoing proxy. Nothing fails: our own listener answers, with whichever
// account is selected, and a quota probe then stores one account's numbers under every account. A proxy that is
// this listener is therefore dropped and reported, whoever set it.

/// An address a server listens on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenAddress {
    pub host: String,
    pub port: u16,
}

/// Lower case, without brackets and root dot.
fn normalize_host(host: &str) -> String {
    let h = js::trim(host).to_lowercase();
    let h = h.strip_prefix('[').unwrap_or(&h);
    let h = h.strip_suffix(']').unwrap_or(h);
    h.strip_suffix('.').unwrap_or(h).to_string()
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "::1" | "0:0:0:0:0:0:0:1") || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// Where this program's own server listens, by the rule the server binds with. `None` when the config has no
/// port: assuming one would drop somebody's proxy that happens to use it.
pub fn local_listener(config: &Value) -> Option<ListenAddress> {
    local_listener_in(config, &env::var)
}

/// `local_listener` with another environment.
pub fn local_listener_in(config: &Value, get: &dyn Fn(&str) -> Option<String>) -> Option<ListenAddress> {
    let port = &config["proxy"]["port"];
    if port.is_null() {
        return None;
    }
    let port = js::number_of(port);
    if !js::is_integer(port) || !(1.0..=65535.0).contains(&port) {
        return None;
    }
    let host = env_var_in("HOST", get)
        .filter(|h| !h.is_empty())
        .or_else(|| config["proxy"]["host"].as_str().filter(|h| !h.is_empty()).map(str::to_string))
        .unwrap_or_else(|| "127.0.0.1".into());
    Some(ListenAddress { host, port: port as u16 })
}

/// Whether sending through `host:port` comes straight back to `listener`.
pub fn is_self_proxy(host: &str, port: u16, listener: Option<&ListenAddress>) -> bool {
    let Some(listener) = listener.filter(|l| l.port == port) else { return false };
    let target = normalize_host(host);
    let bind = normalize_host(&listener.host);
    // Beyond equality only loopback is claimed: which LAN addresses are ours is not known here.
    target == bind
        || (is_loopback_host(&target) && (matches!(bind.as_str(), "0.0.0.0" | "::" | "*") || is_loopback_host(&bind)))
}

/// The outgoing proxy in force and where it came from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedProxy {
    pub proxy: Option<Proxy>,
    /// `config`, `env:<name>`, `none`, `disabled`, or `self` for one that was dropped.
    pub source: String,
    pub no_proxy: Option<String>,
    /// The dropped proxy and its source.
    pub ignored: Option<(Proxy, String)>,
}

/// The proxy setting: the config first, then the usual environment variables. `upstreamProxy: false` opts out.
pub fn resolve_upstream_proxy(config: &Value) -> Result<ResolvedProxy> {
    resolve_upstream_proxy_in(config, &env::var)
}

/// `resolve_upstream_proxy` with another environment.
pub fn resolve_upstream_proxy_in(config: &Value, get: &dyn Fn(&str) -> Option<String>) -> Result<ResolvedProxy> {
    let setting = &config["upstreamProxy"];
    if *setting == Value::Bool(false) {
        return Ok(ResolvedProxy { source: "disabled".into(), ..ResolvedProxy::default() });
    }
    let no_proxy = match &config["noProxy"] {
        Value::Null => get("NO_PROXY").or_else(|| get("no_proxy")),
        value => Some(js::string_of(value)),
    };
    let listener = local_listener_in(config, get);
    let using = |proxy: Option<Proxy>, source: String| match proxy {
        Some(proxy) if is_self_proxy(&proxy.host, proxy.port, listener.as_ref()) => ResolvedProxy {
            proxy: None,
            source: "self".into(),
            no_proxy: no_proxy.clone(),
            ignored: Some((proxy, source)),
        },
        proxy => ResolvedProxy { proxy, source, no_proxy: no_proxy.clone(), ignored: None },
    };
    if js::truthy(setting) {
        return Ok(using(parse_proxy_url(setting.as_str().unwrap_or(""))?, "config".into()));
    }
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Some(value) = get(name).filter(|v| !v.is_empty()) {
            return Ok(using(parse_proxy_url(&value)?, format!("env:{name}")));
        }
    }
    Ok(ResolvedProxy { source: "none".into(), no_proxy, ..ResolvedProxy::default() })
}

/// How a dropped self-proxy reads in a log line or the TUI.
pub fn describe_self_proxy(resolved: &ResolvedProxy) -> Option<String> {
    let (proxy, source) = resolved.ignored.as_ref().filter(|_| resolved.source == "self")?;
    let from = source.strip_prefix("env:").unwrap_or("the config");
    Some(format!("ignored {} from {from} — that address is this server", describe_proxy(Some(proxy))))
}

// ── The setting in force ─────────────────────────────────────

thread_local! {
    /// One for the process: it says how this host reaches the network, so every outgoing path agrees on it.
    static CURRENT: RefCell<Option<Rc<ResolvedProxy>>> = const { RefCell::new(None) };
}

pub fn set_upstream_proxy(resolved: ResolvedProxy) -> Rc<ResolvedProxy> {
    let resolved = Rc::new(resolved);
    CURRENT.set(Some(resolved.clone()));
    resolved
}

/// The setting in force; read from the environment alone while nothing has set it, so that a command that never
/// loads a config honours HTTPS_PROXY too. A bad value there means no proxy; start-up reports it.
pub fn get_upstream_proxy() -> Rc<ResolvedProxy> {
    if let Some(current) = CURRENT.with_borrow(Clone::clone) {
        return current;
    }
    set_upstream_proxy(
        resolve_upstream_proxy(&Value::Null)
            .unwrap_or_else(|_| ResolvedProxy { source: "none".into(), ..ResolvedProxy::default() }),
    )
}

/// Forget it. Tests only.
pub fn reset_upstream_proxy() {
    CURRENT.set(None);
}

/// The proxy for `hostname`, `None` when it is reached directly.
pub fn proxy_for_host(hostname: &str) -> Option<Proxy> {
    let current = get_upstream_proxy();
    let proxy = current.proxy.as_ref()?;
    (!bypasses_proxy(hostname, current.no_proxy.as_deref())).then(|| proxy.clone())
}

/// Where a tunnel leads, and whether TLS starts inside it.
#[derive(Clone, Debug)]
pub struct TunnelTarget {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub tls_options: TlsOptions,
}

/// An agent whose connections are tunnels through `proxy`; each serves one request.
pub fn proxy_agent(proxy: &Proxy, target: TunnelTarget) -> Agent {
    let tunnel = ConnectTunnel {
        proxy_host: proxy.host.clone(),
        proxy_port: proxy.port,
        auth: proxy.username.as_ref().map(|user| format!("{user}:{}", proxy.password.as_deref().unwrap_or(""))),
        target_host: target.host.clone(),
        target_port: target.port,
        timeout_ms: CONNECT_TIMEOUT_MS,
        label: "upstream proxy".into(),
    };
    Agent::Once(Rc::new(move || {
        let (tunnel, target) = (tunnel.clone(), target.clone());
        Box::pin(async move {
            let socket = connect_through_proxy(&tunnel).await?;
            if target.tls {
                handshake_over_tunnel(socket, &target.host, &target.tls_options, CONNECT_TIMEOUT_MS).await
            } else {
                Ok(Box::new(socket) as _)
            }
        })
    }))
}

#[cfg(test)]
mod tests;
