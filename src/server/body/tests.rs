use serde_json::{Value, json};

use super::*;
use crate::js;
use crate::provider::is_local_upstream;
use crate::server::forward::tests::kit::{AccountRef, account, api_key, oauth, pool};

const MESSAGES: &str = "/v1/messages";
const JSON: Option<&str> = Some("application/json");

fn bytes(value: &Value) -> Bytes {
    js::stringify(value).into()
}

fn parsed(body: &Bytes) -> Value {
    js::parse_bytes(body).unwrap()
}

/// Whether a rewrite left the body alone.
fn same_body(a: &Bytes, b: &Bytes) -> bool {
    Parts::from(a.clone()).is_just(b)
}

/// The running account of an entry.
fn running(entry: Value) -> AccountRef {
    account(&pool(json!([entry])), 0)
}

fn rewritten(body: &Bytes, account: &AccountRef) -> Bytes {
    account.with(|a| rewrite_request_body(body.clone(), a, MESSAGES, JSON)).whole()
}

// ── Fields and the model ─────────────────────────────────────

// js: strip-request-fields.test.js:14
// js: strip-request-fields.test.js:23
// js: strip-request-fields.test.js:35
// js: strip-request-fields.test.js:47
#[test]
fn top_level_fields_are_dropped_and_the_rest_stays() {
    for (body, fields, expected) in [
        (
            json!({"model": "claude-x", "context_management": {"enabled": true}, "messages": [{"role": "user"}]}),
            &["context_management"][..],
            json!({"model": "claude-x", "messages": [{"role": "user"}]}),
        ),
        (json!({"a": 1, "b": 2, "c": 3}), &["a", "c"], json!({"b": 2})),
        (
            json!({"tools": [{"context_management": 1}]}),
            &["context_management"],
            json!({"tools": [{"context_management": 1}]}),
        ),
        (json!({"context_management": null, "model": "m"}), &["context_management"], json!({"model": "m"})),
    ] {
        assert_eq!(parsed(&strip_body_fields(bytes(&body), fields)), expected);
    }
}

// js: strip-request-fields.test.js:30
// js: strip-request-fields.test.js:42
// js: third-party-backend.test.js:121
// js: third-party-backend.test.js:127
// js: third-party-backend.test.js:133
// js: third-party-backend.test.js:142
#[test]
fn a_body_with_nothing_to_change_is_the_same_bytes() {
    for body in [bytes(&json!({"model": "claude-x"})), Bytes::from_static(b"not json at all")] {
        assert!(same_body(&strip_body_fields(body.clone(), &["context_management"]), &body));
    }
    let map = json!({"claude-sonnet-4-6": "deepseek-v4-pro[1m]"});
    let mut bodies = vec![Bytes::from_static(b"not json at all"), bytes(&json!({"messages": []}))];
    for name in ["claude-opus-4-8", "constructor", "toString", "__proto__", "hasOwnProperty"] {
        bodies.push(bytes(&json!({"model": name, "max_tokens": 1})));
    }
    for body in bodies {
        assert!(same_body(&rewrite_model(body.clone(), &map), &body), "{body:?}");
    }
}

