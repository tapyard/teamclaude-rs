//! The pool of accounts (`src/account-manager.js`): who serves the next request, and everything that decision
//! rests on.
//!
//! One `AccountManager` per process, shared as `Rc`. Its methods take `&self`; each field is a `Cell` or `RefCell`
//! of its own, so that callbacks may call back into the manager. Methods that wait take `self: &Rc<Self>`.
//! The parts are `impl` blocks in the files below, which name their line ranges in the sample.

mod account;
mod activity;
mod adaptive;
mod availability;
mod draining;
mod expiry;
mod fallback;
mod forecasts;
mod holds;
mod persist;
mod ramp;
mod readings;
mod reset_switch;
mod routes;
pub mod select;
mod sessions;
mod shutdown;
mod status;
mod sweep;
mod thresholds;
mod tokens;

#[cfg(test)]
pub(crate) mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use indexmap::{IndexMap, IndexSet};
use serde_json::Value;

pub use account::*;
pub use availability::{AvailabilityQuery, Eligibility};
pub use draining::Released;
pub use expiry::ObservedGeneration;
pub use fallback::{FallbackEpisode, FallbackTier};
pub use holds::{CREDENTIAL_REJECTED_COOLDOWNS_SECONDS, EntitlementRefusal, family_refusal_hold_seconds};
pub use ramp::{RAMP_DEFAULTS, StormRamp, storm_ramp_settings};
pub use reset_switch::PoolReading;
pub use routes::Route;
pub use select::{AdvisorNarrowing, Selection, SelectionRequest};
pub use sessions::{SessionAccount, SessionAdvice, SessionCost, ShownAccount};
pub use shutdown::{
    GracefulStop, Settlement, ShutdownHooks, TokenFlusher, TokenGrants, TokenSettling, WaitForIdle, graceful_stop,
    settle_tokens_for_shutdown,
};
pub(crate) use status::quota_view;
pub use thresholds::CapQuery;
pub use tokens::{Refresh, RefreshCoordinator, RefreshFn, TOKEN_PUBLISH_WAIT_MS, TokenListener, TokenPersister};

use crate::adaptive_distribution::{AdaptiveOptions, BurnRateLearner, ConcurrencyLearner, Scoring};
use crate::brand::env_number;
use crate::codex_auth::refresh_codex_token;
use crate::compact_before_switch::CompactAsks;
use crate::oauth::refresh_access_token;
use crate::outside_spend::OutsideSpendTracker;
use crate::provider::Provider;
use crate::quota_series::QuotaSeries;
use crate::refresh_token_expiry::Tokens;
use crate::rollover::ObservationRef;
use crate::server::hooks::Hook;
use crate::session_advice::{SessionAdviceConfig, normalize_session_advice};
use crate::session_pins::SessionPins;
use crate::session_tracker::SessionTracker;
use crate::upstream_proxy::ListenAddress;

/// The utilization at which rotation leaves an account, when nothing else is configured.
pub const DEFAULT_SWITCH_THRESHOLD: f64 = 0.98;

/// What the constructor takes beside the accounts (its last parameter in the sample). The settings are the config's
/// own values: each is read by the setter that a reload uses too.
#[derive(Default)]
pub struct ManagerOptions {
    /// This server's own address.
    pub listener: Option<ListenAddress>,
    /// The Anthropic and the Codex token refresh; the real ones when `None`.
    pub refresh_fn: Option<RefreshFn>,
    pub codex_refresh_fn: Option<RefreshFn>,
    /// Wraps every token refresh; just refreshes when `None`.
    pub refresh_coordinator: Option<RefreshCoordinator>,
    /// How long after a refresh a forced one is suppressed.
    pub forced_refresh_floor_ms: Option<f64>,
    /// How long a rotated token waits for its first save before it is published anyway.
    pub token_publish_wait_ms: Option<f64>,
    /// `TEAMROUTER_THROTTLE_PROBE_FLOOR_MS`, `_FAMILY_STALE_MS` and `_STATUS_STALE_MS`, else their defaults.
    pub throttle_probe_floor_ms: Option<f64>,
    pub family_stale_ms: Option<f64>,
    pub status_stale_ms: Option<f64>,
    pub routes: Value,
    /// `stormRamp`.
    pub ramp: Value,
    pub distribute_sessions: Value,
    /// `adaptiveDistribution`, as `validate_adaptive_config` returned it.
    pub adaptive: Value,
    pub session_tracker: Option<SessionTracker>,
    pub expiry_routing: Value,
    pub session_advice: Value,
    pub prefer_soonest_weekly_reset: Value,
    pub switch_on_session_reset: Value,
    pub advisor_eligibility: Value,
}

