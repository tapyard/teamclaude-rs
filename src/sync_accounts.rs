//! Bringing the running accounts level with the config file (`src/sync-accounts.js`).
//!
//! What a reload finds in a row goes to two places: the running account, and the config entry in memory, from which the
//! next save rebuilds the file (`merge_accounts_for_save`, the entry over the row). A field left stale on the entry would
//! win there, and the reload after that save would undo the edit on the running account too.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::account_id::ensure_account_ids;
use crate::account_manager::{
    AccountManager, AccountRef, AccountSet, AccountStatus, account_allows_extra_usage, account_ends_at,
    account_priority, account_routing, account_switch_threshold,
};
use crate::account_pairing::{added_account_ids, config_index_for, removed_account_ids};
use crate::api_credit::account_credit;
use crate::config::Live;
use crate::identity::same_identity;
use crate::js::{self, truthy};
use crate::long_lived::is_long_lived;
use crate::oauth::{ImportOptions, import_credentials};
use crate::refresh_token_expiry::Tokens;
use crate::safe_text::safe_line;
use crate::server::hooks::Reloaded;
use crate::upstream_proxy::local_listener;
use crate::{console_error, console_log};

/// Take a field of the row over: its value when `present`, else no field, so that the saved JSON stays clean.
fn mirror(entry: &mut Value, row: &Value, key: &str, present: bool) {
    let Some(map) = entry.as_object_mut() else { return };
    if present {
        map.insert(key.into(), row[key].clone());
    } else {
        map.shift_remove(key);
    }
}

/// A long-lived login sets `longLived` and drops `importFrom` on disk; an entry that still held the old pair would write
/// it back. Only that login's removal of `importFrom` is mirrored.
fn mirror_credential_source(entry: &mut Value, row: &Value) {
    let long_lived = row["longLived"] == Value::Bool(true);
    mirror(entry, row, "longLived", long_lived);
    if long_lived && !truthy(&row["importFrom"]) {
        mirror(entry, row, "importFrom", false);
    }
}

/// The settings of a row onto its entry.
fn mirror_row_onto_entry(entry: &mut Value, row: &Value) {
    for key in ["upstream", "modelMap", "stripRequestFields", "routing"] {
        mirror(entry, row, key, truthy(&row[key]));
    }
    // As written, not as parsed: the entry keeps the operator's own text.
    for key in ["maxUsage", "maxSpend", "switchThreshold", "credit", "priority", "endsAt"] {
        mirror(entry, row, key, !row[key].is_null());
    }
    mirror(entry, row, "displayOrder", row["displayOrder"].is_number());
    for key in ["messageThreads", "allowExtraUsage", "preferExtraUsage", "afterResets", "localAI"] {
        mirror(entry, row, key, row[key] == Value::Bool(true));
    }
    for key in ["disabled", "cordoned"] {
        mirror(entry, row, key, truthy(&row[key]));
        if truthy(&row[key]) {
            entry[key] = json!(true);
        }
    }
    // Both polarities: `false` is the one that does something.
    mirror(entry, row, "autoRedeemReset", row["autoRedeemReset"].is_boolean());
    mirror_credential_source(entry, row);
}

/// The name of a row in a line of the log.
fn row_name(row: &Value) -> String {
    row.get("name").map_or_else(|| "undefined".into(), js::string_of)
}

/// The config's list, paired with the rows one to one. The list has its own pairing: it is not aligned with the running
/// accounts (`resolve_accounts` drops entries without a credential) and never gets their backfilled organization, so a
/// first match would give one person's entries of two organizations each other's settings.
struct Entries<'a> {
    config: &'a Live,
    claimed: HashSet<usize>,
}

