//! Relays on the client's own terms (`src/server.js`, 2234–2307, 2309–2456, 3370–3464, 3656–3751, 4720–4778):
//! absolute-form HTTP, the paths that belong to the client's own login, token refresh. No account is chosen and no
//! pooled credential leaves here.

use std::rc::Rc;

use indexmap::IndexSet;
use serde_json::{Value, json};
use url::{Position, Url};

use super::auth::resolve_client_auth;
use super::errors::describe_connect_error;
use super::errors::{Held, hold_body, refuse_oversized_response};
use super::forward::{is_connection_specific, is_hop_by_hop, is_proxy_forwarded_header};
use super::listener::{CLIENT_GONE, CORRELATION_HEADER, states_more_than};
use super::quota_headers::is_overage_header;
use super::upgrade::upgrade_target;
use crate::abort::AbortSignal;
use crate::account_manager::AccountManager;
use crate::console_error;
use crate::crypto::base64;
use crate::error::{Error, Result};
use crate::forward_target::{FORBIDDEN_FORWARD, forward_refusal, guarded_lookup};
use crate::js;
use crate::oauth_usage::oauth_usage;
use crate::provider::{
    DEFAULT_PROVIDER, intercept_hosts_for, provider_for_host, provider_for_path, provider_of, upstream_for,
};
use crate::sx::SxManager;
use crate::transport::client::{self, Agent, ClientRequest, Pool, RequestBody};
use crate::transport::net::{Lookup, unbracket};
use crate::transport::tls::TlsOptions;
use crate::transport::{ByteStream, Headers, Request, Response, parse_url};
use crate::upstream_fetch::{UPSTREAM_OVERLOADED, UpstreamOptions, sx_agent, upstream_fetch};

/// How long Node's global agent keeps an idle connection.
const IDLE_MS: f64 = 5_000.0;

thread_local! {
    /// The connections of the relays, apart from the pool of the forward path: no admission gate, no fleet proxy.
    static RELAYS: Rc<Pool> = Pool::new(TlsOptions::default(), Some(IDLE_MS));
    /// Those of the absolute-form relay, opened through the guarded resolver only.
    static FORWARDS: Rc<Pool> = Pool::new(TlsOptions::default(), Some(IDLE_MS));
}

fn error_body(kind: &str, message: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": message}})
}

/// The connection of a relay: through sx.org when that carries everything, else direct.
pub(super) fn relay_agent(sx: Option<&Rc<SxManager>>, target: &Url) -> Agent {
    match sx.filter(|sx| sx.use_by_default() && sx.is_provisioned()) {
        Some(sx) => sx_agent(sx, target),
        None => Agent::Pool(RELAYS.with(Clone::clone)),
    }
}

/// Send a client's request on, its body as it arrives.
///
/// A GET or HEAD goes without a body, and so without the length of one: announced but never sent, it would make the
/// upstream take the next request on the connection for that body. A request that brought none is not given an empty
/// chunked one either.
async fn send_on(
    req: &mut Request,
    target: Url,
    mut headers: Headers,
    agent: Agent,
    lookup: Option<Lookup>,
) -> Result<client::ClientResponse> {
    let framed = req.http_version_major >= 2
        || req.headers.contains("content-length")
        || req.headers.contains("transfer-encoding");
    let body = if matches!(req.method.as_str(), "GET" | "HEAD") || !framed {
        headers.remove("content-length");
        RequestBody::Empty
    } else {
        RequestBody::Stream(std::mem::replace(&mut req.body, ByteStream::empty()))
    };
    client::request(ClientRequest { url: target, method: req.method.clone(), headers, body, agent, lookup }).await
}

/// `upstreamRes.pipe(res)`. An upstream that dies in the middle cuts the client off as well: a relay left open would
/// keep a long-poll waiting on a channel that cannot deliver, and a client only reconnects when it is closed.
async fn pipe(mut body: ByteStream, res: &Response) {
    loop {
        let next = tokio::select! {
            biased;
            // The client left: dropping the body closes the upstream connection.
            () = res.closed() => return,
            next = body.next() => next,
        };
        match next {
            Some(Ok(chunk)) => {
                if !res.write(chunk).await {
                    return;
                }
            }
            Some(Err(_)) => return res.destroy(),
            None => return res.end(),
        }
    }
}

