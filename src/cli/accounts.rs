//! `accounts` and `api` (`src/index.js`, 2548–2808).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::join_all;
use serde_json::{Map, Value};

use super::Args;
use super::helpers::{find_config_account, load_config_with_ids_on_disk, notify_server, resolve_account};
use crate::account_manager::{Refresh, account_routing};
use crate::account_routing::{RoutingProxy, describe_routing};
use crate::clock::now_ms;
use crate::config::{atomic_config_update, load_or_create_config};
use crate::credential_sync::{SyncOptions, refresh_outside_proxy};
use crate::error::{Error, Result};
use crate::identity::org_key;
use crate::long_lived::is_long_lived;
use crate::oauth::{RefreshOptions, fetch_profile, is_token_expired, is_token_expiring_soon, refresh_access_token};
use crate::provider::{Provider, apply_auth_headers, provider_for_host, provider_of, upstream_for};
use crate::refresh_token_expiry::{Tokens, set_refresh_token_expiry};
use crate::resolve_accounts::resolve_accounts;
use crate::transport::headers::Headers;
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};
use crate::upstream_proxy::{local_listener, proxy_for_host};
use crate::{console_error, console_log, js};

/// What the profile says of an account that goes into its entry.
const PLAN_FIELDS: [&str; 5] = ["organizationType", "rateLimitTier", "seatTier", "hasClaudeMax", "hasClaudePro"];

/// The fields `accounts` may write.
const WRITTEN_FIELDS: [&str; 9] = [
    "name",
    "accountUuid",
    "orgUuid",
    "orgName",
    "organizationType",
    "rateLimitTier",
    "seatTier",
    "hasClaudeMax",
    "hasClaudePro",
];

/// The fields a renewal writes.
const TOKEN_FIELDS: [&str; 3] = ["accessToken", "refreshToken", "expiresAt"];

/// The renewal and the profile read are Anthropic's endpoints, so only a Claude login's tokens may go there: a Codex
/// row holds OpenAI's tokens, and a third-party backend (`upstream`) row holds another API's key. Nor a long-lived
/// login: its token cannot read the profile (403).
fn is_claude_login(account: &Value) -> bool {
    account["type"] == "oauth"
        && provider_of(account) == Provider::Anthropic
        && !js::truthy(&account["upstream"])
        && !is_long_lived(account)
}

/// An expired access token cannot read the profile, and is not renewed here.
fn expired(account: &Value) -> bool {
    is_claude_login(account) && js::truthy(&account["refreshToken"]) && is_token_expired(&account["expiresAt"])
}

/// Short human label for an account's organization, for telling names apart.
fn org_label(account: &Value) -> String {
    if js::truthy(&account["orgName"]) {
        js::string_of(&account["orgName"])
    } else if js::truthy(&account["orgUuid"]) {
        js::string::utf16_slice(&js::string_of(&account["orgUuid"]), 0, 8)
    } else {
        "org".into()
    }
}

/// `${account[key]}`.
fn shown(account: &Value, key: &str) -> String {
    account.get(key).map_or_else(|| "undefined".into(), js::string_of)
}

/// The account's own egress proxy, `None` for the fleet's path.
fn routing_of(config: &Value, account: &Value) -> Option<RoutingProxy> {
    account_routing(account, local_listener(config).as_ref())
}

/// Renew one login about to expire, in place; `true` when it has new tokens. Through the callback.net lock when
/// signed in there, as the running proxy's own refreshes are: another install, or the proxy on this one, may be
/// renewing this same token. A failure is left to the profile read, which reports it.
async fn renew(account: &mut Value, routing: Option<RoutingProxy>) -> bool {
    let token = account["refreshToken"].as_str().unwrap_or_default().to_string();
    let refresh: Refresh = Rc::new(move |budget_ms| {
        let (token, routing) = (token.clone(), routing.clone());
        async move {
            refresh_access_token(&token, RefreshOptions { routing, budget_ms, ..RefreshOptions::default() }).await
        }
        .boxed_local()
    });
    let renewed: Result<Option<Tokens>> =
        refresh_outside_proxy(account, refresh, false, SyncOptions::without_accounts()).await;
    // `None`: another install is renewing it, and the current one still serves.
    let Ok(Some(tokens)) = renewed else { return false };
    tokens.write_to(account);
    true
}

/// Put `source`'s field on `target`, or take it off when `source` has none.
fn copy_field(target: &mut Value, source: &Value, field: &str) {
    let Some(target) = target.as_object_mut() else { return };
    match source.get(field) {
        Some(value) => target.insert(field.into(), value.clone()),
        None => target.shift_remove(field),
    };
}

