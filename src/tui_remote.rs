//! `teamrouter attach`: the TUI over a running server (`src/tui-remote.js`).
//!
//! The renderer is the one the in-process TUI uses; only its data comes from a status snapshot polled over the control
//! plane instead of a live `AccountManager`. What needs the TUI itself sits behind `AttachView`; building the TUI
//! (its session titles, `syncAccounts` = `sync_accounts`, `applySwitch` = `RemoteControl::switch_account`) is the
//! caller's.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::{Map, Value, json};

use crate::api_credit::sanitize_credit_view;
use crate::clock::{self, Timer};
use crate::control_client::control_fetch;
use crate::error::{Error, Result};
use crate::js::{self, truthy};
use crate::model::{model_glob_matches, resolve_fleet_threshold, resolve_switch_threshold};
use crate::provider::{Provider, provider_of};
use crate::safe_text::safe_line;
use crate::transport::fetch::{FetchOptions, FetchResponse};

const DEFAULT_POLL_MS: f64 = 1000.0;
const DEFAULT_TIMEOUT_MS: f64 = 5000.0;

/// Ceiling on a control-plane reply: a status is a few KiB, and the poll reads it every second from whatever
/// answers on the port.
const MAX_REPLY_BYTES: usize = 1024 * 1024;

const NAME_MAX: usize = 64;
const LABEL_MAX: usize = 32;

/// Addresses that reach this machine. A server there exempts loopback clients from the key, which changes what a
/// 401 can mean.
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

/// A string off the wire, fit to be drawn: coerced, stripped of controls and capped; `fallback` when nothing is left.
fn text(value: &Value, max: usize, fallback: &str) -> String {
    if matches!(value, Value::Null | Value::Object(_) | Value::Array(_)) {
        return fallback.into();
    }
    Some(safe_line(&js::string_of(value), max)).filter(|s| !s.is_empty()).unwrap_or_else(|| fallback.into())
}

/// Client for the server's control endpoints.
#[derive(Debug)]
pub struct RemoteControl {
    pub port: u16,
    pub api_key: Option<String>,
    pub host: String,
    /// Unset until a caller who knows its own cadence derives one.
    pub timeout_ms: Cell<Option<f64>>,
}

impl RemoteControl {
    pub fn new(port: u16, api_key: Option<String>) -> Self {
        Self { port, api_key, host: "127.0.0.1".into(), timeout_ms: Cell::new(None) }
    }

    /// The status payload, the one `teamrouter status` renders.
    pub async fn status(&self) -> Result<Value> {
        let payload = self.call("GET", "/status", None).await?;
        // A status reply always carries an accounts array. Anything else is not this control plane, and "connected
        // with no accounts" would diagnose the wrong problem.
        if !payload["accounts"].is_array() {
            return Err(Error::new("unexpected reply — this is not a teamrouter status endpoint"));
        }
        Ok(payload)
    }

    /// Re-read the config and refresh credentials on the running server.
    pub async fn reload(&self) -> Result<Value> {
        self.action("POST", "/reload", None).await
    }

    /// Make the running server prefer `name`. An account it cannot resolve and a server without the endpoint both
    /// answer 404; the control plane's own `ok: false` with a reason tells them apart.
    pub async fn switch_account(&self, name: &str) -> Result<Value> {
        let body = json!({"account": name});
        match self.action("POST", "/switch", Some(&body)).await {
            Err(err) if !err.answered && matches!(err.status, Some(404 | 501)) => {
                Err(Error::new("this server does not support switching accounts"))
            }
            other => other,
        }
    }

    /// A call that changes something. Only `ok: true` confirms it: another service on the port may well 200 an
    /// unknown POST.
    async fn action(&self, method: &str, route: &str, body: Option<&Value>) -> Result<Value> {
        let payload = self.call(method, route, body).await?;
        if payload["ok"] != true {
            return Err(Error::new("unexpected reply — this is not a teamrouter control endpoint"));
        }
        Ok(payload)
    }

