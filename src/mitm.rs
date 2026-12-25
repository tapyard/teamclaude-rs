//! The MITM forward proxy (`src/mitm.js`): the certificate files, and what becomes of a CONNECT.
//!
//! A client run with `HTTPS_PROXY` pointed here sends `CONNECT api.anthropic.com:443`. That tunnel ends here: TLS with
//! a leaf of our own CA, HTTP/2 or HTTP/1.1 inside, and each request on the same forwarding path as one that came to
//! the proxy's own port. The test host is answered locally, and any other host is tunnelled blindly, never to this
//! machine (`forward_target.rs`).
//!
//! Nothing is kept per pin or client: the server inside a tunnel lives as long as its connection, and all share one TLS
//! configuration.

use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use rustls::ServerConfig;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::account_manager::AccountManager;
use crate::client_usage::usage_dimension_header_names;
use crate::clock::{self, now_ms};
use crate::config::get_config_path;
use crate::console::LineFn;
use crate::error::{Error, Result};
use crate::forward_target::{FORBIDDEN_FORWARD, forward_refusal, guarded_lookup};
use crate::js;
use crate::provider::{
    DEFAULT_PROVIDER, intercept_hosts_for, is_never_intercepted, is_subscription_account, provider_for_host,
    provider_for_path, provider_of,
};
use crate::safe_text::safe_line;
use crate::server::auth::{ClientAuth, consume_proxy_key_bearer, loopback_exempt, resolve_client_auth};
use crate::server::{
    DEFAULT_UPSTREAM, KEEP_ALIVE_TIMEOUT_MS, ProxyContext, UpgradeOptions, answer_unhandled, describe_connect_error,
    handle_tunnelled, relay_upgrade, resolve_pin_list, should_strip_overage_headers,
};
use crate::transport::io::{FirstEnd, splice};
use crate::transport::net::{self, unbracket};
use crate::transport::server::Protocol;
use crate::transport::{Handler, Handshake, Headers, Request, Response, Server, ServerOptions, Socket, parse_url, tls};
use crate::x509::{Certificate, generate_cert_chain};

/// The names are the Node version's and do not follow the config's: clients on other machines were given these paths.
const CA_CERT: &str = "teamclaude-ca.pem";
const LEAF_CERT: &str = "teamclaude-leaf.pem";
const LEAF_KEY: &str = "teamclaude-leaf.key";

/// A host that is always intercepted and answered here, to check the proxy and the CA without credentials:
/// `curl --proxy http://localhost:3456 --cacert <ca.pem> https://www.example.org/`.
pub const TEST_HOST: &str = "www.example.org";

/// A stored chain is used only while it has this much life left, so that a long-running server does not cross the line.
const MIN_CERT_REMAINING_MS: f64 = 30.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// How long a client may take over the TLS handshake inside a tunnel (Node's `handshakeTimeout`).
const HANDSHAKE_TIMEOUT_MS: f64 = 120_000.0;
/// The same for the test host, and how long that waits for its request.
const TEST_TIMEOUT_MS: f64 = 30_000.0;
/// How long a blind tunnel may take to connect, and then be silent.
const TUNNEL_TIMEOUT_MS: f64 = 30_000.0;

// ── Certificate files ────────────────────────────────────────

fn file(name: &str) -> PathBuf {
    get_config_path().parent().unwrap_or(Path::new(".")).join(name)
}

/// The CA certificate clients are to trust (`NODE_EXTRA_CA_CERTS`).
pub fn ca_cert_path() -> PathBuf {
    file(CA_CERT)
}

/// How a stored chain measures up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainState {
    /// The CA signed the leaf.
    pub signed: bool,
    /// Why the chain cannot be used as it is.
    pub shortfall: Option<String>,
}

