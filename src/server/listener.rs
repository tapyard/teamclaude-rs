//! The forwarding listener (`src/server.js`, 2399–3365: `createProxyRequestListener` and its helpers): from an
//! admitted request to `forward_request` and the books it is entered in, for the proxy's own port and for the MITM
//! listener.
//!
//! The order of the checks is part of the behaviour. Everything up to the body needs only the head of the request; the
//! rest is decided on the whole of it, because it has to be sent again to another account.

// Until the merge with package H.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use futures_util::FutureExt;
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::auth::{loopback_exempt, request_authority};
use super::body::{Placement, place_conversation};
use super::forward::{Booked, ForwardContext, forward_request};
use super::pins::{Pin, UnknownPin, resolve_account_pin, resolve_pin_list};
use super::quota_headers::{should_pool_quota_headers, should_strip_overage_headers, should_synthesize_quota_headers};
use super::refusals::{answer, error_body, respond};
use super::request_logs::{bound, resolve_log_level, resolve_log_max_body_bytes};
use super::stream::resolve_stream_failover;
use super::{ActivityInfo, ProxyContext};
use crate::account_manager::{AccountManager, AccountRef};
use crate::anthropic_pricing::{Unpriced, limit_cost};
use crate::classification_path::classification_path;
use crate::client_usage::{create_usage_recorder, resolve_usage_dimensions, usage_dimension_header_names};
use crate::clock::{now_ms, with_timeout};
use crate::compact_before_switch::{
    CompactFacts, CompactSettings, SwitchWindow, decide_compact_before_switch, prompt_too_long_body,
    resolve_compact_before_switch,
};
use crate::conversation::pin_key_for;
use crate::crypto::random_uuid;
use crate::drain::DRAIN_RETRY_AFTER_SECONDS;
use crate::error::{Error, Result};
use crate::js::{self, truthy};
use crate::model::{
    TopLevelFieldFinder, model_glob_matches, parse_advisor_model, parse_request_effort, parse_request_stream,
};
use crate::provider::{DEFAULT_PROVIDER, is_subscription_account, provider_for_path, provider_of};
use crate::safe_text::{SAFE_LINE_MAX, safe_line};
use crate::server::relay;
use crate::session_tracker::SessionMetadata;
use crate::transport::{Headers, Request, Response};
use crate::usage::limits::limit_refusal;
use crate::usage::record::record_request;
use crate::{console, console_error, console_log};

/// Echoed on every response of the listener: the caller's `x-request-id` when it is a plain token, else a new
/// UUID. For correlation only.
pub const CORRELATION_HEADER: &str = "x-teamclaude-request-id";

/// The cap on a buffered request body: well above a Claude Code request, below what the API itself takes. Per request;
/// `LargeBodies` spreads out the sum.
pub const DEFAULT_MAX_BODY_BYTES: f64 = 64.0 * 1024.0 * 1024.0;

const MIB: usize = 1024 * 1024;

/// Bodies above `LARGE_BODY` take turns, so that a burst of uploads does not hold more than `LARGE_BODIES_TOTAL` at a
/// time: each is kept whole until its answer begins, and a small server has no room for many. A smaller body never waits.
/// Nothing is refused for it either: after `LARGE_BODY_WAIT_MS` a body goes in regardless, since those before it may be
/// waiting for quota, which can take hours. By then it must not have cost the request: a client in front that finds
/// nobody taking its bytes gives up, nginx after 60 seconds (`proxy_send_timeout`).
const LARGE_BODY: usize = 8 * MIB;
const LARGE_BODIES_TOTAL: usize = 192 * MIB;
const LARGE_BODY_WAIT_MS: f64 = 45_000.0;

/// The part of the room that a body takes, until it is dropped.
pub type Room = OwnedSemaphorePermit;

/// The room for large bodies of one server, counted in MiB, in the order of arrival. What is counted is the body as it
/// came, once, since the attempts share its bytes, and any copy that a rewrite makes of it.
#[derive(Clone)]
pub struct LargeBodies(Arc<Semaphore>);

impl Default for LargeBodies {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(LARGE_BODIES_TOTAL / MIB)))
    }
}

impl LargeBodies {
    /// Room for a body of `bytes`, after a wait if need be.
    async fn enter(&self, bytes: usize, res: &Response) -> Option<Room> {
        let turn = self.0.clone().acquire_many_owned(share_of(bytes));
        tokio::select! {
            turn = with_timeout(LARGE_BODY_WAIT_MS, turn) => turn?.ok(),
            () = res.closed() => None,
        }
    }

    /// The room for what is held already or cannot wait, as far as there is any: those who can wait see less of it.
    pub(super) fn note(&self, bytes: usize) -> Option<Room> {
        let share = share_of(bytes).min(u32::try_from(self.0.available_permits()).ok()?);
        (bytes > LARGE_BODY).then(|| self.0.clone().try_acquire_many_owned(share).ok())?
    }
}

