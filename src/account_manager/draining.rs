//! Distribution switched off and cordoned accounts (`src/account-manager.js`, 4815–4985): what keeps its account and for
//! how long.

use indexmap::IndexSet;
use serde_json::Value;

use super::select::Ask;
use super::{AccountManager, AccountRef, DistributionMode, distribution_mode};
use crate::clock::now_ms;
use crate::console_log;
use crate::provider::provider_of;
use crate::safe_text::safe_line;

/// What `release_pins` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Released {
    pub name: String,
    pub released: usize,
    /// The release moves no traffic by itself: without distribution everything rests on this account anyway.
    pub still_current: bool,
}

impl AccountManager {
    /// `distributeSessions`, on every reload. Turned off, it drains: the sessions of that moment keep their accounts, and
    /// their prompt caches, while new ones go by plain rotation; without `drain` it is cut at once. Turned on, or changed
    /// from one mode to another, it moves no session.
    pub fn set_distribute_sessions(&self, setting: &Value, drain: bool) {
        let mode = distribution_mode(setting);
        // Only the step from on to off takes the sessions; the same setting applied again must not bring affinity back.
        if mode != DistributionMode::Off || !drain {
            self.draining_sessions.replace(None);
        } else if self.distribute_sessions() {
            let ids: IndexSet<String> =
                self.session_tracker.borrow_mut().pinned_session_ids(now_ms()).into_iter().collect();
            self.draining_sessions.replace(Some(ids).filter(|ids| !ids.is_empty()));
        }
        self.distribution_mode.set(mode);
    }

    /// Whether this session is one that still drains.
    pub(super) fn is_draining_session(&self, session_id: &str) -> bool {
        self.prune_drain();
        self.draining_sessions.borrow().as_ref().is_some_and(|ids| ids.contains(session_id))
    }

    /// Drop the sessions that are forgotten, and end the drain with the last.
    fn prune_drain(&self) {
        let Some(mut ids) = self.draining_sessions.take() else { return };
        let mut tracker = self.session_tracker.borrow_mut();
        let now = now_ms();
        ids.retain(|id| !tracker.pinned_accounts(id.as_str(), now).is_empty());
        self.draining_sessions.replace(Some(ids).filter(|ids| !ids.is_empty()));
    }

    fn drop_draining(&self, session_id: &str) {
        let Some(mut ids) = self.draining_sessions.take() else { return };
        ids.shift_remove(session_id);
        self.draining_sessions.replace(Some(ids).filter(|ids| !ids.is_empty()));
    }

    /// The account a draining session keeps, and only that: one that cannot stay leaves the drain and joins the ordinary
    /// walk. A rollover ends its drain too, which trades expiring quota for a warm cache and has no other bound.
    pub(super) fn select_draining_session(&self, session_id: &str, ask: Ask<'_>) -> Option<AccountRef> {
        for pinned in self.affinity_of(session_id, ask.model) {
            if !self.is_available(&pinned, ask.model, ask.advisor) || ask.excludes(&pinned) {
                continue;
            }
            if self.watches_rollover() && self.pin_rolled_over(session_id, &pinned, ask.model) {
                break;
            }
            if !self.outranked(&pinned, ask) {
                return Some(pinned);
            }
        }
        self.drop_draining(session_id);
        None
    }

    /// The cordoned account a conversation stays on: while it could serve but for the cordon, and neither a rollover nor
    /// a better priority would move the conversation anyway.
    pub(super) fn keep_on_cordoned(&self, session_id: &str, ask: Ask<'_>) -> Option<AccountRef> {
        for index in self.cordon_keeps(Some(session_id), ask.model) {
            let Some(pinned) = self.account(index).filter(|a| !ask.excludes(a)) else { continue };
            if self.unavailable_reason(&pinned, ask.model, ask.advisor) != Some("cordoned") {
                continue;
            }
            if self.watches_rollover() && self.pin_rolled_over(session_id, &pinned, ask.model) {
                return None;
            }
            if !self.outranked(&pinned, ask) {
                return Some(pinned);
            }
        }
        None
    }

    /// The cordoned accounts a conversation is on, for a request in the family of `model`: that of the family's own pin;
    /// without one, those of its other families, unless one of them is healthy, since a first turn in a new family is
    /// then new work. So a cordon never draws a conversation to a cordoned account.
    pub fn cordon_keeps(&self, session_id: Option<&str>, model: Option<&str>) -> IndexSet<i64> {
        let mut keeps = IndexSet::new();
        let Some(session_id) = session_id.filter(|id| !id.is_empty()) else { return keeps };
        if !self.accounts.borrow().iter().any(|a| a.borrow().cordoned) {
            return keeps;
        }
        let now = now_ms();
        let bucket = self.weekly_bucket_for(model);
        let own = self.session_tracker.borrow_mut().pinned_account(session_id, &bucket, now);
        let pinned = match own {
            Some(index) => vec![index],
            None => self.session_tracker.borrow_mut().pinned_accounts(session_id, now),
        };
        let cordoned = |index: i64| self.account(index).map(|a| a.borrow().cordoned);
        if own.is_none() && pinned.iter().any(|index| cordoned(*index) == Some(false)) {
            return keeps;
        }
        keeps.extend(pinned.into_iter().filter(|index| cordoned(*index) == Some(true)));
        keeps
    }

    /// How many conversations a cordoned account still has: those known to be on it, or the requests open there when that
    /// is more (one without a session has no pin). 0 means that it may go. `known_per_account` is that of the tracker's
    /// stats, when the caller has it.
    pub fn cordon_remaining(&self, index: i64, known_per_account: Option<&Value>) -> u64 {
        let Some(account) = self.account(index) else { return 0 };
        let key = index.to_string();
        let known = match known_per_account {
            Some(known) => known[&key].as_u64(),
            None => self.session_tracker.borrow_mut().stats(now_ms(), false)["knownPerAccount"][&key].as_u64(),
        };
        known.unwrap_or(0).max(u64::from(account.borrow().activity_open))
    }

    /// Release the conversations pinned to an account: each is placed again on its next request, maybe there. The
    /// operator's pins are no affinity and stay.
    pub fn release_pins(&self, index: i64) -> Option<Released> {
        let account = self.account(index)?;
        let released = self.session_tracker.borrow_mut().release_account(index, now_ms());
        let name = account.name();
        console_log!(
            "[TeamClaude] Released {released} conversation{} pinned to \"{}\" (manual)",
            if released == 1 { "" } else { "s" },
            safe_line(&name, 64)
        );
        let still_current =
            !self.distribute_sessions() && self.current_index_for(account.with(provider_of)) == Some(index);
        Some(Released { name, released, still_current })
    }

    /// How many sessions still drain.
    pub fn draining_count(&self) -> usize {
        self.prune_drain();
        self.draining_sessions.borrow().as_ref().map_or(0, IndexSet::len)
    }
}
