//! `teamclaude server` (`src/index.js`, 397–1340 and 4319–4431): build the parts, listen, stop in order.

mod activity;
mod credentials;
mod hooks;
mod reload;
mod sign_in;
mod title;

use std::cell::{Cell, RefCell};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::rc::Rc;

use serde_json::{Value, json};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use self::hooks::{Identity, Redeemers};
use super::Args;
use super::helpers::{is_proxy_up, load_config_with_ids_on_disk, set_active_credential_sync};
use crate::account_manager::{
    AccountManager, AccountRef, DEFAULT_SWITCH_THRESHOLD, GracefulStop, ManagerOptions, ShutdownHooks, graceful_stop,
};
use crate::account_pairing::TokenWriter;
use crate::adaptive_distribution::validate_adaptive_config;
use crate::api_credit::{CreditMonitor, CreditMonitorOptions};
use crate::brand::env_var;
use crate::callback_auth::{CALLBACK_PHISHING_WARNING, load_callback_token};
use crate::client_usage::{ClientUsageTracker, UsageDimensionTracker};
use crate::clock::{self, now_ms};
use crate::codex_reset_policy::redeem_policy_warnings;
use crate::config::{
    LiveConfig, StatePersister, get_config_path, get_crash_log_path, get_quota_series_path, get_usage_db_path, live,
    load_state,
};
use crate::credential_sync::CredentialSync;
use crate::drain::{DrainState, resolve_drain_timeout_seconds};
use crate::early_log::{EarlyConsole, capture_early_console};
use crate::error::{Error, Result};
use crate::event_loop_monitor::{EventLoopMonitor, MonitorOptions, start_event_loop_monitor};
use crate::js::promise::start;
use crate::js::{self, truthy};
use crate::local_ai::{LocalAI, LocalAIOptions};
use crate::mitm::{ca_cert_path, ensure_certs, mitm_hosts};
use crate::oauth::fetch_profile;
use crate::prober::{Prober, ProberOptions};
use crate::quota_series::{load_quota_series, save_quota_series};
use crate::refresh_token_expiry::RefreshTokenExpiryWarner;
use crate::resolve_accounts::resolve_accounts;
use crate::safe_text::safe_line;
use crate::server::{DEFAULT_UPSTREAM, Hooks, ProxyContext, create_proxy_server};
use crate::session_titles::SessionTitles;
use crate::sx::{SxManager, SxMode};
use crate::transport::Server;
use crate::tui::terminal::{StdTerminal, Terminal};
use crate::tui::{Tui, TuiOptions};
use crate::upstream_proxy::{describe_proxy, describe_self_proxy, get_upstream_proxy, local_listener};
use crate::usage::db::{
    Store, StoreOptions, TICK_MS, close_usage_store, no_usage_store, open_usage_store, start_ticks,
};
use crate::warmer::{Warmer, WarmerOptions};
use crate::{console, console_error, console_log, crash_log, exit, updater};

/// After the drain: how long grants still in flight may take, and rotated tokens to reach the disk.
const SHUTDOWN_TOKEN_BARRIER_SECONDS: f64 = 30.0;

/// How long requests whose connections were cut get to finish their books. They wait for nothing any more.
const CUT_SETTLE_MS: f64 = 500.0;

/// The quota, the usage counters and the quota series are saved this often.
const SAVE_INTERVAL_MS: f64 = 60_000.0;

/// What the running server is made of.
pub(super) struct Parts {
    config: LiveConfig,
    manager: Rc<AccountManager>,
    sx: Rc<SxManager>,
    /// Built with or without a TUI, so that a reload has one object to configure.
    session_titles: SessionTitles,
    local_ai: Rc<LocalAI>,
    client_usage: Rc<RefCell<ClientUsageTracker>>,
    dimension_usage: Rc<RefCell<UsageDimensionTracker>>,
    credential_sync: Rc<CredentialSync>,
    prober: Rc<Prober>,
    warmer: Rc<Warmer>,
    event_loop: EventLoopMonitor,
    /// Held by the reload that runs.
    reloading: tokio::sync::Mutex<()>,
}

