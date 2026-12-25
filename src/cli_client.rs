//! `teamrouter client`: client keys (`src/cli-client.js`).
//!
//! The entries of `proxy.clientKeys`, changed under the config lock and applied to a running server with a reload.

use std::collections::HashSet;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Map, Value, json};

use crate::clock::now_ms;
use crate::config::{atomic_config_update, load_or_create_config};
use crate::control_client::control_fetch;
use crate::crypto::{base64url, random_bytes};
use crate::error::{Error, Result};
use crate::js::string::{pad_end, utf16_slice_from};
use crate::js::{self, date, utf16_len, utf16_slice};
use crate::safe_text::{is_control_like, sanitize_text};
use crate::server::auth::resolve_client_auth;
use crate::transport::fetch::FetchOptions;
use crate::usage::limits::{WeeklyLimit, weekly_limit_for};
use crate::{console_error, console_log};

const CLIENT_USAGE: &str = "\
Usage: teamrouter client add <name> [--scope full|inference] [--weekly-usd <n>] [--note <text>]
       teamrouter client list [--json]
       teamrouter client rotate <name>
       teamrouter client set <name> [--scope full|inference] [--weekly-usd <n> | --no-limit] [--note <text> | --no-note]
       teamrouter client remove <name>

add defaults to an inference-scoped key: model API only, no control plane.
Set --scope full only for a key that should read status and reload too.";

const STATUS_TIMEOUT_MS: f64 = 1000.0;
const MAX_WEEKLY_USD: f64 = 9e9;
const MAX_NOTE_CHARS: usize = 120;

/// How the running server is asked to reload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyOptions {
    /// A refusal or a failure is an error, not silence.
    pub strict: bool,
    /// The key to present; empty for none.
    pub api_key: String,
}

/// `notifyRunningServer` of the command line, given the config as saved.
pub type NotifyFn = Rc<dyn Fn(Value, NotifyOptions) -> LocalBoxFuture<'static, Result<()>>>;

/// Run `teamrouter client`; `argv` is what follows `client`. A refusal prints and ends with `Error::exit`.
pub async fn client_command(argv: &[String], notify: &NotifyFn) -> Result<()> {
    let rest = argv.get(1..).unwrap_or_default();
    match argv.first().map(String::as_str) {
        Some("list") => list(rest).await,
        Some("add") => add(rest, notify).await,
        Some("rotate") => rotate(rest, notify).await,
        Some("set") => set(rest, notify).await,
        Some("remove") => remove(rest, notify).await,
        _ => Err(usage_error(None)),
    }
}

async fn list(argv: &[String]) -> Result<()> {
    let parsed = parse_args(argv, &[], &["json", "show-keys"])?;
    if !parsed.positionals.is_empty() {
        return Err(usage_error(None));
    }
    if parsed.has("show-keys") {
        console_error!("Keys are shown once; use: teamrouter client rotate <name>");
        return Err(Error::exit(2));
    }
    let config = load_or_create_config().await?;
    let entries = usable_configured_clients(&config["proxy"]["clientKeys"]);
    if entries.is_empty() {
        if parsed.has("json") {
            console_log!("[]");
            return Ok(());
        }
        // Said apart when there are entries but none usable: whoever sees them in the file would else look in the
        // wrong place.
        let present = config["proxy"]["clientKeys"].as_array().map_or(0, Vec::len);
        if present > 0 {
            let noun = if present == 1 { "entry" } else { "entries" };
            console_log!("No usable client keys configured ({present} malformed {noun} ignored).");
        } else {
            console_log!("No client keys configured.");
        }
        return Ok(());
    }
    let status = read_status(&config).await;
    let api_key = config["proxy"].get("apiKey");
    let rows: Vec<Row> = entries.iter().map(|entry| client_row(entry, status.as_ref(), api_key)).collect();
    if parsed.has("json") {
        let data = Value::Array(rows.into_iter().map(|row| row.data).collect());
        console_log!("{}", js::stringify_indent(&data, 2));
        return Ok(());
    }
    print_table(&rows.iter().map(|row| row.display.clone()).collect::<Vec<_>>());
    console_log!("Spend resets at server restart unless proxy.usageHistory is on.");
    Ok(())
}

/// What a mutation under the lock refused, or found out.
#[derive(Default)]
struct Mutation {
    refused: Option<String>,
    reload_key: Option<String>,
}

