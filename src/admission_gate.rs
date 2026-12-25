//! A FIFO semaphore with a bounded queue and a bounded wait (`src/admission-gate.js`).
//!
//! `enter` yields `true` once the caller holds a permit and `false` when it never will: the queue was full, its
//! deadline passed, or its signal aborted. A waiter that gives up, or whose future is dropped, leaves the queue
//! at once. Every admitted caller calls `leave` exactly once; `leave` hands the permit to the oldest waiter.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use futures_util::future::LocalBoxFuture;
use tokio::sync::oneshot;

use crate::abort::{AbortSignal, aborted};
use crate::clock::{self, MAX_TIMER_MS};
use crate::js;

pub const DEFAULT_MAX_QUEUE: usize = 64;
pub const DEFAULT_QUEUE_TIMEOUT_MS: f64 = 5_000.0;

pub struct AdmissionGate {
    pub limit: usize,
    pub max_queue: usize,
    pub active: Cell<usize>,
    queue: RefCell<VecDeque<(u64, oneshot::Sender<bool>)>>,
    next_id: Cell<u64>,
}

/// `gate.status()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub active: usize,
    pub queued: usize,
    pub limit: usize,
    pub max_queue: usize,
}

impl AdmissionGate {
    /// `limit` and `max_queue` as the sample takes them: a value that cannot be used falls back (1 and
    /// `DEFAULT_MAX_QUEUE`).
    pub fn new(limit: f64, max_queue: f64) -> Rc<Self> {
        let max_queue =
            if js::is_safe_integer(max_queue) && max_queue >= 0.0 { max_queue as usize } else { DEFAULT_MAX_QUEUE };
        Rc::new(Self {
            limit: positive_int(limit, 1.0) as usize,
            max_queue,
            active: Cell::new(0),
            queue: RefCell::default(),
            next_id: Cell::new(0),
        })
    }

    pub fn queued(&self) -> usize {
        self.queue.borrow().len()
    }

    /// Ask for a permit. The place in the queue is taken by the call itself, not by the first poll.
    pub fn enter(self: &Rc<Self>, signal: Option<&AbortSignal>, timeout_ms: f64) -> Enter {
        let settled = |admitted| Enter { gate: self.clone(), state: EnterState::Settled(admitted) };
        if signal.is_some_and(AbortSignal::aborted) {
            return settled(false);
        }
        if self.active.get() < self.limit {
            self.active.set(self.active.get() + 1);
            return settled(true);
        }
        if self.queued() >= self.max_queue {
            return settled(false);
        }
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let (tx, admitted) = oneshot::channel();
        self.queue.borrow_mut().push_back((id, tx));
        let deadline = tokio::time::sleep(clock::duration(positive_int(timeout_ms, DEFAULT_QUEUE_TIMEOUT_MS)));
        let signal = signal.cloned();
        let gave_up = Box::pin(async move {
            tokio::select! {
                () = deadline => {}
                _ = aborted(signal.as_ref()) => {}
            }
        });
        Enter { gate: self.clone(), state: EnterState::Waiting { id, admitted, gave_up } }
    }

    /// Give a permit back.
    pub fn leave(&self) {
        loop {
            let next = self.queue.borrow_mut().pop_front();
            let Some((_, waiter)) = next else {
                self.active.set(self.active.get().saturating_sub(1));
                return;
            };
            // The permit moves on and `active` stays; a waiter that is gone passes it to the one behind.
            if waiter.send(true).is_ok() {
                return;
            }
        }
    }

    pub fn status(&self) -> Status {
        Status { active: self.active.get(), queued: self.queued(), limit: self.limit, max_queue: self.max_queue }
    }
}

