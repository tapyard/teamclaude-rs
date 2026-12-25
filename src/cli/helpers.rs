//! What several commands share (`src/index.js`, 3368–3407 and 4224–4431): the config with its ids on disk, one account
//! by name, the running server.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::Value;
use url::Url;

use crate::account_routing::{ROUTING_CONNECT_TIMEOUT_MS, RoutingProxy, check_routing, describe_routing};
use crate::cli_client::NotifyOptions;
use crate::clock::with_timeout;
use crate::config::{atomic_config_update, load_config_ensuring_ids, load_or_create_config};
use crate::config_ops::CONFIG_OP_ERROR;
use crate::control_client::control_fetch;
use crate::credential_sync::{CredentialSync, SyncOptions};
use crate::error::{Error, Result};
use crate::identity::match_accounts;
use crate::transport::fetch::FetchOptions;
use crate::transport::tls::TlsOptions;
use crate::upstream_proxy::{is_self_proxy, local_listener};
use crate::{console_error, console_log, js};

/// A listener that takes the connection and then says nothing must not hold a credential command open.
const NOTIFY_TIMEOUT_MS: f64 = 5_000.0;

/// How long the local port gets to accept.
const PROXY_UP_TIMEOUT_MS: f64 = 600.0;

/// The config, with any id the file lacked written to it first, so that the ids in memory are those on disk; a first
/// run creates the file. Every later token write pairs its row by id: an id known to memory alone pairs with nothing.
pub async fn load_config_with_ids_on_disk() -> Result<Value> {
    match load_config_ensuring_ids().await? {
        Some(config) => Ok(config),
        // The file created then has no accounts, so no id to write.
        None => load_or_create_config().await,
    }
}

/// Where a running account stands in the config, by its entry id and nothing else. An identity can match two rows, and
/// a token written to the wrong one crosses two accounts; without a row of its own the write is skipped.
pub fn find_config_account(config: &Value, id: Option<&str>) -> Option<usize> {
    let id = id.filter(|id| !id.is_empty())?;
    config["accounts"].as_array()?.iter().position(|a| a["id"].as_str() == Some(id))
}

/// Apply a settings change to the config as it is on disk now, under its lock, and save it. Returns the config as
/// written and what `change` returned. A refusal (`ConfigOpError`) is printed and ends the program with 1, the file
/// untouched.
pub async fn update_config_or_exit<T>(change: impl FnOnce(&mut Value) -> Result<T>) -> Result<(Value, T)> {
    let mut result = None;
    let updated = atomic_config_update(|disk, _| {
        result = Some(change(disk)?);
        Ok(())
    })
    .await;
    match (updated, result) {
        (Ok(config), Some(result)) => Ok((config, result)),
        (Err(err), _) if err.name == CONFIG_OP_ERROR => {
            console_error!("{}", err.message);
            Err(Error::exit(1))
        }
        (Err(err), _) => Err(err),
        (Ok(_), None) => Err(Error::new("the config update did not run")),
    }
}

fn ambiguous(query: &str, matches: &[&Value]) -> String {
    let mut lines =
        vec![format!("\"{query}\" matches {} accounts — disambiguate with --org <name|uuid>:", matches.len())];
    for account in matches {
        let org = &account["orgName"];
        let org = if js::truthy(org) { format!("  (org: {})", js::string_of(org)) } else { String::new() };
        lines.push(format!("  - {}{org}", js::string_of(&account["name"])));
    }
    lines.join("\n")
}

/// One account by name or email, `None` when nothing matches. An ambiguous query prints the candidates and ends the
/// program.
pub fn resolve_account<'a>(accounts: &'a [Value], query: &str, org: Option<&str>) -> Result<Option<&'a Value>> {
    let matches = match_accounts(accounts, query, org);
    if matches.len() > 1 {
        console_error!("{}", ambiguous(query, &matches));
        return Err(Error::exit(1));
    }
    Ok(matches.first().copied())
}

/// `resolve_account` for use inside a config update: the same refusals as errors, so that the update is abandoned and
/// its lock released before the program ends.
pub fn require_account<'a>(accounts: &'a [Value], query: &str, org: Option<&str>) -> Result<&'a Value> {
    let matches = match_accounts(accounts, query, org);
    let refused = |message: String| Error::new(message).with_name(CONFIG_OP_ERROR);
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(refused(format!("Account \"{query}\" not found"))),
        many => Err(refused(ambiguous(query, many))),
    }
}

/// Is `url` a `/tc-acct/<name>` account pin aimed at our own proxy, in any local spelling?
pub fn is_local_account_pin(url: Option<&str>, port: &Value) -> bool {
    let Some(url) = url.and_then(|url| Url::parse(url).ok()) else { return false };
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let local = matches!(host, "localhost" | "127.0.0.1" | "::1");
    // Without a port it is the scheme's, which matches a proxy that happens to run on 80 or 443.
    let url_port = url.port().unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    local && url_port.to_string() == js::string_of(port) && url.path().starts_with("/tc-acct/")
}