/// Change the config under its lock; a refusal of `change` leaves the file alone and ends as a usage error.
async fn mutate(change: impl FnOnce(&mut Value, &mut Mutation) -> Result<()>) -> Result<(Value, Option<String>)> {
    let mut mutation = Mutation::default();
    let saved = atomic_config_update(|disk, _| change(disk, &mut mutation)).await;
    match (saved, mutation.refused) {
        (_, Some(message)) => Err(usage_error(Some(&message))),
        (saved, None) => Ok((saved?, mutation.reload_key)),
    }
}

impl Mutation {
    fn refuse(&mut self, message: impl Into<String>) -> Result<()> {
        let message = message.into();
        let err = Error::new(message.clone());
        self.refused = Some(message);
        Err(err)
    }
}

/// `x.proxy.clientKeys` when it is a list.
fn client_key_list(disk: &Value) -> Vec<Value> {
    disk["proxy"]["clientKeys"].as_array().cloned().unwrap_or_default()
}

fn set_client_keys(disk: &mut Value, entries: Vec<Value>) -> Result<()> {
    let Some(proxy) = disk.get_mut("proxy").and_then(Value::as_object_mut) else {
        return Err(Error::type_error("Cannot create property 'clientKeys' on a proxy setting that is not an object"));
    };
    proxy.insert("clientKeys".into(), Value::Array(entries));
    Ok(())
}

/// A key no entry and not the shared key holds yet.
fn new_key(entries: &[Value], api_key: &Value) -> String {
    let existing: HashSet<&str> = entries.iter().filter_map(|e| e["key"].as_str()).collect();
    loop {
        let key = format!("tc-{}", base64url(random_bytes(32)));
        if !existing.contains(key.as_str()) && api_key.as_str() != Some(key.as_str()) {
            return key;
        }
    }
}

async fn add(argv: &[String], notify: &NotifyFn) -> Result<()> {
    let parsed = parse_args(argv, &["scope", "weekly-usd", "note"], &[])?;
    let [name] = parsed.positionals.as_slice() else { return Err(usage_error(None)) };
    let Some(name) = normalize_client_name(name) else {
        return Err(usage_error(Some("Expected a valid client name without control characters.")));
    };
    let edits = parse_edits(&parsed, false)?;
    let shown = sanitize_text(&name);
    let mut key = String::new();
    let (config, reload_key) = mutate(|disk, mutation| {
        if !js::truthy(&disk["proxy"]) {
            let Some(root) = disk.as_object_mut() else { return Err(Error::type_error("the config is not an object")) };
            root.insert("proxy".into(), json!({}));
        }
        mutation.reload_key = reload_credential(disk);
        let mut entries = client_key_list(disk);
        if entries.iter().any(|e| e["name"].as_str().and_then(normalize_client_name).as_deref() == Some(&name)) {
            return mutation.refuse(format!("Client \"{shown}\" already exists."));
        }
        key = new_key(&entries, &disk["proxy"]["apiKey"]);
        let mut entry = Map::new();
        entry.insert("name".into(), name.clone().into());
        entry.insert("key".into(), key.clone().into());
        entry.insert("scope".into(), edits.scope.as_deref().unwrap_or("inference").into());
        if let Some(weekly) = edits.weekly_usd {
            entry.insert("weeklyUsd".into(), js::value::number(weekly));
        }
        if let Some(note) = &edits.note {
            entry.insert("note".into(), note.clone().into());
        }
        entry.insert("createdAt".into(), date::iso_string(now_ms()).into());
        entries.push(Value::Object(entry));
        set_client_keys(disk, entries)
    })
    .await?;
    console_log!("Added client \"{shown}\".");
    console_log!("Key (shown once): {key}");
    notify_client_mutation(config, reload_key, notify, false).await
}

