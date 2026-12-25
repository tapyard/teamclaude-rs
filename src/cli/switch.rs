//! `switch`, for the fleet and for one session (`src/index.js`, 2235–2414).
//!
//! A manual switch against a running server, the headless equivalent of `s` in the TUI. Nothing is written to the
//! config: the switch is a runtime preference that dies with the process, so only the server can answer or apply it.

use serde_json::{Value, json};

use super::Args;
use super::account_ops::refused_by_server;
use crate::claude_code_surface::{move_command, render_status_line};
use crate::config::load_or_create_config;
use crate::error::{Error, Result};
use crate::safe_text::shell_word;
use crate::transport::fetch::{FetchOptions, FetchResponse, fetch};
use crate::{console, console_error, console_log, env, js};

const PIN_USAGE: &str = "Usage: teamclaude switch --session [<id>] --to <account>   (the account is the last word, whatever it looks like; nothing else may be given)";

/// The running server as the config names it.
struct Server {
    port: String,
    api_key: String,
}

impl Server {
    fn of(config: &Value) -> Self {
        let text = |key: &str| config["proxy"].get(key).map_or_else(|| "undefined".into(), js::string_of);
        Self { port: text("port"), api_key: text("apiKey") }
    }

    async fn get(&self, path: &str) -> Result<FetchResponse> {
        let request =
            FetchOptions { headers: [("x-api-key", self.api_key.as_str())].into(), ..FetchOptions::default() };
        fetch(&format!("http://localhost:{}{path}", self.port), request).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<FetchResponse> {
        let mut request = FetchOptions::post_json(body);
        request.headers.set("x-api-key", self.api_key.as_str());
        fetch(&format!("http://localhost:{}{path}", self.port), request).await
    }

    /// Say that the server is not to be reached, and why.
    fn unreachable(&self, err: &Error) -> Error {
        console_error!("Cannot connect to proxy at localhost:{}", self.port);
        console_error!("Is the server running? Start with: teamclaude server");
        if !err.message.is_empty() {
            console_error!("Details: {}", err.message);
        }
        Error::exit(1)
    }
}

/// `switchCommand`.
pub async fn switch_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let server = Server::of(&config);
    let name = args.rest().first().map(String::as_str).filter(|w| !w.is_empty() && !w.starts_with('-'));

    if args.has("--session") || args.has("--to") {
        return switch_session(args, &server, name).await;
    }

    let Some(name) = name else { return list_accounts(&server).await };
    let response = match server.post("/teamclaude/switch", &json!({"account": name})).await {
        Ok(response) => response,
        Err(err) => return Err(server.unreachable(&err)),
    };
    let (ok, status) = (response.ok(), response.status);
    let data = response.json().await.unwrap_or_else(|_| json!({}));
    if !ok {
        // A server too old to know this address forwards the request upstream instead.
        refused_by_server("Switch", &server.port, status, &data);
        return Ok(1);
    }
    let account = shown(&data, "account");
    console_log!("Switched to \"{account}\"");
    // Recorded is not the same as in effect: rotation skips an account it cannot use on the very next request.
    if data["eligible"] == false {
        console_error!(
            "Warning: \"{account}\" is {}, so requests will not route to it until that changes.",
            reason(&data)
        );
    }
    // Run from inside a Claude Code session, this is easy to mistake for moving just that session.
    if env::var("CLAUDE_CODE_SESSION_ID").is_some_and(|id| !id.is_empty()) {
        console_log!(
            "This moved every session that is not pinned. To move only this one: teamclaude switch --session --to {}",
            shell_word(name)
        );
    }
    Ok(0)
}

/// `${value[key]}`.
fn shown(value: &Value, key: &str) -> String {
    value.get(key).map_or_else(|| "undefined".into(), js::string_of)
}

fn reason(data: &Value) -> String {
    if js::truthy(&data["reason"]) { shown(data, "reason") } else { "not currently eligible".into() }
}

