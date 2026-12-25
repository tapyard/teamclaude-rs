//! What keeps the running accounts, the config and the callback.net store in step (`src/index.js`, 540–625).

use std::rc::Rc;

use serde_json::Value;

use super::Parts;
use crate::account_id::ensure_account_ids;
use crate::account_manager::{AccountManager, AccountRef, RefreshCoordinator};
use crate::account_pairing::{TokenPersistence, config_index_for, mark_account_removed, sync_refreshed_tokens};
use crate::config::{LiveConfig, Update, atomic_config_update};
use crate::console_error;
use crate::credential_sync::{CredentialSync, SyncOptions};
use crate::error::Result;
use crate::identity::same_identity;
use crate::js::promise::start;

/// Change the file without anybody waiting for it; `failed` starts the line about an error.
fn save_later(change: impl FnOnce(&mut Value) -> Update + 'static, failed: String) {
    start(async move {
        if let Err(err) = atomic_config_update(|disk, _| Ok(change(disk))).await {
            console_error!("[TeamRouter] {failed}: {}", err.message);
        }
    });
}

/// Take in an account that comes from the store and not from this install's config: into the config, the pool and the
/// file. Its index, `None` when there is one of that identity.
fn admit(config: &LiveConfig, manager: &Rc<AccountManager>, entry: Value) -> Option<i64> {
    let entry = {
        let config = &mut *config.borrow_mut();
        let known = |rows: &Value| rows.as_array().is_some_and(|rows| rows.iter().any(|a| same_identity(a, &entry)));
        if known(&config["accounts"]) || manager.list().iter().any(|a| same_identity(&*a.borrow(), &entry)) {
            return None;
        }
        config["accounts"].as_array_mut()?.push(entry);
        ensure_account_ids(&mut config["accounts"]);
        config["accounts"].as_array()?.last()?.clone()
    };
    let index = manager.add_account(&entry);
    save_later(
        move |disk| {
            let Some(rows) = disk["accounts"].as_array_mut() else { return Update::Skip };
            if !rows.iter().any(|a| same_identity(a, &entry)) {
                rows.push(entry);
            }
            Update::Write
        },
        "Failed to save an account added from callback.net".into(),
    );
    Some(index)
}

/// The reverse, for an account the store says was removed on another install. The way the TUI removes one.
fn evict(config: &LiveConfig, manager: &Rc<AccountManager>, account: &AccountRef) {
    let running = manager.list();
    let Some(index) = running.iter().position(|a| a == account) else { return };
    let index = index as i64;
    let entry = config_index_for(&config.borrow()["accounts"], &running, index);
    let entry_id = entry.and_then(|i| config.borrow()["accounts"][i]["id"].as_str().map(str::to_string));
    manager.remove_account(index);
    if let Some(i) = entry {
        mark_account_removed(config, entry_id.as_deref());
        if let Some(entries) = config.borrow_mut()["accounts"].as_array_mut() {
            entries.remove(i);
        }
    }
    let (gone, failed) = (account.clone(), format!("Failed to save the removal of \"{}\"", account.name()));
    save_later(
        move |disk| {
            if let Some(rows) = disk["accounts"].as_array_mut() {
                rows.retain(|row| match &entry_id {
                    Some(id) => row["id"].as_str() != Some(id),
                    None => !same_identity(row, &*gone.borrow()),
                });
            }
            Update::Write
        },
        failed,
    );
}

/// The sync with callback.net; dormant until this install is signed in there. Every token refresh goes through its lock,
/// every local token change is stored, and a removal here is left there for the other installs to follow.
pub fn credential_sync(config: &LiveConfig, manager: &Rc<AccountManager>) -> Rc<CredentialSync> {
    let (to, pool) = (config.clone(), manager.clone());
    let mut options = SyncOptions::new(manager.clone(), Rc::new(move |entry| admit(&to, &pool, entry)));
    let (from, pool) = (config.clone(), manager.clone());
    options.evict_account = Rc::new(move |account| evict(&from, &pool, account));
    let sync = CredentialSync::new(options);

    let through = sync.clone();
    let coordinator: RefreshCoordinator =
        Rc::new(move |account, refresh, forced| Box::pin(through.coordinate_refresh(account, refresh, forced)));
    manager.set_refresh_coordinator(coordinator);
    // None of these is waited for: the change here is made, and the store follows.
    let told = sync.clone();
    manager.on_account_removed.set(Rc::new(move |account| drop(told.on_account_removed(account))));
    // An account in error looks in the store for a token another install holds.
    let told = sync.clone();
    manager.on_account_error.set(Rc::new(move |account| drop(told.on_account_error(account))));
    sync
}

/// How refreshed tokens reach the file. Upstream has retired the old refresh token by then, so a rotation is saved before
/// the account uses it, a failed write is retried, and a row that holds another credential is left alone.
pub fn token_persistence(parts: &Rc<Parts>) -> Rc<TokenPersistence> {
    let (manager, config) = (&parts.manager, &parts.config);
    let reloading = parts.clone();
    // The sample reloads here without waiting for a reload that is running (docs/differences.md).
    let reload = Rc::new(move || {
        let reload = reloading.reload();
        Box::pin(async move { reload.await.map(|_| ()) }) as futures_util::future::LocalBoxFuture<'static, Result<()>>
    });
    let persistence = TokenPersistence::new(manager.clone(), config.clone(), reload, None, |_| {});

    let saver = persistence.clone();
    manager.token_persister.set(Rc::new(move |account, tokens, sent| saver.persist(account, tokens, sent)));
    let saver = persistence.clone();
    manager.on_token_superseded.set(Rc::new(move |account| saver.superseded(account)));
    let (saver, sync, config) = (persistence.clone(), parts.credential_sync.clone(), config.clone());
    let pool = Rc::downgrade(manager);
    manager.on_token_refresh.set(Rc::new(move |index, tokens, held| {
        let Some(running) = pool.upgrade().map(|m| m.list()) else { return };
        if usize::try_from(index).ok().and_then(|i| running.get(i)).is_none() {
            return;
        }
        if held.is_some() {
            // Saved, or being saved, by the persister: only the entry in memory follows, for the next save of the TUI.
            sync_refreshed_tokens(&mut config.borrow_mut()["accounts"], &running, index, tokens);
        } else {
            saver.installed(index, tokens);
        }
        sync.on_local_tokens(index, tokens);
    }));
    persistence
}
