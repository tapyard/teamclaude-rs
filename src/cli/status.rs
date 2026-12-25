//! `status`, `local`, `attach` (`src/index.js`, 2048–2213). `dashboard` is not ported.

use std::io::IsTerminal;
use std::rc::Rc;

use serde_json::Value;

use super::Args;
use crate::brand::env_var;
use crate::claude_env::valid_port;
use crate::clock::with_timeout;
use crate::config::{get_config_path, home_dir, live, load_or_create_config};
use crate::console::write_stdout;
use crate::error::{Error, Result};
use crate::js::{self, truthy};
use crate::local_ai::{local_ai_home, resolve_local_ai_config};
use crate::login_flow::platform;
use crate::oxinfer_install::{FetchSettings, install_oxinfer, list_installed};
use crate::service::log_path;
use crate::status_renderer::{RenderOptions, local_ai_text, render_status};
use crate::transport::fetch::{FetchOptions, fetch};
use crate::tui::attach::run_attach;
use crate::tui_remote::RemoteControl;
use crate::{console_error, console_log};

/// What the control plane is shown: `config.proxy.apiKey` as `fetch` would put a header value.
fn api_key(config: &Value) -> String {
    config["proxy"].get("apiKey").map_or_else(|| "undefined".into(), js::string_of)
}

fn port_text(config: &Value) -> String {
    config["proxy"].get("port").map_or_else(|| "undefined".into(), js::string_of)
}

/// `GET /teamclaude/status` of the server on this machine, as JSON, within `timeout_ms`; `None` when it ran out.
async fn read_status(config: &Value, timeout_ms: f64) -> Option<Result<Value>> {
    let url = format!("http://localhost:{}/teamclaude/status", port_text(config));
    let options = FetchOptions { headers: [("x-api-key", api_key(config).as_str())].into(), ..FetchOptions::default() };
    let exchange = async { fetch(&url, options).await?.json().await };
    with_timeout(timeout_ms, exchange).await
}

/// `statusCommand`.
pub async fn status_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let color_arg = args.value_of("--color").or_else(|| args.0.iter().find_map(|a| a.strip_prefix("--color=")));
    let color = color_arg == Some("always") || (color_arg != Some("never") && std::io::stdout().is_terminal());

    // A connection that is accepted and never answered is a stalled server, and would hang this command.
    let configured = env_var("STATUS_TIMEOUT_MS").map_or(f64::NAN, |v| js::parse_number(&v));
    let timeout_ms = if configured > 0.0 { configured } else { 5_000.0 };

    match read_status(&config, timeout_ms).await {
        Some(Ok(data)) => {
            let text = if args.has("--json") {
                js::stringify_indent(&data, 2)
            } else {
                render_status(&data, RenderOptions { color, ..RenderOptions::default() })
            };
            write_stdout(&format!("{text}\n"));
            Ok(0)
        }
        None => {
            console_error!(
                "Proxy at localhost:{} did not answer status within {}ms.",
                port_text(&config),
                js::to_string(timeout_ms)
            );
            console_error!("The process may be overloaded or its event loop may be stalled.");
            console_error!("Check the service log: {}", log_path(&home_dir().to_string_lossy(), platform()));
            Ok(1)
        }
        Some(Err(err)) => {
            console_error!("Cannot connect to proxy at localhost:{}", port_text(&config));
            console_error!("Is the server running? Start with: teamclaude server");
            if !err.message.is_empty() {
                console_error!("Details: {}", err.message);
            }
            Ok(1)
        }
    }
}

/// `localCommand`: `local install` downloads and verifies oxinfer; `local status` shows the running server's
/// instance, or what is configured and installed when no server answers.
pub async fn local_command(args: &Args) -> Result<i32> {
    let sub = args.rest().first().map(String::as_str);
    let config = load_or_create_config().await?;
    let home = local_ai_home(&get_config_path());
    match sub {
        Some("install") => local_install(args, &config, &home.join("oxinfer"), &home).await,
        None | Some("status") => local_status(&config, &home).await,
        Some(_) => {
            console_error!("Usage: teamclaude local install [--version X.Y.Z]   Download and verify oxinfer");
            console_error!("       teamclaude local status                     Show the local AI instance");
            Ok(1)
        }
    }
}

