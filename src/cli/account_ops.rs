//! `remove`, `route`, `priority`, `rename`, `enable`, `disable`, `cordon`, `uncordon`, `ends`, `release`, `routing`
//! (`src/index.js`, 3368–3784; `recordRemovalWithCallback`, 107–131; `refuseSelfRouting` and `requireWorkingRouting`,
//! 1505–1545).

use std::rc::Rc;

use serde_json::{Value, json};

use super::Args;
use super::helpers::{
    notify_server, refuse_self_routing, require_account, require_working_routing, resolve_account,
    update_config_or_exit,
};
use crate::account_manager::account_routing;
use crate::account_routing::{check_routing, describe_routing, parse_routing_url, routing_to_url};
use crate::clock::now_ms;
use crate::config::load_or_create_config;
use crate::config_ops::{
    CONFIG_OP_ERROR, Priority, remove_route, rename_account, set_account_cordoned, set_account_disabled,
    set_account_ends_at, set_account_priority, upsert_route,
};
use crate::control_client::control_fetch;
use crate::credential_sync::{CredentialSync, SyncOptions};
use crate::ends_at::{describe_ends_at, parse_ends_at};
use crate::error::{Error, Result};
use crate::provider::{can_serve_provider, provider_of, upstream_for};
use crate::safe_text::safe_line;
use crate::transport::fetch::FetchOptions;
use crate::transport::tls::TlsOptions;
use crate::upstream_proxy::local_listener;
use crate::{console_error, console_log, js};

const ROUTE_USAGE: &str = "Usage: teamrouter route [list]
       teamrouter route add <name> --match \"<glob>[,<glob>]\" [--accounts \"<name-or-index>[,...]\"] [--bucket <quota-bucket>] [--color <name>]
       teamrouter route rm <name>

A route pins model ids matching its globs to an exclusive set of accounts.
Omit --accounts to route to all accounts (e.g. just to override --bucket).
--color (red/green/yellow/blue/magenta/cyan) tints the route's inline marker in the TUI.
First matching route wins. Changes apply to a running server immediately.";

const ROUTING_USAGE: &str =
    "Usage: teamrouter routing <account-name|email> [--check]      (show the account's routing; --check tests it)
       teamrouter routing <account-name|email> <url>          (set it; --no-check skips the proxy test)
       teamrouter routing <account-name|email> none           (clear it)

One account's own egress proxy: EVERY connection made for that account —
completions, token refresh, profile and quota — tunnels through it, and no
other account is touched. Schemes: http (CONNECT), socks4, socks4a, socks5,
socks5h; the a/h forms resolve hostnames at the proxy. Optional user:pass@
auth, e.g. socks5h://alice:s3cret@proxy.example.com:1080. A bare host:port
is http. A new URL is tested first (a tunnel to the account's upstream; no
request is sent) and refused if the proxy does not answer. Changes apply to a
running server immediately.";

/// How long the test of a new routing may take.
const ROUTING_CHECK_TIMEOUT_MS: f64 = 10_000.0;

/// `args[n]`, `None` when it is missing or empty.
fn word(args: &Args, n: usize) -> Option<&str> {
    let at = n.checked_sub(1)?;
    args.rest().get(at).map(String::as_str).filter(|w| !w.is_empty())
}

/// The accounts of a config.
fn accounts_of(config: &Value) -> &[Value] {
    config["accounts"].as_array().map_or(&[], Vec::as_slice)
}

/// `${value[key]}`.
fn shown(value: &Value, key: &str) -> String {
    value.get(key).map_or_else(|| "undefined".into(), js::string_of)
}

fn name_of(account: &Value) -> String {
    shown(account, "name")
}

// ── remove ───────────────────────────────────────────────────

