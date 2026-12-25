//! The management tools served at `/teamclaude/mcp`, and the `proxy.mcp` gate in front of them (`src/mcp-tools.js`).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Map, Value, json};

use crate::account_manager::{AccountManager, distribution_mode};
use crate::account_pairing::{config_index_for, mark_account_removed};
use crate::account_routing::{describe_routing, mask_routing_url, parse_routing_url, routing_to_url};
use crate::claude_resets::run_detached;
use crate::clock;
use crate::config::{Live, LiveConfig, atomic_config_update};
use crate::config_ops::{
    CONFIG_OP_ERROR, DISTRIBUTE_MODES, QUOTA_BUCKETS, remove_route, set_blocked_models, set_bucket_thresholds,
    set_default_client_mode, set_distribution, set_probe_seconds, set_threshold, set_warmup_schedule,
    set_warmup_seconds, upsert_route,
};
use crate::error::{Error, Result};
use crate::js::{self, truthy};
use crate::mcp::{INVALID_PARAMS, McpError, McpServer, ToolError, ToolSet, serve_mcp};
use crate::model::WEEKLY_BUCKET_KEYS;
use crate::safe_text::sanitize_text;
use crate::server::{Hooks, matching};
use crate::transport::{Request, Response};
use crate::updater::ORIGINAL_VERSION;
use crate::upstream_fetch::upstream_pool_status;
use crate::upstream_proxy::{is_self_proxy, local_listener};
use crate::{console_error, console_log};

/// What the tools work on.
#[derive(Clone)]
pub struct ToolContext {
    pub manager: Rc<AccountManager>,
    pub config: LiveConfig,
    pub hooks: Rc<Hooks>,
    /// The client key that authenticated the call.
    pub client: Option<String>,
}

/// The `name` of the error of a tool that ran and could not do what was asked. Its message reaches the caller, as that
/// of a `ConfigOpError` does; any other error is reported without its text.
const TOOL_FAILURE: &str = "ToolFailure";

fn failure(message: impl Into<String>) -> Error {
    Error::new(message).with_name(TOOL_FAILURE)
}

const INSTRUCTIONS: &str = "Manages a running TeamRouter proxy: the fleet of upstream accounts it rotates across, their quota, and the settings that steer rotation. Read get_status before changing anything that names an account.";

/// How much of the endpoint is served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Read,
    Full,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Full => "full",
        }
    }
}

/// What `proxy.mcp` allows. Anything but the two exact spellings is off, so that a typo cannot widen access.
pub fn mcp_mode(proxy_config: &Value) -> Option<Mode> {
    match proxy_config["mcp"].as_str() {
        Some("read") => Some(Mode::Read),
        Some("full") => Some(Mode::Full),
        _ => None,
    }
}

/// The mode of one caller. A client key never gets more than reading: those keys are handed to the machines and people
/// that use the fleet, while the write tools can delete credentials and refuse service to everyone.
pub fn mode_for(mode: Mode, client: Option<&str>) -> Mode {
    if client.is_some_and(|c| !c.is_empty()) { Mode::Read } else { mode }
}

/// One tool as it is described.
struct Tool {
    name: &'static str,
    title: &'static str,
    description: String,
    properties: Value,
    required: &'static [&'static str],
    write: bool,
}

fn tool(name: &'static str, title: &'static str, description: impl Into<String>) -> Tool {
    Tool { name, title, description: description.into(), properties: json!({}), required: &[], write: false }
}

impl Tool {
    fn args(mut self, properties: Value, required: &'static [&'static str]) -> Self {
        (self.properties, self.required) = (properties, required);
        self
    }

    fn writes(mut self) -> Self {
        self.write = true;
        self
    }

    fn describe(&self) -> Value {
        let mut schema = Map::new();
        schema.insert("type".into(), "object".into());
        schema.insert("properties".into(), self.properties.clone());
        if !self.required.is_empty() {
            schema.insert("required".into(), json!(self.required));
        }
        schema.insert("additionalProperties".into(), false.into());
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": schema,
            // No destructiveHint: true is its default, and false would promise updates that only add.
            "annotations": {"readOnlyHint": !self.write},
        })
    }

    /// Why `args` do not fit, a key that is not declared included: a misspelt argument is an error, not ignored.
    fn argument_problem(&self, args: &Value) -> Option<String> {
        let (name, properties) = (self.name, self.properties.as_object()?);
        let args = args.as_object()?;
        if let Some(unknown) = args.keys().find(|key| !properties.contains_key(*key)) {
            return Some(format!("{name} takes no argument \"{unknown}\""));
        }
        if let Some(missing) = self.required.iter().find(|key| !args.contains_key(**key)) {
            return Some(format!("{name} needs \"{missing}\""));
        }
        for (key, spec) in properties {
            let Some(value) = args.get(key) else { continue };
            let kind = spec["type"].as_str().unwrap_or("");
            let fits = match kind {
                "integer" => value.as_f64().is_some_and(js::is_integer),
                "array" => value.as_array().is_some_and(|list| list.iter().all(Value::is_string)),
                "object" => value.is_object(),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                _ => value.is_string(),
            };
            if !fits {
                let wanted = if kind == "array" { "a list of strings".into() } else { format!("of type {kind}") };
                return Some(format!("\"{key}\" must be {wanted}"));
            }
            if let Some(allowed) = spec["enum"].as_array().filter(|allowed| !allowed.contains(value)) {
                let allowed: Vec<String> = allowed.iter().map(js::string_of).collect();
                return Some(format!("\"{key}\" must be one of: {}", allowed.join(", ")));
            }
        }
        None
    }
}