/// How much of the room a body of `bytes` takes. One larger than all of it takes all.
fn share_of(bytes: usize) -> u32 {
    u32::try_from(bytes.min(LARGE_BODIES_TOTAL).div_ceil(MIB)).unwrap_or(u32::MAX)
}

#[cfg(test)]
impl LargeBodies {
    pub fn free(&self) -> usize {
        self.0.available_permits()
    }

    pub fn take_all(&self) -> OwnedSemaphorePermit {
        self.0.clone().try_acquire_many_owned(self.free() as u32).unwrap()
    }
}

/// A body and the room it takes, given back when the last copy of the bytes goes.
struct Housed {
    bytes: Bytes,
    _room: Room,
}

impl AsRef<[u8]> for Housed {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Whether the client said that its body is larger than `max`: then none of it needs to be read.
pub(super) fn states_more_than(headers: &Headers, max: f64) -> bool {
    headers.get("content-length").and_then(|v| v.parse::<u64>().ok()).is_some_and(|stated| stated as f64 > max)
}

/// The code a request's signal carries when its client went away.
pub const CLIENT_GONE: &str = "TEAMCLAUDE_CLIENT_GONE";

pub fn client_gone_error() -> Error {
    Error::coded(CLIENT_GONE, "client disconnected")
}

/// `proxy.maxBodyBytes`; 0 is no limit.
pub fn resolve_max_body_bytes(config: &Value) -> f64 {
    let max = bound(&config["proxy"]["maxBodyBytes"], DEFAULT_MAX_BODY_BYTES);
    if max == 0.0 { f64::INFINITY } else { max }
}

/// The id a caller reads its own request back from.
pub fn caller_request_id(headers: &Headers) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-');
    headers
        .get("x-request-id")
        .filter(|id| (1..=128).contains(&id.len()) && id.chars().all(plain))
        .map_or_else(random_uuid, str::to_string)
}

/// Whether the path carries `.` or `..` in any spelling. Every classification here is a prefix test, while the
/// path is resolved elsewhere, so such a path could reach another endpoint than the one it was judged as.
pub fn has_dot_segment(url: &str) -> bool {
    classification_path(url).split('/').any(|s| s == "." || s == "..")
}

/// Whether a text can name a session: not only a UUID, since other clients tag theirs too, but nothing odd. It becomes
/// a key of the session tracker and a column of the TUI.
pub fn is_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The session a request belongs to; a malformed id is none. Claude Code's header wins over that of the Codex CLI,
/// which is general enough for a proxy in front to set.
pub fn client_session_id(headers: &Headers) -> Option<&str> {
    headers.get("x-claude-code-session-id").or_else(|| headers.get("session-id")).filter(|id| is_session_id(id))
}

/// Whether a path is a completion: the only thing a session can starve for. A token count goes on working when
/// completions do not.
pub fn is_completion_path(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or("");
    path.ends_with("/v1/messages") || path.ends_with("/responses")
}

/// The `caller` of a usage row: the client key's name, else who a caller without one is.
pub fn usage_caller_label(client: Option<&str>, is_local: bool, proxy_config: &Value) -> String {
    if let Some(client) = client.filter(|c| !c.is_empty()) {
        return client.to_string();
    }
    let keyed = truthy(&proxy_config["apiKey"])
        || proxy_config["clientKeys"].as_array().is_some_and(|keys| keys.iter().any(|k| truthy(&k["key"])));
    match (keyed, is_local) {
        (false, _) => "(open)",
        (true, true) => "(local)",
        (true, false) => "(shared)",
    }
    .into()
}

// ── The books of a request ───────────────────────────────────

thread_local! {
    /// One sequence for the process: the activity hooks tell requests apart by it, whichever listener took them.
    static LAST_REQUEST_ID: Cell<u64> = const { Cell::new(0) };
    /// Which models were charged at the highest rate, each said once; bounded, since the client names them.
    static CEILING_CHARGED: RefCell<HashSet<String>> = RefCell::default();
}

fn next_request_id() -> u64 {
    LAST_REQUEST_ID.set(LAST_REQUEST_ID.get() + 1);
    LAST_REQUEST_ID.get()
}

/// Such a key stops short of its real spend, and the refusal it gets names only the total.
fn note_ceiling_charge(unpriced: &Unpriced) {
    let key = format!("{}\n{}", unpriced.model, unpriced.reason);
    let new = CEILING_CHARGED.with_borrow_mut(|said| said.len() < 64 && said.insert(key));
    if new {
        console_error!(
            "[TeamClaude] weeklyUsd: a reply for \"{}\" has no list price ({}), so it counts against client key limits at the highest rate in the price table",
            safe_line(&unpriced.model, 64),
            unpriced.reason
        );
    }
}