/// What the wait for a response head ended with; a client that leaves ends it as Node reports it.
async fn head_or_departure(
    sending: impl Future<Output = Result<client::ClientResponse>>,
    res: &Response,
) -> Result<client::ClientResponse> {
    let hang_up = || Error::coded("ECONNRESET", "socket hang up");
    tokio::select! {
        biased;
        () = res.closed() => Err(hang_up()),
        response = sending => response.map_err(|err| if res.client_gone() { hang_up() } else { err }),
    }
}

/// The answer's headers without those of the hop, and without the serving organization's billing state when asked.
fn client_bound(received: &Headers, strip_overage: bool, also: &[&str]) -> Headers {
    let mut headers = received.clone();
    headers.retain(|name| {
        !is_connection_specific(name) && !also.contains(&name) && !(strip_overage && is_overage_header(name))
    });
    headers
}

/// `scheme://user:pass@host` as the header Node's client makes of it.
fn url_credentials(target: &Url) -> Option<String> {
    let user = target.username();
    let password = target.password();
    if user.is_empty() && password.is_none() {
        return None;
    }
    let plain = |s: &str| js::decode_uri_component(s).unwrap_or_else(|_| s.into());
    Some(format!("Basic {}", base64(format!("{}:{}", plain(user), plain(password.unwrap_or(""))))))
}

/// Forward an absolute-form request (`GET http://host/path`, a tool that honours `HTTP_PROXY`) to its target, as a
/// transparent proxy: account logic is only for the hosts we manage, and those are HTTPS-only.
///
/// The target may not be this machine: `GET http://127.0.0.1:<our port>/teamclaude/status` would come back to our own
/// listener from a loopback socket and pass the key gate as a local caller. Refused by name here, and by resolved
/// address in the guarded lookup.
pub(super) async fn relay_http_forward(mut req: Request, res: Response, strip_overage: bool, proxy_config: &Value) {
    let Ok(target) = parse_url(&req.url) else {
        return res.send_json(400, &error_body("invalid_request_error", "Malformed forward-proxy URL"));
    };
    let host = target[Position::BeforeHost..Position::AfterPort].to_string();
    let refuse = |why: &str| {
        console_error!("[TeamClaude] HTTP forward to {host} refused: {why}");
        if res.headers_sent() {
            return res.destroy();
        }
        res.send_json(403, &error_body("permission_error", &format!("Forward to {host} refused: {why}")));
    };
    let listener = req.socket.listener.clone();
    if let Some(why) = forward_refusal(unbracket(target.host_str().unwrap_or("")), None, listener.as_deref()) {
        return refuse(&why);
    }

    let mut headers = req.headers.clone();
    // `x-api-key` may be meant for this proxy or for the destination: ours is consumed, any other goes on. With no
    // usable key configured every value would count as ours, so it stays.
    let ours = headers.get("x-api-key").is_some_and(|key| {
        !resolve_client_auth(proxy_config, None).ok && resolve_client_auth(proxy_config, Some(key)).ok
    });
    headers.retain(|name| {
        !is_hop_by_hop(name)
            && !is_proxy_forwarded_header(name)
            && name != "proxy-connection"
            && !(ours && name == "x-api-key")
    });
    if let Some(credentials) = url_credentials(&target).filter(|_| !headers.contains("authorization")) {
        headers.set("authorization", credentials);
    }

    let agent = Agent::Pool(FORWARDS.with(Clone::clone));
    let sending = send_on(&mut req, target, headers, agent, Some(guarded_lookup(listener)));
    match head_or_departure(sending, &res).await {
        Ok(upstream) => {
            res.write_head(upstream.status, client_bound(&upstream.headers, strip_overage, &[]));
            pipe(upstream.body, &res).await;
        }
        Err(err) if err.is(FORBIDDEN_FORWARD) => refuse(&err.message),
        Err(err) => {
            console_error!("[TeamClaude] HTTP forward to {host} failed: {}", describe_connect_error(&err));
            res.send_json(502, &error_body("proxy_error", "Upstream unreachable"));
        }
    }
}

