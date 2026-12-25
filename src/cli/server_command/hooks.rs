//! What the application gives the server to call (`src/index.js`, 1012–1160).

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::Parts;
use crate::claude_resets::{ClaudeRedeemerOptions, ClaudeResetRedeemer};
use crate::clock::now_ms;
use crate::codex_reset_credits::{CodexRedeemerOptions, ResetCreditRedeemer};
use crate::codex_reset_policy::Standing;
use crate::compact_before_switch::compact_before_switch_status;
use crate::config::atomic_config_update;
use crate::config_ops::{Priority, remove_account, set_account_cordoned, set_account_disabled, set_account_priority};
use crate::error::Result;
use crate::js::value::number;
use crate::js::{self, date::iso_string};
use crate::reset_actions::{ResetActions, create_reset_actions};
use crate::server::{DEFAULT_UPSTREAM, Hooks, RedeemOutcome};
use crate::warmup_schedule::resolve_warmup_config;

/// A change of one account in the config: the config, the account as named, the new value, the whole request.
type Edit = fn(&mut Value, &str, &Value, &Value) -> Result<Value>;

/// Make `edit` a hook. It writes under the config lock, so that an edit of the TUI at the same time is not lost and a
/// refused one leaves the file alone. The route reloads afterwards, which is what makes the change live; not here, so
/// that a failed reload can be told from a refused write.
fn account_edit(edit: Edit) -> Rc<dyn Fn(String, Value, Value) -> LocalBoxFuture<'static, Result<Value>>> {
    Rc::new(move |account, value, request| {
        Box::pin(async move {
            let mut result = Value::Null;
            atomic_config_update(|disk, _| {
                result = edit(disk, &account, &value, &request)?;
                Ok(())
            })
            .await?;
            Ok(result)
        })
    })
}

fn edit_priority(disk: &mut Value, account: &str, value: &Value, request: &Value) -> Result<Value> {
    let place = match request["place"].as_str() {
        Some("first") => Priority::First,
        Some("last") => Priority::Last,
        _ => Priority::At(value),
    };
    let (name, priority) = set_account_priority(disk, account, place, request["org"].as_str())?;
    Ok(json!({"name": name, "priority": number(priority)}))
}

fn edit_disabled(disk: &mut Value, account: &str, value: &Value, request: &Value) -> Result<Value> {
    let (name, disabled) = set_account_disabled(disk, account, value, request["org"].as_str())?;
    Ok(json!({"name": name, "disabled": disabled}))
}

fn edit_cordoned(disk: &mut Value, account: &str, value: &Value, request: &Value) -> Result<Value> {
    let (name, cordoned) = set_account_cordoned(disk, account, value, request["org"].as_str())?;
    Ok(json!({"name": name, "cordoned": cordoned}))
}

fn edit_remove(disk: &mut Value, account: &str, _: &Value, request: &Value) -> Result<Value> {
    let name = remove_account(disk, account, request["org"].as_str())?;
    Ok(json!({"name": name, "removed": true}))
}

/// Who spends the free resets of Claude and Codex accounts.
pub struct Redeemers {
    codex: Rc<ResetCreditRedeemer>,
    claude: Rc<ClaudeResetRedeemer>,
    pub actions: Rc<ResetActions>,
}

impl Redeemers {
    /// Both read the switch and the limits off the shared config at each refusal.
    pub fn new(parts: &Parts) -> Self {
        let manager = &parts.manager;
        let config = Some(parts.config.clone());
        let codex = ResetCreditRedeemer::new(
            manager.clone(),
            CodexRedeemerOptions { config: config.clone(), ..CodexRedeemerOptions::default() },
        );
        let claude = ClaudeResetRedeemer::new(
            manager.clone(),
            ClaudeRedeemerOptions { config, ..ClaudeRedeemerOptions::default() },
        );
        let actions = create_reset_actions(manager.clone(), claude.clone(), codex.clone(), None);
        Self { codex, claude, actions }
    }

