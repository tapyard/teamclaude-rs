//! Drop configured `cache_control` subfields that a strict third-party upstream rejects
//! (`src/cache-control-sanitize.js`).
//!
//! Only the documented breakpoint positions are walked: the root, `system[]`, `messages[].content[]` (and a
//! `tool_result`'s own content), `tools[]`. A `cache_control` key anywhere else is data.

use bytes::Bytes;
use indexmap::IndexSet;
use serde_json::{Map, Value};

use crate::js;
use crate::model::includes;

const MESSAGES_PATH: &str = "/v1/messages";
const SUBFIELD_PREFIX: &str = "cache_control.";

/// The names after `prefix` in an account's `stripRequestFields`.
pub(crate) fn entries_after(strip_request_fields: &Value, prefix: &str) -> IndexSet<String> {
    strip_request_fields
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f.as_str()?.strip_prefix(prefix))
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// The `cache_control.<name>` entries of `stripRequestFields`.
pub fn cache_control_subfields_to_strip(strip_request_fields: &Value) -> IndexSet<String> {
    entries_after(strip_request_fields, SUBFIELD_PREFIX)
}

/// Whether this is a JSON `/v1/messages` (or `count_tokens`) request the sanitizers can reason about.
pub fn is_messages_request(url: &str, content_type: Option<&str>) -> bool {
    url.contains(MESSAGES_PATH) && content_type.is_none_or(|t| t.is_empty() || t.to_ascii_lowercase().contains("json"))
}

/// The most JSON values a request body may hold to be read into a tree. A long conversation with all its tools has some
/// tens of thousands. A value takes 72 bytes or more in the tree and as little as two in the body, so that without a
/// bound one body of the permitted size could take more memory than the machine has, and every session with it.
const MAX_REQUEST_VALUES: usize = 1_000_000;

/// Whether a text holds more values than that: each but the first follows a comma or an opening bracket or colon.
pub(crate) fn has_too_many_values(body: &[u8]) -> bool {
    let mut left = MAX_REQUEST_VALUES;
    let (mut in_string, mut escaped) = (false, false);
    for b in body {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b',' | b':' | b'[' | b'{' => match left.checked_sub(1) {
                Some(fewer) => left = fewer,
                None => return true,
            },
            _ => {}
        }
    }
    false
}

/// A request body as a tree. `None` when it is no JSON, and when the tree would be too large: such a body goes on as it
/// came, for the upstream to judge.
pub(crate) fn request_json(body: &[u8]) -> Option<Value> {
    if has_too_many_values(body) {
        return None;
    }
    js::parse_bytes(body).ok()
}

/// The body serialised again, as `Buffer.from(JSON.stringify(payload))`.
pub(crate) fn reserialized(payload: &Value) -> Bytes {
    Bytes::from(js::stringify(payload))
}

/// Strip the subfields from a buffered body. The same `Bytes` comes back when there is nothing to strip.
pub fn sanitize_cache_control(
    body: Bytes,
    url: &str,
    content_type: Option<&str>,
    subfields: &IndexSet<String>,
) -> Bytes {
    if subfields.is_empty()
        || body.is_empty()
        || !is_messages_request(url, content_type)
        || !includes(&body, "\"cache_control\"")
    {
        return body;
    }
    let Some(mut payload) = request_json(&body) else { return body };
    let Some(root) = payload.as_object_mut() else { return body };
    if strip_at_documented_positions(root, subfields) == 0 {
        return body;
    }
    reserialized(&payload)
}

/// Drop the subfields from `holder.cache_control`, and the key itself when nothing is left: an empty object is
/// itself an extra input to a strict schema.
fn strip_on(holder: &mut Map<String, Value>, drop: &IndexSet<String>) -> usize {
    let Some(cache_control) = holder.get_mut("cache_control").and_then(Value::as_object_mut) else { return 0 };
    let before = cache_control.len();
    cache_control.retain(|key, _| !drop.contains(key));
    let mut removed = before - cache_control.len();
    if cache_control.is_empty() {
        holder.shift_remove("cache_control");
        removed += 1;
    }
    removed
}

fn strip_all(list: Option<&mut Value>, drop: &IndexSet<String>) -> usize {
    let Some(list) = list.and_then(Value::as_array_mut) else { return 0 };
    list.iter_mut().filter_map(Value::as_object_mut).map(|holder| strip_on(holder, drop)).sum()
}

fn strip_at_documented_positions(root: &mut Map<String, Value>, drop: &IndexSet<String>) -> usize {
    let mut removed = strip_on(root, drop);
    removed += strip_all(root.get_mut("system"), drop);
    removed += strip_all(root.get_mut("tools"), drop);
    let Some(messages) = root.get_mut("messages").and_then(Value::as_array_mut) else { return removed };
    for message in messages {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else { continue };
        for block in content.iter_mut().filter_map(Value::as_object_mut) {
            removed += strip_on(block, drop);
            // A tool_result's own content blocks are breakpoints too; its payload is not.
            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                removed += strip_all(block.get_mut("content"), drop);
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests;
