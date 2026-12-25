//! The request handler of the proxy's own port and the control plane (`src/server.js`, 958–1843): the gates in
//! their order, then the routes, then the forwarding listener.
//!
//! The order of the checks is part of the behaviour. `/teamclaude/dashboard` and `/teamclaude/login/*` are not part of
//! this version (docs/differences.md) and end as any unknown control route does.

use std::rc::Rc;

use serde_json::{Map, Value, json};

use super::auth::{
    ClientAuth, authorize_base_url_client, caller_view, client_key_refusal, is_control_path, is_local_host_header,
    is_quota_read, is_same_origin_control_request, keyless_mcp_refusal, loopback_exempt, request_authority,
    resolve_client_auth,
};
use super::listener::{self, is_session_id, states_more_than};
use super::pins::resolve_account_pin;
use super::quota_headers::should_strip_overage_headers;
use super::relay::{relay_http_forward, send_oauth_usage};
use super::{ProxyContext, Reloaded};
use crate::account_manager::{AccountRef, SessionAdvice};
use crate::brand::legacy_control_url;
use crate::classification_path::classification_path;
use crate::cliproxy_api::{is_cliproxy_path, presented_management_key, serve_cliproxy_api};
use crate::clock::now_ms;
use crate::config::atomic_config_update;
use crate::config_ops::{CONFIG_OP_ERROR, set_threshold, threshold_ratio};
use crate::error::{Error, Result};
use crate::identity::AccountRecord;
use crate::identity::email_of;
use crate::js;
use crate::local_ai::{is_local_ai_path, serve_local_ai_passthrough};
use crate::mcp_tools::{ToolContext, serve_management_mcp};
use crate::provider::{Provider, can_serve_provider, provider_of};
use crate::reset_actions::{ResetActions, oauth_account};
use crate::safe_text::safe_line;
use crate::transport::{Request, Response, parse_url};
use crate::upstream_fetch::{PoolStatus, upstream_pool_status};
use crate::usage::limits::client_limit_status;
use crate::usage::routes::handle_usage_route;
use crate::{console_error, console_log};

/// Control bodies carry a couple of fields; anything larger is a mistake or an attack.
const MAX_CONTROL_BODY: usize = 64 * 1024;

/// The message of a control body past its cap; `serve_mcp` tells it by that too.
pub const BODY_TOO_LARGE: &str = "body too large";