    fn install(&self, hooks: &Hooks) {
        let redeemer = self.claude.clone();
        hooks.redeem_claude_reset_for_pool.set(Rc::new(move |accounts, model| {
            let attempt = redeemer.maybe_redeem_for_pool(&accounts, model.as_deref());
            Box::pin(async move {
                let done = attempt.await;
                Ok(RedeemOutcome { redeemed: done.redeemed, available: done.available })
            })
        }));
        let redeemer = self.codex.clone();
        hooks.redeem_codex_reset_for_pool.set(Rc::new(move |accounts, _| {
            let attempt = redeemer.maybe_redeem_for_pool(&accounts);
            Box::pin(async move { Ok(RedeemOutcome { redeemed: attempt.await.redeemed, available: false }) })
        }));
        let redeemer = self.codex.clone();
        // Read-only: nothing here spends a credit.
        hooks
            .describe_auto_redeem
            .set(Rc::new(move |account| redeemer.describe(account).as_ref().map_or(Value::Null, Standing::to_json)));
        hooks.reset_actions.replace(Some(self.actions.clone()));
    }
}

/// What this process is, for status.
pub struct Identity {
    pub version_label: String,
    pub update_available: bool,
    pub started_at: f64,
    /// `proxy.port` as configured.
    pub port: Value,
}

impl Parts {
    /// The hooks that work without a TUI as well.
    pub fn install_hooks(self: &Rc<Self>, hooks: &Hooks, redeemers: &Redeemers, identity: Identity) {
        let parts = self.clone();
        hooks.reload.set(Rc::new(move || Box::pin(parts.reload())));
        let parts = self.clone();
        hooks.persist_accounts.set(Rc::new(move || {
            let parts = parts.clone();
            Box::pin(async move { parts.persist_accounts().await })
        }));
        hooks.local_ai.replace(Some(self.local_ai.clone()));
        hooks.set_account_priority.set(account_edit(edit_priority));
        hooks.set_account_disabled.set(account_edit(edit_disabled));
        hooks.set_account_cordoned.set(account_edit(edit_cordoned));
        hooks.remove_account.set(account_edit(edit_remove));
        redeemers.install(hooks);
        let parts = self.clone();
        hooks.probe_quota.set(Rc::new(move || parts.probe_all()));
        let config = self.config.clone();
        // The schedule was read when the warmer took it.
        hooks.get_quota_extra.set(Rc::new(
            move || json!({"warmup": resolve_warmup_config(&config.borrow(), now_ms()).unwrap_or_default()}),
        ));
        let (parts, codex) = (self.clone(), redeemers.codex.clone());
        hooks.get_status_extra.set(Rc::new(move || parts.status_extra(&codex, &identity)));
    }

    /// The probe somebody asked for: every account, and the profiles too.
    pub fn probe_all(&self) -> LocalBoxFuture<'static, Result<()>> {
        let probing = self.prober.probe_all(true);
        Box::pin(async move {
            probing.await;
            Ok(())
        })
    }

    /// Read off the live objects at each call.
    fn status_extra(&self, codex: &ResetCreditRedeemer, identity: &Identity) -> Value {
        let config = self.config.borrow();
        let upstream =
            if js::truthy(&config["upstream"]) { config["upstream"].clone() } else { json!(DEFAULT_UPSTREAM) };
        let blocked = if config["blockedModels"].is_array() { config["blockedModels"].clone() } else { json!([]) };
        json!({
            "redeemPolicy": codex.policy_status(),
            "blockedModels": blocked,
            "compactBeforeSwitch":
                compact_before_switch_status(&config["compactBeforeSwitch"], Some(&self.manager.compact_asks.borrow())),
            "clients": self.client_usage.borrow_mut().export(),
            "usageDimensions": self.dimension_usage.borrow_mut().export(),
            "server": {
                // Clients read here what the server can do, and compare it with versions of the original.
                "version": crate::updater::ORIGINAL_VERSION,
                "versionLabel": identity.version_label,
                "implementation": {"name": crate::updater::CRATE_NAME, "version": crate::updater::current_version()},
                "updateAvailable": identity.update_available,
                "startedAt": iso_string(identity.started_at),
                "uptimeSeconds": number(js::round((now_ms() - identity.started_at) / 1000.0)),
                "port": identity.port,
                // Which process it is, not just that one answers.
                "pid": std::process::id(),
                "upstream": upstream,
                "eventLoop": self.event_loop.status(),
            },
            "callbackSync": self.credential_sync.summary(),
            "localAI": self.local_ai.status(),
            "probe": self.prober.get_status(),
            "warm": self.warmer.get_status(),
        })
    }
}
