//! `import`, `login` and saving a sign-in (`src/index.js`, 125–133, 1342–1805 and 4017–4222).
//!
//! `upsert_oauth_account` and `upsert_codex_account` are also the save behind the server's TUI login panel.

use std::io::IsTerminal;
use std::rc::Rc;

use serde_json::{Map, Value, json};

use super::Args;
use super::helpers::{notify_server, refuse_self_routing, require_working_routing, standalone_credential_sync};
use crate::account_manager::{Refresh, account_routing};
use crate::account_routing::{RoutingProxy, describe_routing, parse_routing_url, routing_to_url};
use crate::codex_auth::login_codex;
use crate::config::{atomic_config_update, get_config_path, load_config, load_or_create_config};
use crate::config_ops::CONFIG_OP_ERROR;
use crate::credential_sync::{SyncOptions, refresh_outside_proxy};
use crate::error::{Error, Result};
use crate::identity::{
    api_key_named, can_upsert_oauth_account, codex_login_target, find_upsert_target, is_token_rejection,
    match_accounts, oauth_identity_fields, same_identity, update_account_entry,
};
use crate::js::value::number;
use crate::js::{self, truthy};
use crate::login_flow::{Lines, PasteInput, is_remote_session};
use crate::oauth::{
    ImportOptions, ProfiledCredentials, RefreshOptions, RenewFn, import_credentials, login_oauth,
    login_oauth_with_pasted_code, profile_for_credentials, refresh_access_token,
};
use crate::provider::upstream_for;
use crate::refresh_token_expiry::set_refresh_token_expiry;
use crate::safe_text::sanitize_text;
use crate::upstream_proxy::local_listener;
use crate::{console_error, console_log};

/// Where a new API key joins the rotation. A key is billed by the token while a subscription's quota is paid for
/// whether it is spent or not, so a key is a last resort: reached when every account above it is spent, and left as
/// soon as one of them has quota again (#497).
const APIKEY_DEFAULT_PRIORITY: i64 = 100;

const OTHER_WAYS: [&str; 2] = [
    "  teamclaude import        Import from existing Claude Code credentials",
    "  teamclaude login --api   Add an API key instead",
];

/// What an upsert did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Upserted {
    /// `added` or `updated`.
    pub action: &'static str,
    /// The name of the entry written.
    pub name: String,
}

/// How an OAuth sign-in is saved. The command line ends the program on a refusal and tells a running server; the
/// login inside that server (`fatal: false`) gets an error and reloads itself.
#[derive(Clone, Copy, Debug)]
pub(super) struct Saving {
    pub fatal: bool,
    pub notify: bool,
}

impl Default for Saving {
    fn default() -> Self {
        Self { fatal: true, notify: true }
    }
}

/// An explicit sign-in is stored over a tombstone too, when this install is signed in to callback.net. Never fatal:
/// the account is in the config either way, and its next renewal stores it.
async fn record_sign_in_with_callback(entry: &Value) {
    match standalone_credential_sync().store_sign_in(entry).await {
        Ok(true) => console_log!("Stored on callback.net for your other installs."),
        Ok(false) => {}
        Err(err) => console_error!(
            "Could not store the sign-in on callback.net ({}); its next renewal will.",
            if err.message.is_empty() { err.stack() } else { err.message.clone() }
        ),
    }
}

// ── import ───────────────────────────────────────────────────

/// `importCommand`.
pub async fn import_command(args: &Args) -> Result<i32> {
    // The file has to exist, and the egress proxy be applied, before anything reaches the network.
    let config = load_or_create_config().await?;
    refuse_api_key_name(args, &config)?;

    let name = args.value_of("--name");
    // The profile lookup below is already the account's traffic.
    let (routing, store) = login_routing(args, &config)?;
    let upstream = upstream_for(&json!({"type": "oauth"}), config["upstream"].as_str());
    require_working_routing(routing.as_ref(), &upstream, args.has("--no-check")).await?;

    let creds = match args.value_of("--json") {
        Some(text) => credentials_from_json(text)?,
        None => {
            let from = args.value_of("--from").unwrap_or("~/.claude/.credentials.json");
            match import_credentials(from, &ImportOptions::default()).await {
                Ok(creds) => creds,
                Err(err) => {
                    console_error!("Failed to import from {from}: {}", err.message);
                    return Err(Error::exit(1));
                }
            }
        }
    };

    // A credential the pool already holds is not imported again: renewing it here would rotate the refresh token the
    // running server holds and leave that copy dead.
    let current = load_config()?;
    if let Some(pooled) = current.as_ref().and_then(|config| pooled_account_for(config, &creds)) {
        console_log!("already in the pool as \"{}\"", sanitize_text(&js::string_of(&pooled["name"])));
        return Ok(0);
    }

    upsert_oauth_account(name, creds, "import", routing.as_ref(), store, Saving::default()).await?;
    Ok(0)
}