/// Whether a chain can be used for `hosts` at `now`: the leaf names them all, and both certificates have
/// `MIN_CERT_REMAINING_MS` left.
pub fn chain_shortfall(ca_cert_pem: &str, leaf_cert_pem: &str, hosts: &[String], now: f64) -> ChainState {
    let state = |signed: bool, shortfall: &str| ChainState { signed, shortfall: Some(shortfall.into()) };
    let (Ok(ca), Ok(leaf)) = (Certificate::parse(ca_cert_pem), Certificate::parse(leaf_cert_pem)) else {
        return state(false, "cannot be read");
    };
    if !leaf.is_signed_by(&ca) {
        return state(false, "is not signed by the stored CA");
    }
    let missing: Vec<&str> = hosts.iter().filter(|h| !leaf.dns_names.contains(h)).map(String::as_str).collect();
    if !missing.is_empty() {
        return state(true, &format!("does not name {}", missing.join(", ")));
    }
    for valid_to in [ca.valid_to, leaf.valid_to] {
        if !valid_to.is_finite() || valid_to - now < MIN_CERT_REMAINING_MS {
            let when = js::date::iso(valid_to).map_or_else(|| "an unreadable date".into(), |iso| iso[..10].to_string());
            let how = if valid_to <= now { "expired" } else { "expires" };
            return state(true, &format!("{how} on {when}"));
        }
    }
    ChainState { signed: true, shortfall: None }
}

/// Whether the stored leaf is signed by the stored CA and good for every host.
pub fn leaf_covers(ca_cert_pem: &str, leaf_cert_pem: &str, hosts: &[String], now: f64) -> bool {
    chain_shortfall(ca_cert_pem, leaf_cert_pem, hosts, now) == ChainState { signed: true, shortfall: None }
}

/// The certificates in the config directory.
#[derive(Clone, Debug)]
pub struct Certs {
    pub ca_path: PathBuf,
    pub ca_cert_pem: String,
    pub leaf_cert_pem: String,
    pub leaf_key_pem: String,
    /// Why a kept chain is due for renewal.
    pub renewal: Option<String>,
}

fn write_file(name: &str, text: &str, mode: u32) -> Result<()> {
    use std::io::Write;
    let path = file(name);
    let temporary = PathBuf::from(format!("{}.tmp{}", path.display(), std::process::id()));
    // Not one that is left over, whose mode would stay.
    let _ = std::fs::remove_file(&temporary);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|err| Error::fs("open", &temporary, &err))?;
    std::fs::rename(&temporary, &path).map_err(|err| Error::fs("rename", &temporary, &err))
}

/// A CA and a leaf for `hosts` in the config directory, made when they are missing or do not fit. The CA's private key
/// is never kept, so the only secret on disk is the leaf's (0600), which serves only against a client that trusts our
/// CA; and a new leaf always comes with a new CA.
///
/// `keep` is for a caller that hands the CA to a client while a proxy runs: that proxy presents the leaf it read, and a
/// new CA in the files would fail every client started afterwards. A signed chain is then kept though it falls short,
/// and `renewal` says why it is due.
pub async fn ensure_certs(hosts: &[String], keep: bool) -> Result<Certs> {
    let mut wanted: Vec<String> = Vec::new();
    for host in hosts.iter().map(String::as_str).filter(|h| !h.is_empty()).chain([TEST_HOST]) {
        if !wanted.iter().any(|w| w == host) {
            wanted.push(host.into());
        }
    }
    let read = |name: &str| std::fs::read_to_string(file(name)).ok().filter(|text| !text.is_empty());
    if let (Some(ca), Some(leaf), Some(key)) = (read(CA_CERT), read(LEAF_CERT), read(LEAF_KEY)) {
        let ChainState { signed, shortfall } = chain_shortfall(&ca, &leaf, &wanted, now_ms());
        if signed && (shortfall.is_none() || keep) {
            return Ok(Certs {
                ca_path: ca_cert_path(),
                ca_cert_pem: ca,
                leaf_cert_pem: leaf,
                leaf_key_pem: key,
                renewal: shortfall,
            });
        }
    }
    // Two RSA keys take a while.
    let made = tokio::task::spawn_blocking(move || generate_cert_chain(&wanted));
    let chain = made.await.map_err(|err| Error::new(format!("could not generate the certificates: {err}")))??;
    let dir = file("");
    std::fs::create_dir_all(&dir).map_err(|err| Error::fs("mkdir", &dir, &err))?;
    write_file(CA_CERT, &chain.ca_cert_pem, 0o644)?;
    write_file(LEAF_CERT, &chain.leaf_cert_pem, 0o644)?;
    write_file(LEAF_KEY, &chain.leaf_key_pem, 0o600)?;
    Ok(Certs {
        ca_path: ca_cert_path(),
        ca_cert_pem: chain.ca_cert_pem,
        leaf_cert_pem: chain.leaf_cert_pem,
        leaf_key_pem: chain.leaf_key_pem,
        renewal: None,
    })
}