/// Read a control request's body as text.
pub async fn read_control_body(req: &mut Request) -> Result<String> {
    if states_more_than(&req.headers, MAX_CONTROL_BODY as f64) {
        return Err(Error::new(BODY_TOO_LARGE));
    }
    let mut body = Vec::new();
    while let Some(chunk) = req.body.next().await {
        let chunk = chunk?;
        if body.len() + chunk.len() > MAX_CONTROL_BODY {
            return Err(Error::new(BODY_TOO_LARGE));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// A refusal in the shape of the model API's errors.
fn refuse(res: &Response, status: u16, kind: &str, message: &str) {
    res.send_json(status, &json!({"type": "error", "error": {"type": kind, "message": message}}));
}

/// A refusal of the control plane.
fn deny(res: &Response, status: u16, error: impl Into<String>) {
    res.send_json(status, &json!({"ok": false, "error": error.into()}));
}

/// `JSON.parse(body || '{}')`. A body that cannot be used is answered here; the parser's own words stay out of the
/// answer.
async fn json_body(req: &mut Request, res: &Response) -> Option<Value> {
    let body = match read_control_body(req).await {
        Ok(text) if text.is_empty() => Ok(json!({})),
        Ok(text) => js::parse(&text),
        Err(err) => Err(err),
    };
    match body {
        Ok(body) => Some(body),
        Err(err) if err.message == BODY_TOO_LARGE => {
            // What was not read of the body ends the connection.
            res.set_header("connection", "close");
            deny(res, 413, "request body too large");
            None
        }
        Err(_) => {
            deny(res, 400, "invalid request body");
            None
        }
    }
}

/// A field that has to be a string with something in it.
fn named<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body[key].as_str().filter(|s| !js::trim(s).is_empty())
}

pub(super) async fn handle_request(ctx: Rc<ProxyContext>, mut req: Request, res: Response) {
    // The control plane's new name, once and for every route below.
    if let Some(url) = legacy_control_url(&req.url) {
        req.url = url;
    }

    let cliproxy = is_cliproxy_path(&classification_path(&req.url));
    let (auth, local, bound) = {
        let config = ctx.config.borrow();
        let proxy = &config["proxy"];
        let local = loopback_exempt(&req.headers, req.socket.remote_address.as_deref(), proxy);
        // A CLIProxyAPI client may show its key as `X-Management-Key`. Read there only, where nothing is forwarded.
        let auth = if cliproxy && !req.headers.contains("x-api-key") && req.headers.contains("x-management-key") {
            resolve_client_auth(proxy, presented_management_key(&req.headers).as_deref())
        } else {
            authorize_base_url_client(&mut req.headers, proxy)
        };
        (auth, local, ctx.bound_host(proxy))
    };
    if !auth.ok && !local {
        return refuse(&res, 401, "authentication_error", "Invalid proxy API key");
    }
    req.tc_client = auth.client.clone();

    // A page the operator visits can POST here without a preflight. It cannot read the answer, but moving the whole
    // fleet onto one account is damage enough. Not a content-type rule: that would break a bodiless `curl -X POST`.
    let cross_origin = !is_same_origin_control_request(&req.headers);
    if cross_origin && req.method == "POST" && req.url.starts_with("/teamclaude/") {
        return deny(&res, 403, "cross-origin request refused: the control plane is not reachable from a web page");
    }

    // A key for the model API only: no control route in any spelling, nor the CLIProxyAPI one, which lists accounts.
    if auth.inference_only && (cliproxy || is_control_path(&classification_path(&req.url))) && !is_quota_read(&req) {
        return deny(&res, 403, "a client key scoped to inference cannot reach the control plane");
    }

    // Before the body is read: a request that will not be honoured is never parsed.
    if req.method == "POST"
        && req.tc_client.is_some()
        && let Some(why) = client_key_refusal(&req.url)
    {
        return deny(&res, 403, why);
    }

    // A forward-proxy request. Ahead of the two checks below: a page cannot make a browser send this form, no pooled
    // credential goes with it, and its Host names the target.
    if is_absolute_http(&req.url) {
        let (strip_overage, proxy) = {
            let config = ctx.config.borrow();
            (should_strip_overage_headers(&config), config["proxy"].clone())
        };
        return relay_http_forward(req, res, strip_overage, &proxy).await;
    }

    // Admitted only for being local: the caller may still be a web page in the operator's browser.
    if !auth.ok {
        if cross_origin {
            let message = "cross-origin request refused: a web page cannot use the proxy without a key";
            return refuse(&res, 403, "permission_error", message);
        }
        // A page whose name was rebound to 127.0.0.1 is same-origin to its browser. The Host header still names it.
        if !is_local_host_header(request_authority(&req), bound.as_deref()) {
            let message = "request refused: the Host header does not name this proxy";
            return refuse(&res, 403, "permission_error", message);
        }
    }

    if handle_usage_route(&req, &res, Some(&ctx.usage_store)) {
        return;
    }
    if is_quota_read(&req) {
        return send_quota(&ctx, &res, &auth);
    }

    let control = Control { ctx, res, bound };
    match (req.method.as_str(), req.url.as_str()) {
        ("GET", "/teamclaude/status") => return control.status(&auth),
        ("GET", url) if classification_path(url) == "/api/oauth/usage" => {
            return send_oauth_usage(&control.ctx.manager, &control.res);
        }
        ("GET", url) if url == "/teamclaude/session-advice" || url.starts_with("/teamclaude/session-advice?") => {
            return control.session_advice(&req);
        }
        ("GET", "/teamclaude/resets") => return control.resets(req).await,
        ("POST", "/teamclaude/session-advice/decline") => return control.decline_advice(req).await,
        ("POST", "/teamclaude/reload") => return control.reload().await,
        ("POST", "/teamclaude/drain") => return control.drain(true),
        ("POST", "/teamclaude/undrain") => return control.drain(false),
        ("POST", "/teamclaude/priority") => return control.edit_account(req, Edit::Priority).await,
        ("POST", "/teamclaude/disable") => return control.edit_account(req, Edit::Disable).await,
        ("POST", "/teamclaude/account-cordon") => return control.edit_account(req, Edit::Cordon).await,
        ("POST", "/teamclaude/account-remove") => return control.remove_account(req).await,
        ("POST", "/teamclaude/probe") => return control.probe().await,
        ("POST", "/teamclaude/resets/read" | "/teamclaude/resets/redeem") => return control.resets(req).await,
        ("POST", "/teamclaude/switch") => return control.switch(req).await,
        ("POST", "/teamclaude/account-release") => return control.release(req).await,
        ("POST", "/teamclaude/session-pin") => return control.pin_session(req).await,
        ("POST", "/teamclaude/threshold") => return control.threshold(req).await,
        (_, url) if is_mcp_url(url) => return control.mcp(req).await,
        _ => {}
    }
    let Control { ctx, res, bound } = control;

    // Every path of this API is answered here, on or off, so that none reaches the forwarder.
    if cliproxy {
        let keyless = {
            let config = ctx.config.borrow();
            keyless_mcp_refusal(&req, &config["proxy"], bound.as_deref(), "the CLIProxyAPI-compatible usage API")
        };
        return match keyless {
            Some(error) => res.send_json(403, &json!({"error": error})),
            None => serve_cliproxy_api(req, res, &ctx.manager, &ctx.config, read_control_body).await,
        };
    }

    // Whatever no route claimed, a typo or the wrong verb, must not go upstream under a fleet credential.
    let path = classification_path(&req.url);
    if is_control_path(&path) {
        let error = "unknown teamclaude control route (check the path and the method)";
        return res.send_json(404, &json!({"error": error}));
    }
    // The same for local AI, on or off.
    if is_local_ai_path(&path) {
        let local_ai = ctx.hooks.local_ai.borrow().clone();
        return serve_local_ai_passthrough(req, res, local_ai).await;
    }
    if !is_origin_form(&req.url) {
        return refuse(&res, 400, "invalid_request_error", BAD_TARGET);
    }
    listener::handle(ctx, req, res, None, None).await;
}

/// What a request target that is no path is answered.
pub(super) const BAD_TARGET: &str = "Request target must be a path";

/// Whether a target is a path. The upstream URL is its origin with the target put after it, so `evil.example/x`,
/// which HTTP parsers let through as an authority, would name another host and take the pooled token there.
pub(super) fn is_origin_form(url: &str) -> bool {
    url.starts_with('/')
}

/// `^https?://`, in any case.
fn is_absolute_http(url: &str) -> bool {
    let has = |scheme: &str| url.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme));
    has("http://") || has("https://")
}

