//! The sample's TUI tests (`test/tui-*.test.js` and the screen cases of others): what they share.
//!
//! The sample replaces `process.stdout` and `process.stdin` and wraps `_renderAcct`; here the screen is given a
//! `FakeTerminal`, a manual scheduler, and keeps the rows it drew.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::{Value, json};

use super::terminal::{OnError, OnInput, WriteDone};
use super::{Input, Pool, Terminal, Tui, TuiOptions};
use crate::account_manager::{AccountManager, BackendQuota, ManagerOptions, Quota, ResetCredits, Spend, WindowReading};
use crate::clock::{self, ClockGuard};
use crate::config::{self, LiveConfig};
use crate::error::Result;
use crate::server::hooks::ActivityInfo;
use crate::tui_remote::RemoteAccountManager;

mod accounts;
mod bar;
mod cases;
mod live;
mod login;
mod order;
mod remote;
mod resets;
mod routes;
mod rows;
mod screens;
mod split;

pub const HOUR: f64 = 3_600_000.0;
pub const DAY: f64 = 86_400_000.0;
/// The instant the tests run at.
pub const NOW: f64 = 1_798_200_000_000.0;

pub fn now() -> f64 {
    clock::now_ms()
}

#[derive(Default)]
pub struct FakeTerminal {
    pub columns: Cell<usize>,
    pub lines: Cell<usize>,
    pub writes: RefCell<Vec<String>>,
    pub behind: Cell<bool>,
    pub drain: RefCell<Option<Box<dyn FnOnce()>>>,
    pub error: RefCell<Option<OnError>>,
    pub input: RefCell<Option<OnInput>>,
    pub blocking: RefCell<Vec<bool>>,
    pub raw: RefCell<Vec<bool>>,
    /// What the completion of a write reports.
    pub write_error: RefCell<Option<String>>,
    /// `write` itself fails.
    pub broken: Cell<bool>,
    /// The next drawing fails.
    pub panics: Cell<bool>,
}

impl FakeTerminal {
    pub fn new(columns: usize, lines: usize) -> Rc<Self> {
        let term = Rc::new(Self::default());
        term.resize(columns, lines);
        term
    }

    pub fn resize(&self, columns: usize, lines: usize) {
        self.columns.set(columns);
        self.lines.set(lines);
    }

    pub fn written(&self) -> Vec<String> {
        self.writes.borrow().clone()
    }

    pub fn last(&self) -> String {
        self.writes.borrow().last().cloned().unwrap_or_default()
    }

    pub fn drained(&self) {
        self.behind.set(false);
        let listener = self.drain.borrow_mut().take();
        if let Some(listener) = listener {
            listener();
        }
    }

    pub fn fail(&self, code: &str) {
        let guard = self.error.borrow().clone();
        if let Some(guard) = guard {
            guard(code.into());
        }
    }

    pub fn send(&self, input: Input) {
        let listener = self.input.borrow().clone();
        if let Some(listener) = listener {
            listener(input);
        }
    }
}

impl Terminal for FakeTerminal {
    fn size(&self) -> (usize, usize) {
        assert!(!self.panics.take(), "the drawing fails");
        (self.columns.get(), self.lines.get())
    }

    fn write(&self, data: &str, done: Option<WriteDone>) -> std::io::Result<()> {
        if self.broken.get() {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        }
        self.writes.borrow_mut().push(data.into());
        if let Some(done) = done {
            done(self.write_error.borrow().clone());
        }
        Ok(())
    }

    fn need_drain(&self) -> bool {
        self.behind.get()
    }

    fn on_drain(&self, listener: Option<Box<dyn FnOnce()>>) {
        self.drain.replace(listener);
    }

    fn set_blocking(&self, blocking: bool) {
        self.blocking.borrow_mut().push(blocking);
    }

    fn on_error(&self, listener: Option<OnError>) {
        self.error.replace(listener);
    }

    fn listen(&self, listener: Option<OnInput>) {
        self.input.replace(listener);
    }