/// Paths that go out with the client's own credential, never a pooled token.
///
/// They are about the person signed in to the client: identity and files (`/api/oauth/`), artifacts, the claude.ai
/// connector list, Remote Control and its environments and sessions, trusted devices, privacy consents. Under a pooled
/// token Claude Code takes itself for the rotated account, the machine is registered under another organization, and an
/// inference-only token draws a 401 there that would take a good account out of rotation.
///
/// Each ends in `/`, which stops the match at a segment boundary; the collection itself (`/v1/sessions`) matches too.
const CLIENT_CREDENTIAL_PATHS: [&str; 11] = [
    "/api/auth/trusted_devices/",
    "/v1/privacy-consents/",
    "/v1/code/",
    "/api/oauth/",
    "/api/frame/",
    "/api/artifacts/",
    "/v1/mcp_servers/",
    "/v1/environments/",
    "/v1/sessions/",
    "/v2/session_ingress/",
    "/v2/ccr-sessions/",
];

/// Bootstrap, policy, feature flags and registry: the client's login by default, since the answer describes whoever
/// asks. `proxy.controlPlane: "pool"` sends them through account selection, for a login on a lighter plan than the
/// pool's.
const CONTROL_PLANE_PATHS: [&str; 8] = [
    "/api/claude_cli/",
    "/api/claude_code/policy_limits/",
    "/api/claude_code_grove/",
    "/api/claude_code_penguin_mode/",
    "/api/eval/",
    "/api/eval-authed/",
    "/mcp-registry/v0/servers/",
    "/api/web/domain_info/",
];

/// Whether a classified path goes out on the client's own credential.
pub(super) fn is_client_credential_path(path: &str, config: &Value) -> bool {
    let under = |prefixes: &[&str]| prefixes.iter().any(|p| path.starts_with(p) || p.strip_suffix('/') == Some(path));
    under(&CLIENT_CREDENTIAL_PATHS) || (config["proxy"]["controlPlane"] != "pool" && under(&CONTROL_PLANE_PATHS))
}

/// The host inside an authority (`chatgpt.com:443`, `CHATGPT.COM.`).
fn host_of_authority(authority: &str) -> Option<String> {
    let url = parse_url(&format!("http://{authority}")).ok().filter(|_| !authority.is_empty())?;
    let host = url.host_str()?;
    Some(host.strip_suffix('.').unwrap_or(host).to_string()).filter(|h| !h.is_empty())
}

/// Where a request that came in on another provider's intercepted host, but is not that provider's inference, goes on
/// the client's own login; `None` when the request is ours to route.
///
/// MITM ends every intercepted host in one place and the path alone decides the route, so whatever else a Codex client
/// asks of chatgpt.com would go to api.anthropic.com with a pooled Claude token. The origin is the one that provider's
/// accounts are reached at. Only a host this config intercepts counts, and never the default provider's.
pub(super) fn client_passthrough_origin(
    authority: Option<&str>,
    url: &str,
    config: &Value,
    manager: &AccountManager,
) -> Option<String> {
    let host = host_of_authority(authority?)?;
    let provider = provider_for_host(&host).filter(|p| *p != DEFAULT_PROVIDER)?;
    if !intercept_hosts_for(&config["accounts"]).contains(&host.as_str())
        || provider_for_path(if url.is_empty() { "/" } else { url }) == provider
    {
        return None;
    }
    let sample = manager.list().into_iter().find(|a| a.with(provider_of) == provider);
    Some(match sample {
        Some(account) => account.with(|a| upstream_for(a, None)),
        None => provider.upstream().into(),
    })
}

