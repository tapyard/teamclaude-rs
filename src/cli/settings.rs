//! `probe`, `warmup`, `threshold`, `distribute`, `expiry` (`src/index.js`, 2810–3185). `alias` and `service`, which
//! stand beside them there, are `alias.rs` and `service.rs`.

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use super::Args;
use super::helpers::{notify_server, update_config_or_exit};
use crate::account_manager::{distribution_mode, resolve_expiry_routing};
use crate::clock::now_ms;
use crate::config::{Update, atomic_config_update, load_or_create_config};
use crate::config_ops::{
    CONFIG_OP_ERROR, DISTRIBUTE_MODES, set_adaptive_scoring, set_bucket_thresholds, set_distribution,
    set_expiry_routing, set_probe_seconds, set_threshold, set_warmup_schedule, set_warmup_seconds, threshold_ratio,
    threshold_table,
};
use crate::error::{Error, Result};
use crate::js;
use crate::status_renderer::format_percent;
use crate::warmup_schedule::format_warmup_schedule_confirmation;
use crate::{console_error, console_log};

const THRESHOLD_USAGE: &str = "Usage: teamclaude threshold                 (show the current thresholds)
       teamclaude threshold <1-100>         (one number for every bucket)
       teamclaude threshold <bucket>=<1-100> [...]
       teamclaude threshold <bucket>=default (drop that bucket)

The utilization at which rotation stops sending work to an account. Tenths of
a percent are kept, as on the TUI settings screen. Changes apply to a running
server immediately.";

const DISTRIBUTE_USAGE: &str = "Usage: teamclaude distribute                    (show the current mode)
       teamclaude distribute <on|off|adaptive|load>
       teamclaude distribute adaptive --scoring <burndown|pressure>";

const EXPIRY_USAGE: &str = "Usage: teamclaude expiry                        (show the current setting)
       teamclaude expiry <on|off> [--tolerance <ratio>] [--reclaim-hours <hours>] [--preempt|--no-preempt]

Expiry-pressure routing: prefer the accounts whose weekly quota is ample and
resets soonest. --tolerance is how far below the best pressure an account may
be and still take traffic (1 is strict highest-pressure-first, default 1.5).
--reclaim-hours lets the router move a pinned conversation to an account whose
quota expires within that many hours (0 for off, the default). --no-preempt
leaves a pinned conversation where it is when its account's weekly window
rolls over. Changes apply to a running server immediately.";

/// Print a usage text and end with 1.
fn usage(text: &str) -> Error {
    console_error!("{text}");
    Error::exit(1)
}

/// The second word of the command line, `args[1]`.
fn first(args: &Args) -> Option<&str> {
    args.rest().first().map(String::as_str)
}

/// `off`, `0` or a number of seconds that is not negative.
fn seconds_of(arg: &str, usage_text: &str) -> Result<f64> {
    if arg == "off" || arg == "0" {
        return Ok(0.0);
    }
    let seconds = js::parse_int(arg, 10);
    if seconds.is_nan() || seconds < 0.0 {
        return Err(usage(usage_text));
    }
    Ok(seconds)
}

/// A setting of the config, or 0 when it has nothing that counts as one.
fn or_zero(value: &Value) -> Value {
    if js::truthy(value) { value.clone() } else { json!(0) }
}

/// `probeCommand`.
pub async fn probe_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let Some(arg) = first(args) else {
        let current = or_zero(&config["quotaProbeSeconds"]);
        if js::number_of(&current) > 0.0 {
            console_log!("Quota probe: every {}s", js::string_of(&current));
        } else {
            console_log!("Quota probe: off (passive only)");
        }
        console_log!("Set with: teamclaude probe <off|seconds>   e.g. teamclaude probe 300");
        return Ok(0);
    };

    let seconds = seconds_of(arg, "Usage: teamclaude probe <off|seconds>")?;
    let (saved, ()) = update_config_or_exit(|disk| set_probe_seconds(disk, &js::value::number(seconds))).await?;
    if seconds > 0.0 {
        console_log!(
            "Quota probe set to every {}s (reads /api/oauth/usage; does not spend quota).",
            js::to_string(seconds)
        );
    } else {
        console_log!("Quota probe disabled (passive only).");
    }
    notify_server(&saved).await;
    Ok(0)
}