pub async fn server_command(args: &Args) -> Result<i32> {
    // First of all: the server runs for weeks and under a TUI that repaints over whatever is printed on the way out.
    // Without a file a proxy that vanished overnight leaves nothing to explain why.
    let crash_log = get_crash_log_path();
    crash_log::install_crash_handlers(crash_log.clone());
    match serve(args).await {
        Err(err) if err.exit_code.is_none() => {
            crash_log::report(&crash_log, "uncaughtException", &err.stack());
            Ok(1)
        }
        done => done,
    }
}

/// `proxy.port`, as Node's `listen` takes it, except that one left out is refused: it would be a random port, which no
/// client finds.
fn port_of(config: &Value) -> Result<u16> {
    let configured = &config["proxy"]["port"];
    let port = js::number_of(configured);
    if !configured.is_null() && js::is_integer(port) && (0.0..=65535.0).contains(&port) {
        return Ok(port as u16);
    }
    Err(Error::type_error(format!(
        "options.port should be >= 0 and < 65536. Received {} (proxy.port in {})",
        js::string_of(configured),
        get_config_path().display()
    ))
    .with_name("RangeError")
    .with_code("ERR_SOCKET_BAD_PORT"))
}

/// The config of a server that has something to serve, or could get it.
async fn load(args: &Args) -> Result<(Value, Vec<Value>)> {
    // Token writes pair their rows by id against a new read of the file, so the ids have to be on disk before the first
    // refresh.
    let mut config = load_config_with_ids_on_disk().await?;
    if let Some(dir) = args.value_of("--log-to") {
        config["logDir"] = json!(dir);
    }
    // No accounts is a mistake, unless this install is signed in to callback.net: a new machine gets them from the first
    // sync, which needs a running server.
    let empty = config["accounts"].as_array().is_none_or(Vec::is_empty);
    let sync_may_fill = empty && matches!(load_callback_token(), Ok(Some(_)));
    if empty && !sync_may_fill {
        console_error!("No accounts configured.\n");
        console_error!("Add an account first:");
        console_error!("  teamclaude import           Import from Claude Code");
        console_error!("  teamclaude login            OAuth login via browser");
        console_error!("  teamclaude login --api      Add an API key (last resort by default; --priority <n>)");
        console_error!(
            "  teamclaude callback login   Sign in to callback.net and take the accounts of your other installs"
        );
        return Err(Error::exit(1));
    }
    let accounts = resolve_accounts(&config).await;
    if accounts.is_empty() && !sync_may_fill {
        console_error!("No valid accounts after initialization");
        return Err(Error::exit(1));
    }
    if sync_may_fill {
        console_log!(
            "[TeamClaude] No accounts configured; signed in to callback.net, so the credential store will be checked for them"
        );
    }
    Ok((config, accounts))
}

/// `accounts[].models` gave way to the `routes` table. It still works; an old config is told what to write instead, by
/// what is in the file, whatever became of the entry.
fn warn_of_models(config: &Value) {
    for account in config["accounts"].as_array().into_iter().flatten() {
        let models = &account["models"];
        let given = match models {
            Value::Array(list) => !list.is_empty(),
            Value::String(text) => !text.is_empty(),
            _ => false,
        };
        if given {
            let name = &account["name"];
            let route = json!({"name": name, "match": models, "accounts": [name]});
            console_error!(
                "[TeamClaude] Deprecated: account \"{}\" uses \"models\" — replace it with a routes entry: {}",
                js::string_of(name),
                js::stringify(&route)
            );
        }
    }
}

/// `switchThreshold`, or the default.
fn threshold_of(config: &Value) -> Value {
    let configured = &config["switchThreshold"];
    if truthy(configured) { configured.clone() } else { json!(DEFAULT_SWITCH_THRESHOLD) }
}

