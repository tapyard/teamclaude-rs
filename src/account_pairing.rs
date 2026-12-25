//! Pairing the config's account list with the running accounts (`src/account-pairing.js`).
//!
//! The two lists are not aligned by position: an entry without a usable credential has no running account, and from
//! there on the same index names two accounts. Using one list's index on the other writes one account's tokens onto
//! another's row, which on a pool of several people's accounts hands a credential to the wrong person. Each entry
//! carries an id of its own instead, copied onto the account built from it (`account_id.rs`), and pairing is that
//! lookup.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use crate::account_id::ensure_account_ids;
use crate::account_manager::{Account, AccountRef, AccountSet};
use crate::config::{
    Live, LiveConfig, RetryOptions, RetryingWriter, Settled, Update, Write, WriteOutcome, atomic_config_update,
    get_config_path,
};
use crate::console::{self, LineFn};
use crate::error::{Error, Result};
use crate::identity::{same_identity, same_org};
use crate::js::truthy;
use crate::js::value::number;
use crate::refresh_token_expiry::{Tokens, set_refresh_token_expiry};
use crate::safe_text::safe_line;

/// The rows of an account list; a missing or malformed one has none.
fn rows(accounts: &Value) -> &[Value] {
    accounts.as_array().map_or(&[], Vec::as_slice)
}

/// The id of a row, when it has one.
fn row_id(row: &Value) -> Option<&str> {
    row["id"].as_str().filter(|id| !id.is_empty())
}

/// The running account built from a config entry. An entry without an id has none: two records that agree on having no
/// id are not the same record.
pub fn manager_account_for(managed: &[AccountRef], entry: &Value) -> Option<AccountRef> {
    let id = row_id(entry)?;
    managed.iter().find(|a| a.borrow().id.as_deref() == Some(id)).cloned()
}

/// The place in the config's list of the entry that the running account at `index` was built from.
pub fn config_index_for(accounts: &Value, managed: &[AccountRef], index: i64) -> Option<usize> {
    let account = managed.get(usize::try_from(index).ok()?)?.borrow();
    let id = account.id.as_deref().filter(|id| !id.is_empty())?;
    rows(accounts).iter().position(|a| row_id(a) == Some(id))
}

/// Whether an entry's token belongs in the config at all. An API-key account's credential is its key, and a copy of it
/// in `accessToken` would win over a key rotated later; an `importFrom` entry leaves its token in that file on
/// purpose.
fn owns_inline_token(entry: &Value) -> bool {
    entry["type"] == "oauth" && !truthy(&entry["importFrom"])
}

// ── Additions and removals not yet on disk ───────────────────

/// Remember that the operator removed an entry in this process. To a save, a row that is on disk and not in memory is
/// one another process added, which it keeps; without this the save that deletes an account would bring it back.
pub fn mark_account_removed(config: &Live, id: Option<&str>) {
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        config.removed.borrow_mut().insert(id.into());
    }
}

/// The ids removed whose save has not landed.
pub fn removed_account_ids(config: &Live) -> HashSet<String> {
    config.removed.borrow().clone()
}

/// Forget the removals, once a save has written a list without them.
pub fn clear_removed_account_ids(config: &Live) {
    config.removed.borrow_mut().clear();
}

/// Remember that an account was added in memory, so that a reload which reads the file before its save does not take it
/// for one another process removed.
pub fn mark_account_added(config: &Live, id: Option<&str>) {
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        config.added.borrow_mut().insert(id.into());
    }
}

/// The ids added whose save has not landed.
pub fn added_account_ids(config: &Live) -> HashSet<String> {
    config.added.borrow().clone()
}

/// Forget the additions, once a save has written a list with them.
pub fn clear_added_account_ids(config: &Live) {
    config.added.borrow_mut().clear();
}

// ── The list a save writes ───────────────────────────────────