/// An account removed by hand: leave the tombstone the other installs act on, when this install is signed in to
/// callback.net. One attempt, with no wait for a held lock, so the command does not hang: a running proxy, told to
/// reload next, drops the account too and records the removal with its own wait and retries.
async fn record_removal_with_callback(entry: &Value) {
    // A sync over the config alone, with nothing to say.
    let options = SyncOptions { log: Rc::new(|_| {}), ..SyncOptions::without_accounts() };
    let sync = CredentialSync::new(options);
    let mut entry = entry.clone();
    if let Some(row) = entry.as_object_mut() {
        match row.get("accessToken").cloned() {
            Some(token) => row.insert("credential".into(), token),
            None => row.shift_remove("credential"),
        };
    }
    match sync.on_entry_removed(&entry).await {
        Ok(true) => console_log!("Recorded on callback.net: your other installs will remove it too."),
        Ok(false) if sync.has_pending_removals() => console_log!(
            "Not recorded on callback.net yet (its lock is held, or it could not be reached). A running proxy records it once told of the removal; with none running, the next start adds the account back, so remove it again then."
        ),
        Ok(false) => {}
        Err(err) => console_error!("Could not record the removal on callback.net: {}", err.message),
    }
}

/// `removeCommand`.
pub async fn remove_command(args: &Args) -> Result<i32> {
    load_or_create_config().await?;
    let Some(name) = word(args, 1) else {
        console_error!("Usage: teamrouter remove <account-name|email> [--org <name|uuid>]");
        return Ok(1);
    };

    // The row is found in, and taken out of, the file as it is under the lock.
    let (config, account) = update_config_or_exit(|disk| {
        let found = require_account(accounts_of(disk), name, args.value_of("--org"))?;
        let at = accounts_of(disk).iter().position(|a| std::ptr::eq(a, found));
        match (at, disk["accounts"].as_array_mut()) {
            (Some(at), Some(rows)) if at < rows.len() => Ok(rows.remove(at)),
            _ => Err(Error::new(format!("Account \"{name}\" not found")).with_name(CONFIG_OP_ERROR)),
        }
    })
    .await?;
    console_log!("Removed account \"{}\"", name_of(&account));
    // The tombstone first, then the server: told of the removal, it finds the tombstone already there.
    record_removal_with_callback(&account).await;
    notify_server(&config).await;
    Ok(0)
}

// ── route ────────────────────────────────────────────────────

fn split_list(value: Option<&str>) -> Vec<&str> {
    value.unwrap_or_default().split(',').map(js::trim).filter(|s| !s.is_empty()).collect()
}

/// `a.join(', ')`.
fn joined(list: &[Value]) -> String {
    let text = |v: &Value| if v.is_null() { String::new() } else { js::string_of(v) };
    list.iter().map(text).collect::<Vec<_>>().join(", ")
}

fn list_routes(routes: &[Value]) {
    if routes.is_empty() {
        console_log!("No routes configured.");
        return;
    }
    for route in routes {
        let globs = match route.get("match") {
            Some(Value::Array(globs)) => joined(globs),
            Some(glob) => joined(std::slice::from_ref(glob)),
            None => String::new(),
        };
        let accounts = match route["accounts"].as_array() {
            Some(accounts) if !accounts.is_empty() => joined(accounts),
            _ => "(all accounts)".into(),
        };
        let extra = |key: &str| {
            if js::truthy(&route[key]) { format!("  {key}={}", shown(route, key)) } else { String::new() }
        };
        let name = if js::truthy(&route["name"]) { shown(route, "name") } else { "(unnamed)".into() };
        console_log!("{name}: {globs} → {accounts}{}{}", extra("bucket"), extra("color"));
    }
}

