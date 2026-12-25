//! Request bodies (`src/server.js`, 6797–7040): the rewrites for the account about to serve, the message threads, the
//! conversation a body belongs to.
//!
//! Every rewrite hands back the same bytes when it has nothing to do, so an untouched body keeps its exact bytes and
//! is not copied for an attempt. The two that nearly every body may need, the repair of tool pairs and the account's
//! UUID, share what they leave alone with the body as it came; the ones an operator turns on for a third-party upstream
//! write a new body.

use bytes::Bytes;
use serde_json::Value;

use super::listener::is_completion_path;
use crate::account_manager::{Account, AccountManager};
use crate::account_uuid_rewrite::patch_account_uuid;
use crate::cache_control_sanitize::{
    cache_control_subfields_to_strip, request_json, reserialized, sanitize_cache_control,
};
use crate::classification_path::classification_path;
use crate::content_block_sanitize::{content_block_types_to_strip, sanitize_content_blocks};
use crate::conversation::{conversation_digest, pin_key_for};
use crate::model::includes;
use crate::provider::{DEFAULT_PROVIDER, rewrites_body, upstream_for};
use crate::tool_pair_sanitize::sanitize_tool_pairs;
use crate::tool_sanitize::{sanitize_tools, tool_prefixes_to_strip};
use crate::transport::{Parts, parse_url};

/// Apply every rewrite for the account about to serve a body, in the order the later ones rely on.
pub fn rewrite_request_body(body: Bytes, account: &Account, url: &str, content_type: Option<&str>) -> Parts {
    // One of the passes that write a new body: where it finds nothing to do, what is shared stays shared.
    let pass = |body: Parts, rewrite: &dyn Fn(Bytes) -> Bytes| {
        let whole = body.whole();
        let out = Parts::from(rewrite(whole.clone()));
        if out.is_just(&whole) { body } else { out }
    };
    let mut body = Parts::from(body);
    let strip = &account.strip_request_fields;
    // Anthropic-shaped, all of these: another provider's payload has nothing for them to repair.
    if rewrites_body(account) {
        // An interrupted turn leaves a tool_use without its result, which upstream refuses for good.
        body = sanitize_tool_pairs(body.whole(), url, content_type);
        if account.account_uuid.is_some() {
            body = patch_account_uuid(body, account.account_uuid.as_deref());
        }
        // Tools, then blocks, then cache_control: each can move a breakpoint onto something that stays.
        let prefixes = tool_prefixes_to_strip(strip);
        if !prefixes.is_empty() {
            body = pass(body, &|body| sanitize_tools(body, url, content_type, &prefixes));
        }
        let types = content_block_types_to_strip(strip);
        if !types.is_empty() {
            body = pass(body, &|body| sanitize_content_blocks(body, url, content_type, &types));
        }
        let subfields = cache_control_subfields_to_strip(strip);
        if !subfields.is_empty() {
            body = pass(body, &|body| sanitize_cache_control(body, url, content_type, &subfields));
        }
    }
    if !account.model_map.is_null() {
        body = pass(body, &|body| rewrite_model(body, &account.model_map));
    }
    // Fields a third-party upstream refuses. Entries with a dot were for the passes above.
    let fields: Vec<&str> =
        strip.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|field| !field.contains('.')).collect();
    if fields.is_empty() { body } else { pass(body, &|body| strip_body_fields(body, &fields)) }
}

/// Remove top-level fields from a JSON body.
pub fn strip_body_fields(body: Bytes, fields: &[&str]) -> Bytes {
    let Some(mut json) = request_json(&body) else { return body };
    let Some(object) = json.as_object_mut() else { return body };
    let mut changed = false;
    for field in fields {
        changed |= object.shift_remove(*field).is_some();
    }
    if changed { reserialized(&json) } else { body }
}

