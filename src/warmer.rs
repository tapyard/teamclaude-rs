//! Starting quota windows ahead of time (`src/warmer.js`), off unless `warmupSeconds` or `warmupSchedule` is set.
//!
//! The five-hour window of a subscription starts with real use only. Warming sends one minimal message on an idle
//! account, so that its window is already running when the account is needed. Unlike the quota probe this spends a little
//! quota, which is why it is opt-in, uses the cheapest model and passes over an account whose window runs.
//!
//! The message is sent by a real `claude`, pointed at this proxy with the account pinned in the path (`/tc-acct/…`), so
//! that it is no different from Claude Code's own traffic.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::abort::{AbortController, AbortSignal, aborted};
use crate::account_manager::{Account, AccountManager, AccountRef, AccountStatus};
use crate::claude_env::encode_pin_component;
use crate::clock::{self, Timer, now_ms};
use crate::config::home_dir;
use crate::console::{self, LineFn};
use crate::error::{Error, Result, errno_code};
use crate::js::date::{self, iso, iso_string};
use crate::js::promise::{Promise, start};
use crate::js::value::number;
use crate::js::{round, to_string};
use crate::provider::Provider;
use crate::warmup_schedule::{ROLLING_NEAR_RESET_TOLERANCE_MS, ROLLING_POST_RESET_BUFFER_MS, resolve_warmup_schedule};

/// How late a warm-up may still go out; one that is later belongs to a missed slot.
const SCHEDULE_TIMER_GRACE_MS: f64 = 60_000.0;

/// What a stored schedule consists of.
const SCHEDULE_FIELDS: [&str; 4] = ["mode", "resetTime", "timezone", "anchorResetAt"];

// ── The command ──────────────────────────────────────────────

/// Where the `claude` command is looked for; `platform` as `process.platform` has it.
pub struct ClaudeLookup<'a> {
    pub path_env: &'a str,
    pub home: &'a str,
    pub platform: &'a str,
    pub exists: &'a dyn Fn(&str) -> bool,
}

/// The command to spawn. The bare name when a directory on PATH has it, which on Windows keeps npm's `.cmd` shim going
/// through the shell; else the native install by its absolute path, since the PATH of a service has no `~/.local/bin`.
pub fn resolve_claude_command(lookup: &ClaudeLookup) -> String {
    let windows = lookup.platform == "win32";
    let (separator, slash) = if windows { (';', '\\') } else { (':', '/') };
    let names: &[&str] = if windows { &["claude.cmd", "claude.exe", "claude"] } else { &["claude"] };
    let find = |dir: &str| {
        let dir = dir.trim_end_matches(slash);
        names.iter().map(|name| format!("{dir}{slash}{name}")).find(|path| (lookup.exists)(path))
    };
    if lookup.path_env.split(separator).any(|dir| !dir.is_empty() && find(dir).is_some()) {
        return "claude".into();
    }
    let native = (!lookup.home.is_empty()).then(|| find(&[lookup.home, ".local", "bin"].join(&slash.to_string())));
    native.flatten().unwrap_or_else(|| "claude".into())
}

/// The command on this machine, looked up at each spawn: an agent installed meanwhile is found.
fn claude_command() -> String {
    resolve_claude_command(&ClaudeLookup {
        path_env: &crate::env::var("PATH").unwrap_or_default(),
        home: &home_dir().to_string_lossy(),
        platform: if cfg!(target_os = "macos") { "darwin" } else { "linux" },
        exists: &|path| Path::new(path).exists(),
    })
}

/// Whether the command needs a shell: a bare `claude` on Windows, npm's shim. An absolute path is the executable itself,
/// and a shell would split it at its blanks.
pub fn claude_spawn_shell(command: &str, platform: &str) -> bool {
    let drive = |c: &[u8]| c.len() > 2 && c[0].is_ascii_alphabetic() && c[1] == b':' && matches!(c[2], b'\\' | b'/');
    platform == "win32" && !command.starts_with(['\\', '/']) && !drive(command.as_bytes())
}

/// One `claude` to run.
#[derive(Clone)]
pub struct SpawnSpec {
    pub command: String,
    pub args: Vec<String>,
    /// The whole environment.
    pub env: Vec<(String, String)>,
    pub timeout_ms: f64,
    /// Ends the child when the warmer is stopped or reconfigured.
    pub signal: AbortSignal,
}

