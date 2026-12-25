//! Keeping credentials level with the callback.net store (`src/credential-sync.js`).
//!
//! A pooled OAuth token lives a few days and then needs a sign-in on every machine that holds a copy. With this install
//! signed in (`teamrouter callback login`), each OAuth account's tokens are also kept in the user's store there
//! (`User/Credential`, one row per account), and every signed-in install follows it.
//!
//! - A *pass* (at start, on reload, daily) lists the rows. A row without an account here becomes one; a newer token
//!   replaces the account's; an account renewed here updates its row, or creates one. "Newer" is the later `expiresAt`,
//!   the one field that the token endpoint and the store agree on.
//! - A *token refresh* goes through the row's lock (`refresh.rs`). A refresh rotates the token family, and two installs
//!   renewing one account at once would each kill the other's copy. Signed in, nothing renews a token the store holds
//!   without the lock: not when the store is out of reach, not when the lock stays refused, not a CLI command.
//! - A *removal* leaves a tombstone in the row (`removal.rs`), and the other installs drop the account at their next pass.
//!   An explicit sign-in replaces it and brings the account back everywhere. A pass deletes one older than a week.
//!
//! Only credentials and identity travel: priority, disabled, routing and the order of the list never leave this install.
//! API keys, third-party backends and long-lived logins are not synced.
//!
//! Only a token *minted* here is written: one the token endpoint just issued, by a renewal or an explicit sign-in. Any
//! other may have died while the proxy was down. An account *in error* is never written either, it only reads; a row that
//! still holds the very refresh token upstream rejected is emptied, which means "needs a sign-in" to everybody.
//!
//! Every public call here is a `Promise`: a caller that goes away takes neither a grant nor a write with it, and what
//! must be marked before anything else runs is marked before the call returns.

mod blob;
mod refresh;
mod removal;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use indexmap::IndexMap;
use serde_json::{Value, json};

pub use blob::{
    KEY_PREFIX, decode_blob, encode_blob, entry_from_blob, is_in_error, is_syncable, needs_sign_in, placeholder_blob,
    sync_key_for, tombstone, tombstone_of,
};
pub use refresh::refresh_outside_proxy;
pub use removal::REMOVAL_PENDING_MAX_MS;

use blob::{TokenPair, blob_expiry, described, expiry_of, holds_rejected_token, over_row, revives, supersedes};
use removal::Removal;

use crate::account_manager::{Account, AccountCell, AccountRef, AccountSet};
use crate::account_pairing::TokenPool;
use crate::callback_auth::{CallOptions, api_error_token, callback_call, callback_session_of, load_callback_token};
use crate::clock::{self, Timer, now_ms};
use crate::console::{self, LineFn};
use crate::error::{Error, Result};
use crate::identity::{AccountRecord, same_identity};
use crate::js::promise::{Promise, start};
use crate::js::value::number;
use crate::js::weak_map::WeakMap;
use crate::js::{self, date};
use crate::refresh_token_expiry::{Tokens, known_refresh_token_expiry};
use crate::safe_text::safe_line;

/// How long a taken lock holds off the others. The *taker's* figure decides, so every caller has to name the same one.
const LOCK_TIMEOUT_S: f64 = 30.0;
/// Of the lease, kept back for the clocks: past this, the lock is treated as gone.
const LEASE_SAFETY_MS: f64 = 2_000.0;
/// Lock refused: how often to look again.
const LOCKED_RECHECK_MS: f64 = 5_000.0;
pub const SYNC_INTERVAL_MS: f64 = 24.0 * 3_600_000.0;
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 50;
/// A tombstone this old is deleted; an install that ran no pass in that time never saw it.
pub const TOMBSTONE_TTL_MS: f64 = 7.0 * 24.0 * 3_600_000.0;

/// A call of the store's API.
#[derive(Clone, Debug, PartialEq)]
pub struct ApiCall {
    pub method: &'static str,
    pub path: String,
    pub params: Value,
    /// Answer with the whole envelope (`data` and `paging`).
    pub envelope: bool,
}

pub type ApiFn = Rc<dyn Fn(ApiCall) -> LocalBoxFuture<'static, Result<Value>>>;

