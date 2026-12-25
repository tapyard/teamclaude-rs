//! Bringing the running server level with the config file, and writing back what was changed in it (`src/index.js`,
//! 645–870 and 884–906).

use std::rc::Rc;

use serde_json::{Value, json};

use super::Parts;
use crate::account_pairing::{
    clear_added_account_ids, clear_removed_account_ids, merge_accounts_for_save, removed_account_ids,
};
use crate::adaptive_distribution::validate_adaptive_config;
use crate::codex_reset_policy::redeem_policy_warnings;
use crate::config::{atomic_config_update, get_config_path, load_config_persisting_ids, reload_upstream_proxy};
use crate::console_error;
use crate::error::Result;
use crate::js::promise::{Promise, start};
use crate::js::{self, truthy};
use crate::server::{Reloaded, reloaded_header_flags};
use crate::sx::SxMode;
use crate::sync_accounts::sync_accounts_from_disk;
use crate::tui::columns::ACCOUNT_SORTS;

/// `config[key] = value`.
fn set(config: &mut Value, key: &str, value: Value) {
    if let Some(map) = config.as_object_mut() {
        map.insert(key.into(), value);
    }
}

/// `config[key] = disk[key]`; a key the file does not have goes away.
fn copy(config: &mut Value, disk: &Value, key: &str) {
    match (config.as_object_mut(), disk.get(key)) {
        (Some(map), Some(value)) => _ = map.insert(key.into(), value.clone()),
        (Some(map), None) => _ = map.shift_remove(key),
        (None, _) => {}
    }
}

/// `value || fallback`.
fn or(value: &Value, fallback: Value) -> Value {
    if truthy(value) { value.clone() } else { fallback }
}

/// `(value || 0) * 1000`.
fn seconds_to_ms(value: &Value) -> f64 {
    if truthy(value) { js::number_of(value) * 1000.0 } else { 0.0 }
}

/// The settings of the file onto the running config. Those read per request, per refusal or per frame are read off
/// this object, so that putting them here is all.
fn take_settings(config: &mut Value, disk: &Value) {
    let disk_proxy = &disk["proxy"];
    if let Some(proxy) = config.get_mut("proxy").filter(|p| p.is_object()) {
        if truthy(disk_proxy) {
            for key in ["clientKeys", "usageDimensions", "sessionDetail", "apiKey"] {
                copy(proxy, disk_proxy, key);
            }
        }
        // Also when the whole section is gone from the file: that asks for these to be off, too.
        for key in ["mcp", "cliproxyApi", "controlPlane"] {
            copy(proxy, disk_proxy, key);
        }
    }
    let copied = [
        "expiryRouting",
        "preferSoonestWeeklyReset",
        "switchOnSessionReset",
        "sessionAdvice",
        "advisorEligibility",
        "sessionTitles",
        "streamFailover",
        "autoRedeemMinDaysToReset",
        "autoRedeemMaxShare",
        "autoRedeemMaxPerDay",
        "localAI",
    ];
    for key in copied {
        copy(config, disk, key);
    }
    if !disk["switchThreshold"].is_null() {
        copy(config, disk, "switchThreshold");
    }
    let distribute = &disk["distributeSessions"];
    set(config, "distributeSessions", if distribute.is_null() { json!(false) } else { distribute.clone() });
    set(config, "routes", or(&disk["routes"], json!([])));
    set(config, "eventLogging", or(&disk["eventLogging"], json!("hide")));
    set(config, "messageThreads", json!(disk["messageThreads"] == true));
    set(config, "quotaBarPercent", json!(disk["quotaBarPercent"] == true));
    set(config, "quotaBarStretch", json!(disk["quotaBarStretch"] != false));
    let sort = ACCOUNT_SORTS.into_iter().find(|s| disk["accountSort"] == *s).unwrap_or("arranged");
    set(config, "accountSort", json!(sort));
    let mode = if disk["defaultClientMode"] == "base-url" { "base-url" } else { "mitm" };
    set(config, "defaultClientMode", json!(mode));
    set(config, "autoRedeemResets", json!(disk["autoRedeemResets"] == true));
    set(config, "probeDisabledAccounts", json!(disk["probeDisabledAccounts"] == true));
    let blocked = if disk["blockedModels"].is_array() { disk["blockedModels"].clone() } else { json!([]) };
    set(config, "blockedModels", blocked);
}