/// The certificate every terminated tunnel presents.
pub struct Leaf {
    pub cert_pem: String,
    pub key_pem: String,
    /// For HTTP/2 and HTTP/1.1, and for HTTP/1.1 alone; made at the first use and shared.
    tls: [OnceCell<Arc<ServerConfig>>; 2],
}

impl Leaf {
    pub fn new(cert_pem: String, key_pem: String) -> Rc<Self> {
        Rc::new(Self { cert_pem, key_pem, tls: Default::default() })
    }

    fn names(&self, host: &str) -> bool {
        Certificate::parse(&self.cert_pem).is_ok_and(|cert| cert.dns_names.iter().any(|name| name == host))
    }

    fn server_config(&self, http1_only: bool) -> Result<Arc<ServerConfig>> {
        let slot = &self.tls[usize::from(http1_only)];
        if let Some(config) = slot.get() {
            return Ok(config.clone());
        }
        let alpn: &[&str] = if http1_only { &["http/1.1"] } else { &["h2", "http/1.1"] };
        let config = tls::server_config(&self.cert_pem, &self.key_pem, alpn)?;
        Ok(slot.get_or_init(|| config).clone())
    }
}

/// Loads the leaf. Once a call has succeeded, every later one gives the same.
pub type EnsureLeaf = Rc<dyn Fn() -> LocalBoxFuture<'static, Result<Rc<Leaf>>>>;

/// The leaf of the config directory for `hosts`, read at the first use. A failure is not remembered, so the next
/// CONNECT tries again.
pub fn leaf_source(hosts: Vec<String>) -> EnsureLeaf {
    let loaded: Rc<tokio::sync::OnceCell<Rc<Leaf>>> = Rc::default();
    Rc::new(move || {
        let (loaded, hosts) = (loaded.clone(), hosts.clone());
        Box::pin(async move {
            let load = || async {
                let certs = ensure_certs(&hosts, false).await?;
                Ok::<_, Error>(Leaf::new(certs.leaf_cert_pem, certs.leaf_key_pem))
            };
            loaded.get_or_try_init(load).await.cloned()
        })
    })
}

// ── What a host is ───────────────────────────────────────────

fn upstream_host_of(config: &Value) -> String {
    let configured = config["upstream"].as_str().filter(|u| !u.is_empty()).unwrap_or(DEFAULT_UPSTREAM);
    let host = parse_url(configured).ok().and_then(|url| url.host_str().map(str::to_string));
    host.unwrap_or_else(|| "api.anthropic.com".into())
}

/// Every host the leaf has to be valid for with this config.
pub fn mitm_hosts(config: &Value) -> Vec<String> {
    let mut hosts = vec![upstream_host_of(config)];
    for host in intercept_hosts_for(&config["accounts"]) {
        if hosts.iter().all(|h| h != host) {
            hosts.push(host.into());
        }
    }
    hosts
}

/// What a CONNECT to a host gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostMode {
    /// Terminated: the requests inside get an account's credential.
    Rewrite,
    /// Answered here.
    Test,
    Tunnel,
}