/// Runs it to its end; the exit code.
pub type SpawnFn = Rc<dyn Fn(SpawnSpec) -> LocalBoxFuture<'static, Result<i32>>>;

/// A child ended by a signal did not complete a warm-up.
fn exit_code(status: ExitStatus) -> Result<i32> {
    let Some(signal) = status.signal() else { return Ok(status.code().unwrap_or(0)) };
    let name = match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        15 => "SIGTERM",
        other => return Err(Error::new(format!("claude terminated by signal {other}"))),
    };
    Err(Error::new(format!("claude terminated by {name}")))
}

/// Run `claude` with nothing on its standard streams: all that counts is that a request went through.
async fn spawn_claude(spec: SpawnSpec) -> Result<i32> {
    if spec.signal.aborted() {
        return Err(Error::new("warm-up aborted"));
    }
    let mut command = tokio::process::Command::new(&spec.command);
    command.args(&spec.args).env_clear().envs(spec.env);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|err| {
        let code = errno_code(&err);
        Error::coded(code, format!("spawn {} {code}", spec.command))
    })?;
    let waited = tokio::select! {
        status = child.wait() => Some(status),
        _ = aborted(Some(&spec.signal)) => None,
        () = clock::sleep(spec.timeout_ms) => {
            // Reaped by the runtime.
            let _ = child.start_kill();
            return Err(Error::new(format!("warm-up timed out after {}ms", to_string(spec.timeout_ms))));
        }
    };
    let status = match waited {
        Some(status) => status,
        None => {
            let _ = child.start_kill();
            child.wait().await
        }
    };
    exit_code(status.map_err(|err| Error::syscall("wait", &err))?)
}

// ── The warmer ───────────────────────────────────────────────

/// Whether a warm-up can start a window on this account. It is a `claude` run, so only an Anthropic subscription takes
/// it; and not one whose last reading states a weekly window and no five-hour one, which would be a target in every cycle.
pub fn warm_applicable(account: &Account) -> bool {
    account.kind == "oauth"
        && account.upstream.is_none()
        && account.provider == Provider::Anthropic
        && account.quota.session_window_stated != Some(false)
}

/// The work of a timer; it starts when called.
pub type Due = Box<dyn FnOnce() -> Promise<()>>;
/// Cancels a timer.
pub type Cancel = Rc<dyn Fn()>;
/// `setTimeout`: the delay and what to do then.
pub type SetTimeout = Rc<dyn Fn(f64, Due) -> Cancel>;

pub struct WarmerOptions {
    pub interval_ms: f64,
    /// `warmupSchedule`; wins over the interval.
    pub schedule: Option<Value>,
    /// This proxy's.
    pub port: u16,
    pub api_key: Option<String>,
    pub model: String,
    pub prompt: String,
    pub spawn_fn: SpawnFn,
    /// The command, asked for at each spawn.
    pub command_fn: Rc<dyn Fn() -> String>,
    pub timeout_ms: f64,
    pub log: LineFn,
    /// The clock of the schedule. The cooldowns of the account manager are asked on its own.
    pub now_fn: Rc<dyn Fn() -> f64>,
    pub set_timeout: SetTimeout,
}

impl Default for WarmerOptions {
    fn default() -> Self {
        Self {
            interval_ms: 0.0,
            schedule: None,
            port: 0,
            api_key: None,
            model: "haiku".into(),
            prompt: "hi".into(),
            spawn_fn: Rc::new(|spec| Box::pin(spawn_claude(spec))),
            command_fn: Rc::new(claude_command),
            timeout_ms: 120_000.0,
            // The console in force at each line: the TUI takes it over after this was built.
            log: Rc::new(|line| console::log(line)),
            now_fn: Rc::new(now_ms),
            set_timeout: Rc::new(|ms, due| {
                let timer = clock::set_timeout(ms, move || {
                    due();
                });
                Rc::new(move || timer.clear())
            }),
        }
    }
}

/// The last warm-up of an account, as status shows it.
#[derive(Clone, Debug, Default)]
struct Warmed {
    status: &'static str,
    error: Option<String>,
    started_at: Option<f64>,
    finished_at: Option<f64>,
    duration_ms: Option<f64>,
}