async fn rotate(argv: &[String], notify: &NotifyFn) -> Result<()> {
    let parsed = parse_args(argv, &[], &[])?;
    let [name] = parsed.positionals.as_slice() else { return Err(usage_error(None)) };
    let Some(name) = configured_client_name(name) else {
        return Err(usage_error(Some("Expected a non-empty client name.")));
    };
    let shown = sanitize_text(&name);
    let mut key = String::new();
    let (config, reload_key) = mutate(|disk, mutation| {
        mutation.reload_key = reload_credential(disk);
        let mut entries = client_key_list(disk);
        let at = match find_one(&entries, &name) {
            Ok(at) => at,
            Err(why) => return mutation.refuse(why),
        };
        let api_key = disk["proxy"]["apiKey"].clone();
        let old = entries.get(at).and_then(|e| e["key"].as_str()).filter(|k| !k.is_empty()).map(str::to_string);
        if let Some(old) = &old {
            if api_key.as_str() == Some(old) {
                return mutation.refuse(format!(
                    "Client \"{shown}\" uses proxy.apiKey; rotating it would leave that shared key valid and unattributed. Rotate or remove proxy.apiKey first."
                ));
            }
            let holder = entries.iter().enumerate().find(|(i, other)| *i != at && other["key"].as_str() == Some(old));
            if let Some((_, holder)) = holder {
                let holder = sanitize_text(
                    &holder["name"].as_str().and_then(configured_client_name).unwrap_or_else(|| "null".into()),
                );
                return mutation.refuse(format!(
                    "Client \"{shown}\" shares its key with \"{holder}\"; that key would remain valid. Remove both, or rotate the other entry first."
                ));
            }
        }
        key = new_key(&entries, &api_key);
        if let Some(found) = entries.get_mut(at).and_then(Value::as_object_mut) {
            found.insert("key".into(), key.clone().into());
            found.insert("rotatedAt".into(), date::iso_string(now_ms()).into());
        }
        set_client_keys(disk, entries)
    })
    .await?;
    console_log!("Rotated client \"{shown}\".");
    console_log!("Key (shown once): {key}");
    notify_client_mutation(config, reload_key, notify, true).await
}

async fn set(argv: &[String], notify: &NotifyFn) -> Result<()> {
    let parsed = parse_args(argv, &["scope", "weekly-usd", "note"], &["no-limit", "no-note"])?;
    let [name] = parsed.positionals.as_slice() else { return Err(usage_error(None)) };
    let Some(name) = configured_client_name(name) else {
        return Err(usage_error(Some("Expected a non-empty client name.")));
    };
    let edits = parse_edits(&parsed, true)?;
    let (config, reload_key) = mutate(|disk, mutation| {
        mutation.reload_key = reload_credential(disk);
        let mut entries = client_key_list(disk);
        let at = match find_one(&entries, &name) {
            Ok(at) => at,
            Err(why) => return mutation.refuse(why),
        };
        if let Some(entry) = entries.get_mut(at).and_then(Value::as_object_mut) {
            if let Some(scope) = &edits.scope {
                entry.insert("scope".into(), scope.clone().into());
            }
            if parsed.has("no-limit") {
                entry.shift_remove("weeklyUsd");
            } else if let Some(weekly) = edits.weekly_usd {
                entry.insert("weeklyUsd".into(), js::value::number(weekly));
            }
            if parsed.has("no-note") {
                entry.shift_remove("note");
            } else if let Some(note) = &edits.note {
                entry.insert("note".into(), note.clone().into());
            }
        }
        set_client_keys(disk, entries)
    })
    .await?;
    console_log!("Updated client \"{}\".", sanitize_text(&name));
    notify_client_mutation(config, reload_key, notify, false).await
}

async fn remove(argv: &[String], notify: &NotifyFn) -> Result<()> {
    let parsed = parse_args(argv, &[], &[])?;
    let [name] = parsed.positionals.as_slice() else { return Err(usage_error(None)) };
    let Some(name) = configured_client_name(name) else {
        return Err(usage_error(Some("Expected a non-empty client name.")));
    };
    let shown = sanitize_text(&name);
    let mut removed = 0;
    let (config, reload_key) = mutate(|disk, mutation| {
        mutation.reload_key = reload_credential(disk);
        let named = |e: &Value| e["name"].as_str().and_then(configured_client_name);
        let (matches, survivors): (Vec<Value>, Vec<Value>) =
            client_key_list(disk).into_iter().partition(|e| named(e).as_deref() == Some(&name));
        if matches.is_empty() {
            return mutation.refuse(format!("Unknown client \"{shown}\"."));
        }
        let api_key = disk["proxy"].get("apiKey");
        if matches.iter().any(|e| strict_equal(e.get("key"), api_key)) {
            return mutation.refuse(format!(
                "Client \"{shown}\" uses proxy.apiKey; that key would remain valid and become unattributed. Rotate or remove proxy.apiKey first."
            ));
        }
        // A key shared with another entry survives the removal too: reporting a revocation would be untrue.
        let shared = matches.iter().find(|e| survivors.iter().any(|o| strict_equal(o.get("key"), e.get("key"))));
        if let Some(shared) = shared {
            let holder = survivors.iter().find(|o| strict_equal(o.get("key"), shared.get("key")));
            let holder = sanitize_text(&holder.and_then(named).unwrap_or_else(|| "null".into()));
            return mutation.refuse(format!(
                "Client \"{shown}\" shares its key with \"{holder}\"; that key would remain valid. Remove both, or rotate this client's key first."
            ));
        }
        // No key at all reads as open access: revoking the last credential must not hand the pool to every caller.
        if !js::truthy(&disk["proxy"]["apiKey"])
            && usable_configured_clients(&Value::Array(survivors.clone())).is_empty()
        {
            return mutation.refuse(
                "Refusing to remove the last client key: proxy.apiKey is unset, so the proxy would accept every caller without a key. Set proxy.apiKey first, or add another client key.",
            );
        }
        removed = matches.len();
        set_client_keys(disk, survivors)
    })
    .await?;
    let noun = if removed == 1 { "key" } else { "keys" };
    console_log!("Removed {removed} {noun} for client \"{shown}\".");
    notify_client_mutation(config, reload_key, notify, false).await
}