/// Which disk row each config entry is merged over: config index → disk index, a row for at most one entry.
///
/// Evidence before guesses, in four passes over the list: the id, the account UUID with an organization both name, the
/// UUID alone, then the identity rule, which can fall back to the name. Claiming takes the row away from everyone else,
/// and its `importFrom` names the file an entry reads its credential from at the next start, so a claim by a namesake
/// would point one account at another's credentials. A row the operator removed is claimed by nobody.
fn claim_disk_rows(accounts: &[Value], disk: &[Value], removed: &HashSet<String>) -> HashMap<usize, usize> {
    let has_uuid = |row: &Value| truthy(&row["accountUuid"]);
    type Rule<'a> = &'a dyn Fn(&Value, &Value) -> bool;
    let passes: [Rule; 4] = [
        &|entry, row| row_id(entry).is_some() && row_id(row) == row_id(entry),
        &|entry, row| {
            has_uuid(entry) && row["accountUuid"] == entry["accountUuid"] && same_org(row, entry) == Some(true)
        },
        &|entry, row| has_uuid(entry) && has_uuid(row) && same_identity(row, entry),
        &|entry, row| same_identity(row, entry),
    ];
    let mut taken: HashSet<usize> = disk
        .iter()
        .enumerate()
        .filter(|(_, row)| row_id(row).is_some_and(|id| removed.contains(id)))
        .map(|(d, _)| d)
        .collect();
    let mut row_for = HashMap::new();
    for matches in passes {
        for (i, entry) in accounts.iter().enumerate() {
            if row_for.contains_key(&i) {
                continue;
            }
            if let Some(d) = (0..disk.len()).find(|d| !taken.contains(d) && matches(entry, &disk[*d])) {
                taken.insert(d);
                row_for.insert(i, d);
            }
        }
    }
    row_for
}

/// `{ ...under, ...over }`.
fn spread(under: &Value, over: &Value) -> Value {
    let mut merged = under.as_object().cloned().unwrap_or_default();
    for (key, value) in over.as_object().into_iter().flatten() {
        merged.insert(key.clone(), value.clone());
    }
    Value::Object(merged)
}

fn remove(row: &mut Value, key: &str) {
    if let Some(map) = row.as_object_mut() {
        map.shift_remove(key);
    }
}

/// The account list to write: the config's entries with the live tokens of the accounts built from them, each over its
/// row on disk, so that fields only the disk has survive; then the rows only the disk has, which another process added
/// since the last reload, without those in `removed`.
pub fn merge_accounts_for_save(
    accounts: &Value,
    managed: &[AccountRef],
    disk: &Value,
    removed: &HashSet<String>,
) -> Value {
    let (accounts, disk) = (rows(accounts), rows(disk));
    let row_for = claim_disk_rows(accounts, disk, removed);
    let mut merged: Vec<Value> = accounts
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let on_disk = row_for.get(&i).map(|d| &disk[*d]);
            let account = manager_account_for(managed, entry).filter(|_| owns_inline_token(entry));
            save_entry(entry, account.as_ref().map(|a| a.borrow()).as_deref(), on_disk)
        })
        .collect();

    // A row the merge used is not appended as well: two processes can mint different ids for one row.
    let claimed: HashSet<usize> = row_for.into_values().collect();
    let kept: HashSet<String> = merged.iter().filter_map(row_id).map(str::to_string).collect();
    let foreign = disk.iter().enumerate().filter(|(d, row)| {
        // A row without an id could be the one being removed: nothing would tell.
        !claimed.contains(d) && row_id(row).is_some_and(|id| !kept.contains(id) && !removed.contains(id))
    });
    merged.extend(foreign.map(|(_, row)| row.clone()));
    Value::Array(merged)
}

/// One entry of a save: `live` is its account when that has a token to write, `disk` the row it claimed.
fn save_entry(entry: &Value, live: Option<&Account>, disk: Option<&Value>) -> Value {
    let mut entry = entry.clone();
    if let Some(account) = live {
        entry["accessToken"] = json!(account.credential);
        entry["refreshToken"] = json!(account.refresh_token);
        // NaN is a date the file states and nobody can read. It counts as expired; `null` would mean "unknown".
        if account.expires_at.is_none_or(|at| !at.is_nan()) {
            entry["expiresAt"] = account.expires_at.map_or(Value::Null, number);
        }
    }
    let mut row = match disk {
        None => entry,
        Some(disk) => {
            let mut row = spread(disk, &entry);
            // An import clears the mark on the running entry only; left on disk it would stop the refreshing.
            if entry["longLived"] != Value::Bool(true) {
                remove(&mut row, "longLived");
            }
            // `endsAt` is only ever edited on disk and reaches memory at the next reload, so the row decides both ways.
            match &disk["endsAt"] {
                Value::Null => remove(&mut row, "endsAt"),
                ends_at => row["endsAt"] = ends_at.clone(),
            }
            row
        }
    };
    // The date belongs to the live refresh token, whatever the row said of an earlier one.
    if let Some(account) = live {
        set_refresh_token_expiry(&mut row, account.refresh_token_expires_at);
    }
    row
}

