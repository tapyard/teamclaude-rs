//! Requests to upstreams (`src/upstream-fetch.js`): the pooled HTTP/1.1 path with its admission gate and head
//! deadline, and the choice between direct, an account's own proxy, sx.org and the fleet's proxy.
//!
//! HTTP/1.1 with a connection per request, not one h2 connection: concurrent uploads of a megabyte of context
//! would queue behind h2's shared flow-control window, and a small request with them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::task::{Context, Poll};

use bytes::Bytes;
use url::Url;

use crate::abort::{AbortSignal, aborted};
use crate::account_routing::{RoutingProxy, routing_agent};
use crate::admission_gate::{AdmissionGate, DEFAULT_MAX_QUEUE, DEFAULT_QUEUE_TIMEOUT_MS};
use crate::brand::{env_number, env_var};
use crate::clock::{self, MAX_TIMER_MS};
use crate::error::{Error, Result};
use crate::js;
use crate::sx::{SxManager, tunnel_tls};
use crate::transport::client::{self, Agent, ClientRequest, RequestBody, port_of};
use crate::transport::fetch::{self, FetchOptions, FetchResponse, Redirect, abort_with, fetch};
use crate::transport::tls::TlsOptions;
use crate::transport::{ByteSource, ByteStream, Headers, Parts, parse_url};
use crate::upstream_proxy::{TunnelTarget, proxy_agent, proxy_for_host};

pub const DEFAULT_UPSTREAM_MAX_SOCKETS: usize = 256;
pub const DEFAULT_UPSTREAM_MAX_QUEUE: usize = DEFAULT_MAX_QUEUE;
pub const DEFAULT_UPSTREAM_QUEUE_TIMEOUT_MS: f64 = DEFAULT_QUEUE_TIMEOUT_MS;

/// How long to wait for a response head before the connection counts as dead. Only for the head: a body may
/// stream for minutes. Order of precedence: the call's own, `TEAMROUTER_UPSTREAM_HEADERS_TIMEOUT_MS`, the
/// caller's default (a provider may know its own to be slower), this.
pub const DEFAULT_HEADERS_TIMEOUT_MS: f64 = 120_000.0;

pub const HEADERS_TIMEOUT: &str = "TEAMCLAUDE_HEADERS_TIMEOUT";
/// The proxy itself is saturated; no account is to blame, so nothing rotates.
pub const UPSTREAM_OVERLOADED: &str = "TEAMCLAUDE_UPSTREAM_OVERLOADED";

fn positive_int(n: f64, fallback: f64) -> f64 {
    if js::is_safe_integer(n) && n > 0.0 { n } else { fallback }
}

/// The deadline for a response head; see `DEFAULT_HEADERS_TIMEOUT_MS`.
pub fn resolve_headers_timeout(per_call: Option<f64>, fallback: Option<f64>) -> f64 {
    if let Some(ms) = per_call {
        return ms;
    }
    let set = env_number("UPSTREAM_HEADERS_TIMEOUT_MS");
    // A larger delay than a timer holds is read as the longest one.
    if set > 0.0 {
        set.min(MAX_TIMER_MS)
    } else {
        positive_int(fallback.unwrap_or(f64::NAN), DEFAULT_HEADERS_TIMEOUT_MS)
    }
}

/// The options of `upstream_fetch`.
#[derive(Clone, Default)]
pub struct UpstreamOptions {
    /// `GET` when empty.
    pub method: String,
    pub headers: Headers,
    pub body: Option<Parts>,
    pub signal: Option<AbortSignal>,
    pub headers_timeout_ms: Option<f64>,
    pub default_headers_timeout_ms: Option<f64>,
    /// How long to wait for admission.
    pub queue_timeout_ms: Option<f64>,
    /// The account's own proxy; it outranks sx.org and the fleet's proxy.
    pub routing: Option<RoutingProxy>,
    /// A process on this machine: reached directly, past every proxy, any of which would carry its key away.
    pub direct: bool,
    pub tls_options: TlsOptions,
    /// Only the global-fetch path follows redirects at all; the default leaves them to the caller.
    pub redirect: Option<Redirect>,
}

/// Counters for the status endpoint; no origins, no request data.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoolStatus {
    pub active: usize,
    pub queued: usize,
    pub origins: usize,
    pub per_origin_limit: usize,
    pub max_queue: usize,
    pub queue_timeout_ms: f64,
}

/// The connection pool and the gate in front of it. The gate admits per origin before a request exists: its queue
/// and its wait are bounded, a caller that gives up leaves at once, and a permit is held until the response body
/// ends or is dropped.
pub struct UpstreamClient {
    max_sockets: usize,
    max_queue: usize,
    queue_timeout_ms: f64,
    use_global_fetch: bool,
    gates: Gates,
    agent: Agent,
}

/// One gate per origin, for as long as anyone holds or awaits a permit of it.
type Gates = Rc<RefCell<HashMap<String, Rc<AdmissionGate>>>>;