fn build_manager(config: &Value, accounts: &[Value]) -> Result<Rc<AccountManager>> {
    // Fatal like a bad `upstreamProxy`. A value out of range would not stop the router: it would make every adaptive
    // score NaN, with nothing to point at the field. Checked with the mode off as well, so that it cannot be turned on
    // over a bad block. A reload checks it too, and keeps what is in force.
    let adaptive = validate_adaptive_config(&config["adaptiveDistribution"]).map_err(|err| {
        console_error!(
            "[TeamClaude] Bad adaptiveDistribution setting in {}: {}",
            get_config_path().display(),
            err.message
        );
        Error::exit(1)
    })?;
    let setting = |key: &str| config[key].clone();
    let options = ManagerOptions {
        listener: local_listener(config),
        routes: setting("routes"),
        ramp: setting("stormRamp"),
        distribute_sessions: setting("distributeSessions"),
        adaptive,
        expiry_routing: setting("expiryRouting"),
        session_advice: setting("sessionAdvice"),
        prefer_soonest_weekly_reset: setting("preferSoonestWeeklyReset"),
        switch_on_session_reset: setting("switchOnSessionReset"),
        advisor_eligibility: setting("advisorEligibility"),
        ..ManagerOptions::default()
    };
    Ok(AccountManager::new(accounts, threshold_of(config), options))
}

/// The usage history, off unless asked for. One that fails to open is said and not fatal.
fn usage_store(config: &Value) -> Rc<Store> {
    let proxy = &config["proxy"];
    if proxy["usageHistory"] != true {
        return no_usage_store();
    }
    let store = open_usage_store(StoreOptions {
        path: get_usage_db_path(),
        sessions: proxy["usageHistorySessions"] == true,
        on_error: Some(Rc::new(|label, err| console_error!("[TeamClaude] usage {label}: {}", err.message))),
        now: None,
    });
    if store.disabled() {
        console_error!("[TeamClaude] usage history disabled: {}", store.reason().unwrap_or_else(|| "null".into()));
    }
    store
}

impl Parts {
    /// Build everything, without starting any of it. `config` is taken as it is and shared from here on.
    fn build(config: Value, manager: Rc<AccountManager>, event_loop: EventLoopMonitor, port: u16) -> Rc<Self> {
        let session_titles = SessionTitles::new(&config["sessionTitles"]);
        let warmup = &config["warmupSchedule"];
        let warmer = WarmerOptions {
            interval_ms: seconds(&config["warmupSeconds"]),
            schedule: truthy(warmup).then(|| warmup.clone()),
            port,
            api_key: config["proxy"]["apiKey"].as_str().map(str::to_string),
            ..WarmerOptions::default()
        };
        let probe_ms = seconds(&config["quotaProbeSeconds"]);
        let config = live(config);
        let prober = ProberOptions {
            interval_ms: probe_ms,
            profile_fn: Some(Rc::new(|token, routing| {
                Box::pin(async move { fetch_profile(&token, routing.as_ref()).await })
            })),
            config: Some(config.clone()),
            ..ProberOptions::default()
        };
        Rc::new(Self {
            session_titles,
            local_ai: LocalAI::new(LocalAIOptions {
                config_path: Some(get_config_path()),
                ..LocalAIOptions::default()
            }),
            // The console is looked up at each line: most of them come from inside a running TUI.
            sx: Rc::new(SxManager::new(|line| console_error!("{line}"))),
            client_usage: Rc::default(),
            dimension_usage: Rc::default(),
            credential_sync: credentials::credential_sync(&config, &manager),
            prober: Prober::new(manager.clone(), prober),
            warmer: Warmer::new(manager.clone(), warmer),
            event_loop,
            reloading: tokio::sync::Mutex::new(()),
            config,
            manager,
        })
    }

