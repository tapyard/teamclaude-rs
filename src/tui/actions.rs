//! What the keys do to the accounts, the settings and the config (`src/tui.js`, 1798–1930, 2003–2133, 2249–2280,
//! 2544–2780).

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Map, Value, json};

use super::columns::{ACCOUNT_SORTS, ORDER_SAVE_DELAY_MS, account_sort_label};
use super::{Mode, Tui, turn};
use crate::abort::{AbortController, AbortSignal};
use crate::account_id::mint_account_id;
use crate::account_manager::{AccountRef, AccountStatus};
use crate::account_pairing::{config_index_for, manager_account_for, mark_account_added, mark_account_removed};
use crate::account_routing::{describe_routing, parse_routing_url, routing_to_url};
use crate::clock::now_ms;
use crate::error::Result;
use crate::identity::{
    api_key_named, can_upsert_oauth_account, find_upsert_target, oauth_identity_fields, same_identity,
    update_account_entry,
};
use crate::login_flow::LoginPrompt;
use crate::provider::{provider_of, upstream_for};
use crate::refresh_token_expiry::{known_refresh_token_expiry, set_refresh_token_expiry};
use crate::safe_text::safe_line;
use crate::status_renderer::format_percent;
use crate::sx::{SxManager, SxMode};
use crate::upstream_proxy::{
    describe_proxy, describe_self_proxy, is_self_proxy, local_listener, parse_proxy_url, proxy_to_url,
    resolve_upstream_proxy, set_upstream_proxy,
};
use crate::{config_ops, js};

/// What a started sign-in is given.
pub struct LoginRequest {
    /// Aborted when the operator closes the panel.
    pub signal: AbortSignal,
    /// Hand over the link once the flow is listening.
    pub on_prompt: Rc<dyn Fn(LoginPrompt)>,
}

/// Which account the browser signed in as.
#[derive(Clone, Debug)]
pub struct LoginOutcome {
    pub name: String,
    pub action: String,
}

/// (Re-)login for a chosen account.
pub type LoginAccount = Rc<dyn Fn(AccountRef, LoginRequest) -> LocalBoxFuture<'static, Result<Option<LoginOutcome>>>>;

/// How `configure` or `set_mode` of sx.org went.
#[derive(Clone, Debug, Default)]
pub struct SxResult {
    pub ok: bool,
    pub error: Option<String>,
    pub proxy: Option<(String, u16)>,
}

/// What the screen asks of the sx.org manager.
pub trait SxControl {
    fn mode(&self) -> String;
    fn api_key(&self) -> Option<String>;
    fn proxy(&self) -> Option<(String, u16)>;
    fn is_provisioned(&self) -> bool;
    fn balance(&self) -> LocalBoxFuture<'static, Option<Value>>;
    fn configure(&self, key: String, mode: String) -> LocalBoxFuture<'static, SxResult>;
    fn set_mode(&self, mode: String) -> LocalBoxFuture<'static, SxResult>;
    fn disable(&self);
}

impl SxControl for Rc<SxManager> {
    fn mode(&self) -> String {
        self.mode.get().as_str().into()
    }

    fn api_key(&self) -> Option<String> {
        self.api_key.borrow().clone()
    }

    fn proxy(&self) -> Option<(String, u16)> {
        self.get_proxy().map(|p| (p.host, p.port))
    }

    fn is_provisioned(&self) -> bool {
        SxManager::is_provisioned(self)
    }

    fn balance(&self) -> LocalBoxFuture<'static, Option<Value>> {
        let sx = self.clone();
        Box::pin(async move { sx.get_balance().await })
    }

    fn configure(&self, key: String, mode: String) -> LocalBoxFuture<'static, SxResult> {
        let sx = self.clone();
        Box::pin(async move { outcome(SxManager::configure(&sx, Some(&key), SxMode::parse(Some(&mode))).await) })
    }

    fn set_mode(&self, mode: String) -> LocalBoxFuture<'static, SxResult> {
        let sx = self.clone();
        Box::pin(async move { outcome(SxManager::set_mode(&sx, SxMode::parse(Some(&mode))).await) })
    }

    fn disable(&self) {
        SxManager::disable(self);
    }
}

fn outcome(o: crate::sx::SxOutcome) -> SxResult {
    SxResult { ok: o.ok, error: o.error, proxy: o.proxy.map(|p| (p.host, p.port)) }
}

pub(super) fn sx_mode_label(mode: &str) -> &'static str {
    match mode {
        "always" => "always",
        "429" => "on 429 only",
        _ => "off",
    }
}

/// A row of the config's account list, for writing.
fn entry_at(config: &mut Value, index: usize) -> Option<&mut Map<String, Value>> {
    config.get_mut("accounts")?.as_array_mut()?.get_mut(index)?.as_object_mut()
}

fn entries(config: &mut Value) -> Option<&mut Vec<Value>> {
    let map = config.as_object_mut()?;
    let list = map.entry("accounts").or_insert_with(|| json!([]));
    if !list.is_array() {
        *list = json!([]);
    }
    list.as_array_mut()
}