/// The outcome of a request answered before `begin_session`. Past the body it is that of its conversation; before,
/// only the client session is known, and every conversation of it takes the outcome.
fn record_early_outcome(
    manager: &AccountManager,
    pin_key: Option<&str>,
    session_id: Option<&str>,
    url: &str,
    usable: bool,
) {
    if !is_completion_path(&classification_path(url)) {
        return;
    }
    if pin_key.is_some_and(|key| !key.is_empty()) {
        manager.record_outcome(pin_key, Some(usable));
    } else {
        manager.record_outcome_for_session(session_id, Some(usable));
    }
}

/// The activity entry of a request, from `on_request_start` to the one `on_request_end`.
struct Row {
    /// Telemetry the activity log hides.
    hidden: bool,
    /// What every report of this request says.
    info: ActivityInfo,
    id: u64,
    /// Started and not yet ended.
    open: bool,
}

/// What the parts of handling one request share.
struct Handling<'a> {
    server: &'a Rc<ProxyContext>,
    res: &'a Response,
    /// The key bound to the listener, and the one the request came with.
    client: Option<String>,
    row: RefCell<Row>,
    /// The client left in the middle of its body. Seen before the connection itself is known to be closed.
    cut_off: Cell<bool>,
}

impl Handling<'_> {
    fn manager(&self) -> &Rc<AccountManager> {
        &self.server.manager
    }

    fn hidden(&self) -> bool {
        self.row.borrow().hidden
    }

    /// Report the end, unless the row is hidden or was closed. It counts as closed before the hook runs: a hook that
    /// fails is not called twice for one request.
    fn end(&self, change: impl FnOnce(&mut ActivityInfo)) {
        let mut info = {
            let mut row = self.row.borrow_mut();
            row.open = false;
            if row.hidden {
                return;
            }
            row.info.clone()
        };
        change(&mut info);
        let id = self.row.borrow().id;
        if let Some(tell) = self.server.hooks.on_request_end.get() {
            tell(id, &info);
        }
    }

    /// Answer a pin that names nobody.
    fn unknown_pin(&self, unknown: &UnknownPin, session_id: Option<&str>, url: &str) {
        self.row.borrow_mut().id = next_request_id();
        self.end(|info| {
            info.account = Some(format!("(unknown pin: \"{}\")", unknown.label));
            info.status = Some(404);
        });
        respond(self.res, 404, None, &error_body("not_found_error", &unknown.message));
        record_early_outcome(self.manager(), None, session_id, url, true);
    }
}

/// Handle a request that passed the gates. What comes through a tunnel says neither of these itself: the pin of the
/// tunnel (`TC_ACCT`, as the client wrote it) and the client key its CONNECT came with.
pub(super) async fn handle(
    server: Rc<ProxyContext>,
    req: Request,
    res: Response,
    pin: Option<&str>,
    client: Option<&str>,
) {
    let caller = caller_request_id(&req.headers);
    // Before anything else, so that every answer carries it.
    res.set_header(CORRELATION_HEADER, caller.as_str());
    let hidden = req.url.starts_with("/api/event_logging") && server.config.borrow()["eventLogging"] != "show";
    let info = ActivityInfo {
        caller_request_id: Some(caller),
        method: Some(req.method.clone()),
        path: Some(req.url.clone()),
        ..ActivityInfo::default()
    };
    let client = req.tc_client.clone().or_else(|| client.map(str::to_string));
    let handling = Handling {
        server: &server,
        res: &res,
        client,
        row: Row { hidden, info, id: 0, open: false }.into(),
        cut_off: Cell::new(false),
    };
    let failure = match AssertUnwindSafe(serve(&handling, req, pin)).catch_unwind().await {
        Ok(Ok(())) => return,
        Ok(Err(err)) => err.stack(),
        // The panic hook has written its message; under the TUI it is only a remark there.
        Err(_) => "the handler panicked".into(),
    };
    report_failure(&format!("[TeamClaude] Unhandled error: {failure}"));
    // Whoever shows the activity holds an open row until it is told of the end.
    if handling.row.borrow().open {
        let left = handling.cut_off.get() || res.headers_sent() || res.client_gone();
        let status = if left { 499 } else { 502 };
        let close = || {
            handling.end(|info| {
                (info.account, info.status, info.pinned) = (None, Some(status), false);
                (info.model, info.effort, info.client) = (None, None, None);
            });
        };
        if std::panic::catch_unwind(AssertUnwindSafe(close)).is_err() {
            report_failure("[TeamClaude] activity hook failed while closing a request");
        }
    }
    answer_unhandled(&res);
}

