//! Removals that travel: the tombstone an account leaves in its row, and what happens until it is written.
//!
//! The tombstone is written under the row's lock. A renewal another install is making stores its token when it is done,
//! and without the lock that write would land on the tombstone and undo the removal everywhere.
//!
//! A removal the store does not take at once stays *pending* here, in memory: no pass adds the account back from its row,
//! and the tombstone is tried again about 1, 6, 21 and 51 minutes after the removal, then by each pass. It is given up on
//! after an hour (`REMOVAL_PENDING_MAX_MS`), and when this install is found signed out of callback.net or signed in to it
//! again, since the store may then be another user's. Then nothing is written, one line says so, and the account comes
//! back from its row like any other.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::blob::{described, removal_key_for};
use super::{
    CredentialSync, LOCK_TIMEOUT_S, LOCKED_RECHECK_MS, Row, is_locked, lease_end, needs_sign_in, said, shown,
    sync_key_for, tombstone,
};
use crate::account_manager::AccountRef;
use crate::callback_auth::api_error_token;
use crate::error::Result;
use crate::identity::{AccountRecord, same_identity};
use crate::js::promise::{Promise, start};
use crate::safe_text::safe_line;

/// How long a removal waits for a held lock: one whole lease, and a look past it.
const REMOVAL_LOCK_WAIT_MS: f64 = LOCK_TIMEOUT_S * 1000.0 + LOCKED_RECHECK_MS;
/// The pauses between the tries of a removal the store did not take; after the last the passes go on.
const REMOVAL_RETRY_MS: [f64; 4] = [60_000.0, 5.0 * 60_000.0, 15.0 * 60_000.0, 30.0 * 60_000.0];
/// A removal still not recorded this long after it was made is given up on. It would be written over whatever its row
/// then holds, and a row cannot tell a sign-in from a renewal: days later it would destroy a working token another
/// install signed in for. An hour covers every timed retry.
pub const REMOVAL_PENDING_MAX_MS: f64 = 3_600_000.0;

pub(super) const SIGNED_OUT: &str = "this install is signed out of callback.net";

/// A removal made here. A second one of the same account replaces it.
pub(super) struct Removal {
    /// The removed account as `described`, or the entry a CLI command removed.
    pub account: Value,
    pub name: String,
    key: String,
    made_at: f64,
    /// The callback.net session it is tied to: the one last seen when it was made, else the one the first check after it
    /// read; `None` before that.
    under: RefCell<Option<Option<String>>>,
}

impl CredentialSync {
    /// An account left this install: its row becomes a tombstone, which the other installs act on at their next pass.
    /// Whether one was written, in the end: a held lock is waited for, and a store that does not take it is tried again.
    ///
    /// An account a pass evicts for a tombstone is removed in the store already. A long-lived one is not carried by the
    /// sync, but its identity can be: a row stored for that identity would bring it back here at the next pass, as a
    /// refreshing account, so its removal is recorded as any other.
    pub fn on_account_removed(self: &Rc<Self>, account: &AccountRef) -> Promise<Result<bool>> {
        let record = account.with(described);
        if removal_key_for(&record).is_some() {
            let mut evicting = self.evicting.borrow_mut();
            if evicting.contains(account) {
                evicting.retain(|a| a != account);
                return Promise::resolved(Ok(false));
            }
        }
        self.remove(record, shown(account), true)
    }

    /// The same for a config entry that a CLI command removed: one attempt, without a wait for the lock and without
    /// retries, since the command must not hang.
    pub fn on_entry_removed(self: &Rc<Self>, entry: &Value) -> Promise<Result<bool>> {
        self.remove(entry.clone(), safe_line(entry["name"].as_str().unwrap_or(""), 64), false)
    }

    fn remove(self: &Rc<Self>, account: Value, name: String, wait: bool) -> Promise<Result<bool>> {
        let Some(key) = removal_key_for(&account) else { return Promise::resolved(Ok(false)) };
        let removal = Rc::new(Removal {
            account,
            name,
            key: key.clone(),
            made_at: self.now(),
            // A sign-in since the last check, before this removal or after it, ends it at the first one.
            under: self.last_session.clone(),
        });
        // Before anything is awaited: a pass that runs meanwhile must not add the account back from its row.
        self.pending_removals.borrow_mut().insert(key, removal.clone());
        let sync = self.clone();
        start(async move {
            if !sync.signed_in().await? {
                sync.settle_removal(&removal);
                return Ok(false);
            }
            if !wait {
                return Ok(sync.record_removal(&removal, 0.0).await);
            }
            for pause in REMOVAL_RETRY_MS.into_iter().map(Some).chain([None]) {
                if sync.record_removal(&removal, REMOVAL_LOCK_WAIT_MS).await {
                    return Ok(true);
                }
                let Some(pause) = pause.filter(|_| sync.is_pending(&removal)) else { break };
                (sync.with.sleep)(pause).await;
            }
            Ok(false)
        })
    }