/// `warmupCommand`.
pub async fn warmup_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let Some(arg) = first(args) else {
        if js::truthy(&config["warmupSchedule"]) {
            console_log!("{}", format_warmup_schedule_confirmation(&config["warmupSchedule"], now_ms())?);
            return Ok(0);
        }
        let current = or_zero(&config["warmupSeconds"]);
        if js::number_of(&current) > 0.0 {
            console_log!("Keep-warm: every {}s", js::string_of(&current));
        } else {
            console_log!("Keep-warm: off");
        }
        console_log!("Set with: teamclaude warmup <off|seconds>");
        console_log!("          teamclaude warmup reset HH:MM --timezone Area/City");
        console_log!("          teamclaude warmup rolling HH:MM --timezone Area/City");
        console_log!("Note: warming spawns a minimal `claude` per idle account and DOES spend a little quota");
        console_log!("(unlike the passive quota probe). It only warms accounts whose 5h window is idle.");
        return Ok(0);
    };

    if arg == "reset" || arg == "rolling" {
        let rest = args.rest();
        let reset_time = rest.get(1).filter(|t| !t.is_empty());
        // `--timezone` is looked for from the fourth word on, and has to be exactly that one.
        let flag_first = rest.iter().skip(2).position(|a| a == "--timezone") == Some(0);
        let timezone = rest.get(3).filter(|t| !t.is_empty());
        let (Some(reset_time), Some(timezone), true) = (reset_time, timezone, flag_first && rest.len() == 4) else {
            return Err(usage(&format!("Usage: teamclaude warmup {arg} HH:MM --timezone Area/City")));
        };
        let schedule = json!({"resetTime": reset_time, "timezone": timezone});
        let (saved, ()) = update_config_or_exit(|disk| set_warmup_schedule(disk, arg, &schedule)).await?;
        console_log!("{}", format_warmup_schedule_confirmation(&saved["warmupSchedule"], now_ms())?);
        notify_server(&saved).await;
        return Ok(0);
    }

    let seconds = seconds_of(arg, "Usage: teamclaude warmup <off|seconds>")?;
    let (saved, ()) = update_config_or_exit(|disk| set_warmup_seconds(disk, &js::value::number(seconds))).await?;
    if seconds > 0.0 {
        console_log!(
            "Keep-warm set to every {}s (spawns a minimal `claude` per idle account; spends a little quota).",
            js::to_string(seconds)
        );
    } else {
        console_log!("Keep-warm disabled.");
    }
    notify_server(&saved).await;
    Ok(0)
}

fn print_thresholds(value: &Value) {
    let table = threshold_table(value);
    let percent = |ratio: &Value| format_percent(js::number_of(ratio));
    console_log!("Switch threshold: {}", percent(&table["default"]));
    for (bucket, ratio) in &table {
        if bucket != "default" && ratio.is_number() {
            console_log!("  {bucket}: {}", percent(ratio));
        }
    }
}

/// `thresholdCommand`.
pub async fn threshold_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let rest = args.rest();

    if rest.is_empty() {
        print_thresholds(&config["switchThreshold"]);
        console_log!("Set with: teamclaude threshold <1-100>   e.g. teamclaude threshold 90");
        console_log!("Per bucket: teamclaude threshold unified7d=90   (=default drops it again)");
        return Ok(0);
    }

    let keyed: Vec<(&str, &str)> = rest.iter().filter_map(|arg| arg.split_once('=')).collect();
    if !keyed.is_empty() && keyed.len() != rest.len() {
        return Err(usage(THRESHOLD_USAGE));
    }

    // One number: the plain form the setting has always had, and it replaces any per-bucket table rather than hiding
    // one behind the number now in effect.
    if keyed.is_empty() {
        let [only] = rest else { return Err(usage(THRESHOLD_USAGE)) };
        let percent = Value::from(only.as_str());
        if threshold_ratio(&percent).is_none() {
            return Err(usage(THRESHOLD_USAGE));
        }
        // What it dropped is read off the file as it is now, not off the copy loaded above: a table set since then is
        // dropped too, and named.
        let (saved, dropped) = update_config_or_exit(|disk| set_threshold(disk, &percent)).await?;
        if !dropped.is_empty() {
            console_log!(
                "Dropped the per-bucket thresholds ({}) — one number governs every bucket.",
                dropped.join(", ")
            );
        }
        console_log!("Switch threshold set to {}.", format_percent(js::number_of(&saved["switchThreshold"])));
        notify_server(&saved).await;
        return Ok(0);
    }

    // `bucket=default` is the command's spelling of "drop this override".
    let pairs: Vec<(String, Value)> = keyed
        .into_iter()
        .map(|(bucket, value)| {
            let value = if value == "default" { Value::Null } else { value.into() };
            (bucket.to_string(), value)
        })
        .collect();
    // A value that is not a percentage gets the usage text, as it always has; what a bucket may be called is the
    // shared rule's to say.
    if pairs.iter().any(|(_, value)| !value.is_null() && threshold_ratio(value).is_none()) {
        return Err(usage(THRESHOLD_USAGE));
    }
    let (saved, ()) = update_config_or_exit(|disk| set_bucket_thresholds(disk, &pairs)).await?;
    print_thresholds(&saved["switchThreshold"]);
    notify_server(&saved).await;
    Ok(0)
}

