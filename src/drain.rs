//! Graceful drain (`src/drain.js`): the state behind `POST /teamclaude/drain` and the opt-in wait on SIGTERM
//! (`proxy.drainTimeoutSeconds`).
//!
//! A draining proxy refuses new requests with a 503 and leaves those in flight alone. Counted is every request
//! the forwarding listener admits, MITM ones included; blind tunnels, the WebSocket relay and absolute-form
//! relays are neither counted nor refused.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::clock::{self, now_ms};
use crate::js::{self, date::iso_string};

/// The `Retry-After` of a refused request.
pub const DRAIN_RETRY_AFTER_SECONDS: u32 = 5;

#[derive(Default)]
struct State {
    draining: Cell<bool>,
    since: RefCell<Option<String>>,
    in_flight: Cell<usize>,
    idle: Notify,
}

/// Clones share the state.
#[derive(Clone, Default)]
pub struct DrainState(Rc<State>);

/// `drain.status()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrainStatus {
    pub draining: bool,
    /// When the drain began, ISO 8601.
    pub since: Option<String>,
    pub in_flight: usize,
}

impl DrainStatus {
    pub fn to_json(&self) -> Value {
        json!({"draining": self.draining, "since": self.since, "inFlight": self.in_flight})
    }
}

/// A counted request; uncounted when dropped.
pub struct InFlight(Rc<State>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.set(self.0.in_flight.get().saturating_sub(1));
        if self.0.in_flight.get() == 0 {
            self.0.idle.notify_waiters();
        }
    }
}

impl DrainState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_draining(&self) -> bool {
        self.0.draining.get()
    }

    /// A second start keeps the first moment.
    pub fn start(&self) {
        if !self.0.draining.replace(true) {
            self.0.since.replace(Some(iso_string(now_ms())));
        }
    }

    pub fn stop(&self) {
        self.0.draining.set(false);
        self.0.since.replace(None);
    }

    pub fn status(&self) -> DrainStatus {
        DrainStatus {
            draining: self.0.draining.get(),
            since: self.0.since.borrow().clone(),
            in_flight: self.0.in_flight.get(),
        }
    }

    /// Count a request until the returned guard is dropped.
    pub fn enter(&self) -> InFlight {
        self.0.in_flight.set(self.0.in_flight.get() + 1);
        InFlight(self.0.clone())
    }

    /// `true` once nothing is in flight, `false` when `timeout_ms` passes first; infinity is no deadline.
    pub async fn wait_for_idle(&self, timeout_ms: f64) -> bool {
        let idle = async {
            loop {
                let changed = self.0.idle.notified();
                if self.0.in_flight.get() == 0 {
                    return;
                }
                changed.await;
            }
        };
        if timeout_ms.is_finite() {
            clock::with_timeout(timeout_ms, idle).await.is_some()
        } else {
            idle.await;
            true
        }
    }
}

/// The drain window in seconds, or `None` when graceful shutdown is off: only a positive finite number, quoted or
/// not, turns it on.
pub fn resolve_drain_timeout_seconds(config: &Value) -> Option<f64> {
    let seconds = match &config["proxy"]["drainTimeoutSeconds"] {
        Value::String(s) if !js::trim(s).is_empty() => js::parse_number(s),
        value => value.as_f64()?,
    };
    (seconds.is_finite() && seconds > 0.0).then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    // js: drain-state.test.js:9
    #[test]
    fn a_new_state_admits_everything() {
        assert_eq!(DrainState::new().status(), DrainStatus { draining: false, since: None, in_flight: 0 });
        assert_eq!(
            js::stringify(&DrainState::new().status().to_json()),
            r#"{"draining":false,"since":null,"inFlight":0}"#
        );
    }

    // js: drain-state.test.js:13
    #[test]
    fn start_and_stop_flip_the_flag_and_since_is_the_first_moment() {
        let clock = clock::freeze(1000.0);
        let drain = DrainState::new();
        drain.start();
        assert!(drain.is_draining());
        assert_eq!(drain.status().since.as_deref(), Some("1970-01-01T00:00:01.000Z"));
        clock.advance(5000.0);
        drain.start();
        assert_eq!(drain.status().since.as_deref(), Some("1970-01-01T00:00:01.000Z"));
        drain.stop();
        assert_eq!(drain.status(), DrainStatus { draining: false, since: None, in_flight: 0 });
    }

    // js: drain-state.test.js:25
    #[test]
    fn enter_counts_and_the_guard_uncounts() {
        // A second release of one request, which the sample guards against, cannot be written here.
        let drain = DrainState::new();
        let a = drain.enter();
        let b = drain.enter();
        assert_eq!(drain.status().in_flight, 2);
        drop(a);
        assert_eq!(drain.status().in_flight, 1);
        drop(b);
        assert_eq!(drain.status().in_flight, 0);
    }

    // js: drain-state.test.js:37
    // js: drain-state.test.js:41
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn wait_for_idle_resolves_at_once_or_with_the_last_request() {
        let drain = DrainState::new();
        assert!(drain.wait_for_idle(f64::INFINITY).await);
        let requests = (drain.enter(), drain.enter());
        let waiting = drain.clone();
        let idle = tokio::task::spawn_local(async move { waiting.wait_for_idle(f64::INFINITY).await });
        tokio::task::yield_now().await;
        drop(requests);
        assert!(idle.await.unwrap());
    }

    // js: drain-state.test.js:51
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn wait_for_idle_gives_up_at_its_deadline() {
        let drain = DrainState::new();
        let _request = drain.enter();
        let started = tokio::time::Instant::now();
        assert!(!drain.wait_for_idle(30_000.0).await);
        assert_eq!(started.elapsed().as_millis(), 30_000);
    }

    // js: drain-state.test.js:65
    #[test]
    fn only_a_positive_number_turns_the_drain_on() {
        let resolve = |raw: Value| resolve_drain_timeout_seconds(&json!({"proxy": {"drainTimeoutSeconds": raw}}));
        assert_eq!(resolve(json!(30)), Some(30.0));
        assert_eq!(resolve(json!("45")), Some(45.0));
        assert_eq!(resolve(json!(2.5)), Some(2.5));
        for raw in [
            json!(null),
            json!(0),
            json!("0"),
            json!(-1),
            json!(""),
            json!("  "),
            json!("soon"),
            json!("Infinity"),
            json!(true),
            json!([30]),
            json!({}),
        ] {
            assert_eq!(resolve(raw.clone()), None, "{raw}");
        }
        assert_eq!(resolve_drain_timeout_seconds(&json!({})), None);
        assert_eq!(resolve_drain_timeout_seconds(&Value::Null), None);
    }
}
