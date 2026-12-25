use bytes::Bytes;
use indexmap::IndexSet;
use serde_json::{Value, json};

use super::*;
use crate::js::{self, stringify};
use crate::transport::Headers;

const MESSAGES: &str = "/v1/messages";
const JSON_CT: Option<&str> = Some("application/json");

fn advisor_set() -> IndexSet<String> {
    IndexSet::from(["advisor".to_string()])
}

fn buf(value: &Value) -> Bytes {
    Bytes::from(stringify(value))
}

fn run(value: Value) -> Value {
    js::parse_bytes(&sanitize_tools(buf(&value), MESSAGES, JSON_CT, &advisor_set())).unwrap()
}

fn untouched(input: Bytes, url: &str, content_type: Option<&str>, prefixes: &IndexSet<String>) {
    let out = sanitize_tools(input.clone(), url, content_type, prefixes);
    assert_eq!((out.as_ptr(), out.len()), (input.as_ptr(), input.len()));
}

fn bash() -> Value {
    json!({"name": "Bash", "description": "run", "input_schema": {"type": "object"}})
}

fn advisor() -> Value {
    json!({"type": "advisor_20260301", "name": "advisor", "model": "claude-fable-5-2"})
}

fn ephemeral() -> Value {
    json!({"type": "ephemeral", "ttl": "1h"})
}

fn with_breakpoint(mut value: Value) -> Value {
    value["cache_control"] = ephemeral();
    value
}

// js: tool-sanitize.test.js:22
#[test]
fn entries_of_the_form_tools_prefix_select_the_prefixes() {
    let listed = json!(["metadata", "content.tool_addition", "cache_control.scope", "tools.advisor"]);
    assert_eq!(tool_prefixes_to_strip(&listed).iter().collect::<Vec<_>>(), ["advisor"]);
    assert!(tool_prefixes_to_strip(&json!(["tools."])).is_empty());
    assert!(tool_prefixes_to_strip(&Value::Null).is_empty());
    assert!(tool_prefixes_to_strip(&json!([42, null])).is_empty());
}

// js: tool-sanitize.test.js:29
#[test]
fn strips_advisor_tool_reads_the_account_entry() {
    assert!(strips_advisor_tool(&json!(["metadata", "tools.advisor"])));
    assert!(strips_advisor_tool(&json!(["tools.advisor_2026"])));
    assert!(!strips_advisor_tool(&json!(["tools.web_search"])));
    assert!(!strips_advisor_tool(&json!(["metadata"])));
    assert!(!strips_advisor_tool(&Value::Null));
}

// js: tool-sanitize.test.js:38
#[test]
fn the_advisor_entry_leaves_and_every_other_tool_stays() {
    let messages = json!([{"role": "user", "content": "hi"}]);
    let out = run(json!({"model": "m", "tools": [bash(), advisor()], "messages": messages}));
    assert_eq!(out["tools"], json!([bash()]));
    assert_eq!(out["messages"], messages);
}

// js: tool-sanitize.test.js:44
#[test]
fn the_tools_breakpoint_moves_to_the_last_tool_left() {
    let out = run(json!({"model": "m", "tools": [bash(), with_breakpoint(advisor())], "messages": []}));
    assert_eq!(out["tools"], json!([with_breakpoint(bash())]));
}

// js: tool-sanitize.test.js:49
#[test]
fn tool_choice_naming_the_dropped_tool_goes_and_others_stay() {
    let choose =
        |choice: Value| run(json!({"model": "m", "tools": [bash(), advisor()], "tool_choice": choice, "messages": []}));
    assert!(choose(json!({"type": "tool", "name": "advisor"})).get("tool_choice").is_none());
    let other = json!({"type": "tool", "name": "Bash"});
    assert_eq!(choose(other.clone())["tool_choice"], other);
    assert_eq!(choose(json!({"type": "auto"}))["tool_choice"], json!({"type": "auto"}));
}

// js: tool-sanitize.test.js:58
#[test]
fn a_body_whose_only_tool_leaves_loses_tools_and_tool_choice() {
    let out = run(json!({"model": "m", "tools": [advisor()], "tool_choice": {"type": "any"}, "messages": []}));
    assert!(out.get("tools").is_none());
    assert!(out.get("tool_choice").is_none());
}

fn call(id: &str, name: &str) -> Value {
    json!({"type": "server_tool_use", "id": id, "name": name, "input": {}})
}

fn advice(id: &str, text: &str) -> Value {
    json!({"type": "advisor_tool_result", "tool_use_id": id, "content": {"type": "advisor_result", "text": text}})
}

