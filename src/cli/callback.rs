//! `callback` (`src/index.js`, 218–223 and 3187–3331). `update` is `updater::update_command`.

use serde_json::Value;

use super::Args;
use super::helpers::{is_proxy_up, notify_server};
use crate::callback_auth::{
    CALLBACK_PHISHING_WARNING, CallOptions, CallbackUser, callback_client_id, callback_whoami, get_callback_auth_path,
    load_callback_token, login_callback, login_required, logout_callback, save_callback_token,
};
use crate::claude_env::valid_port;
use crate::clock::{self, with_timeout};
use crate::config::{load_config, load_or_create_config};
use crate::control_client::control_fetch;
use crate::error::{Error, Result};
use crate::js::{self, truthy};
use crate::login_flow::{Lines, PasteInput, is_remote_session, open_browser};
use crate::safe_text::sanitize_text;
use crate::transport::fetch::FetchOptions;
use crate::{console_error, console_log};

const CALLBACK_USAGE: [&str; 4] = [
    "Usage: teamrouter callback login [--no-browser] [--force]   Sign this install in to callback.net",
    "       teamrouter callback status                            Show who is signed in",
    "       teamrouter callback sync                              Reconcile the running server with the credential store now",
    "       teamrouter callback logout                            Revoke the session and forget it",
];

/// `Name <email>`, whichever parts the profile has.
fn describe_callback_user(me: &CallbackUser) -> String {
    match (&me.name, &me.email) {
        (Some(name), Some(email)) => format!("{name} <{email}>"),
        _ => [&me.name, &me.email, &me.id]
            .into_iter()
            .flatten()
            .next()
            .cloned()
            .unwrap_or_else(|| "an unnamed user".into()),
    }
}