/// `routeCommand`.
pub async fn route_command(args: &Args) -> Result<i32> {
    let sub = word(args, 1).unwrap_or("list");
    let config = load_or_create_config().await?;

    match sub {
        "list" => {
            list_routes(config["routes"].as_array().map_or(&[], Vec::as_slice));
            Ok(0)
        }
        "add" => {
            let name = word(args, 2).filter(|name| !name.starts_with("--"));
            let globs = split_list(args.value_of("--match"));
            let accounts = split_list(args.value_of("--accounts"));
            let (Some(name), false) = (name, globs.is_empty()) else {
                console_error!("{ROUTE_USAGE}");
                return Ok(1);
            };
            let spec = json!({
                "name": name,
                "match": globs,
                "accounts": accounts,
                "bucket": args.value_of("--bucket"),
                "color": args.value_of("--color"),
            });
            let (saved, added) = update_config_or_exit(|disk| upsert_route(disk, &spec)).await?;
            for account in &added.unknown_accounts {
                console_error!("Warning: no account named \"{account}\" (yet)");
            }
            let verb = if added.updated { "Updated" } else { "Added" };
            console_log!("{verb} route \"{}\"", name_of(&added.route));
            notify_server(&saved).await;
            Ok(0)
        }
        "rm" | "remove" | "delete" => {
            let name = args.rest().get(1).map(String::as_str);
            let shown = name.unwrap_or("undefined");
            let (saved, ()) = update_config_or_exit(|disk| match name {
                Some(name) => remove_route(disk, name),
                // No name is no route's name.
                None => Err(Error::new("Route \"undefined\" not found").with_name(CONFIG_OP_ERROR)),
            })
            .await?;
            notify_server(&saved).await;
            console_log!("Removed route \"{shown}\"");
            Ok(0)
        }
        _ => {
            console_error!("{ROUTE_USAGE}");
            Ok(1)
        }
    }
}

// ── priority ─────────────────────────────────────────────────

/// `/^-?\d+$/`.
fn is_integer_word(word: &str) -> bool {
    let digits = word.strip_prefix('-').unwrap_or(word);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// `priorityCommand`.
pub async fn priority_command(args: &Args) -> Result<i32> {
    load_or_create_config().await?;
    let Some(name) = word(args, 1) else {
        console_error!("Usage: teamrouter priority <account-name|email> <n> [--org <name|uuid>]");
        console_error!("       teamrouter priority <account-name|email> --first | --last");
        console_error!("Lower priority is preferred for rotation (default 0).");
        return Ok(1);
    };

    let org = args.value_of("--org");
    // The integer may stand anywhere after the name, after --org too: the first word that looks like one.
    let number = args.rest().iter().skip(1).find(|w| is_integer_word(w)).map(|w| js::parse_int(w, 10));
    let place = if args.has("--first") {
        Some(Priority::First)
    } else if args.has("--last") {
        Some(Priority::Last)
    } else {
        None
    };

    // Applied to the file as it is under the config lock; --first and --last are worked out from that same read.
    let (config, (name, priority)) = update_config_or_exit(|disk| {
        // An unknown account is reported before a missing number.
        require_account(accounts_of(disk), name, org)?;
        let at;
        let place = match place {
            Some(place) => place,
            // A number outside the safe-integer range is refused here too, in the command line's own words.
            None => match number.filter(|n| js::is_safe_integer(*n)) {
                Some(number) => {
                    at = js::value::number(number);
                    Priority::At(&at)
                }
                None => {
                    return Err(
                        Error::new("Provide an integer priority, or --first / --last.").with_name(CONFIG_OP_ERROR)
                    );
                }
            },
        };
        set_account_priority(disk, name, place, org)
    })
    .await?;
    console_log!("Set priority of \"{name}\" to {} (lower = preferred)", js::to_string(priority));
    notify_server(&config).await;
    Ok(0)
}

// ── rename ───────────────────────────────────────────────────

/// `renameCommand`.
pub async fn rename_command(args: &Args) -> Result<i32> {
    load_or_create_config().await?;
    let new_name = word(args, 2).filter(|w| !w.starts_with("--"));
    let (Some(name), Some(new_name)) = (word(args, 1), new_name) else {
        console_error!("Usage: teamrouter rename <account-name|email> <new-name> [--org <name|uuid>]");
        return Ok(1);
    };

    let new_name = Value::from(new_name);
    let (config, renamed) =
        update_config_or_exit(|disk| rename_account(disk, name, &new_name, args.value_of("--org"))).await?;
    let routes = match renamed.routes.len() {
        0 => String::new(),
        n => format!(" (updated route{}: {})", if n > 1 { "s" } else { "" }, renamed.routes.join(", ")),
    };
    console_log!("Renamed \"{}\" to \"{}\"{routes}", renamed.from, renamed.name);
    notify_server(&config).await;
    Ok(0)
}

// ── enable / disable ─────────────────────────────────────────

/// The account name of `enable`, `disable`, `cordon` and `uncordon`, or their usage.
fn flag_target<'a>(args: &'a Args, verb: &str) -> Result<&'a str> {
    word(args, 1).ok_or_else(|| {
        console_error!("Usage: teamrouter {verb} <account-name|email> [--org <name|uuid>]");
        Error::exit(1)
    })
}