/// `--json`: `{"claudeAiOauth":{…}}` or the flat object.
fn credentials_from_json(text: &str) -> Result<Value> {
    let failed = |why: &str| {
        console_error!("Failed to parse --json: {why}");
        Error::exit(1)
    };
    let raw = js::parse(text).map_err(|err| failed(&err.message))?;
    if raw.is_null() {
        return Err(failed("Cannot read properties of null (reading 'claudeAiOauth')"));
    }
    let data = if truthy(&raw["claudeAiOauth"]) { &raw["claudeAiOauth"] } else { &raw };
    if !truthy(&data["accessToken"]) {
        console_error!("JSON must contain \"accessToken\" (directly or under \"claudeAiOauth\")");
        return Err(Error::exit(1));
    }
    let mut creds = json!({});
    for key in ["accessToken", "refreshToken", "expiresAt"] {
        if let Some(value) = data.get(key) {
            creds[key] = value.clone();
        }
    }
    // As for a file: only when the source states it.
    if !data["refreshTokenExpiresAt"].is_null() {
        creds["refreshTokenExpiresAt"] = data["refreshTokenExpiresAt"].clone();
    }
    Ok(creds)
}

/// The account whose row holds the same refresh token, or access token, as `creds`.
fn pooled_account_for<'a>(config: &'a Value, creds: &Value) -> Option<&'a Value> {
    let same = |held: &Value, given: &Value| given.as_str().is_some_and(|g| !g.is_empty() && held == given);
    config["accounts"]
        .as_array()?
        .iter()
        .find(|a| same(&a["refreshToken"], &creds["refreshToken"]) || same(&a["accessToken"], &creds["accessToken"]))
}

// ── What a sign-in is checked for first ──────────────────────

/// Why a login or import is not saved under an API-key account's name. The `--name` advice is for the command line:
/// the TUI's sign-in takes no name.
fn api_key_name_refusal(name: &str, cli: bool) -> String {
    let advice = if cli { "sign in under another --name, or " } else { "" };
    format!("\"{name}\" already names an API-key account: {advice}remove or rename that account first")
}

/// End the program when `--name` names an API-key account and no Claude OAuth one, before anything is opened, read or
/// renewed: the save would refuse the name, but only after the sign-in, or the renewal, had been spent.
fn refuse_api_key_name(args: &Args, config: &Value) -> Result<()> {
    let Some(name) = args.value_of("--name") else { return Ok(()) };
    let accounts = config["accounts"].as_array().map_or(&[][..], Vec::as_slice);
    let claude_oauth = accounts.iter().any(|a| {
        a["type"] == "oauth"
            && crate::provider::provider_of(a) == crate::provider::Provider::Anthropic
            && a["name"] == name
    });
    if claude_oauth || api_key_named(accounts, name).is_none() {
        return Ok(());
    }
    console_error!("{}", api_key_name_refusal(name, true));
    Err(Error::exit(1))
}

/// The `--routing` flag: `None` when it is absent, `Some(None)` for `none`. An invalid value ends the program: a typo
/// must not quietly add an account that goes direct.
fn routing_flag(args: &Args) -> Result<Option<Option<RoutingProxy>>> {
    let inline = args.0.iter().find_map(|a| a.strip_prefix("--routing="));
    if inline.is_none() && !args.has("--routing") {
        return Ok(None);
    }
    let raw = inline.or_else(|| args.value_of("--routing")).unwrap_or("");
    if raw.is_empty() || raw.starts_with("--") {
        console_error!(
            "--routing needs a proxy URL, e.g. --routing \"socks5h://alice:s3cret@proxy.example.com:1080\" (or none)"
        );
        return Err(Error::exit(1));
    }
    // Before the parse, which would read a bare word as a proxy HOST named "none".
    if ["none", "off", "-"].iter().any(|word| raw.eq_ignore_ascii_case(word)) {
        return Ok(Some(None));
    }
    parse_routing_url(raw).map(Some).map_err(|err| {
        console_error!("Invalid --routing value: {}", err.message);
        Error::exit(1)
    })
}

