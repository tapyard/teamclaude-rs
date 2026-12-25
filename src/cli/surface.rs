//! Claude Code's status line and Stop hook (`src/index.js`, 2416–2546).
//!
//! Both run inside Claude Code on every turn, so neither may fail it: a server that is down or slow costs at most a
//! second, and they exit 0 regardless.

use std::io::{IsTerminal, Read};

use serde_json::Value;
use tokio::sync::oneshot;

use super::Args;
use crate::advice_notice_state::{is_session_id, notice_dir, stop_hook_turn};
use crate::brand::env_var;
use crate::claude_code_surface::render_status_line;
use crate::clock::with_timeout;
use crate::config::load_config_with;
use crate::control_client::control_fetch;
use crate::error::{Error, Result};
use crate::transport::fetch::FetchOptions;
use crate::{console, env, js};

/// Claude Code's JSON on stdin is not larger than this.
const MAX_STDIN_BYTES: usize = 256 * 1024;

/// How long stdin may stay open.
const STDIN_TIMEOUT_MS: f64 = 1_000.0;

/// Read all of `input`, failing when it is larger than the cap.
fn read_capped(mut input: impl Read) -> Result<String> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let read = match input.read(&mut chunk) {
            Ok(0) => return Ok(String::from_utf8_lossy(&bytes).into_owned()),
            Ok(read) => read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::syscall("read", &err)),
        };
        bytes.extend_from_slice(chunk.get(..read).unwrap_or_default());
        if bytes.len() > MAX_STDIN_BYTES {
            return Err(Error::new("stdin too large"));
        }
    }
}

/// Claude Code's JSON on stdin, `{}` when there is none. An error, as for invalid JSON, on more than 256 KiB or a
/// stdin still open after a second.
async fn read_stdin_json() -> Result<Value> {
    let empty = || Value::Object(serde_json::Map::new());
    if std::io::stdin().is_terminal() {
        return Ok(empty());
    }
    // A thread of its own, not the runtime's: a read that never returns must not hold the process open.
    let (sender, receiver) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(read_capped(std::io::stdin().lock()));
    });
    let text = match with_timeout(STDIN_TIMEOUT_MS, receiver).await {
        Some(Ok(text)) => text?,
        _ => return Err(Error::new("stdin still open")),
    };
    if js::trim(&text).is_empty() { Ok(empty()) } else { js::parse(&text) }
}

/// How long the status line and the Stop hook wait for the server: a second, since Claude Code draws nothing while
/// they run. TEAMROUTER_SURFACE_TIMEOUT_MS sets another budget.
fn surface_timeout_ms() -> f64 {
    let configured = env_var("SURFACE_TIMEOUT_MS").map_or(f64::NAN, |v| js::parse_number(&v));
    if configured > 0.0 { configured } else { 1000.0 }
}

/// GET a control route of the running server; `Null` when it does not answer OK within the budget.
async fn surface_get(config: &Value, route: &str) -> Value {
    let proxy = &config["proxy"];
    let text = |key: &str| proxy.get(key).map_or_else(|| "undefined".into(), js::string_of);
    let request = FetchOptions { headers: [("x-api-key", text("apiKey").as_str())].into(), ..FetchOptions::default() };
    let base = format!("http://localhost:{}", text("port"));
    let exchange = async {
        let response = control_fetch(&base, route, request).await?;
        if response.ok() { response.json().await } else { Ok(Value::Null) }
    };
    match with_timeout(surface_timeout_ms(), exchange).await {
        Some(Ok(answer)) => answer,
        _ => Value::Null,
    }
}

/// The advice for stdin's session id, else for $CLAUDE_CODE_SESSION_ID: whether the two name the same session as the
/// proxy's header is not established. `None` when neither id names a session the proxy knows.
async fn surface_advice(config: &Value, stdin_id: &Value) -> Option<(String, Value)> {
    let mut ids: Vec<String> = Vec::new();
    for id in [stdin_id.as_str().map(str::to_string), env::var("CLAUDE_CODE_SESSION_ID")].into_iter().flatten() {
        if is_session_id(&id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    for id in ids {
        let route = format!("/session-advice?session={}", js::string::encode_uri_component(&id));
        let advice = surface_get(config, &route).await;
        if js::truthy(&advice["account"]) {
            return Some((id, advice));
        }
    }
    None
}

/// The config, when there is one that can be read. Neither command creates it, and neither looks at the outgoing
/// proxy: they only talk to the local server.
fn local_config() -> Option<Value> {
    load_config_with(false).ok().flatten()
}

/// `statuslineCommand`.
pub async fn statusline_command(_args: &Args) -> Result<i32> {
    let mut line = render_status_line(&Value::Null, &Value::Null);
    if let Some(config) = local_config() {
        let input = read_stdin_json().await.unwrap_or_default();
        let (found, quota) =
            tokio::join!(surface_advice(&config, &input["session_id"]), surface_get(&config, "/quota"));
        line = render_status_line(&found.map_or(Value::Null, |(_, advice)| advice), &quota);
    }
    console::write_stdout(&format!("{line}\n"));
    Ok(0)
}

/// `stopHookCommand`: no output on any failure of its own, so that the hook never decides the turn by it.
pub async fn stop_hook_command(_args: &Args) -> Result<i32> {
    let Some(config) = local_config() else { return Ok(0) };
    let Ok(input) = read_stdin_json().await else { return Ok(0) };
    let Some((id, advice)) = surface_advice(&config, &input["session_id"]).await else {
        return Ok(0);
    };
    if let Ok(Some(output)) = stop_hook_turn(&notice_dir(), &id, &advice) {
        console::write_stdout(&format!("{}\n", js::stringify(&output)));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_for_the_server_comes_from_the_environment() {
        let budget = |value| {
            let _env = crate::env::scoped(&[("TEAMROUTER_SURFACE_TIMEOUT_MS", value)]);
            surface_timeout_ms()
        };
        assert_eq!(budget(None), 1000.0);
        assert_eq!(budget(Some("250")), 250.0);
        for unusable in ["", "0", "-1", "soon"] {
            assert_eq!(budget(Some(unusable)), 1000.0, "{unusable}");
        }
    }
}