/// What a sync works with; the real things, unless a test puts others in.
pub struct SyncOptions {
    pub pool: Rc<dyn TokenPool>,
    /// Admit an account the store holds (config, disk, manager); its index, `None` when refused.
    pub add_account: Rc<dyn Fn(Value) -> Option<i64>>,
    /// Remove an account the store says is gone (config, disk, manager).
    pub evict_account: Rc<dyn Fn(&AccountRef)>,
    pub api: ApiFn,
    pub is_signed_in: Rc<dyn Fn() -> LocalBoxFuture<'static, Result<bool>>>,
    /// Which callback.net sign-in this install is under (`callback_session_of`).
    pub session: Rc<dyn Fn() -> LocalBoxFuture<'static, Result<Option<String>>>>,
    pub log: LineFn,
    pub now: Rc<dyn Fn() -> f64>,
    pub sleep: Rc<dyn Fn(f64) -> LocalBoxFuture<'static, ()>>,
    /// This install's name, as it signs the rows it writes.
    pub by: String,
}

impl SyncOptions {
    pub fn new(pool: Rc<dyn TokenPool>, add_account: Rc<dyn Fn(Value) -> Option<i64>>) -> Self {
        Self {
            pool,
            add_account,
            evict_account: Rc::new(|_| {}),
            api: Rc::new(|call| {
                Box::pin(async move {
                    let options = CallOptions { envelope: call.envelope, ..CallOptions::default() };
                    callback_call(call.method, &call.path, Some(&call.params), &options).await
                })
            }),
            is_signed_in: Rc::new(|| {
                std::future::ready(load_callback_token().map(|token| token.is_some())).boxed_local()
            }),
            session: Rc::new(|| {
                std::future::ready(load_callback_token().map(|token| callback_session_of(token.as_ref()))).boxed_local()
            }),
            log: Rc::new(|line| console::log(line)),
            now: Rc::new(now_ms),
            sleep: Rc::new(|ms| Box::pin(clock::sleep(ms))),
            by: rustix::system::uname().nodename().to_string_lossy().into_owned(),
        }
    }

    /// For a CLI command, which has no running accounts.
    pub fn without_accounts() -> Self {
        Self::new(Rc::new(NoAccounts), Rc::new(|_| None))
    }
}

struct NoAccounts;

impl TokenPool for NoAccounts {
    fn accounts(&self) -> Vec<AccountRef> {
        Vec::new()
    }
    fn add_account(&self, _entry: &Value) {}
    fn update_account_tokens(&self, _index: i64, _tokens: &Tokens) {}
}

/// A row of the store.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    id: String,
    key: String,
    blob: Option<Value>,
    /// When the row is a tombstone.
    deleted_at: Option<f64>,
}

impl Row {
    fn of(r: &Value) -> Self {
        Self {
            id: js::string_of(&r["User_Credential__"]),
            key: js::string_of(&r["Key"]),
            blob: decode_blob(&r["Data"]),
            deleted_at: tombstone_of(&r["Data"]),
        }
    }

    /// The row a write answered with, which holds what was written.
    fn written(answer: &Value, data: &str) -> Self {
        Self { blob: decode_blob(&json!(data)), deleted_at: tombstone_of(&json!(data)), ..Self::of(answer) }
    }

    fn path(&self) -> String {
        format!("User/Credential/{}", self.id)
    }
}

/// What a pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncResult {
    pub signed_in: bool,
    pub adopted: usize,
    pub pushed: usize,
    pub created: usize,
    pub added: usize,
    pub evicted: usize,
    pub expired: usize,
    pub emptied: usize,
    pub rows: usize,
}

type Pass = Promise<Result<SyncResult>>;

/// The sync of one install. See the module's documentation.
pub struct CredentialSync {
    with: SyncOptions,
    /// What the store holds, as last seen.
    rows: RefCell<IndexMap<String, Row>>,
    /// Removals made here whose tombstone is not written yet, by key. In memory only.
    pending_removals: RefCell<IndexMap<String, Rc<Removal>>>,
    /// The session the last check read, `Some(None)` when the last pass found this install signed out; `None` before any
    /// check.
    last_session: RefCell<Option<Option<String>>>,
    /// Accounts a pass is evicting: their removal is in the store already.
    evicting: RefCell<AccountSet>,
    /// The tokens each account held when the proxy last renewed it, noted once the provider answered. They are used up,
    /// so a row that holds them is behind this install whatever the account holds since.
    renewed_from: RefCell<WeakMap<AccountCell, TokenPair>>,
    syncing: RefCell<Option<Pass>>,
    timer: RefCell<Option<Timer>>,
    last_sync_at: Cell<Option<f64>>,
    last_error: RefCell<Option<String>>,
}

