//! `env` and `run` (`src/index.js`, 1807–2046).

use std::process::Command;

use serde_json::Value;

use super::Args;
use super::helpers::{is_local_account_pin, is_proxy_up};
use crate::claude_env::{
    ClaudeEnv, ClientMode, LOCAL_LOGIN_HINT_WINDOW_MS, build_claude_env_lines, bypasses_all_hosts,
    clear_self_proxy_env_lines, encode_pin_component, local_login_hint, merge_no_proxy, resolve_client_mode,
    valid_port,
};
use crate::clock::now_ms;
use crate::config::{get_config_path, load_config, load_or_create_config};
use crate::console::{write_stderr, write_stdout};
use crate::console_error;
use crate::env;
use crate::error::{Error, Result, errno_code};
use crate::js::{self, truthy};
use crate::mitm::{ensure_certs, mitm_hosts};
use crate::oauth::{ImportOptions, import_credentials, is_token_expired};
use crate::updater::{AutoUpdate, auto_update};

/// The place of the row a `TC_ACCT` pin names, by the rule the server resolves pins with (`resolveAccountPin`):
/// `accountUuid/orgUuid`, `accountUuid`, `orgUuid`, the display name, or that name without its organization.
fn resolve_config_pin<'a>(config: &'a Value, token: &str) -> Option<&'a Value> {
    let accounts = config["accounts"].as_array()?;
    let normal = |text: &str| js::trim(text).to_lowercase();
    let field = |a: &Value, key: &str| normal(a[key].as_str().unwrap_or(""));
    let wanted = normal(token);
    if wanted.is_empty() {
        return None;
    }
    let qualified = |a: &&Value| {
        truthy(&a["accountUuid"])
            && truthy(&a["orgUuid"])
            && format!("{}/{}", field(a, "accountUuid"), field(a, "orgUuid")) == wanted
    };
    accounts
        .iter()
        .find(qualified)
        .or_else(|| accounts.iter().find(|a| field(a, "accountUuid") == wanted))
        .or_else(|| accounts.iter().find(|a| field(a, "orgUuid") == wanted))
        .or_else(|| accounts.iter().find(|a| field(a, "name") == wanted))
        .or_else(|| {
            accounts
                .iter()
                .find(|a| normal(a["name"].as_str().unwrap_or("").split(" (").next().unwrap_or("")) == wanted)
        })
}

fn tc_acct() -> String {
    js::trim(&env::var("TC_ACCT").unwrap_or_default()).to_string()
}

fn proxy_api_key(config: &Value) -> String {
    let key = &config["proxy"]["apiKey"];
    if truthy(key) { js::string_of(key) } else { String::new() }
}

/// Whether a proxy listens on the configured port. A port that is not a port reads as down and is refused later.
async fn proxy_up(port: &Value) -> bool {
    match valid_port(Some(port)) {
        Ok(port) => is_proxy_up(port).await,
        Err(_) => false,
    }
}

