//! A watchdog for a wedged event loop, which no health endpoint can report (`src/event-loop-monitor.js`): a
//! timer that fires late leaves one bounded warning in the log, without request content.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

use crate::clock;
use crate::js;
use crate::js::value::number;

const DEFAULT_INTERVAL_MS: f64 = 1_000.0;
const DEFAULT_WARN_LAG_MS: f64 = 500.0;
const DEFAULT_WARN_COOLDOWN_MS: f64 = 30_000.0;

/// `setInterval`: run the callback every `ms`; what comes back cancels it.
pub type Schedule = Box<dyn FnOnce(f64, Box<dyn FnMut()>) -> Box<dyn FnOnce()>>;

pub struct MonitorOptions {
    pub interval_ms: f64,
    pub warn_lag_ms: f64,
    pub warn_cooldown_ms: f64,
    /// `performance.now()`.
    pub now: Rc<dyn Fn() -> f64>,
    pub schedule: Schedule,
    pub log: Rc<dyn Fn(&str)>,
}

impl Default for MonitorOptions {
    fn default() -> Self {
        Self {
            interval_ms: DEFAULT_INTERVAL_MS,
            warn_lag_ms: DEFAULT_WARN_LAG_MS,
            warn_cooldown_ms: DEFAULT_WARN_COOLDOWN_MS,
            now: Rc::new(clock::monotonic_ms),
            schedule: Box::new(|ms, f| {
                let timer = clock::set_interval(ms, f);
                Box::new(move || timer.clear())
            }),
            log: Rc::new(|message| crate::console::error(message)),
        }
    }
}

#[derive(Default)]
struct Lag {
    expected_at: f64,
    last_lag_ms: f64,
    max_lag_ms: f64,
    stall_count: u64,
    last_stall_at: Option<String>,
    last_warning_clock: Option<f64>,
}

pub struct EventLoopMonitor {
    lag: Rc<RefCell<Lag>>,
    warn_lag_ms: f64,
    cancel: RefCell<Option<Box<dyn FnOnce()>>>,
}

impl EventLoopMonitor {
    pub fn status(&self) -> Value {
        let lag = self.lag.borrow();
        json!({
            "lastLagMs": number(lag.last_lag_ms),
            "maxLagMs": number(lag.max_lag_ms),
            "stallCount": lag.stall_count,
            "lastStallAt": lag.last_stall_at,
            "warnLagMs": number(self.warn_lag_ms),
        })
    }

    pub fn stop(&self) {
        if let Some(cancel) = self.cancel.borrow_mut().take() {
            cancel();
        }
    }
}

pub fn start_event_loop_monitor(options: MonitorOptions) -> EventLoopMonitor {
    let MonitorOptions { interval_ms, warn_lag_ms, warn_cooldown_ms, now, schedule, log } = options;
    let lag = Rc::new(RefCell::new(Lag { expected_at: now() + interval_ms, ..Lag::default() }));
    let state = lag.clone();
    let tick = move || {
        let current = now();
        let warning = {
            let mut s = state.borrow_mut();
            let late = (current - s.expected_at).max(0.0);
            s.expected_at = current + interval_ms;
            s.last_lag_ms = js::round(late);
            s.max_lag_ms = s.max_lag_ms.max(s.last_lag_ms);
            if late < warn_lag_ms {
                return;
            }
            s.stall_count += 1;
            s.last_stall_at = Some(js::date::iso_string(clock::now_ms()));
            if s.last_warning_clock.is_some_and(|last| current - last < warn_cooldown_ms) {
                return;
            }
            s.last_warning_clock = Some(current);
            format!(
                "[TeamRouter] Event loop stalled: lag={}ms (threshold={}ms, stalls={})",
                js::to_string(s.last_lag_ms),
                js::to_string(warn_lag_ms),
                s.stall_count
            )
        };
        log(&warning);
    };
    let cancel = schedule(interval_ms, Box::new(tick));
    EventLoopMonitor { lag, warn_lag_ms, cancel: RefCell::new(Some(cancel)) }
}

#[cfg(test)]
mod tests;