impl Entries<'_> {
    fn claim(&mut self, row: &Value) -> Option<usize> {
        let config = self.config.borrow();
        let entries = config["accounts"].as_array()?;
        // What a hand edit left in the list that is no object is nobody's entry; without a name it would pass for one.
        let is_rows = |entry: &Value| entry.is_object() && same_identity(entry, row);
        let found = (0..entries.len()).find(|i| !self.claimed.contains(i) && is_rows(&entries[*i]))?;
        self.claimed.insert(found);
        Some(found)
    }

    /// Change the entry at `index`.
    fn update(&self, index: usize, f: impl FnOnce(&mut Value)) {
        if let Some(entry) = self.config.borrow_mut()["accounts"].get_mut(index) {
            f(entry);
        }
    }

    /// Whether the entry was read from this very row. The pairing goes by identity, and where that is ambiguous the row
    /// can be another account's, whose name and settings must not land on this entry.
    fn is_of(&self, index: usize, row: &Value) -> bool {
        self.config.borrow()["accounts"][index].get("id") == row.get("id")
    }

    /// Append a row nobody has an entry for. The entry as it stands then: a hand-copied section brings an id the list
    /// already uses, and it gets one of its own before the account that carries it is built.
    fn append(&mut self, row: &Value) -> Value {
        let mut config = self.config.borrow_mut();
        let Some(entries) = config["accounts"].as_array_mut() else { return row.clone() };
        entries.push(row.clone());
        self.claimed.insert(entries.len() - 1);
        ensure_account_ids(&mut config["accounts"]);
        config["accounts"].as_array().and_then(|all| all.last()).cloned().unwrap_or(Value::Null)
    }
}

/// Bring the running accounts and the config in memory level with the config on disk: accounts are added and dropped,
/// settings applied, and credentials taken over where the disk has newer ones.
pub async fn sync_accounts_from_disk(disk: &Value, config: &Live, manager: &AccountManager) -> Reloaded {
    let mut added = 0;
    // One to one as well, by account and organization.
    let mut claimed = AccountSet::default();
    let mut entries = Entries { config, claimed: HashSet::new() };
    // The TUI's remove changes memory first and saves second. A row that names a removal not saved yet is that removal,
    // not a new account.
    let removed = removed_account_ids(config);
    let rows = disk["accounts"].as_array().map_or(&[][..], Vec::as_slice);
    for row in rows.iter().filter(|row| row.is_object()) {
        if row["id"].as_str().is_some_and(|id| !id.is_empty() && removed.contains(id)) {
            continue;
        }
        let account = manager.list().into_iter().find(|a| !claimed.contains(a) && same_identity(&*a.borrow(), row));
        let entry = entries.claim(row);
        let Some(account) = account else {
            admit(row, entry, &mut entries, manager);
            if let Some(newest) = manager.list().last() {
                claimed.insert(newest);
            }
            added += 1;
            continue;
        };
        claimed.insert(&account);
        apply_row(row, entry, &account, &entries, manager);
        take_credentials(row, &account, manager).await;
    }
    Reloaded { added, removed: drop_absent(&claimed, config, manager) }
}

/// Start an account for a row without one. That is not always a new one: an entry without a usable credential has no
/// account while the process runs, and gets one here when its credential comes back; pushing another entry for it would
/// grow the list with every reload.
fn admit(row: &Value, entry: Option<usize>, entries: &mut Entries, manager: &AccountManager) {
    let name = row_name(row);
    let Some(index) = entry else {
        // The account is built from the entry as it stands, so that the two pair from the moment they exist.
        manager.add_account(&entries.append(row));
        console_log!("[TeamClaude] Picked up new account \"{name}\" from config");
        return;
    };
    let own = entries.is_of(index, row);
    entries.update(index, |entry| {
        mirror_credential_source(entry, row);
        if own {
            if truthy(&row["name"]) {
                entry["name"] = row["name"].clone();
            }
            mirror_row_onto_entry(entry, row);
        }
    });
    manager.add_account(row);
    console_log!("[TeamClaude] Re-admitting known account \"{name}\" from config");
}

