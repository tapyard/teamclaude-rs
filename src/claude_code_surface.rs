//! Texts for Claude Code's status line and Stop hook (`src/claude-code-surface.js`).
//!
//! Pure functions of the server's answers (`/teamclaude/session-advice` and `/teamclaude/quota`). The server decides
//! whether to move; these only render its answer. `Value::Null` is an answer that was not had.

use serde_json::{Value, json};

use crate::brand::command_name;
use crate::js;
use crate::safe_text::{safe_line, sanitize_text, shell_word};
use crate::status_renderer::format_percent_value;

/// What the Stop hook remembers of a session between turns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoticeState {
    pub out_of_band: bool,
    pub pinned_announced: Option<String>,
}

impl NoticeState {
    /// As the state file holds it.
    pub fn to_json(&self) -> Value {
        json!({"outOfBand": self.out_of_band, "pinnedAnnounced": self.pinned_announced})
    }

    /// `None` for anything that is no object.
    pub fn from_json(raw: &Value) -> Option<Self> {
        matches!(raw, Value::Object(_) | Value::Array(_)).then(|| Self {
            out_of_band: raw["outOfBand"] == true,
            pinned_announced: raw["pinnedAnnounced"].as_str().map(str::to_string),
        })
    }
}

/// `String(x)`, a missing key being `undefined`.
fn text(value: Option<&Value>) -> String {
    value.map_or_else(|| "undefined".into(), js::string_of)
}

fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|map| map.get(key))
}

/// Account names can come from upstream, and every string here reaches Claude or the terminal: one line each.
fn name(value: Option<&Value>) -> String {
    safe_line(&text(value), 60)
}

/// A name as one shell word. It fails closed: a name with control characters prints its cleaned form, which matches
/// no account unless one is named exactly that.
fn shell_arg(value: &Value) -> String {
    shell_word(&sanitize_text(&js::string_of(value)))
}

/// Where the server recommends moving to, when it does.
fn destination(advice: &Value) -> Option<&Value> {
    Some(&advice["recommendation"]["to"]).filter(|to| js::truthy(to))
}

fn weekly_percent(row: &Value) -> String {
    format_percent_value(row["weeklyShared"].as_object().and_then(|window| window.get("utilization")))
}

fn per_account(quota: &Value) -> String {
    quota["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| format!("{} {}", name(get(a, "name")), weekly_percent(&a["buckets"])))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// One status line: the session's account, each account's weekly usage, and the recommended move.
pub fn render_status_line(advice: &Value, quota: &Value) -> String {
    if !js::truthy(advice) && !js::truthy(quota) {
        return "teamrouter offline".into();
    }
    let usage = per_account(quota);
    if !js::truthy(&advice["account"]) {
        let fleet = format!("fleet {}", weekly_percent(&quota["aggregate"]));
        let parts = ["session unknown".to_string(), fleet, usage];
        return parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" | ");
    }
    let pinned = if advice["via"] == "manual" { " (pinned)" } else { "" };
    let mut parts = vec![format!("on {}{pinned}", name(get(advice, "account")))];
    if !usage.is_empty() {
        parts.push(usage);
    }
    let to = destination(advice);
    if advice["reason"] == "pinned-unavailable" {
        parts.push(to.map_or_else(
            || "pinned account unavailable".to_string(),
            |to| format!("pinned account unavailable, move to {}", name(Some(to))),
        ));
    } else if let Some(to) = to {
        parts.push(format!("move to {}", name(Some(to))));
    }
    parts.join(" | ")
}

/// The command that makes the recommended move, ready to run as printed, or `None` when none is recommended. A model runs it, so it
/// has the name this program was called by: a copy that was updated in its place is still `teamclaude`, and may be alone.
pub fn move_command(advice: &Value, session_id: Option<&str>) -> Option<String> {
    let to = destination(advice)?;
    let session = session_id.filter(|s| !s.is_empty()).map_or_else(String::new, |s| format!("{} ", shell_word(s)));
    Some(format!("{} switch --session {session}--to {}", command_name(), shell_arg(to)))
}

fn move_text(advice: &Value, to: &Value) -> String {
    let reread = &advice["recommendation"]["reread"];
    let cost = if reread.is_null() {
        String::new()
    } else {
        format!(" (it re-reads about {} tokens of context there)", js::string_of(reread))
    };
    format!(
        "teamrouter suggests moving this session from \"{}\" to \"{}\"{cost}.",
        name(get(advice, "account")),
        name(Some(to))
    )
}

/// The Stop hook's answer for one turn (`None`: print nothing) and the state to keep for the next. The state is
/// written before the answer is printed, so that a `block` is not repeated.
pub fn stop_hook_output(advice: &Value, state: Option<&NoticeState>) -> (Option<Value>, NoticeState) {
    let previous = state.cloned().unwrap_or_default();
    if !js::truthy(&advice["advice"]["enabled"]) {
        return (None, previous);
    }
    let NoticeState { mut out_of_band, mut pinned_announced } = previous;
    let account = get(advice, "account");
    // `pinnedAnnounced === advice.account`: the server names an account or says null; a reply without the key
    // matches nothing.
    let announced = |pinned: &Option<String>| match account {
        Some(Value::Null) => pinned.is_none(),
        Some(Value::String(name)) => pinned.as_deref() == Some(name),
        _ => false,
    };
    let dead_pin = advice["reason"] == "pinned-unavailable";
    // A pin that moved to another account, and serves, may be announced afresh.
    if advice["via"] != "manual" || (!dead_pin && !announced(&pinned_announced)) {
        pinned_announced = None;
    }

    let mut output = None;
    let to = destination(advice);
    if dead_pin {
        // Never a block: the turn Claude would continue goes to the same dead pin.
        if !announced(&pinned_announced) {
            pinned_announced = account.and_then(Value::as_str).map(str::to_string);
            let pinned = format!(
                "teamrouter: the pinned account \"{}\" cannot serve this session.",
                name(get(advice, "account"))
            );
            let message = match move_command(advice, None) {
                Some(command) => format!("{pinned} Move it with: {command}"),
                None => format!(
                    "{pinned} No other account is known to take it now; drop the pin with: {} switch --session --clear",
                    command_name()
                ),
            };
            output = Some(json!({"systemMessage": message}));
        }
    } else if let Some(to) = to.filter(|_| advice["reason"] == "out-of-band") {
        if !out_of_band {
            out_of_band = true;
            let command = move_command(advice, None).unwrap_or_default();
            let moving = move_text(advice, to);
            output = Some(if js::truthy(&advice["advice"]["ask"]) {
                let reason = format!(
                    "{moving} Ask the user whether to move it, and do not move it without an answer. To move: {command}. To keep it on \"{}\": {} switch --session --stay.",
                    name(get(advice, "account")),
                    command_name()
                );
                json!({"decision": "block", "reason": reason})
            } else {
                let name = command_name();
                let message = format!("{moving} Move with: {command}, or keep it with: {name} switch --session --stay");
                json!({"systemMessage": message})
            });
        }
    } else {
        out_of_band = false;
    }
    (output, NoticeState { out_of_band, pinned_announced })
}

#[cfg(test)]
mod tests;