/// `safeLine(err?.message || String(err), max)`.
fn said(err: &Error, max: usize) -> String {
    safe_line(if err.message.is_empty() { &err.name } else { &err.message }, max)
}

fn shown(account: &AccountRef) -> String {
    safe_line(&account.name(), 64)
}

fn lease_end(lease_start: f64) -> f64 {
    lease_start + LOCK_TIMEOUT_S * 1000.0 - LEASE_SAFETY_MS
}

fn is_locked(err: &Error) -> bool {
    api_error_token(err) == Some("error_credential_locked")
}

/// The name of the install that wrote a blob.
fn writer_of(blob: &Value) -> String {
    safe_line(blob["by"].as_str().unwrap_or(""), 48)
}

/// The tokens an account holds, as a row carries them.
fn tokens_held(a: &Account) -> Tokens {
    Tokens {
        access_token: Some(a.credential.clone()),
        refresh_token: a.refresh_token.clone(),
        expires_at: Some(expiry_of(a)),
        refresh_token_expires_at: known_refresh_token_expiry(a.refresh_token_expires_at, now_ms()),
    }
}

impl CredentialSync {
    pub fn new(with: SyncOptions) -> Rc<Self> {
        Rc::new(Self {
            with,
            rows: RefCell::default(),
            pending_removals: RefCell::default(),
            last_session: RefCell::default(),
            evicting: RefCell::default(),
            renewed_from: RefCell::default(),
            syncing: RefCell::default(),
            timer: RefCell::default(),
            last_sync_at: Cell::default(),
            last_error: RefCell::default(),
        })
    }

    /// What status reports.
    pub fn summary(&self) -> Value {
        let rows = self.rows.borrow();
        let count = |f: &dyn Fn(&Row) -> bool| rows.values().filter(|r| f(r)).count();
        json!({
            "lastSyncAt": self.last_sync_at.get().map(number),
            "lastError": *self.last_error.borrow(),
            "rows": count(&|r| r.deleted_at.is_none()),
            "tombstones": count(&|r| r.deleted_at.is_some()),
            "signInNeeded": count(&|r| needs_sign_in(r.blob.as_ref())),
        })
    }

    /// Whether a removal made here is still to be recorded in the store.
    pub fn has_pending_removals(&self) -> bool {
        !self.pending_removals.borrow().is_empty()
    }

    /// Run a pass now and every day from then on.
    pub fn start(self: &Rc<Self>) -> Pass {
        self.stop();
        let weak = Rc::downgrade(self);
        let timer = clock::set_interval(SYNC_INTERVAL_MS, move || {
            if let Some(sync) = weak.upgrade() {
                sync.sync("daily");
            }
        });
        self.timer.replace(Some(timer));
        self.sync("start")
    }

    pub fn stop(&self) {
        if let Some(timer) = self.timer.take() {
            timer.clear();
        }
    }

    fn now(&self) -> f64 {
        (self.with.now)()
    }

    fn log(&self, line: impl AsRef<str>) {
        (self.with.log)(line.as_ref());
    }

    async fn signed_in(&self) -> Result<bool> {
        (self.with.is_signed_in)().await
    }

    async fn call(&self, method: &'static str, path: impl Into<String>, params: Value) -> Result<Value> {
        (self.with.api)(ApiCall { method, path: path.into(), params, envelope: false }).await
    }

    fn remember(&self, row: &Row) {
        self.rows.borrow_mut().insert(row.key.clone(), row.clone());
    }

    /// `this.am.accounts.includes(account)`.
    fn runs(&self, account: &AccountRef) -> bool {
        self.with.pool.accounts().contains(account)
    }