/// The MCP endpoint, a trailing slash and a query included: the URL is typed into clients by hand.
fn is_mcp_url(url: &str) -> bool {
    url.strip_prefix("/teamclaude/mcp")
        .map(|rest| rest.strip_prefix('/').unwrap_or(rest))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('?'))
}

/// `{ ...front, ...own }`.
fn merged(front: Option<Value>, own: Value) -> Map<String, Value> {
    let mut out = match front {
        Some(Value::Object(front)) => front,
        _ => Map::new(),
    };
    if let Value::Object(own) = own {
        out.extend(own);
    }
    out
}

impl PoolStatus {
    /// Counters only, never which origins.
    pub fn to_json(&self) -> Value {
        json!({
            "active": self.active,
            "queued": self.queued,
            "origins": self.origins,
            "perOriginLimit": self.per_origin_limit,
            "maxQueue": self.max_queue,
            "queueTimeoutMs": js::value::number(self.queue_timeout_ms),
        })
    }
}

/// The fleet's quota. A key of scope `inference` gets the aggregate alone: no names, tiers or extras. Two bodies for
/// one URL, so neither may be cached.
fn send_quota(ctx: &ProxyContext, res: &Response, auth: &ClientAuth) {
    let summary = ctx.manager.get_quota_summary();
    let body = if auth.inference_only {
        let mut body = Map::new();
        if let Some(aggregate) = summary.get("aggregate") {
            body.insert("aggregate".into(), aggregate.clone());
        }
        body
    } else {
        merged(Some(summary), ctx.hooks.get_quota_extra.get().map_or(Value::Null, |extra| extra()))
    };
    res.write_head(200, [("content-type", "application/json"), ("cache-control", "no-store")]);
    res.end_with(js::stringify_indent(&Value::Object(body), 2));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    Priority,
    Disable,
    Cordon,
}

