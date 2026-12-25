//! The terminal interface (`src/tui.js`): the `TUI` class with its start, stop, ticks and activity log in this
//! file, its screens in the others.
//!
//! The screen is drawn from a `pool::Pool`, the live `AccountManager` or the snapshot of an attached server.
//! Everything runs on the one thread of the program. A key handler does its synchronous part and returns; what
//! the sample awaits there runs as a task (`Tui::run`). `ui` is never borrowed across a call that may print, since
//! what is printed while the screen is up comes back here as an activity line.

pub mod actions;
pub mod attach;
pub mod columns;
pub mod input;
pub mod pool;
pub mod render;
pub mod resets;
pub mod routes;
pub mod rows;
pub mod settings;
pub mod terminal;
pub mod text;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Waker};

use futures_util::future::LocalBoxFuture;
use indexmap::IndexMap;
use serde_json::Value;

use crate::account_routing::{RoutingCheck, RoutingProxy, check_routing};
use crate::clock::{self, now_ms};
use crate::config::LiveConfig;
use crate::console::{self, Console};
use crate::error::Result;
use crate::safe_text::{safe_line, sanitize_text};
use crate::server::hooks::{ActivityInfo, Hooks};
use crate::session_titles::SessionTitles;
use crate::usage_label::{cache_usage_label, cache_usage_state};
use crate::{error_type, model, oauth};

pub use self::actions::{LoginAccount, LoginOutcome, LoginRequest, SxControl, SxResult};
pub use self::pool::Pool;
pub use self::resets::PanelResets;
pub use self::terminal::{Input, StdTerminal, Terminal};

use self::columns::{model_paren, timestamp};
use self::text::{ESC, IDLE_TICK_MS, SESSION_ID_LEN, SPIN_MS, SPINNER, cache_paint, dim, scrub_line, session_tag};

/// An asynchronous hook of the application.
pub type AsyncHook<T> = Rc<dyn Fn() -> LocalBoxFuture<'static, T>>;
/// Ask the running server to prefer an account (attach mode).
pub type ApplySwitch = Rc<dyn Fn(String) -> LocalBoxFuture<'static, Result<Value>>>;
/// `setTimeout`: arm, and get what cancels it.
pub type Scheduler = Rc<dyn Fn(f64, Box<dyn FnOnce()>) -> Box<dyn FnOnce()>>;

/// What the constructor takes; the options of the sample's class.
pub struct TuiOptions {
    pub accounts: Pool,
    pub config: LiveConfig,
    /// Write `config` out.
    pub save_config: AsyncHook<Result<()>>,
    /// Reload from disk: `{added, removed}`, or the number added.
    pub sync_accounts: AsyncHook<Result<Value>>,
    pub on_quit: Rc<dyn Fn()>,
    pub sx: Option<Rc<dyn SxControl>>,
    /// Refresh the quota of the whole fleet now.
    pub probe_quota: Option<AsyncHook<Result<()>>>,
    pub reset_actions: Option<Rc<dyn PanelResets>>,
    /// Sign a chosen account in again.
    pub login_account: Option<LoginAccount>,
    /// The reset panel reads one clock value per frame.
    pub reset_now: Rc<dyn Fn() -> f64>,
    pub activity_log_path: Option<PathBuf>,
    /// Attach mode: the accounts belong to a server in another process. Everything that would change local state is
    /// off, and a switch becomes a request (`apply_switch`).
    pub remote: bool,
    pub apply_switch: Option<ApplySwitch>,
    pub read_credentials: Rc<dyn Fn(String) -> LocalBoxFuture<'static, Result<Value>>>,
    pub read_profile: Rc<dyn Fn(String) -> LocalBoxFuture<'static, Value>>,
    /// Prove that an account's proxy works before it is set.
    pub test_routing: Rc<dyn Fn(RoutingProxy, String) -> LocalBoxFuture<'static, RoutingCheck>>,
    /// Names the activity column; without it, or disabled, a row shows the short id.
    pub session_titles: Option<SessionTitles>,
    /// How the header names this build; in attach mode the server's own answer is shown instead.
    pub version_label: String,
    pub update_available: bool,
    /// The panel's link is copied through tmux (`TMUX` is set).
    pub tmux: bool,
    pub terminal: Option<Rc<dyn Terminal>>,
    pub set_timeout: Scheduler,
}