/// Put refreshed tokens on the config entry of the running account at `index`; the entry's place, `None` when no entry
/// has the account's id, and then nothing is written.
pub fn sync_refreshed_tokens(
    accounts: &mut Value,
    managed: &[AccountRef],
    index: i64,
    tokens: &Tokens,
) -> Option<usize> {
    let i = config_index_for(accounts, managed, index)?;
    tokens.write_to(accounts.get_mut(i)?);
    Some(i)
}

// ── A rotation on its way to the disk ────────────────────────

/// Where a row without a refresh token of its own gets its credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceMode {
    pub import_from: Option<String>,
    pub long_lived: bool,
}

impl SourceMode {
    fn of(row: &Value) -> Self {
        Self {
            import_from: row["importFrom"].as_str().map(str::to_string),
            long_lived: row["longLived"] == Value::Bool(true),
        }
    }
}

/// What the account's config row held when a rotation began, copied then: the row itself moves on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotationBaseline {
    pub from: Vec<String>,
    /// Set when the row had no refresh token (an `importFrom` entry).
    pub no_inline: Option<SourceMode>,
}

/// A rotation to be written.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingRotation {
    pub tokens: Tokens,
    /// The refresh tokens the disk row may hold for this write to apply: the one it rotated from, and those it
    /// produced.
    pub accept: HashSet<String>,
    /// Set when the rotation started from a row without one: then it goes only onto a row that still has none and the
    /// same source.
    pub no_inline: Option<SourceMode>,
}

fn inline_token(row: &Value) -> Option<&str> {
    row["refreshToken"].as_str().filter(|t| !t.is_empty())
}

/// The baseline of a rotation: the row's refresh token (`row` is `None` when no row pairs with the account), and
/// `sent`, the one the grant was made with.
pub fn rotation_baseline(row: Option<&Value>, sent: Option<&str>) -> RotationBaseline {
    let inline = row.and_then(inline_token);
    let mut from: Vec<String> = inline.into_iter().map(str::to_string).collect();
    if let Some(sent) = sent.filter(|t| !t.is_empty() && inline != Some(t)) {
        from.push(sent.into());
    }
    RotationBaseline { from, no_inline: row.filter(|_| inline.is_none()).map(SourceMode::of) }
}

/// The write for a new rotation. Put in place of one still pending, it keeps that one's baseline.
pub fn pending_rotation(
    pending: Option<&PendingRotation>,
    baseline: &RotationBaseline,
    tokens: Tokens,
) -> PendingRotation {
    let (mut accept, no_inline) = match pending {
        Some(pending) => (pending.accept.clone(), pending.no_inline.clone()),
        None => (baseline.from.iter().cloned().collect(), baseline.no_inline.clone()),
    };
    accept.extend(tokens.refresh_token.clone().filter(|t| !t.is_empty()));
    PendingRotation { tokens, accept, no_inline }
}

/// Write a rotation onto its account's row on disk, if the row still descends from it. Anything else there is a newer
/// credential (a sign-in, an import) made while the write waited, and is kept. Whether it was written.
pub fn apply_refreshed_tokens(row: &mut Value, pending: &PendingRotation) -> bool {
    let descends = match inline_token(row) {
        Some(inline) => pending.accept.contains(inline),
        None => pending.no_inline.as_ref() == Some(&SourceMode::of(row)),
    };
    if descends {
        pending.tokens.write_to(row);
    }
    descends
}

// ── The server's token persistence ───────────────────────────

/// What the token persistence needs of the running accounts; implemented by the `AccountManager`.
pub trait TokenPool {
    /// `accountManager.accounts`.
    fn accounts(&self) -> Vec<AccountRef>;
    /// `addAccount(entry)`.
    fn add_account(&self, entry: &Value);
    /// `updateAccountTokens(index, tokens)`.
    fn update_account_tokens(&self, index: i64, tokens: &Tokens);
}

