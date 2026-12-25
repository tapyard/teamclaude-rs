//! A token refresh through the store's lock, so that one install renews and the others take what it stored.

use std::rc::Rc;

use serde_json::Value;

use super::blob::{TokenPair, account_of, held_elsewhere};
use super::{
    CredentialSync, LOCK_TIMEOUT_S, LOCKED_RECHECK_MS, Row, SyncOptions, described, is_in_error, is_locked, lease_end,
    said, shown, sync_key_for, tokens_held, writer_of,
};
use crate::account_manager::{AccountRef, Refresh};
use crate::callback_auth::api_error_token;
use crate::clock::now_ms;
use crate::error::{Error, Result};
use crate::js::promise::{Promise, start};
use crate::oauth::is_token_expired;
use crate::refresh_token_expiry::{Tokens, with_family_expiry};

/// Of the lease, kept back to store the renewal before it runs out.
const STORE_RESERVE_MS: f64 = 8_000.0;
/// With less than this left of the lease for the provider call, it is not sent.
const MIN_REFRESH_BUDGET_MS: f64 = 5_000.0;
/// Lock refused: how long to look for what its holder stores before trying it again.
const LOCKED_WAIT_MS: f64 = 30_000.0;
/// Rounds of lock-or-wait before this refresh gives up; the next request asks again.
const MAX_LOCK_ROUNDS: usize = 3;

/// The code of a refresh that failed for want of the lock: a passing failure, never a rejection of the token.
const LOCK_UNAVAILABLE: &str = "CALLBACK_LOCK_UNAVAILABLE";

/// What one round came to.
enum Round {
    Done(Option<Tokens>),
    Again,
}

impl CredentialSync {
    /// Renew an account's token under its row's lock (a `RefreshCoordinator`). `refresh` is the provider call; it runs at
    /// most once, and only while this install holds the lock. `None`: keep the current token, which is still good, since
    /// the lock is not to be had. `force` says that it was just rejected, so keeping it is no option.
    ///
    /// The lock is a lease which callback.net hands on once it is `LOCK_TIMEOUT_S` old, whoever held it. So the provider
    /// call gets what is left of it less the time to store the answer, and a lease that ran out is not released.
    ///
    /// When the lock cannot be had nothing is renewed: a good token is kept, a dead one fails this refresh for now. Without
    /// a lock only a token goes out that no other install can hold: one the store has no row for.
    pub fn coordinate_refresh(
        self: &Rc<Self>,
        account: AccountRef,
        refresh: Refresh,
        force: bool,
    ) -> Promise<Result<Option<Tokens>>> {
        let sync = self.clone();
        start(async move { sync.refresh_under_lock(&account, &refresh, force).await })
    }

    /// The provider call. What it returns is a rotation of the account's own token, and keeps that token's expiry unless
    /// the answer states an earlier one; `held` was read before the call, since a sign-in installed meanwhile brings
    /// another token's date.
    async fn renew(
        &self,
        account: &AccountRef,
        refresh: &Refresh,
        held: &(Option<f64>, TokenPair),
        budget_ms: Option<f64>,
    ) -> Result<Tokens> {
        let tokens = with_family_expiry(held.0, refresh(budget_ms).await?, now_ms());
        self.renewed_from.borrow_mut().set(account.downgrade(), held.1.clone());
        Ok(tokens)
    }