/// The routes, over what each of them needs.
struct Control {
    ctx: Rc<ProxyContext>,
    res: Response,
    bound: Option<String>,
}

impl Control {
    /// 200 with an indented body.
    fn send_pretty(&self, body: &Value) {
        self.res.write_head(200, [("content-type", "application/json")]);
        self.res.end_with(js::stringify_indent(body, 2));
    }

    fn names(&self) -> Value {
        self.ctx.manager.list().iter().map(AccountRef::name).collect()
    }

    /// `deny` for a route that also says which accounts there are.
    fn deny_naming(&self, status: u16, error: &str) {
        self.res.send_json(status, &json!({"ok": false, "error": error, "accounts": self.names()}));
    }

    fn keyless(&self, req: &Request, endpoint: &str) -> Option<String> {
        keyless_mcp_refusal(req, &self.ctx.config.borrow()["proxy"], self.bound.as_deref(), endpoint)
    }

    fn status(&self, auth: &ClientAuth) {
        let ctx = &self.ctx;
        let detail = ctx.config.borrow()["proxy"]["sessionDetail"] == true;
        let mut status = ctx.manager.get_status(detail);
        if let Some(describe) = ctx.hooks.describe_auto_redeem.get() {
            // The rows are in the order of the list.
            let accounts = ctx.manager.list();
            for (row, account) in status["accounts"].as_array_mut().into_iter().flatten().zip(&accounts) {
                row["autoRedeem"] = describe(account);
            }
        }
        let mut body = merged(ctx.hooks.get_status_extra.get().map(|extra| extra()), status);
        let limits = client_limit_status(&ctx.limiter.borrow(), &ctx.config.borrow()["proxy"], now_ms());
        body.insert("caller".into(), caller_view(auth));
        body.insert("clientLimits".into(), limits.into());
        body.insert("upstreamPool".into(), upstream_pool_status().to_json());
        body.insert("drain".into(), ctx.drain.status().to_json());
        self.send_pretty(&Value::Object(body));
    }

    /// One session's account, what a move would re-read, and whether to move. It names an account and a context size,
    /// which a client key may not see.
    fn session_advice(&self, req: &Request) {
        if req.tc_client.is_some() {
            return deny(&self.res, 403, "a client key cannot read session advice");
        }
        let url = parse_url("http://localhost").ok().and_then(|base| base.join(&req.url).ok());
        let asked = url.and_then(|url| url.query_pairs().find(|(k, _)| k == "session").map(|(_, v)| v.into_owned()));
        let Some(session) = asked.filter(|s| is_session_id(s)) else {
            return deny(&self.res, 400, "missing or malformed \"session\"");
        };
        let advice: SessionAdvice = self.ctx.manager.session_advice(Some(&session), now_ms());
        self.send_pretty(&Value::Object(merged(Some(json!({"session": session})), advice.to_json())));
    }

    /// Hold a session's advice for `cooldownMinutes`, as a move does.
    async fn decline_advice(&self, mut req: Request) {
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let Some(session) = body["sessionId"].as_str().filter(|s| is_session_id(s)) else {
            return deny(&self.res, 400, "missing or malformed \"sessionId\"");
        };
        let recorded = self.ctx.manager.note_advice_cooldown(session, now_ms());
        self.res.send_json(200, &json!({"ok": true, "recorded": recorded}));
    }

    /// Bring the running server level with the config file. The reason of a failure names paths and accounts, so it
    /// goes to the log.
    async fn reload(&self) {
        let Some(reload) = self.ctx.hooks.reload.get() else { return deny(&self.res, 501, "reload not supported") };
        match reload().await {
            Ok(Reloaded { added, removed }) => {
                self.res.send_json(200, &json!({"ok": true, "added": added, "removed": removed}));
            }
            Err(err) => {
                console_error!("[TeamClaude] Reload failed: {}", err.message);
                deny(&self.res, 500, "reload failed; see the proxy log");
            }
        }
    }