/// The routing a login or import leaves by, and whether to store it.
///
/// `--routing` wins and is written onto the entry, `none` included. Without the flag, an account that `--name`
/// identifies lends its own for the network calls; it is never written back, since the sign-in may turn out to be a
/// different identity, and a new entry must not inherit a proxy by sharing a name.
fn login_routing(args: &Args, config: &Value) -> Result<(Option<RoutingProxy>, bool)> {
    if let Some(routing) = routing_flag(args)? {
        refuse_self_routing(routing.as_ref(), config)?;
        return Ok((routing, true));
    }
    let accounts = config["accounts"].as_array().map_or(&[][..], Vec::as_slice);
    let named = args.value_of("--name").map(|name| match_accounts(accounts, name, args.value_of("--org")));
    let Some([entry]) = named.as_deref() else { return Ok((None, false)) };
    let stored = account_routing(entry, local_listener(config).as_ref());
    if let Some(routing) = &stored {
        console_log!(
            "Using the routing stored on \"{}\": {}",
            js::string_of(&entry["name"]),
            describe_routing(routing)
        );
    }
    Ok((stored, false))
}

/// Which account a sign-in is for is only known once it has happened, so a sign-in that did not go through that
/// account's own routing can only be reported.
fn note_unused_routing(entry: &Value, used: Option<&RoutingProxy>) {
    let Some(own) = account_routing(entry, None) else { return };
    if used.is_some() {
        return;
    }
    let name = js::string_of(&entry["name"]);
    console_log!("Note: \"{name}\" has its own routing ({}), and this sign-in did not use it:", describe_routing(&own));
    console_log!("      the account was only identified after signing in. Its requests are still routed.");
    console_log!("      To route the sign-in too, pass: --name \"{name}\"");
}

// ── login ────────────────────────────────────────────────────

/// `loginCommand`.
pub async fn login_command(args: &Args) -> Result<i32> {
    if args.has("--long-lived") {
        if ["--api", "--codex", "--oauth"].iter().any(|flag| args.has(flag)) {
            console_error!(
                "--long-lived is a Claude subscription login and cannot be combined with --api, --codex or --oauth"
            );
            return Ok(1);
        }
        // Before anything is opened or asked: this login's token cannot read the profile that names every other
        // login.
        if args.value_of("--name").is_none() {
            console_error!(
                "--long-lived needs --name: its token serves inference only, so the account cannot be named from its profile."
            );
            console_error!(
                "Usage: teamclaude login --long-lived --name <name>   (an existing account's name renews it, unless the token was signed in as another account)"
            );
            return Ok(1);
        }
        login_oauth_command(args, true, true, PasteInput::stdin()).await?;
    } else if args.has("--api") {
        login_api_command(args, PasteInput::stdin()).await?;
    } else if args.has("--token") {
        login_oauth_command(args, true, false, PasteInput::stdin()).await?;
    } else if args.has("--oauth") {
        login_oauth_command(args, false, false, PasteInput::stdin()).await?;
    } else if args.has("--codex") {
        login_codex_command(args, PasteInput::stdin()).await?;
    } else if !std::io::stdout().is_terminal() {
        login_oauth_command(args, false, false, PasteInput::stdin()).await?;
    } else {
        console_log!("Select login method:\n");
        console_log!("  1. Claude subscription  (Pro, Max, Team, Enterprise)");
        console_log!("  2. Anthropic API key    (Console API billing)");
        console_log!("  3. Codex subscription   (ChatGPT Plus, Pro, Team)");
        console_log!("");
        let Some(choice) = question("Choice [1]: ", PasteInput::stdin()).await else { return Ok(1) };
        match js::trim(&choice) {
            "3" => login_codex_command(args, PasteInput::stdin()).await?,
            "" | "1" => login_oauth_command(args, false, false, PasteInput::stdin()).await?,
            "2" => login_api_command(args, PasteInput::stdin()).await?,
            other => {
                console_error!("Invalid choice: {other}");
                return Ok(1);
            }
        }
    }
    Ok(0)
}

