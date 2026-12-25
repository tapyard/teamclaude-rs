//! What the tests of the forwarding path share: accounts, a proxy in front of a fake provider, its activity.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

pub(crate) use crate::account_manager::tests::set_quota;
pub use crate::account_manager::{AccountManager, AccountRef, AccountStatus, ManagerOptions, RefreshFn};
pub use crate::clock::{self, now_ms};
pub use crate::console;
pub use crate::error::Error;
pub use crate::refresh_token_expiry::Tokens;
use crate::server::listener::handle;
pub use crate::server::{ActivityInfo, Hooks, ProxyContext, create_proxy_server};
pub use crate::support::{
    FakeUpstream, Gate, RawClient, RawResponse, Received, Reply, eventually, pass_time, send, within,
};
use crate::transport::Server;
use crate::upstream_proxy::{ResolvedProxy, set_upstream_proxy};

pub const HOUR: f64 = 3_600_000.0;

/// `{ ...base, ...extra }`.
pub fn merged(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().expect("an object") {
        base[key] = value.clone();
    }
    base
}

/// A Claude login that is not due for renewal: its token is `t-<name>`.
pub fn oauth(name: &str, extra: Value) -> Value {
    let base = json!({"name": name, "type": "oauth", "accessToken": format!("t-{name}"), "refreshToken": "r",
        "expiresAt": now_ms() + HOUR});
    merged(base, extra)
}

/// An API key `sk-<name>`.
pub fn api_key(name: &str, extra: Value) -> Value {
    merged(json!({"name": name, "type": "apikey", "apiKey": format!("sk-{name}")}), extra)
}

/// A refresh function from an ordinary one.
pub fn refreshing(refresh: impl Fn(&str) -> Result<Tokens, Error> + 'static) -> Option<RefreshFn> {
    Some(Rc::new(move |token, _| Box::pin(std::future::ready(refresh(&token)))))
}

pub fn tokens(access: &str, refresh: &str) -> Tokens {
    Tokens {
        access_token: Some(access.into()),
        refresh_token: Some(refresh.into()),
        expires_at: Some(now_ms() + HOUR),
        ..Tokens::default()
    }
}

/// A pool at the usual threshold in which no token may be renewed.
pub fn pool(accounts: Value) -> Rc<AccountManager> {
    pool_with(accounts, ManagerOptions::default())
}

pub fn pool_with(accounts: Value, mut options: ManagerOptions) -> Rc<AccountManager> {
    if options.refresh_fn.is_none() {
        options.refresh_fn = refreshing(|_| Err(Error::new("must not refresh")));
    }
    AccountManager::new(accounts.as_array().expect("a list of accounts"), json!(0.98), options)
}

pub fn account(pool: &AccountManager, index: i64) -> AccountRef {
    pool.account(index).expect("an account")
}

pub fn status_of(pool: &AccountManager, index: i64) -> AccountStatus {
    account(pool, index).borrow().status
}

/// The credential a request came with.
pub fn token(req: &Received) -> String {
    let bearer = req.header("authorization").map(|v| v.trim_start_matches("Bearer ").to_string());
    bearer.or_else(|| req.header("x-api-key").map(str::to_string)).unwrap_or_default()
}

/// The credentials the upstream saw, in order.
pub fn seen(upstream: &FakeUpstream) -> Vec<String> {
    upstream.requests().iter().map(token).collect()
}

pub fn error(kind: &str, message: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": message}})
}

/// A message without content.
pub fn message() -> Value {
    json!({"type": "message", "role": "assistant", "content": []})
}

pub fn ok() -> Reply {
    Reply::json(200, &json!({"ok": true}))
}

/// `body` as JSON with a 200, held back until the gate opens.
pub fn late(gate: &Gate, body: &Value) -> Reply {
    let body = crate::js::stringify(body);
    let length = body.len();
    Reply::raw("").wait(gate).then_raw(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n{body}"
    ))
}

/// A listening proxy.
pub struct Proxy {
    pub port: u16,
    pub hooks: Rc<Hooks>,
    pub config: crate::config::LiveConfig,
    pub server: Server,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.server.close();
        self.server.close_all_connections();
    }
}

impl Proxy {
    /// With the key `k`, `config` over the rest.
    pub async fn start(pool: &Rc<AccountManager>, upstream: &str, config: Value) -> Self {
        Self::with(pool, upstream, config, |_| {}).await
    }

    pub async fn with(
        pool: &Rc<AccountManager>,
        upstream: &str,
        config: Value,
        change: impl FnOnce(&mut ProxyContext),
    ) -> Self {
        // Not the proxy of the machine the tests run on.
        set_upstream_proxy(ResolvedProxy::default());
        let config = merged(json!({"proxy": {"apiKey": "k"}, "upstream": upstream}), config);
        let config = crate::config::live(config);
        let mut context = ProxyContext::new(pool.clone(), config.clone());
        change(&mut context);
        let hooks = context.hooks.clone();
        let server = create_proxy_server(context);
        let port = server.listen(0, "127.0.0.1").await.expect("listen").port();
        Self { port, hooks, config, server }
    }

    /// A listener that takes every request for one through a tunnel with this pin.
    pub async fn tunnel(pool: &Rc<AccountManager>, upstream: &str, config: Value, pin: &str) -> Self {
        set_upstream_proxy(ResolvedProxy::default());
        let config = crate::config::live(merged(json!({"upstream": upstream}), config));
        let context = Rc::new(ProxyContext::new(pool.clone(), config.clone()));
        let (hooks, pin) = (context.hooks.clone(), pin.to_string());
        let server = Server::from_fn(move |req, res| {
            let (context, pin) = (context.clone(), pin.clone());
            async move { handle(context, req, res, Some(&pin), None).await }
        });
        let port = server.listen(0, "127.0.0.1").await.expect("listen").port();
        Self { port, hooks, config, server }
    }