/// Report a failure that is being recovered from. The console may be the TUI, whose broken drawing is often what
/// failed: a report that fails too must not cost the client its answer.
pub(super) fn report_failure(line: &str) {
    if std::panic::catch_unwind(AssertUnwindSafe(|| console::error(line))).is_err() {
        console::write_stderr(&format!("{line}\n"));
    }
}

/// The last answer that can be given: a 502 when nothing was sent, a cut connection when the answer is unfinished,
/// nothing when it is whole.
fn answer_unhandled(res: &Response) {
    if !res.headers_sent() && !res.client_gone() {
        answer(res, 502, None, "proxy_error", "Internal proxy error");
    } else if !res.writable_ended() {
        res.destroy();
    }
}

/// The pin in a `/tc-acct/<name>/…` path, deprecated in favour of `TC_ACCT` and kept for the warmer and direct callers:
/// the token, and the rest of the URL.
fn path_pin(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("/tc-acct/")?;
    let end = rest.find('/').filter(|end| *end > 0)?;
    Some(rest.split_at(end))
}

async fn serve(handling: &Handling<'_>, mut req: Request, forced_pin: Option<&str>) -> Result<()> {
    let (server, res) = (handling.server, handling.res);
    let manager = &server.manager;
    if has_dot_segment(&req.url) {
        let session_id = req.headers.get("x-claude-code-session-id").filter(|id| !id.is_empty());
        {
            let mut row = handling.row.borrow_mut();
            row.id = next_request_id();
            row.hidden = false;
            row.info.path = Some(safe_line(&req.url, SAFE_LINE_MAX));
            row.info.session_id = session_id.map(str::to_string);
        }
        handling.end(|info| {
            info.account = Some("(refused: dot-segment in path)".into());
            info.status = Some(400);
        });
        let message = "Request path must not contain dot-segments";
        respond(res, 400, None, &error_body("invalid_request_error", message));
        record_early_outcome(manager, None, session_id, &req.url, true);
        return Ok(());
    }

    // `eventLogging`, read each time so that the TUI's switch applies at once: `block` answers here and spends nothing.
    if req.url.starts_with("/api/event_logging") && server.config.borrow()["eventLogging"] == "block" {
        respond(res, 200, None, &json!({}));
        return Ok(());
    }

    // Before anything is taken or waited for.
    if server.drain.is_draining() {
        let mut headers = Headers::from([("content-type", "application/json")]);
        headers.set("retry-after", DRAIN_RETRY_AFTER_SECONDS.to_string());
        // Dropped for HTTP/2, which forbids it.
        headers.set("connection", "close");
        res.write_head(503, headers);
        let message = "The proxy is draining (shutting down or in maintenance). Retry shortly.";
        let mut body = error_body("overloaded_error", message);
        body["error"]["details"] = json!({"error_code": "draining"});
        res.end_with(js::stringify(&body));
        return Ok(());
    }
    let _in_flight = server.drain.enter();

    // With the exit address off the pinned one, hold rather than send: a 403 from an unexpected region reads as a dead
    // login.
    if let Some(egress) = server.egress.as_ref().filter(|egress| egress.enabled()) {
        let state = egress.wait_until_pinned(|| res.client_gone()).await;
        if res.client_gone() {
            return Ok(());
        }
        if !state.ok {
            record_early_outcome(manager, None, client_session_id(&req.headers), &req.url, false);
            let message = format!(
                "Egress is {}, not the pinned {} — not sending this request. Check the VPN.",
                state.ip.as_deref().unwrap_or("unknown"),
                state.expected.join(", ")
            );
            respond(res, 503, Some(30.0), &error_body("proxy_error", &message));
            return Ok(());
        }
    }

    // The client renews its own login itself; the accounts' tokens are renewed elsewhere.
    if req.method == "POST" && req.url == "/v1/oauth/token" {
        let (strip_overage, strip, max_body_bytes) = {
            let config = server.config.borrow();
            let strip = usage_dimension_header_names(&config["proxy"]);
            (should_strip_overage_headers(&config), strip, resolve_max_body_bytes(&config))
        };
        let sx = server.sx.as_ref();
        relay::relay_raw(req, res, &server.upstream, sx, max_body_bytes, strip_overage, &strip).await;
        return Ok(());
    }

    let mut pin = None;
    if let Some((raw, rest)) = path_pin(&req.url) {
        // Escaped by the client: one that cannot be decoded names nobody.
        let token = js::decode_uri_component(raw).ok();
        let indices = token.as_deref().and_then(|token| resolve_pin_list(manager, token));
        let shown = safe_line(token.as_deref().unwrap_or(raw), SAFE_LINE_MAX);
        let unknown = UnknownPin { message: format!("Unknown account pin \"{shown}\""), label: shown };
        pin = Pin::new(manager, &indices.unwrap_or_default(), unknown.clone());
        if pin.is_none() {
            let session_id = client_session_id(&req.headers).map(str::to_string);
            handling.row.borrow_mut().info.session_id = session_id.clone();
            handling.unknown_pin(&unknown, session_id.as_deref(), &req.url);
            return Ok(());
        }
        req.url = rest.to_string();
        handling.row.borrow_mut().info.path = Some(req.url.clone());
    }

    // From here the path is the one that will be sent, so this judges what upstream will see. A pinned account's token is
    // an account's token like any other, and none belongs on these paths.
    let Some(mut req) = relay_on_own_terms(server, req, res).await else { return Ok(()) };

    let session_id = client_session_id(&req.headers).map(str::to_string);
    handling.row.borrow_mut().info.session_id = session_id.clone();
    if pin.is_none() {
        // The pin of the tunnel, resolved per request: a reload can renumber the accounts while a tunnel is open.
        let named = forced_pin.map(|token| {
            let unknown = UnknownPin {
                label: safe_line(token, SAFE_LINE_MAX),
                message: format!("Unknown account pin \"{token}\" (from TC_ACCT)"),
            };
            (resolve_pin_list(manager, token), unknown)
        });
        // The operator's pin of the session (`switch --session`); the client's own is the more specific choice.
        let named = named.or_else(|| {
            let account = manager.session_pins.borrow_mut().get(session_id.as_deref(), now_ms())?;
            let unknown = UnknownPin {
                label: safe_line(&account, SAFE_LINE_MAX),
                message: format!(
                    "Unknown account pin \"{account}\" (session pin; clear it with: teamclaude switch --session --clear)"
                ),
            };
            Some((resolve_account_pin(manager, &account).map(|index| vec![index]), unknown))
        });
        if let Some((indices, unknown)) = named {
            pin = Pin::new(manager, &indices.unwrap_or_default(), unknown.clone());
            if pin.is_none() {
                handling.unknown_pin(&unknown, session_id.as_deref(), &req.url);
                return Ok(());
            }
        }
    }

    {
        let mut row = handling.row.borrow_mut();
        row.id = next_request_id();
        row.info.pinned = pin.is_some();
        row.info.client = handling.client.clone();
        // Before the hook runs: one that fails half-way has opened its row already.
        row.open = !row.hidden;
    }
    if !handling.hidden()
        && let Some(tell) = server.hooks.on_request_start.get()
    {
        let (id, info) = (handling.row.borrow().id, handling.row.borrow().info.clone());
        tell(id, &info);
    }

    let mut finder = TopLevelFieldFinder::new("model");
    let Some(body) = read_body(handling, &mut req, &mut finder).await? else {
        handling.end(|info| {
            info.account = Some("(too large)".into());
            info.status = Some(413);
            info.model = finder.value().map(str::to_string);
            info.client = None;
        });
        return Ok(());
    };
    let model = finder.value().map(str::to_string);
    dispatch(handling, &req, body, model, pin, session_id).await;
    Ok(())
}

