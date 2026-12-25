//! Holding requests while the exit address is not the pinned one (`src/egress-guard.js`).
//!
//! When a VPN drops, traffic goes on from the machine's own address, and a 403 from an unexpected region makes
//! Claude Code ask for a new sign-in. So the check is made before the request, which is held until the tunnel is
//! back. Without `egress.pin` none of this runs.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use serde_json::Value;

use crate::abort::AbortSignal;
use crate::clock;
use crate::js::{self, truthy};
use crate::transport::fetch::{FetchFn, FetchOptions, fetch};

const DEFAULT_CHECK_URL: &str = "https://api.ipify.org";
const DEFAULT_TTL_MS: f64 = 30_000.0;
const DEFAULT_HOLD_MS: f64 = 120_000.0;
const POLL_MS: f64 = 3_000.0;
const PROBE_TIMEOUT_MS: f64 = 5_000.0;

/// `egress.pin`.
#[derive(Clone, Debug, PartialEq)]
pub enum Pin {
    /// Pin whatever address is seen first.
    Auto,
    List(Vec<String>),
}

impl Pin {
    /// `None` for a falsy value: the feature is off.
    pub fn from_value(value: &Value) -> Option<Self> {
        if !truthy(value) {
            return None;
        }
        Some(match value {
            Value::String(s) if s == "auto" => Self::Auto,
            Value::Array(items) => Self::List(items.iter().map(js::string_of).collect()),
            other => Self::List(vec![js::string_of(other)]),
        })
    }
}

pub struct EgressOptions {
    pub pin: Option<Pin>,
    /// What to ask for the address.
    pub check_url: String,
    pub ttl_ms: f64,
    pub hold_ms: f64,
    pub poll_ms: f64,
    /// `None`: the global `fetch`.
    pub fetch: Option<FetchFn>,
    pub log: Rc<dyn Fn(&str)>,
}

impl Default for EgressOptions {
    fn default() -> Self {
        Self {
            pin: None,
            check_url: DEFAULT_CHECK_URL.into(),
            ttl_ms: DEFAULT_TTL_MS,
            hold_ms: DEFAULT_HOLD_MS,
            poll_ms: POLL_MS,
            fetch: None,
            log: Rc::new(|_| {}),
        }
    }
}

/// The last observed exit address and what it is compared with.
#[derive(Clone, Debug, PartialEq)]
pub struct EgressState {
    pub ok: bool,
    /// `None` when the probe failed.
    pub ip: Option<String>,
    pub expected: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EgressWait {
    pub ok: bool,
    pub ip: Option<String>,
    pub expected: Vec<String>,
    pub waited_ms: f64,
}

/// The probe in flight, joined by concurrent callers.
type Probe = Shared<LocalBoxFuture<'static, Option<String>>>;

struct Inner {
    options: EgressOptions,
    /// The last observed address and when.
    seen: RefCell<Option<String>>,
    checked_at: Cell<f64>,
    /// The address `auto` latched onto.
    auto: RefCell<Option<String>>,
    in_flight: RefCell<Option<Probe>>,
}

#[derive(Clone)]
pub struct EgressGuard(Rc<Inner>);

impl EgressGuard {
    pub fn new(options: EgressOptions) -> Self {
        Self(Rc::new(Inner {
            options,
            seen: RefCell::default(),
            checked_at: Cell::new(0.0),
            auto: RefCell::default(),
            in_flight: RefCell::default(),
        }))
    }

    pub fn enabled(&self) -> bool {
        self.0.options.pin.is_some()
    }

    /// The addresses considered correct, once known.
    pub fn allowed(&self) -> Vec<String> {
        match &self.0.options.pin {
            Some(Pin::Auto) => self.0.auto.borrow().iter().cloned().collect(),
            Some(Pin::List(list)) => list.clone(),
            None => Vec::new(),
        }
    }

    /// The current exit address, cached for the ttl. `None` when the probe fails, which callers read as
    /// unknown, never as wrong: a third party's hiccup must not become an outage here.
    pub async fn current_ip(&self, force: bool) -> Option<String> {
        if !force
            && clock::now_ms() - self.0.checked_at.get() < self.0.options.ttl_ms
            && let Some(ip) = self.0.seen.borrow().clone()
        {
            return Some(ip);
        }
        let running = self.0.in_flight.borrow().clone();
        let probe = running.unwrap_or_else(|| {
            // A task, as a promise: it runs on whether or not a caller waits, and cannot settle before the callers
            // of this turn have joined it.
            let task = tokio::task::spawn_local(self.clone().probe());
            let probe = async move { task.await.ok().flatten() }.boxed_local().shared();
            *self.0.in_flight.borrow_mut() = Some(probe.clone());
            probe
        });
        probe.await
    }