/// The timer that runs the next sweep.
enum SweepTimer {
    Interval(Timer),
    /// With its number, by which the callback knows itself.
    Schedule(u64, Cancel),
}

/// A warm-up put off until its account's window has reset.
struct Deferred {
    account: AccountRef,
    timer: u64,
    cancel: Cancel,
}

/// Under which conditions a run goes on.
#[derive(Clone, Copy)]
struct Terms {
    /// The configuration it belongs to; any change of it moves the number on.
    generation: u64,
    /// Queue behind a run in progress in place of standing down.
    wait_for_running: bool,
    /// The last moment a warm-up may still go out.
    deadline: Option<f64>,
}

const STOPPED: &str = "keep-warm stopped";
const RECONFIGURED: &str = "keep-warm reconfigured";

pub struct Warmer {
    manager: Rc<AccountManager>,
    with: WarmerOptions,
    interval_ms: Cell<f64>,
    schedule: RefCell<Option<Value>>,
    schedule_status: RefCell<Option<Value>>,
    timer: RefCell<Option<SweepTimer>>,
    timer_seq: Cell<u64>,
    stopped: Cell<bool>,
    generation: Cell<u64>,
    running: Cell<bool>,
    run_finished: Notify,
    /// Of the sweep in flight.
    abort: RefCell<Option<AbortController>>,
    deferred: RefCell<Vec<Deferred>>,
    last_run_started_at: Cell<Option<f64>>,
    last_run_finished_at: Cell<Option<f64>>,
    next_run_at: Cell<Option<f64>>,
    account_status: RefCell<HashMap<String, Warmed>>,
}

impl Warmer {
    pub fn new(manager: Rc<AccountManager>, with: WarmerOptions) -> Rc<Self> {
        let next_run_at = (with.interval_ms > 0.0).then(|| (with.now_fn)() + with.interval_ms);
        Rc::new(Self {
            manager,
            interval_ms: Cell::new(with.interval_ms),
            schedule: RefCell::new(with.schedule.clone()),
            with,
            schedule_status: RefCell::default(),
            timer: RefCell::default(),
            timer_seq: Cell::default(),
            stopped: Cell::default(),
            generation: Cell::default(),
            running: Cell::default(),
            run_finished: Notify::new(),
            abort: RefCell::default(),
            deferred: RefCell::default(),
            last_run_started_at: Cell::default(),
            last_run_finished_at: Cell::default(),
            next_run_at: Cell::new(next_run_at),
            account_status: RefCell::default(),
        })
    }

    pub fn interval_ms(&self) -> f64 {
        self.interval_ms.get()
    }

    fn now(&self) -> f64 {
        (self.with.now_fn)()
    }

    fn log(&self, line: impl AsRef<str>) {
        (self.with.log)(line.as_ref());
    }

    fn is_scheduled(&self) -> bool {
        self.schedule.borrow().is_some()
    }

    fn is_rolling(&self) -> bool {
        self.schedule.borrow().as_ref().is_some_and(|s| s["mode"] == "rolling")
    }

    /// An error is a schedule that cannot be read.
    pub fn start(self: &Rc<Self>) -> Result<()> {
        self.stopped.set(false);
        let schedule = self.schedule.borrow().clone();
        if schedule.is_some() {
            return self.reschedule_schedule(schedule);
        }
        if self.interval_ms.get() > 0.0 {
            self.reschedule(self.interval_ms.get());
        }
        Ok(())
    }

    fn clear_timer(&self) {
        match self.timer.take() {
            Some(SweepTimer::Interval(timer)) => timer.clear(),
            Some(SweepTimer::Schedule(_, cancel)) => cancel(),
            None => {}
        }
    }

    fn abort_sweep(&self) {
        let abort = self.abort.borrow().clone();
        if let Some(abort) = abort {
            abort.abort();
        }
    }

    /// Everything that belongs to the configuration so far ends: its timer, its delayed warm-ups, its sweep.
    fn leave_configuration(&self, why: &str) -> u64 {
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.clear_timer();
        self.clear_deferred(why);
        self.abort_sweep();
        generation
    }