/// The arguments that name an account, with those of the tool itself after them.
fn account_args(more: Value) -> Value {
    let mut args = json!({
        "account": {"type": "string", "description": "The account's display name or email, as get_status lists it"},
        "org": {"type": "string", "description": "Organization name or UUID, to pick one of several accounts sharing an email"},
    });
    if let (Some(args), Value::Object(more)) = (args.as_object_mut(), more) {
        args.extend(more);
    }
    args
}

fn read_tools() -> Vec<Tool> {
    vec![
        tool(
            "get_status",
            "Fleet status",
            "The running proxy at a glance: server version and uptime, the account in use, and for every account its priority, whether it is disabled, whether rotation can use it right now (and why not), its session count, its known quota windows, and for an API-key account with a credit setting the prepaid credit left this cycle (source \"admin\" is the organization's cost report, \"local\" an estimate from replies through this proxy).",
        ),
        tool(
            "get_quota",
            "Fleet quota",
            "Per-account quota utilization and reset times, with tier-weighted fleet aggregates, and the prepaid credit of any API-key account with a credit setting. Reads what the proxy has already observed; it never calls upstream.",
        ),
        tool(
            "get_settings",
            "Rotation settings",
            "The settings that steer rotation: switch threshold (a 0-1 ratio, or a per-bucket table), session distribution mode, quota probe and keep-warm intervals, the keep-warm schedule, the model routes, the blocked-model patterns, the default client mode, and the MCP access mode.",
        ),
    ]
}

/// Listed only while `localAI` is on. It runs on the operator's own machine as `/v1/messages` does, so a client key may
/// call it; it changes no setting, so it does not wait among the writes, whose turn is far shorter than an image takes.
fn local_tools() -> Vec<Tool> {
    let properties = json!({
        "prompt": {"type": "string", "description": "What to draw"},
        "size": {"type": "string", "description": "WIDTHxHEIGHT in pixels, e.g. 1024x1024 (the model's default when absent)"},
        "n": {"type": "integer", "description": "How many images, 1 to 4 (default 1)"},
        "seed": {"type": "integer", "description": "Random seed, for a repeatable result"},
        "steps": {"type": "integer", "description": "Denoising steps, 1 to 200 (the model's default when absent)"},
        "negative_prompt": {"type": "string", "description": "What to keep out of the image"},
    });
    vec![
        tool(
            "generate_image",
            "Generate an image (local AI)",
            "Generate images on this machine with the local AI image model (localAI.imageModel). Returns the images, and the paths they were saved to under localAI.outputDir. The first request after the model was unloaded waits for it to load, which can take minutes.",
        )
        .args(properties, &["prompt"]),
    ]
}