/// One line after `prompt` on stderr; `None` when the input ends first.
async fn question(prompt: &str, input: PasteInput) -> Option<String> {
    crate::console::write_stderr(prompt);
    Lines::new(input.reader).next().await
}

/// `teamclaude login --codex`: a Codex id_token already names the account, so there is no profile to fetch.
async fn login_codex_command(args: &Args, input: PasteInput) -> Result<()> {
    let loaded = load_or_create_config().await?;
    let (routing, store) = login_routing(args, &loaded)?;
    let upstream = upstream_for(&json!({"type": "oauth", "provider": "codex"}), loaded["upstream"].as_str());
    require_working_routing(routing.as_ref(), &upstream, args.has("--no-check")).await?;
    // Over SSH a browser opened here is one nobody sees: print the URL, and the paste prompt finishes the sign-in.
    let remote = is_remote_session();
    if remote && !args.has("--no-browser") {
        console_log!("This looks like a remote session (SSH, or no display), so no browser is opened here.");
    }
    let creds = match login_codex(args.has("--no-browser") || remote, routing.clone(), input).await {
        Ok(creds) => creds,
        Err(err) => {
            // The reason can quote the provider, and a terminal would act on any escape sequence in it.
            console_error!("Codex login failed: {}", sanitize_text(&err.message));
            console_error!("");
            console_error!("Alternative: sign in with the Codex CLI and import that login instead —");
            console_error!("  CODEX_HOME=~/.codex-second codex login");
            console_error!(
                "  then add: {{ \"name\": \"...\", \"type\": \"oauth\", \"provider\": \"codex\", \"importFrom\": \"~/.codex-second/auth.json\" }}"
            );
            return Err(Error::exit(1));
        }
    };
    upsert_codex_account(args.value_of("--name"), &creds, routing.as_ref(), store).await?;
    Ok(())
}

/// `{ ...prev, ...account }`, where `account` states the keys of `absent` as `undefined`.
fn without(mut merged: Value, absent: &[&str]) -> Value {
    if let Some(map) = merged.as_object_mut() {
        for key in absent {
            map.shift_remove(*key);
        }
    }
    merged
}

/// The credential fields of a new row, and the names of those the sign-in did not bring.
fn credential_fields<'a>(row: &mut Map<String, Value>, creds: &Value, keys: &[&'a str]) -> Vec<&'a str> {
    let mut absent = Vec::new();
    for key in keys {
        match creds.get(*key) {
            Some(value) => {
                row.insert((*key).into(), value.clone());
            }
            None => absent.push(*key),
        }
    }
    absent
}

fn count_named(accounts: &[Value], prefix: &str) -> usize {
    accounts.iter().filter(|a| a["name"].as_str().is_some_and(|name| name.starts_with(prefix))).count()
}

fn accounts_mut(config: &mut Value) -> Result<&mut Vec<Value>> {
    config["accounts"].as_array_mut().ok_or_else(|| Error::type_error("config.accounts is not a list"))
}