    pub(super) fn pending(&self) -> Vec<Rc<Removal>> {
        self.pending_removals.borrow().values().cloned().collect()
    }

    fn is_pending(&self, removal: &Rc<Removal>) -> bool {
        self.pending_removals.borrow().get(&removal.key).is_some_and(|r| Rc::ptr_eq(r, removal))
    }

    /// Whether a row names an account removed here whose tombstone is not written yet: by key, or by its identity.
    pub(super) fn is_pending_removal(&self, row: &Row) -> bool {
        let pending = self.pending_removals.borrow();
        let same = |r: &Rc<Removal>| row.blob.as_ref().is_some_and(|blob| same_identity(&r.account, blob));
        pending.contains_key(&row.key) || pending.values().any(same)
    }

    /// Done with, unless a newer removal of the account replaced it.
    fn settle_removal(&self, removal: &Rc<Removal>) {
        if self.is_pending(removal) {
            self.pending_removals.borrow_mut().shift_remove(&removal.key);
        }
    }

    /// Give up: nothing is written, and the next pass that reads the row adds the account back. Said once, since the
    /// account was removed here and the other installs were never told.
    pub(super) fn abandon_removal(&self, removal: &Rc<Removal>, why: &str) {
        if !self.is_pending(removal) {
            return;
        }
        self.settle_removal(removal);
        self.log(format!(
            "[TeamClaude] callback.net: the removal of \"{}\" was not recorded for your other installs ({why}); the account comes back here from its row, if the store holds one, at the next pass: remove it again then",
            removal.name
        ));
    }

    /// The callback.net session in force now, kept as the last one seen.
    pub(super) async fn read_session(&self) -> Result<Option<String>> {
        let session = (self.with.session)().await?;
        self.last_session.replace(Some(session.clone()));
        Ok(session)
    }

    /// Give up on a removal made under another session than the one in force. It was meant for the store it was made
    /// against, and a session since may be another user's: their row for the same account is a login of theirs. Which
    /// session a removal was meant for is not always known, and then it is given up on too. Whether it was.
    pub(super) fn drop_if_session_changed(&self, removal: &Rc<Removal>, session: Option<&str>) -> bool {
        if !self.is_pending(removal) {
            return false;
        }
        let tied = removal.under.borrow_mut().get_or_insert_with(|| session.map(str::to_string)).clone();
        if tied.as_deref() == session {
            return false;
        }
        let signed_in = "this install was signed in to callback.net again since";
        self.abandon_removal(removal, if session.is_none() { SIGNED_OUT } else { signed_in });
        true
    }

    /// Give up on a removal older than `REMOVAL_PENDING_MAX_MS`. Whether it was.
    pub(super) fn drop_if_lapsed(&self, removal: &Rc<Removal>) -> bool {
        let lapsed = self.is_pending(removal) && self.now() - removal.made_at > REMOVAL_PENDING_MAX_MS;
        if lapsed {
            self.abandon_removal(removal, "callback.net did not take it within an hour");
        }
        lapsed
    }

    /// Whether the removed account is back on this install, by key or by identity, as one the sync carries. A namesake it
    /// does not carry is not it, though the identity rule falls back to the name.
    fn back_here(&self, removal: &Removal) -> bool {
        self.with.pool.accounts().iter().any(|a| {
            let a = a.borrow();
            sync_key_for(&*a).is_some_and(|key| key == removal.key || same_identity(&*a, &removal.account))
        })
    }

    /// Write a pending removal's tombstone; whether it was written. A held lock is waited for, for at most `wait_ms`.
    ///
    /// Settled once written, and when there is nothing to write: no row, a tombstone there already, a sign-in here since,
    /// or the account back here. Left pending when the store is out of reach or the lock is not to be had.
    pub(super) async fn record_removal(&self, removal: &Rc<Removal>, wait_ms: f64) -> bool {
        if !self.is_pending(removal) || self.drop_if_lapsed(removal) {
            return false;
        }
        match self.write_tombstone(removal, wait_ms).await {
            Ok(written) => written,
            Err(err) if api_error_token(&err) == Some("error_not_found") => {
                self.settle_removal(removal);
                false
            }
            Err(err) => {
                self.log(format!(
                    "[TeamClaude] callback.net: could not record the removal of \"{}\" yet; it is tried again later: {}",
                    removal.name,
                    said(&err, 160)
                ));
                false
            }
        }
    }