impl Parts {
    /// Read the config again and apply it without a restart: the TUI's `R`, `POST /teamclaude/reload`, a CLI command
    /// that changed the file. How many accounts were picked up and dropped.
    ///
    /// One reload at a time, each in the order of its call and against the list the previous one left: they wait for a
    /// credential file in the middle, and two pairing rows with a list the other is changing could drop the wrong
    /// account.
    pub fn reload(self: &Rc<Self>) -> Promise<Result<Reloaded>> {
        let parts = self.clone();
        start(async move {
            let _turn = parts.reloading.lock().await;
            parts.read_again().await
        })
    }

    async fn read_again(&self) -> Result<Reloaded> {
        // With any id the file lacked written back: an account picked up here finds its row by it from now on.
        let Some(disk) = load_config_persisting_ids(false).await? else { return Ok(Reloaded::default()) };
        // Before anything goes out: the accounts picked up here ask upstream for their profiles.
        reload_upstream_proxy(&disk);
        let done = sync_accounts_from_disk(&disk, &self.config, &self.manager).await;
        // A `callback login` arrives as a reload, and so does what other installs should learn of an import or a login.
        self.credential_sync.sync("reload");
        self.apply_settings(&disk);
        // A changed block stops the instance, and starts it again when `autoStart` is on.
        self.local_ai.configure(&disk["localAI"], true).await;
        self.apply_request_settings(&disk);
        self.apply_sx(&disk).await;
        self.apply_schedules(&disk)?;
        Ok(done)
    }

    /// Everything before the first wait.
    fn apply_settings(&self, disk: &Value) {
        let adaptive = validate_adaptive_config(&disk["adaptiveDistribution"]);
        let threads_changed = {
            let config = &mut *self.config.borrow_mut();
            let threads = config["messageThreads"] == true;
            if adaptive.is_ok() {
                copy(config, disk, "adaptiveDistribution");
            }
            take_settings(config, disk);
            threads != (config["messageThreads"] == true)
        };
        // Outside the borrow: whatever is said here may be drawn by the TUI, which reads the config.
        let manager = &self.manager;
        manager.set_routes(&or(&disk["routes"], json!([])));
        manager.set_distribute_sessions(&disk["distributeSessions"], true);
        if !disk["switchThreshold"].is_null() {
            manager.switch_threshold.replace(disk["switchThreshold"].clone());
        }
        match adaptive {
            Ok(adaptive) => manager.set_adaptive(&adaptive),
            // Applied, it would turn every adaptive score into NaN.
            Err(err) => console_error!(
                "[TeamRouter] Bad adaptiveDistribution setting in {}, keeping the current one: {}",
                get_config_path().display(),
                err.message
            ),
        }
        manager.set_expiry_routing(&disk["expiryRouting"]);
        manager.set_prefer_soonest_weekly_reset(&disk["preferSoonestWeeklyReset"]);
        manager.set_switch_on_session_reset(&disk["switchOnSessionReset"]);
        manager.set_session_advice(&disk["sessionAdvice"]);
        manager.set_advisor_eligibility(&disk["advisorEligibility"]);
        self.session_titles.configure(&disk["sessionTitles"]);
        // The accounts on the global upstream may report a refusal again, as when their own flag changes.
        if threads_changed {
            for account in manager.list() {
                account.update(|a| a.thread_refusal_reported &= a.upstream.is_some());
            }
        }
        let warnings = redeem_policy_warnings(disk);
        for line in warnings {
            console_error!("{line}");
        }
    }