    /// Every row of ours in the store, by key.
    async fn list(&self) -> Result<IndexMap<String, Row>> {
        let mut rows = IndexMap::new();
        for page in 1..=MAX_PAGES {
            let call = ApiCall {
                method: "GET",
                path: "User/Credential".into(),
                params: json!({"results_per_page": PAGE_SIZE, "page_no": page}),
                envelope: true,
            };
            let envelope = (self.with.api)(call).await?;
            let data = envelope["data"].as_array().map_or(&[][..], Vec::as_slice);
            for r in data.iter().filter(|r| r["Key"].as_str().is_some_and(|key| key.starts_with(KEY_PREFIX))) {
                let row = Row::of(r);
                rows.insert(row.key.clone(), row);
            }
            let pages = Some(js::number_of(&envelope["paging"]["page_max"])).filter(|n| !n.is_nan() && *n != 0.0);
            if page as f64 >= pages.unwrap_or(1.0) || data.len() < PAGE_SIZE {
                break;
            }
        }
        Ok(rows)
    }

    async fn list_again(&self) -> Result<()> {
        let rows = self.list().await?;
        self.rows.replace(rows);
        Ok(())
    }

    // ── A pass ───────────────────────────────────────────────

    /// One pass: bring the store and the accounts level. Calls that overlap share one pass. A pass that fails records the
    /// error, and what it did before is not undone.
    pub fn sync(self: &Rc<Self>, reason: &str) -> Pass {
        if let Some(running) = self.syncing.borrow().clone() {
            return running;
        }
        let (sync, reason) = (self.clone(), reason.to_string());
        let pass = start(async move {
            let done = sync.pass(&reason).await;
            sync.syncing.replace(None);
            done
        });
        if pass.result().is_none() {
            self.syncing.replace(Some(pass.clone()));
        }
        pass
    }

    async fn pass(self: &Rc<Self>, reason: &str) -> Result<SyncResult> {
        let mut result = SyncResult::default();
        if !self.signed_in().await? {
            self.rows.borrow_mut().clear();
            // Signed out is a session too: the first sign-in after it is a change.
            self.last_session.replace(Some(None));
            for removal in self.pending() {
                self.abandon_removal(&removal, removal::SIGNED_OUT);
            }
            return Ok(result);
        }
        result.signed_in = true;
        // Before the rows are read, so that this pass already treats the row of a removal given up like any other.
        let session = self.read_session().await?;
        for removal in self.pending() {
            if !self.drop_if_session_changed(&removal, session.as_deref()) {
                self.drop_if_lapsed(&removal);
            }
        }
        if let Err(err) = self.reconcile(reason, &mut result).await {
            let why = said(&err, 200);
            self.log(format!("[TeamRouter] callback.net sync ({reason}) failed: {why}"));
            self.last_error.replace(Some(why));
            return Err(err);
        }
        self.last_sync_at.set(Some(self.now()));
        self.last_error.replace(None);
        let SyncResult { adopted, pushed, created, added, evicted, expired, emptied, .. } = result;
        if adopted + pushed + created + added + evicted + expired + emptied > 0 {
            self.log(format!(
                "[TeamRouter] callback.net sync ({reason}): {adopted} adopted, {pushed} updated, {created} stored, {added} added, {evicted} removed, {expired} tombstones expired, {emptied} emptied"
            ));
        }
        Ok(result)
    }

