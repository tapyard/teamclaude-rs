//! The proxy server (`src/server.js`): the control plane, the forwarding path and the relays.
//!
//! A `ProxyContext` holds what the sample's closures share. `create_proxy_server` makes the listening server; the
//! MITM listener makes further handlers over the same context (`listener.rs`).

pub mod auth;
mod body;
mod control;
mod errors;
mod forward;
pub mod hooks;
mod listener;
mod pins;
mod quota_headers;
mod refusals;
mod relay;
mod request_logs;
mod retry;
mod stream;
mod upgrade;

#[cfg(test)]
pub(crate) mod test_rig;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::os::unix::fs::DirBuilderExt;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

pub use hooks::{ActivityInfo, Hooks, RedeemOutcome, Reloaded};
pub use {listener::is_session_id, pins::resolve_account_pin, quota_headers::reloaded_header_flags};

pub(crate) use control::matching;
pub(crate) use errors::describe_connect_error;
pub(crate) use pins::resolve_pin_list;
pub(crate) use quota_headers::should_strip_overage_headers;
pub(crate) use upgrade::{UpgradeOptions, relay_upgrade};

use auth::consume_proxy_key_bearer;
use listener::LargeBodies;
use request_logs::{resolve_log_retention_hours, sweep_request_logs};
pub(crate) use upgrade::resolve_upgrade_auth;

use crate::account_manager::AccountManager;
use crate::classification_path::classification_path;
use crate::client_usage::{ClientUsageTracker, UsageDimensionTracker, usage_dimension_header_names};
use crate::cliproxy_api::is_cliproxy_path;
use crate::config::LiveConfig;
use crate::drain::DrainState;
use crate::egress_guard::{EgressGuard, create_egress_guard};
use crate::error::Error;
use crate::mitm::{ConnectHandler, ConnectOptions, leaf_source, mitm_hosts};
use crate::safe_text::{SAFE_LINE_MAX, safe_line};
use crate::sx::SxManager;
use crate::transport::{Handler, Handshake, Request, Response, Server, ServerOptions};
use crate::usage::db::{Store, no_usage_store};
use crate::usage::limits::WeeklyLimiter;
use crate::{clock, console, console_error, console_log, js};

/// How long an idle connection is held open. Longer than any client's pool keeps it, so that the client is the one
/// to close and never writes to a connection that is already gone.
pub const KEEP_ALIVE_TIMEOUT_MS: f64 = 120_000.0;

/// How often expired request logs are looked for.
const LOG_SWEEP_INTERVAL_MS: f64 = 10.0 * 60_000.0;

pub const DEFAULT_UPSTREAM: &str = "https://api.anthropic.com";

/// What every part of the server works with (the parameters of `createProxyServer`).
pub struct ProxyContext {
    pub manager: Rc<AccountManager>,
    /// Read anew for each request, so that a reload applies at once.
    pub config: LiveConfig,
    pub hooks: Rc<Hooks>,
    pub sx: Option<Rc<SxManager>>,
    /// The address really bound, when it is not `config.proxy.host` (`TEAMCLAUDE_HOST` overrides that).
    pub bind_host: Option<String>,
    /// Shared with whoever shuts the server down.
    pub drain: DrainState,
    /// `config.upstream`, taken once at the start as in the sample.
    pub upstream: String,
    pub client_usage: Option<Rc<RefCell<ClientUsageTracker>>>,
    pub dimension_usage: Option<Rc<RefCell<UsageDimensionTracker>>>,
    pub usage_store: Rc<Store>,
    /// Weekly spend per client key: one counter for the server and its MITM listeners. Seeded from the usage store
    /// by `create_proxy_server`.
    pub limiter: Rc<RefCell<WeeklyLimiter>>,
    /// `config.logDir` once it exists; `None` when it could not be made (`create_proxy_server`).
    pub log_dir: Option<PathBuf>,
    /// `config.holdSeconds`, taken once at the start.
    pub hold_ms: f64,
    /// The turns of large request bodies, shared by all listeners.
    pub large_bodies: LargeBodies,
    /// The egress pin, shared by all listeners so that they honour the same hold (`create_proxy_server`).
    pub egress: Option<EgressGuard>,
}