    async fn refresh_under_lock(
        self: &Rc<Self>,
        account: &AccountRef,
        refresh: &Refresh,
        force: bool,
    ) -> Result<Option<Tokens>> {
        let held = account.with(|a| (a.refresh_token_expires_at, TokenPair::of(a)));
        if !self.signed_in().await? {
            return self.renew(account, refresh, &held, None).await.map(Some);
        }
        let mut row = match self.row_to_lock(account).await {
            Ok(Some(row)) => row,
            Ok(None) => return self.renew(account, refresh, &held, None).await.map(Some),
            Err(err) => {
                let why = format!("callback.net could not be read ({})", said(&err, 120));
                return self.stand_down(account, force, &why);
            }
        };
        for _ in 0..MAX_LOCK_ROUNDS {
            // Before the call goes out: the lease starts no earlier on the store's side, so what is left of it is never
            // overestimated.
            let lease_start = self.now();
            let locked = match self.lock(&row).await {
                Ok(locked) => locked,
                Err(err) if api_error_token(&err) == Some("error_not_found") => {
                    // Deleted since it was read: find, or make, the row it is now.
                    self.rows.borrow_mut().shift_remove(&row.key);
                    match self.row_to_lock(account).await {
                        Ok(Some(found)) => row = found,
                        _ => return self.stand_down(account, force, "its callback.net row went away"),
                    }
                    continue;
                }
                // A call that failed on its way may still have taken the lock; this install does not hold it either way.
                Err(err) if !is_locked(&err) => {
                    let why = format!("the callback.net lock could not be taken ({})", said(&err, 120));
                    return self.stand_down(account, force, &why);
                }
                Err(_) => match self.wait_for_holder(account, &row, force).await {
                    Round::Done(tokens) => return Ok(tokens),
                    Round::Again => continue,
                },
            };
            match self.renew_locked(account, refresh, &held, &row, &locked, lease_end(lease_start)).await? {
                Round::Done(tokens) => return Ok(tokens),
                Round::Again => {}
            }
        }
        self.stand_down(account, force, &format!("the callback.net lock was not to be had in {MAX_LOCK_ROUNDS} rounds"))
    }

    fn held_elsewhere(&self, row: &Row, account: &AccountRef) -> bool {
        let renewed_from = self.renewed_from.borrow();
        let from = renewed_from.get(&account.downgrade());
        account.with(|a| held_elsewhere(row.blob.as_ref(), a, &self.with.by, from))
    }

    /// Another install is renewing. A token that still works serves this request as it is; only a dead one has to wait for
    /// what the holder stores.
    async fn wait_for_holder(&self, account: &AccountRef, row: &Row, force: bool) -> Round {
        let name = shown(account);
        if !force && !is_token_expired(account.borrow().expires_at) {
            self.log(format!(
                "[TeamRouter] Account \"{name}\": another install is renewing its token; keeping the current one until then"
            ));
            return Round::Done(None);
        }
        let until = self.now() + LOCKED_WAIT_MS;
        while self.now() < until {
            (self.with.sleep)(LOCKED_RECHECK_MS).await;
            let Ok(read) = self.call("GET", row.path(), Value::Null).await else { continue };
            let read = Row::of(&read);
            self.remember(&read);
            if let Some(blob) = read.blob.as_ref().filter(|_| self.held_elsewhere(&read, account)) {
                self.log(format!(
                    "[TeamRouter] Account \"{name}\": renewed on {} while this install waited",
                    writer_of(blob)
                ));
                return Round::Done(Some(Tokens::of(blob)));
            }
        }
        self.log(format!(
            "[TeamRouter] Account \"{name}\": the lock holder stored no renewal in {}s; trying the lock again",
            LOCKED_WAIT_MS / 1000.0
        ));
        Round::Again
    }

    /// The lock is ours: take the row's tokens when another install renewed since, else renew. Releases the lock.
    async fn renew_locked(
        self: &Rc<Self>,
        account: &AccountRef,
        refresh: &Refresh,
        held: &(Option<f64>, TokenPair),
        row: &Row,
        locked: &Value,
        lease_end: f64,
    ) -> Result<Round> {
        let name = shown(account);
        let current = Row::of(locked);
        self.remember(&current);
        let blob = current.blob.as_ref();
        if let Some(blob) = blob.filter(|_| current.deleted_at.is_none() && self.held_elsewhere(&current, account)) {
            self.unlock(row, lease_end).await;
            self.log(format!(
                "[TeamRouter] Account \"{name}\": already renewed on {}; taking that token",
                writer_of(blob)
            ));
            return Ok(Round::Done(Some(Tokens::of(blob))));
        }
        let budget_ms = lease_end - STORE_RESERVE_MS - self.now();
        if budget_ms < MIN_REFRESH_BUDGET_MS {
            // The lock call itself ate the lease.
            self.unlock(row, lease_end).await;
            self.log(format!(
                "[TeamRouter] Account \"{name}\": the callback.net lock took too long to answer; trying it again"
            ));
            return Ok(Round::Again);
        }
        let renewed = self.renew(account, refresh, held, Some(budget_ms)).await;
        if let Ok(tokens) = &renewed {
            self.store_renewal(account, tokens, row, current, lease_end).await;
        }
        self.unlock(row, lease_end).await;
        renewed.map(|tokens| Round::Done(Some(tokens)))
    }