    async fn reconcile(self: &Rc<Self>, reason: &str, result: &mut SyncResult) -> Result<()> {
        self.list_again().await?;
        let mut matched = Vec::new();

        // Every install has had a week to see these.
        for row in self.seen_rows() {
            if row.deleted_at.is_none_or(|at| self.now() - at < TOMBSTONE_TTL_MS) {
                continue;
            }
            self.call("DELETE", row.path(), Value::Null).await?;
            self.rows.borrow_mut().shift_remove(&row.key);
            result.expired += 1;
        }
        result.rows = self.rows.borrow().len();

        for account in self.with.pool.accounts() {
            if sync_key_for(&*account.borrow()).is_none() {
                continue;
            }
            let found = self.row_for(&*account.borrow());
            let (broken, minted, tokens) = account.with(|a| (is_in_error(a), a.minted, tokens_held(a)));
            let Some(row) = found else {
                // Only a token renewed here is stored for the others.
                if !broken && minted {
                    self.create(&account.with(described), Some(&tokens)).await?;
                    result.created += 1;
                }
                continue;
            };
            matched.push(row.key.clone());
            if let Some(at) = row.deleted_at {
                // A sign-in since would have replaced the tombstone, so the account here is a copy to drop.
                self.log(format!(
                    "[TeamRouter] Account \"{}\" was removed on another install ({}); removing it here",
                    shown(&account),
                    date::iso_string(at)
                ));
                self.evicting.borrow_mut().insert(&account);
                (self.with.evict_account)(&account);
                result.evicted += 1;
                continue;
            }
            let blob = row.blob.as_ref();
            if broken {
                if let Some(blob) = blob.filter(|b| account.with(|a| revives(Some(b), a))) {
                    self.adopt(&account, blob, &format!("sync ({reason}), replacing a rejected token"));
                    result.adopted += 1;
                } else if account.with(|a| holds_rejected_token(blob, a)) && self.empty_row(&account, &row).await {
                    result.emptied += 1;
                }
                continue;
            }
            if let Some(blob) = blob.filter(|b| account.with(|a| supersedes(Some(b), a))) {
                self.adopt(&account, blob, &format!("sync ({reason})"));
                result.adopted += 1;
            } else if minted && account.with(|a| is_ahead(blob, a)) {
                self.patch(&row, &account.with(described), &tokens, false).await?;
                result.pushed += 1;
            }
        }

        for row in self.seen_rows() {
            let Some(blob) = row.blob.as_ref().filter(|b| !matched.contains(&row.key) && !needs_sign_in(Some(b)))
            else {
                continue;
            };
            // Matched by key above, so what is left over may still name an account that is here.
            if self.names_a_running_account(blob) || self.is_pending_removal(&row) {
                continue;
            }
            let entry = entry_from_blob(blob);
            let name = safe_line(entry["name"].as_str().unwrap_or(""), 64);
            if (self.with.add_account)(entry).is_none() {
                continue;
            }
            result.added += 1;
            self.log(format!(
                "[TeamRouter] Account \"{name}\" added from callback.net (signed in on {})",
                writer_of(blob)
            ));
        }
        // Once each, without waiting for a held lock: the next pass tries again.
        for removal in self.pending() {
            if self.record_removal(&removal, 0.0).await {
                self.log(format!(
                    "[TeamRouter] Account \"{}\": its removal here is now recorded on callback.net",
                    removal.name
                ));
            }
        }
        Ok(())
    }

    fn seen_rows(&self) -> Vec<Row> {
        self.rows.borrow().values().cloned().collect()
    }

    fn names_a_running_account(&self, blob: &Value) -> bool {
        self.with.pool.accounts().iter().any(|a| same_identity(&*a.borrow(), blob))
    }

    // ── Rows ─────────────────────────────────────────────────

    /// The row of an account: by key, else by the identity its blob carries, for one written from an entry that named the
    /// organization differently.
    fn row_for(&self, account: &impl AccountRecord) -> Option<Row> {
        let rows = self.rows.borrow();
        let by_key = sync_key_for(account).and_then(|key| rows.get(&key));
        let same = |row: &&Row| row.blob.as_ref().is_some_and(|blob| same_identity(blob, account));
        by_key.or_else(|| rows.values().find(same)).cloned()
    }

    /// The row of an account as last seen, else from a fresh list: another install may have made it since the last pass.
    async fn find_row(&self, account: &impl AccountRecord) -> Result<Option<Row>> {
        let seen = self.row_for(account);
        if seen.is_some() {
            return Ok(seen);
        }
        self.list_again().await?;
        Ok(self.row_for(account))
    }

    /// Put a row's tokens on an account. They are not minted here, so they are not pushed back.
    fn adopt(&self, account: &AccountRef, blob: &Value, why: &str) {
        self.log(format!(
            "[TeamRouter] Account \"{}\": taking the token renewed on {} ({why})",
            shown(account),
            writer_of(blob)
        ));
        self.with.pool.update_account_tokens(account.index(), &Tokens::of(blob));
    }