/// `accountsCommand`.
pub async fn accounts_command(args: &Args) -> Result<i32> {
    // Both writes below pair rows by entry id against a fresh read of the file, so a file written before ids existed
    // needs its ids on disk first.
    let mut config = load_config_with_ids_on_disk().await?;
    let verbose = args.has("-v") || args.has("--verbose");

    let mut accounts = config["accounts"].as_array_mut().map(std::mem::take).unwrap_or_default();
    if accounts.is_empty() {
        console_log!("No accounts configured.");
        console_log!("Add one with: teamclaude import, teamclaude login, or teamclaude login --api");
        return Ok(0);
    }

    // Listing never renews: a renewal rotates the refresh token, and a running server holding the same token would be
    // left with a dead copy. `--refresh` is offline maintenance.
    let renew_now = args.has("--refresh");
    let mut refreshed = Vec::new();
    if renew_now {
        // Each renewal goes by the account's own routing when it has one: this is that account's traffic.
        let due = accounts.iter_mut().enumerate().filter(|(_, a)| {
            is_claude_login(a) && js::truthy(&a["refreshToken"]) && is_token_expiring_soon(&a["expiresAt"])
        });
        let renewals = due.map(|(i, account)| {
            let routing = routing_of(&config, account);
            async move { renew(account, routing).await.then_some(i) }
        });
        refreshed = join_all(renewals).await.into_iter().flatten().collect::<Vec<_>>();
    }
    // Only the refreshed rows are written, each onto the on-disk row with its id. Saving the whole list here would put
    // back whatever a running server rotated on disk since the load.
    if !refreshed.is_empty() {
        atomic_config_update(|disk, _| {
            for account in refreshed.iter().filter_map(|i| accounts.get(*i)) {
                // No row of its own: any other row would be another account's.
                let Some(at) = find_config_account(disk, account["id"].as_str()) else { continue };
                let row = &mut disk["accounts"][at];
                for field in TOKEN_FIELDS {
                    copy_field(row, account, field);
                }
                set_refresh_token_expiry(row, account["refreshTokenExpiresAt"].as_f64());
            }
            Ok(())
        })
        .await?;
    }

    if renew_now && !refreshed.is_empty() {
        notify_server(&config).await;
    }

    // Profiles of the Claude logins, all at once.
    let reads: Vec<_> = accounts
        .iter()
        .map(|a| {
            let read = (is_claude_login(a) && js::truthy(&a["accessToken"]) && !expired(a))
                .then(|| (js::string_of(&a["accessToken"]), routing_of(&config, a)));
            async move {
                match read {
                    Some((token, routing)) => Some(fetch_profile(&token, routing.as_ref()).await),
                    None => None,
                }
            }
        })
        .collect();
    let mut profiles: Vec<Option<Value>> = join_all(reads).await;

    // Backfill account and org identity from profiles, then deduplicate by (accountUuid, org): the same person in a
    // different org is a distinct account, not a duplicate. The last (most recently added) entry is kept.
    let mut seen = HashSet::new();
    let mut removed = 0;
    // Which entries changed, by id, so the write below touches only those rows.
    let mut touched_ids = HashSet::new();
    let mut removed_ids = HashSet::new();
    for i in (0..accounts.len()).rev() {
        let (Some(account), Some(profile)) = (accounts.get_mut(i), profiles.get(i)) else { continue };
        let id = js::string_of(&account["id"]);
        if let Some(p) = profile.as_ref().filter(|p| !js::truthy(&p["error"])) {
            let mut take = |account: &mut Value, key: &str| {
                account[key] = p[key].clone();
                touched_ids.insert(id.clone());
            };
            for key in ["accountUuid", "orgUuid", "orgName"] {
                if js::truthy(&p[key]) && account[key] != p[key] {
                    take(account, key);
                }
            }
            for key in PLAN_FIELDS {
                if !p[key].is_null() && account.get(key).is_none_or(|held| !js::value::deep_equal(held, &p[key])) {
                    take(account, key);
                }
            }
        }
        if !js::truthy(&account["accountUuid"]) {
            continue;
        }
        let key = format!("{}::{}", js::string_of(&account["accountUuid"]), org_key(account).unwrap_or(""));
        if seen.insert(key) {
            continue;
        }
        accounts.remove(i);
        profiles.remove(i);
        removed += 1;
        removed_ids.insert(id);
    }

    // Name accounts from their email: plain when the person has a single org, "email (Org)" when the same person
    // spans several. Names must stay unique: they are what remove, api and selection go by.
    let mut org_count: HashMap<String, usize> = HashMap::new();
    for account in &accounts {
        if js::truthy(&account["accountUuid"]) {
            *org_count.entry(js::string_of(&account["accountUuid"])).or_default() += 1;
        }
    }
    for (account, profile) in accounts.iter_mut().zip(&profiles) {
        let email = profile.as_ref().filter(|p| !js::truthy(&p["error"])).map(|p| &p["email"]);
        let Some(email) = email.filter(|e| js::truthy(e)).map(js::string_of) else { continue };
        let several = org_count.get(&js::string_of(&account["accountUuid"])).is_some_and(|n| *n > 1);
        let name = if several { format!("{email} ({})", org_label(account)) } else { email };
        if account["name"].as_str() != Some(name.as_str()) {
            account["name"] = name.into();
            touched_ids.insert(js::string_of(&account["id"]));
        }
    }

    // As for the token write: drop the duplicates by id and copy the profile fields onto the touched rows only.
    if !touched_ids.is_empty() || !removed_ids.is_empty() {
        atomic_config_update(|disk, _| {
            if let Some(rows) = disk["accounts"].as_array_mut() {
                rows.retain(|d| !removed_ids.contains(&js::string_of(&d["id"])));
            }
            for account in accounts.iter().filter(|a| touched_ids.contains(&js::string_of(&a["id"]))) {
                let Some(at) = find_config_account(disk, account["id"].as_str()) else { continue };
                let row = &mut disk["accounts"][at];
                for field in WRITTEN_FIELDS {
                    if account.get(field).is_some() {
                        copy_field(row, account, field);
                    }
                }
            }
            Ok(())
        })
        .await?;
    }
    if removed > 0 {
        console_log!("Removed {removed} duplicate account(s)\n");
    }

    for (i, (account, profile)) in accounts.iter().zip(&profiles).enumerate() {
        print_account(&config, i, account, profile.as_ref(), verbose);
    }
    Ok(0)
}