    /// Store what the provider answered over the locked row, never over a tombstone.
    async fn store_renewal(
        self: &Rc<Self>,
        account: &AccountRef,
        tokens: &Tokens,
        row: &Row,
        locked: Row,
        lease_end: f64,
    ) {
        let name = shown(account);
        let mut stored = locked;
        if self.now() > lease_end {
            self.log(format!(
                "[TeamRouter] Account \"{name}\": the renewal outlasted the callback.net lock ({LOCK_TIMEOUT_S}s)"
            ));
            // The lock may be another install's by now, and a removal takes it to write its tombstone. Unreadable, the
            // row is written as the lock returned it.
            if let Ok(read) = self.call("GET", row.path(), Value::Null).await {
                stored = Row::of(&read);
                self.remember(&stored);
            }
        }
        if stored.deleted_at.is_some() {
            // This request still gets its token; the pass takes the account out.
            self.log(format!(
                "[TeamRouter] Account \"{name}\" was removed on another install; renewed this once, removing it here"
            ));
            self.sync("tombstone");
            return;
        }
        if let Err(err) = self.patch(&stored, &account.with(described), tokens, false).await {
            self.log(format!(
                "[TeamRouter] callback.net: could not store the renewed token for \"{name}\": {}",
                said(&err, 120)
            ));
        }
    }

    /// The row whose lock orders this account's renewals: its own, or for an account the store does not carry by identity
    /// the one that holds its refresh token. `None` when the store has no copy of the token at all.
    ///
    /// An account without a row gets one, to have a lock. A token minted here is stored in it; any other is not, but
    /// another install may hold the same copy (one config on two machines), so its row starts as a placeholder.
    async fn row_to_lock(&self, account: &AccountRef) -> Result<Option<Row>> {
        let keyed = sync_key_for(&*account.borrow()).is_some();
        let find = || {
            let own = if keyed { self.row_for(&*account.borrow()) } else { None };
            own.or_else(|| self.row_holding(account.borrow().refresh_token.as_deref()))
        };
        if let Some(row) = find() {
            return Ok(Some(row));
        }
        self.list_again().await?;
        let row = find();
        // A dead token is renewed without a lock: no other install can need it.
        if row.is_some() || !keyed || account.with(is_in_error) {
            return Ok(row);
        }
        let (record, tokens) = account.with(|a| (described(a), a.minted.then(|| tokens_held(a))));
        match self.create(&record, tokens.as_ref()).await {
            Ok(Some(_)) => {}
            Ok(None) => self.list_again().await?,
            // The live API also answers a race of two creates with a plain database error: look again before giving up.
            Err(err) => {
                self.list_again().await?;
                return find().map_or(Err(err), |row| Ok(Some(row)));
            }
        }
        Ok(find())
    }

    /// The row that holds this refresh token, whatever account it names.
    fn row_holding(&self, refresh_token: Option<&str>) -> Option<Row> {
        let token = refresh_token.filter(|t| !t.is_empty())?;
        let rows = self.rows.borrow();
        rows.values().find(|row| row.blob.as_ref().is_some_and(|b| b["refreshToken"] == token)).cloned()
    }

    /// No lock, so no renewal: keep a token that still works, and fail for now with one that does not.
    fn stand_down(&self, account: &AccountRef, force: bool, why: &str) -> Result<Option<Tokens>> {
        let name = shown(account);
        if !force && !is_token_expired(account.borrow().expires_at) {
            self.log(format!("[TeamRouter] Account \"{name}\": not renewing, {why}; keeping the current token"));
            return Ok(None);
        }
        self.log(format!(
            "[TeamRouter] Account \"{name}\": not renewing, {why}; it waits for the lock (`teamrouter callback logout` renews without one)"
        ));
        Err(Error::coded(LOCK_UNAVAILABLE, format!("not renewed without the callback.net lock: {why}")))
    }
}

/// A renewal from outside the running proxy, by a CLI command that holds a copy of an account's tokens, through the same
/// lock. `entry` has the shape of a config entry: the tokens, and the identity when it is known.
pub fn refresh_outside_proxy(
    entry: &Value,
    refresh: Refresh,
    force: bool,
    options: SyncOptions,
) -> Promise<Result<Option<Tokens>>> {
    CredentialSync::new(options).coordinate_refresh(AccountRef::new(account_of(entry)), refresh, force)
}
