//! The environment `run` and `env` give a client (`src/claude-env.js`).
//!
//! `env` prints `export` lines for `eval`, so everything interpolated is validated or quoted. No
//! `ANTHROPIC_API_KEY` is emitted: loopback is exempt from the key gate, and setting it would drop Claude Code
//! out of subscription mode.

use std::collections::HashSet;
use std::future::Future;

use serde_json::Value;

use crate::error::{Error, Result};
use crate::js::{self, truthy};

/// Percent-encode leaving only the unreserved set: `( ) ' ! *` would be shell syntax in an unquoted line.
pub fn encode_pin_component(s: &str) -> String {
    js::encode_uri_component(s)
        .replace('!', "%21")
        .replace('\'', "%27")
        .replace('(', "%28")
        .replace(')', "%29")
        .replace('*', "%2A")
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// `proxy.port` as a number in 1..65535. Strict: `parseInt` would turn "3456; touch x" into 3456.
pub fn valid_port(port: Option<&Value>) -> Result<u16> {
    let text = port.filter(|v| !v.is_null()).map(js::string_of).unwrap_or_default();
    let text = js::trim(&text);
    let digits = (1..=5).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| text.parse::<u16>().ok()).flatten().filter(|n| *n >= 1).ok_or_else(|| {
        let got = port.map_or_else(|| "undefined".into(), js::stringify);
        Error::new(format!("proxy.port must be an integer between 1 and 65535, got {got}"))
    })
}

/// Every launched client keeps its own localhost traffic out of the proxy, which refuses forwards to loopback.
pub const LOOPBACK_NO_PROXY: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// Whether `value` names `*`, "proxy nothing".
pub fn bypasses_all_hosts(value: Option<&str>) -> bool {
    value.unwrap_or("").split(',').any(|entry| js::trim(entry) == "*")
}

/// Our `NO_PROXY` plus the operator's, deduplicated ignoring case. `*` is dropped: it would route the launch
/// around the proxy altogether.
pub fn merge_no_proxy(inherited: &[Option<&str>]) -> String {
    let mut seen = HashSet::new();
    let entries = inherited.iter().flat_map(|value| value.unwrap_or("").split(','));
    let out: Vec<&str> = LOOPBACK_NO_PROXY
        .into_iter()
        .chain(entries)
        .map(js::trim)
        .filter(|host| !host.is_empty() && *host != "*" && seen.insert(host.to_lowercase()))
        .collect();
    out.join(",")
}

/// The two ways a launched client can reach the proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientMode {
    Mitm,
    BaseUrl,
}

impl ClientMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mitm => "mitm",
            Self::BaseUrl => "base-url",
        }
    }
}

pub const CLIENT_MODES: [ClientMode; 2] = [ClientMode::Mitm, ClientMode::BaseUrl];

/// Which mode `run` and `env` use: a flag, else `defaultClientMode`, else MITM.
pub fn resolve_client_mode(config: &Value, flags: &[impl AsRef<str>]) -> Result<ClientMode> {
    let has = |name: &str| flags.iter().any(|f| f.as_ref() == name);
    match (has("--mitm"), has("--no-mitm")) {
        (true, true) => Err(Error::new("choose either --mitm or --no-mitm")),
        (true, false) => Ok(ClientMode::Mitm),
        (false, true) => Ok(ClientMode::BaseUrl),
        _ if config["defaultClientMode"] == "base-url" => Ok(ClientMode::BaseUrl),
        _ => Ok(ClientMode::Mitm),
    }
}

const SHELL_PROXY_VARS: [&str; 6] =
    ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"];

fn points_at_loopback(value: &str, port: u16) -> bool {
    let Ok(url) = url::Url::parse(value) else { return false };
    let host = url.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_lowercase();
    // `Number(url.port || 80)`: the port is empty for the scheme's default.
    LOOPBACK_NO_PROXY.contains(&host.as_str()) && url.port().unwrap_or(80) == port
}

/// `unset` lines for proxy variables a previous MITM-mode eval left pointing at this proxy. `env` reads a
/// variable.
pub fn clear_self_proxy_env_lines(port: Option<&Value>, env: impl Fn(&str) -> Option<String>) -> Result<Vec<String>> {
    let port = valid_port(port)?;
    Ok(SHELL_PROXY_VARS
        .iter()
        .filter(|name| env(name).is_some_and(|value| points_at_loopback(&value, port)))
        .map(|name| format!("unset {name}"))
        .collect())
}