    async fn probe(self) -> Option<String> {
        let ip = self.ask().await;
        if let Some(ip) = &ip {
            *self.0.seen.borrow_mut() = Some(ip.clone());
            self.0.checked_at.set(clock::now_ms());
            // The server starts with the tunnel up, so the first address is the one to hold for.
            if self.0.options.pin == Some(Pin::Auto) && self.0.auto.borrow().is_none() {
                *self.0.auto.borrow_mut() = Some(ip.clone());
                (self.0.options.log)(&format!("[TeamClaude] Egress pinned to {ip}"));
            }
        }
        *self.0.in_flight.borrow_mut() = None;
        ip
    }

    async fn ask(&self) -> Option<String> {
        let url = self.0.options.check_url.clone();
        let options = FetchOptions { signal: Some(AbortSignal::timeout(PROBE_TIMEOUT_MS)), ..FetchOptions::default() };
        let response = match &self.0.options.fetch {
            Some(stub) => stub(url, options).await,
            None => fetch(&url, options).await,
        };
        let text = response.ok()?.text().await.ok()?;
        Some(js::trim(&text).to_string()).filter(|ip| !ip.is_empty())
    }

    /// Whether `ip` is a pinned address; unknown counts as allowed.
    pub fn matches(&self, ip: Option<&str>) -> bool {
        let Some(ip) = ip else { return true };
        let allowed = self.allowed();
        allowed.is_empty() || allowed.iter().any(|a| a == ip)
    }

    pub async fn check(&self, force: bool) -> EgressState {
        let ip = self.current_ip(force).await;
        EgressState { ok: self.matches(ip.as_deref()), ip, expected: self.allowed() }
    }

    /// Block until the address is the pinned one again or the hold budget runs out. `ok: false` means the
    /// request must be refused.
    pub async fn wait_until_pinned(&self, is_aborted: impl Fn() -> bool) -> EgressWait {
        let options = &self.0.options;
        let started = clock::now_ms();
        let done = |state: EgressState, waited_ms| EgressWait {
            ok: state.ok,
            ip: state.ip,
            expected: state.expected,
            waited_ms,
        };
        let mut state = self.check(false).await;
        if state.ok {
            return done(state, 0.0);
        }
        let ip = state.ip.clone().unwrap_or_else(|| "null".into());
        (options.log)(&format!(
            "[TeamClaude] Egress is {ip}, not the pinned {} — holding requests",
            state.expected.join(", ")
        ));
        while clock::now_ms() - started < options.hold_ms && !is_aborted() {
            clock::sleep(options.poll_ms).await;
            state = self.check(true).await;
            if state.ok {
                let waited = clock::now_ms() - started;
                (options.log)(&format!(
                    "[TeamClaude] Egress back on {} after {}s",
                    state.ip.clone().unwrap_or_else(|| "null".into()),
                    js::to_string(js::round(waited / 1000.0))
                ));
                return done(state, waited);
            }
        }
        done(state, clock::now_ms() - started)
    }
}

/// A guard from the config, or `None` when the feature is not configured.
pub fn create_egress_guard(config: &Value, log: Rc<dyn Fn(&str)>) -> Option<EgressGuard> {
    let cfg = &config["egress"];
    let pin = Pin::from_value(&cfg["pin"])?;
    let ms = |name: &str, fallback| {
        let seconds = &cfg[name];
        if seconds.is_null() { fallback } else { js::number_of(seconds) * 1000.0 }
    };
    Some(EgressGuard::new(EgressOptions {
        pin: Some(pin),
        check_url: cfg.get("checkUrl").map_or_else(|| DEFAULT_CHECK_URL.into(), js::string_of),
        ttl_ms: ms("ttlSeconds", DEFAULT_TTL_MS),
        hold_ms: ms("holdSeconds", DEFAULT_HOLD_MS),
        log,
        ..EgressOptions::default()
    }))
}

#[cfg(test)]
mod tests;