// js: tool-sanitize.test.js:64
#[test]
fn the_advisor_history_leaves_with_the_tool() {
    let bash_call =
        with_breakpoint(json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}));
    let bash_result =
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "a b"}]});
    let ask = json!({"type": "text", "text": "Let me ask."});
    let out = run(json!({"model": "m", "tools": [bash(), advisor()], "messages": [
        {"role": "user", "content": "plan it"},
        {"role": "assistant", "content": [ask, call("srvtoolu_1", "advisor"), advice("srvtoolu_1", "do X"), bash_call]},
        bash_result,
        {"role": "assistant", "content": [with_breakpoint(call("srvtoolu_2", "advisor")), advice("srvtoolu_2", "ok")]},
    ]}));
    assert_eq!(
        out["messages"],
        json!([
            {"role": "user", "content": "plan it"},
            {"role": "assistant", "content": [ask, bash_call]},
            bash_result,
        ]),
        "a message left empty is dropped, not sent with an empty array"
    );
}

// js: tool-sanitize.test.js:89
#[test]
fn the_breakpoint_on_a_dropped_history_block_moves_to_the_last_block_left() {
    let out = run(json!({"model": "m", "tools": [bash(), advisor()], "messages": [{"role": "assistant", "content": [
        {"type": "text", "text": "Asking."},
        call("srvtoolu_1", "advisor"),
        with_breakpoint(advice("srvtoolu_1", "x")),
    ]}]}));
    assert_eq!(out["messages"][0]["content"], json!([with_breakpoint(json!({"type": "text", "text": "Asking."}))]));
}

// js: tool-sanitize.test.js:100
#[test]
fn another_server_tool_and_its_result_are_not_the_dropped_tools_history() {
    let search = json!({"type": "web_search_20250305", "name": "web_search"});
    let history = json!([{"role": "assistant", "content": [
        {"type": "server_tool_use", "id": "srvtoolu_9", "name": "web_search", "input": {"query": "q"}},
        {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_9", "content": []},
        {"type": "text", "text": "found"},
    ]}]);
    let out = run(json!({"model": "m", "tools": [search, advisor()], "messages": history}));
    assert_eq!(out["tools"], json!([search]));
    assert_eq!(out["messages"], history);
}

// js: tool-sanitize.test.js:114
#[test]
fn nothing_to_drop_returns_the_same_buffer() {
    for value in [
        json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "m", "tools": [bash()], "messages": []}),
        json!({"model": "m", "tools": [bash()], "messages": [{"role": "user", "content": r#"type "advisor_20260301""#}]}),
        json!({"model": "m", "tools": [bash()], "messages": [{"role": "assistant", "content": [
            {"type": "server_tool_use", "id": "s", "name": "advisor", "input": {}},
        ]}]}),
    ] {
        untouched(buf(&value), MESSAGES, JSON_CT, &advisor_set());
    }
}

// js: tool-sanitize.test.js:129
#[test]
fn no_prefixes_another_path_or_an_unparseable_body_stay_untouched() {
    let body = buf(&json!({"model": "m", "tools": [bash(), advisor()], "messages": []}));
    untouched(body.clone(), MESSAGES, JSON_CT, &IndexSet::new());
    untouched(body.clone(), "/v1/models", JSON_CT, &advisor_set());
    untouched(body, MESSAGES, Some("text/plain"), &advisor_set());
    untouched(Bytes::from_static(br#"{"tools":[{"type":"advisor_20260301""#), MESSAGES, JSON_CT, &advisor_set());
}

// js: tool-sanitize.test.js:138
#[test]
fn a_tool_only_named_like_the_prefix_is_kept() {
    let body = buf(&json!({"model": "m", "tools": [bash(), {"type": "custom", "name": "advisor"}], "messages": []}));
    untouched(body, MESSAGES, JSON_CT, &advisor_set());
}

// js: tool-sanitize.test.js:143
#[test]
fn the_advisor_beta_token_leaves_the_header_and_the_others_stay() {
    let mut headers = Headers::from([(
        "anthropic-beta",
        "claude-code-20250219, advisor-tool-2026-03-01,interleaved-thinking-2025-05-14",
    )]);
    assert!(strip_tool_betas(&mut headers, &advisor_set()));
    assert_eq!(headers.get("anthropic-beta"), Some("claude-code-20250219,interleaved-thinking-2025-05-14"));
}

// js: tool-sanitize.test.js:149
#[test]
fn a_header_left_with_no_token_is_removed() {
    let mut only = Headers::from([("anthropic-beta", "advisor-tool-2026-03-01")]);
    assert!(strip_tool_betas(&mut only, &advisor_set()));
    assert!(!only.contains("anthropic-beta"));
    let mut other = Headers::from([("anthropic-beta", "claude-code-20250219")]);
    assert!(!strip_tool_betas(&mut other, &advisor_set()));
    assert_eq!(other.get("anthropic-beta"), Some("claude-code-20250219"));
    let mut none = Headers::new();
    assert!(!strip_tool_betas(&mut none, &advisor_set()));
    assert!(none.is_empty());
    let mut unlisted = Headers::from([("anthropic-beta", "advisor-tool-2026-03-01")]);
    assert!(!strip_tool_betas(&mut unlisted, &IndexSet::new()));
}
