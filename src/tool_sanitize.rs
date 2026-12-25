//! Drop configured tools from `tools[]` for an upstream that does not support them (`src/tool-sanitize.js`).
//!
//! `stripRequestFields: ["tools.advisor"]` names a prefix of the tool's `type`, which carries a version date.
//! What only makes sense with the tool leaves too: a `tool_choice` naming it, its calls and results in the
//! history, and its `anthropic-beta` token.

use std::collections::HashSet;

use bytes::Bytes;
use indexmap::IndexSet;
use serde_json::{Map, Value};

use crate::cache_control_sanitize::{entries_after, is_messages_request, request_json, reserialized};
use crate::content_block_sanitize::drop_blocks;
use crate::js;
use crate::model::includes;
use crate::transport::Headers;

const TOOL_PREFIX: &str = "tools.";

/// The advisor tool's type as Claude Code sends it.
const ADVISOR_TOOL_TYPE: &str = "advisor_20260301";

/// The `tools.<prefix>` entries of `stripRequestFields`.
pub fn tool_prefixes_to_strip(strip_request_fields: &Value) -> IndexSet<String> {
    entries_after(strip_request_fields, TOOL_PREFIX)
}

/// Whether an account with these `stripRequestFields` drops the advisor tool, so the advisor never runs on it.
pub fn strips_advisor_tool(strip_request_fields: &Value) -> bool {
    tool_prefixes_to_strip(strip_request_fields).iter().any(|prefix| ADVISOR_TOOL_TYPE.starts_with(prefix.as_str()))
}

/// Drop the `tools[]` entries whose `type` starts with one of `prefixes`, and what goes with them. The same
/// `Bytes` comes back when no tool was dropped.
pub fn sanitize_tools(body: Bytes, url: &str, content_type: Option<&str>, prefixes: &IndexSet<String>) -> Bytes {
    let drop: Vec<&str> = prefixes.iter().map(String::as_str).filter(|p| !p.is_empty()).collect();
    if drop.is_empty()
        || body.is_empty()
        || !is_messages_request(url, content_type)
        // A listed tool puts `"tools"` and its type's opening `"<prefix>` in the body.
        || !includes(&body, "\"tools\"")
        || !drop.iter().any(|p| includes(&body, &format!("\"{p}")))
    {
        return body;
    }
    let Some(mut payload) = request_json(&body) else { return body };
    if !drop_tools(&mut payload, &drop) {
        return body;
    }
    reserialized(&payload)
}

fn matches_prefix(kind: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| kind.starts_with(p))
}

fn text<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// Returns whether a tool was dropped.
fn drop_tools(payload: &mut Value, prefixes: &[&str]) -> bool {
    let Some(root) = payload.as_object_mut() else { return false };
    let Some(tools) = root.get_mut("tools").and_then(Value::as_array_mut) else { return false };
    let mut names: HashSet<String> = HashSet::new();
    let mut orphaned_breakpoint = None;
    let before = tools.len();
    tools.retain_mut(|tool| {
        let Some(tool) = tool.as_object_mut() else { return true };
        if !text(tool, "type").is_some_and(|t| matches_prefix(t, prefixes)) {
            return true;
        }
        if let Some(name) = text(tool, "name") {
            names.insert(name.to_string());
        }
        if tool.get("cache_control").is_some_and(js::truthy) {
            orphaned_breakpoint = tool.shift_remove("cache_control");
        }
        false
    });
    if tools.len() == before {
        return false;
    }

    if tools.is_empty() {
        // An empty `tools` array, or a tool_choice with nothing to choose from, is itself a 400.
        root.shift_remove("tools");
        root.shift_remove("tool_choice");
    } else {
        // The tools' cache breakpoint sits on the last one.
        if let Some(breakpoint) = orphaned_breakpoint
            && let Some(last) = tools.last_mut().and_then(Value::as_object_mut)
            && !last.get("cache_control").is_some_and(js::truthy)
        {
            last.insert("cache_control".into(), breakpoint);
        }
        let chosen = root.get("tool_choice").and_then(|c| c["name"].as_str());
        if chosen.is_some_and(|name| names.contains(name)) {
            root.shift_remove("tool_choice");
        }
    }

    // The calls first, so their ids are known when the results are judged: a result can sit in a later message.
    let call_ids: HashSet<String> = root
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(Value::as_object)
        .filter(|block| {
            text(block, "type") == Some("server_tool_use") && text(block, "name").is_some_and(|n| names.contains(n))
        })
        .filter_map(|block| text(block, "id").map(str::to_string))
        .collect();
    drop_blocks(payload, |block| {
        let kind = text(block, "type");
        (kind == Some("server_tool_use") && text(block, "name").is_some_and(|n| names.contains(n)))
            || text(block, "tool_use_id").is_some_and(|id| call_ids.contains(id))
            || kind.is_some_and(|t| matches_prefix(t, prefixes))
    });
    true
}

/// Remove the `anthropic-beta` tokens that enable a dropped tool (`advisor` → `advisor-tool-2026-03-01`). A header
/// left with no token is removed. Returns whether it changed.
pub fn strip_tool_betas(headers: &mut Headers, prefixes: &IndexSet<String>) -> bool {
    const HEADER: &str = "anthropic-beta";
    let drop: Vec<String> = prefixes.iter().filter(|p| !p.is_empty()).map(|p| format!("{p}-tool-")).collect();
    if drop.is_empty() || !headers.contains(HEADER) {
        return false;
    }
    let value = headers.get_all(HEADER).join(",");
    let tokens: Vec<&str> = value.split(',').map(js::trim).filter(|t| !t.is_empty()).collect();
    let kept: Vec<&str> = tokens.iter().copied().filter(|t| !drop.iter().any(|d| t.starts_with(d.as_str()))).collect();
    if kept.len() == tokens.len() {
        return false;
    }
    if kept.is_empty() {
        headers.remove(HEADER);
    } else {
        headers.set(HEADER, kept.join(","));
    }
    true
}

#[cfg(test)]
mod tests;