/// `setDisabledCommand`.
pub async fn set_disabled_command(args: &Args, disabled: bool) -> Result<i32> {
    load_or_create_config().await?;
    let name = flag_target(args, if disabled { "disable" } else { "enable" })?;
    let org = args.value_of("--org");
    let (config, (account, _)) = update_config_or_exit(|disk| {
        require_account(accounts_of(disk), name, org)?;
        set_account_disabled(disk, name, &disabled.into(), org)
    })
    .await?;
    console_log!("{} account \"{account}\"", if disabled { "Disabled" } else { "Enabled" });
    notify_server(&config).await;
    Ok(0)
}

// ── cordon / uncordon ────────────────────────────────────────

/// `setCordonedCommand`: a cordoned account takes no new conversation, while one already on it keeps being served
/// there until it finishes; the step before disabling or removing it.
pub async fn set_cordoned_command(args: &Args, cordoned: bool) -> Result<i32> {
    load_or_create_config().await?;
    let name = flag_target(args, if cordoned { "cordon" } else { "uncordon" })?;
    let org = args.value_of("--org");
    // The row's place is handed back: the check below asks which of the other accounts could take its traffic.
    let (config, at) = update_config_or_exit(|disk| {
        let found = require_account(accounts_of(disk), name, org)?;
        let at = accounts_of(disk).iter().position(|a| std::ptr::eq(a, found));
        set_account_cordoned(disk, name, &cordoned.into(), org)?;
        Ok(at)
    })
    .await?;
    let accounts = accounts_of(&config);
    let account = at.and_then(|at| accounts.get(at)).cloned().unwrap_or_default();
    if cordoned {
        console_log!(
            "Cordoned account \"{}\": no new conversations go to it; the ones already on it stay until they finish (teamrouter status shows how many are left)",
            name_of(&account)
        );
    } else {
        console_log!("Uncordoned account \"{}\": it takes new conversations again", name_of(&account));
    }
    notify_server(&config).await;
    // Every other account that could take its traffic is disabled or cordoned too: say so now, rather than leave it
    // to the next request's refusal.
    let provider = provider_of(&account);
    let other = accounts.iter().enumerate().any(|(i, a)| {
        Some(i) != at && !js::truthy(&a["disabled"]) && !js::truthy(&a["cordoned"]) && can_serve_provider(a, provider)
    });
    if cordoned && !other {
        console_log!(
            "No other account takes new {} conversations now: they are refused until one is uncordoned, enabled or added.",
            provider.as_str()
        );
    }
    Ok(0)
}

// ── ends ─────────────────────────────────────────────────────

fn ends_usage() {
    console_error!("Usage: teamrouter ends <account-name|email> <time> [--org <name|uuid>]");
    console_error!("       teamrouter ends <account-name|email> --clear");
    console_error!("<time> is an ISO 8601 date or date-time (2026-12-01, 2026-12-01T09:00:00Z) or epoch");
    console_error!("milliseconds. A date alone is the start of that day in local time.");
}