impl TuiOptions {
    pub fn new(
        accounts: impl Into<Pool>,
        config: LiveConfig,
        save_config: AsyncHook<Result<()>>,
        sync_accounts: AsyncHook<Result<Value>>,
        on_quit: Rc<dyn Fn()>,
    ) -> Self {
        Self {
            accounts: accounts.into(),
            config,
            save_config,
            sync_accounts,
            on_quit,
            sx: None,
            probe_quota: None,
            reset_actions: None,
            login_account: None,
            reset_now: Rc::new(now_ms),
            activity_log_path: None,
            remote: false,
            apply_switch: None,
            read_credentials: Rc::new(|path| {
                Box::pin(async move { oauth::import_credentials(&path, &oauth::ImportOptions::default()).await })
            }),
            read_profile: Rc::new(|token| Box::pin(async move { oauth::fetch_profile(&token, None).await })),
            test_routing: Rc::new(|routing, url| {
                Box::pin(async move { check_routing(&routing, &url, 10_000.0, &Default::default()).await })
            }),
            session_titles: None,
            version_label: String::new(),
            update_available: false,
            tmux: crate::env::var("TMUX").is_some_and(|v| !v.is_empty()),
            terminal: None,
            set_timeout: Rc::new(|ms, f| {
                let timer = clock::set_timeout(ms, f);
                Box::new(move || timer.clear())
            }),
        }
    }
}

/// An activity line.
#[derive(Clone, Debug, PartialEq)]
pub struct LogEntry {
    pub t: String,
    pub msg: String,
}

/// A request in flight.
#[derive(Clone, Debug, Default)]
pub struct Active {
    pub info: ActivityInfo,
    pub t: String,
    pub started: f64,
    /// The account it was routed to.
    pub account: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Normal,
    Select,
    Add,
    Input,
    Settings,
    Routes,
    Pick,
    Blocklist,
    Login,
    Resets,
}

/// What Enter does with the account under the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelAction {
    Switch,
    Remove,
    Toggle,
    Reorder,
    Routing,
    Login,
    Resets,
}

/// Everything the screen remembers between frames, apart from the activity log.
#[derive(Default)]
pub struct Ui {
    pub active: IndexMap<u64, Active>,
    pub mode: Mode,
    pub pick: Option<routes::Picker>,
    pub sel_action: Option<SelAction>,
    /// A manager index; -1 when nothing is marked.
    pub sel_idx: i64,
    /// In switch mode: `None` is the global default, else the route to pin.
    pub sel_route: Option<Value>,
    /// The mode select mode closes into.
    pub sel_return: Mode,
    pub set_idx: usize,
    /// The first line of the settings body shown.
    pub set_scroll: usize,
    pub block_idx: usize,
    pub route_idx: usize,
    pub input_prompt: String,
    pub input_buf: String,
    pub input_cb: Option<input::InputCb>,
    /// A key is being typed: the footer shows `*` for each character.
    pub input_secret: bool,
    pub input_return: Mode,
    pub frame: usize,
    pub login: Option<input::LoginPanel>,
    pub login_seq: u64,
    resets_seq: u64,
    pub resets_panel: Option<resets::ResetsPanel>,
    pub sx_balance: Option<Value>,
    /// One fleet probe at a time.
    pub probing: bool,
    /// The account a sign-in is waiting for.
    pub logging_in: Option<String>,
}