    /// Drain for maintenance, or lift it. The control plane stays open; the config is not written.
    fn drain(&self, wanted: bool) {
        let drain = &self.ctx.drain;
        let was = drain.is_draining();
        if wanted {
            drain.start();
        } else {
            drain.stop();
        }
        if wanted && !was {
            console_log!(
                "[TeamClaude] Draining: new requests get 503 until /teamclaude/undrain ({} in flight)",
                drain.status().in_flight
            );
        } else if !wanted && was {
            console_log!("[TeamClaude] Drain lifted: accepting new requests");
        }
        self.res.send_json(200, &Value::Object(merged(Some(json!({"ok": true})), drain.status().to_json())));
    }

    /// The reload that makes a change to the file live. `false` when it failed, and then the answer says that the file
    /// did change.
    async fn applied(&self, what: &str) -> bool {
        let Some(reload) = self.ctx.hooks.reload.get() else { return true };
        let Err(err) = reload().await else { return true };
        console_error!("[TeamClaude] Reload after {what} failed: {}", err.message);
        deny(&self.res, 500, "saved to the config file, but the reload failed; see the proxy log");
        false
    }

    /// A refused or failed change. A refusal is about the caller's own input and may be repeated to it.
    fn failed_change(&self, err: &Error, what: &str) {
        if err.name == CONFIG_OP_ERROR {
            return deny(&self.res, 400, &*err.message);
        }
        console_error!("[TeamClaude] Account {what} failed: {}", err.message);
        let what = if what == "control" { "change" } else { what };
        deny(&self.res, 500, format!("account {what} failed; see the proxy log"));
    }

    /// Priority, enable/disable, cordon: written to the file, then reloaded. The answer is the account as it now
    /// stands, since `first` and `last` pick a number the caller did not send.
    async fn edit_account(&self, mut req: Request, edit: Edit) {
        let hooks = &self.ctx.hooks;
        let (hook, what, field) = match edit {
            Edit::Priority => (hooks.set_account_priority.get(), "priority", "priority"),
            Edit::Disable => (hooks.set_account_disabled.get(), "enable/disable", "disabled"),
            Edit::Cordon => (hooks.set_account_cordoned.get(), "cordon", "cordoned"),
        };
        let Some(hook) = hook else { return deny(&self.res, 501, format!("{what} not supported")) };
        // Asked before the write: a change on disk that never takes effect is the worst of both.
        if !hooks.reload.is_set() {
            return deny(&self.res, 501, "reload not supported");
        }
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let Some(account) = named(&body, "account") else { return deny(&self.res, 400, "missing \"account\"") };
        let edited = hook(js::trim(account).to_string(), body[field].clone(), body.clone()).await;
        let result = match edited {
            Ok(result) => result,
            Err(err) => return self.failed_change(&err, "control"),
        };
        if !self.applied("an account change").await {
            return;
        }
        // On a headless server this route may be the only place where the change shows.
        let name = js::string_of(&result["name"]);
        let done = match edit {
            Edit::Priority => format!("Set priority of \"{name}\" to {}", js::string_of(&result["priority"])),
            Edit::Disable if js::truthy(&result["disabled"]) => format!("Disabled account \"{name}\""),
            Edit::Disable => format!("Enabled account \"{name}\""),
            Edit::Cordon if js::truthy(&result["cordoned"]) => format!("Cordoned account \"{name}\""),
            Edit::Cordon => format!("Uncordoned account \"{name}\""),
        };
        console_log!("[TeamClaude] {done} (control endpoint)");
        let mut answer = merged(Some(json!({"ok": true})), result.clone());
        if edit == Edit::Cordon {
            answer.extend(self.cordon_answer(&result, &body["org"]));
        }
        self.res.send_json(200, &Value::Object(answer));
    }

    /// What a cordon leaves behind: the conversations still on the account and how many other accounts take new ones.
    /// Nothing when the name fits several accounts, one email in several organizations.
    fn cordon_answer(&self, result: &Value, org: &Value) -> Map<String, Value> {
        let accounts = self.ctx.manager.list();
        let mut out = Map::new();
        let matches = matching(&accounts, result["name"].as_str().unwrap_or(""), org.as_str());
        let [live] = matches.as_slice() else { return out };
        let provider = live.with(provider_of);
        let takes_new =
            |a: &&AccountRef| *a != live && a.with(|a| can_serve_provider(a, provider) && !a.disabled && !a.cordoned);
        let in_service = accounts.iter().filter(takes_new).count();
        if js::truthy(&result["cordoned"]) {
            out.insert("remaining".into(), self.ctx.manager.cordon_remaining(live.index(), None).into());
        }
        out.insert("inService".into(), in_service.into());
        out
    }

