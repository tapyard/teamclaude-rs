//! The token part of a graceful stop, and its order (`src/account-manager.js`, 8895–9027).
//!
//! A rotated token must reach the disk before the process ends, and a grant that is out must come back. Every wait runs
//! against one budget, so that a hung grant or a write that keeps failing ends at the deadline.

use std::future::Future;
use std::rc::Rc;

use futures_util::future::{LocalBoxFuture, join_all};

use super::{AccountManager, AccountRef, RefreshInFlight};
use crate::clock::{self, monotonic_ms};
use crate::config::RetryingWriter;
use crate::console::{self, LineFn};
use crate::console_log;
use crate::safe_text::safe_line;

/// The renewals of the accounts, as the stop sees them.
pub trait TokenGrants {
    /// No new grant starts.
    fn close_refreshes(&self);
    /// Those in flight now.
    fn pending_refreshes(&self) -> Vec<RefreshInFlight>;
    /// The accounts they are of.
    fn refreshing_accounts(&self) -> Vec<AccountRef>;
}

impl TokenGrants for AccountManager {
    fn close_refreshes(&self) {
        AccountManager::close_refreshes(self);
    }
    fn pending_refreshes(&self) -> Vec<RefreshInFlight> {
        AccountManager::pending_refreshes(self)
    }
    fn refreshing_accounts(&self) -> Vec<AccountRef> {
        AccountManager::refreshing_accounts(self)
    }
}

impl AccountManager {
    /// Shutdown: no new grant starts, one already running is still joined.
    pub fn close_refreshes(&self) {
        self.refreshes_closed.set(true);
    }

    /// The grants in flight now.
    pub fn pending_refreshes(&self) -> Vec<RefreshInFlight> {
        self.accounts.borrow().iter().filter_map(|a| a.borrow().refresh_in_flight.clone()).collect()
    }

    /// The accounts with a grant in flight now.
    pub fn refreshing_accounts(&self) -> Vec<AccountRef> {
        self.accounts.borrow().iter().filter(|a| a.borrow().refresh_in_flight.is_some()).cloned().collect()
    }
}

/// The writer of rotated tokens, as the stop sees it.
pub trait TokenFlusher<K> {
    /// Give every pending write one attempt now, for at most `cap_ms`; what is still unsaved.
    fn flush(&self, cap_ms: f64) -> LocalBoxFuture<'_, Vec<K>>;
    fn pending_keys(&self) -> Vec<K>;
}

impl<K: Clone + PartialEq + 'static, V: Clone + 'static> TokenFlusher<K> for RetryingWriter<K, V> {
    fn flush(&self, cap_ms: f64) -> LocalBoxFuture<'_, Vec<K>> {
        Box::pin(RetryingWriter::flush(self, cap_ms))
    }
    fn pending_keys(&self) -> Vec<K> {
        RetryingWriter::pending_keys(self)
    }
}

/// Waits for the requests in flight, for at most this many ms; whether none is left.
pub type WaitForIdle = Rc<dyn Fn(f64) -> LocalBoxFuture<'static, bool>>;

/// What `settle_tokens_for_shutdown` works with.
pub struct TokenSettling<'a, K> {
    pub grants: &'a dyn TokenGrants,
    pub writer: &'a dyn TokenFlusher<K>,
    /// On `clock::monotonic_ms`, which a step of the wall clock does not stretch.
    pub deadline: f64,
    /// How long to let requests finish first, and how that is waited for.
    pub drain: Option<(f64, WaitForIdle)>,
    /// Between two attempts while writes keep failing and nothing else is in flight.
    pub pause_ms: f64,
    pub flush_cap_ms: f64,
    pub log: LineFn,
    /// Told the moment the drain ends, so that what it reports is the state then.
    pub on_drained: Option<Box<dyn Fn(bool) + 'a>>,
}

impl<'a, K> TokenSettling<'a, K> {
    /// Without a drain; set the other fields on the result.
    pub fn new(grants: &'a dyn TokenGrants, writer: &'a dyn TokenFlusher<K>, deadline: f64) -> Self {
        let log: LineFn = Rc::new(|line| console::error(line));
        Self { grants, writer, deadline, drain: None, pause_ms: 1_000.0, flush_cap_ms: 5_000.0, log, on_drained: None }
    }
}

/// How the stop went.
#[derive(Clone, Debug, PartialEq)]
pub struct Settlement<K> {
    /// Whether the drain ended with nothing in flight; `None` without one.
    pub idle: Option<bool>,
    /// The writes that never landed.
    pub unsaved: Vec<K>,
    /// The accounts whose grant was still running, each already reported.
    pub granting: Vec<AccountRef>,
}

fn remaining(deadline: f64) -> f64 {
    (deadline - monotonic_ms()).max(0.0)
}

/// `Promise.race([work, sleep(ms)])`; no time left still polls the work once.
async fn within<F: Future>(ms: f64, work: F) -> Option<F::Output> {
    clock::with_timeout(ms, work).await
}