fn write_tools() -> Vec<Tool> {
    let modes: Vec<&str> = DISTRIBUTE_MODES.iter().map(|m| m.name).collect();
    let said: Vec<String> = DISTRIBUTE_MODES.iter().map(|m| format!("{}: {}", m.name, m.said)).collect();
    let mut buckets = vec!["default"];
    buckets.extend(QUOTA_BUCKETS);
    let tools = vec![
        tool(
            "switch_account",
            "Switch account",
            "Make one account the preferred one for new requests, as the TUI's switch key does. The choice is not outranked by priority while the account is available; rotation leaves it once it cannot serve, and the answer says whether traffic will follow.",
        )
        .args(account_args(json!({})), &["account"]),
        tool(
            "reload_config",
            "Reload config",
            "Re-read the config file and apply it to the running server without a restart: accounts added, removed or edited on disk, client keys, routes, thresholds and the other settings. Returns how many accounts were added and how many were removed.",
        ),
        tool(
            "probe_quota",
            "Probe quota",
            "Refresh every account's quota from the usage endpoint now, as the TUI's probe key does. Spends no quota; takes a few seconds.",
        ),
        tool(
            "set_account_enabled",
            "Enable or disable an account",
            "Take an account out of rotation, or put it back (which also clears a stuck error state). Saved to the config file.",
        )
        .args(account_args(json!({"enabled": {"type": "boolean"}})), &["account", "enabled"]),
        tool(
            "set_account_cordoned",
            "Cordon an account or put it back",
            "Cordon an account: no new conversation goes to it, while the ones already on it stay until they finish; get_status says how many are left (cordonRemaining). cordoned false puts it back. Saved to the config file.",
        )
        .args(account_args(json!({"cordoned": {"type": "boolean"}})), &["account", "cordoned"]),
        tool(
            "release_account_pins",
            "Release the conversations pinned to an account",
            "Delete the pins on an account, leaving it in service: each conversation is placed again on its next request by the normal ranking. Not saved: pins live in the running server. A session pin or TC_ACCT pin is left alone.",
        )
        .args(account_args(json!({})), &["account"]),
        tool(
            "set_account_priority",
            "Set account priority",
            "Set an account's rotation priority: lower is preferred, default 0, negative allowed. Saved to the config file.",
        )
        .args(account_args(json!({"priority": {"type": "integer"}})), &["account", "priority"]),
        tool(
            "set_account_routing",
            "Set or clear account routing",
            "Pin one account's egress to its own proxy: EVERY connection for it (completions, token refresh, profile and quota) tunnels through, no other account is touched, and the account bypasses the fleet upstream proxy and sx. URL schemes: http (CONNECT), socks4, socks4a, socks5, socks5h (a/h resolve hostnames at the proxy), optional user:pass@ auth — e.g. socks5h://alice:s3cret@proxy.example.com:1080. An empty value (or \"none\"/\"off\") clears it back to the fleet egress. Saved to the config file.", // gitleaks:allow
        )
        .args(
            account_args(json!({"routing": {
                "type": "string",
                "description": "The proxy URL, or an empty value / \"none\" / \"off\" to clear",
            }})),
            &["account", "routing"],
        ),
        tool(
            "remove_account",
            "Remove account",
            "Remove an account from the fleet and from the config file, credentials included. There is no undo; disable it instead when in doubt.",
        )
        .args(account_args(json!({})), &["account"]),
        tool(
            "set_threshold",
            "Set switch threshold",
            "The utilization (1-100 percent) at which rotation leaves an account. Give `percent` for one number governing every quota bucket, or `buckets` with a percentage per bucket (null drops that bucket's override); the bucket names are those get_settings shows under switchThreshold. Saved and applied live.",
        )
        .args(
            json!({
                "percent": {"type": "number"},
                "buckets": {
                    "type": "object",
                    "description": "e.g. {\"unified7d\": 90, \"unified5h\": null}",
                    // Said here so that a model picks a valid bucket without a refusal first.
                    "propertyNames": {"enum": buckets},
                    "additionalProperties": {"type": ["number", "null"]},
                },
            }),
            &[],
        ),
        tool(
            "set_distribution",
            "Set session distribution",
            format!(
                "How new sessions are spread across equal-priority accounts. {} Saved and applied live.",
                said.join(" ")
            ),
        )
        .args(json!({"mode": {"type": "string", "enum": modes}}), &["mode"]),
        tool(
            "set_probe_interval",
            "Set quota probe interval",
            "How often idle accounts' quota is refreshed from the usage endpoint, in seconds; 0 turns the probe off. Spends no quota. Saved and applied live.",
        )
        .args(json!({"seconds": {"type": "integer"}}), &["seconds"]),
        tool(
            "set_warmup",
            "Set keep-warm",
            "Keep idle accounts' five-hour windows running by sending each a minimal request, which spends a little quota. Either `seconds` for an interval (0 turns it off), or a schedule: `mode` \"reset\" for a daily target or \"rolling\" for a five-hour cadence, with `time` (HH:MM) and `timezone` (IANA name). Saved and applied live.",
        )
        .args(
            json!({
                "seconds": {"type": "integer"},
                "mode": {"type": "string", "enum": ["reset", "rolling"]},
                "time": {"type": "string"},
                "timezone": {"type": "string"},
            }),
            &[],
        ),
        tool(
            "set_route",
            "Add or replace a route",
            "Pin model ids matching the globs in `match` to the accounts in `accounts` (names, or indexes written as strings; omit to route to every account). Replaces a route already holding the name. `bucket` overrides the quota bucket the route is judged by; `color` tints its TUI marker. Saved and applied live.",
        )
        .args(
            json!({
                "name": {"type": "string"},
                "match": {"type": "array", "items": {"type": "string"}, "description": "Model id globs, e.g. [\"claude-opus-*\"]"},
                "accounts": {"type": "array", "items": {"type": "string"}, "description": "Account names, or indexes as strings, e.g. [\"0\", \"work@example.com\"]"},
                "bucket": {"type": "string", "enum": WEEKLY_BUCKET_KEYS},
                "color": {"type": "string"},
            }),
            &["name", "match"],
        ),
        tool("remove_route", "Remove a route", "Delete a route by name. Saved and applied live.")
            .args(json!({"name": {"type": "string"}}), &["name"]),
        tool(
            "set_blocked_models",
            "Set blocked models",
            "Replace the list of model-id globs the proxy refuses outright. Saved and applied live.",
        )
        .args(json!({"patterns": {"type": "array", "items": {"type": "string"}}}), &["patterns"]),
        tool(
            "set_client_mode",
            "Set default client mode",
            "How `teamrouter run` and `teamrouter env` point Claude Code at the proxy by default: \"mitm\" (an HTTPS forward proxy with a local CA, which also catches hardcoded endpoints) or \"base-url\" (ANTHROPIC_BASE_URL only). Read by the next run; the server itself is unaffected.",
        )
        .args(json!({"mode": {"type": "string", "enum": ["mitm", "base-url"]}}), &["mode"]),
    ];
    tools.into_iter().map(Tool::writes).collect()
}