    async fn call(&self, method: &str, route: &str, body: Option<&Value>) -> Result<Value> {
        let deadline = self.timeout_ms.get().unwrap_or(DEFAULT_TIMEOUT_MS);
        let mut options = FetchOptions { method: method.into(), ..FetchOptions::default() };
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            options.headers.set("x-api-key", key);
        }
        if let Some(body) = body {
            options.headers.set("content-type", "application/json");
            options.body = Some(js::stringify(body).into());
        }
        // A socket that is open but silent would otherwise hold the call for minutes under a live marker.
        let base = format!("http://{}:{}", self.host, self.port);
        let response = match control_fetch(&base, route, options.with_timeout(deadline)).await {
            Ok(response) => response,
            Err(err) if err.name == "TimeoutError" || err.name == "AbortError" => {
                return Err(Error::new(format!("no reply within {}ms", js::to_string(deadline))));
            }
            Err(err) => return Err(err),
        };
        let status = response.status;
        let ok = response.ok();
        let raw = read_reply(response).await?;
        // Not JSON: the status carries the meaning.
        let payload = js::parse(&raw).unwrap_or(Value::Null);

        if !ok {
            // `ok: false` with a reason is this control plane's own error; anything else reached a handler that is
            // not ours.
            let answered = payload["ok"] == false && payload["error"].is_string();
            // A server exempts loopback clients from the key, so a 401 from there cannot be about the key.
            let auth = !answered && (status == 401 || status == 403);
            let message = if auth && LOOPBACK_HOSTS.contains(&self.host.as_str()) {
                format!("something other than teamrouter is answering on port {} (HTTP {status})", self.port)
            } else if auth {
                format!("the server rejected the proxy API key (HTTP {status})")
            } else if answered {
                text(&payload["error"], 200, &format!("HTTP {status}"))
            } else {
                format!("HTTP {status}")
            };
            let mut err = Error::new(message).with_status(status);
            err.answered = answered;
            return Err(err);
        }
        // A 200 body can still report failure (the reload endpoint does).
        if payload["ok"] == false {
            return Err(Error::new(text(&payload["error"], 200, "request rejected")));
        }
        Ok(payload)
    }
}

