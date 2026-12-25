use bytes::Bytes;
use indexmap::IndexSet;
use serde_json::{Value, json};

use super::*;
use crate::js::{self, stringify};

const MESSAGES: &str = "/v1/messages";
const JSON_CT: Option<&str> = Some("application/json");
const TOOL_CHANGES: [&str; 2] = ["tool_addition", "tool_removal"];

fn set(names: &[&str]) -> IndexSet<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn buf(value: &Value) -> Bytes {
    Bytes::from(stringify(value))
}

fn run_with(value: Value, types: &[&str], url: &str) -> Value {
    js::parse_bytes(&sanitize_content_blocks(buf(&value), url, JSON_CT, &set(types))).unwrap()
}

fn run(value: Value) -> Value {
    run_with(value, &TOOL_CHANGES, MESSAGES)
}

fn untouched(input: Bytes, url: &str, types: &[&str]) {
    let out = sanitize_content_blocks(input.clone(), url, JSON_CT, &set(types));
    assert_eq!((out.as_ptr(), out.len()), (input.as_ptr(), input.len()));
}

fn addition(name: &str) -> Value {
    json!({"type": "tool_addition", "tool": {"type": "tool_reference", "name": name}})
}

fn removal(name: &str) -> Value {
    json!({"type": "tool_removal", "tool": {"type": "tool_reference", "name": name}})
}

fn ephemeral() -> Value {
    json!({"type": "ephemeral", "ttl": "1h"})
}

fn with_breakpoint(mut value: Value) -> Value {
    value["cache_control"] = ephemeral();
    value
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

// js: content-block-sanitize.test.js:24
#[test]
fn entries_of_the_form_content_type_select_the_block_types() {
    let listed = json!(["context_management", "cache_control.scope", "content.tool_addition", "content.tool_removal"]);
    assert_eq!(content_block_types_to_strip(&listed), set(&TOOL_CHANGES));
    assert!(content_block_types_to_strip(&json!(["content."])).is_empty());
    assert!(content_block_types_to_strip(&Value::Null).is_empty());
    assert!(content_block_types_to_strip(&json!([42, null])).is_empty());
}

// js: content-block-sanitize.test.js:31
#[test]
fn tool_addition_blocks_leave_and_the_announcing_text_stays() {
    let announcement = text("Tools became available: a, b");
    let out = run(json!({"model": "m", "messages": [
        {"role": "user", "content": "hi"},
        {"role": "system", "content": [announcement, addition("a"), addition("b")]},
    ]}));
    assert_eq!(out["messages"][1]["content"], json!([announcement]));
    assert_eq!(out["messages"][0], json!({"role": "user", "content": "hi"}));
}

// js: content-block-sanitize.test.js:40
#[test]
fn the_breakpoint_of_a_dropped_block_moves_to_the_last_block_that_stays() {
    let out = run(json!({"model": "m", "messages": [
        {"role": "system", "content": [text("t"), removal("old"), with_breakpoint(addition("new"))]},
    ]}));
    assert_eq!(out["messages"][0]["content"], json!([with_breakpoint(text("t"))]));
}

// js: content-block-sanitize.test.js:47
#[test]
fn a_breakpoint_already_on_the_surviving_block_is_not_overwritten() {
    let own = json!({"type": "ephemeral"});
    let out = run(json!({"model": "m", "messages": [{"role": "system", "content": [
        {"type": "text", "text": "t", "cache_control": own},
        with_breakpoint(addition("new")),
    ]}]}));
    assert_eq!(out["messages"][0]["content"][0]["cache_control"], own);
}

// js: content-block-sanitize.test.js:55
#[test]
fn a_message_left_with_no_content_is_dropped() {
    let out = run(json!({"model": "m", "messages": [
        {"role": "user", "content": [text("hi")]},
        {"role": "system", "content": [with_breakpoint(addition("a"))]},
        {"role": "assistant", "content": [text("yo")]},
    ]}));
    let roles: Vec<_> = out["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant"]);
    assert_eq!(out["messages"][0]["content"], json!([text("hi")]));
}

// js: content-block-sanitize.test.js:65
#[test]
fn only_listed_types_are_dropped() {
    let body = json!({"model": "m", "messages": [{"role": "system", "content": [text("t"), removal("old"), addition("new")]}]});
    let out = run_with(body, &["tool_addition"], MESSAGES);
    assert_eq!(out["messages"][0]["content"], json!([text("t"), removal("old")]));
}

// js: content-block-sanitize.test.js:72
#[test]
fn the_same_type_name_inside_tool_data_is_left_alone() {
    let original = buf(&json!({"model": "m", "messages": [
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "x", "input": {"type": "tool_addition"}}]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [text(r#"{"type":"tool_addition"}"#)]},
        ]},
    ]}));
    untouched(original, MESSAGES, &TOOL_CHANGES);
}

// js: content-block-sanitize.test.js:81
#[test]
fn with_no_types_configured_nothing_is_touched() {
    untouched(buf(&json!({"model": "m", "messages": [{"role": "system", "content": [addition("a")]}]})), MESSAGES, &[]);
}

// js: content-block-sanitize.test.js:86
#[test]
fn a_body_without_the_listed_blocks_is_the_identical_buffer() {
    let body = json!({"model": "m", "messages": [{"role": "user", "content": [text("hi")]}]});
    untouched(buf(&body), MESSAGES, &TOOL_CHANGES);
}

// js: content-block-sanitize.test.js:91
#[test]
fn string_content_and_the_count_tokens_endpoint() {
    let string_only = json!({"model": "m", "messages": [{"role": "user", "content": r#"say "tool_addition""#}]});
    untouched(buf(&string_only), MESSAGES, &TOOL_CHANGES);
    let body = json!({"model": "m", "messages": [{"role": "system", "content": [text("t"), addition("a")]}]});
    let out = run_with(body, &TOOL_CHANGES, "/v1/messages/count_tokens?beta=true");
    assert_eq!(out["messages"][0]["content"], json!([text("t")]));
}

// js: content-block-sanitize.test.js:98
#[test]
fn non_messages_endpoints_and_non_json_bodies_pass_through() {
    let body = buf(&json!({"messages": [{"role": "system", "content": [addition("a")]}]}));
    untouched(body, "/v1/oauth/token", &TOOL_CHANGES);
    untouched(Bytes::from_static(br#""tool_addition" not json"#), MESSAGES, &TOOL_CHANGES);
}