/// The pool. See the module's documentation.
pub struct AccountManager {
    pub accounts: RefCell<Vec<AccountRef>>,
    /// The account traffic rests on: the shared cursor, which belongs to that account's provider.
    pub current_index: Cell<i64>,
    /// The operator's choice (`set_current_account`), until rotation leaves it.
    pub(super) manual_account: RefCell<Option<AccountRef>>,
    pub listener: Option<ListenAddress>,

    // Settings, each applied by its setter at construction and on every reload.
    /// `switchThreshold`: a number, or a table by bucket with a `default`.
    pub switch_threshold: RefCell<Value>,
    pub distribution_mode: Cell<DistributionMode>,
    pub scoring: Cell<Scoring>,
    pub pressure_five_hour: Cell<bool>,
    pub five_hour_soft_margin: Cell<f64>,
    pub advisor_eligibility: Cell<AdvisorEligibility>,
    pub routes: RefCell<Vec<Route>>,
    pub expiry_routing: Cell<ExpiryRouting>,
    pub prefer_soonest_weekly_reset: Cell<bool>,
    pub switch_on_session_reset: Cell<bool>,
    pub session_advice_config: Cell<SessionAdviceConfig>,
    /// Storm control. Fixed at construction: a reload does not read it again.
    pub ramp: StormRamp,

    // What is known of sessions.
    pub session_tracker: RefCell<SessionTracker>,
    pub session_pins: RefCell<SessionPins>,
    /// Which conversations were already asked to compact; here because every listener of the process shares it.
    pub compact_asks: RefCell<CompactAsks>,
    /// Session id → when its move advice may speak again.
    pub advice_cooldowns: RefCell<IndexMap<String, f64>>,
    /// Sessions still being drained after distribution was turned off; `None` when not draining.
    pub draining_sessions: RefCell<Option<IndexSet<String>>>,

    // What was learned from traffic.
    pub burn_rate_learner: RefCell<BurnRateLearner>,
    pub concurrency_learner: RefCell<ConcurrencyLearner>,
    pub outside_spend: RefCell<OutsideSpendTracker>,
    /// Makes stamps no other reading can equal; see `activity_stamp`.
    pub(super) busy_stamp: Cell<u64>,
    /// The server swaps in the one it loaded.
    pub quota_series: RefCell<QuotaSeries>,

    // Cursors.
    /// Route name → account, until a restart.
    pub route_pins: RefCell<IndexMap<String, i64>>,
    /// Where each route's (or bucket's) traffic was last sent.
    pub(super) route_cursors: RefCell<IndexMap<String, i64>>,
    pub(crate) provider_cursors: RefCell<HashMap<Provider, i64>>,
    /// Rotation for requests without a session id.
    pub untagged_cursor: Cell<i64>,
    /// The provider of the selection that is running; a selection is one synchronous walk.
    pub(super) selecting_provider: Cell<Option<Provider>>,
    /// The shared cursor has not been placed yet (`select_active_account`).
    pub starting_up: Cell<bool>,
    pub advisor_narrowing: RefCell<Option<AdvisorNarrowing>>,
    pub advisor_narrow_log_at: Cell<f64>,
    /// When the line about an advisor that no account can serve may be printed again.
    pub(super) advisor_degrade_log_at: Cell<f64>,
    /// Stamps every observation of `rollover.rs`.
    pub obs_gen: Cell<u64>,
    /// The reading taken of the account traffic rests on; `None` while the feature is off.
    pub(crate) current_obs: RefCell<Option<ObservationRef>>,
    /// Throttle of the held-rollover line.
    pub rollover_held_log_at: RefCell<IndexMap<String, f64>>,
    /// Extra-usage fallback episodes: selection scope → the accounts that serve it past their quota.
    pub extra_usage: RefCell<IndexMap<String, Vec<FallbackEpisode>>>,
    /// The rows `adaptive_stats` computed last, and when.
    pub adaptive_stats_cache: RefCell<Option<(f64, Value)>>,
    fleet_forecast_cache: RefCell<Option<forecasts::FleetForecasts>>,
    /// The last family refusal's `armed_at`; see `arm_stamp`.
    pub(super) last_armed_at: Cell<f64>,