thread_local! {
    /// Read once, at the first request, as the sample reads its settings when the module loads.
    static SHARED: Rc<UpstreamClient> = UpstreamClient::from_env();
}

/// `upstreamFetch(url, opts, sx, useProxy)`. `use_sx` is the caller's choice for this attempt.
pub async fn upstream_fetch(
    url: &str,
    options: UpstreamOptions,
    sx: Option<&Rc<SxManager>>,
    use_sx: bool,
) -> Result<FetchResponse> {
    SHARED.with(Clone::clone).fetch(url, options, sx, use_sx).await
}

/// `fetch` for the program's own calls: token exchange and refresh, profile, usage. The global `fetch`, unless the
/// account has a proxy of its own or the host is reached through the fleet's.
pub async fn proxy_fetch(url: &str, options: UpstreamOptions) -> Result<FetchResponse> {
    SHARED.with(Clone::clone).proxy_fetch(url, options).await
}

pub fn upstream_pool_status() -> PoolStatus {
    SHARED.with(|c| c.status())
}

impl UpstreamClient {
    /// A client with the settings of the current environment.
    pub fn from_env() -> Rc<Self> {
        let max_queue = match env_var("UPSTREAM_MAX_QUEUE").as_deref() {
            None | Some("") => f64::NAN,
            Some(v) => js::parse_number(v),
        };
        let global = env_var("UPSTREAM_GLOBAL_FETCH").unwrap_or_default().to_lowercase();
        Rc::new(Self {
            max_sockets: positive_int(env_number("UPSTREAM_MAX_SOCKETS"), DEFAULT_UPSTREAM_MAX_SOCKETS as f64) as usize,
            max_queue: if js::is_safe_integer(max_queue) && max_queue >= 0.0 {
                max_queue as usize
            } else {
                DEFAULT_UPSTREAM_MAX_QUEUE
            },
            queue_timeout_ms: positive_int(env_number("UPSTREAM_QUEUE_TIMEOUT_MS"), DEFAULT_UPSTREAM_QUEUE_TIMEOUT_MS),
            use_global_fetch: matches!(global.as_str(), "1" | "true" | "yes" | "on"),
            gates: Rc::default(),
            agent: Agent::pool(),
        })
    }

    pub fn status(&self) -> PoolStatus {
        let gates = self.gates.borrow();
        PoolStatus {
            active: gates.values().map(|g| g.active.get()).sum(),
            queued: gates.values().map(|g| g.queued()).sum(),
            origins: gates.len(),
            per_origin_limit: self.max_sockets,
            max_queue: self.max_queue,
            queue_timeout_ms: self.queue_timeout_ms,
        }
    }

    pub async fn fetch(
        &self,
        url: &str,
        options: UpstreamOptions,
        sx: Option<&Rc<SxManager>>,
        use_sx: bool,
    ) -> Result<FetchResponse> {
        let timeout_ms = resolve_headers_timeout(options.headers_timeout_ms, options.default_headers_timeout_ms);
        let target = parse_url(url)?;
        if options.direct {
            return self.request(target, options, timeout_ms, self.agent.clone()).await;
        }
        if options.routing.is_some() {
            return self.pooled(target, options, timeout_ms).await;
        }
        if let Some(sx) = sx.filter(|sx| use_sx && sx.is_provisioned()) {
            let agent = sx_agent(sx, &target);
            return self.request(target, options, timeout_ms, agent).await;
        }
        // The global fetch cannot speak CONNECT, so a fleet proxy wins over it.
        if self.use_global_fetch && proxy_for_host(target.host_str().unwrap_or("")).is_none() {
            return global_fetch(url, options, timeout_ms).await;
        }
        self.pooled(target, options, timeout_ms).await
    }