    /// What an earlier run knew: the quota, so that a restart does not forget who is spent, and the usage counters. The
    /// affinity only when asked for, and only here: a reload must not bring an older snapshot back.
    fn restore_state(&self, persist_affinity: bool) {
        let saved = load_state().unwrap_or_else(|err| {
            console_error!("[TeamClaude] Could not read saved state: {}", err.message);
            None
        });
        let saved = saved.unwrap_or_default();
        if truthy(&saved["quota"]) {
            self.manager.restore_quota_state(&saved["quota"]);
        }
        if persist_affinity {
            self.manager.restore_affinity_state(&saved["affinity"]);
        }
        if truthy(&saved["clients"]) {
            self.client_usage.borrow_mut().restore(&saved["clients"]);
        }
        if truthy(&saved["usageDimensions"]) {
            self.dimension_usage.borrow_mut().restore(&saved["usageDimensions"]);
        }
    }

    fn state_persister(self: &Rc<Self>, persist_affinity: bool) -> Rc<StatePersister> {
        let parts = self.clone();
        let read = move || {
            let mut state = json!({
                "quota": parts.manager.export_quota_state(),
                "clients": parts.client_usage.borrow_mut().export_state(),
                "usageDimensions": parts.dimension_usage.borrow_mut().export_state(),
            });
            if persist_affinity {
                state["affinity"] = parts.manager.export_affinity_state();
            }
            state
        };
        StatePersister::new(read, |err| console_error!("[TeamClaude] Failed to save quota state: {}", err.message))
    }

    /// The way round 429s that key on this host's address; without a key it does nothing.
    async fn start_sx(&self) {
        let (key, mode) = {
            let config = self.config.borrow();
            let sx = &config["sx"];
            (Some(&sx["apiKey"]).filter(|k| truthy(k)).map(js::string_of), sx["mode"].as_str().map(str::to_string))
        };
        let mode = mode.filter(|m| !m.is_empty());
        if key.is_some() {
            let done = self.sx.configure(key.as_deref(), SxMode::parse(mode.as_deref())).await;
            if !done.ok {
                console_error!("[TeamClaude] sx.org disabled: {}", done.error.unwrap_or_default());
            }
        } else if mode.is_some() {
            self.sx.set_mode(SxMode::parse(mode.as_deref())).await;
        }
    }

    /// A stored MITM chain that falls short of the hosts the accounts need, or ends within a month, is renewed before the
    /// port opens. Later would be too late: `env` and `run` keep whatever is on disk while a proxy is up, and a client
    /// would trust the CA being replaced. No chain at all is made at first use, since no client holds a CA then. Not when
    /// something listens on the port already: this start is about to fail, and that server presents the chain.
    async fn renew_certificates(&self, port: u16) {
        if !ca_cert_path().exists() || is_proxy_up(port).await {
            return;
        }
        let hosts = mitm_hosts(&self.config.borrow());
        if let Err(err) = ensure_certs(&hosts, false).await {
            console_error!("[TeamClaude] Could not renew the MITM certificate: {}", err.message);
        }
    }

    /// Sample the quota for the fleet forecast; written only when there is something new, about once a quarter-hour.
    fn sample_quota_series(&self) {
        if !self.manager.sample_quota_series(now_ms()) {
            return;
        }
        let saving = save_quota_series(&get_quota_series_path(), &self.manager.quota_series.borrow());
        tokio::task::spawn_local(async move {
            if let Err(err) = saving.await {
                console_error!("[TeamClaude] Failed to save the quota series: {}", err.message);
            }
        });
    }

    fn warn_of_expiring_tokens(&self, warner: &RefreshTokenExpiryWarner) {
        let accounts = self.manager.list();
        warner.check(accounts.iter().map(|a| a.borrow()));
    }

