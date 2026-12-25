//! The sample's pruning on a tree, as it is there; what `text.rs` leaves of a body is held against it.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::js;

/// The ids of a message's blocks of one type, read from `key`.
fn ids(message: Option<&Value>, kind: &str, key: &str) -> HashSet<String> {
    message
        .and_then(|m| m["content"].as_array())
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == kind)
        .filter_map(|b| b[key].as_str().map(str::to_string))
        .collect()
}

fn to_blocks(content: &Value) -> Option<Vec<Value>> {
    match content {
        Value::Array(blocks) => Some(blocks.clone()),
        Value::String(text) => Some(vec![json!({"type": "text", "text": text})]),
        _ => None,
    }
}

/// `prev.role && prev.role === msg.role`.
fn same_role(prev: &Value, msg: &Value) -> bool {
    let (a, b) = (&prev["role"], &msg["role"]);
    js::truthy(a) && !js::is_object(a) && js::value::deep_equal(a, b)
}

/// Removing whole messages can leave two of one role adjacent; roles have to alternate.
fn coalesce_same_role(messages: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        if let Some(prev) = out.last_mut()
            && same_role(prev, &msg)
            && let (Some(mut a), Some(b)) = (to_blocks(&prev["content"]), to_blocks(&msg["content"]))
        {
            a.extend(b);
            prev["content"] = Value::Array(a);
            continue;
        }
        out.push(msg);
    }
    out
}

/// One pass: strip unpaired blocks, drop emptied messages, then merge neighbours. Returns whether it changed.
fn prune_once(messages: &mut Vec<Value>) -> bool {
    let mut changed = false;
    for i in 0..messages.len() {
        if !messages.get(i).is_some_and(|m| m["content"].is_array()) {
            continue;
        }
        let answered_by_next = ids(messages.get(i + 1), "tool_result", "tool_use_id");
        let grounded_by_prev = ids(i.checked_sub(1).and_then(|p| messages.get(p)), "tool_use", "id");
        let Some(content) = messages.get_mut(i).and_then(|m| m["content"].as_array_mut()) else { continue };
        let before = content.len();
        content.retain(|b| {
            let unanswered =
                b["type"] == "tool_use" && b["id"].as_str().is_some_and(|id| !answered_by_next.contains(id));
            let ungrounded = b["type"] == "tool_result"
                && b["tool_use_id"].as_str().is_some_and(|id| !grounded_by_prev.contains(id));
            !(unanswered || ungrounded)
        });
        changed |= content.len() != before;
    }

    let before = messages.len();
    messages.retain(|m| !m["content"].as_array().is_some_and(Vec::is_empty));
    if messages.len() != before {
        changed = true;
        *messages = coalesce_same_role(std::mem::take(messages));
    }
    changed
}

/// Prune to a fixed point: dropping a message shifts adjacency and can expose a new orphan.
pub(super) fn prune_orphans(messages: &mut Vec<Value>) -> bool {
    let mut ever_changed = false;
    for _ in 0..1000 {
        if !prune_once(messages) {
            break;
        }
        ever_changed = true;
    }
    ever_changed
}