    /// Remove an account from the file and the running fleet. There is no undo.
    async fn remove_account(&self, mut req: Request) {
        let hooks = &self.ctx.hooks;
        let Some(remove) = hooks.remove_account.get() else {
            return deny(&self.res, 501, "account removal not supported");
        };
        if !hooks.reload.is_set() {
            return deny(&self.res, 501, "reload not supported");
        }
        if req.tc_client.is_some() {
            return deny(&self.res, 403, "a client key cannot remove accounts");
        }
        if let Some(keyless) = self.keyless(&req, "the account removal route") {
            return deny(&self.res, 403, keyless);
        }
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let Some(account) = named(&body, "account") else { return deny(&self.res, 400, "missing \"account\"") };
        let result = match remove(js::trim(account).to_string(), Value::Null, body.clone()).await {
            Ok(result) => result,
            Err(err) => return self.failed_change(&err, "removal"),
        };
        if !self.applied("account removal").await {
            return;
        }
        let name = js::string_of(&result["name"]);
        console_log!("[TeamClaude] Removed account \"{}\" (control endpoint)", safe_line(&name, 64));
        self.res.send_json(200, &json!({"ok": true, "name": name, "removed": true}));
    }

    /// One round of the quota probe, which spends nothing.
    async fn probe(&self) {
        let Some(probe) = self.ctx.hooks.probe_quota.get() else {
            return deny(&self.res, 501, "quota probe not supported");
        };
        match probe().await {
            Ok(()) => self.res.send_json(200, &json!({"ok": true})),
            Err(err) => {
                console_error!("[TeamClaude] Quota probe failed: {}", err.message);
                deny(&self.res, 500, "quota probe failed; see the proxy log");
            }
        }
    }

    /// Banked resets. GET lists what is in memory and sends nothing, so a page may poll it; `read` is one fresh read
    /// under the panel's floor; `redeem` spends the chosen grant. The grant ids are what spends one, so a client key
    /// sees none of this, and without any proxy key only this machine does.
    async fn resets(&self, mut req: Request) {
        let Some(actions) = self.ctx.hooks.reset_actions.borrow().clone() else {
            return deny(&self.res, 501, "resets not supported");
        };
        if req.tc_client.is_some() {
            return deny(&self.res, 403, "a client key cannot read resets");
        }
        if let Some(keyless) = self.keyless(&req, "the resets routes") {
            return deny(&self.res, 403, keyless);
        }
        if req.method == "GET" {
            let rows = self.ctx.manager.list().into_iter().filter(|a| a.with(oauth_account)).map(|a| {
                json!({
                    "account": a.name(),
                    "provider": if a.with(provider_of) == Provider::Codex { "codex" } else { "claude" },
                    "details": actions.cached(&a).map(|d| d.to_json()),
                    "readableAt": readable_at(&actions, &a),
                })
            });
            let rows: Vec<Value> = rows.collect();
            return self.res.send_json(200, &json!({"ok": true, "accounts": rows}));
        }
        let spend = req.url == "/teamclaude/resets/redeem";
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let Some(target) = named(&body, "account") else { return deny(&self.res, 400, "missing \"account\"") };
        let grant = body["grantId"].as_str().unwrap_or("");
        if spend && grant.is_empty() {
            return deny(&self.res, 400, "missing \"grantId\"");
        }
        let Some(account) = self.pinned(target).map(|(_, account)| account) else {
            return deny(&self.res, 404, format!("no such account \"{}\"", safe_line(target, 64)));
        };
        if !account.with(oauth_account) {
            return deny(&self.res, 400, "not an OAuth Claude or Codex account");
        }
        if !spend {
            let wait = readable_at(&actions, &account);
            let read = wait.is_null();
            let details = if read { Some(actions.read(&account).await) } else { actions.cached(&account) };
            return self.res.send_json(
                200,
                &json!({
                    "ok": true,
                    "account": account.name(),
                    "read": read,
                    "details": details.map(|d| d.to_json()),
                    "readableAt": if read { readable_at(&actions, &account) } else { wait },
                }),
            );
        }
        // Nobody reads a warning here, so the hold of a recent claim refuses unless `force` says otherwise: a POST
        // retried because its answer was lost would spend a second reset.
        let result = actions.redeem(&account, grant, body["force"] != true).await;
        console_log!("[TeamClaude] {}", result.message);
        if result.redeemed {
            let mut outcome = result.to_json();
            let message = outcome.as_object_mut().and_then(|o| o.shift_remove("message"));
            let mut answer = merged(Some(json!({"ok": true, "account": account.name()})), outcome);
            answer.insert("message".into(), json!(message));
            return self.res.send_json(200, &Value::Object(answer));
        }
        self.res.send_json(
            if result.uncertain { 502 } else { 409 },
            &json!({
                "ok": false,
                "account": account.name(),
                "redeemed": false,
                "uncertain": result.uncertain,
                "error": result.message,
            }),
        );
    }