enum EnterState {
    Settled(bool),
    Waiting { id: u64, admitted: oneshot::Receiver<bool>, gave_up: LocalBoxFuture<'static, ()> },
    Done,
}

/// The pending answer of `AdmissionGate::enter`. Dropped before it was awaited to the end, it gives back
/// whatever it holds: its place in the queue or its permit.
pub struct Enter {
    gate: Rc<AdmissionGate>,
    state: EnterState,
}

impl Future for Enter {
    type Output = bool;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<bool> {
        let answer = match &mut self.state {
            EnterState::Settled(admitted) => *admitted,
            EnterState::Waiting { id, admitted, gave_up } => {
                if let Poll::Ready(sent) = Pin::new(admitted).poll(cx) {
                    sent.unwrap_or(false)
                } else if gave_up.as_mut().poll(cx).is_ready() {
                    let id = *id;
                    self.gate.queue.borrow_mut().retain(|(waiter, _)| *waiter != id);
                    false
                } else {
                    return Poll::Pending;
                }
            }
            EnterState::Done => false,
        };
        self.state = EnterState::Done;
        Poll::Ready(answer)
    }
}

impl Drop for Enter {
    fn drop(&mut self) {
        match &mut self.state {
            EnterState::Settled(true) => self.gate.leave(),
            EnterState::Waiting { id, admitted, .. } => {
                if admitted.try_recv() == Ok(true) {
                    self.gate.leave();
                } else {
                    let id = *id;
                    self.gate.queue.borrow_mut().retain(|(waiter, _)| *waiter != id);
                }
            }
            EnterState::Settled(false) | EnterState::Done => {}
        }
    }
}

fn positive_int(n: f64, fallback: f64) -> f64 {
    if js::is_safe_integer(n) && n > 0.0 && n <= MAX_TIMER_MS { n } else { fallback }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abort::AbortController;

    fn status(active: usize, queued: usize, limit: usize, max_queue: usize) -> Status {
        Status { active, queued, limit, max_queue }
    }

    // js: admission-gate.test.js:6
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn bounds_active_work_queues_fifo_and_rejects_overflow() {
        let gate = AdmissionGate::new(2.0, 2.0);
        let enter = || gate.enter(None, DEFAULT_QUEUE_TIMEOUT_MS);
        assert!(enter().await);
        assert!(enter().await);
        let third = enter();
        let fourth = enter();
        assert!(!enter().await);
        assert_eq!(gate.status(), status(2, 2, 2, 2));

        gate.leave();
        assert!(third.await);
        assert_eq!(gate.status(), status(2, 1, 2, 2));
        gate.leave();
        assert!(fourth.await);
        gate.leave();
        gate.leave();
        assert_eq!(gate.active.get(), 0);
    }

    // js: admission-gate.test.js:25
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn queued_cancellation_removes_the_waiter_without_stealing_a_permit() {
        let gate = AdmissionGate::new(1.0, 1.0);
        assert!(gate.enter(None, DEFAULT_QUEUE_TIMEOUT_MS).await);
        let controller = AbortController::new();
        let waiting = gate.enter(Some(&controller.signal()), DEFAULT_QUEUE_TIMEOUT_MS);
        controller.abort();
        let started = tokio::time::Instant::now();
        assert!(!waiting.await);
        assert_eq!(started.elapsed().as_millis(), 0, "left at the abort, not at its deadline");
        assert_eq!(gate.status(), status(1, 0, 1, 1));
        let next = gate.enter(None, DEFAULT_QUEUE_TIMEOUT_MS);
        gate.leave();
        assert!(next.await);
        gate.leave();
        assert_eq!(gate.status().active, 0);
    }

    // js: admission-gate.test.js:41
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn queue_deadline_removes_only_its_own_waiter_and_allows_recovery() {
        let gate = AdmissionGate::new(1.0, 2.0);
        assert!(gate.enter(None, DEFAULT_QUEUE_TIMEOUT_MS).await);
        let expired = gate.enter(None, 20.0);
        let next = gate.enter(None, 1000.0);
        assert!(!expired.await);
        assert_eq!(gate.status().queued, 1);
        gate.leave();
        assert!(next.await);
        gate.leave();
        assert_eq!(gate.status().active, 0);
    }

    // js: admission-gate.test.js:54
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn an_already_cancelled_entry_never_acquires_and_a_zero_queue_rejects() {
        let gate = AdmissionGate::new(1.0, 0.0);
        assert!(!gate.enter(Some(&AbortSignal::already_aborted()), DEFAULT_QUEUE_TIMEOUT_MS).await);
        assert_eq!(gate.active.get(), 0);
        assert!(gate.enter(None, DEFAULT_QUEUE_TIMEOUT_MS).await);
        assert!(!gate.enter(None, DEFAULT_QUEUE_TIMEOUT_MS).await);
        gate.leave();
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn a_dropped_entry_gives_back_its_place_or_its_permit() {
        let gate = AdmissionGate::new(1.0, 4.0);
        drop(gate.enter(None, 1000.0));
        assert_eq!(gate.active.get(), 0, "a permit nobody awaited");
        assert!(gate.enter(None, 1000.0).await);
        let dropped = gate.enter(None, 1000.0);
        let granted = gate.enter(None, 1000.0);
        let last = gate.enter(None, 1000.0);
        drop(dropped);
        gate.leave();
        drop(granted);
        assert!(last.await, "the permit went past the two that left");
        gate.leave();
        assert_eq!(gate.status(), status(0, 0, 1, 4));
    }
}