    fn set_raw(&self, raw: bool) -> std::io::Result<()> {
        self.raw.borrow_mut().push(raw);
        Ok(())
    }
}

struct Armed {
    ms: f64,
    dead: Rc<Cell<bool>>,
    run: Box<dyn FnOnce()>,
}

/// `_setTimeout`: what was armed, to be fired by hand.
#[derive(Clone, Default)]
pub struct Timers(Rc<RefCell<Vec<Armed>>>, Rc<Cell<usize>>);

impl Timers {
    pub fn scheduler(&self) -> super::Scheduler {
        let armed = self.0.clone();
        let total = self.1.clone();
        Rc::new(move |ms, run| {
            total.set(total.get() + 1);
            let dead = Rc::new(Cell::new(false));
            armed.borrow_mut().push(Armed { ms, dead: dead.clone(), run });
            Box::new(move || dead.set(true))
        })
    }

    /// How many were ever armed.
    pub fn total(&self) -> usize {
        self.1.get()
    }

    /// The delays of the timers still armed.
    pub fn pending(&self) -> Vec<f64> {
        self.0.borrow().iter().filter(|t| !t.dead.get()).map(|t| t.ms).collect()
    }

    /// Fire what is armed now.
    pub fn fire(&self) {
        let due = std::mem::take(&mut *self.0.borrow_mut());
        for timer in due {
            if !timer.dead.get() {
                (timer.run)();
            }
        }
    }
}

pub fn oauth(name: &str) -> Value {
    json!({"name": name, "type": "oauth", "accessToken": "t", "refreshToken": "r", "expiresAt": now() + HOUR})
}

pub fn codex(name: &str) -> Value {
    json!({"name": name, "type": "oauth", "provider": "codex", "accountId": format!("acct-{name}"),
        "accessToken": format!("c-{name}"), "refreshToken": "r", "expiresAt": now() + HOUR})
}

pub fn apikey(name: &str) -> Value {
    json!({"name": name, "type": "apikey", "apiKey": format!("k-{name}")})
}

pub fn manager(entries: &[Value]) -> Rc<AccountManager> {
    AccountManager::new(entries, json!(0.98), ManagerOptions::default())
}

pub fn manager_routed(entries: &[Value], routes: Value) -> Rc<AccountManager> {
    AccountManager::new(entries, json!(0.98), ManagerOptions { routes, ..ManagerOptions::default() })
}

pub fn remote(status: &Value) -> Rc<RefCell<RemoteAccountManager>> {
    let mut am = RemoteAccountManager::new();
    am.apply_status(status);
    Rc::new(RefCell::new(am))
}

/// `Object.assign(account.quota, patch)`, the sample's names.
pub fn assign_quota(q: &mut Quota, patch: &Value) {
    let Some(patch) = patch.as_object() else { return };
    for (key, v) in patch {
        let f = v.as_f64();
        match key.as_str() {
            "tokensLimit" => q.tokens_limit = f,
            "tokensRemaining" => q.tokens_remaining = f,
            "requestsLimit" => q.requests_limit = f,
            "requestsRemaining" => q.requests_remaining = f,
            "resetsAt" => q.resets_at = v.as_str().map(str::to_string),
            "unified5h" => q.unified_5h = f,
            "unified5hReset" => q.unified_5h_reset = f,
            "unified7d" => q.unified_7d = f,
            "unified7dReset" => q.unified_7d_reset = f,
            "unified7dSonnet" => q.unified_7d_sonnet = f,
            "unified7dSonnetReset" => q.unified_7d_sonnet_reset = f,
            "unified7dFable" => q.unified_7d_fable = f,
            "unified7dFableReset" => q.unified_7d_fable_reset = f,
            "sessionWindowStated" => q.session_window_stated = v.as_bool(),
            "weeklyWindowStated" => q.weekly_window_stated = v.as_bool(),
            "backend" => q.backend = backend(v),
            "spend" => q.spend = spend(v),
            "resetCredits" => q.reset_credits = reset_credits(v),
            other => panic!("unknown quota key {other}"),
        }
    }
}