fn print_account(config: &Value, i: usize, account: &Value, profile: Option<&Value>, verbose: bool) {
    // The account's own egress proxy, password masked.
    let route_tag = routing_of(config, account).map(|routing| describe_routing(&routing));
    let number = i + 1;
    let name = shown(account, "name");

    if account["type"] == "apikey" {
        let key = account["apiKey"].as_str().map(|key| js::string::utf16_slice(key, 0, 15));
        console_log!("  [{number}] {name} (apikey)  {}...", key.unwrap_or_else(|| "undefined".into()));
        if let Some(route) = route_tag {
            console_log!("       Route: {route}");
        }
        return;
    }

    let read = profile.filter(|p| !js::truthy(&p["error"]));
    let status = if let Some(p) = read {
        let tier = if js::truthy(&p["hasClaudeMax"]) {
            "Max"
        } else if js::truthy(&p["hasClaudePro"]) {
            "Pro"
        } else {
            "subscription"
        };
        format!("Claude {tier}")
    } else if expired(account) {
        "token expired — the server renews it on next use".into()
    } else if provider_of(account) == Provider::Codex {
        "Codex".into()
    } else if js::truthy(&account["upstream"]) {
        "third-party backend".into()
    } else if is_long_lived(account) {
        "long-lived token, inference only".into()
    } else {
        let why = profile.map(|p| &p["error"]).filter(|e| js::truthy(e));
        format!("unknown ({})", why.map_or_else(|| "no token".into(), js::string_of))
    };
    let source = if js::truthy(&account["source"]) { format!(", {}", shown(account, "source")) } else { String::new() };
    console_log!("  [{number}] {name} ({status}{source})");
    if let Some(p) = read {
        if js::truthy(&p["email"]) && p["email"] != account["name"] {
            console_log!("       Email: {}", js::string_of(&p["email"]));
        }
        if js::truthy(&p["orgName"]) {
            console_log!("       Org:   {}", js::string_of(&p["orgName"]));
        }
    }
    // The stable pin identity (TC_ACCT), unlike the display name above.
    if js::truthy(&account["accountUuid"]) {
        console_log!("       ID:    {}", js::string_of(&account["accountUuid"]));
    }
    if let Some(route) = route_tag {
        console_log!("       Route: {route}");
    }
    if verbose && js::truthy(&account["expiresAt"]) {
        let remaining = js::number_of(&account["expiresAt"]) - now_ms();
        if remaining <= 0.0 {
            console_log!("       Token: expired");
        } else {
            let minutes = (remaining / 60_000.0).floor();
            let hours = (minutes / 60.0).floor();
            let left = if hours > 0.0 {
                format!("{}h {}m", js::to_string(hours), js::to_string(minutes % 60.0))
            } else {
                format!("{}m", js::to_string(minutes))
            };
            console_log!("       Token: expires in {left}");
        }
    }
}