/// `a === b` of two config values, either of which may be missing.
fn strict_equal(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Object(_) | Value::Array(_)), _) => false,
        (Some(a), Some(b)) => js::value::deep_equal(a, b),
        _ => false,
    }
}

struct Args {
    options: Vec<(String, Option<String>)>,
    positionals: Vec<String>,
}

impl Args {
    fn has(&self, flag: &str) -> bool {
        self.options.iter().any(|(name, _)| name == flag)
    }

    fn value(&self, flag: &str) -> Option<&str> {
        self.options.iter().find(|(name, _)| name == flag).and_then(|(_, value)| value.as_deref())
    }
}

/// The flags one subcommand accepts. An unknown flag, a missing value or a repeated one is a usage error.
fn parse_args(argv: &[String], values: &[&str], booleans: &[&str]) -> Result<Args> {
    let mut args = Args { options: Vec::new(), positionals: Vec::new() };
    let mut rest = argv.iter();
    while let Some(arg) = rest.next() {
        let Some(body) = arg.strip_prefix("--") else {
            args.positionals.push(arg.clone());
            continue;
        };
        let (flag, inline) = match body.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (body, None),
        };
        if args.has(flag) {
            return Err(usage_error(Some(&format!("--{flag} was given more than once."))));
        }
        if booleans.contains(&flag) {
            if inline.is_some() {
                return Err(usage_error(Some(&format!("--{flag} takes no value."))));
            }
            args.options.push((flag.to_string(), None));
            continue;
        }
        if !values.contains(&flag) {
            return Err(usage_error(Some(&format!("Unknown option --{flag}."))));
        }
        let Some(value) = inline.or_else(|| rest.next().cloned()) else {
            return Err(usage_error(Some(&format!("--{flag} needs a value."))));
        };
        args.options.push((flag.to_string(), Some(value)));
    }
    Ok(args)
}

#[derive(Default)]
struct Edits {
    scope: Option<String>,
    weekly_usd: Option<f64>,
    note: Option<String>,
}

/// Validate the edits every mutation shares.
fn parse_edits(args: &Args, require_one: bool) -> Result<Edits> {
    if args.has("weekly-usd") && args.has("no-limit") {
        return Err(usage_error(Some("Choose one of --weekly-usd and --no-limit.")));
    }
    if args.has("note") && args.has("no-note") {
        return Err(usage_error(Some("Choose one of --note and --no-note.")));
    }
    if require_one && !["scope", "weekly-usd", "no-limit", "note", "no-note"].iter().any(|flag| args.has(flag)) {
        return Err(usage_error(Some(
            "Nothing to change: pass --scope, --weekly-usd, --no-limit, --note or --no-note.",
        )));
    }
    let mut edits = Edits::default();
    if let Some(scope) = args.value("scope") {
        if scope != "full" && scope != "inference" {
            return Err(usage_error(Some("--scope takes full or inference.")));
        }
        edits.scope = Some(scope.to_string());
    }
    if let Some(raw) = args.value("weekly-usd") {
        let Some(weekly) = parse_weekly_usd(raw) else {
            return Err(usage_error(Some(
                "--weekly-usd takes a number from 0.01 to 9000000000 with at most 2 decimals.",
            )));
        };
        edits.weekly_usd = Some(weekly);
    }
    if let Some(raw) = args.value("note") {
        if raw.chars().count() > MAX_NOTE_CHARS || raw.chars().any(char::is_control) {
            return Err(usage_error(Some("--note takes at most 120 characters without control characters.")));
        }
        edits.note = Some(raw.to_string());
    }
    Ok(edits)
}