/// The reply body, refused past `MAX_REPLY_BYTES`: a declared length before a byte is read, a chunked body as soon
/// as it passes the cap.
async fn read_reply(mut response: FetchResponse) -> Result<String> {
    let declared = response.header("content-length").map_or(0.0, js::parse_number);
    if declared.is_finite() && declared > MAX_REPLY_BYTES as f64 {
        return Err(Error::new(format!("reply too large ({} bytes)", js::to_string(declared))));
    }
    let mut raw = Vec::new();
    while let Some(chunk) = response.body.next().await {
        let chunk = chunk?;
        if raw.len() + chunk.len() > MAX_REPLY_BYTES {
            return Err(Error::new(format!("reply too large (over {MAX_REPLY_BYTES} bytes)")));
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// The read surface the TUI draws from, filled from a status payload. It is no `AccountManager`: attach mode has no
/// rotation state, and what the payload does not carry stays absent.
#[derive(Debug)]
pub struct RemoteAccountManager {
    /// The rows of the payload, cleaned, each with its `index`.
    pub accounts: Vec<Value>,
    /// -1 when the payload names no listed account.
    pub current_index: i64,
    /// Provider to current account, from a server that reports one per pool.
    pub current_accounts: Option<Map<String, Value>>,
    pub current_indexes: Option<Map<String, Value>>,
    pub switch_threshold: Value,
    /// The per-bucket table when the server sent one, else `Null`.
    pub switch_thresholds: Value,
    pub distribute_sessions: bool,
    /// `off`, `even`, `load`, `adaptive`: what the server sent, so compare it with a string.
    pub distribution_mode: Value,
    pub routes: Vec<Value>,
    /// `{active, known, perAccount, mode?}`.
    pub sessions: Value,
    /// False: the view is a stale snapshot.
    pub connected: bool,
    pub last_error: Option<String>,
    /// The payload as it came; `Null` before the first.
    pub status: Value,
    /// Empty until the first poll: this process's own version would name the wrong machine.
    pub version_label: String,
    pub update_available: bool,
}

impl Default for RemoteAccountManager {
    fn default() -> Self {
        Self {
            accounts: Vec::new(),
            current_index: -1,
            current_accounts: None,
            current_indexes: None,
            switch_threshold: js::value::number(0.98),
            switch_thresholds: Value::Null,
            distribute_sessions: false,
            distribution_mode: "off".into(),
            routes: Vec::new(),
            sessions: json!({"active": 0, "known": 0, "perAccount": {}}),
            connected: false,
            last_error: None,
            status: Value::Null,
            version_label: String::new(),
            update_available: false,
        }
    }
}

/// `{ ...value }`: the keys of an object, the positions of an array or a string.
fn object(value: &Value) -> Map<String, Value> {
    let positions = |values: Vec<Value>| values.into_iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect();
    match value {
        Value::Object(map) => map.clone(),
        Value::Array(items) => positions(items.clone()),
        Value::String(s) => positions(s.chars().map(|c| Value::String(c.to_string())).collect()),
        _ => Map::new(),
    }
}

/// Replace a field that is present and not null by its cleaned form.
fn clean(row: &mut Map<String, Value>, key: &str, max: usize) {
    if let Some(value) = row.get_mut(key)
        && !value.is_null()
    {
        *value = Value::String(text(value, max, ""));
    }
}

/// An account of the payload, safe to draw: the renderer calls string methods on its fields, and whatever answered on
/// the port must not get an escape sequence into the frame.
fn account_row(a: &Value, index: usize) -> Value {
    let mut row = object(a);
    row.insert("index".into(), index.into());
    row.insert("name".into(), text(&a["name"], NAME_MAX, "(unnamed)").into());
    row.insert("type".into(), text(&a["type"], 16, "?").into());
    let status = if a["status"].is_null() { String::new() } else { text(&a["status"], 16, "?") };
    row.insert("status".into(), status.into());
    clean(&mut row, "orgName", NAME_MAX);
    clean(&mut row, "unavailable", 64);
    let reason = &a["errorReason"];
    // Its detail can carry a whole appeal link (up to 2048 characters), so it is not cut short.
    let reason = if matches!(reason, Value::Object(_) | Value::Array(_)) {
        let link = if reason["link"].is_null() { Value::Null } else { text(&reason["link"], 2048, "").into() };
        json!({
            "code": text(&reason["code"], 64, ""),
            "detail": text(&reason["detail"], 2200, ""),
            "remedy": text(&reason["remedy"], 64, ""),
            "link": link,
        })
    } else {
        Value::Null
    };
    row.insert("errorReason".into(), reason);
    // These decide a red billing tag: anything but a literal true reads as off.
    row.insert("allowExtraUsage".into(), (a["allowExtraUsage"] == true).into());
    row.insert("onExtraUsage".into(), (a["onExtraUsage"] == true).into());
    // Password-masked by the server, and still a payload string drawn into the frame.
    clean(&mut row, "routing", 128);
    row.insert("quota".into(), Value::Object(object(&a["quota"])));
    // Currency, source and error text are drawn, so the view is rebuilt from known fields.
    row.insert("credit".into(), sanitize_credit_view(&a["credit"]));
    Value::Object(row)
}

/// A route, filled out: the renderer walks `match` and `accounts`.
fn route_row(r: &Value) -> Value {
    let mut row = object(r);
    row.insert("name".into(), text(&r["name"], NAME_MAX, "(unnamed)").into());
    clean(&mut row, "color", 16);
    clean(&mut row, "bucket", 32);
    clean(&mut row, "pinned", NAME_MAX);
    clean(&mut row, "target", NAME_MAX);
    let globs: Vec<Value> = r["match"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| text(g, 64, ""))
        .filter(|g| !g.is_empty())
        .map(Value::String)
        .collect();
    row.insert("match".into(), globs.into());
    let accounts: Vec<Value> = r["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            let mut member = object(a);
            member.insert("name".into(), text(&a["name"], NAME_MAX, "?").into());
            member.insert("eligible".into(), truthy(&a["eligible"]).into());
            Value::Object(member)
        })
        .collect();
    row.insert("accounts".into(), accounts.into());
    Value::Object(row)
}

impl RemoteAccountManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the account serves on extra usage, by the payload's flag.
    pub fn on_extra_usage(&self, index: usize) -> bool {
        self.accounts.get(index).is_some_and(|a| a["onExtraUsage"] == true)
    }

    /// The switch threshold of a bucket, resolved as the live server does, so that a bar reddens where it gates.
    pub fn threshold_for(&self, bucket: &str, account: Option<&Value>) -> f64 {
        let own = account.map_or(&Value::Null, |a| &a["switchThreshold"]);
        resolve_switch_threshold(own, bucket, self.fleet_threshold_for(bucket))
    }

    pub fn fleet_threshold_for(&self, bucket: &str) -> f64 {
        resolve_fleet_threshold(&self.switch_threshold, &self.switch_thresholds, bucket)
    }

    pub fn effective_threshold(&self) -> f64 {
        self.threshold_for("default", None)
    }

    pub fn apply_status(&mut self, status: &Value) {
        let rows = status["accounts"].as_array().map_or(&[][..], Vec::as_slice);
        self.accounts = rows.iter().enumerate().map(|(i, a)| account_row(a, i)).collect();
        // -1 when the payload names an account no longer listed: nothing is marked, which is the truth.
        let current = text(&status["currentAccount"], NAME_MAX, "");
        self.current_index = self
            .accounts
            .iter()
            .position(|a| a["name"] == current.as_str())
            .and_then(|i| i64::try_from(i).ok())
            .unwrap_or(-1);
        self.current_accounts = status["currentAccounts"].as_object().map(|map| {
            map.iter()
                .map(|(p, name)| {
                    let name = if name.is_null() { Value::Null } else { text(name, NAME_MAX, "").into() };
                    (p.clone(), name)
                })
                .collect()
        });
        let count = self.accounts.len() as f64;
        self.current_indexes = status["currentIndexes"].as_object().map(|map| {
            map.iter()
                .map(|(p, i)| {
                    let valid = i.as_f64().is_some_and(|i| js::is_integer(i) && i >= 0.0 && i < count);
                    (p.clone(), if valid { i.clone() } else { Value::Null })
                })
                .collect()
        });
        if !status["switchThreshold"].is_null() {
            self.switch_threshold = status["switchThreshold"].clone();
        }
        let table = &status["switchThresholds"];
        self.switch_thresholds = if truthy(table) { table.clone() } else { Value::Null };

        let sessions = &status["sessions"];
        let or = |key: &str, fallback: Value| {
            if truthy(&sessions[key]) { sessions[key].clone() } else { fallback }
        };
        let mut view = Map::new();
        view.insert("active".into(), or("active", 0.into()));
        view.insert("known".into(), or("known", 0.into()));
        view.insert("perAccount".into(), or("perAccount", json!({})));
        // An older server sends no `mode`; an explicit undefined would change the shape of the snapshot.
        if truthy(&sessions["mode"]) {
            view.insert("mode".into(), sessions["mode"].clone());
        }
        self.sessions = Value::Object(view);
        self.distribute_sessions = truthy(&sessions["distribute"]);
        // A server too old to send `mode` still reports `distribute`.
        self.distribution_mode = if truthy(&sessions["mode"]) {
            sessions["mode"].clone()
        } else if self.distribute_sessions {
            "even".into()
        } else {
            "off".into()
        };
        self.routes = status["routes"].as_array().into_iter().flatten().map(route_row).collect();
        let server = &status["server"];
        let version = if server["versionLabel"].is_null() { &server["version"] } else { &server["versionLabel"] };
        self.version_label = text(version, LABEL_MAX, "");
        self.update_available = truthy(&server["updateAvailable"]);
        self.status = status.clone();
        self.connected = true;
        self.last_error = None;
    }

    pub fn mark_disconnected(&mut self, err: &Error) {
        self.connected = false;
        let message = if err.message.is_empty() { err.name.to_string() } else { err.message.clone() };
        self.last_error = Some(message);
    }

    pub fn session_stats(&self) -> Value {
        self.sessions.clone()
    }

    pub fn get_routes(&self) -> &[Value] {
        &self.routes
    }

    /// The current account of a provider's pool: by `currentIndexes`, else by name, else the one cursor an older
    /// server sends.
    pub fn current_index_for(&self, provider: Provider) -> Option<usize> {
        if let Some(index) = self.current_indexes.as_ref().and_then(|m| m.get(provider.as_str())) {
            return index.as_f64().map(|i| i as usize);
        }
        let Some(current) = &self.current_accounts else {
            let index = usize::try_from(self.current_index).ok()?;
            return self.accounts.get(index).filter(|a| provider_of(*a) == provider).map(|_| index);
        };
        let name = current.get(provider.as_str()).filter(|n| !n.is_null())?;
        self.accounts.iter().position(|a| &a["name"] == name && provider_of(a) == provider)
    }

    /// The account a request for `model` would land on, by the route target the server published.
    pub fn preview_route_index(&self, model: &str) -> Option<usize> {
        let route = self.routes.iter().find(|r| {
            let globs = r["match"].as_array();
            globs.into_iter().flatten().filter_map(Value::as_str).any(|g| model_glob_matches(g, model))
        })?;
        let target = route["target"].as_str().filter(|t| !t.is_empty())?;
        self.accounts.iter().position(|a| a["name"] == target)
    }

    /// Quota windows expire on the server, which reports them again.
    pub fn refresh_expired_quotas(&self) {}
}

/// What an attach session needs of the TUI.
pub trait AttachView {
    fn add_log(&self, message: &str);
    fn render(&self);
}

/// Polling a remote server into a `RemoteAccountManager`, and the TUI's control actions.
pub struct AttachSession {
    pub control: Rc<RemoteControl>,
    pub am: Rc<RefCell<RemoteAccountManager>>,
    view: Rc<dyn AttachView>,
    poll_ms: f64,
    polling: Cell<bool>,
    timer: RefCell<Option<Timer>>,
}

impl AttachSession {
    /// `poll_ms` is `None` for the default.
    pub fn new(
        control: Rc<RemoteControl>,
        am: Rc<RefCell<RemoteAccountManager>>,
        view: Rc<dyn AttachView>,
        poll_ms: Option<f64>,
    ) -> Rc<Self> {
        let poll_ms = poll_ms.unwrap_or(DEFAULT_POLL_MS);
        // A poll still out after a few intervals will not come; holding it hides an outage behind the last frame.
        if control.timeout_ms.get().is_none() {
            control.timeout_ms.set(Some((poll_ms * 3.0).max(2000.0)));
        }
        Rc::new(Self { control, am, view, poll_ms, polling: Cell::new(false), timer: RefCell::new(None) })
    }

    pub async fn poll(&self) {
        // A server that accepts and never answers would collect one pending request per tick.
        if self.polling.replace(true) {
            return;
        }
        match self.control.status().await {
            Ok(status) => {
                let recovered = {
                    let mut am = self.am.borrow_mut();
                    let recovered = !am.connected && am.last_error.is_some();
                    am.apply_status(&status);
                    recovered
                };
                if recovered {
                    self.view.add_log("Reconnected to the server");
                }
            }
            Err(err) => {
                // One line per outage, not one per second.
                let first = {
                    let am = self.am.borrow();
                    am.connected || am.last_error.is_none()
                };
                if first {
                    self.view.add_log(&format!("Lost contact with the server: {}", err.message));
                }
                self.am.borrow_mut().mark_disconnected(&err);
            }
        }
        self.polling.set(false);
        self.view.render();
    }

    /// Reload the server and say how many accounts it added (`syncAccounts`).
    pub async fn sync_accounts(&self) -> Result<f64> {
        let added = self.control.reload().await?;
        Ok(if truthy(&added["added"]) { js::number_of(&added["added"]) } else { 0.0 })
    }

    /// Poll now and then every interval. The caller starts the TUI first.
    pub fn start(self: &Rc<Self>) {
        let first = self.clone();
        tokio::task::spawn_local(async move { first.poll().await });
        let session = Rc::downgrade(self);
        let timer = clock::set_interval(self.poll_ms, move || {
            if let Some(session) = session.upgrade() {
                tokio::task::spawn_local(async move { session.poll().await });
            }
        });
        if let Some(previous) = self.timer.replace(Some(timer)) {
            previous.clear();
        }
    }

    pub fn stop(&self) {
        if let Some(timer) = self.timer.take() {
            timer.clear();
        }
    }
}

#[cfg(test)]
mod tests;