    /// The account a pin names, with its place in the list.
    fn pinned(&self, target: &str) -> Option<(i64, AccountRef)> {
        let index = resolve_account_pin(&self.ctx.manager, target)?;
        Some((index, self.ctx.manager.account(index)?))
    }

    /// Prefer one account, as the TUI's `s` does. A weak preference, so the answer says whether traffic will follow it.
    async fn switch(&self, mut req: Request) {
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let Some(target) = named(&body, "account") else { return self.deny_naming(400, "missing \"account\"") };
        let Some((index, account)) = self.pinned(target) else {
            return self.deny_naming(404, &format!("no such account \"{target}\""));
        };
        self.ctx.manager.set_current_account(index);
        let name = account.name();
        let eligibility = self.ctx.manager.eligibility(index, true);
        let doubt = match &eligibility.reason {
            Some(reason) if !eligibility.eligible => format!(" — {reason}, so rotation will not use it"),
            _ => String::new(),
        };
        // Otherwise a manual switch would be the one change of account that nobody sees.
        console_log!("[TeamClaude] Switched to account \"{name}\" (manual){doubt}");
        let answer = merged(Some(json!({"ok": true, "account": name})), eligibility.to_json());
        self.res.send_json(200, &Value::Object(answer));
    }

    /// Release the conversations pinned to an account, which stays in service.
    async fn release(&self, mut req: Request) {
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let Some(target) = named(&body, "account") else { return self.deny_naming(400, "missing \"account\"") };
        let released = self.pinned(target).and_then(|(index, _)| self.ctx.manager.release_pins(index));
        let Some(released) = released else {
            return self.deny_naming(404, &format!("no such account \"{target}\""));
        };
        self.res.send_json(
            200,
            &json!({
                "ok": true,
                "account": released.name,
                "released": released.released,
                "stillCurrent": released.still_current,
            }),
        );
    }

    /// Hold one client session on an account; `null` clears it. In memory only. The answer says whether the proxy has
    /// seen the session, because a pin on an id that no request carries pins nothing.
    async fn pin_session(&self, mut req: Request) {
        let manager = &self.ctx.manager;
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let Some(session) = body["sessionId"].as_str().filter(|s| is_session_id(s)) else {
            return deny(&self.res, 400, "missing or malformed \"sessionId\"");
        };
        let clear = body.get("account").is_some_and(Value::is_null);
        let target = named(&body, "account");
        if !clear && target.is_none() {
            return self.deny_naming(400, "missing \"account\" (null clears the pin)");
        }
        let now = now_ms();
        let seen = manager.session_tracker.borrow().knows_session(session, now);
        let shown = &session[..session.len().min(8)];
        let Some(target) = target else {
            let cleared = manager.session_pins.borrow_mut().set(session, None, now);
            if cleared {
                console_log!("[TeamClaude] Session {shown} unpinned (manual)");
            }
            return self.res.send_json(
                200,
                &json!({"ok": true, "sessionId": session, "account": null, "cleared": cleared, "seen": seen}),
            );
        };
        let Some((index, account)) = self.pinned(target) else {
            return self.deny_naming(404, &format!("no such account \"{target}\""));
        };
        let name = account.name();
        // Pinning places new work, and a cordoned account takes none. Pins already there stay.
        if account.with(|a| a.cordoned) {
            return deny(
                &self.res,
                409,
                format!(
                    "account \"{name}\" is cordoned: it takes no new conversations (teamclaude uncordon puts it back)"
                ),
            );
        }
        manager.session_pins.borrow_mut().set(session, Some(&name), now);
        manager.note_advice_cooldown(session, now);
        let eligibility = manager.eligibility(index, false);
        let doubt = match &eligibility.reason {
            Some(reason) if !eligibility.eligible => {
                format!(" — {reason}, so its requests will fail until that changes")
            }
            _ => String::new(),
        };
        console_log!("[TeamClaude] Session {shown} pinned to account \"{name}\" (manual){doubt}");
        let answer = json!({"ok": true, "sessionId": session, "account": name, "seen": seen});
        self.res.send_json(200, &Value::Object(merged(Some(answer), eligibility.to_json())));
    }