/// Rewrite `model` for an upstream that names its models differently.
pub fn rewrite_model(body: Bytes, model_map: &Value) -> Bytes {
    let Some(mut json) = request_json(&body) else { return body };
    let Some(mapped) = json["model"].as_str().and_then(|model| model_map.get(model)).and_then(Value::as_str) else {
        return body;
    };
    let mapped = mapped.to_string();
    json["model"] = mapped.into();
    reserialized(&json)
}

/// The conversation a request belongs to and the key it pins on.
#[derive(Clone, Debug, Default)]
pub struct Placement {
    pub conversation: Option<String>,
    pub pin_key: Option<String>,
    /// The request takes part in a message thread, so the message answering it has to be remembered: a later continue
    /// names it.
    pub thread: Option<RequestThread>,
}

/// Place an Anthropic request. A thread continue carries only the turn's delta: its first message is not the opening of
/// the conversation, and digesting it would route each turn as a new one, away from the account that holds the thread.
/// It belongs to the conversation that produced the message it follows, or to none that is known.
pub fn place_conversation(manager: &AccountManager, body: &[u8], session_id: &str) -> Placement {
    let thread = request_thread(body);
    let conversation = match thread.as_ref().and_then(|t| t.continues.as_deref()) {
        Some(previous) => manager.thread_owner(Some(session_id), Some(previous)).and_then(|(_, digest)| digest),
        None => conversation_digest(body),
    };
    let pin_key = pin_key_for(Some(session_id), conversation.as_deref());
    Placement { conversation, thread: thread.filter(|_| pin_key.is_some()), pin_key }
}

/// The message thread a request takes part in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestThread {
    /// The message a continue follows; `None` for a create.
    pub continues: Option<String>,
}

/// `None` when the body names no thread. A body is parsed only when it could be a continue: a create carries the whole
/// conversation. One that merely mentions `"thread"` reads as a create, which costs one remembered id.
pub fn request_thread(body: &[u8]) -> Option<RequestThread> {
    if !includes(body, "\"thread\"") {
        return None;
    }
    if !includes(body, "\"continue\"") {
        return Some(RequestThread::default());
    }
    let json = request_json(body)?;
    let thread = Some(&json["thread"]).filter(|t| t.is_object() || t.is_array())?;
    let follows = Some(thread).filter(|t| t["type"] == "continue").and_then(|t| t["previous_message_id"].as_str());
    Some(RequestThread { continues: follows.map(str::to_string) })
}

/// Whether an upstream is Anthropic's own host, a region or a mirror path of it: those reach the real threads.
fn points_at_anthropic(upstream: &str) -> bool {
    let host = |url: &str| parse_url(url).ok().and_then(|u| u.host_str().map(str::to_string));
    host(upstream).is_some_and(|h| Some(h) == host(DEFAULT_PROVIDER.upstream()))
}

/// Whether to refuse a request because it continues a message thread on an upstream that keeps none. Such an upstream
/// would take the turn's delta for the whole conversation, without an error anywhere; the refusal makes the client send
/// everything again and stop using threads for that model.
///
/// `fleet_keeps_threads` is the top-level `messageThreads`, which speaks for the upstream all accounts share.
pub fn refuses_thread_continue(
    body: &[u8],
    account: &Account,
    url: &str,
    configured_upstream: Option<&str>,
    fleet_keeps_threads: bool,
) -> bool {
    if !rewrites_body(account) || account.message_threads {
        return false;
    }
    if account.upstream.is_none() && !account.local_ai && fleet_keeps_threads {
        return false;
    }
    // Not for a token count: there is no conversation to send again.
    if body.is_empty() || !is_completion_path(&classification_path(url)) {
        return false;
    }
    if !includes(body, "\"thread\"") || !includes(body, "\"continue\"") {
        return false;
    }
    !points_at_anthropic(&upstream_for(account, configured_upstream))
        && request_json(body).is_some_and(|json| json["thread"]["type"] == "continue")
}

#[cfg(test)]
mod tests;