struct CommandFlags<'a> {
    positional: Vec<&'a str>,
    values: IndexMap<&'a str, &'a str>,
    set: Vec<&'a str>,
}

/// Split a command's arguments into positionals and the flags it knows, accepting `--flag value` and
/// `--flag=value`. A switch takes no value. `None` when an argument is not one of them or a value is missing.
fn parse_command_flags<'a>(rest: &'a [String], valued: &[&str], switches: &[&str]) -> Option<CommandFlags<'a>> {
    let mut flags = CommandFlags { positional: Vec::new(), values: IndexMap::new(), set: Vec::new() };
    let mut words = rest.iter().map(String::as_str);
    while let Some(arg) = words.next() {
        if !arg.starts_with("--") {
            flags.positional.push(arg);
            continue;
        }
        let (name, inline) = arg.split_once('=').map_or((arg, None), |(name, value)| (name, Some(value)));
        if switches.contains(&name) && inline.is_none() {
            flags.set.push(name);
            continue;
        }
        if !valued.contains(&name) {
            return None;
        }
        let value = inline.or_else(|| words.next()).filter(|v| !v.is_empty())?;
        flags.values.insert(name, value);
    }
    Some(flags)
}

/// The adaptive scoring a config resolves to: absent is burndown.
fn adaptive_scoring(config: &Value) -> &str {
    config["adaptiveDistribution"]["scoring"].as_str().unwrap_or("burndown")
}

/// Write what `change` changed; an unchanged setting is not rewritten — the config file is a read-modify-write
/// shared with the running server — and whether it is unchanged is judged on the file as it is under the lock.
/// Returns the config as it now is.
async fn update_if_changed(change: impl FnOnce(&mut Value) -> Result<bool>) -> Result<Value> {
    let updated = atomic_config_update(|disk, _| Ok(if change(disk)? { Update::Write } else { Update::Skip })).await;
    updated.map_err(|err| {
        if err.name != CONFIG_OP_ERROR {
            return err;
        }
        console_error!("{}", err.message);
        Error::exit(1)
    })
}