/// `name.startsWith(prefix)` over the config's accounts.
fn named_like(accounts: &Value, prefix: &str) -> usize {
    let list = accounts.as_array().into_iter().flatten();
    list.filter(|a| a["name"].as_str().is_some_and(|n| n.starts_with(prefix))).count()
}

impl Tui {
    // ── the config ─────────────────────────────────────

    pub(crate) fn setting(&self, key: &str) -> Value {
        self.config.borrow()[key].clone()
    }

    fn setting_given(&self, key: &str) -> Option<Value> {
        self.config.borrow().get(key).cloned()
    }

    /// `config[key] = value`, `None` for `undefined`.
    pub(crate) fn put_setting(&self, key: &str, value: Option<Value>) {
        let mut config = self.config.borrow_mut();
        let Some(map) = config.as_object_mut() else { return };
        match value {
            Some(value) => _ = map.insert(key.into(), value),
            None => _ = map.shift_remove(key),
        }
    }

    /// Where the config holds the running account at `idx`.
    fn config_index_of(&self, idx: i64) -> Option<usize> {
        let am = self.am.live()?;
        let accounts = self.setting("accounts");
        config_index_for(&accounts, &am.list(), idx)
    }

    async fn save(&self) -> Result<()> {
        turn((self.o.save_config)()).await
    }

    /// Save, and say so when it fails.
    async fn save_or_say(&self, what: &str) -> bool {
        match self.save().await {
            Ok(()) => true,
            Err(err) => {
                self.add_log(&format!("{what}: {}", err.message));
                false
            }
        }
    }

    /// Save after a settings change; when the save fails the old value is put back. The gates are read live off the
    /// same object, so a value that stayed in memory would change the running server while disk said otherwise.
    async fn save_setting(&self, label: &str, revert: impl FnOnce(&Self)) -> bool {
        match self.save().await {
            Ok(()) => true,
            Err(err) => {
                revert(self);
                self.add_log(&format!("Failed to save: {} — {label} left unchanged", err.message));
                self.render(false);
                false
            }
        }
    }

    // ── account operations ─────────────────────────────

    /// The `p` key: probe every OAuth account once, whether or not the periodic probe is on.
    pub(crate) fn do_probe(self: &Rc<Self>) {
        let Some(probe) = self.o.probe_quota.clone() else { return self.add_log("Quota probe unavailable") };
        if self.ui.borrow().probing {
            return;
        }
        let rows = self.am.rows();
        let n = rows.iter().filter(|a| a["type"] == "oauth" && js::truthy(&a["credential"])).count();
        if n == 0 {
            return self.add_log("No OAuth accounts to probe");
        }
        self.ui.borrow_mut().probing = true;
        self.add_log(&format!("Refreshing quota on {n} account{}...", if n == 1 { "" } else { "s" }));
        let tui = self.clone();
        self.run(async move {
            match turn(probe()).await {
                Ok(()) => tui.add_log("Quota refresh complete"),
                Err(err) => tui.add_log(&format!("Quota refresh failed: {}", err.message)),
            }
            tui.ui.borrow_mut().probing = false;
        });
    }

    /// Sign-in for the account under the cursor. The row chooses the provider's sign-in page; the tokens go to
    /// whichever account the browser signed in as, never onto the row that was merely highlighted.
    pub(crate) fn do_login(self: &Rc<Self>, idx: i64) {
        let Some(am) = self.am.live() else { return };
        let Some(account) = am.account(idx) else { return self.add_log("That account is no longer listed") };
        let Some(login) = self.o.login_account.clone() else { return self.add_log("Login unavailable") };
        let (name, kind, id, long_lived) =
            account.with(|a| (a.name.clone(), a.kind.clone(), a.id.clone(), a.long_lived));
        if kind != "oauth" {
            return self.add_log(&format!("\"{name}\" is not an OAuth account — nothing to sign in to"));
        }
        // An `importFrom` row owns no tokens: every reload re-reads the file, so written ones would be ignored.
        let import_from = id.filter(|id| !id.is_empty()).and_then(|id| {
            let config = self.config.borrow();
            let entry = config["accounts"].as_array()?.iter().find(|c| c["id"] == id.as_str())?;
            Some(entry["importFrom"].clone()).filter(js::truthy)
        });
        if let Some(source) = import_from {
            let source = js::string_of(&source);
            return self.add_log(&format!("\"{name}\" reads its tokens from {source} — sign in there instead"));
        }
        // A long-lived account is renewed by its own login; this one would turn it into a refreshing account.
        if long_lived {
            return self.add_log(&format!(
                "\"{name}\" holds a long-lived token; renew it from a shell: teamclaude login --long-lived --name \"{name}\""
            ));
        }
        // One at a time: a second flow would race the first for the browser and the callback port.
        let waiting = self.ui.borrow().logging_in.clone().filter(|n| !n.is_empty());
        if let Some(waiting) = waiting {
            return self.add_log(&format!("Still waiting on the sign-in for \"{waiting}\""));
        }
        self.ui.borrow_mut().logging_in = Some(name.clone());
        let controller = AbortController::new();
        let signal = controller.signal();
        let serial = self.open_login(&name, controller);
        let tui = self.clone();
        self.run(async move {
            let prompted = Rc::downgrade(&tui);
            let request = LoginRequest {
                signal,
                on_prompt: Rc::new(move |prompt| {
                    if let Some(tui) = prompted.upgrade() {
                        tui.login_prompted(serial, prompt);
                    }
                }),
            };
            match turn(login(account, request)).await {
                Ok(Some(o)) if !o.name.is_empty() && o.name != name => tui.add_log(&format!(
                    "Signed in as \"{}\" ({}), not \"{name}\" — that one still needs a login",
                    o.name, o.action
                )),
                Ok(_) => tui.add_log(&format!("Logged in \"{name}\"")),
                // A cancel is the operator's own Esc: one line saying so, not a failure.
                Err(err) if err.name == "AbortError" => tui.add_log(&format!("Sign-in cancelled for \"{name}\"")),
                Err(err) => tui.add_log(&format!("Login failed for \"{name}\": {}", err.message)),
            }
            tui.ui.borrow_mut().logging_in = None;
            if tui.ui.borrow().login.as_ref().is_some_and(|l| l.serial == serial) {
                tui.close_login();
            }
            tui.render(false);
        });
    }