/// Tell a running server to read the config again, so that a change made here applies at once. A closed port refuses
/// at once, so without a server this costs nothing, and a refusal passes quietly.
pub async fn notify_server(config: &Value) {
    let api_key = config["proxy"]["apiKey"].as_str().unwrap_or_default().to_string();
    // Without `strict` it has no error to give.
    let _ = notify_running_server(config, NotifyOptions { strict: false, api_key }).await;
}

/// `notify_server` with the key to present. With `strict` a refused reload fails the command: a client key the server
/// never picked up is worse than a visible error.
pub async fn notify_running_server(config: &Value, options: NotifyOptions) -> Result<()> {
    let proxy = &config["proxy"];
    if !js::truthy(&proxy["port"]) {
        return Ok(());
    }
    let base = format!("http://localhost:{}", js::string_of(&proxy["port"]));
    let request = FetchOptions {
        method: "POST".into(),
        headers: [("x-api-key", options.api_key.as_str())].into(),
        ..FetchOptions::default()
    };
    let exchange = async {
        let res = control_fetch(&base, "/reload", request).await?;
        let (ok, status) = (res.ok(), res.status);
        Ok((ok, status, res.json().await.unwrap_or_default()))
    };
    let answered = with_timeout(NOTIFY_TIMEOUT_MS, exchange).await.unwrap_or_else(|| Err(Error::timeout()));
    match answered {
        Ok((true, _, data)) => {
            let mut parts = Vec::new();
            if js::truthy(&data["added"]) {
                parts.push(format!("+{} new account", js::string_of(&data["added"])));
            }
            if js::truthy(&data["removed"]) {
                parts.push(format!("-{} removed account", js::string_of(&data["removed"])));
            }
            let parts = if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) };
            console_log!("Reloaded running server{parts}.");
            Ok(())
        }
        Ok((false, status, data)) if options.strict => {
            let message = data["error"].as_str().map_or_else(|| format!("HTTP {status}"), str::to_string);
            Err(Error::new(message).with_status(status))
        }
        Err(err) if options.strict && err.cause.as_ref().is_none_or(|c| !c.is("ECONNREFUSED")) => Err(err),
        _ => Ok(()),
    }
}

/// Is something listening on the proxy's port? A connection is proof enough on this machine.
pub async fn is_proxy_up(port: u16) -> bool {
    let connect = tokio::net::TcpStream::connect(("127.0.0.1", port));
    matches!(with_timeout(PROXY_UP_TIMEOUT_MS, connect).await, Some(Ok(_)))
}

// ── Shared with `login`, `import`, `remove` and `routing` ────

thread_local! {
    static ACTIVE_SYNC: RefCell<Option<Rc<CredentialSync>>> = RefCell::default();
}

/// The running server's credential sync, once it has one (`activeCredentialSync`).
pub fn set_active_credential_sync(sync: Option<Rc<CredentialSync>>) {
    ACTIVE_SYNC.set(sync);
}

/// The server's sync, or one over the config alone for a command running outside it, which says nothing of its own.
pub fn standalone_credential_sync() -> Rc<CredentialSync> {
    ACTIVE_SYNC.with_borrow(Clone::clone).unwrap_or_else(|| {
        let mut with = SyncOptions::without_accounts();
        with.log = Rc::new(|_| {});
        CredentialSync::new(with)
    })
}

/// End the program when `routing` names this server's own listener: a request through it would come straight back.
pub fn refuse_self_routing(routing: Option<&RoutingProxy>, config: &Value) -> Result<()> {
    let Some(routing) = routing else { return Ok(()) };
    if !is_self_proxy(&routing.host, routing.port, local_listener(config).as_ref()) {
        return Ok(());
    }
    console_error!(
        "{} is this server's own address; routing an account through it would loop back into this proxy.",
        describe_routing(routing)
    );
    Err(Error::exit(1))
}

/// End the program unless `routing` reaches `upstream_url`'s host, before anything is changed or a browser opened:
/// a sign-in code is single-use. `skip` is `--no-check`.
pub async fn require_working_routing(routing: Option<&RoutingProxy>, upstream_url: &str, skip: bool) -> Result<()> {
    let Some(routing) = routing.filter(|_| !skip) else { return Ok(()) };
    let check = check_routing(routing, upstream_url, ROUTING_CONNECT_TIMEOUT_MS, &TlsOptions::default()).await;
    if check.ok {
        console_log!(
            "Routing proxy OK: reached {} through {} in {}ms",
            check.host,
            describe_routing(routing),
            js::to_string(check.ms.unwrap_or(0.0))
        );
        return Ok(());
    }
    console_error!("Routing proxy check failed: {}", check.error.unwrap_or_default());
    console_error!("Nothing was changed. Fix the proxy or the URL, or pass --no-check to skip this test.");
    Err(Error::exit(1))
}