    async fn write_tombstone(&self, removal: &Rc<Removal>, wait_ms: f64) -> Result<bool> {
        if !self.signed_in().await? {
            self.abandon_removal(removal, SIGNED_OUT);
            return Ok(false);
        }
        let session = self.read_session().await?;
        if self.drop_if_session_changed(removal, session.as_deref()) {
            return Ok(false);
        }
        let long_lived = removal.account.is_long_lived();
        let row =
            if long_lived { self.row_by_key(&removal.key).await? } else { self.find_row(&removal.account).await? };
        let Some(row) = row else {
            if long_lived {
                self.say_no_row_of_its_own(removal);
            }
            self.settle_removal(removal);
            return Ok(false);
        };
        let Some((locked, lease_end)) = self.lock_waiting(&row, wait_ms, || self.is_pending(removal)).await? else {
            if self.is_pending(removal) {
                self.log(format!(
                    "[TeamClaude] callback.net: could not record the removal of \"{}\" yet: its lock is held; it is tried again later",
                    removal.name
                ));
            }
            return Ok(false);
        };
        let written = self.write_locked_tombstone(removal, &row, &locked).await;
        self.unlock(&row, lease_end).await;
        written
    }

    async fn write_locked_tombstone(&self, removal: &Rc<Removal>, row: &Row, locked: &Value) -> Result<bool> {
        // Read before the checks, so that nothing is awaited between them and the write.
        let session = self.read_session().await?;
        let current = Row::of(locked);
        self.remember(&current);
        if current.deleted_at.is_some() || !self.is_pending(removal) || self.back_here(removal) {
            self.settle_removal(removal);
            return Ok(false);
        }
        // The wait for the lock may have taken it past the hour, past a sign-in or past a sign-out.
        if self.drop_if_lapsed(removal) || self.drop_if_session_changed(removal, session.as_deref()) {
            return Ok(false);
        }
        self.overwrite(row, &tombstone(self.now())).await?;
        self.settle_removal(removal);
        Ok(true)
    }

    /// The row under `key` as last seen, else from a fresh list. Where a long-lived account's removal goes, and nowhere
    /// else: the identity rule takes an organization one side does not know for a match, so an entry without one would
    /// match every organization's row of that person, and the first listed would be removed everywhere.
    async fn row_by_key(&self, key: &str) -> Result<Option<Row>> {
        let seen = self.rows.borrow().get(key).cloned();
        if seen.is_some() {
            return Ok(seen);
        }
        self.list_again().await?;
        Ok(self.rows.borrow().get(key).cloned())
    }

    /// A long-lived account's removal found no row under its own key. Said only when the store holds rows which this
    /// account kept from being added here, and no other account does: the next pass adds them.
    fn say_no_row_of_its_own(&self, removal: &Removal) {
        let coming_back = |row: &&Row| {
            row.blob.as_ref().is_some_and(|blob| {
                !needs_sign_in(Some(blob))
                    && same_identity(blob, &removal.account)
                    && !self.names_a_running_account(blob)
            })
        };
        let held = self.rows.borrow().values().filter(coming_back).count();
        if held == 0 {
            return;
        }
        let (accounts, are) =
            if held == 1 { ("account".to_string(), "is") } else { (format!("{held} accounts"), "are") };
        self.log(format!(
            "[TeamClaude] callback.net: the removal of \"{}\" was not recorded for your other installs: the store holds no row under its account and organization. The {accounts} of that person it holds {are} added here at the next pass, and removing one removes it on every install",
            removal.name
        ));
    }

    // ── The lock ─────────────────────────────────────────────

    /// Take a row's lock; the row as it stands then.
    pub(super) async fn lock(&self, row: &Row) -> Result<Value> {
        let params = json!({"timeout": LOCK_TIMEOUT_S as u32});
        self.call("POST", format!("{}:lock", row.path()), params).await
    }

    /// Take a row's lock, trying again while it is held, for up to `wait_ms` and only while `wanted`. The row and the end
    /// of the lease; `None` when it stayed held or is no longer wanted.
    async fn lock_waiting(&self, row: &Row, wait_ms: f64, wanted: impl Fn() -> bool) -> Result<Option<(Value, f64)>> {
        let until = self.now() + wait_ms;
        while wanted() {
            // Before the call goes out, so that what is left of the lease is never overestimated.
            let lease_start = self.now();
            match self.lock(row).await {
                Ok(locked) => return Ok(Some((locked, lease_end(lease_start)))),
                Err(err) if !is_locked(&err) => return Err(err),
                Err(_) if self.now() >= until => return Ok(None),
                Err(_) => (self.with.sleep)(LOCKED_RECHECK_MS).await,
            }
        }
        Ok(None)
    }

    /// Release the lock, unless the lease has run out: then it may be someone else's.
    pub(super) async fn unlock(&self, row: &Row, lease_end: f64) {
        if self.now() < lease_end {
            // Not released, it lapses on its own.
            let _ = self.call("POST", format!("{}:unlock", row.path()), json!({})).await;
        }
    }
}