    pub(crate) fn do_sync(self: &Rc<Self>) {
        let tui = self.clone();
        self.run(async move {
            match turn((tui.o.sync_accounts)()).await {
                Ok(result) => {
                    // `{added, removed}` from the server's reload; a bare count reads as additions only.
                    let count = |v: &Value| if js::truthy(v) { js::number_of(v) } else { 0.0 };
                    let (added, removed) = match &result {
                        Value::Number(_) => (count(&result), 0.0),
                        _ => (count(&result["added"]), count(&result["removed"])),
                    };
                    let len = tui.am.len() as i64;
                    {
                        let mut ui = tui.ui.borrow_mut();
                        if ui.sel_idx >= len {
                            ui.sel_idx = (len - 1).max(0);
                        }
                    }
                    if added > 0.0 || removed > 0.0 {
                        tui.add_log(&format!(
                            "Synced from config: +{} account(s), -{} account(s)",
                            js::to_string(added),
                            js::to_string(removed)
                        ));
                    } else {
                        tui.add_log("Config reloaded, credentials refreshed");
                    }
                }
                Err(err) => tui.add_log(&format!("Sync failed: {}", err.message)),
            }
        });
    }

    // ── network settings ───────────────────────────────

    /// Set or clear the egress proxy, applied to the running process as well as saved: the operator is usually here
    /// because requests are failing.
    pub(crate) fn do_set_upstream_proxy(self: &Rc<Self>, value: &str) {
        let parsed = match parse_proxy_url(value) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.add_log(&format!("Invalid proxy: {}", err.message));
                self.ui.borrow_mut().mode = Mode::Settings;
                return;
            }
        };
        self.put_setting("upstreamProxy", parsed.as_ref().map(|p| json!(proxy_to_url(p))));
        let tui = self.clone();
        self.run(async move {
            tui.save_or_say("Failed to save proxy setting").await;
            let config = tui.config.borrow().clone();
            match resolve_upstream_proxy(&config) {
                Ok(resolved) => {
                    let resolved = set_upstream_proxy(resolved);
                    if let Some(proxy) = &resolved.proxy {
                        tui.add_log(&format!("Upstream proxy set to {}", describe_proxy(Some(proxy))));
                    } else if resolved.source == "self" {
                        let why = describe_self_proxy(&resolved).unwrap_or_default();
                        tui.add_log(&format!("Connecting directly — {why}"));
                    } else {
                        tui.add_log("Upstream proxy cleared — connecting directly");
                    }
                }
                Err(err) => tui.add_log(&format!("Invalid proxy: {}", err.message)),
            }
            tui.ui.borrow_mut().mode = Mode::Settings;
        });
    }

    pub(crate) fn prompt_account_routing(self: &Rc<Self>, idx: i64) {
        let rows = self.am.rows();
        let Some(account) = usize::try_from(idx).ok().and_then(|i| rows.get(i)) else { return };
        let clear = if js::truthy(&account["routing"]) { ", or none to clear" } else { "" };
        let name = safe_line(account["name"].as_str().unwrap_or(""), 40);
        // `none`, as the CLI spells it: a blank entry is dropped, which is right here too (no change).
        self.prompt_input(&format!("Proxy for {name} (URL{clear})"), super::input::InputCb::AccountRouting(idx), false);
    }

    /// Set or clear one account's own proxy. A new URL is tested first: the change is live the moment it is made.
    pub(crate) fn do_set_account_routing(self: &Rc<Self>, idx: i64, value: String) {
        let Some(am) = self.am.live().cloned() else { return };
        let Some(account) = am.account(idx) else { return };
        let tui = self.clone();
        self.run(async move {
            let mut routing = None;
            if !["none", "off", "-"].iter().any(|w| value.eq_ignore_ascii_case(w)) {
                match parse_routing_url(&value) {
                    Ok(parsed) => routing = parsed,
                    Err(err) => return tui.add_log(&format!("Invalid proxy: {}", err.message)),
                }
                let Some(proxy) = routing.clone() else { return };
                // Our own listener would pass the test (it answers a CONNECT) and then loop every request back.
                let listener = local_listener(&tui.config.borrow());
                if is_self_proxy(&proxy.host, proxy.port, listener.as_ref()) {
                    return tui.add_log(&format!(
                        "Proxy not set: {} is this server's own address, and would loop back into it",
                        describe_routing(&proxy)
                    ));
                }
                tui.add_log(&format!("Testing {}...", describe_routing(&proxy)));
                tui.render(false);
                let configured = tui.setting("upstream");
                let url = account.with(|a| upstream_for(a, configured.as_str()));
                let check = turn((tui.o.test_routing)(proxy, url)).await;
                if !check.ok {
                    tui.add_log(&format!("Proxy not set: {}", check.error.as_deref().unwrap_or("undefined")));
                    tui.render(false);
                    return;
                }
            }
            // Resolved before the save: a manager index is not a config index.
            let cfg_idx = tui.config_index_of(idx);
            am.set_routing(idx, routing.clone());
            // An explicit null: the save merges over the entry on disk, where a missing key would leave the old value.
            if let Some(cfg_idx) = cfg_idx
                && let Some(entry) = entry_at(&mut tui.config.borrow_mut(), cfg_idx)
            {
                entry.insert("routing".into(), routing.as_ref().map_or(Value::Null, |r| json!(routing_to_url(r))));
            }
            tui.save_or_say("Failed to save").await;
            let name = safe_line(&account.name(), 64);
            match &routing {
                Some(r) => tui.add_log(&format!("\"{name}\" now leaves through {}", describe_routing(r))),
                None => tui.add_log(&format!("Cleared the proxy for \"{name}\"; it uses the fleet egress")),
            }
            tui.render(false);
        });
    }

    // ── sx.org settings ────────────────────────────────

    pub(crate) fn load_sx_balance(self: &Rc<Self>) {
        self.ui.borrow_mut().sx_balance = None;
        let Some(sx) = &self.o.sx else { return };
        if sx.api_key().is_none_or(|k| k.is_empty()) {
            return;
        }
        let balance = sx.balance();
        let tui = self.clone();
        self.run(async move {
            let balance = turn(balance).await;
            tui.ui.borrow_mut().sx_balance = balance;
            tui.render(false);
        });
    }

    pub(crate) fn do_set_sx_key(self: &Rc<Self>, key: String) {
        let Some(sx) = self.o.sx.clone() else { return };
        let mode = Some(self.setting("sx")["mode"].clone()).filter(js::truthy).map(|m| js::string_of(&m));
        let mode = mode.unwrap_or_else(|| "always".into());
        self.put_setting("sx", Some(json!({"apiKey": key, "mode": mode})));
        let tui = self.clone();
        self.run(async move {
            tui.save_or_say("Failed to save sx.org key").await;
            tui.add_log("sx.org: configuring...");
            let r = turn(sx.configure(key, mode.clone())).await;
            let label = sx_mode_label(&mode);
            match (r.ok, &r.proxy) {
                (true, Some((host, port))) => {
                    tui.add_log(&format!("sx.org key saved — proxy {host}:{port} (mode: {label})"));
                }
                (true, None) => tui.add_log(&format!("sx.org key saved (mode: {label})")),
                _ => tui.add_log(&format!("sx.org error: {}", r.error.as_deref().unwrap_or("undefined"))),
            }
            tui.load_sx_balance();
            tui.ui.borrow_mut().mode = Mode::Settings;
            tui.render(false);
        });
    }

    /// Cycle off, on 429, always. The key stays, so sx.org can be disabled without being deconfigured.
    pub(crate) fn cycle_sx_mode(self: &Rc<Self>, dir: i64) {
        let Some(sx) = self.o.sx.clone() else { return };
        const ORDER: [&str; 3] = ["off", "429", "always"];
        let at = ORDER.iter().position(|m| *m == sx.mode()).map_or(-1, |i| i as i64);
        let next = ORDER.get(usize::try_from((at + dir + 3) % 3).unwrap_or(0)).copied().unwrap_or("off");
        let prev = self.setting_given("sx");
        let mut view = prev.as_ref().and_then(Value::as_object).cloned().unwrap_or_default();
        view.insert("mode".into(), next.into());
        self.put_setting("sx", Some(Value::Object(view)));
        let tui = self.clone();
        self.run(async move {
            if !tui.save_setting("sx.org mode", |tui| tui.put_setting("sx", prev)).await {
                return;
            }
            let r = turn(sx.set_mode(next.into())).await;
            let failed =
                if r.ok { String::new() } else { format!(" — {}", r.error.as_deref().unwrap_or("undefined")) };
            tui.add_log(&format!("sx.org mode: {}{failed}", sx_mode_label(next)));
            if next != "off" {
                tui.load_sx_balance();
            }
            tui.render(false);
        });
    }

    pub(crate) fn do_clear_sx_key(self: &Rc<Self>) {
        self.put_setting("sx", Some(Value::Null));
        let tui = self.clone();
        self.run(async move {
            tui.save_or_say("Failed to save").await;
            if let Some(sx) = &tui.o.sx {
                sx.disable();
            }
            tui.ui.borrow_mut().sx_balance = None;
            tui.add_log("sx.org key cleared");
            tui.render(false);
        });
    }

    // ── settings ───────────────────────────────────────

    pub(crate) fn do_set_threshold(self: &Rc<Self>, input: &str) {
        let pct = js::number_of(&json!(input));
        let Some(am) = self.am.live().cloned() else { return };
        if !pct.is_finite() || !(1.0..=100.0).contains(&pct) {
            self.add_log("Invalid threshold — enter 1–100");
            self.ui.borrow_mut().mode = Mode::Settings;
            self.render(false);
            return;
        }
        // Tenths of a percent are kept, so the stored value is the one the screen shows.
        let v = js::round(pct * 10.0) / 1000.0;
        let prev = (self.setting_given("switchThreshold"), am.switch_threshold.borrow().clone());
        self.put_setting("switchThreshold", Some(js::value::number(v)));
        am.switch_threshold.replace(js::value::number(v));
        let tui = self.clone();
        self.run(async move {
            let saved = tui
                .save_setting("switch threshold", |tui| {
                    tui.put_setting("switchThreshold", prev.0);
                    am.switch_threshold.replace(prev.1);
                })
                .await;
            if saved {
                tui.add_log(&format!("Switch threshold set to {}", format_percent(v)));
            }
            tui.ui.borrow_mut().mode = Mode::Settings;
            tui.render(false);
        });
    }

    pub(crate) fn do_set_probe(self: &Rc<Self>, input: &str) {
        let mut secs = js::parse_int(input, 10);
        let max = config_ops::MAX_PROBE_SECONDS;
        let refusal = if secs.is_nan() || secs < 0.0 {
            Some("Invalid interval — enter 0 (off) or seconds".to_string())
        } else if secs > max {
            Some(format!("Invalid interval — at most {}s (7 days)", js::to_string(max)))
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.add_log(&refusal);
            self.ui.borrow_mut().mode = Mode::Settings;
            self.render(false);
            return;
        }
        // The CLI's minimum: the usage endpoint is not to be hammered.
        if secs > 0.0 && secs < 30.0 {
            secs = 30.0;
        }
        self.put_setting("quotaProbeSeconds", Some(js::value::number(secs)));
        let tui = self.clone();
        self.run(async move {
            tui.save_or_say("Failed to save").await;
            // The reload re-reads the config and reschedules the running prober.
            if let Err(err) = turn((tui.o.sync_accounts)()).await {
                tui.add_log(&format!("Reload failed: {}", err.message));
            }
            if secs > 0.0 {
                tui.add_log(&format!("Quota probe every {}s", js::to_string(secs)));
            } else {
                tui.add_log("Quota probe disabled");
            }
            tui.ui.borrow_mut().mode = Mode::Settings;
            tui.render(false);
        });
    }

    /// Flip a setting read live off the config, save it, and say what it is now.
    fn flip(self: &Rc<Self>, key: &'static str, label: &'static str, value: Value, line: String) {
        let prev = self.setting_given(key);
        self.put_setting(key, Some(value));
        let tui = self.clone();
        self.run(async move {
            if !tui.save_setting(label, |tui| tui.put_setting(key, prev)).await {
                return;
            }
            tui.add_log(&line);
            tui.render(false);
        });
    }

    pub(crate) fn toggle_session_titles(self: &Rc<Self>) {
        let Some(titles) = self.o.session_titles.clone() else { return };
        // The config is what a save writes and a reload re-applies; the store is configured from it.
        let enabled = !titles.enabled();
        let prev = self.setting_given("sessionTitles");
        let mut view = prev.as_ref().and_then(Value::as_object).cloned().unwrap_or_default();
        view.insert("enabled".into(), enabled.into());
        let view = Value::Object(view);
        titles.configure(&view);
        self.put_setting("sessionTitles", Some(view));
        let tui = self.clone();
        self.run(async move {
            let saved = tui
                .save_setting("session titles", |tui| {
                    titles.configure(prev.as_ref().unwrap_or(&Value::Null));
                    tui.put_setting("sessionTitles", prev);
                })
                .await;
            if !saved {
                return;
            }
            tui.add_log(&format!("Session titles: {}", on_off(enabled)));
            tui.render(false);
        });
    }

    /// Whether a dry pool may spend a free reset credit. The redeemer reads it off the config per refusal.
    pub(crate) fn toggle_auto_redeem_resets(self: &Rc<Self>) {
        let next = self.setting("autoRedeemResets") != Value::Bool(true);
        let line = format!("Auto-redeem reset credits (Codex and Claude): {}", on_off(next));
        self.flip("autoRedeemResets", "auto-redeem", next.into(), line);
    }

    pub(crate) fn toggle_probe_disabled_accounts(self: &Rc<Self>) {
        let on = self.setting("probeDisabledAccounts") != Value::Bool(true);
        let line = format!("Probe disabled accounts: {}", on_off(on));
        self.flip("probeDisabledAccounts", "probe disabled", on.into(), line);
    }

    /// Absent means off, so the first toggle writes `true`.
    pub(crate) fn toggle_quota_bar_percent(self: &Rc<Self>) {
        let on = self.setting("quotaBarPercent") != Value::Bool(true);
        let line = format!("Quota bar percentage: {}", on_off(on));
        self.flip("quotaBarPercent", "bar percentage", on.into(), line);
    }

    /// Absent means on, so the first toggle writes `false`.
    pub(crate) fn toggle_quota_bar_stretch(self: &Rc<Self>) {
        let on = self.setting("quotaBarStretch") == Value::Bool(false);
        let line = format!("Stretch lone quota bar: {}", on_off(on));
        self.flip("quotaBarStretch", "lone bar stretch", on.into(), line);
    }

    /// The configured account sort; anything unknown reads as `arranged`.
    pub(crate) fn account_sort(&self) -> &'static str {
        let sort = self.setting("accountSort");
        ACCOUNT_SORTS.into_iter().find(|s| sort == *s).unwrap_or("arranged")
    }

    pub(crate) fn cycle_account_sort(self: &Rc<Self>, dir: i64) {
        let cur = self.account_sort();
        let len = ACCOUNT_SORTS.len() as i64;
        let at = ACCOUNT_SORTS.iter().position(|s| *s == cur).map_or(0, |i| i as i64);
        let next = usize::try_from((at + dir + len) % len).ok().and_then(|i| ACCOUNT_SORTS.get(i)).copied();
        let next = next.unwrap_or("arranged");
        let line = format!("Account sort: {}", account_sort_label(next).unwrap_or(next));
        self.flip("accountSort", "account sort", next.into(), line);
    }

    /// Claude Code's telemetry: show, hide, block.
    pub(crate) fn cycle_event_logging(self: &Rc<Self>, dir: i64) {
        const ORDER: [&str; 3] = ["show", "hide", "block"];
        let prev = self.setting("eventLogging");
        let cur = if js::truthy(&prev) { prev.as_str() } else { Some("hide") };
        let at = ORDER.iter().position(|m| Some(*m) == cur).map_or(-1, |i| i as i64);
        let next = ORDER.get(usize::try_from((at + dir + 3) % 3).unwrap_or(0)).copied().unwrap_or("show");
        self.flip("eventLogging", "event logging", next.into(), format!("Event logging: {next}"));
    }

    /// What `run` and `env` do without a flag. Base-URL keeps a shell's other tools off the proxy.
    pub(crate) fn toggle_client_mode(self: &Rc<Self>) {
        let next = if self.setting("defaultClientMode") == "base-url" { "mitm" } else { "base-url" };
        let line = format!("Default client mode: {next} (run/env without a flag)");
        self.flip("defaultClientMode", "client mode", next.into(), line);
    }

    // ── accounts ───────────────────────────────────────

    pub(crate) fn do_import(self: &Rc<Self>) {
        if self.am.live().is_none() {
            return;
        }
        let tui = self.clone();
        self.run(async move {
            if let Err(err) = tui.import().await {
                tui.add_log(&format!("Import failed: {}", err.message));
            }
        });
    }

    async fn import(self: &Rc<Self>) -> Result<()> {
        let Some(am) = self.am.live().cloned() else { return Ok(()) };
        self.add_log("Importing credentials...");
        let creds = turn((self.o.read_credentials)("~/.claude/.credentials.json".into())).await?;
        let token = creds["accessToken"].as_str().unwrap_or("").to_string();
        let profile = turn((self.o.read_profile)(token)).await;

        if !can_upsert_oauth_account(&profile, false) {
            let why = profile["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("profile unavailable");
            self.add_log(&format!("Import refused: could not identify OAuth account — {why}"));
            return Ok(());
        }

        let name = if js::truthy(&profile["email"]) {
            let email = js::string_of(&profile["email"]);
            let tier = if js::truthy(&profile["hasClaudeMax"]) {
                Some("Max")
            } else {
                js::truthy(&profile["hasClaudePro"]).then_some("Pro")
            };
            if let Some(tier) = tier {
                self.add_log(&format!("Detected Claude {tier}: {email}"));
            }
            email
        } else {
            format!("account-{}", named_like(&self.setting("accounts"), "account-") + 1)
        };

        let or_null = |v: &Value| if js::truthy(v) { v.clone() } else { Value::Null };
        let mut entry = Map::new();
        entry.insert("name".into(), name.clone().into());
        entry.insert("type".into(), "oauth".into());
        entry.insert("source".into(), "import".into());
        entry.extend(oauth_identity_fields(&profile));
        entry.insert("organizationType".into(), or_null(&profile["organizationType"]));
        let tier = if js::truthy(&profile["rateLimitTier"]) {
            profile["rateLimitTier"].clone()
        } else {
            or_null(&creds["rateLimitTier"])
        };
        entry.insert("rateLimitTier".into(), tier);
        entry.insert("seatTier".into(), or_null(&profile["seatTier"]));
        entry.insert("hasClaudeMax".into(), profile["hasClaudeMax"].clone());
        entry.insert("hasClaudePro".into(), profile["hasClaudePro"].clone());
        for key in ["accessToken", "refreshToken", "expiresAt"] {
            if let Some(value) = creds.get(key) {
                entry.insert(key.into(), value.clone());
            }
        }
        let mut entry = Value::Object(entry);
        // When the refresh token lapses, where the credential file says.
        let expiry = creds["refreshTokenExpiresAt"].as_f64();
        set_refresh_token_expiry(&mut entry, expiry);

        let found = {
            let config = self.config.borrow();
            let list = config["accounts"].as_array().map_or(&[][..], Vec::as_slice);
            find_upsert_target(list, &entry).and_then(|i| Some((i, list.get(i)?.clone())))
        };
        if let Some((idx, prev)) = found {
            let mut updated = update_account_entry(&prev, &entry);
            // A new refresh token: the date the row held was about the old one.
            set_refresh_token_expiry(&mut updated, expiry);
            if let Some(slot) = entries(&mut self.config.borrow_mut()).and_then(|list| list.get_mut(idx)) {
                *slot = updated;
            }
            // The running account is the one built from this entry; an entry without one updates nothing.
            if let Some(account) = manager_account_for(&am.list(), &prev) {
                let text = |key: &str| entry[key].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                account.update(|a| {
                    a.credential = creds["accessToken"].as_str().unwrap_or("").into();
                    a.refresh_token = creds["refreshToken"].as_str().map(str::to_string);
                    a.expires_at = creds["expiresAt"].as_f64();
                    a.refresh_token_expires_at = known_refresh_token_expiry(expiry, now_ms());
                    a.long_lived = false;
                    if let Some(uuid) = text("accountUuid") {
                        a.account_uuid = Some(uuid);
                    }
                    if let Some(uuid) = text("orgUuid") {
                        a.org_uuid = Some(uuid);
                    }
                    if let Some(org) = text("orgName") {
                        a.org_name = Some(org);
                    }
                });
                am.update_plan_metadata(&account, &entry);
                account.update(|a| {
                    if a.status == AccountStatus::Error {
                        a.status = AccountStatus::Active;
                    }
                });
            }
            self.add_log(&format!("Updated account \"{}\"", js::string_of(&prev["name"])));
            // Said, because the operator routed this account to keep its traffic off this machine's address.
            if js::truthy(&prev["routing"]) {
                let shown = safe_line(&js::string_of(&prev["name"]), 64);
                self.add_log(&format!(
                    "Note: \"{shown}\" has its own proxy, and this import's profile lookup did not go through it"
                ));
            }
        } else {
            // Not under a name an API-key account holds.
            let taken = {
                let config = self.config.borrow();
                let list = config["accounts"].as_array().map_or(&[][..], Vec::as_slice);
                api_key_named(list, &name).is_some()
            };
            if taken {
                self.add_log(&format!(
                    "Import refused: \"{name}\" already names an API-key account; remove or rename that account first"
                ));
                return Ok(());
            }
            // A new organization of this person: colliding email names get " (org)".
            if js::truthy(&profile["accountUuid"]) {
                let label = |a: &Value| {
                    if js::truthy(&a["orgName"]) {
                        js::string_of(&a["orgName"])
                    } else if js::truthy(&a["orgUuid"]) {
                        js::utf16_slice(&js::string_of(&a["orgUuid"]), 0, 8)
                    } else {
                        "org".into()
                    }
                };
                let own = label(&entry);
                let mut collided = false;
                if let Some(list) = entries(&mut self.config.borrow_mut()) {
                    for row in list.iter_mut() {
                        if row["accountUuid"] != entry["accountUuid"] || same_identity(row, &entry) {
                            continue;
                        }
                        collided = true;
                        let held = js::string_of(&row["name"]);
                        if !held.contains(" (") {
                            row["name"] = format!("{held} ({})", label(row)).into();
                        }
                    }
                }
                if collided {
                    entry["name"] = format!("{name} ({own})").into();
                }
            }
            // One object into both lists, so the two pair from the moment they exist.
            let id = mint_account_id();
            entry["id"] = id.clone().into();
            if let Some(list) = entries(&mut self.config.borrow_mut()) {
                list.push(entry.clone());
            }
            am.add_account(&entry);
            // Until the save below lands, a reload that reads the file first would drop the account.
            mark_account_added(&self.config, Some(&id));
            self.add_log(&format!("Imported account \"{}\"", js::string_of(&entry["name"])));
        }
        self.save().await
    }

    pub(crate) fn do_add_key(self: &Rc<Self>, api_key: String) {
        let Some(am) = self.am.live().cloned() else { return };
        let name = format!("api-{}", named_like(&self.setting("accounts"), "api-") + 1);
        let id = mint_account_id();
        let entry = json!({"id": id, "name": name, "type": "apikey", "apiKey": api_key});
        if let Some(list) = entries(&mut self.config.borrow_mut()) {
            list.push(entry.clone());
        }
        am.add_account(&entry);
        mark_account_added(&self.config, Some(&id));
        let tui = self.clone();
        self.run(async move {
            if tui.save_or_say("Failed to save").await {
                tui.add_log(&format!("Added API key account \"{name}\""));
            }
        });
    }

    pub(crate) fn do_remove(self: &Rc<Self>, idx: i64) {
        let Some(am) = self.am.live().cloned() else { return };
        let Some(account) = am.account(idx) else { return };
        let name = account.name();
        // Resolved before the removal renumbers the list: the selected row is a manager index, not a config one.
        let cfg_idx = self.config_index_of(idx);
        am.remove_account(idx);
        if let Some(cfg_idx) = cfg_idx {
            // Recorded before the row goes: the save adopts rows that are on disk and not in memory.
            let id = self.config.borrow()["accounts"][cfg_idx]["id"].as_str().map(str::to_string);
            mark_account_removed(&self.config, id.as_deref());
            if let Some(list) = entries(&mut self.config.borrow_mut())
                && cfg_idx < list.len()
            {
                list.remove(cfg_idx);
            }
        }
        let len = self.am.len() as i64;
        {
            let mut ui = self.ui.borrow_mut();
            if ui.sel_idx >= len {
                ui.sel_idx = (len - 1).max(0);
            }
        }
        let tui = self.clone();
        self.run(async move {
            if tui.save_or_say("Failed to save").await {
                tui.add_log(&format!("Removed account \"{name}\""));
            }
        });
    }

    pub(crate) fn do_toggle_disabled(self: &Rc<Self>, idx: i64) {
        let Some(am) = self.am.live().cloned() else { return };
        let Some(account) = am.account(idx) else { return };
        let next = !account.with(|a| a.disabled);
        let cfg_idx = self.config_index_of(idx);
        am.set_disabled(idx, next);
        // An explicit boolean onto this account's own entry: the save merges over the entry on disk.
        if let Some(cfg_idx) = cfg_idx
            && let Some(entry) = entry_at(&mut self.config.borrow_mut(), cfg_idx)
        {
            entry.insert("disabled".into(), next.into());
        }
        let name = account.name();
        let tui = self.clone();
        self.run(async move {
            if tui.save_or_say("Failed to save").await {
                tui.add_log(&format!("{} account \"{name}\"", if next { "Disabled" } else { "Enabled" }));
            }
        });
    }

    /// Move the selected account `delta` rows through the list as drawn.
    ///
    /// The list is not permuted: `sel_idx`, route pins, the current index and the CLI address accounts by their place
    /// in it. The rows sort by a field instead, and it is not `priority`, which is rotation preference. Every
    /// arrangeable account is renumbered. A move stays within the account's own provider group.
    pub(crate) fn do_move_account(self: &Rc<Self>, delta: i64) {
        let Some(am) = self.am.live().cloned() else { return };
        let rows = self.am.rows();
        let mut order = self.arrangeable(&rows);
        let at = self.ui.borrow().sel_idx;
        let Some(from) = order.iter().position(|i| *i as i64 == at) else { return };
        let Some(to) = usize::try_from(from as i64 + delta).ok().filter(|to| *to < order.len()) else { return };
        let provider = |i: usize| order.get(i).and_then(|i| rows.get(*i)).map(provider_of);
        if provider(to) != provider(from) {
            return;
        }
        let moved = order.remove(from);
        order.insert(to, moved);
        for (pos, index) in order.iter().enumerate() {
            if let Some(account) = am.account(*index as i64) {
                account.update(|a| a.display_order = Some(pos as f64));
            }
            if let Some(cfg_idx) = self.config_index_of(*index as i64)
                && let Some(entry) = entry_at(&mut self.config.borrow_mut(), cfg_idx)
            {
                entry.insert("displayOrder".into(), pos.into());
            }
        }
        // Nothing is logged: the row visibly moves. The save waits for the keys to stop.
        if let Some(cancel) = self.order_save.take() {
            cancel();
        }
        let tui = Rc::downgrade(self);
        let cancel = (self.o.set_timeout)(
            ORDER_SAVE_DELAY_MS,
            Box::new(move || {
                if let Some(tui) = tui.upgrade() {
                    tui.flush_order_save();
                }
            }),
        );
        self.order_save.replace(Some(cancel));
    }

    /// Write an arrangement still waiting on its timer, if one is.
    pub fn flush_order_save(self: &Rc<Self>) {
        let waiting = self.order_save.take();
        let Some(cancel) = waiting else { return };
        cancel();
        let tui = self.clone();
        self.run(async move {
            tui.save_or_say("Failed to save").await;
        });
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}