    // Waits.
    /// At most one request this often revalidates a pool that reads as exhausted.
    pub probe_interval_ms: Cell<f64>,
    pub next_probe_at: Cell<f64>,
    /// How long a 429's hold is respected as it is before the account may be probed.
    pub throttle_probe_floor_ms: Cell<f64>,
    /// How long a spent family reading is trusted: only a request of that family could correct it, and none is sent.
    pub family_stale_ms: Cell<f64>,
    /// The same for upstream's `unified-status`, a snapshot of one answer.
    pub status_stale_ms: Cell<f64>,

    // Token refresh.
    pub(super) refresh_fn: RefreshFn,
    pub(super) codex_refresh_fn: RefreshFn,
    pub(super) refresh_coordinator: RefCell<RefreshCoordinator>,
    pub(super) forced_refresh_floor_ms: f64,
    pub(super) token_publish_wait_ms: f64,
    pub(super) refreshes_closed: Cell<bool>,
    /// Saves every rotated token before the account uses it. Without one a token is published at once.
    pub token_persister: Hook<TokenPersister>,
    /// Tokens changed: the account's index, the tokens, and for a rotation the persister holds whether it is saved.
    pub on_token_refresh: Hook<TokenListener>,
    /// A rotation was dropped because the config holds another credential: memory should take the file's.
    pub on_token_superseded: Hook<dyn Fn(&AccountRef)>,
    /// An OAuth account went into error over its token.
    pub on_account_error: Hook<dyn Fn(&AccountRef)>,
    /// An account left the pool.
    pub on_account_removed: Hook<dyn Fn(&AccountRef)>,
}

/// The best (lowest) priority among the accounts; infinite when there are none.
fn top_priority(accounts: &[AccountRef]) -> f64 {
    accounts.iter().map(AccountRef::priority).fold(f64::INFINITY, f64::min)
}

/// `new Set([...(exclude ?? []), ...more])`.
fn widened(exclude: Option<&HashSet<i64>>, more: impl IntoIterator<Item = i64>) -> HashSet<i64> {
    let mut out = exclude.cloned().unwrap_or_default();
    out.extend(more);
    out
}

/// A wait the operator can set: a number that is one and not 0, else the default.
fn wait_ms(given: Option<f64>, env: &str, default: f64) -> Cell<f64> {
    let set = env_number(env);
    Cell::new(given.unwrap_or(if set.is_nan() || set == 0.0 { default } else { set }))
}