    /// The utilization at which rotation leaves an account. A setting: it goes through the file under its lock, and a
    /// reload applies it.
    async fn threshold(&self, mut req: Request) {
        let Some(body) = json_body(&mut req, &self.res).await else { return };
        let percent = body["percent"].clone();
        // Before the write, so that a bad number never takes the lock.
        if threshold_ratio(&percent).is_none() {
            return deny(&self.res, 400, "percent must be a number from 1 to 100");
        }
        if !self.ctx.hooks.reload.is_set() {
            return deny(&self.res, 501, "threshold change not supported");
        }
        let mut dropped = Vec::new();
        let updated = atomic_config_update(|config, _| {
            dropped = set_threshold(config, &percent)?;
            Ok(())
        });
        let saved = match updated.await {
            Ok(config) => config["switchThreshold"].clone(),
            Err(err) => {
                console_error!("[TeamClaude] Threshold change failed: {}", err.message);
                return if err.name == CONFIG_OP_ERROR {
                    deny(&self.res, 400, &*err.message)
                } else {
                    deny(&self.res, 500, "threshold change failed; see the proxy log")
                };
            }
        };
        if !self.applied("a threshold change").await {
            return;
        }
        let gone = if dropped.is_empty() {
            String::new()
        } else {
            format!(" — dropped the per-bucket thresholds ({})", dropped.join(", "))
        };
        let shown = js::round(js::number_of(&saved) * 1000.0) / 10.0;
        console_log!("[TeamClaude] Switch threshold set to {}% (dashboard){gone}", js::to_string(shown));
        self.res.send_json(200, &json!({"ok": true, "switchThreshold": saved, "dropped": dropped}));
    }

    /// The management tools. Without any key configured the gates admit everybody, which will not do for tools that
    /// remove accounts.
    async fn mcp(self, req: Request) {
        if let Some(refusal) = self.keyless(&req, "the MCP endpoint") {
            return deny(&self.res, 403, refusal);
        }
        let tools = ToolContext {
            manager: self.ctx.manager.clone(),
            config: self.ctx.config.clone(),
            hooks: self.ctx.hooks.clone(),
            client: req.tc_client.clone(),
        };
        serve_management_mcp(req, self.res, tools, read_control_body).await;
    }
}

/// When the account may be read again, `null` when it may be now.
fn readable_at(actions: &Rc<ResetActions>, account: &AccountRef) -> Value {
    let until = actions.read_window(account).until;
    if until.is_finite() && until > now_ms() { js::value::number(until) } else { Value::Null }
}

/// `matchAccounts` over the running accounts: an exact name wins, else the email; `org` narrows by the organization's
/// name or the start of its UUID.
pub(crate) fn matching(accounts: &[AccountRef], query: &str, org: Option<&str>) -> Vec<AccountRef> {
    let all = |hit: &dyn Fn(&crate::account_manager::Account) -> bool| -> Vec<AccountRef> {
        accounts.iter().filter(|a| a.with(|a| hit(a))).cloned().collect()
    };
    let mut found = all(&|a| a.name == query);
    if found.is_empty() {
        found = all(&|a| email_of(a) == query);
    }
    if let Some(org) = org.filter(|o| !o.is_empty()) {
        found.retain(|a| {
            a.with(|a| AccountRecord::org_name(a) == Some(org) || a.org_uuid().is_some_and(|id| id.starts_with(org)))
        });
    }
    found
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "resets_tests.rs"]
mod resets_tests;