pub struct Tui {
    pub(crate) am: Pool,
    pub(crate) config: LiveConfig,
    pub(crate) o: TuiOptions,
    pub(crate) term: Rc<dyn Terminal>,
    pub(crate) ui: RefCell<Ui>,
    /// Newest first.
    pub(crate) log: RefCell<VecDeque<LogEntry>>,
    pub(crate) running: Cell<bool>,
    rendering: Cell<bool>,
    /// The terminal reported a failure; nothing more is written to it.
    pub(crate) stdout_dead: Cell<bool>,
    last_frame: RefCell<Option<String>>,
    last_paint_at: Cell<f64>,
    pending_paint: Cell<bool>,
    drain_armed: Cell<bool>,
    guarded: Cell<bool>,
    timer: RefCell<Option<Box<dyn FnOnce()>>>,
    pub(crate) order_save: RefCell<Option<Box<dyn FnOnce()>>>,
    saved_console: RefCell<Option<Console>>,
    activity: RefCell<Option<std::fs::File>>,
    /// This screen, for what is called back later.
    this: std::cell::OnceCell<std::rc::Weak<Tui>>,
    #[cfg(test)]
    pub(crate) drawn: RefCell<Vec<String>>,
}

/// `await`: what follows runs on a later turn of the loop, also after a future that was ready at once. One that
/// had to wait has had its turn by being woken.
pub(crate) async fn turn<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut waited = false;
    let value = std::future::poll_fn(|cx| {
        let poll = future.as_mut().poll(cx);
        waited |= poll.is_pending();
        poll
    })
    .await;
    if !waited {
        tokio::task::yield_now().await;
    }
    value
}

impl Tui {
    pub fn new(mut options: TuiOptions) -> Rc<Self> {
        let term = options.terminal.take().unwrap_or_else(|| StdTerminal::new());
        let tui = Rc::new(Self {
            am: options.accounts.clone(),
            config: options.config.clone(),
            o: options,
            term,
            ui: RefCell::default(),
            log: RefCell::default(),
            running: Cell::new(false),
            rendering: Cell::new(false),
            stdout_dead: Cell::new(false),
            last_frame: RefCell::new(None),
            last_paint_at: Cell::new(0.0),
            pending_paint: Cell::new(false),
            drain_armed: Cell::new(false),
            guarded: Cell::new(false),
            timer: RefCell::new(None),
            order_save: RefCell::new(None),
            saved_console: RefCell::new(None),
            activity: RefCell::new(None),
            this: std::cell::OnceCell::new(),
            #[cfg(test)]
            drawn: RefCell::default(),
        });
        let _ = tui.this.set(Rc::downgrade(&tui));
        tui
    }

    pub fn is_running(&self) -> bool {
        self.running.get()
    }

    /// Set the activity hooks of a server to this screen.
    pub fn install_hooks(self: &Rc<Self>, hooks: &Hooks) {
        let tui = self.clone();
        hooks.on_request_start.set(Rc::new(move |id, info: &ActivityInfo| tui.on_request_start(id, info)));
        let tui = self.clone();
        hooks.on_request_model.set(Rc::new(move |id, info: &ActivityInfo| tui.on_request_model(id, info)));
        let tui = self.clone();
        hooks.on_request_routed.set(Rc::new(move |id, info: &ActivityInfo| tui.on_request_routed(id, info)));
        let tui = self.clone();
        hooks.on_request_end.set(Rc::new(move |id, info: &ActivityInfo| tui.on_request_end(id, info)));
    }

    /// Start an asynchronous action as calling an `async` function does: it runs at once up to its first wait.
    pub(crate) fn run(&self, future: impl Future<Output = ()> + 'static) {
        let mut future = Box::pin(future);
        if future.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending() {
            tokio::task::spawn_local(future);
        }
    }

    // ── lifecycle ──────────────────────────────────────