// js: third-party-backend.test.js:104
// js: third-party-backend.test.js:112
#[test]
fn a_mapped_model_is_renamed() {
    let map = json!({"claude-sonnet-4-6": "deepseek-v4-pro[1m]"});
    let body = bytes(&json!({"model": "claude-sonnet-4-6", "max_tokens": 10}));
    let out = rewrite_model(body.clone(), &map);
    assert_eq!(out, r#"{"model":"deepseek-v4-pro[1m]","max_tokens":10}"#);
    assert_ne!(out.len(), body.len());
}

// ── What a strict upstream takes ─────────────────────────────

fn claude() -> AccountRef {
    running(api_key("claude", json!({})))
}

fn relay() -> AccountRef {
    running(api_key("relay", json!({"upstream": "https://mirror.example"})))
}

fn scoped() -> Value {
    json!({"model": "claude-opus-5",
        "system": [{"type": "text", "text": "env", "cache_control": {"type": "ephemeral", "scope": "session"}},
            {"type": "text", "text": "project"}],
        "messages": [{"role": "user", "content": "hi"}]})
}

fn muse() -> AccountRef {
    running(api_key(
        "muse",
        json!({"upstream": "https://muse.example", "modelMap": {"claude-opus-5": "muse-opus-5"},
            "stripRequestFields": ["context_management", "cache_control.scope"]}),
    ))
}

// js: third-party-cache-control.test.js:38
// js: third-party-cache-control.test.js:64
#[test]
fn an_account_drops_the_subfields_it_names() {
    let mut body = scoped();
    body["context_management"] = json!({"edits": []});
    let out = parsed(&rewritten(&bytes(&body), &muse()));
    assert_eq!(out["model"], "muse-opus-5");
    let system = json!([{"type": "text", "text": "env", "cache_control": {"type": "ephemeral"}}, {"type": "text", "text": "project"}]);
    assert_eq!(out["system"], system);
    assert_eq!(out.get("context_management"), None);
    let plain = bytes(&json!({"model": "other-model", "messages": []}));
    assert!(same_body(&rewritten(&plain, &muse()), &plain));
}

fn tool_change() -> Value {
    json!({"model": "k3", "context_management": {"edits": []}, "messages": [
        {"role": "user", "content": "hi"},
        {"role": "system", "content": [
            {"type": "text", "text": "Tools became available: lookup"},
            {"type": "tool_addition", "tool": {"type": "tool_reference", "name": "lookup"},
                "cache_control": {"type": "ephemeral", "scope": "session"}}]}]})
}

// js: third-party-content-blocks.test.js:39
#[test]
fn a_dropped_block_hands_its_breakpoint_on() {
    let strict = running(api_key(
        "strict",
        json!({"upstream": "https://strict.example",
            "stripRequestFields": ["context_management", "cache_control.scope", "content.tool_addition"]}),
    ));
    let out = parsed(&rewritten(&bytes(&tool_change()), &strict));
    let left =
        json!([{"type": "text", "text": "Tools became available: lookup", "cache_control": {"type": "ephemeral"}}]);
    assert_eq!(out["messages"][1]["content"], left);
    assert_eq!(out.get("context_management"), None);
}

const FABLE: &str = "claude-fable-5-2";

fn with_advisor() -> Value {
    json!({"model": "claude-opus-5-5", "metadata": {"user_id": "user_x"}, "tools": [
            {"name": "Bash", "input_schema": {"type": "object"}},
            {"type": "advisor_20260301", "name": "advisor", "model": FABLE,
                "cache_control": {"type": "ephemeral", "scope": "global"}}],
        "messages": [{"role": "user", "content": "hi"}]})
}

// js: third-party-tools.test.js:34
#[test]
fn a_dropped_tool_does_too() {
    let bedrock = running(api_key(
        "bedrock",
        json!({"upstream": "https://bedrock.example/anthropic",
            "stripRequestFields": ["metadata", "tools.advisor", "cache_control.scope"]}),
    ));
    let out = parsed(&rewritten(&bytes(&with_advisor()), &bedrock));
    let left = json!([{"name": "Bash", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}]);
    assert_eq!(out["tools"], left);
    assert_eq!(out.get("metadata"), None);
}

// js: third-party-cache-control.test.js:50
// js: third-party-cache-control.test.js:57
// js: third-party-content-blocks.test.js:48
// js: third-party-content-blocks.test.js:54
// js: third-party-tools.test.js:42
#[test]
fn nobody_loses_anything_without_asking() {
    let other = running(api_key(
        "relay",
        json!({"upstream": "https://mirror.example", "stripRequestFields": ["content.tool_removal"]}),
    ));
    for account in [claude(), relay(), other] {
        for body in [scoped(), tool_change(), with_advisor()] {
            let body = bytes(&body);
            assert!(same_body(&rewritten(&body, &account), &body), "{account:?}");
        }
    }
}

// js: tool-pair-sanitize.test.js:252
#[test]
fn a_continue_after_a_tool_call_goes_out_as_it_came() {
    let body = bytes(&json!({"model": "claude",
        "thread": {"type": "continue", "previous_message_id": "msg_prev"},
        "messages": [
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_thread", "content": "done"}]},
            {"role": "system", "content": [{"type": "text", "text": "a mid-conversation reminder"}]}],
        "max_tokens": 100}));
    let account = running(oauth("a", json!({})));
    let out = account.with(|a| rewrite_request_body(body.clone(), a, "/v1/messages?beta=true", JSON));
    assert!(out.is_just(&body));
}

// ── Message threads ──────────────────────────────────────────

const URL: &str = "/v1/messages?beta=true";

fn threaded(thread: Value) -> Bytes {
    bytes(&json!({"model": "k3", "thread": thread, "messages": [{"role": "user"}]}))
}

fn continuing() -> Bytes {
    threaded(json!({"type": "continue", "previous_message_id": "msg_1"}))
}

fn refused(body: &Bytes, extra: Value, url: &str, fleet: Option<&str>, keeps: bool) -> bool {
    running(api_key("zen", extra)).with(|a| refuses_thread_continue(body, a, url, fleet, keeps))
}

fn zen() -> Value {
    json!({"upstream": "https://zen.example"})
}

// js: message-threads-refusal.test.js:25
// js: message-threads-refusal.test.js:31
// js: message-threads-refusal.test.js:35
// js: message-threads-refusal.test.js:116
// js: message-threads-refusal.test.js:120
// js: message-threads-refusal.test.js:126
#[test]
fn only_a_continue_is_refused() {
    for (body, expected) in [
        (continuing(), true),
        (threaded(json!({"type": "create"})), false),
        (bytes(&json!({"model": "k3", "messages": [{"role": "user"}]})), false),
        (Bytes::from_static(b"not json"), false),
        (Bytes::new(), false),
        (threaded(json!({})), false),
        (threaded(json!("continue")), false),
    ] {
        assert_eq!(refused(&body, zen(), URL, None, false), expected, "{body:?}");
    }
}

// js: message-threads-refusal.test.js:41
// js: message-threads-refusal.test.js:51
// js: message-threads-refusal.test.js:65
// js: message-threads-refusal.test.js:93
// js: message-threads-refusal.test.js:102
// js: message-threads-refusal.test.js:131
#[test]
fn and_only_where_the_upstream_keeps_no_threads() {
    let anthropic = Some("https://api.anthropic.com");
    let third = Some("https://zen.example");
    let at = |upstream: &str| json!({"upstream": upstream});
    for (extra, fleet, keeps, expected) in [
        (json!({}), None, false, false),
        (json!({}), anthropic, false, false),
        (json!({}), third, false, true),
        // The flag of the config speaks for the shared upstream, not for an account's own.
        (json!({}), third, true, false),
        (zen(), third, true, true),
        (json!({"messageThreads": true}), third, false, false),
        (json!({"provider": "codex", "upstream": "https://zen.example"}), None, false, false),
        (json!({"upstream": "https://zen.example", "messageThreads": true}), None, false, false),
        (at("https://api.anthropic.com"), None, false, false),
        (at("https://api.anthropic.com/v1"), None, false, false),
        (at("https://api.anthropic.com:443"), None, false, false),
        (at("https://api.deepseek.com/anthropic"), None, false, true),
        (at("not a url"), None, false, true),
    ] {
        assert_eq!(refused(&continuing(), extra.clone(), URL, fleet, keeps), expected, "{extra} {fleet:?} {keeps}");
    }
}

// js: message-threads-refusal.test.js:73
// js: message-threads-refusal.test.js:83
#[test]
fn and_only_for_a_completion_however_it_is_spelled() {
    for (url, expected) in [
        ("/v1/complete", false),
        ("/v1/messages/count_tokens", false),
        ("/v1/messages/batches", false),
        ("\\v1\\messages", true),
        ("/v1/%6d%65ssages", true),
        ("/v1/messages%2Fcount_tokens", false),
    ] {
        assert_eq!(refused(&continuing(), zen(), url, None, false), expected, "{url}");
    }
}

// js: local-ai-routing.test.js:114
#[test]
fn a_local_account_is_on_this_machine_and_keeps_no_threads() {
    let local = running(json!({"name": "local", "type": "apikey", "localAI": true, "priority": -10,
        "modelMap": {"local-qwen": "qwen"}}));
    local.with(|a| {
        assert_eq!(upstream_for(a, Some("https://api.anthropic.com")), "http://127.0.0.1");
        assert!(is_local_upstream(a));
        let body = bytes(&json!({"model": "local-qwen", "thread": {"type": "continue"}, "messages": []}));
        assert!(refuses_thread_continue(&body, a, MESSAGES, Some("https://relay.example"), true));
    });
}

// js: message-threads-routing.test.js:192
#[test]
fn a_request_names_the_message_it_continues() {
    let of = |body: Value| request_thread(&bytes(&body));
    let continues = |id: Option<&str>| Some(RequestThread { continues: id.map(str::to_string) });
    assert_eq!(of(json!({"messages": []})), None);
    assert_eq!(of(json!({"thread": {"type": "create"}})), continues(None));
    assert_eq!(of(json!({"thread": {"type": "continue", "previous_message_id": "msg_1"}})), continues(Some("msg_1")));
    let mentions = json!({"thread": {"type": "create"}, "messages": [{"role": "user", "content": "continue"}]});
    assert_eq!(of(mentions), continues(None));
    assert_eq!(of(json!({"thread": {"type": "continue"}})), continues(None));
    assert_eq!(request_thread(b"{\"thread\":\"continue\""), None);
    assert_eq!(request_thread(b""), None);
}