/// After admissions are closed: wait for the drain, stop new grants, then until the deadline join every grant in flight
/// and give every pending token write an attempt, again and again until nothing is left.
pub async fn settle_tokens_for_shutdown<K>(settling: TokenSettling<'_, K>) -> Settlement<K> {
    let TokenSettling { grants, writer, deadline, drain, pause_ms, flush_cap_ms, log, on_drained } = settling;
    let mut idle = None;
    if let Some((drain_ms, wait_for_idle)) = drain {
        let ms = drain_ms.min(remaining(deadline));
        let drained = within(ms, wait_for_idle(ms)).await == Some(true);
        idle = Some(drained);
        if let Some(tell) = on_drained {
            tell(drained);
        }
    }
    grants.close_refreshes();
    while remaining(deadline) > 0.0 {
        let running = grants.pending_refreshes();
        if !running.is_empty() {
            within(remaining(deadline), join_all(running)).await;
        }
        if remaining(deadline) <= 0.0 {
            break;
        }
        let left = writer.flush(flush_cap_ms.min(remaining(deadline))).await;
        if grants.pending_refreshes().is_empty() {
            if left.is_empty() {
                break;
            }
            clock::sleep(pause_ms.min(remaining(deadline))).await;
        }
    }
    let granting = grants.refreshing_accounts();
    // It may have rotated the token upstream already: its answer dies with the process, and the file keeps the old one.
    for account in &granting {
        log(&format!(
            "[TeamClaude] ERROR: the token renewal for \"{}\" (its grant or its save) was still in progress when the shutdown budget ran out; its rotation may be lost. If the account cannot renew after the restart, run: teamclaude login",
            safe_line(&account.name(), 64)
        ));
    }
    Settlement { idle, unsaved: writer.pending_keys(), granting }
}

type Step = Rc<dyn Fn() -> LocalBoxFuture<'static, ()>>;

/// The server's own part in its stop.
pub struct ShutdownHooks {
    /// Take no more work. Called before anything is awaited, so that a reverse proxy cannot hand over new requests while
    /// the saves run.
    pub close_admissions: Rc<dyn Fn()>,
    pub cut_connections: Rc<dyn Fn()>,
    pub persist_quota: Step,
    pub stop_services: Step,
    pub close_stores: Rc<dyn Fn()>,
    pub wait_for_idle: WaitForIdle,
    /// Requests in flight now, for the line that a drain ran out.
    pub in_flight: Rc<dyn Fn() -> usize>,
}

/// What `graceful_stop` works with.
pub struct GracefulStop<'a, K> {
    /// `None` for no drain: the connections still open are cut.
    pub drain_seconds: Option<f64>,
    /// For the tokens, after the drain.
    pub barrier_seconds: f64,
    pub hooks: ShutdownHooks,
    pub grants: &'a dyn TokenGrants,
    pub writer: &'a dyn TokenFlusher<K>,
    pub log: LineFn,
    pub info: LineFn,
}

impl<'a, K> GracefulStop<'a, K> {
    pub fn new(
        drain_seconds: Option<f64>,
        hooks: ShutdownHooks,
        grants: &'a dyn TokenGrants,
        writer: &'a dyn TokenFlusher<K>,
    ) -> Self {
        Self {
            drain_seconds,
            barrier_seconds: 30.0,
            hooks,
            grants,
            writer,
            log: Rc::new(|line| console::error(line)),
            info: Rc::new(|line| console_log!("{line}")),
        }
    }
}

/// The order and the budget of a graceful stop, one deadline for all of it:
///
/// 1. admissions close;
/// 2. the quota state is saved (5 s at most) and pending token writes get an attempt;
/// 3. without a drain the open connections are cut, after the save, so that it records the requests that ran;
/// 4. the drain, counted from step 1, so that the saves spend it and do not push it later, and then the token barrier;
/// 5. a last quota save and the services, at least a second each even with the budget spent, the stores, and a last
///    attempt for the tokens.
pub async fn graceful_stop<K>(stop: GracefulStop<'_, K>) -> Settlement<K> {
    let GracefulStop { drain_seconds, barrier_seconds, hooks, grants, writer, log, info } = stop;
    let closed_at = monotonic_ms();
    let deadline = closed_at + (drain_seconds.unwrap_or(0.0) + barrier_seconds) * 1000.0;
    (hooks.close_admissions)();
    within(remaining(deadline).min(5_000.0), (hooks.persist_quota)()).await;
    writer.flush(remaining(deadline).min(5_000.0)).await;
    if drain_seconds.is_none() {
        (hooks.cut_connections)();
    }
    let mut settling = TokenSettling::new(grants, writer, deadline);
    settling.drain = drain_seconds.map(|seconds| {
        let left = (seconds * 1000.0 - (monotonic_ms() - closed_at)).max(0.0);
        (left, hooks.wait_for_idle.clone())
    });
    settling.log = log;
    let in_flight = hooks.in_flight.clone();
    settling.on_drained = Some(Box::new(move |idle| {
        if !idle {
            info(&format!(
                "[TeamClaude] Drain deadline reached with {} request(s) still in flight; going on with the shutdown",
                in_flight()
            ));
        }
    }));
    let settled = settle_tokens_for_shutdown(settling).await;
    within(remaining(deadline).max(1_000.0), (hooks.persist_quota)()).await;
    within(remaining(deadline).max(1_000.0), (hooks.stop_services)()).await;
    (hooks.close_stores)();
    let unsaved = writer.flush(remaining(deadline).clamp(1_000.0, 5_000.0)).await;
    Settlement { unsaved, ..settled }
}