    /// Open the activity log, if one is configured. 0600: it names which client made each call. The mode applies on
    /// creation only, so a file the operator placed keeps the permissions they chose.
    pub fn open_activity_log(&self) {
        let Some(path) = &self.o.activity_log_path else { return };
        let file = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path);
        match file {
            Ok(file) => _ = self.activity.replace(Some(file)),
            Err(err) => {
                let err = crate::error::Error::fs("open", path, &err);
                console::write_stderr(&format!("[TeamRouter] activity log error: {}\n", err.message));
            }
        }
    }

    pub fn start(self: &Rc<Self>) {
        self.running.set(true);
        self.open_activity_log();
        self.term.set_blocking(false);
        // The failure of a non-blocking write is reported later: it needs somewhere to go before the first write.
        self.stdout_dead.set(false);
        self.guard(true);
        let _ = self.term.write(&format!("{ESC}?1049h{ESC}?25l"), None);
        if let Err(err) = self.term.set_raw(true) {
            console::write_stderr(&format!("[TeamRouter] cannot set the terminal to raw mode: {err}\n"));
        }
        let tui = Rc::downgrade(self);
        self.term.listen(Some(Rc::new(move |input| {
            let Some(tui) = tui.upgrade() else { return };
            match input {
                Input::Data(data) => tui.on_data(&data),
                // A resize reflows the terminal, so the cached frame says nothing about what is on screen.
                Input::Resize => tui.render(true),
                Input::Error(code) => tui.terminal_gone("stdin", &code),
            }
        })));

        // Redirect the console into the activity log.
        let tui = Rc::downgrade(self);
        let previous = console::replace(Console::all(Rc::new(move |line| {
            if let Some(tui) = tui.upgrade() {
                tui.add_log(line);
            }
        })));
        let mut saved = self.saved_console.borrow_mut();
        // A second start without a stop keeps the console that was there before the first.
        saved.get_or_insert(previous);
        drop(saved);

        self.last_frame.replace(None);
        self.render(false);
        self.schedule_tick();
    }

    fn guard(self: &Rc<Self>, on: bool) {
        self.guarded.set(on);
        if !on {
            self.term.on_error(None);
            return;
        }
        let tui = Rc::downgrade(self);
        self.term.on_error(Some(Rc::new(move |code| {
            if let Some(tui) = tui.upgrade() {
                tui.terminal_gone("stdout", &code);
            }
        })));
    }

    /// The terminal reported a failure: it is gone. Said once, through the console from before `start`. The server
    /// keeps serving without a display; an attach client is nothing but its display, so it quits.
    pub(crate) fn terminal_gone(self: &Rc<Self>, stream: &str, code: &str) {
        if self.stdout_dead.replace(true) {
            return;
        }
        let report = self.saved_console.borrow().as_ref().map_or_else(|| console::current().error, |c| c.error.clone());
        let then =
            if self.o.remote { "closing the attach client" } else { "the proxy keeps running without a display" };
        report(&format!("[TeamRouter] terminal lost ({stream}: {code}); {then}"));
        if self.o.remote && self.running.get() {
            self.stop();
            (self.o.on_quit)();
        }
    }

    /// Fast while something is animating, slow when there is nothing to animate.
    pub fn tick_delay(&self) -> f64 {
        if self.ui.borrow().active.is_empty() { IDLE_TICK_MS } else { SPIN_MS }
    }

    fn schedule_tick(self: &Rc<Self>) {
        if !self.running.get() {
            return;
        }
        let tui = Rc::downgrade(self);
        let cancel = (self.o.set_timeout)(
            self.tick_delay(),
            Box::new(move || {
                let Some(tui) = tui.upgrade() else { return };
                if !tui.running.get() {
                    return;
                }
                // The spinner advances only while it is on screen, or every tick would be a new frame.
                {
                    let mut ui = tui.ui.borrow_mut();
                    if !ui.active.is_empty() {
                        ui.frame = (ui.frame + 1) % SPINNER.len();
                    }
                }
                tui.render(false);
                tui.schedule_tick();
            }),
        );
        self.timer.replace(Some(cancel));
    }

    /// Re-arm the tick after the animating or idle state changes.
    fn retick(self: &Rc<Self>) {
        if !self.running.get() {
            return;
        }
        let armed = self.timer.take();
        if let Some(cancel) = armed {
            cancel();
        }
        self.schedule_tick();
    }

    pub fn stop(self: &Rc<Self>) {
        // A sign-in still waiting holds a listener and the terminal's bracketed-paste mode.
        let login = self.ui.borrow_mut().login.take();
        let paste_off = if login.is_some() { columns::PASTE_OFF } else { "" };
        if let Some(mut login) = login {
            login.timer_off();
            login.controller.abort();
        }
        self.close_resets();
        self.running.set(false);
        if let Some(cancel) = self.timer.take() {
            cancel();
        }
        // Written now: quitting inside the debounce window would lose the arrangement on screen.
        self.flush_order_save();
        if let Some(console) = self.saved_console.take() {
            console::replace(console);
        }
        self.activity.replace(None);
        self.term.listen(None);
        self.term.on_drain(None);
        self.drain_armed.set(false);
        self.term.set_blocking(true);
        // The error guard is released only once this last write is confirmed: a write queued before may still fail.
        if !self.stdout_dead.get() {
            let tui = Rc::downgrade(self);
            let release = Box::new(move |failed: Option<String>| {
                if failed.is_none()
                    && let Some(tui) = tui.upgrade()
                {
                    tui.guard(false);
                }
            });
            let _ = self.term.write(&format!("{paste_off}{ESC}?25h{ESC}?1049l"), Some(release));
        }
        let _ = self.term.set_raw(false);
    }

    // ── server hooks ───────────────────────────────────

    /// The session column. A title lookup costs a directory scan and a file read, so this returns what is cached and
    /// schedules the rest.
    pub(crate) fn session_tag_of(&self, sid: Option<&str>) -> String {
        match &self.o.session_titles {
            Some(titles) if titles.enabled() => {
                let title = sid.and_then(|sid| titles.get(sid, now_ms()));
                session_tag(sid, title.as_deref(), titles.width())
            }
            _ => session_tag(sid, None, SESSION_ID_LEN),
        }
    }

    pub fn on_request_start(self: &Rc<Self>, id: u64, info: &ActivityInfo) {
        let info = clean_info(info);
        // Look the title up now, so that it is cached by the time the request ends.
        self.session_tag_of(info.session_id.as_deref());
        let first = {
            let mut ui = self.ui.borrow_mut();
            ui.active.insert(id, Active { info, t: timestamp(), started: now_ms(), account: None });
            ui.active.len() == 1
        };
        self.render(false);
        if first {
            self.retick();
        }
    }

    /// Up to twice for one request: with the model as soon as it is seen, then with the effort.
    pub fn on_request_model(&self, id: u64, info: &ActivityInfo) {
        let info = clean_info(info);
        let model = info.model.filter(|m| !m.is_empty());
        let effort = info.effort.filter(|e| !e.is_empty());
        {
            let mut ui = self.ui.borrow_mut();
            let Some(r) = ui.active.get_mut(&id) else { return };
            if model.is_none() && effort.is_none() {
                return;
            }
            if model.is_some() {
                r.info.model = model;
            }
            if effort.is_some() {
                r.info.effort = effort;
            }
        }
        self.render(false);
    }

    /// Nothing is painted here: the next tick or log line shows it.
    pub fn on_request_routed(&self, id: u64, info: &ActivityInfo) {
        if let Some(r) = self.ui.borrow_mut().active.get_mut(&id) {
            r.account = info.account.as_ref().map(|a| safe_line(a, 64));
        }
    }

    pub fn on_request_end(self: &Rc<Self>, id: u64, info: &ActivityInfo) {
        let info = clean_info(info);
        let request = self.ui.borrow_mut().active.shift_remove(&id);
        let request = request.as_ref();
        let given = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
        let dur = request.map_or_else(|| "?".into(), |r| crate::js::to_fixed((now_ms() - r.started) / 1000.0, 1));
        let acct =
            given(&info.account).or_else(|| request.and_then(|r| given(&r.account))).unwrap_or_else(|| "?".into());
        let label = model::model_label(info.model.as_deref(), info.effort.as_deref());
        let model = model_paren(&label, info.effort.as_deref(), false);
        let sid = given(&info.session_id).or_else(|| request.and_then(|r| given(&r.info.session_id)));
        let pin = if info.pinned || request.is_some_and(|r| r.info.pinned) { dim(" [pin]") } else { String::new() };
        let usage = info.cache_usage.clone().unwrap_or(Value::Null);
        let cache = cache_usage_label(&usage);
        let cache =
            if cache.is_empty() { cache } else { format!(" {}", cache_paint(cache_usage_state(&usage))(&cache)) };
        let status = info.status.map_or_else(|| "undefined".to_string(), |s| s.to_string());
        let outcome = error_type::status_label(status, info.error_type.as_deref());
        let tag = self.session_tag_of(sid.as_deref());
        let shown = |s: &Option<String>| s.clone().unwrap_or_else(|| "undefined".into());
        self.add_log(&format!(
            "{tag} {} {}{model} → {acct}{pin} ({outcome}, {dur}s){cache}",
            shown(&info.method),
            shown(&info.path)
        ));
        if self.ui.borrow().active.is_empty() {
            self.retick();
        }
    }

    pub fn add_log(&self, message: &str) {
        // The screen copy keeps the colour callers painted on, and only that: this list is drawn every frame.
        let scrubbed = scrub_line(message);
        let msg = match scrubbed.strip_prefix("[TeamRouter]") {
            Some(rest) => rest.trim_start_matches(crate::js::string::is_space).to_string(),
            None => scrubbed,
        };
        let t = timestamp();
        {
            let mut log = self.log.borrow_mut();
            log.push_front(LogEntry { t: t.clone(), msg: msg.clone() });
            log.truncate(200);
        }
        let written = {
            let mut activity = self.activity.borrow_mut();
            // `sanitize_text`, not `strip`: an erase, a cursor move or a newline must not reach the file.
            activity.as_mut().map(|file| file.write_all(format!("{t}  {}\n", sanitize_text(&msg)).as_bytes()))
        };
        if let Some(Err(err)) = written {
            self.activity.replace(None);
            console::write_stderr(&format!("[TeamRouter] activity log error: {err}\n"));
        }
        if self.running.get() {
            self.render(false);
        }
    }

    // ── painting ───────────────────────────────────────

    pub fn render(&self, force: bool) {
        if !self.running.get() || self.stdout_dead.get() {
            return;
        }
        // Clearing an expired quota logs, and a log line renders again.
        if self.rendering.replace(true) {
            return;
        }
        // Lowered by a drawing that fails too: a request that printed a line survives it, and the screen has to.
        struct Drawn<'a>(&'a Cell<bool>);
        impl Drop for Drawn<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let _drawn = Drawn(&self.rendering);
        self.draw(force);
    }

    /// Write `buf` unless it is what is there already. An idle proxy composes the same screen every tick, and writing
    /// it again costs a wake-up to change nothing.
    pub(crate) fn paint(&self, buf: String, force: bool) {
        if self.stdout_dead.get() {
            return;
        }
        let stale = now_ms() - self.last_paint_at.get() >= text::FORCE_REPAINT_MS;
        if !force && !stale && self.last_frame.borrow().as_ref() == Some(&buf) {
            return;
        }
        // The terminal has not taken the previous frame: drop this one and paint the current one once it has.
        if self.term.need_drain() {
            self.pending_paint.set(true);
            if !self.drain_armed.replace(true) {
                self.arm_drain();
            }
            return;
        }
        self.pending_paint.set(false);
        self.last_paint_at.set(now_ms());
        let _ = self.term.write(&buf, None);
        self.last_frame.replace(Some(buf));
    }

    fn arm_drain(&self) {
        let Some(tui) = self.me() else { return };
        self.term.on_drain(Some(Box::new(move || {
            let Some(tui) = tui.upgrade() else { return };
            tui.drain_armed.set(false);
            if tui.pending_paint.get() && tui.running.get() {
                tui.pending_paint.set(false);
                tui.render(true);
            }
        })));
    }

    fn me(&self) -> Option<std::rc::Weak<Self>> {
        self.this.get().cloned()
    }
}

/// The request fields come from the client: cut down once, before they are stored, drawn and logged.
fn clean_info(info: &ActivityInfo) -> ActivityInfo {
    let max = |key: &str| columns::REQ_FIELD_MAX.iter().find(|(k, _)| *k == key).map_or(64, |(_, n)| *n);
    let clean = |value: &Option<String>, key: &str| value.as_ref().map(|v| safe_line(v, max(key)));
    ActivityInfo {
        method: clean(&info.method, "method"),
        path: clean(&info.path, "path"),
        model: clean(&info.model, "model"),
        effort: clean(&info.effort, "effort"),
        account: clean(&info.account, "account"),
        session_id: clean(&info.session_id, "sessionId"),
        ..info.clone()
    }
}

#[cfg(test)]
mod tests;