/// The writer of rotated tokens, keyed by account.
pub type TokenWriter = RetryingWriter<AccountRef, PendingRotation>;

/// Reload the accounts from disk.
pub type ReloadFn = Rc<dyn Fn() -> LocalBoxFuture<'static, Result<()>>>;

/// How the running server saves tokens: each account's rotated pair goes onto its row by entry id, under the config
/// lock, while that row descends from the rotation. A row that holds another credential is kept and the save is
/// superseded. No row at all while the account is still in the pool is a fault, not a reason to drop the pair: it is
/// said once, and the save is retried.
pub struct TokenPersistence {
    pool: Rc<dyn TokenPool>,
    config: LiveConfig,
    reload: ReloadFn,
    log: LineFn,
    pub writer: Rc<TokenWriter>,
    /// What a superseded save found on disk, for the account to take over.
    superseded_by: Rc<RefCell<Vec<(AccountRef, Tokens)>>>,
}

fn log_name(account: &AccountRef) -> String {
    safe_line(&account.name(), 64)
}

impl TokenPersistence {
    /// `customize` changes the writer's options; `|_| {}` leaves them.
    pub fn new(
        pool: Rc<dyn TokenPool>,
        config: LiveConfig,
        reload: ReloadFn,
        log: Option<LineFn>,
        customize: impl FnOnce(&mut RetryOptions<AccountRef>),
    ) -> Rc<Self> {
        let log = log.unwrap_or_else(|| Rc::new(|line| console::error(line)));
        let superseded_by: Rc<RefCell<Vec<(AccountRef, Tokens)>>> = Rc::default();
        let mut options = RetryOptions::new(|account| format!("refreshed token of \"{}\"", log_name(account)));
        // An account that left the pool has no row to write to.
        let keepers = pool.clone();
        options.keep = Rc::new(move |account| keepers.accounts().contains(account));
        customize(&mut options);
        let save = TokenSave {
            pool: pool.clone(),
            config: config.clone(),
            log: log.clone(),
            superseded_by: superseded_by.clone(),
            no_row_reported: RefCell::default(),
        };
        let save = Rc::new(save);
        let writer = RetryingWriter::new(
            move |account, pending| {
                let save = save.clone();
                Box::pin(async move { save.write(&account, &pending).await })
            },
            options,
        );
        Rc::new(Self { pool, config, reload, log, writer, superseded_by })
    }

    /// The baseline of a rotation beginning now.
    fn baseline_of(&self, account: &AccountRef, sent: Option<&str>) -> RotationBaseline {
        let config = self.config.borrow();
        let row = config_index_for(&config["accounts"], &self.pool.accounts(), account.index());
        rotation_baseline(row.map(|i| &config["accounts"][i]), sent)
    }

    /// Save the pair a grant returned. `sent` is the refresh token it was made with.
    pub fn persist(&self, account: &AccountRef, tokens: &Tokens, sent: &str) -> Write {
        let baseline = self.baseline_of(account, Some(sent));
        self.writer.write_and_report(account.clone(), |pending| pending_rotation(pending, &baseline, tokens.clone()))
    }

    /// Save tokens installed other than by a grant (a reload, the credential store). The baseline is taken before the
    /// config entry moves on to them. `None` when there is no account at `index`.
    pub fn installed(&self, index: i64, tokens: &Tokens) -> Option<Settled<WriteOutcome>> {
        let accounts = self.pool.accounts();
        let account = accounts.get(usize::try_from(index).ok()?)?;
        let baseline = self.baseline_of(account, None);
        sync_refreshed_tokens(&mut self.config.borrow_mut()["accounts"], &accounts, index, tokens);
        Some(self.writer.write(account.clone(), |pending| pending_rotation(pending, &baseline, tokens.clone())))
    }