    pub async fn try_send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Option<RawResponse> {
        send(self.port, method, path, headers, body).await
    }

    pub async fn get(&self, path: &str, headers: &[(&str, &str)]) -> RawResponse {
        self.try_send("GET", path, headers, b"").await.expect("an answer")
    }

    pub async fn post(&self, path: &str, headers: &[(&str, &str)], body: &Value) -> RawResponse {
        crate::support::post(self.port, path, headers, body).await
    }

    /// A completion for `model`.
    pub async fn ask(&self, model: &str) -> RawResponse {
        self.post("/v1/messages", &[], &json!({"model": model, "messages": []})).await
    }

    /// The status of a completion for model `x`, waited for without a limit: for tests that let minutes go by.
    pub async fn ask_patiently(&self) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port)).await.expect("connect");
        let body = r#"{"model":"x","messages":[]}"#;
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.expect("read");
        String::from_utf8_lossy(&answer).split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0)
    }

    /// The same for model `x`; the answer's status and message.
    pub async fn outcome(&self) -> (u16, String) {
        let response = self.ask("x").await;
        let message = crate::js::parse_bytes(&response.body).ok();
        let message = message.and_then(|b| b["error"]["message"].as_str().map(str::to_string));
        (response.status, message.unwrap_or_default())
    }

    /// A turn of a session, as Claude Code sends it.
    pub async fn turn(&self, session: &str, body: &Value) -> RawResponse {
        self.post("/v1/messages", &[("x-api-key", "k"), ("x-claude-code-session-id", session)], body).await
    }

    /// Every report of the activity hooks from now on.
    pub fn activity(&self) -> Activity {
        let events: Activity = Rc::default();
        let into = |kind: &'static str| {
            let events = events.clone();
            Rc::new(move |id: u64, info: &ActivityInfo| events.borrow_mut().push((kind, id, info.clone())))
        };
        self.hooks.on_request_start.set(into("start"));
        self.hooks.on_request_model.set(into("model"));
        self.hooks.on_request_routed.set(into("routed"));
        self.hooks.on_request_end.set(into("end"));
        events
    }
}

/// Wait until `n` requests have ended, books and all: the client reads its answer a moment earlier.
pub async fn ended(activity: &Activity, n: usize) -> ActivityInfo {
    eventually("the end of the request", || told(activity, "end").len() >= n).await;
    told(activity, "end").pop().expect("an end")
}

/// `(hook, request id, what it was told)`.
pub type Activity = Rc<RefCell<Vec<(&'static str, u64, ActivityInfo)>>>;

/// The reports of one hook.
pub fn told(activity: &Activity, kind: &str) -> Vec<ActivityInfo> {
    activity.borrow().iter().filter(|(k, _, _)| *k == kind).map(|(_, _, info)| info.clone()).collect()
}

/// Calls `f` with every printed line until dropped.
pub fn on_line(f: impl Fn(&str) + 'static) -> OnLine {
    let previous = console::replace(console::Console::all(Rc::new(f)));
    OnLine(Some(previous))
}

pub struct OnLine(Option<console::Console>);

impl Drop for OnLine {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            console::replace(previous);
        }
    }
}

/// Remove the account of this name.
pub fn remove(pool: &AccountManager, name: &str) {
    pool.remove_account(pool.list().iter().position(|a| a.name() == name).expect("the account") as i64);
}

/// Let a session end one request with nothing: an answer clears the count, another failure adds to it, and a client
/// that leaves does neither.
pub fn starve(pool: &AccountManager, session: &str) {
    pool.begin_session(Some(session), None);
    pool.end_session(Some(session), Some(false));
}

/// Requests in a row that a session (or a conversation, by its pin key) got nothing for.
pub fn starved(pool: &AccountManager, session: &str) -> u64 {
    pool.session_tracker.borrow().sessions.get(session).expect("a known session").starved
}

/// The account the pool's cursor rests on.
pub fn resting(pool: &AccountManager) -> String {
    account(pool, pool.current_index.get()).name()
}

/// Run a request, letting each wait it announces go by at once.
pub async fn driven<T>(printed: &console::Capture, request: impl Future<Output = T>) -> T {
    let waits = |line: &str| -> Option<f64> {
        let rest = line.split_once("retry in ").or_else(|| line.split_once("— waiting "))?.1;
        rest.split_once('s')?.0.parse().ok()
    };
    tokio::pin!(request);
    let mut done = 0;
    loop {
        let announced: Vec<f64> = printed.lines().iter().filter_map(|l| waits(l)).collect();
        if let Some(seconds) = announced.get(done) {
            done += 1;
            pass_time(seconds * 1000.0).await;
        }
        tokio::select! {
            biased;
            answer = &mut request => return answer,
            () = tokio::time::sleep(std::time::Duration::from_millis(2)) => {}
        }
    }
}

/// A wall clock that goes with tokio's, for `skip`.
pub fn clock_of_timers() -> clock::ClockGuard {
    clock::follow_tokio(now_ms())
}

/// Wait until a line with `text` was printed, then let `ms` go by at once.
pub async fn skip_after(printed: &console::Capture, text: &str, ms: f64) {
    eventually(text, || printed.text().contains(text)).await;
    pass_time(ms).await;
}

impl super::super::ForwardContext {
    /// A request for `model` that arrived past the listener.
    pub fn for_model(model: &str) -> Self {
        Self::new(Default::default(), Some(model.into()), Default::default())
    }
}