pub fn host_mode(host: &str, config: &Value) -> HostMode {
    if host == TEST_HOST {
        return HostMode::Test;
    }
    // Before anything that could claim it.
    if is_never_intercepted(host) {
        return HostMode::Tunnel;
    }
    // Terminal Codex uses an explicit base URL; this keeps ChatGPT Desktop's own login out of here altogether.
    if config["proxy"]["terminalOnly"] == true && host == "chatgpt.com" {
        return HostMode::Tunnel;
    }
    // Another provider's host only when an account uses that provider.
    if host == upstream_host_of(config) || intercept_hosts_for(&config["accounts"]).contains(&host) {
        return HostMode::Rewrite;
    }
    HostMode::Tunnel
}

/// The host and port of a CONNECT target, or `None` for one that is not dialled. The host goes through the URL parser
/// (case, IDNA, characters), a root dot and IPv6 brackets are dropped: a spelling that `host_mode` did not recognise
/// would be tunnelled instead of intercepted, and an empty host dials localhost. Without a port it is 443.
pub fn parse_connect_authority(target: &str) -> Option<(String, u16)> {
    let (name, rest) = if target.starts_with('[') {
        target.split_at(target.find(']')? + 1)
    } else {
        target.split_at(target.find(':').unwrap_or(target.len()))
    };
    if name.is_empty() || name.contains(|c: char| "/?#@".contains(c) || js::string::is_space(c)) {
        return None;
    }
    if !name.starts_with('[') && name.contains(['[', ']']) {
        return None;
    }
    let port = match rest.strip_prefix(':') {
        None if rest.is_empty() => 443,
        Some(digits) if (1..=5).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) => {
            digits.parse::<u16>().ok().filter(|p| *p > 0)?
        }
        _ => return None,
    };
    let url = parse_url(&format!("http://{name}")).ok()?;
    let host = url.host_str()?.to_lowercase();
    let host = unbracket(host.strip_suffix('.').unwrap_or(&host)).to_string();
    (!host.is_empty()).then_some((host, port))
}

/// Where an upgrade that came through a terminated tunnel goes: by the Host the client wrote, which is the host it
/// tunnelled to. The configured upstream for its own host, that provider's for another intercepted one, and nowhere for
/// any other, which cannot have reached this listener.
pub fn upgrade_upstream_for(host_header: Option<&str>, config: &Value, upstream: &str) -> Option<String> {
    let (host, _) = parse_connect_authority(host_header?)?;
    if host == upstream_host_of(config) {
        return Some(upstream.into());
    }
    (host_mode(&host, config) == HostMode::Rewrite).then(|| format!("https://{host}"))
}

// ── Who asks ─────────────────────────────────────────────────

/// `Basic <base64>` of a `Proxy-Authorization` as user and password.
fn basic_credentials(encoded: &str) -> (String, String) {
    let decoded = String::from_utf8_lossy(&js::string::base64_decode_lenient(encoded)).into_owned();
    match decoded.split_once(':') {
        Some((user, password)) => (user.into(), password.into()),
        None => (decoded, String::new()),
    }
}

/// The scheme and the value of `Proxy-Authorization`, for `Basic` and `Bearer`.
fn proxy_authorization(headers: &Headers) -> Option<(bool, &str)> {
    let (scheme, value) = js::trim(headers.get("proxy-authorization")?).split_once(js::string::is_space)?;
    let basic = scheme.eq_ignore_ascii_case("basic");
    (basic || scheme.eq_ignore_ascii_case("bearer")).then(|| (basic, js::trim(value)))
}

/// Authorize a CONNECT and say which client it is, by the rules of `resolve_client_auth`. The key may be a bearer, or
/// either half of a Basic pair (`--proxy http://<key>@host:port`). Without this gate a remote client could have an
/// account's token put on its requests, or tunnel anywhere through this host.
pub fn resolve_connect_auth(headers: &Headers, remote_address: Option<&str>, proxy_config: &Value) -> ClientAuth {
    let any_keys = proxy_config["clientKeys"].as_array().is_some_and(|keys| !keys.is_empty());
    if !js::truthy(&proxy_config["apiKey"]) && !any_keys {
        return ClientAuth { ok: true, ..ClientAuth::default() };
    }
    let resolve = |key: &str| resolve_client_auth(proxy_config, Some(key));
    let auth = match proxy_authorization(headers) {
        None => ClientAuth::default(),
        Some((false, key)) => resolve(key),
        Some((true, encoded)) => {
            let (user, password) = basic_credentials(encoded);
            let auth = resolve(if password.is_empty() { &user } else { &password });
            if !auth.ok && !password.is_empty() && !user.is_empty() { resolve(&user) } else { auth }
        }
    };
    // Local callers need no key, but one they did show still names them.
    if !auth.ok && loopback_exempt(headers, remote_address, proxy_config) {
        return ClientAuth { ok: true, ..ClientAuth::default() };
    }
    auth
}