/// `endsCommand`: record when an account stops being usable (a cancelled subscription's last paid day, the end of a
/// trial), so that selection spends it before then.
pub async fn ends_command(args: &Args) -> Result<i32> {
    load_or_create_config().await?;
    let name = word(args, 1).filter(|w| !w.starts_with("--"));
    let org = args.value_of("--org");
    let clear = args.has("--clear");
    // The time stands anywhere after the name (after --org too): the first word that is neither a flag nor --org's
    // own value.
    let org_value = args.rest().iter().position(|w| w == "--org").map(|at| at + 1);
    let time = args
        .rest()
        .iter()
        .enumerate()
        .skip(1)
        .find(|(i, w)| !w.starts_with("--") && Some(*i) != org_value)
        .map(|(_, w)| w.as_str());
    let Some(name) = name.filter(|_| clear == time.is_none()) else {
        ends_usage();
        return Ok(1);
    };
    // Refused before the file is opened, with the usage: a time that does not parse is a mistyped command.
    if let Some(time) = time
        && parse_ends_at(&time.into()).is_none()
    {
        console_error!("\"{}\" is not a time.", safe_line(time, 80));
        ends_usage();
        return Ok(1);
    }

    let value = time.map_or(Value::Null, Value::from);
    let (config, (name, ends_at)) = update_config_or_exit(|disk| {
        require_account(accounts_of(disk), name, org)?;
        set_account_ends_at(disk, name, &value, org)
    })
    .await?;
    match ends_at {
        None => console_log!("Cleared the end time of \"{name}\""),
        Some(ends_at) => {
            let now = now_ms();
            console_log!("Account \"{name}\" ends {}", describe_ends_at(ends_at, now));
            // Accepted, since it is what the operator said, but it will do nothing.
            if ends_at <= now {
                console_log!("That time has already passed, so it has no effect on which account is chosen.");
            }
        }
    }
    notify_server(&config).await;
    Ok(0)
}

// ── release ──────────────────────────────────────────────────

/// `releaseCommand`: place the conversations pinned to an account again on their next request, leaving the account in
/// service. Pins live in the running server, so it is the only place that can apply this.
pub async fn release_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let port = shown(&config["proxy"], "port");
    let Some(name) = word(args, 1).filter(|w| !w.starts_with('-')) else {
        console_error!("Usage: teamrouter release <account-name|email>");
        return Ok(1);
    };

    let mut request = FetchOptions::post_json(&json!({"account": name}));
    request.headers.set("x-api-key", shown(&config["proxy"], "apiKey"));
    request.method = "POST".into();
    let response = match control_fetch(&format!("http://localhost:{port}"), "/account-release", request).await {
        Ok(response) => response,
        Err(err) => {
            console_error!("Cannot connect to proxy at localhost:{port}");
            console_error!("Is the server running? Start with: teamrouter server");
            console_error!("Details: {}", err.message);
            return Ok(1);
        }
    };
    let (ok, status) = (response.ok(), response.status);
    let data = response.json().await.unwrap_or_else(|_| json!({}));
    if !ok {
        refused_by_server("Release", &port, status, &data);
        return Ok(1);
    }
    let released = shown(&data, "released");
    let plural = if data["released"].as_f64() == Some(1.0) { "" } else { "s" };
    let account = shown(&data, "account");
    console_log!(
        "Released {released} conversation{plural} pinned to \"{account}\": each is placed again on its next request"
    );
    if js::truthy(&data["stillCurrent"]) {
        console_log!(
            "Session distribution is off and \"{account}\" is the current account, so traffic stays on it until you run: teamrouter switch <other>"
        );
    }
    Ok(0)
}

/// Say why the running server refused. Only its own errors are strings: a server too old to know the address forwards
/// the request upstream, whose error is an object.
pub(super) fn refused_by_server(what: &str, port: &str, status: u16, data: &Value) {
    let detail = data["error"].as_str().filter(|d| !d.is_empty());
    match detail {
        Some(detail) => console_error!("{detail}"),
        None => {
            console_error!("{what} failed: unexpected reply from localhost:{port} (HTTP {status}).");
            console_error!(
                "An older server without this endpoint answers this way; restart it to pick up the new version."
            );
        }
    }
    if let Some(names) = data["accounts"].as_array().filter(|names| !names.is_empty()) {
        console_error!("Known accounts:");
        for name in names {
            console_error!("  {}", js::string_of(name));
        }
    }
}