/// The requests that never go out under an account: another provider's own pages, the usage summary, the client's
/// identity plane. Answers one of these; any other comes back.
async fn relay_on_own_terms(server: &Rc<ProxyContext>, req: Request, res: &Response) -> Option<Request> {
    let path = classification_path(&req.url);
    let (passthrough, own, strip_overage, strip) = {
        let config = server.config.borrow();
        (
            relay::client_passthrough_origin(request_authority(&req), &req.url, &config, &server.manager),
            relay::is_client_credential_path(&path, &config),
            should_strip_overage_headers(&config),
            usage_dimension_header_names(&config["proxy"]),
        )
    };
    let origin = match passthrough {
        Some(origin) => origin,
        None if req.method == "GET" && path == "/api/oauth/usage" => {
            relay::send_oauth_usage(&server.manager, res);
            return None;
        }
        None if own => server.upstream.clone(),
        None => return Some(req),
    };
    relay::relay_stream(req, res, &origin, server.sx.as_ref(), strip_overage, &strip).await;
    None
}

/// Read the body whole, showing the model as soon as it is seen, usually in the first chunk. `None` when it is over the
/// limit and was refused; an error when the client left in the middle of it.
async fn read_body(
    handling: &Handling<'_>,
    req: &mut Request,
    finder: &mut TopLevelFieldFinder,
) -> Result<Option<Bytes>> {
    let max = resolve_max_body_bytes(&handling.server.config.borrow());
    let stated = req.headers.get("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    if states_more_than(&req.headers, max) {
        relay::refuse_oversized_body(req, handling.res).await;
        return Ok(None);
    }
    let large = &handling.server.large_bodies;
    // The streams of an HTTP/2 connection share its window: one that is not read would hold up the others.
    let may_wait = req.http_version_major < 2;
    let make_room = async |bytes| if may_wait { large.enter(bytes, handling.res).await } else { large.note(bytes) };
    let mut large_seen = stated > LARGE_BODY;
    let mut room = if large_seen { make_room(stated).await } else { None };
    let mut body = BytesMut::new();
    while let Some(chunk) = req.body.next().await {
        let chunk = chunk.inspect_err(|_| handling.cut_off.set(true))?;
        if (body.len() + chunk.len()) as f64 > max {
            relay::refuse_oversized_body(req, handling.res).await;
            return Ok(None);
        }
        if !large_seen && body.len() + chunk.len() > LARGE_BODY {
            // Its length was not stated: it may grow to the cap.
            large_seen = true;
            room = make_room(max.min(LARGE_BODIES_TOTAL as f64) as usize).await;
        }
        if body.is_empty() {
            // Once and not in steps; no more than an ordinary request is taken at its word.
            body.reserve(stated.min(8 * 1024 * 1024).max(chunk.len()));
        }
        body.extend_from_slice(&chunk);
        if !finder.done
            && finder.push(&chunk).is_some()
            && !handling.hidden()
            && let Some(tell) = handling.server.hooks.on_request_model.get()
        {
            let (id, info) = (handling.row.borrow().id, handling.row.borrow().info.clone());
            tell(id, &ActivityInfo { model: finder.value().map(str::to_string), ..info });
        }
    }
    let bytes = body.freeze();
    if let Some(room) = &mut room {
        // It did not grow to the cap.
        drop(room.split(room.num_permits().saturating_sub(share_of(bytes.len()) as usize)));
    }
    Ok(Some(match room {
        Some(room) => Bytes::from_owner(Housed { bytes, _room: room }),
        None => bytes,
    }))
}