    /// The TUI over the live pool.
    fn tui(
        self: &Rc<Self>,
        terminal: Rc<dyn Terminal>,
        redeemers: &Redeemers,
        activity_log: Option<PathBuf>,
        version_label: String,
        on_quit: Rc<dyn Fn()>,
    ) -> Rc<Tui> {
        let (saving, syncing, probing) = (self.clone(), self.clone(), self.clone());
        let mut options = TuiOptions::new(
            self.manager.clone(),
            self.config.clone(),
            Rc::new(move || {
                let parts = saving.clone();
                Box::pin(async move { parts.save_config().await })
            }),
            Rc::new(move || {
                let reload = syncing.reload();
                Box::pin(async move {
                    let done = reload.await?;
                    Ok(json!({"added": done.added, "removed": done.removed}))
                })
            }),
            on_quit,
        );
        options.terminal = Some(terminal);
        options.sx = Some(Rc::new(self.sx.clone()));
        options.probe_quota = Some(Rc::new(move || probing.probe_all()));
        options.reset_actions = Some(Rc::new(redeemers.actions.clone()));
        let signing_in = self.clone();
        options.login_account = Some(Rc::new(move |account, request| {
            let parts = signing_in.clone();
            Box::pin(async move { parts.sign_in(&account, request).await })
        }));
        options.activity_log_path = activity_log;
        options.session_titles = Some(self.session_titles.clone());
        options.version_label = version_label;
        options.update_available = updater::update_available();
        Tui::new(options)
    }
}

/// `(value || 0) * 1000`.
fn seconds(value: &Value) -> f64 {
    if truthy(value) { js::number_of(value) * 1000.0 } else { 0.0 }
}