/// One line from stdin, after `prompt` on stderr. An error when stdin ends, or Ctrl-C is pressed, before a line
/// arrives, so that a piped-in empty stdin fails rather than hangs.
async fn read_line_from_stdin(prompt: &str) -> Result<String> {
    let input = PasteInput::stdin();
    let interactive = input.is_tty;
    crate::console::write_stderr(prompt);
    let mut lines = Lines::new(input.reader);
    let interrupted = async {
        if !interactive || tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let answer = tokio::select! {
        line = lines.next() => line.ok_or_else(|| Error::new("stdin closed before a code was entered")),
        () = interrupted => Err(Error::new("cancelled")),
    };
    // Once listened to, the signal no longer ends the process by itself.
    if interactive {
        tokio::task::spawn_local(async {
            if tokio::signal::ctrl_c().await.is_ok() {
                std::process::exit(130);
            }
        });
    }
    answer
}

fn message_of(err: &Error) -> String {
    if err.message.is_empty() { err.stack() } else { err.message.clone() }
}

/// `callbackCommand`.
pub async fn callback_command(args: &Args) -> Result<i32> {
    match args.rest().first().map(String::as_str) {
        Some("login") => login(args).await,
        None | Some("status") => status().await,
        Some("logout") => logout().await,
        Some("sync") => sync().await,
        Some(_) => {
            console_error!("{}", CALLBACK_USAGE.join("\n"));
            Ok(1)
        }
    }
}

/// An authorization-code flow with PKCE whose redirect is callback.net's show-code page, so the browser that approves
/// it can be on any machine. The token is this install's own and lives beside the config.
async fn login(args: &Args) -> Result<i32> {
    if !args.has("--force") && load_callback_token()?.is_some() {
        match callback_whoami(&CallOptions::default()).await {
            Ok(me) => {
                console_log!("Already signed in to callback.net as {}.", describe_callback_user(&me));
                console_log!("Run `teamrouter callback logout` first, or pass --force to sign in again.");
                return Ok(0);
            }
            // A session the server no longer honours is replaced; anything else is no reason to throw a working
            // token away.
            Err(err) if !login_required(&err) => {
                console_error!("Could not check the existing callback.net session: {}", message_of(&err));
                console_error!("Pass --force to sign in again regardless.");
                return Ok(1);
            }
            Err(_) => {}
        }
    }
    if callback_client_id().is_empty() {
        console_error!(
            "No callback.net client id is configured. Set TEAMROUTER_CALLBACK_CLIENT_ID to the OAuth2 app id to sign in as."
        );
        return Ok(1);
    }
    let on_url = |url: &str| {
        for line in CALLBACK_PHISHING_WARNING {
            console_log!("{line}");
        }
        console_log!("");
        console_log!("Open this URL to sign in to callback.net:");
        console_log!("");
        console_log!("  {url}");
        console_log!("");
        // Over SSH a browser opened here is one nobody would see.
        if !args.has("--no-browser") && !is_remote_session() {
            open_browser(url);
        }
    };
    let read_code = || read_line_from_stdin("Paste the code callback.net shows after you approve: ");
    let token = match login_callback(None, &CallOptions::default(), on_url, read_code).await {
        Ok(token) => token,
        Err(err) => {
            console_error!("callback.net sign-in failed: {}", sanitize_text(&message_of(&err)));
            return Ok(1);
        }
    };
    save_callback_token(&token).await?;
    let me = callback_whoami(&CallOptions::default()).await.ok();
    let who = me.map_or_else(String::new, |me| format!(" as {}", describe_callback_user(&me)));
    console_log!("Signed in to callback.net{who}");
    console_log!("Token saved to {}", get_callback_auth_path().display());
    // A running server syncs on reload. Signing in is no reason to create a config.
    if let Ok(Some(existing)) = load_config() {
        notify_server(&existing).await;
    }
    Ok(0)
}

async fn status() -> Result<i32> {
    match callback_whoami(&CallOptions::default()).await {
        Ok(me) => {
            console_log!("Signed in to callback.net as {}", describe_callback_user(&me));
            return Ok(0);
        }
        Err(err) if login_required(&err) => {
            if load_callback_token()?.is_some() {
                console_error!("The callback.net session has expired. Run `teamrouter callback login`.");
            } else {
                console_error!("Not signed in to callback.net. Run `teamrouter callback login`.");
            }
        }
        Err(err) => console_error!("Could not reach callback.net: {}", message_of(&err)),
    }
    Ok(1)
}

async fn logout() -> Result<i32> {
    let outcome = logout_callback(&CallOptions::default()).await?;
    if !outcome.was_signed_in {
        console_log!("Not signed in to callback.net.");
    } else if outcome.revoked {
        console_log!("Signed out of callback.net.");
    } else {
        console_log!(
            "Signed out of callback.net locally (the session could not be revoked upstream; it expires on its own)."
        );
    }
    Ok(0)
}

/// The running server owns the fleet, so the pass runs there: a reload is what triggers it.
async fn sync() -> Result<i32> {
    let config = load_or_create_config().await?;
    let port = &config["proxy"]["port"];
    let up = match valid_port(Some(port)) {
        Ok(port) => is_proxy_up(port).await,
        Err(_) => false,
    };
    if !up {
        console_error!("No server is running; it syncs with callback.net when it starts, on every reload, and daily.");
        return Ok(1);
    }
    notify_server(&config).await;
    // The reload hands the pass off without waiting for it, so status is read after the pass has had its time.
    let base = format!("http://localhost:{}", js::string_of(port));
    let key = config["proxy"].get("apiKey").map_or_else(|| "undefined".into(), js::string_of);
    let mut status = Value::Null;
    for _ in 0..20 {
        let seen = &status["callbackSync"];
        if truthy(&seen["lastSyncAt"]) || truthy(&seen["lastError"]) {
            break;
        }
        clock::sleep(500.0).await;
        status = read_status(&base, &key).await.unwrap_or(Value::Null);
    }
    let synced = &status["callbackSync"];
    if !truthy(synced) {
        console_log!("Reload sent.");
        return Ok(0);
    }
    if truthy(&synced["lastError"]) {
        console_error!("Sync failed: {}", js::string_of(&synced["lastError"]));
        return Ok(1);
    }
    let rows = &synced["rows"];
    let plural = if rows.as_f64() == Some(1.0) { "" } else { "s" };
    let last = &synced["lastSyncAt"];
    let pass = if truthy(last) {
        let at = last.as_str().map_or_else(|| js::number_of(last), js::date::parse);
        let at = js::date::iso(at).ok_or_else(|| Error::new("Invalid time value").with_name("RangeError"))?;
        format!(" (last pass {at})")
    } else {
        String::new()
    };
    let rows = synced.get("rows").map_or_else(|| "undefined".into(), js::string_of);
    console_log!("Synced with callback.net: {rows} account{plural} in the store{pass}.");
    Ok(0)
}

async fn read_status(base: &str, key: &str) -> Option<Value> {
    let options = FetchOptions { headers: [("x-api-key", key)].into(), ..FetchOptions::default() };
    let exchange = async { control_fetch(base, "/status", options).await?.json().await };
    with_timeout(5_000.0, exchange).await?.ok()
}
