use bytes::Bytes;
use indexmap::IndexSet;
use serde_json::{Value, json};

use super::*;
use crate::js::{self, stringify};

const MESSAGES: &str = "/v1/messages";
const JSON_CT: Option<&str> = Some("application/json");

fn set(names: &[&str]) -> IndexSet<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn buf(value: &Value) -> Bytes {
    Bytes::from(stringify(value))
}

fn run_with(value: Value, drop: &[&str], url: &str) -> Value {
    js::parse_bytes(&sanitize_cache_control(buf(&value), url, JSON_CT, &set(drop))).unwrap()
}

fn run(value: Value) -> Value {
    run_with(value, &["scope"], MESSAGES)
}

fn untouched(input: Bytes, url: &str, drop: &[&str]) {
    let out = sanitize_cache_control(input.clone(), url, JSON_CT, &set(drop));
    assert_eq!((out.as_ptr(), out.len()), (input.as_ptr(), input.len()));
}

fn scoped_system() -> Value {
    json!([
        {"type": "text", "text": "env", "cache_control": {"type": "ephemeral", "scope": "session"}},
        {"type": "text", "text": "project"},
    ])
}

fn ephemeral() -> Value {
    json!({"type": "ephemeral"})
}

// js: cache-control-sanitize.test.js:26
#[test]
fn entries_of_the_form_cache_control_sub_select_the_subfields() {
    let listed = json!(["context_management", "cache_control.scope", "cache_control.ttl"]);
    assert_eq!(cache_control_subfields_to_strip(&listed), set(&["scope", "ttl"]));
    assert!(cache_control_subfields_to_strip(&json!(["cache_control."])).is_empty());
    assert!(cache_control_subfields_to_strip(&Value::Null).is_empty());
    assert!(cache_control_subfields_to_strip(&json!([42, null])).is_empty());
}

// js: cache-control-sanitize.test.js:33
#[test]
fn scope_is_stripped_from_system_blocks_and_type_survives() {
    let out = run(json!({"model": "m", "system": scoped_system(), "messages": []}));
    assert_eq!(out["system"][0]["cache_control"], ephemeral());
    assert_eq!(out["system"][1], json!({"type": "text", "text": "project"}));
}

// js: cache-control-sanitize.test.js:39
#[test]
fn scope_is_stripped_from_message_and_tool_result_blocks() {
    let scoped = json!({"type": "ephemeral", "scope": "x"});
    let out = run(json!({"model": "m", "messages": [{"role": "user", "content": [
        {"type": "text", "text": "hi", "cache_control": scoped},
        {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "r", "cache_control": scoped}]},
    ]}]}));
    assert_eq!(out["messages"][0]["content"][0]["cache_control"], ephemeral());
    assert_eq!(out["messages"][0]["content"][1]["content"][0]["cache_control"], ephemeral());
}

// js: cache-control-sanitize.test.js:52
#[test]
fn ttl_is_kept_unless_it_is_listed() {
    let body = json!({"model": "m", "system": [
        {"type": "text", "text": "e", "cache_control": {"type": "ephemeral", "ttl": "1h", "scope": "s"}},
    ], "messages": []});
    assert_eq!(run(body.clone())["system"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
    assert_eq!(run_with(body, &["scope", "ttl"], MESSAGES)["system"][0]["cache_control"], ephemeral());
}

// js: cache-control-sanitize.test.js:58
#[test]
fn a_cache_control_left_empty_is_dropped() {
    let out = run(
        json!({"model": "m", "system": [{"type": "text", "text": "e", "cache_control": {"scope": "s"}}], "messages": []}),
    );
    assert!(out["system"][0].get("cache_control").is_none());
}

// js: cache-control-sanitize.test.js:63
#[test]
fn tool_definitions_and_the_root_are_covered() {
    let out = run(json!({"model": "m", "messages": [], "cache_control": {"type": "ephemeral", "scope": "r"},
        "tools": [{"name": "t", "cache_control": {"type": "ephemeral", "scope": "s"}}]}));
    assert_eq!(out["tools"][0]["cache_control"], ephemeral());
    assert_eq!(out["cache_control"], ephemeral());
}

// js: cache-control-sanitize.test.js:73
#[test]
fn a_cache_control_that_is_data_is_left_byte_identical() {
    let body = buf(
        &json!({"model": "m", "metadata": {"user_id": "u", "cache_control": {"scope": "data"}}, "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "write", "input": {"path": "x", "cache_control": {"scope": "data", "type": "x"}}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": stringify(&json!({"cache_control": {"scope": "data"}}))},
            ]},
        ]}),
    );
    untouched(body, MESSAGES, &["scope"]);
}

// js: cache-control-sanitize.test.js:85
#[test]
fn with_no_subfields_configured_nothing_is_touched() {
    untouched(buf(&json!({"model": "m", "system": scoped_system(), "messages": []})), MESSAGES, &[]);
}

// js: cache-control-sanitize.test.js:93
#[test]
fn a_body_without_cache_control_is_returned_untouched() {
    untouched(buf(&json!({"model": "m", "messages": []})), MESSAGES, &["scope"]);
}

// js: cache-control-sanitize.test.js:98
#[test]
fn a_body_whose_cache_control_is_already_clean_is_returned_untouched() {
    let body =
        json!({"model": "m", "system": [{"type": "text", "text": "e", "cache_control": ephemeral()}], "messages": []});
    untouched(buf(&body), MESSAGES, &["scope"]);
}

// js: cache-control-sanitize.test.js:103
#[test]
fn non_messages_endpoints_pass_through() {
    let body = buf(&json!({"cache_control": {"type": "ephemeral", "scope": "s"}}));
    untouched(body, "/v1/oauth/token", &["scope"]);
}

// js: cache-control-sanitize.test.js:108
#[test]
fn the_count_tokens_endpoint_is_covered() {
    let body = json!({"model": "m", "system": scoped_system(), "messages": []});
    let out = run_with(body, &["scope"], "/v1/messages/count_tokens");
    assert_eq!(out["system"][0]["cache_control"], ephemeral());
}

// js: cache-control-sanitize.test.js:113
#[test]
fn a_non_json_body_passes_through() {
    untouched(Bytes::from_static(b"not json at all"), MESSAGES, &["scope"]);
}

// js: cache-control-sanitize.test.js:118
#[test]
fn a_string_system_block_passes_through() {
    untouched(buf(&json!({"model": "m", "system": "plain", "messages": []})), MESSAGES, &["scope"]);
}