/// Store a Codex login: refresh the row of the same ChatGPT account, or add one. The sign-in can take minutes, so the
/// row goes onto a fresh read of the file: a refresh token a running server rotated meanwhile stays.
///
/// `store_routing` is false when `routing` was borrowed from the existing entry: used, never written. True with no
/// `routing` is `--routing none`: the entry's is cleared.
pub(super) async fn upsert_codex_account(
    requested_name: Option<&str>,
    creds: &Value,
    routing: Option<&RoutingProxy>,
    store_routing: bool,
) -> Result<Upserted> {
    let mut saved: Option<(Upserted, Value)> = None;
    atomic_config_update(|config, _| {
        let accounts = accounts_mut(config)?;
        let name = requested_name.map(str::to_string).unwrap_or_else(|| {
            if truthy(&creds["email"]) {
                js::string_of(&creds["email"])
            } else {
                let codex = accounts.iter().filter(|a| a["provider"] == "codex").count();
                format!("codex-{}", codex + 1)
            }
        });
        let mut row = Map::new();
        row.insert("name".into(), json!(name));
        row.insert("type".into(), json!("oauth"));
        row.insert("provider".into(), json!("codex"));
        row.insert("source".into(), json!("login"));
        let keys = ["accountId", "userId", "accessToken", "refreshToken", "expiresAt"];
        let absent = credential_fields(&mut row, creds, &keys);
        // Absent rather than null without --routing, so that a re-login keeps the routing the entry had.
        if let Some(routing) = routing.filter(|_| store_routing) {
            row.insert("routing".into(), json!(routing_to_url(routing)));
        }
        let mut account = Value::Object(row);
        let lapses = creds["refreshTokenExpiresAt"].as_f64();
        set_refresh_token_expiry(&mut account, lapses);

        // By ChatGPT account and user id, not by email: a Personal plan and a Business workspace share it.
        let plan_type = creds["planType"].as_str();
        let target = codex_login_target(accounts, &account, requested_name.is_some(), plan_type);
        let (index, outcome) = match target.index {
            Some(index) => {
                let prev = accounts[index].clone();
                let mut merged = prev.as_object().cloned().unwrap_or_default();
                merged.extend(account.as_object().cloned().unwrap_or_default());
                match prev.get("name") {
                    Some(name) => merged.insert("name".into(), name.clone()),
                    None => merged.shift_remove("name"),
                };
                accounts[index] = without(Value::Object(merged), &absent);
                // A new sign-in is a new refresh token: the old date was about the old one.
                set_refresh_token_expiry(&mut accounts[index], lapses);
                let name = js::string_of(&prev["name"]);
                if store_routing && routing.is_none() {
                    accounts[index] = without(accounts[index].take(), &["routing"]);
                }
                console_log!("Updated account \"{name}\"");
                if !store_routing {
                    note_unused_routing(&prev, routing);
                }
                (index, Upserted { action: "updated", name })
            }
            None => {
                account["name"] = json!(target.name);
                accounts.push(account);
                // The plan once, when the name does not already carry it; it is a token claim.
                let plan = plan_type
                    .filter(|plan| !plan.is_empty() && !target.name.ends_with(&format!("({plan})")))
                    .map_or_else(String::new, |plan| format!(" ({})", sanitize_text(plan)));
                console_log!("Added account \"{}\"{plan}", target.name);
                (accounts.len() - 1, Upserted { action: "added", name: target.name })
            }
        };
        saved = Some((outcome, accounts[index].clone()));
        Ok(())
    })
    .await?;
    console_log!("Saved to {}", get_config_path().display());
    let (outcome, entry) = saved.ok_or_else(|| Error::new("the config update did not run"))?;
    record_sign_in_with_callback(&entry).await;
    Ok(outcome)
}