impl ProxyContext {
    /// A context with nothing optional; set the other fields on the result.
    pub fn new(manager: Rc<AccountManager>, config: LiveConfig) -> Self {
        let (upstream, hold_ms) = {
            let config = config.borrow();
            let (configured, hold) = (&config["upstream"], &config["holdSeconds"]);
            let upstream = if js::truthy(configured) { js::string_of(configured) } else { DEFAULT_UPSTREAM.into() };
            (upstream, if js::truthy(hold) { js::number_of(hold) * 1000.0 } else { 0.0 })
        };
        Self {
            manager,
            config,
            hooks: Rc::default(),
            sx: None,
            bind_host: None,
            drain: DrainState::new(),
            upstream,
            client_usage: None,
            dimension_usage: None,
            usage_store: no_usage_store(),
            limiter: Rc::default(),
            log_dir: None,
            hold_ms,
            large_bodies: LargeBodies::default(),
            egress: None,
        }
    }

    /// The address that names this server beside the loopback names, for the check against DNS rebinding.
    pub fn bound_host(&self, proxy_config: &Value) -> Option<String> {
        let configured = || proxy_config["host"].as_str();
        self.bind_host.as_deref().filter(|h| !h.is_empty()).or_else(configured).map(str::to_string)
    }
}

/// The server, ready to `listen`. Call it inside the runtime: the log sweep starts here.
pub fn create_proxy_server(mut context: ProxyContext) -> Server {
    let now = context.usage_store.now();
    context.limiter.borrow_mut().seed(&context.usage_store, now);
    let hosts = {
        let config = context.config.borrow();
        context.log_dir = prepare_log_dir(&config["logDir"]);
        if context.egress.is_none() {
            // The console is looked up at each line: the TUI replaces it after the server was built.
            context.egress = create_egress_guard(&config, Rc::new(|line| console::error(line)));
        }
        mitm_hosts(&config)
    };
    let context = Rc::new(context);
    let connects = ConnectHandler::new(ConnectOptions {
        context: context.clone(),
        ensure_leaf: leaf_source(hosts.clone()),
        leaf_hosts: Some(hosts),
        log: Rc::new(|line| console::error(line)),
    });
    let handler = Rc::new(ProxyHandler { context: context.clone(), connects });
    let server = Server::new(handler, ServerOptions { keep_alive_timeout_ms: KEEP_ALIVE_TIMEOUT_MS });
    if let Some(dir) = context.log_dir.clone() {
        sweep_logs(dir, context.config.clone(), &server);
    }
    server
}

/// Make the log directory up front, so that one that cannot be is reported once and not by every request. Never
/// fatal. 0700: the files hold whole prompts and answers. A directory that is there keeps its mode.
fn prepare_log_dir(configured: &Value) -> Option<PathBuf> {
    let dir = PathBuf::from(configured.as_str().filter(|d| !d.is_empty())?);
    let made = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    let Err(err) = made else { return Some(dir) };
    let reason = Error::fs("mkdir", &dir, &err);
    console_error!("[TeamClaude] Request logging disabled: cannot create logDir {}: {reason}", dir.display());
    None
}

/// Delete expired request logs now, since a backlog usually sits behind the restart that enables this, and then on a
/// timer until the server closes.
fn sweep_logs(dir: PathBuf, config: LiveConfig, server: &Server) {
    let sweep = move || {
        let hours = resolve_log_retention_hours(&config.borrow());
        let dir = dir.clone();
        tokio::task::spawn_local(async move {
            let removed = sweep_request_logs(&dir, hours).await;
            if removed > 0 {
                // It names the setting that stops it: the operator may never have read about this.
                console_log!(
                    "[TeamClaude] Removed {removed} expired request log(s) from {} (logRetentionHours={}, set 0 to keep them)",
                    dir.display(),
                    js::to_string(hours)
                );
            }
        });
    };
    sweep();
    let timer = clock::set_interval(LOG_SWEEP_INTERVAL_MS, sweep);
    let server = server.clone();
    tokio::task::spawn_local(async move {
        server.closed().await;
        timer.clear();
    });
}