/// The client's headers as they go upstream on its own credential. `x-api-key` is what it showed to this proxy, and
/// the operator's key is none of an upstream's business. `strip`: the usage-dimension headers.
fn client_credential_headers(received: &Headers, strip: &IndexSet<String>) -> Headers {
    let mut headers = received.clone();
    headers.retain(|name| {
        !is_hop_by_hop(name)
            && !is_proxy_forwarded_header(name)
            && !matches!(name, "accept-encoding" | "x-api-key")
            && !strip.contains(name)
    });
    headers
}

/// Relay a request with the client's own headers and credential, both bodies as they arrive and without a deadline:
/// Remote Control's event stream is a long-poll whose head may take minutes.
pub(super) async fn relay_stream(
    mut req: Request,
    res: &Response,
    upstream: &str,
    sx: Option<&Rc<SxManager>>,
    strip_overage: bool,
    strip: &IndexSet<String>,
) {
    // Held to the upstream's origin: the URL is glued together, and what follows the host must not become part of it.
    let Some(target) = upgrade_target(upstream, &req.url) else {
        return res.send_json(502, &error_body("proxy_error", "Internal proxy error"));
    };
    let headers = client_credential_headers(&req.headers, strip);
    let agent = relay_agent(sx, &target);
    let sending = send_on(&mut req, target, headers, agent, None);
    match head_or_departure(sending, res).await {
        Ok(answer) => {
            let dropped = ["content-encoding", "content-length", CORRELATION_HEADER];
            res.write_head(answer.status, client_bound(&answer.headers, strip_overage, &dropped));
            pipe(answer.body, res).await;
        }
        Err(err) => {
            console_error!("[TeamClaude] Remote Control relay error: {}", describe_connect_error(&err));
            res.send_json(502, &error_body("proxy_error", "Upstream unreachable"));
        }
    }
}

/// Refuse a request whose body ran past the cap. The 413 goes first: cutting the connection at once would race it off
/// the socket, and merely ending the answer would leave the rest of the body to be read.
pub(super) async fn refuse_oversized_body(req: &Request, res: &Response) {
    if !res.headers_sent() {
        res.set_header("connection", "close");
        res.send_json(413, &error_body("invalid_request_error", "Request body too large"));
        res.closed().await;
    }
    req.destroy();
}

/// Relay a token exchange: the body as it is, of the headers only content-type, accept and user-agent (one configured
/// as a usage dimension counts as not sent), no credential of ours. The answer is held whole; one past the limit is a
/// 502, since a token answer is a few hundred bytes.
pub(super) async fn relay_raw(
    mut req: Request,
    res: &Response,
    upstream: &str,
    sx: Option<&Rc<SxManager>>,
    max_body_bytes: f64,
    strip_overage: bool,
    strip: &IndexSet<String>,
) {
    if states_more_than(&req.headers, max_body_bytes) {
        return refuse_oversized_body(&req, res).await;
    }
    let mut body = Vec::new();
    while let Some(chunk) = req.body.next().await {
        // The client cancelled in the middle of its body.
        let Ok(chunk) = chunk else { return res.destroy() };
        if (body.len() + chunk.len()) as f64 > max_body_bytes {
            return refuse_oversized_body(&req, res).await;
        }
        body.extend_from_slice(&chunk);
    }
    let sent = |name: &str, default: &str| {
        let value = req.headers.get(name).filter(|v| !v.is_empty() && !strip.contains(name));
        value.unwrap_or(default).to_string()
    };
    let options = UpstreamOptions {
        method: req.method.clone(),
        headers: [
            ("content-type", sent("content-type", "application/json")),
            ("accept", sent("accept", "application/json")),
            ("user-agent", sent("user-agent", "node")),
        ]
        .into_iter()
        .collect(),
        body: (!body.is_empty()).then(|| body.into()),
        ..UpstreamOptions::default()
    };
    let use_sx = sx.is_some_and(|sx| sx.use_by_default());
    let answered = async {
        let answer = upstream_fetch(&format!("{upstream}{}", req.url), options, sx, use_sx).await?;
        Ok::<_, Error>((answer.status, answer.headers, hold_body(answer.body).await?))
    };
    match answered.await {
        Ok((status, headers, Held::Whole(body))) => {
            // The body is plain, since no encoding was asked for, so neither its encoding nor its length may be said.
            let dropped = ["content-encoding", "content-length", CORRELATION_HEADER];
            res.write_head(status, client_bound(&headers, strip_overage, &dropped));
            res.end_with(body);
        }
        Ok((_, _, Held::Larger(body))) => refuse_oversized_response(res, body, "Token refresh passthrough"),
        Err(err) => {
            console_error!("[TeamClaude] Raw relay error: {}", describe_connect_error(&err));
            if !res.headers_sent() {
                res.send_json(502, &error_body("proxy_error", "Upstream unreachable"));
            }
        }
    }
}