fn real<F>(refresh: impl Fn(String, crate::oauth::RefreshOptions) -> F + 'static) -> RefreshFn
where
    F: Future<Output = crate::error::Result<Tokens>> + 'static,
{
    Rc::new(move |token, options| -> LocalBoxFuture<'static, _> { Box::pin(refresh(token, options)) })
}

impl AccountManager {
    /// `accounts` are config entries with their credentials resolved.
    pub fn new(accounts: &[Value], switch_threshold: Value, options: ManagerOptions) -> Rc<Self> {
        let listener = options.listener;
        let running = accounts
            .iter()
            .enumerate()
            .map(|(i, entry)| AccountRef::new(make_account(entry, i as i64, listener.as_ref())))
            .collect();
        let adaptive = AdaptiveOptions::from_validated(&options.adaptive);
        let manager = Self {
            accounts: RefCell::new(running),
            current_index: Cell::new(0),
            manual_account: RefCell::default(),
            listener,
            switch_threshold: RefCell::new(switch_threshold),
            distribution_mode: Cell::new(distribution_mode(&options.distribute_sessions)),
            scoring: Cell::default(),
            pressure_five_hour: Cell::default(),
            five_hour_soft_margin: Cell::default(),
            advisor_eligibility: Cell::default(),
            routes: RefCell::default(),
            expiry_routing: Cell::new(resolve_expiry_routing(&Value::Null)),
            prefer_soonest_weekly_reset: Cell::default(),
            switch_on_session_reset: Cell::new(true),
            session_advice_config: Cell::new(normalize_session_advice(&options.session_advice)),
            ramp: storm_ramp_settings(&options.ramp),
            session_tracker: RefCell::new(options.session_tracker.unwrap_or_default()),
            session_pins: RefCell::default(),
            compact_asks: RefCell::default(),
            advice_cooldowns: RefCell::default(),
            draining_sessions: RefCell::default(),
            burn_rate_learner: RefCell::new(BurnRateLearner::new(adaptive)),
            concurrency_learner: RefCell::new(ConcurrencyLearner::new(adaptive)),
            outside_spend: RefCell::default(),
            busy_stamp: Cell::default(),
            quota_series: RefCell::new(QuotaSeries::new()),
            route_pins: RefCell::default(),
            route_cursors: RefCell::default(),
            provider_cursors: RefCell::default(),
            untagged_cursor: Cell::default(),
            selecting_provider: Cell::default(),
            starting_up: Cell::default(),
            advisor_narrowing: RefCell::default(),
            advisor_narrow_log_at: Cell::default(),
            advisor_degrade_log_at: Cell::default(),
            obs_gen: Cell::default(),
            current_obs: RefCell::default(),
            rollover_held_log_at: RefCell::default(),
            extra_usage: RefCell::default(),
            adaptive_stats_cache: RefCell::default(),
            fleet_forecast_cache: RefCell::default(),
            last_armed_at: Cell::default(),
            probe_interval_ms: Cell::new(60_000.0),
            next_probe_at: Cell::default(),
            throttle_probe_floor_ms: wait_ms(options.throttle_probe_floor_ms, "THROTTLE_PROBE_FLOOR_MS", 60_000.0),
            family_stale_ms: wait_ms(options.family_stale_ms, "FAMILY_STALE_MS", 30.0 * 60_000.0),
            status_stale_ms: wait_ms(options.status_stale_ms, "STATUS_STALE_MS", 30.0 * 60_000.0),
            refresh_fn: options
                .refresh_fn
                .unwrap_or_else(|| real(async |token: String, options| refresh_access_token(&token, options).await)),
            codex_refresh_fn: options
                .codex_refresh_fn
                .unwrap_or_else(|| real(async |token: String, options| refresh_codex_token(&token, options).await)),
            refresh_coordinator: RefCell::new(
                options.refresh_coordinator.unwrap_or_else(tokens::plain_refresh_coordinator),
            ),
            forced_refresh_floor_ms: options.forced_refresh_floor_ms.unwrap_or(tokens::FORCED_REFRESH_FLOOR_MS),
            token_publish_wait_ms: options.token_publish_wait_ms.unwrap_or(TOKEN_PUBLISH_WAIT_MS),
            refreshes_closed: Cell::default(),
            token_persister: Hook::default(),
            on_token_refresh: Hook::default(),
            on_token_superseded: Hook::default(),
            on_account_error: Hook::default(),
            on_account_removed: Hook::default(),
        };
        manager.apply_adaptive_settings();
        manager.set_advisor_eligibility(&options.advisor_eligibility);
        manager.set_routes(&options.routes);
        manager.set_expiry_routing(&options.expiry_routing);
        // No traffic rests anywhere yet: the first request takes the first reading.
        manager.current_obs.replace(None);
        manager.set_prefer_soonest_weekly_reset(&options.prefer_soonest_weekly_reset);
        manager.set_switch_on_session_reset(&options.switch_on_session_reset);
        Rc::new(manager)
    }

    /// `this.accounts[index]`; `None` for -1 and any other place without an account.
    pub fn account(&self, index: i64) -> Option<AccountRef> {
        usize::try_from(index).ok().and_then(|i| self.accounts.borrow().get(i).cloned())
    }

    /// A copy of the list, to walk while methods of the manager run.
    pub fn list(&self) -> Vec<AccountRef> {
        self.accounts.borrow().clone()
    }

    /// `this.accounts[account.index] === account`: it was not removed since the caller got hold of it.
    pub fn holds(&self, account: &AccountRef) -> bool {
        self.account(account.index()).as_ref() == Some(account)
    }

    /// `distributeSessions`: whether distribution is on at all.
    pub fn distribute_sessions(&self) -> bool {
        self.distribution_mode.get() != DistributionMode::Off
    }
}