// ── routing ──────────────────────────────────────────────────

/// `routingCommand`.
pub async fn routing_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let Some(name) = word(args, 1) else {
        console_error!("{ROUTING_USAGE}");
        return Ok(1);
    };
    let org = args.value_of("--org");

    let Some(account) = resolve_account(accounts_of(&config), name, org)? else {
        console_error!("Account \"{name}\" not found");
        return Ok(1);
    };

    // The URL is positional, like priority's number; a flag here would only collide with --org.
    let value = word(args, 2).filter(|w| !w.starts_with("--"));
    let upstream = upstream_for(account, config["upstream"].as_str());

    let Some(value) = value else {
        let current = account_routing(account, local_listener(&config).as_ref());
        match &current {
            Some(current) => console_log!("{}: {}", name_of(account), describe_routing(current)),
            None => console_log!(
                "{}: no routing — the account uses the fleet egress (the upstream proxy when configured, direct otherwise)",
                name_of(account)
            ),
        }
        // On request only: showing a setting should not need the network.
        if let Some(current) = current.filter(|_| args.has("--check")) {
            let check = check_routing(&current, &upstream, ROUTING_CHECK_TIMEOUT_MS, &TlsOptions::default()).await;
            if !check.ok {
                console_error!("Routing proxy check failed: {}", check.error.unwrap_or_default());
                return Ok(1);
            }
            console_log!(
                "Routing proxy OK: reached {} in {}ms",
                check.host,
                js::to_string(check.ms.unwrap_or_default())
            );
        }
        return Ok(0);
    };

    if ["none", "off", "-"].iter().any(|clear| value.eq_ignore_ascii_case(clear)) {
        let (saved, name) = update_config_or_exit(|disk| set_routing(disk, name, org, None)).await?;
        console_log!("Cleared routing for \"{name}\" — it now uses the fleet egress");
        notify_server(&saved).await;
        return Ok(0);
    }

    let routing = match parse_routing_url(value) {
        // Blanks are no URL; the sample fails on them before it writes.
        Ok(routing) => {
            routing.ok_or_else(|| Error::type_error("Cannot read properties of null (reading 'protocol')"))?
        }
        Err(err) => {
            console_error!("{}", err.message);
            console_error!("");
            console_error!("{ROUTING_USAGE}");
            return Ok(1);
        }
    };
    refuse_self_routing(Some(&routing), &config)?;
    // Before the save, not after: on a running server the change is live at once, and a mistyped password would take
    // a working account out of rotation.
    require_working_routing(Some(&routing), &upstream, args.has("--no-check")).await?;
    // The check can take seconds, and the running server may rotate a refresh token meanwhile, so the account is
    // looked up again in a fresh read of the file and only its routing is set there.
    let (saved, name) =
        update_config_or_exit(|disk| set_routing(disk, name, org, Some(routing_to_url(&routing)))).await?;
    console_log!(
        "Routing \"{name}\" via {} — all of its traffic now tunnels through this proxy",
        describe_routing(&routing)
    );
    notify_server(&saved).await;
    Ok(0)
}

/// Put `url` on the one account `name` names, or take its routing off. Returns the account's name. The stored form is
/// canonical: defaults spelled out, credentials percent-encoded.
fn set_routing(config: &mut Value, name: &str, org: Option<&str>, url: Option<String>) -> Result<String> {
    let found = require_account(accounts_of(config), name, org)?;
    let at = accounts_of(config).iter().position(|a| std::ptr::eq(a, found));
    let row = at.and_then(|at| config["accounts"].get_mut(at));
    let Some(row) = row.and_then(Value::as_object_mut) else {
        return Err(Error::new(format!("Account \"{name}\" not found")).with_name(CONFIG_OP_ERROR));
    };
    match url {
        Some(url) => row.insert("routing".into(), url.into()),
        None => row.shift_remove("routing"),
    };
    Ok(row.get("name").map_or_else(|| "undefined".into(), js::string_of))
}