/// What the row says onto its running account and its entry; each value read as `make_account` reads it, so that one
/// refused at startup is refused here, and a removed key returns to its default.
fn apply_row(row: &Value, entry: Option<usize>, account: &AccountRef, entries: &Entries, manager: &AccountManager) {
    let text = |key: &str| row[key].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let or_null = |key: &str| if truthy(&row[key]) { row[key].clone() } else { Value::Null };
    account.update(|a| {
        // An identity learned since, by a login onto an entry that had none.
        a.org_uuid = a.org_uuid.take().or_else(|| text("orgUuid"));
        a.account_uuid = a.account_uuid.take().or_else(|| text("accountUuid"));
        a.org_name = a.org_name.take().or_else(|| text("orgName"));
    });
    if let Some(index) = entry {
        let changes = take_plan_changes(row, index, entries);
        if changes.as_object().is_some_and(|c| !c.is_empty()) {
            manager.update_plan_metadata(account, &changes);
        }
    }
    let was = account.name();
    if let Some(name) = text("name").filter(|name| *name != was) {
        // A session pin names its account, so it follows the rename. So does the entry, or the next save writes the old
        // name back while the routes keep the new one; but only on a rename: a name the TUI has just given the entry is
        // not on disk yet and stays.
        manager.session_pins.borrow_mut().rename(&was, &name);
        account.update(|a| a.name.clone_from(&name));
        if let Some(index) = entry.filter(|i| entries.is_of(*i, row)) {
            entries.update(index, |entry| entry["name"] = json!(name));
        }
    }
    // This process's own address: a port changed on disk takes a restart.
    let listener = local_listener(&entries.config.borrow());
    manager.set_cordoned(account.index(), truthy(&row["cordoned"]));
    let (ends_at, switch_threshold) = (account_ends_at(row), account_switch_threshold(row));
    let extra_usage = account_allows_extra_usage(row);
    account.update(|a| {
        a.priority = account_priority(row);
        a.display_order = row["displayOrder"].as_f64();
        a.max_usage = row["maxUsage"].clone();
        a.ends_at = ends_at;
        a.max_spend = row["maxSpend"].as_f64();
        a.switch_threshold = switch_threshold;
        a.allow_extra_usage = extra_usage;
        a.prefer_extra_usage = extra_usage && row["preferExtraUsage"] == Value::Bool(true);
    });
    manager.set_routing(account.index(), account_routing(row, listener.as_ref()));
    manager.set_credit_config(account.index(), account_credit(row));
    account.update(|a| {
        a.auto_redeem_reset = row["autoRedeemReset"] != Value::Bool(false);
        a.after_resets = row["afterResets"] == Value::Bool(true);
        a.local_ai = row["localAI"] == Value::Bool(true);
        let (upstream, threads) = (text("upstream"), row["messageThreads"] == Value::Bool(true));
        // The line about refused message threads is said once; what it reports on has changed.
        if a.upstream != upstream || a.message_threads != threads {
            a.thread_refusal_reported = false;
        }
        a.upstream = upstream;
        a.message_threads = threads;
        a.model_map = or_null("modelMap");
        a.strip_request_fields = or_null("stripRequestFields");
    });
    if let Some(index) = entry {
        entries.update(index, |entry| mirror_row_onto_entry(entry, row));
    }
    // Enabling clears a stuck error.
    let disabled = truthy(&row["disabled"]);
    if account.borrow().disabled != disabled {
        manager.set_disabled(account.index(), disabled);
    }
}

/// The plan fields that differ between the row and its entry, which takes them over. Only an edit on disk is news: an
/// unchanged field can be older than what a profile read has told the running account.
fn take_plan_changes(row: &Value, index: usize, entries: &Entries) -> Value {
    let mut changes = json!({});
    entries.update(index, |entry| {
        for key in ["organizationType", "rateLimitTier", "seatTier", "hasClaudeMax", "hasClaudePro"] {
            if row.get(key) != entry.get(key) {
                changes[key] = row[key].clone();
                mirror(entry, row, key, row.get(key).is_some());
            }
        }
    });
    changes
}