/// `envCommand`: the export lines that point Claude Code at the proxy, for `eval "$(teamrouter env)"`. Only they go to
/// stdout; all guidance goes to stderr.
pub async fn env_command(args: &Args) -> Result<i32> {
    // Not load_or_create_config: creating a config prints a line, which the shell would evaluate.
    let Some(config) = load_config()? else {
        write_stderr(&format!(
            "No config found at {}. Add an account first: teamrouter login\n",
            get_config_path().display()
        ));
        return Ok(1);
    };
    let port = &config["proxy"]["port"];
    let use_mitm = match resolve_client_mode(&config, args.rest()) {
        Ok(mode) => mode == ClientMode::Mitm,
        Err(err) => {
            write_stderr(&format!("teamrouter env: {}\n", err.message));
            return Ok(1);
        }
    };

    let (mut ca_path, mut renewal) = (None, None);
    // Probed first: while a proxy runs, the stored chain is the one it presents, so it is kept even when it falls
    // short.
    let up = proxy_up(port).await;
    if use_mitm {
        let certs = ensure_certs(&mitm_hosts(&config), up).await?;
        ca_path = Some(certs.ca_path.to_string_lossy().into_owned());
        renewal = certs.renewal;
    }

    // Same pin as `teamrouter run`, so that the two agree.
    let account = tc_acct();
    let inherited: Vec<String> =
        ["NO_PROXY", "no_proxy"].iter().filter_map(|name| env::var(name)).filter(|v| !v.is_empty()).collect();
    let inherited = inherited.join(",");
    let key = proxy_api_key(&config);
    let hold = js::number_of(&config["holdSeconds"]);
    let options = ClaudeEnv {
        port: Some(port),
        use_mitm,
        ca_path: ca_path.as_deref(),
        hold_seconds: if hold.is_nan() { 0.0 } else { hold },
        account: Some(&account),
        proxy_api_key: &key,
        inherited_no_proxy: Some(&inherited),
    };
    let lines = build_claude_env_lines(options).and_then(|mut lines| {
        // Base-URL mode takes the proxy back out of a shell an earlier MITM eval put it into.
        if !use_mitm {
            lines.extend(clear_self_proxy_env_lines(Some(port), env::var)?);
        }
        Ok(lines)
    });
    let lines = match lines {
        Ok(lines) => lines,
        Err(err) => {
            write_stderr(&format!("teamrouter env: {} (in {})\n", err.message, get_config_path().display()));
            return Ok(1);
        }
    };
    write_stdout(&format!("{}\n", lines.join("\n")));

    let mode = if use_mitm { "MITM forward-proxy" } else { "base-URL" };
    let shown_port = js::string_of(port);
    write_stderr(&format!("# TeamRouter env: {mode} mode, localhost:{shown_port}\n"));
    if !account.is_empty() {
        write_stderr(&format!("# pinned to account \"{account}\" (TC_ACCT)\n"));
        // A warning only: the list can change before the shell is used. A comma list is checked name by name.
        let accounts = config["accounts"].as_array().map_or(&[][..], Vec::as_slice);
        let known =
            |token: &str| accounts.iter().enumerate().any(|(i, a)| a["name"] == token || i.to_string() == token);
        if !known(&account) && !account.split(',').all(known) {
            write_stderr(&format!(
                "# warning: no account named \"{account}\" in the config — the proxy will refuse this pin\n"
            ));
        } else if resolve_config_pin(&config, &account).is_some_and(|a| truthy(&a["cordoned"])) {
            write_stderr(&format!(
                "# warning: account \"{account}\" is cordoned — it takes no new conversations (teamrouter uncordon {account} puts it back)\n"
            ));
        }
    }
    // The flag that reproduces this mode whatever the config's default says.
    let flag = if use_mitm { " --mitm" } else { " --no-mitm" };
    write_stderr(&format!("# apply to this shell:  eval \"$(teamrouter env{flag})\"\n"));
    let default = if config["defaultClientMode"] == "base-url" { "base-URL" } else { "MITM" };
    write_stderr(&format!(
        "# default mode is {default} (config defaultClientMode; the TUI settings screen toggles it)\n"
    ));
    if let Some(renewal) = renewal.filter(|r| !r.is_empty()) {
        write_stderr(&format!(
            "# warning: the MITM certificate {renewal}. The running proxy presents it, so it is kept; restart the proxy to renew it\n"
        ));
    }
    if !up {
        write_stderr(&format!("# note: proxy not running on port {shown_port} — start it with: teamrouter server\n"));
    }
    if !key.is_empty() {
        write_stderr(&format!(
            "# remote (non-loopback) clients must also present the proxy key: ANTHROPIC_API_KEY=<proxy.apiKey> (base-URL), or http://<key>@host:{shown_port} (MITM)\n"
        ));
    }
    Ok(0)
}