async fn serve(args: &Args) -> Result<i32> {
    // When the loop is stuck, no route can say so; the monitor leaves the evidence.
    let event_loop = start_event_loop_monitor(MonitorOptions::default());
    let headless = args.has("--headless") || args.has("--no-tui");
    let use_tui = !headless && std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    // What start-up prints would be painted over; it is held for the activity pane.
    let early = use_tui.then(capture_early_console);

    let (config, accounts) = load(args).await?;
    let activity_log = args.value_of("--activity-log").map(PathBuf::from);
    warn_of_models(&config);
    let manager = build_manager(&config, &accounts)?;
    let port = port_of(&config)?;
    let persist_affinity = config["persistSessionAffinity"] == true;
    let parts = Parts::build(config, manager, event_loop, port);
    let Parts { config, manager, local_ai, credential_sync, .. } = &*parts;

    // The sign-in of the TUI records itself through it.
    set_active_credential_sync(Some(credential_sync.clone()));

    let local_ai_block = config.borrow()["localAI"].clone();
    local_ai.configure(&local_ai_block, false).await;
    let instance = local_ai.clone();
    exit::on_exit(move || instance.kill_now());
    parts.restore_state(persist_affinity);
    let usage_store = usage_store(&config.borrow());
    manager.quota_series.replace(load_quota_series(&get_quota_series_path()).await);
    // With the quota known, begin on the best account and not on the first.
    manager.select_active_account();
    let state = parts.state_persister(persist_affinity);
    let token_writer = credentials::token_persistence(&parts).writer.clone();
    // Loopback unless told otherwise: the proxy puts account tokens on what passes through it.
    let bind_host = {
        let config = config.borrow();
        let set = |host: Option<String>| host.filter(|h| !h.is_empty());
        set(env_var("HOST"))
            .or_else(|| set(config["proxy"]["host"].as_str().map(str::to_string)))
            .unwrap_or_else(|| "127.0.0.1".into())
    };
    let started_at = now_ms();
    let version = Some(updater::current_version().to_string());
    let version_label =
        updater::resolve_version_label(&updater::package_root(), &updater::git_exec(), version).await.label;
    parts.start_sx().await;

    let redeemers = Redeemers::new(&parts);
    let warnings = redeem_policy_warnings(&config.borrow());
    for line in warnings {
        console_error!("{line}");
    }
    let hooks = Rc::new(Hooks::default());
    // The TUI's own way to quit takes the same path as a signal: in raw mode ctrl-c is a key.
    let (quit, quits) = unbounded_channel();
    let terminal = StdTerminal::new();
    let tui = use_tui.then(|| {
        let on_quit = Rc::new(move || _ = quit.send(()));
        parts.tui(terminal.clone(), &redeemers, activity_log.clone(), version_label.clone(), on_quit)
    });
    match (&tui, &activity_log) {
        (Some(tui), _) => tui.install_hooks(&hooks),
        (None, Some(path)) => activity::install(path, &hooks),
        (None, None) => {}
    }
    let configured_port = config.borrow()["proxy"]["port"].clone();
    let identity =
        Identity { version_label, update_available: updater::update_available(), started_at, port: configured_port };
    parts.install_hooks(&hooks, &redeemers, identity);
    parts.renew_certificates(port).await;

    let drain = DrainState::new();
    let mut context = ProxyContext::new(manager.clone(), config.clone());
    context.hooks = hooks;
    context.sx = Some(parts.sx.clone());
    context.bind_host = Some(bind_host.clone());
    context.drain = drain.clone();
    context.client_usage = Some(parts.client_usage.clone());
    context.dimension_usage = Some(parts.dimension_usage.clone());
    context.usage_store = usage_store.clone();
    let server = create_proxy_server(context);
    warn_of_drain_timeout(&config.borrow());

    // Everything below up to `listen` has run in the sample too before its port opens.
    let title = {
        let (terminal, screen) = (terminal.clone(), tui.clone());
        title::start_terminal_title_updater(manager, move |text| match &screen {
            // In order with the frames.
            Some(_) => _ = terminal.write(text, None),
            None => console::write_stdout(text),
        })
    };
    let warner = Rc::new(RefreshTokenExpiryWarner::default());
    parts.warn_of_expiring_tokens(&warner);
    let saving = state.clone();
    let mut timers = vec![clock::set_interval(SAVE_INTERVAL_MS, move || drop(saving.persist()))];
    let sampling = parts.clone();
    timers.push(clock::set_interval(SAVE_INTERVAL_MS, move || {
        sampling.sample_quota_series();
        sampling.warn_of_expiring_tokens(&warner);
    }));
    start_ticks(&usage_store, TICK_MS);
    parts.prober.start();
    warn_of_unread_spend(&config.borrow(), &manager.list());
    let pool = manager.clone();
    let credit_monitor = CreditMonitor::new(Rc::new(move || pool.list()), CreditMonitorOptions::default());
    credit_monitor.start();
    parts.warmer.start()?;

    let mut stops = Stops { signals: Signals::new()?, quits };
    if let Err(err) = server.listen(port, &bind_host).await {
        return Err(report_listen_error(&err, port));
    }
    if local_ai.enabled() && local_ai.config().is_some_and(|c| c.auto_start) {
        local_ai.start_in_background();
    }
    announce_egress();
    let held = early.as_ref().map(EarlyConsole::release).unwrap_or_default();
    match &tui {
        Some(tui) => {
            tui.start();
            // In the order they were said, ahead of the line that follows them.
            for line in held {
                console_log!("{line}");
            }
            console_log!("Listening on port {port} with {} account(s)", accounts.len());
        }
        None => print_banner(&config.borrow(), &accounts, &bind_host, port),
    }
    // Not waited for: the store is reached over the network, and the proxy serves meanwhile.
    credential_sync.start();
    remind_of_phishing();
    if tui.is_none() {
        // Under the TUI an installer's output would spoil the screen.
        let update = updater::AutoUpdate::from_config(&config.borrow(), false);
        start(async move { drop(updater::auto_update(update).await) });
    }

    stops.next().await;
    let stopping = async {
        if let Some(tui) = &tui {
            tui.stop();
        }
        title.stop();
        if tui.is_none() {
            console_log!("\n[TeamClaude] Shutting down...");
        }
        parts.prober.stop();
        credit_monitor.stop();
        parts.warmer.stop();
        credential_sync.stop();
        parts.event_loop.stop();
        for timer in &timers {
            timer.clear();
        }
        shut_down(&parts, &server, &drain, &state, &token_writer, &usage_store).await;
    };
    tokio::select! {
        () = stopping => {}
        // A second ctrl-c or signal: stop waiting, just go.
        () = stops.next() => {}
    }
    Ok(0)
}

