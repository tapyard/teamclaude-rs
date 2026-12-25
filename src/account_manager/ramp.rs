//! Storm control, pauses, the current account and what is saved of affinity (`src/account-manager.js`, 525–601,
//! 1516–1628 and 1775–1875).
//!
//! A burst that fails over together would hit the next account at once, throttle it and go on down the pool. So an
//! account that has just become current takes few requests at first, and more as time goes by.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{Account, AccountManager, AccountRef};
use crate::clock::{self, now_ms};
use crate::console_log;
use crate::js::{self, is_object, stringify, truthy};
use crate::provider::provider_of;
use crate::safe_text::safe_line;
use crate::session_tracker::AffinityAccount;

/// The `stormRamp` settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StormRamp {
    pub enabled: bool,
    /// Requests allowed at once at the instant of a switch.
    pub start_conc: f64,
    /// What each `step_ms` adds.
    pub step_conc: f64,
    pub step_ms: f64,
    /// After this there is no pacing.
    pub window_ms: f64,
    /// How often a waiting request looks again.
    pub poll_ms: f64,
}

pub const RAMP_DEFAULTS: StormRamp =
    StormRamp { enabled: true, start_conc: 1.0, step_conc: 1.0, step_ms: 250.0, window_ms: 30_000.0, poll_ms: 50.0 };

/// A shorter poll would be a busy loop; a longer one, times the four that a pause waits, does not fit a timer.
const POLL_MS_MIN: f64 = 5.0;
const POLL_MS_MAX: f64 = 536_870_911.0;

/// The settings `admit` paces by: the config's over the defaults, without any value that cannot be used, and with one
/// line that names what was dropped. Downstream a bad value would not fail but misbehave: a cap that never grows holds
/// requests for good, a poll of 0 spins.
pub fn storm_ramp_settings(raw: &Value) -> StormRamp {
    let mut ramp = RAMP_DEFAULTS;
    if raw.is_null() {
        return ramp;
    }
    // As the config has it: a string quoted, an array or an object as JSON.
    let shown = |v: &Value| if v.is_string() || is_object(v) { stringify(v) } else { js::string_of(v) };
    let Some(fields) = raw.as_object() else {
        console_log!(
            "[TeamClaude] stormRamp: ignoring {} — it must be an object, such as {{\"enabled\": false}}; storm control keeps its defaults",
            safe_line(&shown(raw), 40)
        );
        return ramp;
    };
    let mut rejected = Vec::new();
    let mut not_boolean = None;
    for (field, value) in js::json::js_order(fields) {
        let slot = match field.as_str() {
            "enabled" => {
                ramp.enabled = truthy(value);
                if !value.is_boolean() {
                    not_boolean = Some(format!(
                        "enabled {} is not true or false, so it is read as {}",
                        shown(value),
                        ramp.enabled
                    ));
                }
                continue;
            }
            "startConc" => &mut ramp.start_conc,
            "stepConc" => &mut ramp.step_conc,
            "stepMs" => &mut ramp.step_ms,
            "windowMs" => &mut ramp.window_ms,
            "pollMs" => &mut ramp.poll_ms,
            _ => {
                rejected.push(format!("{field} (not a setting)"));
                continue;
            }
        };
        let usable = value.as_f64().filter(|x| match field.as_str() {
            "pollMs" => js::is_integer(*x) && (POLL_MS_MIN..=POLL_MS_MAX).contains(x),
            _ => x.is_finite() && *x > 0.0,
        });
        match usable {
            Some(x) => *slot = x,
            None => rejected.push(format!("{field} {}", shown(value))),
        }
    }
    let mut said = Vec::new();
    if !rejected.is_empty() {
        said.push(format!(
            "ignoring {} — numbers must be finite and above 0, and pollMs whole milliseconds from {POLL_MS_MIN} to {POLL_MS_MAX}; the defaults stand in",
            rejected.join(", ")
        ));
    }
    said.extend(not_boolean);
    if !said.is_empty() {
        console_log!("[TeamClaude] stormRamp: {}", safe_line(&said.join("; "), 300));
    }
    ramp
}

impl AccountManager {
    /// Start the ramp of an account that has just become current.
    pub fn begin_ramp(&self, account: &AccountRef) {
        if self.ramp.enabled {
            account.update(|a| a.ramp_started_at = Some(now_ms()));
        }
    }

    /// Move the cursor. A move to another account releases the manual choice of this provider; landing on the same
    /// one releases nothing.
    pub(super) fn set_current(&self, account: &AccountRef) {
        let provider = account.with(provider_of);
        let selecting = self.selecting_provider.get();
        let released = self.manual_account.borrow().as_ref().is_some_and(|manual| {
            manual != account && selecting.is_none_or(|walking| walking == manual.with(provider_of))
        });
        if released {
            self.manual_account.replace(None);
        }
        self.current_index.set(account.index());
        // A selection records its provider's cursor itself, once the walk is done: here a shared API key, which reads
        // as the default provider, would overwrite the owner's.
        if selecting.is_none() {
            self.provider_cursors.borrow_mut().insert(provider, account.index());
        }
        if self.watches_rollover() {
            self.first_sight_on(&self.current_observation(), account);
        }
    }

    /// Make the account at `index` current because the operator says so. Whether there is such an account.
    pub fn set_current_account(&self, index: i64) -> bool {
        let Some(account) = self.account(index) else { return false };
        self.set_current(&account);
        self.manual_account.replace(Some(account));
        true
    }