// ── What the tools do ────────────────────────────────────────

/// The keys of `source` that are there.
fn pick(source: &Value, keys: &[&str]) -> Value {
    keys.iter().filter_map(|key| Some(((*key).to_string(), source.get(key)?.clone()))).collect::<Map<_, _>>().into()
}

/// `value` unless it is falsy, then `fallback`.
fn or(value: &Value, fallback: Value) -> Value {
    if truthy(value) { value.clone() } else { fallback }
}

/// The fleet at a glance. Built from the status and not handed over whole: that names every session, client and usage
/// dimension, carries raw upstream error text and is far too long for a model's context.
fn fleet_status(ctx: &ToolContext) -> Value {
    let manager = &ctx.manager;
    let status = manager.get_status(false);
    let extra = ctx.hooks.get_status_extra.get().map_or(Value::Null, |extra| extra());
    let mut out = Map::new();
    if truthy(&extra["server"]) {
        out.insert(
            "server".into(),
            pick(&extra["server"], &["version", "implementation", "startedAt", "uptimeSeconds", "port"]),
        );
    }
    if let Some(current) = status.get("currentAccount") {
        out.insert("currentAccount".into(), current.clone());
    }
    out.insert("sessions".into(), pick(&status["sessions"], &["active", "known", "draining", "mode"]));
    let empty = |value: &Value| match value {
        Value::Null => true,
        Value::Object(o) => o.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    let row = |(index, a): (usize, &Value)| {
        // Names as they are: they are what a caller hands back, and the match is exact.
        let mut row = Map::new();
        let mut put = |key: &str, value: Value| _ = row.insert(key.into(), value);
        put("name", a["name"].clone());
        let known = |key: &str| Some(&a[key]).filter(|v| truthy(v)).cloned();
        if let Some(org) = known("orgName") {
            put("orgName", org);
        }
        for key in ["type", "provider", "priority", "disabled"] {
            put(key, a[key].clone());
        }
        let cordoned = a["cordoned"] == true;
        put("cordoned", cordoned.into());
        if cordoned && let Some(left) = a.get("cordonRemaining") {
            put("cordonRemaining", left.clone());
        }
        put("status", a["status"].clone());
        // Its password is masked already.
        if let Some(routing) = known("routing") {
            put("routing", routing);
        }
        put("current", (index as i64 == manager.current_index.get()).into());
        if let Value::Object(eligibility) = manager.eligibility(index as i64, false).to_json() {
            for (key, value) in eligibility {
                put(&key, value);
            }
        }
        put("sessions", a["sessions"].clone());
        let quota: Map<String, Value> = a["quota"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, value)| !empty(value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !quota.is_empty() {
            put("quota", quota.into());
        }
        for key in ["credit", "rateLimitedUntil", "pausedUntil"] {
            if let Some(value) = known(key) {
                put(key, value);
            }
        }
        Value::Object(row)
    };
    out.insert("accounts".into(), status["accounts"].as_array().into_iter().flatten().enumerate().map(row).collect());
    for key in ["probe", "warm"] {
        if truthy(&extra[key]) {
            out.insert(key.into(), pick(&extra[key], &["enabled", "intervalSeconds", "running"]));
        }
    }
    out.insert("upstreamPool".into(), upstream_pool_status().to_json());
    Value::Object(out)
}

/// The settings the write tools change, one by one: the config also holds the proxy keys, the sx.org key, the egress
/// proxy and every credential, and none of those may ride along.
fn tunable_settings(config: &Value) -> Value {
    json!({
        "switchThreshold": config["switchThreshold"],
        "distribution": distribution_mode(&config["distributeSessions"]).as_str(),
        "quotaProbeSeconds": or(&config["quotaProbeSeconds"], 0.into()),
        "warmupSeconds": or(&config["warmupSeconds"], 0.into()),
        "warmupSchedule": or(&config["warmupSchedule"], Value::Null),
        "routes": or(&config["routes"], json!([])),
        "blockedModels": or(&config["blockedModels"], json!([])),
        "defaultClientMode": if config["defaultClientMode"] == "base-url" { "base-url" } else { "mitm" },
        "mcp": mcp_mode(&config["proxy"]).map(Mode::as_str),
    })
}

/// Draw images. The result is an MCP one, images included.
async fn generate_image(args: &Value, ctx: &ToolContext) -> Result<Value> {
    let local_ai = ctx.hooks.local_ai.borrow().clone();
    let Some(local_ai) = local_ai.filter(|l| l.enabled()) else {
        return Err(failure("local AI is not enabled on this proxy"));
    };
    let prompt = args["prompt"].as_str().unwrap_or("");
    if js::trim(prompt).is_empty() || js::utf16_len(prompt) > 4000 {
        return Err(failure("\"prompt\" must be 1 to 4000 characters"));
    }
    let side = |s: &str| (2..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if args["size"].as_str().is_some_and(|size| !size.split_once('x').is_some_and(|(w, h)| side(w) && side(h))) {
        return Err(failure("\"size\" must be WIDTHxHEIGHT, e.g. 1024x1024"));
    }
    let outside = |key: &str, least: f64, most: f64| args[key].as_f64().is_some_and(|n| n < least || n > most);
    if outside("n", 1.0, 4.0) {
        return Err(failure("\"n\" must be 1 to 4"));
    }
    if outside("steps", 1.0, 200.0) {
        return Err(failure("\"steps\" must be 1 to 200"));
    }
    if outside("seed", 0.0, f64::from(u32::MAX)) {
        return Err(failure("\"seed\" must be 0 to 4294967295"));
    }
    if args["negative_prompt"].as_str().is_some_and(|text| js::utf16_len(text) > 2000) {
        return Err(failure("\"negative_prompt\" must be at most 2000 characters"));
    }
    let made = local_ai.generate_image(args).await.map_err(|err| failure(err.message.clone()))?;
    let saved: Vec<String> = made.images.iter().map(|image| image.path.display().to_string()).collect();
    let mut content: Vec<Value> = made
        .images
        .iter()
        .map(|image| json!({"type": "image", "data": image.data, "mimeType": image.mime_type}))
        .collect();
    let text = format!("Generated {} image(s) with {}; saved to: {}", saved.len(), made.model, saved.join(", "));
    content.push(json!({"type": "text", "text": text}));
    Ok(json!({"content": content, "structuredContent": {"model": made.model, "saved": saved}}))
}

/// The place of the one account the arguments name. A name that fits several is refused and not resolved to the first:
/// for a removal the first is the wrong one often enough.
fn account_index_for(ctx: &ToolContext, args: &Value) -> Result<i64> {
    let account = args["account"].as_str().unwrap_or("");
    let org = args["org"].as_str().filter(|o| !o.is_empty());
    let matches = matching(&ctx.manager.list(), account, org);
    match matches.as_slice() {
        [only] => Ok(only.index()),
        [] => {
            let place = org.map_or_else(String::new, |org| format!(" in organization \"{org}\""));
            Err(failure(format!("no account \"{account}\"{place}; get_status lists the names")))
        }
        several => {
            let names: Vec<String> = several.iter().map(|a| format!("\"{}\"", a.name())).collect();
            Err(failure(format!(
                "\"{account}\" matches {} accounts — narrow it with \"org\": {}",
                several.len(),
                names.join(", ")
            )))
        }
    }
}

/// Change an account in the running fleet and in its config entry, then save, as the TUI does. `mutate` gets the
/// account's place in the fleet and, when it has one, its entry's place in the config.
async fn change_account(
    ctx: &ToolContext,
    args: &Value,
    mutate: impl FnOnce(i64, Option<usize>, &Live),
    add: (&str, Value),
) -> Result<Value> {
    let Some(persist) = ctx.hooks.persist_accounts.get() else {
        return Err(failure("this server cannot save account changes; edit the config file and reload_config instead"));
    };
    let index = account_index_for(ctx, args)?;
    let accounts = ctx.manager.list();
    let name = ctx.manager.account(index).map(|a| a.name()).unwrap_or_default();
    // Before the change, since a removal moves the list.
    let entry = config_index_for(&ctx.config.borrow()["accounts"], &accounts, index);
    mutate(index, entry, &ctx.config);
    if let Err(err) = persist().await {
        // The fleet has changed already; a plain "failed" would say that nothing happened.
        console_error!("[TeamRouter] MCP: saving an account change failed: {}", err.message);
        return Err(failure(format!(
            "{name}: changed in the running server, but the config file could not be saved; see the proxy log"
        )));
    }
    let mut out = json!({"account": name, "persisted": entry.is_some()});
    out[add.0] = add.1;
    Ok(out)
}

/// Set a field of a config entry. An explicit value even for "off": the save merges over the entry on disk, where a
/// key left out would stay as it was.
fn set_entry(config: &Live, entry: Option<usize>, key: &str, value: Value) {
    let mut config = config.borrow_mut();
    let entry = entry.and_then(|i| config.get_mut("accounts")?.get_mut(i)?.as_object_mut());
    if let Some(entry) = entry {
        entry.insert(key.into(), value);
    }
}

/// Change a setting as the CLI does: in the file, under its lock, then a reload applies it. A refusal of `apply`
/// writes nothing.
async fn change_setting(ctx: &ToolContext, apply: impl FnOnce(&mut Value) -> Result<Value>) -> Result<Value> {
    let mut outcome = Value::Null;
    atomic_config_update(|disk, _| {
        outcome = apply(disk)?;
        Ok(())
    })
    .await?;
    let reloaded = match ctx.hooks.reload.get() {
        Some(reload) => reload().await.map(|_| ()),
        None => Err(Error::new("this server has no reload hook")),
    };
    if let Err(err) = reloaded {
        console_error!("[TeamRouter] MCP: reload after a settings change failed: {}", err.message);
        return Err(failure("saved to the config file, but the reload failed; see the proxy log"));
    }
    Ok(outcome)
}

async fn set_account_routing(args: &Value, ctx: &ToolContext) -> Result<Value> {
    let given = args["routing"].as_str().unwrap_or("");
    let cleared = matches!(js::trim(given).to_lowercase().as_str(), "" | "none" | "off" | "-");
    let routing = if cleared { None } else { parse_routing_url(given).map_err(|err| failure(err.message.clone()))? };
    if let Some(routing) = &routing {
        // Through our own listener every request would come straight back in. The server drops such a value on load, so
        // it is not worth saving either.
        let listener = local_listener(&ctx.config.borrow());
        if is_self_proxy(&routing.host, routing.port, listener.as_ref()) {
            return Err(failure(format!(
                "{} is this server's own address; routing an account through it would loop back into this proxy",
                describe_routing(routing)
            )));
        }
    }
    let described = json!(routing.as_ref().map(describe_routing));
    let mutate = |index: i64, entry: Option<usize>, config: &Live| {
        set_entry(config, entry, "routing", json!(routing.as_ref().map(routing_to_url)));
        ctx.manager.set_routing(index, routing);
    };
    change_account(ctx, args, mutate, ("routing", described)).await
}

/// Run a tool whose arguments were checked.
async fn run_tool(name: &str, args: &Value, ctx: &ToolContext) -> Result<Value> {
    let manager = &ctx.manager;
    match name {
        "get_status" => Ok(fleet_status(ctx)),
        "get_quota" => {
            let mut summary = manager.get_quota_summary();
            if let (Some(summary), Some(Value::Object(extra))) =
                (summary.as_object_mut(), ctx.hooks.get_quota_extra.get().map(|extra| extra()))
            {
                summary.extend(extra);
            }
            Ok(summary)
        }
        "get_settings" => Ok(tunable_settings(&ctx.config.borrow())),
        "generate_image" => generate_image(args, ctx).await,
        "switch_account" => {
            let index = account_index_for(ctx, args)?;
            manager.set_current_account(index);
            let mut out = json!({"account": manager.account(index).map(|a| a.name())});
            if let (Some(out), Value::Object(eligibility)) =
                (out.as_object_mut(), manager.eligibility(index, true).to_json())
            {
                out.extend(eligibility);
            }
            Ok(out)
        }
        "reload_config" => {
            let Some(reload) = ctx.hooks.reload.get() else {
                return Err(failure("reload is not available on this server"));
            };
            let reloaded = reload().await?;
            Ok(json!({"added": reloaded.added, "removed": reloaded.removed}))
        }
        "probe_quota" => {
            let Some(probe) = ctx.hooks.probe_quota.get() else {
                return Err(failure("the quota probe is not available on this server"));
            };
            probe().await?;
            Ok(json!({"ok": true}))
        }
        "set_account_enabled" => {
            let enabled = args["enabled"] == true;
            let mutate = |index: i64, entry: Option<usize>, config: &Live| {
                manager.set_disabled(index, !enabled);
                set_entry(config, entry, "disabled", (!enabled).into());
            };
            change_account(ctx, args, mutate, ("enabled", enabled.into())).await
        }
        "set_account_cordoned" => {
            let cordoned = args["cordoned"] == true;
            let mutate = |index: i64, entry: Option<usize>, config: &Live| {
                manager.set_cordoned(index, cordoned);
                set_entry(config, entry, "cordoned", cordoned.into());
            };
            change_account(ctx, args, mutate, ("cordoned", cordoned.into())).await
        }
        "release_account_pins" => {
            let released = manager.release_pins(account_index_for(ctx, args)?);
            let released = released.ok_or_else(|| failure("the account is gone"))?;
            Ok(json!({
                "name": released.name,
                "released": released.released,
                "stillCurrent": released.still_current,
            }))
        }
        "set_account_priority" => {
            let priority = args["priority"].clone();
            let mutate = |index: i64, entry: Option<usize>, config: &Live| {
                if let Some(account) = manager.account(index) {
                    account.update(|a| a.priority = js::number_of(&priority));
                }
                set_entry(config, entry, "priority", priority.clone());
            };
            change_account(ctx, args, mutate, ("priority", priority.clone())).await
        }
        "set_account_routing" => set_account_routing(args, ctx).await,
        "remove_account" => {
            let mutate = |index: i64, entry: Option<usize>, config: &Live| {
                manager.remove_account(index);
                let Some(entry) = entry else { return };
                // Marked before it goes: a save adopts rows that are on disk and not in memory, and would read it back.
                let id = config.borrow()["accounts"][entry]["id"].as_str().map(str::to_string);
                mark_account_removed(config, id.as_deref());
                if let Some(accounts) = config.borrow_mut().get_mut("accounts").and_then(Value::as_array_mut) {
                    accounts.remove(entry);
                }
            };
            change_account(ctx, args, mutate, ("removed", true.into())).await
        }
        "set_threshold" => {
            let (percent, buckets) = (args.get("percent"), args.get("buckets"));
            if percent.is_some() == buckets.is_some() {
                return Err(failure("give either percent or buckets"));
            }
            let pairs = buckets.and_then(Value::as_object);
            if pairs.is_some_and(Map::is_empty) {
                return Err(failure("buckets names at least one bucket"));
            }
            change_setting(ctx, |disk| {
                if let Some(percent) = percent {
                    let dropped = set_threshold(disk, percent)?;
                    return Ok(json!({"switchThreshold": disk["switchThreshold"], "dropped": dropped}));
                }
                let pairs: Vec<(String, Value)> =
                    pairs.into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect();
                set_bucket_thresholds(disk, &pairs)?;
                Ok(json!({"switchThreshold": disk["switchThreshold"]}))
            })
            .await
        }
        "set_distribution" => {
            let mode = args["mode"].as_str().unwrap_or("");
            change_setting(ctx, |disk| {
                let changed = set_distribution(disk, mode)?;
                Ok(json!({"distribution": mode, "changed": changed}))
            })
            .await
        }
        "set_probe_interval" => {
            change_setting(ctx, |disk| {
                set_probe_seconds(disk, &args["seconds"])?;
                Ok(json!({"quotaProbeSeconds": disk["quotaProbeSeconds"]}))
            })
            .await
        }
        "set_warmup" => {
            let mode = args.get("mode");
            let scheduled = mode.is_some() || args.get("time").is_some() || args.get("timezone").is_some();
            if args.get("seconds").is_some() == scheduled {
                return Err(failure("give either seconds or a schedule (mode, time, timezone)"));
            }
            if mode.is_some() && (!truthy(&args["time"]) || !truthy(&args["timezone"])) {
                return Err(failure("a schedule needs time and timezone"));
            }
            change_setting(ctx, |disk| {
                if let Some(seconds) = args.get("seconds") {
                    set_warmup_seconds(disk, seconds)?;
                } else {
                    let mut schedule = Map::new();
                    for (key, given) in [("resetTime", "time"), ("timezone", "timezone")] {
                        if let Some(value) = args.get(given) {
                            schedule.insert(key.into(), value.clone());
                        }
                    }
                    set_warmup_schedule(disk, args["mode"].as_str().unwrap_or(""), &schedule.into())?;
                }
                Ok(json!({
                    "warmupSeconds": or(&disk["warmupSeconds"], 0.into()),
                    "warmupSchedule": or(&disk["warmupSchedule"], Value::Null),
                }))
            })
            .await
        }
        "set_route" => {
            change_setting(ctx, |disk| {
                let done = upsert_route(disk, args)?;
                Ok(json!({"route": done.route, "updated": done.updated, "unknownAccounts": done.unknown_accounts}))
            })
            .await
        }
        "remove_route" => {
            let name = args["name"].as_str().unwrap_or("");
            change_setting(ctx, |disk| {
                remove_route(disk, name)?;
                Ok(json!({"removed": name}))
            })
            .await
        }
        "set_blocked_models" => {
            change_setting(ctx, |disk| {
                set_blocked_models(disk, &args["patterns"])?;
                Ok(json!({"blockedModels": disk["blockedModels"]}))
            })
            .await
        }
        "set_client_mode" => {
            change_setting(ctx, |disk| {
                set_default_client_mode(disk, args["mode"].as_str().unwrap_or(""))?;
                Ok(json!({"defaultClientMode": disk["defaultClientMode"]}))
            })
            .await
        }
        _ => Err(Error::new(format!("no such tool: {name}"))),
    }
}

// ── Running them ─────────────────────────────────────────────

/// Every write settles within this long for the writes behind it. A reload can hang on an upstream that accepts and
/// says nothing. The work goes on after its time, out of order with what runs meanwhile; a queue wedged until a restart
/// would be worse.
const WRITE_TIMEOUT_MS: f64 = 60_000.0;
/// How many writes may wait their turn, each holding a request open. Past that a call is refused at once.
const WRITE_QUEUE_DEPTH: usize = 8;

thread_local! {
    /// Writes run one at a time in the whole process: a reload that reads the disk before a removal is saved would add
    /// the account again.
    static WRITE_TURNS: Arc<tokio::sync::Mutex<()>> = Arc::default();
    static WRITES_PENDING: Cell<usize> = const { Cell::new(0) };
}

/// A write in the queue; it leaves when dropped.
struct Pending;

impl Pending {
    fn enter() -> Self {
        WRITES_PENDING.set(WRITES_PENDING.get() + 1);
        Self
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        WRITES_PENDING.set(WRITES_PENDING.get() - 1);
    }
}

fn tool_error(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "isError": true})
}

/// The tools one mode exposes, in a fixed order. In `read` mode the write tools are not merely hidden: a call to one is
/// an unknown tool.
pub struct ManagementTools {
    tools: Vec<Rc<Tool>>,
    ctx: ToolContext,
    write_timeout_ms: f64,
    write_queue_depth: usize,
}

pub fn create_tool_set(mode: Mode, ctx: ToolContext) -> ManagementTools {
    // Asked for each request, so that a reload shows at once.
    let local_ai = ctx.hooks.local_ai.borrow().as_ref().is_some_and(|l| l.enabled());
    let mut tools = read_tools();
    if local_ai {
        tools.extend(local_tools());
    }
    if mode == Mode::Full {
        tools.extend(write_tools());
    }
    ManagementTools {
        tools: tools.into_iter().map(Rc::new).collect(),
        ctx,
        write_timeout_ms: WRITE_TIMEOUT_MS,
        write_queue_depth: WRITE_QUEUE_DEPTH,
    }
}

/// A line about a write, once it happened or was refused. A routing URL loses its password first.
fn audit(tool: &Tool, args: &Value, ctx: &ToolContext, outcome: &str) {
    let caller = ctx.client.as_deref().filter(|c| !c.is_empty()).map_or("a local caller".into(), sanitize_text);
    let mut shown = args.clone();
    if let Some(routing) = shown.get("routing").and_then(Value::as_str).map(mask_routing_url) {
        shown["routing"] = routing.into();
    }
    let shown = js::utf16_slice(&sanitize_text(&js::stringify(&shown)), 0, 300);
    console_log!("[TeamRouter] MCP {} by {caller}{outcome}: {shown}", tool.name);
}

async fn run(tool: Rc<Tool>, args: Value, ctx: ToolContext) -> Value {
    match run_tool(tool.name, &args, &ctx).await {
        Ok(value) => {
            if tool.write {
                audit(&tool, &args, &ctx, "");
            }
            // It builds its own MCP result.
            if tool.name == "generate_image" {
                return value;
            }
            json!({"content": [{"type": "text", "text": js::stringify(&value)}], "structuredContent": value})
        }
        Err(err) if err.name == TOOL_FAILURE || err.name == CONFIG_OP_ERROR => {
            if tool.write {
                let why = js::utf16_slice(&sanitize_text(&err.message), 0, 120);
                audit(&tool, &args, &ctx, &format!(" refused ({why})"));
            }
            tool_error(err.message.clone())
        }
        // Ours and not the caller's: the reason may name paths or accounts.
        Err(err) => {
            console_error!("[TeamRouter] MCP {} failed: {}", tool.name, err.message);
            tool_error(format!("{} failed; see the proxy log", tool.name))
        }
    }
}

impl ManagementTools {
    /// Run a write in its turn. The turn ends with the write or with its time, whichever is first.
    async fn write(&self, tool: &Rc<Tool>, args: &Value) -> Value {
        let waiting = WRITES_PENDING.get();
        if waiting >= self.write_queue_depth {
            return tool_error(format!(
                "{} refused: {waiting} writes are already waiting their turn; try again once they have finished",
                tool.name
            ));
        }
        let _pending = Pending::enter();
        let _turn = WRITE_TURNS.with(Clone::clone).lock_owned().await;
        let name = tool.name;
        // In a task of its own: past its time, or with its caller gone, it still runs to its end.
        let lost = move || {
            console_error!("[TeamRouter] MCP {name} failed: panic");
            tool_error(format!("{name} failed; see the proxy log"))
        };
        let work = run_detached(run(tool.clone(), args.clone(), self.ctx.clone()), lost);
        match clock::with_timeout(self.write_timeout_ms, work).await {
            Some(result) => result,
            None => {
                let ms = js::to_string(self.write_timeout_ms);
                console_error!(
                    "[TeamRouter] MCP {name} did not finish within {ms} ms; later writes no longer wait for it"
                );
                let seconds = js::to_string(js::round(self.write_timeout_ms / 1000.0));
                tool_error(format!("{name} did not finish within {seconds}s; see the proxy log"))
            }
        }
    }
}

impl ToolSet for ManagementTools {
    fn list(&self) -> Value {
        self.tools.iter().map(|tool| tool.describe()).collect()
    }

    fn call<'a>(&'a self, name: &'a str, args: &'a Value) -> LocalBoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let Some(tool) = self.tools.iter().find(|tool| tool.name == name) else {
                return Err(McpError::new(INVALID_PARAMS, format!("Unknown tool: {name}")).into());
            };
            // A tool's error and not the protocol's: a client hands it to the model, which can correct itself.
            if let Some(problem) = tool.argument_problem(args) {
                return Ok(tool_error(problem));
            }
            if tool.write {
                return Ok(self.write(tool, args).await);
            }
            Ok(run(tool.clone(), args.clone(), self.ctx.clone()).await)
        })
    }
}

/// Serve `/teamclaude/mcp`; the caller has passed the proxy's gates.
pub async fn serve_management_mcp(
    req: Request,
    res: Response,
    ctx: ToolContext,
    read_body: impl AsyncFnOnce(&mut Request) -> Result<String>,
) {
    let Some(mode) = mcp_mode(&ctx.config.borrow()["proxy"]) else {
        // Answered here: an unclaimed path would go upstream with a fleet credential.
        let error = "the MCP endpoint is off; set proxy.mcp to \"read\" or \"full\" to serve it";
        return res.send_json(404, &json!({"ok": false, "error": error}));
    };
    let tools = create_tool_set(mode_for(mode, ctx.client.as_deref()), ctx);
    let server_info = json!({"name": "teamclaude", "version": ORIGINAL_VERSION});
    let server = McpServer { tools: &tools, server_info: &server_info, instructions: Some(INSTRUCTIONS) };
    serve_mcp(req, res, read_body, server).await;
}

#[cfg(test)]
mod tests;
