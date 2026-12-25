//! Drop configured content-block types from `messages[].content[]` (`src/content-block-sanitize.js`), for an
//! upstream that rejects e.g. `tool_addition`. Only that position is walked: a `type` deeper down is data.

use bytes::Bytes;
use indexmap::IndexSet;
use serde_json::{Map, Value};

use crate::cache_control_sanitize::{entries_after, is_messages_request, request_json, reserialized};
use crate::js;
use crate::model::includes;

const TYPE_PREFIX: &str = "content.";

/// The `content.<type>` entries of `stripRequestFields`.
pub fn content_block_types_to_strip(strip_request_fields: &Value) -> IndexSet<String> {
    entries_after(strip_request_fields, TYPE_PREFIX)
}

/// Drop blocks of the given types. The same `Bytes` comes back when there is nothing to drop.
pub fn sanitize_content_blocks(body: Bytes, url: &str, content_type: Option<&str>, types: &IndexSet<String>) -> Bytes {
    if types.is_empty()
        || body.is_empty()
        || !is_messages_request(url, content_type)
        // A block of a listed type puts its quoted name in the body.
        || !types.iter().any(|t| includes(&body, &js::json::quote(t)))
    {
        return body;
    }
    let Some(mut payload) = request_json(&body) else { return body };
    let listed =
        |block: &Map<String, Value>| block.get("type").and_then(Value::as_str).is_some_and(|t| types.contains(t));
    if !drop_blocks(&mut payload, listed) {
        return body;
    }
    reserialized(&payload)
}

/// Drop every `messages[].content[]` block `matches` selects. A cache breakpoint on a dropped block moves to the
/// last block left in the same message, and a message left empty is dropped. Returns whether anything went.
pub fn drop_blocks(payload: &mut Value, matches: impl Fn(&Map<String, Value>) -> bool) -> bool {
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else { return false };
    let mut changed = false;
    messages.retain_mut(|message| {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else { return true };
        let before = content.len();
        let mut orphaned_breakpoint = None;
        content.retain_mut(|block| {
            let Some(block) = block.as_object_mut() else { return true };
            if !matches(block) {
                return true;
            }
            if block.get("cache_control").is_some_and(js::truthy) {
                orphaned_breakpoint = block.shift_remove("cache_control");
            }
            false
        });
        if content.len() == before {
            return true;
        }
        changed = true;
        // Claude Code hangs the message's breakpoint on its last block; losing it costs the cache hit for the
        // whole prefix on every later turn.
        if let Some(breakpoint) = orphaned_breakpoint
            && let Some(last) = content.last_mut().and_then(Value::as_object_mut)
            && !last.get("cache_control").is_some_and(js::truthy)
        {
            last.insert("cache_control".into(), breakpoint);
        }
        // An empty content array is itself a 400 on the backends this exists for.
        !content.is_empty()
    });
    changed
}

#[cfg(test)]
mod tests;
