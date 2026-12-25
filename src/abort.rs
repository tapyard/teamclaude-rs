//! `AbortController` and `AbortSignal`.
//!
//! Dropping a future is Rust's own way to cancel it. A signal is for the places where the sample passes one
//! along: several waits share it, and the reason decides what the caller does next.

use std::cell::RefCell;
use std::rc::Rc;

use tokio::sync::Notify;

use crate::clock;
use crate::error::Error;

#[derive(Default)]
struct State {
    reason: RefCell<Option<Error>>,
    notify: Notify,
}

/// The listening half; clones share one state.
#[derive(Clone, Default)]
pub struct AbortSignal(Rc<State>);

/// The aborting half.
#[derive(Clone, Default)]
pub struct AbortController {
    signal: AbortSignal,
}

impl AbortController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn signal(&self) -> AbortSignal {
        self.signal.clone()
    }

    /// `controller.abort()`.
    pub fn abort(&self) {
        self.abort_with(Error::abort());
    }

    /// `controller.abort(reason)`; only the first call counts.
    pub fn abort_with(&self, reason: Error) {
        self.signal.fire(reason);
    }
}

impl AbortSignal {
    /// `AbortSignal.abort()`.
    pub fn already_aborted() -> Self {
        let signal = Self::default();
        signal.fire(Error::abort());
        signal
    }

    /// `AbortSignal.timeout(ms)`.
    pub fn timeout(ms: f64) -> Self {
        let signal = Self::default();
        let fired = signal.clone();
        clock::set_timeout(ms, move || fired.fire(Error::timeout()));
        signal
    }

    fn fire(&self, reason: Error) {
        let mut slot = self.0.reason.borrow_mut();
        if slot.is_none() {
            *slot = Some(reason);
            drop(slot);
            self.0.notify.notify_waiters();
        }
    }

    pub fn aborted(&self) -> bool {
        self.0.reason.borrow().is_some()
    }

    pub fn reason(&self) -> Option<Error> {
        self.0.reason.borrow().clone()
    }

    /// Resolves with the reason once aborted, at once when it already is.
    pub async fn wait(&self) -> Error {
        loop {
            // Registered before the check, so an abort in between is not missed.
            let notified = self.0.notify.notified();
            if let Some(reason) = self.reason() {
                return reason;
            }
            notified.await;
        }
    }
}

/// Wait for the signal, or for ever when there is none; an arm for `select!`.
pub async fn aborted(signal: Option<&AbortSignal>) -> Error {
    match signal {
        Some(signal) => signal.wait().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn waiters_wake_with_the_first_reason() {
        let controller = AbortController::new();
        let signal = controller.signal();
        let waiting = tokio::task::spawn_local({
            let signal = signal.clone();
            async move { signal.wait().await }
        });
        tokio::task::yield_now().await;
        controller.abort_with(Error::coded("GONE", "left"));
        controller.abort();
        assert_eq!(waiting.await.unwrap().code(), Some("GONE"));
        assert!(signal.aborted());

        let timeout = AbortSignal::timeout(50.0);
        assert!(!timeout.aborted());
        assert_eq!(timeout.wait().await.name, "TimeoutError");
        assert_eq!(AbortSignal::already_aborted().wait().await.name, "AbortError");
    }
}