async fn local_install(args: &Args, config: &Value, root: &std::path::Path, home: &std::path::Path) -> Result<i32> {
    let cfg = match resolve_local_ai_config(&config["localAI"], home) {
        Ok(cfg) => cfg,
        Err(err) => {
            console_error!("Bad localAI setting in {}: {}", get_config_path().display(), err.message);
            return Ok(1);
        }
    };
    if let Some(binary) = cfg.as_ref().and_then(|c| c.binary.as_deref()).filter(|b| !b.is_empty()) {
        console_log!("localAI.binary is set ({binary}): that executable is used, and nothing is downloaded.");
        return Ok(0);
    }
    let version = args.value_of("--version").map(str::to_string).or_else(|| cfg.map(|c| c.version));
    let version = version.filter(|v| !v.is_empty()).unwrap_or_else(|| "latest".into());
    let settings = FetchSettings {
        log: Rc::new(|line| console_log!("{}", line.strip_prefix("[TeamClaude] ").unwrap_or(line))),
        ..FetchSettings::default()
    };
    match install_oxinfer(&version, root, &settings).await {
        Ok(outcome) => {
            let installed = outcome.installed;
            let how = if outcome.fresh { " installed" } else { " already installed" };
            console_log!("oxinfer {}{how}", installed.version);
            console_log!("  binary:  {}", installed.binary.display());
            console_log!(
                "  release: {}, sha256 {} (checked against the GitHub release)",
                installed.asset,
                installed.digest
            );
            console_log!("  binary sha256 {} (checked again at each launch)", installed.binary_sha256);
            Ok(0)
        }
        Err(err) => {
            console_error!("Could not install oxinfer: {}", err.message);
            Ok(1)
        }
    }
}

/// Print the running server's instance; false when the answer is none that can be read.
fn show_local(data: &Value) -> bool {
    if data.is_null() {
        return false;
    }
    let local = &data["localAI"];
    console_log!("Local AI    {}", local_ai_text(local));
    if let Some(models) = local["models"].as_array().filter(|m| !m.is_empty()) {
        let names: Vec<String> =
            models.iter().map(|m| if m.is_null() { String::new() } else { js::string_of(m) }).collect();
        let images = if truthy(&local["imageModel"]) {
            format!(" (images: {})", js::string_of(&local["imageModel"]))
        } else {
            String::new()
        };
        console_log!("  models    {}{images}", names.join(", "));
    }
    for line in local["log"].as_array().into_iter().flatten() {
        console_log!("  | {}", js::string_of(line));
    }
    true
}

async fn local_status(config: &Value, home: &std::path::Path) -> Result<i32> {
    if let Some(Ok(data)) = read_status(config, 5_000.0).await
        && show_local(&data)
    {
        return Ok(0);
    }
    console_log!("No server answers on port {}.", port_text(config));
    match resolve_local_ai_config(&config["localAI"], home) {
        Ok(cfg) => {
            let enabled = if cfg.as_ref().is_some_and(|c| c.enabled) { "enabled" } else { "not enabled" };
            let which = match cfg.as_ref().and_then(|c| c.binary.as_deref()).filter(|b| !b.is_empty()) {
                Some(binary) => format!(", binary {binary}"),
                None => format!(", version {}", cfg.as_ref().map_or("latest", |c| c.version.as_str())),
            };
            console_log!("localAI: {enabled}{which}");
        }
        Err(err) => console_log!("localAI: bad setting: {}", err.message),
    }
    let installs = list_installed(&home.join("oxinfer"));
    if installs.is_empty() {
        console_log!("No oxinfer installed (teamclaude local install).");
    }
    for install in installs {
        console_log!(
            "Installed: oxinfer {} at {} (release sha256 {})",
            install.version,
            install.binary.display(),
            install.digest
        );
    }
    Ok(0)
}

/// `attachCommand`: the interactive screen against a server that is already running.
pub async fn attach_command(_args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    // Where the server actually binds: a host set in the config or the environment is not reachable as localhost. A
    // wildcard is not an address to dial.
    let bound = env_var("HOST")
        .filter(|h| !h.is_empty())
        .or_else(|| Some(&config["proxy"]["host"]).filter(|h| truthy(h)).map(js::string_of))
        .unwrap_or_else(|| "127.0.0.1".into());
    let host = if bound == "0.0.0.0" || bound == "::" { "127.0.0.1".to_string() } else { bound };

    // Checked before connecting: the screen needs raw-mode input.
    if !std::io::stdin().is_terminal() {
        console_error!("teamclaude attach needs a terminal. For a one-shot readout use: teamclaude status");
        return Ok(1);
    }

    let key = config["proxy"].get("apiKey").filter(|k| !k.is_null()).map(js::string_of);
    let first = match valid_port(config["proxy"].get("port")) {
        Ok(port) => {
            let mut control = RemoteControl::new(port, key);
            control.host = host.clone();
            let control = Rc::new(control);
            control.status().await.map(|status| (control, status))
        }
        Err(err) => Err(err),
    };
    // Fail here, with a usable message, not inside the screen.
    let (control, status) = match first {
        Ok(first) => first,
        Err(err) => {
            console_error!("Cannot connect to proxy at {host}:{}", port_text(&config));
            console_error!("Is the server running? Start with: teamclaude server");
            if !err.message.is_empty() {
                console_error!("Details: {}", err.message);
            }
            return Err(Error::exit(1));
        }
    };
    run_attach(control, live(config), &status).await;
    Ok(0)
}