    /// Change the interval, 0 for off, and leave a schedule. Turning it on warms at once; a mere change does not, since
    /// every edit of the interval would then spend quota.
    pub fn reschedule(self: &Rc<Self>, interval_ms: f64) {
        let was_on = !self.is_scheduled() && self.interval_ms.get() > 0.0 && self.timer.borrow().is_some();
        self.stopped.set(false);
        self.schedule.replace(None);
        self.schedule_status.replace(None);
        self.interval_ms.set(interval_ms);
        self.leave_configuration(RECONFIGURED);
        if interval_ms > 0.0 {
            self.next_run_at.set(Some(self.now() + interval_ms));
            if !was_on {
                self.warm_all();
            }
            let weak = Rc::downgrade(self);
            let timer = clock::set_interval(interval_ms, move || {
                if let Some(warmer) = weak.upgrade() {
                    warmer.warm_all();
                }
            });
            self.timer.replace(Some(SweepTimer::Interval(timer)));
            self.log(format!("[TeamRouter] Keep-warm enabled (every {}s)", to_string(round(interval_ms / 1000.0))));
        } else {
            // The sample leaves the time of a schedule that was turned off standing.
            self.next_run_at.set(None);
            if was_on {
                self.log("[TeamRouter] Keep-warm disabled");
            }
        }
    }

    /// Change to a schedule, or to none. Missed runs are not made up for. One that cannot be read changes nothing.
    pub fn reschedule_schedule(self: &Rc<Self>, schedule: Option<Value>) -> Result<()> {
        let status = schedule.as_ref().map(|s| resolve_warmup_schedule(s, self.now())).transpose()?;
        self.stopped.set(false);
        self.interval_ms.set(0.0);
        self.schedule.replace(schedule);
        let generation = self.leave_configuration(RECONFIGURED);
        match status {
            Some(status) => self.arm_schedule(generation, status),
            None => {
                self.schedule_status.replace(None);
                self.next_run_at.set(None);
            }
        }
        Ok(())
    }

    /// The schedule a reload read. Every reload reads the whole file, whatever changed in it, so one that left the
    /// schedule as it is must leave it running: rearming would end the warm-up in flight and drop the delayed ones. It is
    /// checked in any case.
    pub fn reload_schedule(self: &Rc<Self>, schedule: Value) -> Result<()> {
        let same =
            self.schedule.borrow().as_ref().is_some_and(|s| SCHEDULE_FIELDS.iter().all(|f| s[*f] == schedule[*f]));
        if same {
            return resolve_warmup_schedule(&schedule, self.now()).map(|_| ());
        }
        self.reschedule_schedule(Some(schedule))
    }

    fn next_timer(&self) -> u64 {
        self.timer_seq.set(self.timer_seq.get() + 1);
        self.timer_seq.get()
    }

    /// Whether a timer armed under `generation` still has something to do.
    fn is_current(&self, generation: u64) -> bool {
        generation == self.generation.get() && !self.stopped.get()
    }

    fn arm_schedule(self: &Rc<Self>, generation: u64, status: Value) {
        let next_warmup_at = status["nextWarmupAt"].as_str().unwrap_or("").to_string();
        let intended_at = date::parse(&next_warmup_at);
        self.schedule_status.replace(Some(status));
        self.next_run_at.set(Some(intended_at));
        let delay = (intended_at - self.now()).max(0.0);
        let id = self.next_timer();
        let warmer = self.clone();
        let due: Due = Box::new(move || start(async move { warmer.slot_due(generation, id, intended_at).await }));
        let cancel = (self.with.set_timeout)(delay, due);
        self.timer.replace(Some(SweepTimer::Schedule(id, cancel)));
        self.log(format!("[TeamRouter] Keep-warm scheduled for {next_warmup_at}"));
    }

    async fn slot_due(self: &Rc<Self>, generation: u64, timer: u64, intended_at: f64) {
        if !self.is_current(generation) || !self.is_scheduled() {
            return;
        }
        if matches!(&*self.timer.borrow(), Some(SweepTimer::Schedule(id, _)) if *id == timer) {
            self.timer.replace(None);
        }
        let fired_at = self.now();
        // Early or a slot late: wait for the next one.
        if (intended_at..intended_at + SCHEDULE_TIMER_GRACE_MS).contains(&fired_at) {
            self.sweep().await;
        }
        let schedule = self.schedule.borrow().clone();
        let Some(schedule) = schedule.filter(|_| self.is_current(generation)) else { return };
        // It could be read when it was armed.
        if let Ok(status) = resolve_warmup_schedule(&schedule, self.now()) {
            self.arm_schedule(generation, status);
        }
    }