fn parse_weekly_usd(raw: &str) -> Option<f64> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (whole, cents) = raw.split_once('.').map_or((raw, None), |(w, c)| (w, Some(c)));
    if !digits(whole) || (whole.len() > 1 && whole.starts_with('0')) {
        return None;
    }
    if cents.is_some_and(|c| !digits(c) || c.len() > 2) {
        return None;
    }
    let value = js::parse_number(raw);
    (0.01..=MAX_WEEKLY_USD).contains(&value).then_some(value)
}

/// The single entry a name names: more than one is as ambiguous as none.
fn find_one(entries: &[Value], name: &str) -> std::result::Result<usize, String> {
    let matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e["name"].as_str().and_then(configured_client_name).as_deref() == Some(name))
        .map(|(i, _)| i)
        .collect();
    let shown = sanitize_text(name);
    match matches.as_slice() {
        [at] => Ok(*at),
        [] => Err(format!("Unknown client \"{shown}\".")),
        many => Err(format!(
            "Client \"{shown}\" is ambiguous: {} entries share that name; remove the duplicates first.",
            many.len()
        )),
    }
}

struct Row {
    /// What `--json` prints.
    data: Value,
    /// The cells of the table.
    display: [String; 7],
}

/// One list row.
fn client_row(entry: &Value, status: Option<&Value>, api_key: Option<&Value>) -> Row {
    let name = entry["name"].as_str().unwrap_or_default();
    let key = entry["key"].as_str().unwrap_or_default();
    let full = entry.get("scope").is_none_or(|s| s == "full");
    let scope = if full { "full" } else { "inference" };
    // Micro-dollars there, dollars in the table and the JSON.
    let limit = weekly_limit_for(entry);
    let dollars = match limit {
        Some(WeeklyLimit::Micro(micro)) => Some(micro / 1_000_000.0),
        _ => None,
    };
    let status = status.filter(|s| !s.is_null());
    let limit_info =
        status.and_then(|s| s["clientLimits"].as_array()).and_then(|rows| rows.iter().find(|row| row["name"] == name));
    let refused = limit == Some(WeeklyLimit::Invalid) && limit_info.is_some_and(|row| row["invalid"] == true);
    let spent = limit_info.filter(|_| limit.is_some() && !refused).and_then(|row| row["spentUsd"].as_f64());
    let last_used = status.and_then(|s| s["clients"][name]["lastUsed"].as_str());
    let created_at = entry["createdAt"].as_str().filter(|s| !s.is_empty());
    let note = entry["note"].as_str();
    let shared = api_key.and_then(Value::as_str) == Some(key);

    let money = |usd: f64| format!("${}", js::to_fixed(usd, 2));
    let weekly_cell = match limit {
        None => "—".into(),
        Some(WeeklyLimit::Invalid) => "invalid".into(),
        Some(WeeklyLimit::Micro(micro)) => money(micro / 1_000_000.0),
    };
    let spend_cell = match spent {
        _ if limit.is_none() => "—".into(),
        _ if status.is_none() => "?".into(),
        _ if refused => "refused".into(),
        None => "?".into(),
        Some(spent) => money(spent),
    };
    let last_cell = if status.is_none() { "?".into() } else { last_used.map_or_else(|| "—".into(), sanitize_text) };
    let masked = mask_client_key(key);
    let data = json!({
        "name": name,
        "keyMasked": masked,
        "scope": scope,
        "weeklyUsd": dollars.map(js::value::number),
        "spentUsd": spent.map(js::value::number),
        "lastUsed": last_used,
        "createdAt": created_at,
        "note": note,
        "sharedApiKey": shared,
        "limitRefused": refused,
    });
    let key_cell = if shared { format!("{masked}  (shared apiKey)") } else { masked };
    let created_cell = created_at.map_or_else(|| "—".into(), sanitize_text);
    Row {
        data,
        display: [sanitize_text(name), key_cell, scope.into(), weekly_cell, spend_cell, last_cell, created_cell],
    }
}

fn print_table(rows: &[[String; 7]]) {
    let headers = ["NAME", "KEY", "SCOPE", "WEEKLY_USD", "SPENT_THIS_WEEK", "LAST_USED", "CREATED"];
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(i, header)| {
            rows.iter().filter_map(|row| row.get(i)).map(|cell| utf16_len(cell)).fold(header.len(), usize::max)
        })
        .collect();
    let line = |cells: &[&str]| {
        let padded: Vec<String> = cells.iter().zip(&widths).map(|(cell, width)| pad_end(cell, *width, ' ')).collect();
        console_log!("  {}", js::string::trim_end(&padded.join("  ")));
    };
    line(&headers);
    for row in rows {
        line(&row.each_ref().map(String::as_str));
    }
}