/// Order and budget: `graceful_stop`. With `proxy.drainTimeoutSeconds` the requests in flight finish inside the window;
/// without it they are cut.
async fn shut_down(
    parts: &Parts,
    server: &Server,
    drain: &DrainState,
    state: &Rc<StatePersister>,
    writer: &Rc<TokenWriter>,
    usage_store: &Rc<Store>,
) {
    let drain_seconds = resolve_drain_timeout_seconds(&parts.config.borrow());
    let (closing, cutting, admitted) = (server.clone(), server.clone(), drain.clone());
    let (state, local_ai, store) = (state.clone(), parts.local_ai.clone(), usage_store.clone());
    let (waited, counted, cut_off) = (drain.clone(), drain.clone(), drain.clone());
    let cut = Rc::new(Cell::new(false));
    let was_cut = cut.clone();
    let hooks = ShutdownHooks {
        close_admissions: Rc::new(move || {
            admitted.start();
            closing.close();
            if let Some(seconds) = drain_seconds {
                console_log!(
                    "[TeamClaude] Draining: refusing new requests, waiting up to {}s for {} in-flight request(s); signal again to stop waiting",
                    js::to_string(seconds),
                    admitted.status().in_flight
                );
            }
        }),
        cut_connections: Rc::new(move || {
            cut.set(true);
            cutting.close_all_connections();
        }),
        persist_quota: Rc::new(move || {
            let (state, drain, cut) = (state.clone(), cut_off.clone(), was_cut.get());
            Box::pin(async move {
                // What was cut still says so and books what it used, so that the save has it.
                if cut {
                    drain.wait_for_idle(CUT_SETTLE_MS).await;
                }
                state.persist().await;
            })
        }),
        // The local instance goes with the server that started it, once the requests it served are done.
        stop_services: Rc::new(move || local_ai.stop()),
        close_stores: Rc::new(move || close_usage_store(&store)),
        wait_for_idle: Rc::new(move |ms| {
            let drain = waited.clone();
            Box::pin(async move { drain.wait_for_idle(ms).await })
        }),
        in_flight: Rc::new(move || counted.status().in_flight),
    };
    let mut stop = GracefulStop::<AccountRef>::new(drain_seconds, hooks, &*parts.manager, &**writer);
    stop.barrier_seconds = SHUTDOWN_TOKEN_BARRIER_SECONDS;
    for account in graceful_stop(stop).await.unsaved {
        console_error!(
            "[TeamClaude] The refreshed token of \"{}\" could not be saved before exit; the account may need: teamclaude login",
            safe_line(&account.name(), 64)
        );
    }
}

/// Said once at the start: a value that is set and cannot turn the drain on would leave SIGTERM stopping at once with
/// nothing to say why.
fn warn_of_drain_timeout(config: &Value) {
    let set = &config["proxy"]["drainTimeoutSeconds"];
    if !set.is_null() && js::number_of(set) != 0.0 && resolve_drain_timeout_seconds(config).is_none() {
        console_error!(
            "[TeamClaude] proxy.drainTimeoutSeconds must be a positive number of seconds; it is ignored, and SIGTERM stops at once"
        );
    }
}

/// A cap in money is judged against a figure that only the probe reads: no answer carries it.
fn warn_of_unread_spend(config: &Value, accounts: &[AccountRef]) {
    let probing = seconds(&config["quotaProbeSeconds"]) > 0.0;
    if !probing && accounts.iter().any(|a| a.borrow().max_spend.is_some()) {
        console_error!(
            "[TeamClaude] accounts[].maxSpend is set but the quota probe is off (quotaProbeSeconds = 0) — the spend figure it is judged against is only refreshed by the probe, so the cap only binds after a manual `p` refresh; run `teamclaude probe <seconds>`"
        );
    }
}