    /// Stop, and end a `claude` that is running, so that a shutdown neither waits for it nor leaves it behind.
    pub fn stop(&self) {
        self.stopped.set(true);
        self.leave_configuration(STOPPED);
        self.next_run_at.set(None);
    }

    /// A healthy account: its window is not looked at. A cordoned one takes no new conversation, and a warm-up opens a
    /// window for the ones to come.
    fn is_warm_candidate(&self, a: &Account) -> bool {
        warm_applicable(a)
            && !a.credential.is_empty()
            && !a.disabled
            && !a.cordoned
            && a.status == AccountStatus::Active
    }

    /// Why the account is no target now, `None` when it is one. Worded for the line that drops a delayed warm-up: an
    /// account is delayed only while it is eligible, so "no longer" holds.
    fn warm_skip_reason(&self, account: &AccountRef) -> Option<&'static str> {
        let now = self.now();
        // Its pin would name no account, or another one.
        if !self.manager.holds(account) {
            return Some("account removed");
        }
        if !self.is_warm_candidate(&account.borrow()) {
            return Some("no longer eligible");
        }
        // Nothing in the listener holds a pinned request back, and a refusal would lengthen the cooldown. On the manager's
        // own clock: a check that finds the cooldown over ends it for rotation too.
        if self.manager.is_entitlement_denied(account.index()) {
            return Some("entitlement cooldown");
        }
        let reset = account.borrow().quota.unified_5h_reset.filter(|at| *at != 0.0);
        reset.is_some_and(|at| now < at).then_some("5h window already running")
    }

    /// Warm every eligible account once, one at a time to keep the load and the burst of quota low. Skipped while another
    /// cycle runs.
    pub fn warm_all(self: &Rc<Self>) -> Promise<()> {
        let warmer = self.clone();
        start(async move { warmer.sweep().await })
    }

    async fn sweep(self: &Rc<Self>) {
        if self.running.get() {
            return;
        }
        let (now, generation, rolling) = (self.now(), self.generation.get(), self.is_rolling());
        let mut targets = Vec::new();
        let mut deferred = Vec::new();
        for account in self.manager.list() {
            if !self.is_warm_candidate(&account.borrow()) {
                continue;
            }
            // A window about to reset is waited for, or the account would stay cold for a whole period.
            let reset_at = account.borrow().quota.unified_5h_reset;
            match reset_at.filter(|at| rolling && *at > now && *at - now <= ROLLING_NEAR_RESET_TOLERANCE_MS) {
                Some(at) => deferred.push((account, at + ROLLING_POST_RESET_BUFFER_MS)),
                None if self.warm_skip_reason(&account).is_none() => targets.push(account),
                None => {}
            }
        }
        self.warm_targets(&targets, Terms { generation, wait_for_running: false, deadline: None }).await;
        for (account, run_at) in deferred {
            self.defer(account, run_at, generation);
        }
    }

    /// Whether a warm-up may still go out under these terms.
    fn may_go_on(&self, terms: Terms) -> bool {
        self.is_current(terms.generation) && terms.deadline.is_none_or(|at| self.now() < at)
    }

    /// Warm `targets` one at a time. `true` once a warm-up went out to one of them, or it was recorded why it could not;
    /// `false` when the run stood down for every one with nothing recorded.
    async fn warm_targets(self: &Rc<Self>, targets: &[AccountRef], terms: Terms) -> bool {
        while self.running.get() {
            if !terms.wait_for_running {
                return false;
            }
            self.run_finished.notified().await;
        }
        if !self.may_go_on(terms) {
            return false;
        }
        self.running.set(true);
        let abort = AbortController::new();
        let signal = abort.signal();
        self.abort.replace(Some(abort));
        let started_at = now_ms();
        self.last_run_started_at.set(Some(started_at));
        if self.interval_ms.get() > 0.0 {
            self.next_run_at.set(Some(started_at + self.interval_ms.get()));
        }
        let mut warmed = false;
        for account in targets {
            if signal.aborted() || !self.may_go_on(terms) {
                break;
            }
            if self.warm_skip_reason(account).is_none() && self.warm_account(account, &signal, terms).await {
                warmed = true;
            }
        }
        self.last_run_finished_at.set(Some(now_ms()));
        self.running.set(false);
        self.abort.replace(None);
        self.run_finished.notify_waiters();
        warmed
    }

    // ── Delayed warm-ups ─────────────────────────────────────

    fn defer(self: &Rc<Self>, account: AccountRef, run_at: f64, generation: u64) {
        if !self.is_current(generation)
            || !self.is_rolling()
            || self.deferred.borrow().iter().any(|d| d.account == account)
        {
            return;
        }
        let delay = (run_at - self.now()).max(0.0);
        let id = self.next_timer();
        let (warmer, target) = (self.clone(), account.clone());
        let due: Due =
            Box::new(move || start(async move { warmer.deferred_due(target, run_at, generation, id).await }));
        let cancel = (self.with.set_timeout)(delay, due);
        self.log(format!(
            "[TeamRouter] Keep-warm delaying \"{}\" until {} (5h reset within 2m)",
            account.name(),
            iso_string(run_at)
        ));
        self.deferred.borrow_mut().push(Deferred { account, timer: id, cancel });
    }

    async fn deferred_due(self: &Rc<Self>, account: AccountRef, run_at: f64, generation: u64, timer: u64) {
        self.deferred.borrow_mut().retain(|d| d.timer != timer);
        // Whoever moved the generation on has cancelled this timer and said so.
        if !self.is_current(generation) || !self.is_rolling() {
            return;
        }
        if run_at > self.now() {
            self.defer(account, run_at, generation);
            return;
        }
        // The warm-up was announced, so each way it ends unsent is said.
        let deadline = run_at + SCHEDULE_TIMER_GRACE_MS;
        if let Some(why) = self.drop_reason(&account, generation, deadline) {
            self.say_dropped(&account, &why);
            return;
        }
        let terms = Terms { generation, wait_for_running: true, deadline: Some(deadline) };
        if self.warm_targets(std::slice::from_ref(&account), terms).await {
            return;
        }
        let why = self.drop_reason(&account, generation, deadline);
        self.say_dropped(&account, why.as_deref().unwrap_or("no longer a warm target"));
    }

    /// Why a delayed warm-up cannot go out now, `None` when it can: what a run stands down on, in its order, so that after
    /// one that did the first that applies is the one it stopped on.
    fn drop_reason(&self, account: &AccountRef, generation: u64, deadline: f64) -> Option<String> {
        if self.stopped.get() {
            return Some(STOPPED.into());
        }
        if generation != self.generation.get() {
            return Some(RECONFIGURED.into());
        }
        if self.now() >= deadline {
            return Some(format!("not sent by {}", iso_string(deadline)));
        }
        self.warm_skip_reason(account).map(str::to_string)
    }

    fn say_dropped(&self, account: &AccountRef, why: &str) {
        self.log(format!("[TeamRouter] Keep-warm dropped the delayed warm-up of \"{}\" ({why})", account.name()));
    }

    fn clear_deferred(&self, why: &str) {
        for deferred in self.deferred.take() {
            (deferred.cancel)();
            self.say_dropped(&deferred.account, why);
        }
    }

    // ── One account ──────────────────────────────────────────

    /// Warm one account. `true` when the warm-up was sent or it was recorded why not (a rejected refresh, a failed spawn),
    /// `false` when it stood down, with the status put back as it was.
    async fn warm_account(&self, account: &AccountRef, signal: &AbortSignal, terms: Terms) -> bool {
        let started_at = now_ms();
        let name = account.name();
        let previous = self.account_status.borrow().get(&name).cloned();
        self.account_status.borrow_mut().insert(
            name.clone(),
            Warmed { status: "running", started_at: Some(started_at), ..previous.clone().unwrap_or_default() },
        );
        let record = |error: Option<String>| {
            let finished_at = now_ms();
            let warmed = Warmed {
                status: if error.is_none() { "ok" } else { "error" },
                error,
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                duration_ms: Some(finished_at - started_at),
            };
            self.account_status.borrow_mut().insert(name.clone(), warmed);
            true
        };
        let stand_down = || {
            let mut statuses = self.account_status.borrow_mut();
            match previous.clone() {
                Some(previous) => statuses.insert(name.clone(), previous),
                None => statuses.remove(&name),
            };
            false
        };
        self.manager.ensure_token_fresh(account.index(), false).await;
        if signal.aborted() || !self.may_go_on(terms) {
            return stand_down();
        }
        if account.borrow().status == AccountStatus::Error {
            return record(Some("token refresh rejected; re-login required".into()));
        }
        if self.warm_skip_reason(account).is_some() {
            return stand_down();
        }
        match (self.with.spawn_fn)(self.spawn_spec(account, signal.clone())).await {
            Ok(0) => record(None),
            Ok(code) => record(Some(format!("claude exited {code}"))),
            Err(err) => record(Some(if err.message.is_empty() { err.name.to_string() } else { err.message.clone() })),
        }
    }

    /// The `claude` run for one account.
    ///
    /// The pin is the account's identity with its organization, since one person's accounts share the UUID; the name while
    /// no UUID is known. Not the place in the list, which a removal would hand to another account.
    fn spawn_spec(&self, account: &AccountRef, signal: AbortSignal) -> SpawnSpec {
        let identity = account.with(|a| {
            let stated = |id: &Option<String>| id.clone().filter(|id| !id.is_empty());
            match (stated(&a.account_uuid), stated(&a.org_uuid)) {
                (Some(person), Some(org)) => format!("{person}/{org}"),
                (Some(person), None) => person,
                _ => a.name.clone(),
            }
        });
        let base_url = format!("http://127.0.0.1:{}/tc-acct/{}", self.with.port, encode_pin_component(&identity));
        let api_key = self.with.api_key.clone().filter(|key| !key.is_empty()).unwrap_or_else(|| "tc-warm".into());
        let own = [("ANTHROPIC_BASE_URL", base_url), ("ANTHROPIC_API_KEY", api_key)];
        let mut env = crate::env::all();
        env.retain(|(key, _)| own.iter().all(|(k, _)| key != k));
        env.extend(own.map(|(key, value)| (key.to_string(), value)));
        // Minimal and without a dialogue; the key it is given is what it signs in with, and this proxy replaces it by the
        // pinned account's token.
        let args = ["-p", "--bare", "--model", &self.with.model, "--output-format", "text", &self.with.prompt];
        SpawnSpec {
            command: (self.with.command_fn)(),
            args: args.map(str::to_string).to_vec(),
            env,
            timeout_ms: self.with.timeout_ms,
            signal,
        }
    }

    pub fn get_status(&self) -> Value {
        let time = |at: Option<f64>| at.filter(|at| *at != 0.0).and_then(iso);
        let (scheduled, interval_ms) = (self.is_scheduled(), self.interval_ms.get());
        let mode = if scheduled {
            "reset"
        } else if interval_ms > 0.0 {
            "interval"
        } else {
            "off"
        };
        let mut status = json!({
            "enabled": scheduled || interval_ms > 0.0,
            "mode": mode,
            "intervalSeconds": number(round(interval_ms / 1000.0)),
        });
        // The schedule's own fields, over the ones above where it has them too.
        for (key, value) in self.schedule_status.borrow().iter().filter_map(Value::as_object).flatten() {
            status[key] = value.clone();
        }
        let records = self.account_status.borrow();
        let accounts: Vec<Value> = self
            .manager
            .list()
            .iter()
            .map(|account| {
                let a = account.borrow();
                let last = records.get(&a.name).cloned().unwrap_or_default();
                let shown = if last.status.is_empty() { "never" } else { last.status };
                json!({
                    "name": a.name,
                    "status": if warm_applicable(&a) { shown } else { "not-applicable" },
                    "lastWarmedAt": time(last.finished_at),
                    "startedAt": time(last.started_at),
                    "durationMs": last.duration_ms.map(number),
                    "error": last.error,
                })
            })
            .collect();
        status["running"] = json!(self.running.get());
        status["lastRunStartedAt"] = json!(time(self.last_run_started_at.get()));
        status["lastRunFinishedAt"] = json!(time(self.last_run_finished_at.get()));
        status["nextRunAt"] = json!(time(self.next_run_at.get()));
        status["accounts"] = json!(accounts);
        status
    }
}

#[cfg(test)]
mod tests;