async fn list_accounts(server: &Server) -> Result<i32> {
    let response = match server.get("/teamclaude/status").await {
        Ok(response) => response,
        Err(err) => return Err(server.unreachable(&err)),
    };
    // Something answered on the port. Whether it is our proxy is a separate question, and getting it wrong would
    // blame a down server for a reply that could not be read, or report one as an empty fleet.
    let status = response.status;
    let data = if response.ok() { response.json().await.ok() } else { None };
    let Some((data, accounts)) = data.as_ref().and_then(|d| Some((d, d["accounts"].as_array()?))) else {
        console_error!("Unexpected reply from localhost:{} (HTTP {status}) — no account list in it.", server.port);
        console_error!("Something is listening there, but it does not answer like this teamclaude version.");
        return Ok(1);
    };
    if accounts.is_empty() {
        console_log!("No accounts configured.");
        return Ok(0);
    }
    for account in accounts {
        // What would stop traffic reaching an account.
        let state = if js::truthy(&account["disabled"]) {
            Some("disabled".to_string())
        } else {
            let status = &account["status"];
            (js::truthy(status) && status != "active").then(|| js::string_of(status))
        };
        let current = if account.get("name") == data.get("currentAccount") { '*' } else { ' ' };
        let state = state.map(|s| format!("  ({s})")).unwrap_or_default();
        console_log!("{current} {}{state}", shown(account, "name"));
    }
    console_log!("\nSwitch with: teamclaude switch <name>");
    Ok(0)
}