/// What `build_claude_env_lines` is given.
#[derive(Clone, Copy)]
pub struct ClaudeEnv<'a> {
    pub port: Option<&'a Value>,
    pub use_mitm: bool,
    pub ca_path: Option<&'a str>,
    pub hold_seconds: f64,
    /// The `TC_ACCT` pin.
    pub account: Option<&'a str>,
    pub proxy_api_key: &'a str,
    /// The `NO_PROXY` the invoking shell had.
    pub inherited_no_proxy: Option<&'a str>,
}

impl Default for ClaudeEnv<'_> {
    fn default() -> Self {
        Self {
            port: None,
            use_mitm: true,
            ca_path: None,
            hold_seconds: 0.0,
            account: None,
            proxy_api_key: "",
            inherited_no_proxy: None,
        }
    }
}

/// The shell `export` lines that point Claude Code, or a tool that spawns it, at the proxy. The environment of
/// `teamrouter run`, as text.
pub fn build_claude_env_lines(options: ClaudeEnv<'_>) -> Result<Vec<String>> {
    let pin = js::trim(options.account.unwrap_or(""));
    // The port is interpolated unquoted into URLs the shell evaluates, so it has to be one.
    let port = valid_port(options.port)?;
    let mut lines = Vec::new();

    if options.use_mitm {
        let userinfo = if pin.is_empty() {
            String::new()
        } else {
            format!("{}:{}@", encode_pin_component(pin), encode_pin_component(options.proxy_api_key))
        };
        let proxy = format!("http://{userinfo}127.0.0.1:{port}");
        let no_proxy = shell_quote(&merge_no_proxy(&[options.inherited_no_proxy]));
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            lines.push(format!("export {name}={proxy}"));
        }
        lines.push(format!("export NO_PROXY={no_proxy}"));
        lines.push(format!("export no_proxy={no_proxy}"));
        // Under $HOME, which can carry a space or a quote.
        if let Some(ca) = options.ca_path.filter(|p| !p.is_empty()) {
            lines.push(format!("export NODE_EXTRA_CA_CERTS={}", shell_quote(ca)));
        }
        // So the two modes do not stack in one shell.
        lines.push("unset ANTHROPIC_BASE_URL".into());
    } else {
        let prefix = if pin.is_empty() { String::new() } else { format!("/tc-acct/{}", encode_pin_component(pin)) };
        lines.push(format!("export ANTHROPIC_BASE_URL=http://localhost:{port}{prefix}"));
    }

    // The routing carries the pin now; keep it out of the child.
    if !pin.is_empty() {
        lines.push("unset TC_ACCT".into());
    }

    // If the proxy may hold the connection on exhaustion, the client must not give up mid-hold.
    let hold_ms = options.hold_seconds * 1000.0;
    if hold_ms > 0.0 {
        lines.push(format!("export API_TIMEOUT_MS={}", js::to_string(hold_ms + 60_000.0)));
    }
    Ok(lines)
}

/// A claude that died within this long of launch did not get to a prompt.
pub const LOCAL_LOGIN_HINT_WINDOW_MS: f64 = 20_000.0;

const NO_LOGIN: &str = "Claude Code has no login of its own on this machine, and it needs one before it will talk to the proxy (the pool's accounts are separate). Run `claude auth login`, then try again.";
const STALE_LOGIN: &str = "If claude reported an expired OAuth session: that is Claude Code's own login (~/.claude/.credentials.json), which it checks before it sends anything, not the proxy's accounts. Run `claude auth login`, then try again.";

/// One line naming Claude Code's own login as the likely cause of a launch that failed at once, or `None` when
/// that login looks fine. `read` is `importCredentials`, `expired` the expiry test on `expiresAt`.
pub async fn local_login_hint<Read, Creds>(read: Read, expired: impl Fn(&Value) -> bool) -> Option<&'static str>
where
    Read: FnOnce(&'static str) -> Creds,
    Creds: Future<Output = Result<Value>>,
{
    let Ok(creds) = read("~/.claude/.credentials.json").await else { return Some(NO_LOGIN) };
    if !truthy(&creds["accessToken"]) && !truthy(&creds["refreshToken"]) {
        return Some(NO_LOGIN);
    }
    expired(&creds["expiresAt"]).then_some(STALE_LOGIN)
}

#[cfg(test)]
mod tests;