/// The Basic username of a CONNECT: the one way to say something about it in an `HTTPS_PROXY` URL, so it carries the
/// account pin (`TC_ACCT`).
pub fn connect_pin_token(headers: &Headers) -> Option<String> {
    match proxy_authorization(headers)? {
        (true, encoded) => Some(basic_credentials(encoded).0).filter(|user| !user.is_empty()),
        _ => None,
    }
}

/// The account pin of a CONNECT.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectPin {
    /// As written: it is resolved again for each request, since a reload can renumber the accounts.
    pub pin: Option<String>,
    /// The accounts it names now, in order.
    pub pins: Vec<i64>,
    pub error: Option<String>,
}

/// The username slot holds the proxy key in the documented remote form, so a key wins over an account of that name. A
/// name nobody has is an error and not an ignored pin: a typo would otherwise serve from the wrong account.
pub fn resolve_connect_pin(headers: &Headers, manager: &AccountManager, proxy_config: &Value) -> ConnectPin {
    let Some(token) = connect_pin_token(headers) else { return ConnectPin::default() };
    let any_keys = proxy_config["clientKeys"].as_array().is_some_and(|keys| !keys.is_empty());
    if (js::truthy(&proxy_config["apiKey"]) || any_keys) && resolve_client_auth(proxy_config, Some(&token)).ok {
        return ConnectPin::default();
    }
    match resolve_pin_list(manager, &token) {
        Some(pins) => ConnectPin { pin: Some(token), pins, error: None },
        None => {
            let error = format!("Unknown account pin {}", redact_token(&token));
            ConnectPin { error: Some(error), ..ConnectPin::default() }
        }
    }
}

/// An unknown username for the log. It may be a mistyped proxy key or another tool's credential: enough to spot a
/// typo, never the whole.
fn redact_token(token: &str) -> String {
    format!("\"{}…\" ({} chars)", safe_line(&js::utf16_slice(token, 0, 2), 2), js::utf16_len(token))
}

// ── CONNECT ──────────────────────────────────────────────────

pub struct ConnectOptions {
    pub context: Rc<ProxyContext>,
    pub ensure_leaf: EnsureLeaf,
    /// The hosts the leaf is known to name. Another host that would be intercepted is, only if the leaf names it;
    /// `None` leaves that unchecked.
    pub leaf_hosts: Option<Vec<String>>,
    pub log: LineFn,
}

/// The handler of CONNECT requests.
pub struct ConnectHandler {
    context: Rc<ProxyContext>,
    ensure_leaf: EnsureLeaf,
    leaf_hosts: Option<Vec<String>>,
    log: LineFn,
    /// Hosts and reasons already reported as tunnelled for want of a leaf that names them.
    unnamed_reported: RefCell<HashSet<String>>,
}

const ESTABLISHED: &str = "HTTP/1.1 200 Connection Established\r\n\r\n";

/// A 407 that asks for the credentials.
async fn ask_for_credentials(socket: Socket) {
    let head = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"teamclaude\"\r\nConnection: close\r\n\r\n";
    socket.end_with(head).await;
}

