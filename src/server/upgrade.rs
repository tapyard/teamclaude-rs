//! WebSocket upgrades (`src/server.js`, 3466–3654: `resolveUpgradeAuth`, `upgradeTarget`, `relayUpgrade`).
//!
//! An upgrade never reaches the request handler, so it has a key gate and a relay of its own. It carries the client's
//! own headers and no pooled credential.

use std::cell::RefCell;
use std::rc::Rc;

use indexmap::IndexSet;
use serde_json::Value;
use url::Url;

use super::auth::{ClientAuth, authorize_base_url_client, is_local_host_header, loopback_exempt};
use super::errors::describe_connect_error;
use super::forward::{is_connection_specific, is_hop_by_hop, is_proxy_forwarded_header};
use super::quota_headers::is_overage_header;
use super::relay::relay_agent;
use crate::client_usage::{ClientUsageTracker, UsageCounters};
use crate::clock::now_ms;
use crate::console::LineFn;
use crate::console_error;
use crate::js;
use crate::safe_text::{SAFE_LINE_MAX, safe_line};
use crate::sx::SxManager;
use crate::transport::client::{self, ClientRequest, RequestBody};
use crate::transport::io::{FirstEnd, splice};
use crate::transport::{Handshake, Headers, Request, parse_url};

/// The key gate of an upgrade: `x-api-key` or a bearer, as on the request path. A key in `Sec-WebSocket-Protocol` is
/// not taken: that header goes upstream, and it can offer thousands of guesses at once.
///
/// The loopback exemption has the request path's two conditions. A page can open a WebSocket to 127.0.0.1 with no CORS
/// check at all; what it cannot forge is `Origin`, nor `Host`, which a rebound name leaves naming the attacker.
pub fn resolve_upgrade_auth(req: &mut Request, proxy_config: &Value, bound_host: Option<&str>) -> ClientAuth {
    let auth = authorize_base_url_client(&mut req.headers, proxy_config);
    if auth.ok || !loopback_exempt(&req.headers, req.socket.remote_address.as_deref(), proxy_config) {
        return auth;
    }
    let bound = bound_host.filter(|h| !h.is_empty()).or_else(|| proxy_config["host"].as_str());
    if let Some(origin) = req.headers.get("origin").filter(|o| !o.is_empty()) {
        let Ok(url) = parse_url(origin) else { return auth };
        // An origin without a host (`file://`) is an empty one, which passes as a missing Host does.
        if !is_local_host_header(url.host_str(), bound) {
            return auth;
        }
    }
    if !is_local_host_header(req.headers.get("host"), bound) {
        return auth;
    }
    ClientAuth { ok: true, ..ClientAuth::default() }
}

/// The URL `url` stands for on `upstream`, or `None` when it cannot be relayed there.
///
/// Origin form only (`//host` and `/\host` name a host), and held to the upstream's origin. The two are glued together
/// because an upstream may have a path of its own; with one that ends in a port the glue would otherwise run a crafted
/// target into the port, or into the host.
pub fn upgrade_target(upstream: &str, url: &str) -> Option<Url> {
    if !url.starts_with('/') || url[1..].starts_with(['/', '\\']) {
        return None;
    }
    let base = parse_url(upstream).ok()?;
    let target = parse_url(&format!("{upstream}{url}")).ok()?;
    (target.origin() == base.origin()).then_some(target)
}

/// What a relayed channel is booked and logged as, and which headers stay here.
pub struct UpgradeOptions {
    /// The client key that authenticated the handshake.
    pub client: Option<String>,
    pub client_usage: Option<Rc<RefCell<ClientUsageTracker>>>,
    pub log: LineFn,
    pub strip_overage: bool,
    /// The usage-dimension headers.
    pub strip: IndexSet<String>,
}