fn backend(v: &Value) -> Option<BackendQuota> {
    if v.is_null() {
        return None;
    }
    let window = |name: &str| {
        let w = v["windows"].get(name)?;
        Some(WindowReading { utilization: w["utilization"].as_f64(), reset_at: w["resetAt"].as_f64() })
    };
    Some(BackendQuota {
        label: v["label"].as_str().unwrap_or("").into(),
        text: v["text"].as_str().unwrap_or("").into(),
        utilization: v["utilization"].as_f64(),
        at: v["at"].as_f64().unwrap_or(0.0),
        five_hour: window("fiveHour"),
        weekly: window("weekly"),
        monthly: window("monthly"),
    })
}

fn spend(v: &Value) -> Option<Spend> {
    v.is_object().then(|| Spend {
        enabled: v["enabled"] == true,
        used_minor: v["usedMinor"].as_f64(),
        limit_minor: v["limitMinor"].as_f64(),
        currency: v["currency"].as_str().map(str::to_string),
        exponent: v["exponent"].as_f64().unwrap_or(2.0),
        user_disabled: v["userDisabled"] == true,
        disabled_reason: v["disabledReason"].as_str().map(str::to_string),
    })
}

fn reset_credits(v: &Value) -> Option<ResetCredits> {
    v.is_object().then(|| ResetCredits {
        available: v["available"].as_f64().unwrap_or(0.0),
        applicable: v["applicable"].as_f64(),
        seen_at: v["seenAt"].as_f64().unwrap_or(0.0),
        expires_at: v["expiresAt"].as_f64(),
        fable: v["fable"].as_f64(),
        fable_expires_at: v["fableExpiresAt"].as_f64(),
    })
}

pub fn quota(am: &Rc<AccountManager>, index: i64, patch: Value) {
    am.account(index).unwrap().update(|a| assign_quota(&mut a.quota, &patch));
}

/// A screen with a fake terminal, manual timers and what the hooks were asked.
pub struct Screen {
    pub tui: Rc<Tui>,
    pub term: Rc<FakeTerminal>,
    pub timers: Timers,
    pub config: LiveConfig,
    /// The config as it was at each save.
    pub saved: Rc<RefCell<Vec<Value>>>,
    /// Set to make the next saves fail with this message.
    pub save_error: Rc<RefCell<Option<String>>>,
    pub quits: Rc<Cell<usize>>,
}

impl std::ops::Deref for Screen {
    type Target = Rc<Tui>;
    fn deref(&self) -> &Rc<Tui> {
        &self.tui
    }
}

pub fn base_config() -> Value {
    json!({"proxy": {"port": 1}, "accounts": [], "routes": []})
}

pub fn screen(am: impl Into<Pool>) -> Screen {
    screen_with(am, base_config(), |_| {})
}

pub fn screen_with(am: impl Into<Pool>, config_value: Value, adjust: impl FnOnce(&mut TuiOptions)) -> Screen {
    let config = config::live(config_value);
    let saved: Rc<RefCell<Vec<Value>>> = Rc::default();
    let save_error: Rc<RefCell<Option<String>>> = Rc::default();
    let quits: Rc<Cell<usize>> = Rc::default();
    let term = FakeTerminal::new(100, 40);
    let timers = Timers::default();
    let (writes, failure, written) = (saved.clone(), save_error.clone(), config.clone());
    let quit = quits.clone();
    let mut options = TuiOptions::new(
        am,
        config.clone(),
        Rc::new(move || {
            let result: Result<()> = match failure.borrow().as_ref() {
                Some(message) => Err(crate::error::Error::new(message.clone())),
                None => {
                    writes.borrow_mut().push(written.borrow().clone());
                    Ok(())
                }
            };
            Box::pin(async move { result })
        }),
        Rc::new(move || Box::pin(async { Ok(json!(0)) })),
        Rc::new(move || quit.set(quit.get() + 1)),
    );
    options.terminal = Some(term.clone());
    options.set_timeout = timers.scheduler();
    options.tmux = false;
    adjust(&mut options);
    let tui = Tui::new(options);
    Screen { tui, term, timers, config, saved, save_error, quits }
}

