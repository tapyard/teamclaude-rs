//! Time: `Date.now()`, `performance.now()`, `setTimeout` and `setInterval`.
//!
//! Tests set the wall clock per thread. `freeze` keeps it at one instant until it is moved; `follow_tokio` ties
//! it to tokio's clock, so that a test with paused time sees both advance together.

use std::cell::Cell;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::task::AbortHandle;
use tokio::time::Instant;

/// The longest delay a JS timer keeps; the sample caps its own settings at it.
pub const MAX_TIMER_MS: f64 = 2_147_483_647.0;

#[derive(Clone, Copy)]
enum Source {
    System,
    Frozen(f64),
    Tokio { base: f64, from: Instant },
}

thread_local! {
    static SOURCE: Cell<Source> = const { Cell::new(Source::System) };
    static STARTED: Instant = Instant::now();
}

/// `Date.now()`: whole milliseconds since the epoch.
pub fn now_ms() -> f64 {
    match SOURCE.get() {
        Source::System => SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| (d.as_millis() as u64) as f64),
        Source::Frozen(ms) => ms,
        Source::Tokio { base, from } => base + (Instant::now() - from).as_millis() as f64,
    }
}

/// `performance.now()`: milliseconds since an arbitrary start, never stepping back.
pub fn monotonic_ms() -> f64 {
    STARTED.with(|start| Instant::now().saturating_duration_since(*start).as_secs_f64() * 1000.0)
}

/// Keep `now_ms` at `ms` on this thread until the guard is dropped.
#[must_use = "the clock is restored when the guard is dropped"]
pub fn freeze(ms: f64) -> ClockGuard {
    ClockGuard { previous: SOURCE.replace(Source::Frozen(ms)) }
}

/// Make `now_ms` start at `ms` and then follow tokio's clock, paused or not.
#[must_use = "the clock is restored when the guard is dropped"]
pub fn follow_tokio(ms: f64) -> ClockGuard {
    ClockGuard { previous: SOURCE.replace(Source::Tokio { base: ms, from: Instant::now() }) }
}

/// Restores the clock `freeze` or `follow_tokio` replaced.
pub struct ClockGuard {
    previous: Source,
}

impl ClockGuard {
    /// Move the clock to `ms`.
    pub fn set(&self, ms: f64) {
        SOURCE.set(match SOURCE.get() {
            Source::Tokio { .. } => Source::Tokio { base: ms, from: Instant::now() },
            _ => Source::Frozen(ms),
        });
    }

    /// Move the clock by `ms`.
    pub fn advance(&self, ms: f64) {
        self.set(now_ms() + ms);
    }
}

impl Drop for ClockGuard {
    fn drop(&mut self) {
        SOURCE.set(self.previous);
    }
}

/// A timer delay in ms as Node takes it: anything below 1, NaN or past the 32-bit range becomes 1.
pub fn duration(ms: f64) -> Duration {
    let ms = if (1.0..=MAX_TIMER_MS).contains(&ms) { ms.trunc() } else { 1.0 };
    Duration::from_millis(ms as u64)
}

/// `await new Promise(resolve => setTimeout(resolve, ms))`.
pub async fn sleep(ms: f64) {
    tokio::time::sleep(duration(ms)).await;
}

/// Run a future for at most `ms`; `None` when the time ran out (the future is dropped then).
pub async fn with_timeout<F: Future>(ms: f64, future: F) -> Option<F::Output> {
    tokio::time::timeout(duration(ms), future).await.ok()
}

/// A pending `setTimeout` or `setInterval`. Like the JS handle it keeps running when dropped; `clear` stops it.
#[derive(Clone, Debug)]
pub struct Timer(AbortHandle);

impl Timer {
    /// `clearTimeout` / `clearInterval`. A callback that is running finishes its synchronous part.
    pub fn clear(&self) {
        self.0.abort();
    }
}

/// `setTimeout(f, ms)`.
pub fn set_timeout(ms: f64, f: impl FnOnce() + 'static) -> Timer {
    let delay = tokio::time::sleep(duration(ms));
    Timer(
        tokio::task::spawn_local(async move {
            delay.await;
            f();
        })
        .abort_handle(),
    )
}

/// `setInterval(f, ms)`: first call after `ms`, and calls missed while the loop was busy are not made up.
pub fn set_interval(ms: f64, mut f: impl FnMut() + 'static) -> Timer {
    let period = duration(ms);
    let mut ticks = tokio::time::interval_at(Instant::now() + period, period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    Timer(
        tokio::task::spawn_local(async move {
            loop {
                ticks.tick().await;
                f();
            }
        })
        .abort_handle(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn the_wall_clock_can_be_frozen_and_moved() {
        {
            let clock = freeze(1000.0);
            assert_eq!(now_ms(), 1000.0);
            clock.advance(500.0);
            assert_eq!(now_ms(), 1500.0);
        }
        assert!(now_ms() > 1.7e12);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn timers_and_the_wall_clock_follow_paused_time() {
        let _clock = follow_tokio(5000.0);
        let fired = Rc::new(Cell::new(0));
        let count = fired.clone();
        let interval = set_interval(100.0, move || count.set(count.get() + 1));
        let once = fired.clone();
        let cancelled = set_timeout(50.0, move || once.set(100));
        cancelled.clear();
        sleep(350.0).await;
        assert_eq!((fired.get(), now_ms()), (3, 5350.0));
        interval.clear();
        sleep(1000.0).await;
        assert_eq!(fired.get(), 3);
    }

    #[test]
    fn delays_out_of_range_become_one_ms() {
        for ms in [0.0, -5.0, f64::NAN, MAX_TIMER_MS + 1.0, f64::INFINITY] {
            assert_eq!(duration(ms), Duration::from_millis(1));
        }
        assert_eq!(duration(2.9), Duration::from_millis(2));
    }
}