/// The environment of the client being launched.
struct ChildEnv(Vec<(String, String)>);

impl ChildEnv {
    fn set(&mut self, name: &str, value: impl Into<String>) {
        self.remove(name);
        self.0.push((name.into(), value.into()));
    }

    fn remove(&mut self, name: &str) {
        self.0.retain(|(n, _)| n != name);
    }

    fn get(&self, name: &str) -> &str {
        self.0.iter().find(|(n, _)| n == name).map_or("", |(_, v)| v.as_str())
    }
}

/// `runCommand`: start `claude` with its traffic going through the proxy.
pub async fn run_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;

    // Our flags are read only before an optional `--`; everything after it goes to claude as it is.
    let rest = args.rest();
    let sep = rest.iter().position(|a| a == "--");
    let tc_flags = sep.map_or(rest, |sep| &rest[..sep]);
    let use_mitm = match resolve_client_mode(&config, tc_flags) {
        Ok(mode) => mode == ClientMode::Mitm,
        Err(err) => {
            console_error!("[TeamRouter] {}", err.message);
            return Ok(1);
        }
    };
    let auto_fallback = tc_flags.iter().any(|a| a == "--auto-fallback");
    let claude_args: Vec<&String> = match sep {
        Some(sep) => rest[sep + 1..].iter().collect(),
        None => rest.iter().filter(|a| !matches!(a.as_str(), "--mitm" | "--no-mitm" | "--auto-fallback")).collect(),
    };

    let port = &config["proxy"]["port"];
    let shown_port = js::string_of(port);
    let mut child_env = ChildEnv(env::all());
    // TC_ACCT pins this session to one account. It is ours alone: an account name is not something to leak into
    // every subprocess claude spawns.
    let account = tc_acct();
    child_env.remove("TC_ACCT");
    // A pinned launch is a new conversation, which a cordoned account takes none of.
    if !account.is_empty() && resolve_config_pin(&config, &account).is_some_and(|a| truthy(&a["cordoned"])) {
        console_error!(
            "[TeamRouter] Account \"{account}\" is cordoned: it takes no new conversations. Pin another account, or run without TC_ACCT, or put it back with: teamrouter uncordon {account}"
        );
        return Ok(1);
    }
    // A caller's ANTHROPIC_BASE_URL of http://<this proxy>/tc-acct/… also pins (shipped in 1.1.10).
    let pinned_base = is_local_account_pin(env::var("ANTHROPIC_BASE_URL").as_deref(), port);
    let up = is_proxy_up(valid_port(Some(port))?).await;
    if up {
        if use_mitm {
            // The proxy is up, so the stored chain is the one it presents: a new one would come with a new CA.
            let certs = ensure_certs(&mitm_hosts(&config), true).await?;
            if let Some(renewal) = certs.renewal.filter(|r| !r.is_empty()) {
                console_error!(
                    "[TeamRouter] The MITM certificate {renewal}. The running proxy presents it, so it is kept; restart the proxy to renew it."
                );
            }
            // The pin rides in the proxy URL's userinfo, the only channel an HTTPS_PROXY variable has; the password
            // slot keeps the proxy key.
            let userinfo = if account.is_empty() {
                String::new()
            } else {
                format!("{}:{}@", encode_pin_component(&account), encode_pin_component(&proxy_api_key(&config)))
            };
            let proxy_url = format!("http://{userinfo}127.0.0.1:{shown_port}");
            for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
                child_env.set(name, proxy_url.clone());
            }
            // The operator's own NO_PROXY stays and ours is added.
            let inherited = [env::var("NO_PROXY"), env::var("no_proxy")];
            let no_proxy = merge_no_proxy(&[inherited[0].as_deref(), inherited[1].as_deref()]);
            child_env.set("NO_PROXY", no_proxy.clone());
            child_env.set("no_proxy", no_proxy);
            if inherited.iter().any(|value| bypasses_all_hosts(value.as_deref())) {
                console_error!(
                    "[TeamRouter] NO_PROXY=* ignored: it would send api.anthropic.com around the proxy (no rotation). Use --no-mitm for a direct launch."
                );
            }
            child_env.set("NODE_EXTRA_CA_CERTS", certs.ca_path.to_string_lossy());
            if !account.is_empty() {
                console_error!("[TeamRouter] Pinned to account \"{account}\" (TC_ACCT)");
            } else if pinned_base {
                console_error!(
                    "[TeamRouter] Account pin in ANTHROPIC_BASE_URL ignored: MITM mode does not use a base URL."
                );
                console_error!("[TeamRouter] Use TC_ACCT=<account> instead — it pins in both modes.");
            }
            child_env.remove("ANTHROPIC_BASE_URL");
        } else if !account.is_empty() {
            // Only the base URL: claude keeps its own login, which the proxy accepts from localhost.
            let pin = encode_pin_component(&account);
            child_env.set("ANTHROPIC_BASE_URL", format!("http://localhost:{shown_port}/tc-acct/{pin}"));
            console_error!("[TeamRouter] Pinned to account \"{account}\" (TC_ACCT)");
        } else if !pinned_base {
            child_env.set("ANTHROPIC_BASE_URL", format!("http://localhost:{shown_port}"));
        }
    } else if auto_fallback {
        console_error!(
            "[TeamRouter] Proxy not running on port {shown_port} — launching claude directly (--auto-fallback; start it with: teamrouter server)"
        );
    } else {
        console_error!("[TeamRouter] Proxy not running on port {shown_port}.");
        console_error!("Start it with: teamrouter server");
        console_error!("Or pass --auto-fallback to launch claude directly (bypassing the proxy) when it is down.");
        return Ok(1);
    }

    // With holdSeconds the client must not give up while the proxy holds the request: a minute beyond it.
    let hold = js::number_of(&config["holdSeconds"]);
    if hold > 0.0 {
        let needed = hold * 1000.0 + 60_000.0;
        let set = child_env.get("API_TIMEOUT_MS");
        let current = js::parse_int(if set.is_empty() { "0" } else { set }, 10);
        // Claude Code's own default, so that the value is never lowered by accident.
        let current = if current.is_nan() || current == 0.0 { 600_000.0 } else { current };
        if current < needed {
            child_env.set("API_TIMEOUT_MS", js::to_string(needed));
        }
    }

    let started_at = now_ms();
    // Blocking, as the sample's spawnSync: nothing else runs while the client does.
    let status =
        Command::new("claude").args(claude_args).env_clear().envs(child_env.0.iter().map(|(k, v)| (k, v))).status();
    let status = match status {
        Ok(status) => status,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                console_error!("Claude Code not found in PATH. Install it first.");
            } else {
                console_error!("Failed to start claude: spawnSync claude {}", errno_code(&err));
            }
            return Err(Error::exit(1));
        }
    };
    let code = status.code();

    // Claude Code checks its own login before it sends anything, and with that login expired it exits at once, which
    // reads like the pool being broken (#395). Only a hint.
    if code.is_some_and(|code| code != 0)
        && now_ms() - started_at < LOCAL_LOGIN_HINT_WINDOW_MS
        && child_env.get("ANTHROPIC_API_KEY").is_empty()
        && child_env.get("CLAUDE_CODE_OAUTH_TOKEN").is_empty()
    {
        let read = |path: &'static str| async move { import_credentials(path, &ImportOptions::default()).await };
        if let Some(hint) = local_login_hint(read, |expires_at| is_token_expired(expires_at)).await {
            console_error!("[TeamRouter] {hint}");
        }
    }

    // Applies to the next launch, never to the session that just ran.
    auto_update(AutoUpdate::from_config(&config, true)).await;

    Ok(code.unwrap_or(1))
}