/// `teamclaude login --api`.
async fn login_api_command(args: &Args, input: PasteInput) -> Result<()> {
    let loaded = load_or_create_config().await?;
    let mut name = args.value_of("--name").map(str::to_string);
    // `--priority 0` puts the key level with the subscriptions.
    let priority_arg = args.value_of("--priority");
    let priority = priority_arg.map_or(APIKEY_DEFAULT_PRIORITY as f64, js::parse_number);
    if !js::is_integer(priority) {
        console_error!(
            "--priority wants an integer (lower = preferred, default {APIKEY_DEFAULT_PRIORITY}), got \"{}\"",
            priority_arg.unwrap_or_default()
        );
        return Err(Error::exit(1));
    }
    // The flag alone: an API key is always a new entry, so there is no stored routing to borrow.
    let routing = routing_flag(args)?.flatten();
    refuse_self_routing(routing.as_ref(), &loaded)?;
    let upstream = upstream_for(&json!({"type": "apikey"}), loaded["upstream"].as_str());
    require_working_routing(routing.as_ref(), &upstream, args.has("--no-check")).await?;

    let answer = question("Anthropic API key: ", input).await.unwrap_or_default();
    let api_key = js::trim(&answer);
    if api_key.is_empty() {
        console_error!("No API key provided");
        return Err(Error::exit(1));
    }

    // The prompt waited on the user, and a running server may have rotated a refresh token on disk meanwhile.
    let config = atomic_config_update(|disk, _| {
        let accounts = accounts_mut(disk)?;
        let name = name.get_or_insert_with(|| format!("api-{}", count_named(accounts, "api-") + 1));
        let mut row = json!({"name": name, "type": "apikey", "apiKey": api_key, "priority": number(priority)});
        if let Some(routing) = &routing {
            row["routing"] = json!(routing_to_url(routing));
        }
        accounts.push(row);
        Ok(())
    })
    .await?;
    let name = name.unwrap_or_default();
    let routed = routing.as_ref().map_or_else(String::new, |r| format!(" (routed via {})", describe_routing(r)));
    console_log!("Added API key account \"{name}\" at priority {}{routed}", js::to_string(priority));
    if priority == APIKEY_DEFAULT_PRIORITY as f64 {
        console_log!(
            "A last resort: the key serves only while every account ahead of it is spent, and rotation leaves it as soon as one of them has quota again. `teamclaude priority {name} 0` rotates it like the others."
        );
    }
    console_log!("Saved to {}", get_config_path().display());
    notify_server(&config).await;
    Ok(())
}

/// `teamclaude login`, `--token`, `--oauth` and `--long-lived`.
async fn login_oauth_command(args: &Args, paste_only: bool, long_lived: bool, input: PasteInput) -> Result<()> {
    let loaded = load_or_create_config().await?;
    refuse_api_key_name(args, &loaded)?;
    let name = args.value_of("--name");
    let (routing, store) = login_routing(args, &loaded)?;
    let upstream = upstream_for(&json!({"type": "oauth"}), loaded["upstream"].as_str());
    require_working_routing(routing.as_ref(), &upstream, args.has("--no-check")).await?;

    // Over SSH the browser flow cannot work, so the paste flow is the default there.
    let remote = !paste_only && is_remote_session();
    console_log!("Starting OAuth login...");
    if remote {
        console_log!(
            "This looks like a remote session (SSH, or no display): sign in on any device and paste the code back here.\n"
        );
    }
    let signed_in = if paste_only || remote {
        login_oauth_with_pasted_code(routing.clone(), input, long_lived, None).await
    } else {
        login_oauth(routing.clone(), input).await
    };
    let creds = match signed_in {
        Ok(creds) => creds,
        Err(err) => {
            console_error!("OAuth login failed: {}", sanitize_text(&err.message));
            console_error!("");
            console_error!("Alternatives:");
            if long_lived {
                console_error!("  teamclaude login --token An ordinary login, refreshed as it expires");
            }
            for line in OTHER_WAYS {
                console_error!("{line}");
            }
            return Err(Error::exit(1));
        }
    };
    upsert_oauth_account(name, creds, "login", routing.as_ref(), store, Saving::default()).await?;
    Ok(())
}

// ── The shared account upsert ────────────────────────────────

/// Short label for an account's organization, for telling names apart.
fn org_label(account: &Value) -> String {
    if truthy(&account["orgName"]) {
        return js::string_of(&account["orgName"]);
    }
    let uuid = account["orgUuid"].as_str().filter(|uuid| !uuid.is_empty());
    uuid.map_or_else(|| "org".into(), |uuid| js::utf16_slice(uuid, 0, 8))
}

/// Renews the token of credentials being saved. Through the callback.net lock when this install is signed in there:
/// the token may be one the store holds, and so one other installs hold too.
fn renewer(name: String, routing: Option<RoutingProxy>) -> RenewFn {
    Rc::new(move |creds: Value| {
        let (name, routing) = (name.clone(), routing.clone());
        Box::pin(async move {
            let mut entry = json!({"name": name, "type": "oauth"});
            for key in ["accessToken", "refreshToken", "expiresAt", "refreshTokenExpiresAt"] {
                if let Some(value) = creds.get(key) {
                    entry[key] = value.clone();
                }
            }
            let token = js::string_of(&creds["refreshToken"]);
            let refresh: Refresh = Rc::new(move |budget_ms| {
                let options = RefreshOptions { routing: routing.clone(), budget_ms, ..RefreshOptions::default() };
                let token = token.clone();
                Box::pin(async move { refresh_access_token(&token, options).await })
            });
            let renewed = refresh_outside_proxy(&entry, refresh, true, SyncOptions::without_accounts()).await?;
            renewed.ok_or_else(|| Error::new("token not renewed"))
        })
    })
}