/// The listener on the proxy's own port.
struct ProxyHandler {
    context: Rc<ProxyContext>,
    connects: Rc<ConnectHandler>,
}

impl Handler for ProxyHandler {
    fn request(self: Rc<Self>, req: Request, res: Response) -> LocalBoxFuture<'static, ()> {
        let handling = control::handle_request(self.context.clone(), req, res.clone());
        Box::pin(answer_unhandled(handling, res))
    }

    fn takes_upgrades(&self) -> bool {
        true
    }

    /// Remote Control's channel is a WebSocket; its handshake never reaches `request`, so it has a gate of its own.
    fn upgrade(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        Box::pin(async move {
            let Handshake { mut request, socket } = handshake;
            // No route of the CLIProxyAPI prefix is a WebSocket, and relayed the handshake would carry the client's
            // management key upstream. Ahead of the key gate, as on the request path.
            if is_cliproxy_path(&classification_path(&request.url)) {
                return socket.refuse("404 Not Found").await;
            }
            let ctx = &self.context;
            let (auth, options) = {
                let config = ctx.config.borrow();
                let proxy = &config["proxy"];
                let auth = resolve_upgrade_auth(&mut request, proxy, ctx.bound_host(proxy).as_deref());
                let options = UpgradeOptions {
                    client: auth.client.clone(),
                    client_usage: ctx.client_usage.clone(),
                    log: Rc::new(|line| console::log(line)),
                    strip_overage: should_strip_overage_headers(&config),
                    strip: usage_dimension_header_names(proxy),
                };
                (auth, options)
            };
            if !auth.ok {
                // Logged too: a WebSocket client drops the status line, and the channel would be silently dead.
                console_log!(
                    "[TeamClaude] WebSocket upgrade refused (no proxy key) from {} for {}",
                    safe_line(request.socket.remote_address.as_deref().unwrap_or("unknown"), SAFE_LINE_MAX),
                    safe_line(&request.url, SAFE_LINE_MAX)
                );
                return socket.refuse("401 Unauthorized").await;
            }
            relay_upgrade(Handshake { request, socket }, &ctx.upstream, ctx.sx.as_ref(), options).await;
        })
    }

    fn connect(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        Box::pin(self.connects.clone().handle(handshake))
    }
}

/// A handler that fails still answers: 502 when nothing was sent, else the connection is cut, since a clean end would
/// pass a truncated answer for a whole one.
pub(crate) async fn answer_unhandled(handling: impl Future<Output = ()>, res: Response) {
    let Err(panic) = AssertUnwindSafe(handling).catch_unwind().await else { return };
    let reason = panic.downcast_ref::<&str>().map(|s| (*s).to_string()).or_else(|| panic.downcast_ref().cloned());
    listener::report_failure(&format!("[TeamClaude] Unhandled error: {}", reason.as_deref().unwrap_or("panic")));
    if !res.headers_sent() && !res.client_gone() {
        let error = json!({"type": "proxy_error", "message": "Internal proxy error"});
        res.send_json(502, &json!({"type": "error", "error": error}));
    } else if !res.writable_ended() {
        res.destroy();
    }
}

/// A request that came in through a terminated tunnel (`mitm.rs`), which authenticated the client and may pin it to an
/// account. A proxy key it also sends inside as a bearer is ours, so it stops here.
pub(crate) async fn handle_tunnelled(
    ctx: Rc<ProxyContext>,
    mut req: Request,
    res: Response,
    pin: Option<&str>,
    client: Option<&str>,
) {
    consume_proxy_key_bearer(&mut req.headers, &ctx.config.borrow()["proxy"]);
    if !control::is_origin_form(&req.url) {
        let error = json!({"type": "invalid_request_error", "message": control::BAD_TARGET});
        return res.send_json(400, &json!({"type": "error", "error": error}));
    }
    listener::handle(ctx, req, res, pin, client).await;
}