impl ConnectHandler {
    pub fn new(options: ConnectOptions) -> Rc<Self> {
        let ConnectOptions { context, ensure_leaf, leaf_hosts, log } = options;
        Rc::new(Self { context, ensure_leaf, leaf_hosts, log, unnamed_reported: RefCell::default() })
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// Serve one CONNECT to its end.
    pub async fn handle(self: Rc<Self>, handshake: Handshake) {
        let Handshake { request, socket } = handshake;
        // The config is read for each CONNECT, so that an edit of the keys applies at once.
        let auth = {
            let config = self.context.config.borrow();
            resolve_connect_auth(&request.headers, socket.info.remote_address.as_deref(), &config["proxy"])
        };
        if !auth.ok {
            return ask_for_credentials(socket).await;
        }
        let Some((host, port)) = parse_connect_authority(&request.url) else {
            return socket.refuse("400 Bad Request").await;
        };
        let mode = host_mode(&host, &self.context.config.borrow());
        match mode {
            HostMode::Tunnel => self.tunnel(socket, &host, port, None).await,
            HostMode::Test => self.serve_test(socket, &host).await,
            HostMode::Rewrite => self.rewrite(socket, &request, &host, port, auth.client).await,
        }
    }

    /// Relay bytes to the host itself. Until it is connected the client is owed a status line: a socket that just
    /// closes reads as a broken proxy.
    async fn tunnel(&self, mut socket: Socket, host: &str, port: u16, on_established: Option<&dyn Fn()>) {
        let listener = socket.info.listener.clone();
        // By name first, so that the obvious case never dials; by resolved address in the lookup.
        if let Some(why) = forward_refusal(host, None, listener.as_deref()) {
            self.log(&format!("[TeamRouter] CONNECT {host}:{port} refused: {why}"));
            return socket.refuse("403 Forbidden").await;
        }
        let lookup = guarded_lookup(listener.clone());
        let dialled = clock::with_timeout(TUNNEL_TIMEOUT_MS, net::connect(host, port, Some(&lookup))).await;
        let far = match dialled {
            None => return socket.refuse("504 Gateway Timeout").await,
            Some(Err(err)) if err.is(FORBIDDEN_FORWARD) => {
                self.log(&format!("[TeamRouter] CONNECT {host}:{port} refused: {}", err.message));
                return socket.refuse("403 Forbidden").await;
            }
            Some(Err(err)) => {
                self.log(&format!("[TeamRouter] tunnel {host}:{port} failed: {}", describe_connect_error(&err)));
                return socket.refuse("502 Bad Gateway").await;
            }
            Some(Ok(stream)) => Socket::from_tcp(stream),
        };
        // Asked again of the address really connected. A tunnel back to our own listener is a loop whatever the class
        // of the address.
        let remote = far.info.remote_address.as_deref();
        let own_port = listener.as_ref().map(|l| l.port.get());
        let own = || Some(far.info.remote_port) == own_port && far.info.local_address.as_deref() == remote;
        let refused = forward_refusal(host, remote, listener.as_deref())
            .or_else(|| own().then(|| "that is this proxy's own listener".to_string()));
        if let Some(why) = refused {
            self.log(&format!("[TeamRouter] CONNECT {host}:{port} refused: {why}"));
            return socket.refuse("403 Forbidden").await;
        }
        if let Some(established) = on_established {
            established();
        }
        socket.write_text(ESTABLISHED).await;
        splice(socket, far, FirstEnd::HalfClose, Some(TUNNEL_TIMEOUT_MS)).await;
    }

    /// The certificate, or the 502 the client gets for want of one.
    async fn leaf_for(&self, host: &str, http1_only: bool) -> Option<Arc<ServerConfig>> {
        let config = (self.ensure_leaf)().await.and_then(|leaf| leaf.server_config(http1_only));
        config.map_err(|err| self.log(&format!("[TeamRouter] MITM {host}: {}", err.message))).ok()
    }

    /// Answer the test host over HTTP/1.1: one request, one canned answer.
    async fn serve_test(&self, mut socket: Socket, host: &str) {
        let Some(config) = self.leaf_for(host, true).await else { return socket.refuse("502 Bad Gateway").await };
        socket.write_text(ESTABLISHED).await;
        let accepted = clock::with_timeout(TEST_TIMEOUT_MS, tls::accept(Box::new(socket), config)).await;
        let Some(Ok(accepted)) = accepted else { return };
        let mut io = accepted.io;
        let mut head = Vec::new();
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let read = clock::with_timeout(TEST_TIMEOUT_MS, io.read_buf(&mut head)).await;
            if !matches!(read, Some(Ok(n)) if n > 0) || head.len() > 65_536 {
                return;
            }
        }
        let text = String::from_utf8_lossy(&head);
        let path = text.lines().next().and_then(|line| line.split(' ').nth(1)).filter(|p| !p.is_empty()).unwrap_or("/");
        let body = js::stringify(&json!({"teamclaude": "mitm-proxy-ok", "host": TEST_HOST, "path": path}));
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = io.write_all(answer.as_bytes()).await;
        let _ = io.shutdown().await;
    }