    /// What the sample applies after the wait for the local instance.
    fn apply_request_settings(&self, disk: &Value) {
        let config = &mut *self.config.borrow_mut();
        copy(config, disk, "compactBeforeSwitch");
        let flags = reloaded_header_flags(disk);
        for (key, value) in flags.as_object().into_iter().flatten() {
            set(config, key, value.clone());
        }
    }

    async fn apply_sx(&self, disk: &Value) {
        let sx = &self.sx;
        let key = Some(&disk["sx"]["apiKey"]).filter(|k| truthy(k)).map(js::string_of);
        let mode = SxMode::parse(disk["sx"]["mode"].as_str());
        if key == *sx.api_key.borrow() && mode == sx.mode.get() {
            return;
        }
        copy(&mut self.config.borrow_mut(), disk, "sx");
        if key.is_some() {
            sx.configure(key.as_deref(), mode).await;
        } else {
            sx.disable();
            sx.set_mode(mode).await;
        }
    }

    /// An error is a warm-up schedule that cannot be read; the one in force stays, and the reload fails.
    fn apply_schedules(&self, disk: &Value) -> Result<()> {
        let probe_ms = seconds_to_ms(&disk["quotaProbeSeconds"]);
        if probe_ms != self.prober.interval_ms() {
            set(&mut self.config.borrow_mut(), "quotaProbeSeconds", or(&disk["quotaProbeSeconds"], json!(0)));
            self.prober.reschedule(probe_ms);
        }
        let schedule = &disk["warmupSchedule"];
        let warm_ms = seconds_to_ms(&disk["warmupSeconds"]);
        if truthy(schedule) {
            self.warmer.reload_schedule(schedule.clone())?;
            let config = &mut *self.config.borrow_mut();
            copy(config, disk, "warmupSchedule");
            set(config, "warmupSeconds", json!(0));
        } else if truthy(&self.config.borrow()["warmupSchedule"]) || warm_ms != self.warmer.interval_ms() {
            self.warmer.reschedule(warm_ms);
            let config = &mut *self.config.borrow_mut();
            set(config, "warmupSeconds", or(&disk["warmupSeconds"], json!(0)));
            if let Some(map) = config.as_object_mut() {
                map.shift_remove("warmupSchedule");
            }
        }
        Ok(())
    }

    // ── Saving ───────────────────────────────────────────────

    /// The account half of a save. On its own for the MCP tools: writing the settings too would put this server's
    /// resolved defaults into a file that never spelled them out.
    fn merge_accounts_onto(&self, disk: &mut Value) {
        let removed = removed_account_ids(&self.config);
        let merged = merge_accounts_for_save(
            &self.config.borrow()["accounts"],
            &self.manager.list(),
            &disk["accounts"],
            &removed,
        );
        set(disk, "accounts", merged);
        // The list being written has no row of the removed, and one of each added.
        clear_removed_account_ids(&self.config);
        clear_added_account_ids(&self.config);
    }

    pub async fn persist_accounts(&self) -> Result<()> {
        atomic_config_update(|disk, _| {
            self.merge_accounts_onto(disk);
            Ok(())
        })
        .await
        .map(|_| ())
    }

    /// A save of the TUI: the accounts and every setting it can change.
    pub async fn save_config(&self) -> Result<()> {
        const TUNABLE: [&str; 13] = [
            "switchThreshold",
            "quotaProbeSeconds",
            "probeDisabledAccounts",
            "warmupSeconds",
            "eventLogging",
            "quotaBarPercent",
            "quotaBarStretch",
            "accountSort",
            "defaultClientMode",
            "autoRedeemResets",
            "blockedModels",
            "sessionTitles",
            "routes",
        ];
        atomic_config_update(|disk, _| {
            self.merge_accounts_onto(disk);
            let config = self.config.borrow();
            if truthy(&config["sx"]) {
                copy(disk, &config, "sx");
            } else if let Some(map) = disk.as_object_mut() {
                map.shift_remove("sx");
            }
            for key in TUNABLE.into_iter().filter(|key| !config[*key].is_null()) {
                copy(disk, &config, key);
            }
            Ok(())
        })
        .await
        .map(|_| ())
    }
}