/// Save a Claude sign-in or import: onto the entry of the same account and organization, or as a new one.
///
/// A long-lived token is not asked for its profile (the endpoint needs a scope it does not carry): the account goes by
/// the name given and by what the token response named.
pub(super) async fn upsert_oauth_account(
    name: Option<&str>,
    creds: Value,
    source: &str,
    routing: Option<&RoutingProxy>,
    store_routing: bool,
    saving: Saving,
) -> Result<Upserted> {
    let user_named = name.is_some();
    let mut name = name.map(str::to_string);
    let long_lived = creds["longLived"] == Value::Bool(true);
    let identified = if long_lived {
        let profile = json!({"error": "a long-lived token cannot read its profile", "status": null});
        ProfiledCredentials { creds, profile }
    } else {
        let renew = renewer(name.clone().unwrap_or_else(|| "imported account".into()), routing.cloned());
        profile_for_credentials(&creds, routing, Some(renew)).await
    };
    let ProfiledCredentials { creds, profile } = identified;
    let profile_ok = !truthy(&profile["error"]);
    let why_no_profile = || {
        if truthy(&profile["error"]) {
            sanitize_text(&js::string_of(&profile["error"]))
        } else {
            "profile unavailable".into()
        }
    };

    if !can_upsert_oauth_account(&profile, user_named) {
        let why = format!("Could not identify OAuth account — {}", why_no_profile());
        // --name is the way past a profile that could not be read, not past a token the upstream refused.
        let advice = if is_token_rejection(&profile) {
            "The upstream rejected this token and it could not be refreshed. Run `teamclaude login` to get a fresh one."
        } else {
            "Retry with valid credentials, or pass --name to add the account without profile detection."
        };
        if !saving.fatal {
            return Err(Error::new(format!("{why}. {advice}")));
        }
        console_error!("{why}");
        console_error!("{advice}");
        return Err(Error::exit(1));
    }

    if !long_lived && !profile_ok {
        console_error!("Warning: importing named account without profile detection — {}", why_no_profile());
    }
    if name.is_none() && truthy(&profile["email"]) {
        let email = js::string_of(&profile["email"]);
        let tier = if truthy(&profile["hasClaudeMax"]) {
            Some("Max")
        } else {
            truthy(&profile["hasClaudePro"]).then_some("Pro")
        };
        if let Some(tier) = tier {
            console_log!("Detected Claude {tier} account: {email}");
        }
        name = Some(email);
    }

    // The sign-in that produced `creds` ran between the caller's load and this save, and a running server may have
    // rotated another account's refresh token meanwhile: the upsert runs against a fresh read.
    let mut saved: Option<(Upserted, Value)> = None;
    // Another entry holding the name a long-lived login was given, when the login was saved onto a different one.
    let mut namesake = false;
    let updated = atomic_config_update(|config, _| {
        let accounts = accounts_mut(config)?;
        let mut name = name.clone().unwrap_or_else(|| format!("account-{}", count_named(accounts, "account-") + 1));

        let mut row = Map::new();
        row.insert("name".into(), json!(name));
        row.insert("type".into(), json!("oauth"));
        row.insert("source".into(), json!(source));
        // A long-lived login's identity is what its token response named: a token signed in as another account is
        // not saved under this one's ids.
        row.extend(oauth_identity_fields(if long_lived { &creds } else { &profile }));
        // No profile was read for a long-lived login, so it states no plan: what an earlier full login learned stays.
        if !long_lived {
            let or_null = |value: &Value| if truthy(value) { value.clone() } else { Value::Null };
            row.insert("organizationType".into(), or_null(&profile["organizationType"]));
            let tier = or_null(&profile["rateLimitTier"]);
            let tier = if tier.is_null() { or_null(&creds["rateLimitTier"]) } else { tier };
            row.insert("rateLimitTier".into(), tier);
            row.insert("seatTier".into(), or_null(&profile["seatTier"]));
            row.insert("hasClaudeMax".into(), profile["hasClaudeMax"].clone());
            row.insert("hasClaudePro".into(), profile["hasClaudePro"].clone());
        }
        let absent = credential_fields(&mut row, &creds, &["accessToken", "refreshToken", "expiresAt"]);
        // Absent rather than null without --routing, so that a re-login keeps the routing the entry had.
        if let Some(routing) = routing.filter(|_| store_routing) {
            row.insert("routing".into(), json!(routing_to_url(routing)));
        }
        if long_lived {
            row.insert("longLived".into(), json!(true));
        }
        let mut account = Value::Object(row);
        let lapses = creds["refreshTokenExpiresAt"].as_f64();
        set_refresh_token_expiry(&mut account, lapses);

        // By account and organization (one email in two organizations is two accounts), then by name, but only where
        // the name does not stand in for another account.
        let (index, outcome) = match find_upsert_target(accounts, &account) {
            Some(index) => {
                // Credentials and org info are refreshed; the name, the id and disk-only fields stay.
                let prev = accounts[index].clone();
                accounts[index] = without(update_account_entry(&prev, &account), &absent);
                set_refresh_token_expiry(&mut accounts[index], lapses);
                let kept = js::string_of(&prev["name"]);
                namesake = long_lived
                    && user_named
                    && prev["name"] != name.as_str()
                    && accounts.iter().enumerate().any(|(i, a)| i != index && a["name"] == name.as_str());
                if store_routing && routing.is_none() {
                    accounts[index] = without(accounts[index].take(), &["routing"]);
                }
                console_log!("Updated account \"{kept}\"");
                if !store_routing {
                    note_unused_routing(&prev, routing);
                }
                (index, Upserted { action: "updated", name: kept })
            }
            None => {
                // A --name of an API-key account was refused before anything was spent; this catches a name known only
                // now. Refused here, nothing is written.
                if api_key_named(accounts, &name).is_some() {
                    return Err(Error::new(api_key_name_refusal(&name, saving.fatal)).with_name(CONFIG_OP_ERROR));
                }
                // A second organization of one person: the bare email would collide, so both names get " (org)".
                if !user_named && truthy(&account["accountUuid"]) {
                    let mut collided = false;
                    for other in accounts.iter_mut() {
                        if other["accountUuid"] != account["accountUuid"] || same_identity(other, &account) {
                            continue;
                        }
                        collided = true;
                        let label = org_label(other);
                        if let Some(held) = other["name"].as_str().filter(|held| !held.contains(" (")) {
                            other["name"] = json!(format!("{held} ({label})"));
                        }
                    }
                    if collided {
                        name = format!("{name} ({})", org_label(&account));
                        account["name"] = json!(name);
                    }
                }
                accounts.push(account);
                console_log!("Added account \"{name}\"");
                (accounts.len() - 1, Upserted { action: "added", name })
            }
        };
        saved = Some((outcome, accounts[index].clone()));
        Ok(())
    })
    .await;
    let config = match updated {
        Ok(config) => config,
        Err(err) if err.name == CONFIG_OP_ERROR && saving.fatal => {
            console_error!("{}", err.message);
            return Err(Error::exit(1));
        }
        Err(err) => return Err(err),
    };
    let (outcome, entry) = saved.ok_or_else(|| Error::new("the config update did not run"))?;
    if long_lived {
        console_log!(
            "A long-lived token serves inference only: saved as \"{}\", with no profile lookup.",
            outcome.name
        );
    }
    // The named entry keeps its old token, which lapses.
    if namesake {
        let given = sanitize_text(name.as_deref().unwrap_or_default());
        console_log!(
            "\"{given}\" was left as it is: this token is for the account \"{}\" already holds. If \"{given}\" was an earlier long-lived login of the same account, remove it with: teamclaude remove {}",
            sanitize_text(&outcome.name),
            js::json::quote(&given)
        );
    }
    console_log!("Saved to {}", get_config_path().display());
    // Before the server is told: its reload would otherwise read a tombstone for this account and remove it.
    record_sign_in_with_callback(&entry).await;
    if saving.notify {
        notify_server(&config).await;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