/// Give the account the row's credential, when that is another and not a staler one.
async fn take_credentials(row: &Value, account: &AccountRef, manager: &AccountManager) {
    if row["type"] == "apikey" {
        take_api_key(row, account, manager);
        return;
    }
    if row["type"] != "oauth" {
        return;
    }
    let imported = if truthy(&row["importFrom"]) {
        match import_credentials(row["importFrom"].as_str().unwrap_or(""), &ImportOptions::default()).await {
            Ok(creds) => Some(creds),
            Err(err) => {
                let name = safe_line(row["name"].as_str().unwrap_or(""), 64);
                console_error!("[TeamClaude] Re-import failed for \"{name}\": {}", err.message);
                return;
            }
        }
    } else {
        None
    };
    // The date of the refresh token rides with the token it describes.
    let source = imported.as_ref().unwrap_or(row);
    let expires_at = Some(&source["expiresAt"]).filter(|at| truthy(at)).map(js::number_of);
    let fresh = Tokens { expires_at, ..Tokens::of(source) };
    let stated = |token: &Option<String>| token.clone().filter(|t| !t.is_empty());
    let Some(access_token) = stated(&fresh.access_token) else { return };
    // Only a login writes `longLived`, so a change of it is a newer credential whatever the expiries say: a year-long
    // token outlasts any ordinary one.
    let long_lived = is_long_lived(row);
    let take = account.with(|a| {
        let mode_changed = a.long_lived != long_lived;
        let refresh_token = if long_lived { None } else { stated(&fresh.refresh_token) };
        let changed = mode_changed || a.credential != access_token || stated(&a.refresh_token) != refresh_token;
        let staler = !mode_changed
            && matches!((fresh.expires_at, a.expires_at), (Some(disk), Some(held)) if held != 0.0 && disk < held);
        changed && !staler
    });
    if !take {
        return;
    }
    account.update(|a| {
        a.long_lived = long_lived;
        if long_lived {
            a.refresh_token = None;
        }
    });
    manager.update_account_tokens(account.index(), &fresh);
    console_log!("[TeamClaude] Refreshed credentials for \"{}\"", safe_line(&account.name(), 64));
}

fn take_api_key(row: &Value, account: &AccountRef, manager: &AccountManager) {
    let key = row["apiKey"].as_str().unwrap_or("");
    if key.is_empty() || account.borrow().credential == key {
        return;
    }
    account.update(|a| {
        a.credential = key.into();
        if a.status == AccountStatus::Error {
            a.status = AccountStatus::Active;
        }
    });
    // The holds were about the old key.
    manager.clear_credential_rejected(account.index());
    manager.clear_billing_rejected(account.index());
    console_log!("[TeamClaude] Updated API key for \"{}\"", safe_line(&account.name(), 64));
}

/// Drop the running accounts which no row claims: they were removed on disk. Not one added in memory whose save has not
/// landed. The last first, so that the places before it stay; the config's entry goes by id, since its place in the list
/// is another. How many were dropped.
fn drop_absent(claimed: &AccountSet, config: &Live, manager: &AccountManager) -> usize {
    let adding = added_account_ids(config);
    let mut dropped = 0;
    let running = manager.list();
    for (i, account) in running.iter().enumerate().rev() {
        let being_added = account.borrow().id.as_ref().is_some_and(|id| adding.contains(id));
        if claimed.contains(account) || being_added {
            continue;
        }
        let entry = config_index_for(&config.borrow()["accounts"], &manager.list(), i as i64);
        console_log!(
            "[TeamClaude] Removed account \"{}\": its config entry is gone from disk",
            safe_line(&account.name(), 64)
        );
        manager.remove_account(i as i64);
        if let (Some(entry), Some(entries)) = (entry, config.borrow_mut()["accounts"].as_array_mut()) {
            entries.remove(entry);
        }
        dropped += 1;
    }
    dropped
}

#[cfg(test)]
mod tests;