    pub async fn proxy_fetch(&self, url: &str, options: UpstreamOptions) -> Result<FetchResponse> {
        // A stubbed fetch takes every call the sample would make through the global one.
        if options.routing.is_none() {
            let host = parse_url(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
            if proxy_for_host(&host).is_none() {
                let redirect = options.redirect.unwrap_or_default();
                return fetch(url, fetch_options(options, redirect)).await;
            }
        }
        let timeout_ms = resolve_headers_timeout(options.headers_timeout_ms, None);
        self.pooled(parse_url(url)?, options, timeout_ms).await
    }

    /// The default path: the account's proxy, else the fleet's, else the pool.
    async fn pooled(&self, target: Url, options: UpstreamOptions, timeout_ms: f64) -> Result<FetchResponse> {
        let host = target.host_str().unwrap_or("").to_string();
        let tunnel = || TunnelTarget {
            host: host.clone(),
            port: port_of(&target),
            tls: target.scheme() != "http",
            tls_options: options.tls_options.clone(),
        };
        let agent = if let Some(routing) = &options.routing {
            routing_agent(routing, tunnel())
        } else if let Some(proxy) = proxy_for_host(&host) {
            proxy_agent(&proxy, tunnel())
        } else {
            self.agent.clone()
        };
        self.request(target, options, timeout_ms, agent).await
    }

    fn gate(&self, origin: &str) -> Rc<AdmissionGate> {
        self.gates
            .borrow_mut()
            .entry(origin.to_string())
            .or_insert_with(|| AdmissionGate::new(self.max_sockets as f64, self.max_queue as f64))
            .clone()
    }

    async fn request(
        &self,
        target: Url,
        options: UpstreamOptions,
        timeout_ms: f64,
        agent: Agent,
    ) -> Result<FetchResponse> {
        let origin = target.origin().ascii_serialization();
        let gate = self.gate(&origin);
        let signal = options.signal.clone();
        if !gate.enter(signal.as_ref(), options.queue_timeout_ms.unwrap_or(self.queue_timeout_ms)).await {
            forget_idle_gate(&self.gates, &origin);
            return Err(signal.and_then(|s| s.reason()).unwrap_or_else(|| {
                Error::coded(
                    UPSTREAM_OVERLOADED,
                    format!("upstream admission queue for {origin} is full or its wait deadline passed"),
                )
            }));
        }
        let permit = Permit { gate, origin, gates: self.gates.clone() };
        let method = if options.method.is_empty() { "GET".to_string() } else { options.method };
        let bodiless = method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD");
        let url = target.to_string();
        let sending = client::request(ClientRequest {
            url: target,
            method,
            headers: options.headers,
            body: options.body.filter(|_| !bodiless).map_or(RequestBody::Empty, RequestBody::Full),
            agent,
            lookup: None,
        });
        let response = tokio::select! {
            biased;
            reason = aborted(signal.as_ref()) => return Err(reason),
            response = sending => response?,
            () = clock::sleep(timeout_ms) => return Err(headers_timeout_error(timeout_ms)),
        };
        // An abort after the head cuts the connection; the reader sees what it sees when an upstream does that.
        let body = abort_with(response.body, signal, |_| Error::coded("ECONNRESET", "aborted"));
        Ok(FetchResponse {
            status: response.status,
            status_text: response.status_text,
            headers: response.headers.flattened(),
            body: ByteStream::new(Admitted { body: Some(body), permit: Some(permit) }),
            url,
        })
    }
}

fn headers_timeout_error(ms: f64) -> Error {
    Error::coded(HEADERS_TIMEOUT, format!("upstream response headers timed out after {}ms", js::to_string(ms)))
}

fn fetch_options(options: UpstreamOptions, redirect: Redirect) -> FetchOptions {
    FetchOptions {
        method: options.method,
        headers: options.headers,
        // A redirect may send it again: this path takes it in one piece.
        body: options.body.map(|body| body.whole()),
        signal: options.signal,
        redirect,
    }
}

/// The escape hatch `TEAMROUTER_UPSTREAM_GLOBAL_FETCH=1`: the control plane's client with the head deadline.
async fn global_fetch(url: &str, options: UpstreamOptions, timeout_ms: f64) -> Result<FetchResponse> {
    let redirect = options.redirect.unwrap_or_default();
    match clock::with_timeout(timeout_ms, fetch::fetch(url, fetch_options(options, redirect))).await {
        Some(response) => response,
        None => Err(headers_timeout_error(timeout_ms)),
    }
}

/// An agent through sx.org: a new TLS connection per request.
pub fn sx_agent(sx: &Rc<SxManager>, target: &Url) -> Agent {
    let (sx, host, port) = (sx.clone(), target.host_str().unwrap_or("").to_string(), port_of(target));
    Agent::Once(Rc::new(move || {
        let (sx, host) = (sx.clone(), host.clone());
        Box::pin(async move {
            let proxy = sx.get_proxy().ok_or_else(|| Error::new("sx.org proxy not provisioned"))?;
            tunnel_tls(&proxy, &host, port, &sx.tls_options).await
        })
    }))
}

/// An admission; given back when dropped.
struct Permit {
    gate: Rc<AdmissionGate>,
    origin: String,
    gates: Gates,
}

fn forget_idle_gate(gates: &Gates, origin: &str) {
    gates.borrow_mut().retain(|o, gate| o != origin || gate.active.get() > 0 || gate.queued() > 0);
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.gate.leave();
        forget_idle_gate(&self.gates, &self.origin);
    }
}

/// A response body that holds its permit until it ends or is dropped.
struct Admitted {
    body: Option<ByteStream>,
    permit: Option<Permit>,
}

impl ByteSource for Admitted {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        let Some(body) = &mut self.body else { return Poll::Ready(None) };
        let next = body.poll_next(cx);
        if matches!(next, Poll::Ready(None | Some(Err(_)))) {
            self.body = None;
            self.permit = None;
        }
        next
    }
}

#[cfg(test)]
mod tests;