/// The checks on the whole request, then the forward, then the books.
async fn dispatch(
    handling: &Handling<'_>,
    req: &Request,
    body: Bytes,
    model: Option<String>,
    pin: Option<Pin>,
    session_id: Option<String>,
) {
    let (server, res) = (handling.server, handling.res);
    let (manager, client) = (&server.manager, handling.client.clone());
    let advisor_model = parse_advisor_model(&body);
    let provider = provider_for_path(&req.url);
    // Session-aware routing follows the conversation, which owns a prompt cache, not the client session, which every
    // subagent of it shares.
    let placement = match session_id.as_deref().filter(|_| provider == DEFAULT_PROVIDER) {
        Some(session_id) => place_conversation(manager, &body, session_id),
        None => Placement { pin_key: pin_key_for(session_id.as_deref(), None), ..Placement::default() },
    };
    let pin_key = placement.pin_key.as_deref();
    let effort = parse_request_effort(&body, provider.as_str());
    {
        let mut row = handling.row.borrow_mut();
        row.info.model = model.clone();
        row.info.effort = effort.clone();
    }
    if effort.is_some()
        && !handling.hidden()
        && let Some(tell) = server.hooks.on_request_model.get()
    {
        let (id, info) = (handling.row.borrow().id, handling.row.borrow().info.clone());
        tell(id, &info);
    }

    // A model no account can serve would be rate-limited upstream and hang the client; a plain 400 lets it go on.
    let blocked = model.as_deref().filter(|m| !m.is_empty()).and_then(|model| {
        let config = server.config.borrow();
        let patterns = config["blockedModels"].as_array().into_iter().flatten().filter_map(Value::as_str);
        patterns.into_iter().find(|p| model_glob_matches(p, model)).map(|p| (model, p.to_string()))
    });
    if let Some((model, pattern)) = blocked {
        let message = format!("Model \"{model}\" is blocked by teamclaude (matched \"{pattern}\").");
        answer(res, 400, None, "invalid_request_error", &message);
        record_early_outcome(manager, pin_key, None, &req.url, true);
        handling.row.borrow_mut().hidden = false;
        return handling.end(|info| {
            info.account = Some("(blocked)".into());
            info.status = Some(400);
            info.pinned = false;
            info.client = None;
        });
    }

    let (caller, over_limit) = {
        let config = server.config.borrow();
        let proxy = &config["proxy"];
        let local = loopback_exempt(&req.headers, req.socket.remote_address.as_deref(), proxy);
        let refusal = limit_refusal(&server.limiter.borrow(), proxy, client.as_deref(), now_ms());
        (usage_caller_label(client.as_deref(), local, proxy), refusal)
    };
    // 403 and not 429: Claude Code retries a 429.
    if let Some(message) = over_limit {
        answer(res, 403, None, "permission_error", &message);
        record_early_outcome(manager, pin_key, session_id.as_deref(), &req.url, true);
        if !handling.hidden() {
            record_request(
                &server.usage_store,
                &json!({"caller": caller, "model": model, "account": null, "status": 403, "capped": true,
                    "sessionId": session_id}),
            );
        }
        return handling.end(|info| {
            info.account = Some("(over weekly limit)".into());
            info.status = Some(403);
            info.pinned = false;
        });
    }

    if let (None, Some(session_id), Some(pin_key), true) =
        (&pin, session_id.as_deref(), pin_key, provider == DEFAULT_PROVIDER)
        && let Some(ask) = compact_ask_for(server, req, body.len() as f64, pin_key, session_id, &model, &advisor_model)
        && !res.headers_sent()
        && !res.client_gone()
    {
        return ask_to_compact(handling, req, body.len() as f64, pin_key, session_id, &ask);
    }

    // What the request reads of the config is read here: retries keep it, and a reload applies to later requests.
    let ctx = {
        let config = server.config.borrow();
        let proxy = &config["proxy"];
        let dimensions = resolve_usage_dimensions(proxy, &req.headers);
        let labels: Map<String, Value> = dimensions.iter().map(|d| (d.name.clone(), d.key.clone().into())).collect();
        let metadata = SessionMetadata {
            client: client.as_deref(),
            session_id: session_id.as_deref(),
            conversation: placement.conversation.as_deref(),
            dimensions: Some(&labels),
        };
        manager.begin_session(pin_key, Some(&metadata));
        ForwardContext {
            request_id: handling.row.borrow().id,
            caller_request_id: handling.row.borrow().info.caller_request_id.clone().unwrap_or_default(),
            advisor_model,
            stream_requested: parse_request_stream(&body),
            fleet_message_threads: config["messageThreads"] == true,
            pin_key: placement.pin_key.clone(),
            thread: placement.thread,
            recorder: create_usage_recorder(
                client.as_deref(),
                server.client_usage.clone(),
                dimensions,
                server.dimension_usage.clone(),
            ),
            // The operator's labels for this proxy, which are none of upstream's business.
            strip_headers: usage_dimension_header_names(proxy),
            strip_overage: should_strip_overage_headers(&config),
            synthesize_quota: should_synthesize_quota_headers(&config),
            pool_quota: should_pool_quota_headers(&config),
            log_level: resolve_log_level(&config),
            log_max_body_bytes: resolve_log_max_body_bytes(&config),
            stream_failover: resolve_stream_failover(&config),
            pin,
            hold_budget_ms: server.hold_ms,
            ..ForwardContext::new(provider, model, res.departure_signal(client_gone_error()))
        }
    };
    ctx.recorder.record_request();
    let mut session = OpenRequest { handling, url: &req.url, caller, ctx, closed: false };
    let forwarded = AssertUnwindSafe(forward_request(server, req, res, body, &mut session.ctx)).catch_unwind().await;
    if forwarded.is_err() {
        session.ctx.outcome.status.get_or_insert(502);
        report_failure("[TeamClaude] Unhandled error: the forward path panicked");
        answer(res, 502, None, "proxy_error", "Internal proxy error");
    }
    session.close();
}