/// `teamclaude switch <account> --session [<id>]`: hold one client session on an account, leaving the rest of the
/// fleet alone. `--session [<id>] --to <account>` does the same with the account last. `--clear` drops the pin,
/// `--stay` declines the move advice, and no account prints that advice. The id defaults to
/// $CLAUDE_CODE_SESSION_ID, which Claude Code exports to the commands it runs.
async fn switch_session(args: &Args, server: &Server, positional: Option<&str>) -> Result<i32> {
    // `args`, the command first.
    let words: Vec<&str> = args.command().into_iter().chain(args.rest().iter().map(String::as_str)).collect();
    let to_at = words.iter().position(|w| *w == "--to");
    // Exactly `switch --session [<id>] --to <account>`: the account is the last word, verbatim even when shaped like
    // a flag, and nothing may follow it.
    if let Some(to_at) = to_at {
        let id_ok = to_at == 2 || (to_at == 3 && words.get(2).is_some_and(|w| !w.starts_with('-')));
        let session_second = words.get(1) == Some(&"--session");
        if words.len() > to_at + 2 && session_second && id_ok {
            console_error!(
                "Unexpected words after the account \"{}\": {}. Quote an account name with spaces as one word.",
                words.get(to_at + 1).copied().unwrap_or_default(),
                words.get(to_at + 2..).unwrap_or_default().join(" ")
            );
            return Ok(1);
        }
        if words.len() != to_at + 2 || !session_second || !id_ok {
            console_error!("{PIN_USAGE}");
            return Ok(1);
        }
    }
    let before_to = words.get(..to_at.unwrap_or(words.len())).unwrap_or_default();
    let given = before_to
        .iter()
        .position(|w| *w == "--session")
        .and_then(|at| before_to.get(at + 1))
        .filter(|w| !w.is_empty() && !w.starts_with('-'))
        .map(|w| w.to_string());
    let clear = before_to.contains(&"--clear");
    let name = match to_at {
        None => positional,
        Some(at) => words.get(at + 1).copied().filter(|w| !w.is_empty()),
    };
    let session_id = given.or_else(|| env::var("CLAUDE_CODE_SESSION_ID").filter(|id| !id.is_empty()));
    let Some(session_id) = session_id else {
        console_error!(
            "No session to pin: pass --session <id>, or run this from inside a Claude Code session (it reads $CLAUDE_CODE_SESSION_ID)."
        );
        return Ok(1);
    };
    let decline = before_to.contains(&"--stay");
    if decline && (clear || name.is_some()) {
        console_error!(
            "Usage: teamclaude switch --session [<id>] --stay   (--stay keeps the session where it is, so it takes no account and no --clear)"
        );
        return Ok(1);
    }
    let short = js::string::utf16_slice(&session_id, 0, 8);
    if !clear && name.is_none() && !decline {
        return session_advice_report(args, server, &session_id).await;
    }
    let (path, body) = if decline {
        ("/teamclaude/session-advice/decline", json!({"sessionId": session_id}))
    } else {
        ("/teamclaude/session-pin", json!({"sessionId": session_id, "account": name.filter(|_| !clear)}))
    };
    let response = match server.post(path, &body).await {
        Ok(response) => response,
        Err(err) => return Err(server.unreachable(&err)),
    };
    let (ok, status) = (response.ok(), response.status);
    let data = response.json().await.unwrap_or_else(|_| json!({}));
    if !ok {
        refused_by_server("Session pin", &server.port, status, &data);
        return Ok(1);
    }
    if clear {
        if js::truthy(&data["cleared"]) {
            console_log!("Session {short} unpinned; it follows the fleet again.");
        } else {
            console_log!("Session {short} had no pin.");
        }
        return Ok(0);
    }
    if decline {
        if js::truthy(&data["recorded"]) {
            console_log!("Session {short} stays where it is; its move advice is held for the cooldown.");
        } else {
            console_log!("Session move advice is off (sessionAdvice.enabled), so there was nothing to hold.");
        }
        return Ok(0);
    }
    let account = shown(&data, "account");
    console_log!("Session {short} pinned to \"{account}\"; other sessions are unchanged.");
    if data["eligible"] == false {
        console_error!(
            "Warning: \"{account}\" is {}, and a pinned session does not rotate away, so its requests will fail until that changes.",
            reason(&data)
        );
    }
    // A pin on an id no request carries pins nothing. Said rather than left to be discovered: the id may not be the
    // one this session sends the proxy, or the session may not go through the proxy at all.
    if data["seen"] == false {
        console_error!(
            "Warning: the proxy has not seen a request from session {short} in the last hour. The pin applies once one arrives; if this session does not run through teamclaude, or sends a different session id, it never will."
        );
    }
    Ok(0)
}

/// `teamclaude switch --session [<id>]` with no account: the session's account, each account's weekly usage and the
/// server's move advice (`--json`: raw).
async fn session_advice_report(args: &Args, server: &Server, session_id: &str) -> Result<i32> {
    let path = format!("/teamclaude/session-advice?session={}", js::string::encode_uri_component(session_id));
    let response = match server.get(&path).await {
        Ok(response) => response,
        Err(err) => return Err(server.unreachable(&err)),
    };
    let (ok, status) = (response.ok(), response.status);
    let advice = response.json().await.unwrap_or_else(|_| json!({}));
    if !ok {
        match advice["error"].as_str() {
            Some(error) => console_error!("{error}"),
            None => console_error!(
                "Session advice failed: unexpected reply from localhost:{} (HTTP {status}).",
                server.port
            ),
        }
        return Ok(1);
    }
    if args.has("--json") {
        console::write_stdout(&format!("{}\n", js::stringify_indent(&advice, 2)));
        return Ok(0);
    }
    let quota = match server.get("/teamclaude/quota").await {
        Ok(response) if response.ok() => response.json().await.unwrap_or_default(),
        Ok(_) => Value::Null,
        Err(err) => return Err(server.unreachable(&err)),
    };
    console_log!("{}", render_status_line(&advice, &quota));
    console_log!("reason: {}", shown(&advice, "reason"));
    if let Some(command) = move_command(&advice, Some(session_id)) {
        console_log!("move command: {command}");
    }
    Ok(0)
}