/// `distributeCommand`.
pub async fn distribute_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let parsed = parse_command_flags(args.rest(), &["--scoring"], &[]).filter(|p| p.positional.len() <= 1);
    let Some(parsed) = parsed else { return Err(usage(DISTRIBUTE_USAGE)) };
    let arg = parsed.positional.first().copied();
    let scoring = parsed.values.get("--scoring").copied();

    if arg.is_none() && scoring.is_none() {
        // The mode, not a boolean: "adaptive" is not a plain "on".
        let mode = distribution_mode(&config["distributeSessions"]);
        let current = DISTRIBUTE_MODES.iter().find(|m| m.mode == mode).map_or("off", |m| m.name);
        let scoring =
            if current == "adaptive" { format!(" (scoring: {})", adaptive_scoring(&config)) } else { String::new() };
        console_log!("Session distribution: {current}{scoring}");
        console_log!("Set with: teamclaude distribute <on|off|adaptive|load>");
        console_log!("On: each session stays on its account for cache reuse, and new sessions spread");
        console_log!("across equal-priority accounts by load. Off: quota-driven rotation only.");
        console_log!("Adaptive: concentrate new sessions on the account with the least remaining");
        console_log!("weekly credit, tapering off near its threshold and backing off when it is busy.");
        console_log!("Its default scoring, burndown, does not look at when a window resets; set");
        console_log!("--scoring pressure to weigh remaining credit against the time to the weekly");
        console_log!("reset. For reset-aware routing in any mode, see teamclaude expiry.");
        return Ok(0);
    }

    let next = match arg {
        Some("on" | "true" | "yes" | "1") => Some("even"),
        Some("off" | "false" | "no" | "0") => Some("off"),
        Some("adaptive") => Some("adaptive"),
        Some("load") => Some("load"),
        _ => None,
    };
    // The scoring belongs to adaptive mode, so it is set together with it.
    let next = next.filter(|next| scoring.is_none() || *next == "adaptive");
    let Some(next) = next.and_then(|next| DISTRIBUTE_MODES.iter().find(|m| m.name == next)) else {
        return Err(usage(DISTRIBUTE_USAGE));
    };

    // The server is notified even when nothing changes, so a config that already says `on` can be made to take
    // effect.
    let saved = update_if_changed(|disk| {
        // The scoring is checked first: a refused one leaves the mode unwritten too.
        let scoring_changed = match scoring {
            Some(scoring) => set_adaptive_scoring(disk, &scoring.into())?,
            None => false,
        };
        let mode_changed = set_distribution(disk, next.name)?;
        Ok(scoring_changed || mode_changed)
    })
    .await?;
    console_log!("{}", next.said);
    if scoring.is_some() {
        console_log!("Adaptive scoring: {}.", adaptive_scoring(&saved));
    }
    notify_server(&saved).await;
    Ok(0)
}

/// One line for the `expiryRouting` setting, as the router resolves it.
fn describe_expiry_routing(value: &Value) -> String {
    let r = resolve_expiry_routing(value);
    let reclaim = if r.reclaim_hours > 0.0 {
        let across = if r.reclaim_across_organizations { ", across organizations" } else { "" };
        format!("reclaim within {}h{across}", js::to_string(r.reclaim_hours))
    } else {
        "reclaim off".into()
    };
    let on_off = |on| if on { "on" } else { "off" };
    format!(
        "Expiry routing: {} (tolerance {}, preempt {}, {reclaim})",
        on_off(r.enabled),
        js::to_string(r.tolerance),
        on_off(r.preempt)
    )
}

/// `expiryCommand`.
pub async fn expiry_command(args: &Args) -> Result<i32> {
    let config = load_or_create_config().await?;
    let parsed = parse_command_flags(args.rest(), &["--tolerance", "--reclaim-hours"], &["--preempt", "--no-preempt"]);
    let Some(CommandFlags { positional, values, set }) = parsed else { return Err(usage(EXPIRY_USAGE)) };

    if positional.is_empty() && values.is_empty() && set.is_empty() {
        console_log!("{}", describe_expiry_routing(&config["expiryRouting"]));
        console_log!(
            "Set with: teamclaude expiry <on|off> [--tolerance <ratio>] [--reclaim-hours <hours>] [--no-preempt]"
        );
        console_log!("On: prefer the accounts whose weekly quota is ample and resets soonest, so it");
        console_log!("is spent before it expires. This is what makes placement reset-aware.");
        return Ok(0);
    }

    let enabled = match positional.first().copied() {
        Some("on" | "true" | "yes" | "1") => Some(true),
        Some("off" | "false" | "no" | "0") => Some(false),
        _ => None,
    };
    let both = set.contains(&"--preempt") && set.contains(&"--no-preempt");
    let (Some(enabled), false) = (enabled, positional.len() != 1 || both) else {
        return Err(usage(EXPIRY_USAGE));
    };

    let mut change = Map::new();
    change.insert("enabled".into(), enabled.into());
    for (flag, key) in [("--tolerance", "tolerance"), ("--reclaim-hours", "reclaimHours")] {
        if let Some(value) = values.get(flag) {
            change.insert(key.into(), (*value).into());
        }
    }
    if set.contains(&"--preempt") {
        change.insert("preempt".into(), true.into());
    }
    if set.contains(&"--no-preempt") {
        change.insert("preempt".into(), false.into());
    }

    // As for distribute: an unchanged setting is not rewritten, and the server is notified either way.
    let change = Value::Object(change);
    let saved = update_if_changed(|disk| set_expiry_routing(disk, &change)).await?;
    console_log!("{}", describe_expiry_routing(&saved["expiryRouting"]));
    notify_server(&saved).await;
    Ok(0)
}