/// A request between `begin_session` and its books, which are kept exactly once however it ends.
struct OpenRequest<'a> {
    handling: &'a Handling<'a>,
    url: &'a str,
    caller: String,
    ctx: ForwardContext,
    closed: bool,
}

impl OpenRequest<'_> {
    fn close(&mut self) {
        if std::mem::replace(&mut self.closed, true) {
            return;
        }
        let Self { handling, ctx, .. } = self;
        let (server, res, client) = (handling.server, handling.res, handling.client.as_deref());
        let manager = &server.manager;
        let outcome = &mut ctx.outcome;
        // The signal fires a moment after the client left.
        let leaving = res.client_gone() && !res.writable_ended() && !outcome.proxy_closed;
        if ctx.signal.aborted() || outcome.abandoned || leaving {
            outcome.status = Some(499);
        }
        let usable = match (outcome.delivered, outcome.abandoned) {
            _ if !is_completion_path(&classification_path(self.url)) => None,
            (true, _) => Some(true),
            (false, true) => None,
            (false, false) => Some(false),
        };
        manager.end_session(ctx.pin_key.as_deref(), usable);

        // One row and one booking per request, where every outcome comes through. A stream the proxy had to cut after
        // its 200 is a 502 here.
        let booked: Booked = ctx.booked.take();
        let model = outcome.sent_model.as_deref().or(ctx.model.as_deref());
        let cost = limit_cost(model, booked.cache_usage.as_ref().unwrap_or(&Value::Null));
        if let Some(client) = client {
            server.limiter.borrow_mut().book(client, cost.micro, now_ms());
            if let Some(unpriced) = cost.unpriced.as_ref().filter(|_| cost.micro > 0.0) {
                note_ceiling_charge(unpriced);
            }
        }
        if !handling.hidden() {
            // A remark in parentheses is no account.
            let is_account = |name: &String| manager.list().iter().any(|a: &AccountRef| a.borrow().name == *name);
            let cut = outcome.proxy_closed && outcome.status.unwrap_or(200) < 300;
            let info = &handling.row.borrow().info;
            record_request(
                &server.usage_store,
                &json!({
                    "caller": self.caller,
                    "account": outcome.account.as_ref().filter(|name| is_account(name)),
                    "model": ctx.model,
                    "status": if cut { Some(502) } else { outcome.status },
                    // Only a named key's spend is read back at the start.
                    "costMicro": js::value::number(if client.is_some() { cost.micro } else { 0.0 }),
                    "sessionId": info.session_id,
                    "requestId": outcome.upstream_request_id,
                    "input": js::value::number(booked.input),
                    "cacheRead": js::value::number(booked.cache_read),
                    "cacheWrite": js::value::number(booked.cache_write),
                    "output": js::value::number(booked.output),
                }),
            );
        }
        handling.end(|info| {
            info.account = outcome.account.take();
            info.status = outcome.status;
            info.pinned = ctx.pin.is_some();
            info.attempts = outcome.attempts;
            info.cache_usage = booked.cache_usage;
            info.error_type = outcome.error_type.take();
        });
    }
}