    /// Create a row for a config entry or a described account; without tokens, a placeholder to lock. `None` when another
    /// install created it meanwhile: theirs stands.
    async fn create(&self, account: &Value, tokens: Option<&Tokens>) -> Result<Option<Row>> {
        let (now, by) = (self.now(), &self.with.by);
        let blob = match tokens {
            Some(tokens) => encode_blob(account, tokens, now, by),
            None => placeholder_blob(account, now, by),
        };
        let data = js::stringify(&blob);
        let params = json!({"Key": sync_key_for(account), "Data": data});
        match self.call("POST", "User/Credential", params).await {
            Ok(answer) => {
                let row = Row::written(&answer, &data);
                self.remember(&row);
                Ok(Some(row))
            }
            Err(err) if api_error_token(&err) == Some("error_key_exists") => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Write tokens over a row. What the row says is kept where the account says nothing, except by a sign-in, which is
    /// written as its entry stands: a plan field it no longer reads goes from the row too.
    async fn patch(&self, row: &Row, account: &Value, tokens: &Tokens, sign_in: bool) -> Result<Row> {
        let account = if sign_in { account.clone() } else { over_row(row.blob.as_ref(), account) };
        self.overwrite(row, &encode_blob(&account, tokens, self.now(), &self.with.by)).await
    }

    async fn overwrite(&self, row: &Row, contents: &Value) -> Result<Row> {
        let data = js::stringify(contents);
        let answer = self.call("PATCH", row.path(), json!({"Data": data})).await?;
        let fresh = Row::written(&answer, &data);
        self.remember(&fresh);
        Ok(fresh)
    }

    // ── What happens to an account here ──────────────────────

    /// Tokens changed on this install. The row follows only when they were minted here: tokens from a reload or from the
    /// store itself do not travel, and a sign-in is stored by `store_sign_in`.
    pub fn on_local_tokens(self: &Rc<Self>, index: i64, tokens: &Tokens) -> Promise<()> {
        let account = usize::try_from(index).ok().and_then(|i| self.with.pool.accounts().get(i).cloned());
        let stated = |token: &Option<String>| token.as_ref().is_some_and(|t| !t.is_empty());
        let account = account.filter(|account| {
            stated(&tokens.access_token)
                && stated(&tokens.refresh_token)
                && account.with(|a| sync_key_for(a).is_some() && !is_in_error(a) && a.minted)
        });
        let Some(account) = account else { return Promise::resolved(()) };
        let (sync, tokens) = (self.clone(), tokens.clone());
        start(async move {
            if !matches!(sync.signed_in().await, Ok(true)) {
                return;
            }
            if let Err(err) = sync.store_tokens(&account, &tokens).await {
                sync.log(format!(
                    "[TeamRouter] callback.net: could not store the new token for \"{}\": {}",
                    shown(&account),
                    said(&err, 160)
                ));
            }
        })
    }

    async fn store_tokens(&self, account: &AccountRef, tokens: &Tokens) -> Result<()> {
        let row = self.row_for(&*account.borrow());
        let record = account.with(described);
        let Some(row) = row else {
            self.create(&record, Some(tokens)).await?;
            return Ok(());
        };
        if row.deleted_at.is_some() {
            return Ok(());
        }
        if let Some(blob) = &row.blob {
            let echo = blob["accessToken"].as_str() == tokens.access_token.as_deref();
            // An emptied row is never ahead. One that is comes here with the next pass.
            let ahead = !needs_sign_in(Some(blob)) && tokens.expires_at.is_some_and(|at| blob_expiry(blob) > at);
            if echo || ahead {
                return Ok(());
            }
        }
        self.patch(&row, &record, tokens, false).await.map(|_| ())
    }

    /// An account went into error here. Before it waits for a sign-in, look at its row: another install may have stored a
    /// newer token, which is adopted and puts the account back. Whether one was.
    pub fn on_account_error(self: &Rc<Self>, account: &AccountRef) -> Promise<bool> {
        if sync_key_for(&*account.borrow()).is_none() {
            return Promise::resolved(false);
        }
        let (sync, account) = (self.clone(), account.clone());
        start(async move {
            if !matches!(sync.signed_in().await, Ok(true)) {
                return false;
            }
            sync.look_for_newer(&account).await.unwrap_or_else(|err| {
                sync.log(format!(
                    "[TeamRouter] callback.net: could not look for a newer token for \"{}\": {}",
                    shown(&account),
                    said(&err, 160)
                ));
                false
            })
        })
    }

    async fn look_for_newer(&self, account: &AccountRef) -> Result<bool> {
        let record = account.with(described);
        let Some(row) = self.find_row(&record).await? else { return Ok(false) };
        let row = Row::of(&self.call("GET", row.path(), Value::Null).await?);
        self.remember(&row);
        // Removed elsewhere: the next pass takes it out. Recovered or gone meanwhile: nothing to do.
        if row.deleted_at.is_some() || !account.with(is_in_error) || !self.runs(account) {
            return Ok(false);
        }
        let blob = row.blob.as_ref();
        if let Some(blob) = blob.filter(|b| account.with(|a| revives(Some(b), a))) {
            self.adopt(account, blob, "its own token was rejected");
            return Ok(true);
        }
        if account.with(|a| holds_rejected_token(blob, a)) {
            self.empty_row(account, &row).await;
        }
        Ok(false)
    }

    /// Empty a row that holds the refresh token rejected here, so that no install takes it. Under the row's lock, and only
    /// if the row still holds that token then: another install may be renewing, or have stored a working one since, and
    /// that is adopted. Whether the row was emptied.
    async fn empty_row(&self, account: &AccountRef, row: &Row) -> bool {
        let name = shown(account);
        let lease_start = self.now();
        let locked = match self.lock(row).await {
            Ok(locked) => locked,
            Err(err) => {
                // Held: another install is renewing, and what it stores settles it.
                if !is_locked(&err) {
                    self.log(format!(
                        "[TeamRouter] callback.net: could not lock \"{name}\" to mark it as needing a sign-in: {}",
                        said(&err, 120)
                    ));
                }
                return false;
            }
        };
        let emptied = self.empty_locked_row(account, Row::of(&locked)).await.unwrap_or_else(|err| {
            self.log(format!(
                "[TeamRouter] callback.net: could not mark \"{name}\" as needing a sign-in: {}",
                said(&err, 120)
            ));
            false
        });
        self.unlock(row, lease_end(lease_start)).await;
        emptied
    }

    async fn empty_locked_row(&self, account: &AccountRef, current: Row) -> Result<bool> {
        self.remember(&current);
        let blob = current.blob.as_ref().filter(|_| current.deleted_at.is_none());
        let Some(rejected) = blob.filter(|b| account.with(|a| holds_rejected_token(Some(b), a))) else {
            if let Some(blob) = blob.filter(|b| account.with(|a| revives(Some(b), a)) && self.runs(account)) {
                self.adopt(account, blob, "stored while its own token was being rejected");
            }
            return Ok(false);
        };
        // No date: the mark holds no refresh token for one to describe.
        let mark =
            Tokens { refresh_token: Some(String::new()), refresh_token_expires_at: None, ..Tokens::of(rejected) };
        self.patch(&current, &account.with(described), &mark, false).await?;
        self.log(format!(
            "[TeamRouter] Account \"{}\": its token on callback.net was rejected; emptied it there, so it waits for a sign-in or an install with a working token",
            shown(account)
        ));
        Ok(true)
    }

    /// An explicit sign-in (`login`, `import`): the row takes the entry's tokens whatever it held, a tombstone included,
    /// which brings a removed account back everywhere. Whether the store was written; never for an entry the sync does not
    /// carry, such as a long-lived login.
    pub fn store_sign_in(self: &Rc<Self>, entry: &Value) -> Promise<Result<bool>> {
        let Some(key) = sync_key_for(entry) else { return Promise::resolved(Ok(false)) };
        // Newer than a removal still pending here, whose tombstone the next pass would write over this sign-in.
        self.pending_removals.borrow_mut().retain(|k, removal| *k != key && !same_identity(&removal.account, entry));
        let (sync, entry) = (self.clone(), entry.clone());
        start(async move {
            if !sync.signed_in().await? {
                return Ok(false);
            }
            let mut tokens = Tokens::of(&entry);
            let stated = |token: &Option<String>| token.as_ref().is_some_and(|t| !t.is_empty());
            if !stated(&tokens.access_token) || !stated(&tokens.refresh_token) {
                return Ok(false);
            }
            tokens.expires_at = Some(js::number_of(&entry["expiresAt"])).filter(|at| !at.is_nan()).or(Some(0.0));
            sync.list_again().await?;
            match sync.row_for(&entry) {
                Some(row) => sync.patch(&row, &entry, &tokens, true).await.map(|_| true),
                None => sync.create(&entry, Some(&tokens)).await.map(|_| true),
            }
        })
    }
}

/// Whether a row should take what an account holds: its token is newer, or the row is ours and holds none this version
/// can read or use.
fn is_ahead(blob: Option<&Value>, account: &Account) -> bool {
    blob.is_none_or(|b| blob_expiry(b) < expiry_of(account) || needs_sign_in(Some(b)))
}

#[cfg(test)]
mod tests;