    /// An intercepted host.
    async fn rewrite(&self, socket: Socket, request: &Request, host: &str, port: u16, client: Option<String>) {
        // Pins are read here only: clients send `Proxy-Authorization` with every CONNECT, and a typo meant for
        // Anthropic must not take down a tunnel to somewhere else.
        let ConnectPin { pin, pins, error } = {
            let config = self.context.config.borrow();
            resolve_connect_pin(&request.headers, &self.context.manager, &config["proxy"])
        };
        if let Some(error) = error {
            self.log(&format!("[TeamRouter] CONNECT {host}: {error}"));
            return ask_for_credentials(socket).await;
        }
        if self.leaf_hosts.as_ref().is_none_or(|hosts| hosts.iter().any(|h| h == host)) {
            return self.intercept(socket, host, pin, client).await;
        }

        // A reload added an account that needs a host the leaf may not name, and a new leaf would come with a new CA
        // that running clients refuse. Without a leaf for it the host is tunnelled, on the client's own login, until a
        // restart renews the chain. A pin to an account that the pool would serve there is refused instead, since a
        // tunnel would drop it unsaid; any other pin has no meaning on this host. Decided now, on the accounts the pin
        // names now: a reload while the leaf loads could remove them and let the pin through.
        let provider = provider_for_host(host);
        let pin_wants_pool = pins.iter().filter_map(|i| self.context.manager.account(*i)).any(|account| {
            account.with(|a| {
                Some(provider_of(a)) == provider
                    || (!is_subscription_account(a) && a.upstream.as_deref().is_some_and(|u| !u.is_empty()))
            })
        });
        let (until, why) = match (self.ensure_leaf)().await {
            Ok(leaf) if leaf.names(host) => return self.intercept(socket, host, pin, client).await,
            Ok(_) => (", until the proxy restarts", "the certificate this proxy presents does not name it".to_string()),
            Err(err) => {
                let reason = safe_line(&err.message, 160);
                ("", format!("this proxy's certificate could not be loaded ({reason})"))
            }
        };
        if let Some(pin) = pin.filter(|_| pin_wants_pool) {
            self.log(&format!(
                "[TeamRouter] CONNECT {host} refused for pin {}: it arrived naming an account of that host's provider or an API key with an upstream of its own, and {why}; a tunnel would serve the pin outside the pool",
                redact_token(&pin)
            ));
            return socket.refuse("503 Service Unavailable").await;
        }
        // Said once the tunnel is up: a dial that the policy refuses is no tunnel.
        let report = || {
            if self.unnamed_reported.borrow_mut().insert(format!("{host}\0{why}")) {
                self.log(&format!(
                    "[TeamRouter] MITM: tunnelling {host} untouched, on the client's own login{until}: it arrived while an account added since the proxy started needed that host, and {why}"
                ));
            }
        };
        self.tunnel(socket, host, port, Some(&report)).await;
    }