/// The handshake's headers as they go upstream. `connection` and `upgrade` are the handshake; everything else of the
/// hop to us stays, `proxy-authorization` first of all, and so does `x-api-key`. The handshake's own names go even when
/// a usage dimension is configured on one.
fn handshake_headers(received: &Headers, strip: &IndexSet<String>) -> Headers {
    let mut headers = received.clone();
    headers.retain(|name| {
        if matches!(name, "connection" | "upgrade") {
            return true;
        }
        // No body goes with a handshake, so no length of one either.
        !matches!(name, "x-api-key" | "proxy-connection" | "content-length")
            && !is_proxy_forwarded_header(name)
            && !is_hop_by_hop(name)
            && (name.starts_with("sec-websocket-") || !strip.contains(name))
    });
    headers
}

/// A response head on a raw socket. The lines are joined, so that no headers at all leave no blank line inside.
fn raw_head(status: u16, reason: &str, headers: &Headers, last: Option<&str>) -> String {
    let mut lines = vec![format!("HTTP/1.1 {status} {reason}")];
    lines.extend(headers.iter().map(|(name, value)| format!("{name}: {value}")));
    lines.extend(last.map(str::to_string));
    lines.join("\r\n") + "\r\n\r\n"
}

/// Relay a WebSocket handshake and then its bytes, until either side is done. The channel is booked to its client only
/// once upstream accepts; a refusal is passed on with its status.
pub async fn relay_upgrade(handshake: Handshake, upstream: &str, sx: Option<&Rc<SxManager>>, options: UpgradeOptions) {
    let Handshake { request, mut socket } = handshake;
    let log = &options.log;
    let Some(target) = upgrade_target(upstream, &request.url) else {
        let shown = js::stringify(&Value::String(safe_line(&request.url, 128)));
        log(&format!("[TeamRouter] WebSocket upgrade refused: request target {shown} is not a path on the upstream"));
        return socket.refuse("400 Bad Request").await;
    };
    let tag = options.client.as_deref().map_or_else(String::new, |c| format!("[{}] ", safe_line(c, 64)));
    let path = safe_line(&request.url, SAFE_LINE_MAX);
    let sending = client::request(ClientRequest {
        method: request.method.clone(),
        headers: handshake_headers(&request.headers, &options.strip),
        body: RequestBody::Empty,
        agent: relay_agent(sx, &target),
        lookup: None,
        url: target,
    });
    let answer = tokio::select! {
        answer = sending => answer,
        // Nobody is left to connect.
        () = socket.hung_up() => return,
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err(err) => {
            console_error!("[TeamRouter] Remote Control WebSocket relay error: {}", describe_connect_error(&err));
            return;
        }
    };
    let mut headers = answer.headers;
    headers.retain(|name| !(options.strip_overage && is_overage_header(name)));
    let Some(upgrade) = answer.upgrade else {
        log(&format!("[TeamRouter] {tag}WebSocket {path} refused by upstream ({})", answer.status));
        headers.retain(|name| !is_connection_specific(name) && name != "content-length");
        let head = raw_head(answer.status, &answer.status_text, &headers, Some("Connection: close"));
        return socket.end_with(&head).await;
    };
    let Ok(far) = upgrade.socket().await else { return };
    socket.write_text(&raw_head(answer.status, &answer.status_text, &headers, None)).await;
    if let (Some(usage), Some(client)) = (&options.client_usage, options.client.as_deref()) {
        usage.borrow_mut().record(client, UsageCounters { connections: 1.0, ..UsageCounters::default() });
    }
    let opened = now_ms();
    log(&format!("[TeamRouter] {tag}WebSocket {path} connected"));
    // Either side hanging up ends both: a half-open socket would stay for ever.
    splice(socket, far, FirstEnd::Close, None).await;
    let seconds = js::to_fixed((now_ms() - opened) / 1000.0, 1);
    log(&format!("[TeamRouter] {tag}WebSocket {path} closed ({seconds}s)"));
}

#[cfg(test)]
#[path = "upgrade_tests.rs"]
mod tests;