/// The host of an absolute URL, when it is one.
fn host_of(path: &str) -> Option<String> {
    if !path.starts_with("http") {
        return None;
    }
    url::Url::parse(path).ok().map(|url| url.host_str().unwrap_or_default().to_string())
}

/// `apiCommand`.
pub async fn api_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let Some(path) = args.rest().first().filter(|p| !p.is_empty()) else {
        console_error!("Usage: teamclaude api <path> [--account NAME] [--method POST] [--data JSON]");
        console_error!("Example: teamclaude api /api/oauth/claude_cli/roles");
        return Ok(1);
    };

    let account_name = args.value_of("--account");
    let method = args.value_of("--method").unwrap_or("GET").to_uppercase();
    let data = args.value_of("--data");

    let accounts = resolve_accounts(&config).await;
    let account = if let Some(name) = account_name {
        let Some(account) = resolve_account(&accounts, name, args.value_of("--org"))? else {
            console_error!("Account \"{name}\" not found");
            return Ok(1);
        };
        account
    } else {
        // A Claude login, or for an absolute URL on a provider's own host that provider's login: a pick nobody named
        // must not put one provider's token on another's host.
        let host = host_of(path);
        let host_provider = host.as_deref().and_then(provider_for_host);
        let wanted = host_provider.unwrap_or(Provider::Anthropic);
        let login =
            accounts.iter().find(|a| a["type"] == "oauth" && provider_of(*a) == wanted && !js::truthy(&a["upstream"]));
        // The first account stands in only where its credential goes to its own host (a path) or to a host no
        // provider owns.
        if login.is_none()
            && let Some(provider) = host_provider
        {
            console_error!(
                "No {} login to use on {}. Name the account with --account to send its credential there anyway.",
                provider.as_str(),
                host.unwrap_or_default()
            );
            return Ok(1);
        }
        let Some(account) = login.or_else(|| accounts.first()) else {
            console_error!("No accounts configured");
            return Ok(1);
        };
        account
    };

    // The account's own host and header: a Codex login's tokens are OpenAI's and a backend's key is that API's.
    let upstream = upstream_for(account, config["upstream"].as_str());
    let url = if path.starts_with("http") { path.clone() } else { format!("{upstream}{path}") };

    let credential = ["accessToken", "apiKey"].into_iter().map(|key| &account[key]).find(|v| js::truthy(v));
    let mut with_credential = account.as_object().cloned().unwrap_or_else(Map::new);
    with_credential.insert("credential".into(), credential.map_or_else(|| "undefined".into(), js::string_of).into());
    let mut headers = Headers::new();
    apply_auth_headers(&mut headers, &Value::Object(with_credential));
    if data.is_some() {
        headers.set("content-type", "application/json");
    }

    // This call carries the account's credential, so it is that account's traffic: it leaves by the account's own
    // routing when it has one, and by the fleet path otherwise.
    let routing = routing_of(&config, account);
    if let Some(routing) = &routing {
        console_error!("(via {})", describe_routing(routing));
    }
    // The global `fetch` takes the calls that have no proxy to go through.
    let host = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    let global_fetch = routing.is_none() && proxy_for_host(&host).is_none();
    if global_fetch && data.is_some() && matches!(method.as_str(), "GET" | "HEAD") {
        return Err(Error::type_error("Request with GET/HEAD method cannot have body."));
    }
    let options = UpstreamOptions {
        method,
        headers,
        body: data.map(|data| data.to_string().into()),
        routing,
        ..UpstreamOptions::default()
    };
    let response = proxy_fetch(&url, options).await?;

    // Response headers go to stderr. `fetch` lists them by name, node's own client as they came.
    console_error!("{} {}", response.status, response.status_text);
    let mut names: Vec<(String, String)> =
        response.headers.iter().map(|(name, value)| (name.to_string(), value)).collect();
    if global_fetch {
        names.sort_by(|a, b| a.0.cmp(&b.0));
    }
    for (name, value) in names {
        console_error!("  {name}: {value}");
    }
    console_error!("");

    // The body goes to stdout.
    let body = response.text().await?;
    match js::parse(&body) {
        Ok(json) => console_log!("{}", js::stringify_indent(&json, 2)),
        Err(_) => console_log!("{body}"),
    }
    Ok(0)
}