/// One status read with the credential that may reach the control plane, the one a reload uses. Without a full-scope
/// key the request goes without one, which a server that trusts loopback accepts. `None` when nothing answers.
async fn read_status(config: &Value) -> Option<Value> {
    let port = &config["proxy"]["port"];
    if !js::truthy(port) {
        return None;
    }
    let api_key = reload_credential(config).unwrap_or_default();
    let base = format!("http://localhost:{}", js::string_of(port));
    let options = FetchOptions::default().with_header("x-api-key", api_key).with_timeout(STATUS_TIMEOUT_MS);
    let response = control_fetch(&base, "/status", options).await.ok()?;
    if !response.ok() {
        let _ = response.text().await;
        return None;
    }
    js::parse(&response.text().await.ok()?).ok()
}

/// The entries of `proxy.clientKeys` that have a name and a key, their names trimmed.
fn usable_configured_clients(entries: &Value) -> Vec<Value> {
    entries
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry["name"].as_str().and_then(configured_client_name)?;
            entry["key"].as_str().filter(|key| !key.is_empty())?;
            let mut usable = entry.clone();
            usable.as_object_mut()?.insert("name".into(), name.into());
            Some(usable)
        })
        .collect()
}

fn configured_client_name(value: &str) -> Option<String> {
    Some(js::trim(value).to_string()).filter(|name| !name.is_empty())
}

fn normalize_client_name(value: &str) -> Option<String> {
    configured_client_name(value).filter(|name| !name.chars().any(is_control_like))
}

fn mask_client_key(key: &str) -> String {
    let len = utf16_len(key);
    if len <= 12 {
        return "*".repeat(len);
    }
    format!("{}…{}", utf16_slice(key, 0, 5), utf16_slice_from(key, len - 4))
}

/// The key to ask for a reload with. Empty when no key is configured; `None` when none may reload.
fn reload_credential(config: &Value) -> Option<String> {
    full_scope_key(&config["proxy"])
}

/// The first key of a `proxy` section that opens the control plane, judged as the running server judges it, so that a
/// value which resolves to an inference-scoped entry is never chosen. Empty when no key is configured; `None` when none
/// would do.
pub fn full_scope_key(proxy: &Value) -> Option<String> {
    if resolve_client_auth(proxy, None).ok {
        return Some(String::new());
    }
    let usable = usable_configured_clients(&proxy["clientKeys"]);
    std::iter::once(&proxy["apiKey"])
        .chain(usable.iter().map(|entry| &entry["key"]))
        .filter_map(Value::as_str)
        .filter(|key| !key.is_empty())
        .find(|key| {
            let auth = resolve_client_auth(proxy, Some(key));
            auth.ok && !auth.inference_only
        })
        .map(str::to_string)
}

async fn notify_client_mutation(
    config: Value,
    reload_key: Option<String>,
    notify: &NotifyFn,
    rotated: bool,
) -> Result<()> {
    let keyless = reload_key.is_none();
    // With no full key the request goes without one: a server that trusts loopback takes it as the operator's.
    let options = NotifyOptions { strict: true, api_key: reload_key.unwrap_or_default() };
    let Err(err) = notify(config, options).await else { return Ok(()) };
    // Only a 401 or 403 is about the missing key; anything else is reported as what it is.
    let why = if keyless && matches!(err.status, Some(401 | 403)) {
        format!(
            "the server refused a keyless reload ({}): no configured key may reach the control plane (proxy.apiKey is unset or itself a client key scoped to inference, and every client key is scoped to inference). Restart the server, or add a full-scope key",
            err.message
        )
    } else {
        err.message.clone()
    };
    console_error!("Client configuration was saved, but the running server was not reloaded: {why}");
    let old = if rotated { "; the old key stays accepted until then" } else { "" };
    console_error!("The running server still uses the old keys and settings until a reload or restart succeeds{old}.");
    Err(Error::exit(1))
}

fn usage_error(message: Option<&str>) -> Error {
    if let Some(message) = message {
        console_error!("{message}");
    }
    console_error!("{CLIENT_USAGE}");
    Error::exit(2)
}

#[cfg(test)]
mod tests;