/// Name an outgoing proxy, above all one that came from the environment: it changes where every byte goes.
fn announce_egress() {
    let egress = get_upstream_proxy();
    if let Some(proxy) = &egress.proxy {
        let via = egress.source.strip_prefix("env:").map(|name| format!(" (from {name})")).unwrap_or_default();
        console_log!("[TeamClaude] Upstream proxy: {}{via}", describe_proxy(Some(proxy)));
    } else if let Some(dropped) = describe_self_proxy(&egress) {
        // Almost always a shell that ran `eval "$(teamclaude env)"` before starting the server.
        console_log!("[TeamClaude] Upstream proxy: direct — {dropped}");
    }
}

fn print_banner(config: &Value, accounts: &[Value], bind_host: &str, port: u16) {
    let line = "=".repeat(60);
    let reach = if bind_host == "127.0.0.1" {
        "(localhost only)"
    } else {
        "(reachable off-box — ensure proxy.apiKey is set)"
    };
    let upstream = &config["upstream"];
    let upstream = if truthy(upstream) { js::string_of(upstream) } else { DEFAULT_UPSTREAM.into() };
    console_log!("");
    console_log!("{line}");
    console_log!("  TeamClaude Proxy");
    console_log!("{line}");
    console_log!("  Bind:       {bind_host}:{port} {reach}");
    console_log!("  Accounts:   {}", accounts.len());
    console_log!("  Threshold:  {}%", js::to_fixed(js::number_of(&threshold_of(config)) * 100.0, 0));
    console_log!("  Upstream:   {upstream}");
    console_log!("");
    for (i, account) in accounts.iter().enumerate() {
        console_log!("  [{}] {} ({})", i + 1, js::string_of(&account["name"]), js::string_of(&account["type"]));
    }
    console_log!("");
    console_log!("  Run Claude through proxy:  teamclaude run");
    console_log!("  Show env vars:             teamclaude env");
    console_log!("{line}");
    console_log!("");
}

/// Signed in to callback.net, this install's tokens live in the store there, and the code of a sign-in that somebody
/// else started would hand them over. So this is said at every start.
fn remind_of_phishing() {
    if !matches!(load_callback_token(), Ok(Some(_))) {
        return;
    }
    console_log!("[TeamClaude] Signed in to callback.net: account tokens are synced to your credential store there.");
    for line in CALLBACK_PHISHING_WARNING {
        console_log!("[TeamClaude] {line}");
    }
}

/// What asks the server to stop.
struct Stops {
    signals: Signals,
    quits: UnboundedReceiver<()>,
}

impl Stops {
    async fn next(&mut self) {
        tokio::select! {
            () = self.signals.next() => {}
            // Without a TUI the channel is closed.
            Some(()) = self.quits.recv() => {}
        }
    }
}

/// SIGINT, SIGTERM and SIGHUP: a terminal that closed ends the server in order too.
struct Signals([Signal; 3]);

impl Signals {
    fn new() -> Result<Self> {
        let listen = |kind| signal(kind).map_err(|e| Error::syscall("signal", &e));
        Ok(Self([listen(SignalKind::interrupt())?, listen(SignalKind::terminate())?, listen(SignalKind::hangup())?]))
    }

    async fn next(&mut self) {
        let [int, term, hup] = &mut self.0;
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
}

/// Say what is wrong with the port, for a person to act on.
fn report_listen_error(err: &Error, port: u16) -> Error {
    match err.code() {
        Some("EADDRINUSE") => {
            console_error!("[TeamClaude] Port {port} is already in use.");
            console_error!("Another TeamClaude proxy may already be running.");
            console_error!("Check the existing server with: teamclaude status");
            console_error!("Find the listener with: lsof -nP -iTCP:{port} -sTCP:LISTEN");
        }
        Some("EACCES") => {
            console_error!("[TeamClaude] Permission denied while listening on port {port}.");
            console_error!("Choose a non-privileged port in the TeamClaude config.");
        }
        _ => console_error!("[TeamClaude] Failed to listen on port {port}: {}", err.message),
    }
    Error::exit(1)
}