    /// A grant's save found another credential on disk: the account takes that row's tokens, whatever their expiry (a
    /// reload would keep the retired pair as the newer one), or reloads when the row has no refresh token of its own.
    pub fn superseded(&self, account: &AccountRef) {
        let found = {
            let mut all = self.superseded_by.borrow_mut();
            let at = all.iter().position(|(a, _)| a == account);
            at.map(|at| all.remove(at).1)
        };
        let running = self.pool.accounts();
        let still_there = usize::try_from(account.index()).is_ok_and(|i| running.get(i) == Some(account));
        if let Some(tokens) = found.filter(|t| still_there && t.refresh_token.as_ref().is_some_and(|t| !t.is_empty())) {
            self.pool.update_account_tokens(account.index(), &tokens);
            return;
        }
        let (reloading, log) = ((self.reload)(), self.log.clone());
        tokio::task::spawn_local(async move {
            if let Err(err) = reloading.await {
                log(&format!("[TeamClaude] Reload after a superseded refresh failed: {}", err.message));
            }
        });
    }
}

/// One write of the token persistence.
struct TokenSave {
    pool: Rc<dyn TokenPool>,
    config: LiveConfig,
    log: LineFn,
    superseded_by: Rc<RefCell<Vec<(AccountRef, Tokens)>>>,
    /// Accounts whose missing row was reported.
    no_row_reported: RefCell<AccountSet>,
}

impl TokenSave {
    async fn write(&self, account: &AccountRef, pending: &PendingRotation) -> Result<WriteOutcome> {
        let mut outcome = WriteOutcome::Superseded;
        atomic_config_update(|disk, info| {
            self.pick_up_disk_accounts(disk);
            let id = account.borrow().id.clone().filter(|id| !id.is_empty());
            let row = disk["accounts"]
                .as_array_mut()
                .and_then(|rows| rows.iter_mut().find(|row| id.is_some() && row_id(row) == id.as_deref()));
            let Some(row) = row else { return Err(self.report_no_row(account)) };
            self.no_row_reported.borrow_mut().retain(|a| a != account);
            if !apply_refreshed_tokens(row, pending) {
                (self.log)(&format!(
                    "[TeamClaude] Refreshed token for \"{}\" not saved: its row in {} now holds a different credential (signed in or imported again?), which is kept",
                    log_name(account),
                    get_config_path().display()
                ));
                let mut found = self.superseded_by.borrow_mut();
                found.retain(|(a, _)| a != account);
                found.push((account.clone(), Tokens::of(row)));
                return Ok(Update::Skip);
            }
            outcome = if info.locked { WriteOutcome::Committed } else { WriteOutcome::CommittedUnlocked };
            Ok(Update::Write)
        })
        .await?;
        Ok(outcome)
    }

    /// The error a missing row is retried on. The pair is kept meanwhile, and the account serves on it.
    fn report_no_row(&self, account: &AccountRef) -> Error {
        let first = !self.no_row_reported.borrow().contains(account);
        if first {
            self.no_row_reported.borrow_mut().insert(account);
            (self.log)(&format!(
                "[TeamClaude] ERROR: the refreshed token of \"{}\" cannot be saved: no row in {} carries its entry id. The account keeps serving on it; a restart loads the old token, which is already retired. Sign it in again (teamclaude login) to give it a row.",
                log_name(account),
                get_config_path().display()
            ));
        }
        Error::new("no config row carries its entry id")
    }

    /// Take in accounts another process added to the file, so that the pool serves them. Only additions: the caller is
    /// about to write the tokens that count. A row being removed here is not one.
    fn pick_up_disk_accounts(&self, disk: &mut Value) {
        for row in disk["accounts"].as_array_mut().into_iter().flatten() {
            // `null` or text left by a hand edit is no account.
            if !row.is_object() {
                continue;
            }
            if row_id(row).is_some_and(|id| self.config.removed.borrow().contains(id)) {
                continue;
            }
            {
                let mut config = self.config.borrow_mut();
                if rows(&config["accounts"]).iter().any(|a| same_identity(a, row)) {
                    continue;
                }
                let Some(entries) = config["accounts"].as_array_mut() else { continue };
                entries.push(row.clone());
                // The row may bring an id this list already uses. Then it is given another, on the disk as well, and
                // before the account that carries it is built.
                ensure_account_ids(&mut config["accounts"]);
                if let Some(entry) = rows(&config["accounts"]).last() {
                    row.clone_from(entry);
                }
            }
            self.pool.add_account(row);
        }
    }
}

#[cfg(test)]
mod tests;