    /// The accounts by entry id, without the ids two entries share: those identify nobody. A disabled account is
    /// still an identity, and its pins are kept until it is enabled again.
    fn affinity_accounts(&self) -> HashMap<String, AccountRef> {
        let mut identities = HashMap::new();
        let mut seen = HashSet::new();
        for account in self.accounts.borrow().iter() {
            let Some(id) = account.borrow().id.clone().filter(|id| !id.is_empty()) else { continue };
            if seen.insert(id.clone()) {
                identities.insert(id, account.clone());
            } else {
                identities.remove(&id);
            }
        }
        identities
    }

    /// Which conversations are on which accounts, for the state file: by entry id, never by name or position.
    pub fn export_affinity_state(&self) -> Value {
        let identities = self.affinity_accounts();
        let identify = |index: i64| {
            let account = self.account(index)?;
            let id = account.borrow().id.clone()?;
            (identities.get(&id) == Some(&account))
                .then(|| AffinityAccount { id, provider: account.with(provider_of).as_str().into() })
        };
        self.session_tracker.borrow().export_affinity(&identify, now_ms())
    }

    pub fn restore_affinity_state(&self, snapshot: &Value) {
        let identities = self.affinity_accounts();
        let resolve = |saved: &AffinityAccount| {
            let account = identities.get(&saved.id)?.borrow();
            (provider_of(&*account).as_str() == saved.provider).then_some(account.index)
        };
        let mut tracker = self.session_tracker.borrow_mut();
        tracker.restore_affinity(snapshot, &resolve, now_ms());
        if !self.watches_rollover() {
            tracker.clear_observations();
        }
    }

    /// How many requests the account may have in flight now; infinite once the ramp is over.
    pub(super) fn ramp_cap(&self, account: &AccountRef, now: f64) -> f64 {
        account.expect_unread();
        let Some(started) = account.borrow().ramp_started_at.filter(|_| self.ramp.enabled) else {
            return f64::INFINITY;
        };
        // A pause starts the ramp at its own end, which is ahead of now.
        let elapsed = (now - started).max(0.0);
        if elapsed >= self.ramp.window_ms {
            account.update(|a| a.ramp_started_at = None);
            return f64::INFINITY;
        }
        self.ramp.start_conc + (elapsed / self.ramp.step_ms).floor() * self.ramp.step_conc
    }

    /// Take a slot on the account before sending, waiting while it is paused or at its ramp's cap. `true` once taken,
    /// which always comes; `false` when `is_aborted` says that the client has left. Pair every `true` with a `release`.
    pub async fn admit(&self, index: i64, is_aborted: impl Fn() -> bool) -> bool {
        let Some(account) = self.account(index) else { return true };
        loop {
            if is_aborted() {
                return false;
            }
            // Removed meanwhile: no slot is taken, and the caller sees that the account has left.
            if account.index() < 0 {
                return true;
            }
            let now = now_ms();
            let (in_flight, paused_until) =
                account.with(|a| (a.in_flight, a.paused_until.filter(|until| now < *until)));
            if paused_until.is_none() && f64::from(in_flight) < self.ramp_cap(&account, now) {
                account.update(|a| a.in_flight += 1);
                return true;
            }
            let wait = paused_until.map_or(self.ramp.poll_ms, |until| (until - now).min(self.ramp.poll_ms * 4.0));
            clock::sleep(wait).await;
        }
    }

    /// Give back a slot taken by `admit`. `successful` is false when no healthy answer came. Returns the load the
    /// account was running at, the request itself included: what a 429 handler gives `pause_account`.
    pub fn release(&self, index: i64, successful: bool) -> Option<f64> {
        let account = self.account(index)?;
        let load = self.adaptive_load(&account.borrow(), now_ms());
        if successful {
            self.concurrency_learner.borrow_mut().note_success(index, load);
        }
        account.update(|a| a.in_flight = a.in_flight.saturating_sub(1));
        Some(load)
    }

    /// Whether the account is in a pause. Selection still offers it, so whoever picks a place to fail over to asks.
    pub fn is_paused(&self, index: i64, now: f64) -> bool {
        self.account(index).is_some_and(|a| a.borrow().paused_until.is_some_and(|until| now < until))
    }

    /// Hold new requests off the account for a while after a 429 that is about its rate, not its quota. It stays
    /// selectable: rotation is for a spent quota. The requests that waited then go through a new ramp. A pause is
    /// extended, never shortened.
    pub fn pause_account(&self, index: i64, seconds: f64, throttled_load: Option<f64>) {
        let Some(account) = self.account(index) else { return };
        // A Retry-After that did not parse is a NaN, and one of those in `paused_until` never ends.
        if !(seconds.is_finite() && seconds > 0.0) {
            return;
        }
        let now = now_ms();
        // The only direct evidence of how much the account bears.
        let load = throttled_load
            .filter(|load| load.is_finite())
            .unwrap_or_else(|| self.adaptive_load(&account.borrow(), now));
        self.concurrency_learner.borrow_mut().note_throttled(index, load);
        account.update(|a: &mut Account| {
            let until = (now + seconds * 1000.0).max(a.paused_until.unwrap_or(0.0));
            a.paused_until = Some(until);
            if self.ramp.enabled {
                a.ramp_started_at = Some(until);
            }
        });
    }
}