    /// End the tunnel here and serve what is inside.
    async fn intercept(&self, mut socket: Socket, host: &str, pin: Option<String>, client: Option<String>) {
        // A WebSocket over HTTP/2 cannot be relayed here, and a client that settles on h2 has no other way to open one;
        // `mitm.http1Only` offers HTTP/1.1 alone.
        let http1_only = self.context.config.borrow()["mitm"]["http1Only"] == true;
        let Some(config) = self.leaf_for(host, http1_only).await else {
            return socket.refuse("502 Bad Gateway").await;
        };
        socket.write_text(ESTABLISHED).await;
        let info = socket.info.clone();
        let accepted = clock::with_timeout(HANDSHAKE_TIMEOUT_MS, tls::accept(Box::new(socket), config)).await;
        let Some(Ok(accepted)) = accepted else { return };
        let protocol = if accepted.alpn.as_deref() == Some("h2") { Protocol::Http2 } else { Protocol::Http1 };
        let handler = Rc::new(Tunnelled { context: self.context.clone(), log: self.log.clone(), pin, client });
        // As long as the proxy's own port holds an idle connection: the same client pools are in front of both.
        let server = Server::new(handler, ServerOptions { keep_alive_timeout_ms: KEEP_ALIVE_TIMEOUT_MS });
        server.serving(accepted.io, info, protocol).await;
    }
}

/// The server inside a terminated tunnel. Its CONNECT authenticated the client and may have pinned it to an account.
struct Tunnelled {
    context: Rc<ProxyContext>,
    log: LineFn,
    pin: Option<String>,
    client: Option<String>,
}

impl Handler for Tunnelled {
    fn request(self: Rc<Self>, req: Request, res: Response) -> LocalBoxFuture<'static, ()> {
        // Only HTTP/2 brings one here.
        if req.method == "CONNECT" {
            (self.log)(
                "[TeamRouter] A client tried to open a WebSocket over HTTP/2, which this proxy cannot relay. Remote Control will appear connected and silently deliver nothing. Set \"mitm\": { \"http1Only\": true } in the config to force HTTP/1.1 (see #164).",
            );
            res.write_head(405, Headers::new());
            res.end();
            return Box::pin(async {});
        }
        let answer = res.clone();
        let handling = async move {
            let (pin, client) = (self.pin.as_deref(), self.client.as_deref());
            handle_tunnelled(self.context.clone(), req, res, pin, client).await;
        };
        Box::pin(answer_unhandled(handling, answer))
    }

    fn takes_upgrades(&self) -> bool {
        true
    }

    fn upgrade(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        Box::pin(async move {
            let Handshake { mut request, socket } = handshake;
            let ctx = &self.context;
            let target = upgrade_upstream_for(request.headers.get("host"), &ctx.config.borrow(), &ctx.upstream);
            let Some(target) = target else {
                let host = Value::String(safe_line(request.headers.get_or_empty("host"), 64));
                (self.log)(&format!(
                    "[TeamRouter] MITM: refusing a WebSocket Upgrade for host {}, which this proxy does not intercept",
                    js::stringify(&host)
                ));
                return socket.refuse("421 Misdirected Request").await;
            };
            // A provider's inference over a WebSocket cannot be pooled here: it would run on the client's own login
            // with nothing booked. The client reads this status as "no WebSocket" and falls back to HTTPS.
            let provider = provider_for_path(&request.url);
            if provider != DEFAULT_PROVIDER {
                (self.log)(&format!(
                    "[TeamRouter] MITM: refusing a {provider} WebSocket for {} — it would run on the client's own login, not the pool; the client falls back to HTTPS",
                    safe_line(&request.url, 96)
                ));
                return socket.refuse("501 Not Implemented").await;
            }
            let options = {
                let config = ctx.config.borrow();
                consume_proxy_key_bearer(&mut request.headers, &config["proxy"]);
                UpgradeOptions {
                    client: self.client.clone(),
                    client_usage: ctx.client_usage.clone(),
                    log: self.log.clone(),
                    strip_overage: should_strip_overage_headers(&config),
                    strip: usage_dimension_header_names(&config["proxy"]),
                }
            };
            relay_upgrade(Handshake { request, socket }, &target, ctx.sx.as_ref(), options).await;
        })
    }
}

#[cfg(test)]
mod tests;