/// How `relay_on_client_credential` is to send, from the request's context.
pub(super) struct ClientRetry<'a> {
    pub sx: Option<&'a Rc<SxManager>>,
    /// This attempt's choice of sx.org.
    pub use_sx: bool,
    pub signal: &'a AbortSignal,
    pub strip_overage: bool,
    pub strip: &'a IndexSet<String>,
}

/// What became of it, for the request's context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ClientRetried {
    pub status: u16,
    /// The client left; nobody was answered.
    pub abandoned: bool,
    pub upstream_request_id: Option<String>,
}

/// A GET the pooled token had no scope for, sent once on the client's own credential. An ordinary request, so it takes
/// the forward path's transport (admission, the fleet's proxy, the head's deadline) and is held whole.
pub(super) async fn relay_on_client_credential(
    req: &Request,
    res: &Response,
    upstream: &str,
    how: ClientRetry<'_>,
) -> ClientRetried {
    let options = UpstreamOptions {
        method: "GET".into(),
        headers: client_credential_headers(&req.headers, how.strip),
        signal: Some(how.signal.clone()),
        redirect: Some(crate::transport::fetch::Redirect::Manual),
        ..UpstreamOptions::default()
    };
    let answered = async {
        let answer = upstream_fetch(&format!("{upstream}{}", req.url), options, how.sx, how.use_sx).await?;
        Ok::<_, Error>((answer.status, answer.headers, hold_body(answer.body).await?))
    };
    match answered.await {
        Ok((status, headers, Held::Whole(body))) => {
            let dropped = ["content-encoding", "content-length"];
            res.write_head(status, client_bound(&headers, how.strip_overage, &dropped));
            res.end_with(body);
            let upstream_request_id = headers.get("request-id").map(str::to_string);
            ClientRetried { status, abandoned: false, upstream_request_id }
        }
        Ok((_, _, Held::Larger(body))) => {
            refuse_oversized_response(res, body, "Client-credential relay");
            ClientRetried { status: 502, ..ClientRetried::default() }
        }
        Err(err) if err.is(CLIENT_GONE) => ClientRetried { status: 499, abandoned: true, ..ClientRetried::default() },
        Err(err) => {
            console_error!("[TeamClaude] Client-credential relay error: {}", describe_connect_error(&err));
            let overloaded = err.is(UPSTREAM_OVERLOADED);
            let status = if overloaded { 503 } else { 502 };
            if !res.headers_sent() && !res.client_gone() {
                let error = if overloaded {
                    res.set_header("retry-after", "1");
                    error_body("overloaded_error", "Proxy upstream queue is full; retry shortly.")
                } else {
                    error_body("proxy_error", "Upstream unreachable")
                };
                res.send_json(status, &error);
            }
            ClientRetried { status, ..ClientRetried::default() }
        }
    }
}

/// `GET /api/oauth/usage`, answered from the pool: Claude Code asks its base URL for the subscription's usage, and a
/// relay would describe the client's own login instead.
pub(super) fn send_oauth_usage(manager: &AccountManager, res: &Response) {
    res.write_head(200, [("content-type", "application/json")]);
    res.end_with(js::stringify_indent(&oauth_usage(&manager.get_quota_summary()), 2));
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