/// Let what runs beside the keys finish.
pub async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// The text without SGR colour.
pub fn plain(s: &str) -> String {
    super::text::strip(s)
}

impl Screen {
    pub fn key(&self, key: &str) {
        self.tui.key(key);
    }

    pub fn keys(&self, keys: &[&str]) {
        for key in keys {
            self.tui.key(key);
        }
    }

    /// The account rows of one frame at `width`, as they were composed, with their colours.
    pub fn draw_rows_raw(&self, width: usize, height: usize) -> Vec<String> {
        self.term.resize(width, height);
        self.tui.drawn.borrow_mut().clear();
        self.tui.running.set(true);
        self.tui.render(true);
        self.tui.drawn.borrow().clone()
    }

    pub fn draw_rows(&self, width: usize) -> Vec<String> {
        self.draw_rows_raw(width, 40).iter().map(|r| plain(r)).collect()
    }

    /// One frame at this size, as written.
    pub fn frame(&self, width: usize, height: usize) -> String {
        self.term.resize(width, height);
        self.tui.running.set(true);
        self.tui.render(true);
        self.term.last()
    }

    /// The lines of one frame, without colour.
    pub fn lines(&self, width: usize, height: usize) -> Vec<String> {
        lines_of(&self.frame(width, height))
    }

    pub fn log(&self) -> Vec<String> {
        self.tui.log.borrow().iter().map(|e| plain(&e.msg)).collect()
    }

    pub fn logged(&self, part: &str) -> bool {
        self.log().iter().any(|m| m.contains(part))
    }
}

/// The lines of a written frame, without colour, the cursor sequences dropped.
pub fn lines_of(frame: &str) -> Vec<String> {
    let body = frame.strip_prefix("\x1b[H").unwrap_or(frame);
    let body = body.strip_suffix("\x1b[?25l").or_else(|| body.strip_suffix("\x1b[?25h")).unwrap_or(body);
    body.split("\r\n").map(plain).collect()
}

pub fn request(method: &str, path: &str) -> ActivityInfo {
    ActivityInfo { method: Some(method.into()), path: Some(path.into()), ..ActivityInfo::default() }
}

pub fn frozen() -> ClockGuard {
    clock::freeze(NOW)
}

impl Screen {
    /// `_renderAcct(idx, bw, showBoth, routes, genRoutes, familyTarget, showFamily, nameW)`, with the layout's
    /// parts given rather than computed.
    pub fn row_direct(&self, idx: usize, bw: usize, show_both: bool, show_family: bool, name_w: usize) -> String {
        use super::render::{Budget, Layout};
        let rows = self.tui.am.rows();
        let order: Vec<usize> = (0..rows.len()).collect();
        let rows = self.tui.am.drawn_rows(rows, &order);
        let category = super::columns::row_category(&rows[idx]);
        let budget = Budget {
            bw,
            show_both,
            show_family,
            any_fable: false,
            any_sonnet: false,
            slack: 0,
            short_bar: true,
            route_tags: true,
            complete: true,
            stages: [0; 3],
        };
        let routes = self.tui.am.routes();
        let gen_routes = routes.iter().filter(|r| super::text::route_family(r).is_none()).cloned().collect::<Vec<_>>();
        let layout = Layout {
            routes,
            gen_routes,
            budgets: [(category, budget)].into(),
            name_w,
            fable_target: None,
            sonnet_target: None,
            compact: false,
            width: self.term.columns.get(),
            complete: true,
            stages: [0; 3],
        };
        let current = self.tui.current_rows(&rows);
        self.tui.render_row(&self.tui.ui.borrow(), &rows, idx, &layout, &current)
    }
}