impl Drop for OpenRequest<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

// ── Compact before a switch ──────────────────────────────────

/// The conversation is asked to compact before its account switches.
struct CompactAsk {
    account: AccountRef,
    window: SwitchWindow,
    settings: CompactSettings,
}

/// Whether to answer a long conversation once with the API's own "prompt is too long" (`compactBeforeSwitch`): Claude
/// Code then compacts it on the account that holds its cache, and the switch that comes carries a summary. Only for a
/// completion on a Claude subscription at Anthropic, whose error this is.
fn compact_ask_for(
    server: &ProxyContext,
    req: &Request,
    body_bytes: f64,
    pin_key: &str,
    session_id: &str,
    model: &Option<String>,
    advisor_model: &Option<String>,
) -> Option<CompactAsk> {
    let settings = resolve_compact_before_switch(&server.config.borrow()["compactBeforeSwitch"])?;
    if body_bytes < settings.min_body_bytes || req.method != "POST" {
        return None;
    }
    if !classification_path(&req.url).split('?').next().unwrap_or("").ends_with("/v1/messages") {
        return None;
    }
    let manager = &server.manager;
    let account =
        manager.conversation_host(Some(pin_key), model.as_deref(), advisor_model.as_deref(), DEFAULT_PROVIDER)?;
    if !account.with(|a| is_subscription_account(a) && provider_of(a) == DEFAULT_PROVIDER && a.upstream.is_none()) {
        return None;
    }
    let windows = manager.switch_windows(&account, model.as_deref());
    let decision = decide_compact_before_switch(CompactFacts {
        settings: Some(settings),
        body_bytes,
        pin_key: Some(pin_key),
        session_id: Some(session_id),
        windows: Some(&windows),
        asks: &manager.compact_asks.borrow(),
    });
    let window = decision.window.filter(|_| decision.ask)?;
    Some(CompactAsk { account, window, settings })
}

fn ask_to_compact(
    handling: &Handling<'_>,
    req: &Request,
    body_bytes: f64,
    pin_key: &str,
    session_id: &str,
    ask: &CompactAsk,
) {
    let manager = handling.manager();
    // Before the answer: the request to compact follows at once and has to find it.
    manager.compact_asks.borrow_mut().record(pin_key, session_id, body_bytes, ask.settings.cooldown_ms);
    // Without a `request-id`: upstream issued none.
    handling.res.write_head(400, [("content-type", "application/json"), ("x-should-retry", "false")]);
    handling.res.end_with(prompt_too_long_body(body_bytes));
    let percent = |share: f64| format!("{}%", js::round(share * 100.0));
    let name = safe_line(&ask.account.name(), 64);
    console_log!(
        "[TeamClaude] Asked session {} to compact before \"{name}\" switches: {} is at {}, switch threshold {}, request body {body_bytes} bytes. Answered 400 \"prompt is too long\" here; nothing was sent upstream (compactBeforeSwitch)",
        js::utf16_slice(session_id, 0, 8),
        ask.window.bucket,
        percent(ask.window.utilization.unwrap_or(0.0)),
        percent(ask.window.threshold)
    );
    record_early_outcome(manager, Some(pin_key), None, &req.url, true);
    handling.end(|info| {
        info.account = Some(format!("(compact before switch: {name})"));
        info.status = Some(400);
        info.pinned = false;
    });
}
