use serde_json::{Value, json};

use super::*;
use crate::js::{stringify, stringify_indent};

fn digest_str(s: &str) -> Option<String> {
    conversation_digest(s.as_bytes())
}

fn digest(value: &Value) -> Option<String> {
    digest_str(&stringify(value))
}

/// The shape Claude Code sends: a system prompt, tools, then the message list.
fn turn(first: &str, rest: &[Value]) -> Value {
    let mut messages = vec![json!({"role": "user", "content": first})];
    messages.extend_from_slice(rest);
    json!({
        "model": "claude-opus-5",
        "system": [{"type": "text", "text": "you are a helpful assistant"}],
        "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
        "messages": messages,
    })
}

fn one_message(content: &str) -> Value {
    json!({"messages": [{"role": "user", "content": content}]})
}

// js: conversation.test.js:18
#[test]
fn the_digest_holds_while_the_transcript_grows_around_it() {
    let first = digest(&turn("build me a proxy", &[]));
    let mut later = turn(
        "build me a proxy",
        &[json!({"role": "assistant", "content": "on it"}), json!({"role": "user", "content": "now add tests"})],
    );
    later["system"] = json!([{"type": "text", "text": "a wholly different system prompt"}]);
    assert_eq!(digest(&later), first);
    assert!(first.is_some());
}

// js: conversation.test.js:33
#[test]
fn siblings_of_one_fan_out_are_told_apart() {
    let digests: std::collections::HashSet<_> =
        ["auth", "routing", "quota"].iter().map(|m| digest(&turn(&format!("review the {m} module"), &[]))).collect();
    assert_eq!(digests.len(), 3);
}

// js: conversation.test.js:43
#[test]
fn a_cache_control_marker_on_the_first_message_changes_the_digest_once() {
    let marked =
        digest(&json!({"messages": [{"role": "user", "content": "hi", "cache_control": {"type": "ephemeral"}}]}));
    assert_ne!(marked, digest(&one_message("hi")));
}

// js: conversation.test.js:52
#[test]
fn the_message_list_is_found_wherever_it_sits() {
    let message = json!([{"role": "user", "content": "go"}]);
    let after = digest(&json!({"model": "claude-opus-5", "system": "x", "messages": message}));
    let before = digest(&json!({"messages": message, "system": "x", "model": "claude-opus-5"}));
    assert_eq!(before, after);
}

// js: conversation.test.js:58
#[test]
fn a_messages_key_nested_in_a_tool_schema_is_not_the_list() {
    let decoy = digest(&json!({
        "tools": [{"name": "t", "input_schema": {"properties": {"messages": [{"role": "user", "content": "DECOY"}]}}}],
        "messages": [{"role": "user", "content": "go"}],
    }));
    assert_eq!(decoy, digest(&one_message("go")));
}

// js: conversation.test.js:66
#[test]
fn json_metacharacters_inside_strings_do_not_end_the_element_early() {
    let text = "a, b] c} d\\\" e";
    let tricky =
        digest(&json!({"messages": [{"role": "user", "content": text}, {"role": "assistant", "content": "x"}]}));
    assert_eq!(tricky, digest(&one_message(text)));
    assert_ne!(tricky, digest(&one_message("a, b] c} d\\\" f")));
}

// js: conversation.test.js:76
#[test]
fn a_nested_content_array_is_part_of_the_opening() {
    let with = |t: &str| {
        digest(&json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": t}]},
            {"role": "assistant", "content": "x"},
        ]}))
    };
    assert_ne!(with("alpha"), with("beta"));
}

// js: conversation.test.js:82
#[test]
fn a_repeated_messages_key_is_read_as_its_first_occurrence() {
    let twice = r#"{"messages":[{"role":"user","content":"first"}],"messages":[{"role":"user","content":"second"}]}"#;
    assert_eq!(digest_str(twice), digest(&one_message("first")));
}

// js: conversation.test.js:92
#[test]
fn a_body_that_names_no_conversation_digests_to_none() {
    assert_eq!(digest(&json!({"model": "gpt-6", "input": "hello", "instructions": "be nice"})), None);
    assert_eq!(digest(&json!({"messages": []})), None);
    assert_eq!(digest_str(r#"{"messages": [   ]}"#), None);
    assert_eq!(digest_str(r#"{"messages":[{"role":"user""#), None);
    assert_eq!(digest_str("[1,2,3]"), None);
    assert_eq!(conversation_digest(b""), None);
}

// js: conversation.test.js:106
#[test]
fn a_single_message_list_closes_on_the_array_bracket() {
    let only = digest(&one_message("go"));
    assert!(only.is_some());
    let longer =
        digest(&json!({"messages": [{"role": "user", "content": "go"}, {"role": "assistant", "content": "x"}]}));
    assert_eq!(only, longer);
}

// js: conversation.test.js:115
#[test]
fn a_pretty_printed_body_is_stable_from_its_first_turn_to_its_second() {
    let with_turns = |n: usize| {
        let mut messages = vec![json!({"role": "user", "content": "the opening"})];
        messages.extend((0..n).map(|i| json!({"role": "assistant", "content": format!("turn {i}")})));
        json!({"model": "claude-opus-5", "messages": messages})
    };
    for indent in [0, 2, 4] {
        let digests: std::collections::HashSet<_> =
            [0, 1, 2, 5].iter().map(|n| digest_str(&stringify_indent(&with_turns(*n), indent))).collect();
        assert_eq!(digests.len(), 1, "indent {indent}");
    }
    // A tab indent: one space per level, each then made a tab.
    let tabbed = |n: usize| {
        let spaced = stringify_indent(&with_turns(n), 1);
        let lines = spaced.lines().map(|line| {
            let text = line.trim_start_matches(' ');
            format!("{}{text}", "\t".repeat(line.len() - text.len()))
        });
        lines.collect::<Vec<_>>().join("\n")
    };
    let digests: std::collections::HashSet<_> = [0, 1, 2, 5].iter().map(|n| digest_str(&tabbed(*n))).collect();
    assert_eq!(digests.len(), 1);
}

// js: conversation.test.js:132
#[test]
fn a_huge_opening_is_bounded_in_what_it_costs_to_read() {
    let huge = |tail: &str| digest(&one_message(&format!("{}{tail}", "x".repeat(MAX_CONVERSATION_BYTES))));
    assert_eq!(huge("a"), huge("aa"));
    assert_ne!(huge("a"), digest(&one_message(&"y".repeat(MAX_CONVERSATION_BYTES))));
}

// js: conversation.test.js:142
#[test]
fn a_body_with_no_message_list_is_given_up_on() {
    let big = stringify(&json!({"model": "gpt-6", "instructions": "be nice", "input": "x".repeat(4 * 1024 * 1024)}));
    assert!(big.len() > MAX_SCAN_PREFIX_BYTES * 3);
    assert_eq!(digest_str(&big), None);
}

// js: conversation.test.js:151
#[test]
fn a_message_list_that_opens_past_the_search_bound_yields_no_digest() {
    let late = |pad: usize| {
        digest(
            &json!({"model": "claude-opus-5", "system": "x".repeat(pad), "messages": [{"role": "user", "content": "go"}]}),
        )
    };
    assert_eq!(late(MAX_SCAN_PREFIX_BYTES), None);
    assert!(late(1024).is_some());
    assert_eq!(late(1024), digest(&one_message("go")));
}

// js: conversation.test.js:162
#[test]
fn pin_key_for_narrows_a_session_and_degrades_to_it() {
    let sid = "090efd2c-7026-4c6a-9e51-8a075c51327d";
    let key = |s: Option<&str>, body: Value| pin_key_for(s, digest(&body).as_deref());
    let a = key(Some(sid), turn("task one", &[]));
    let b = key(Some(sid), turn("task two", &[]));
    assert_ne!(a, b);
    assert!(a.is_some_and(|a| a.starts_with(&format!("{sid}/"))));
    assert_eq!(key(Some(sid), json!({"input": "hi"})).as_deref(), Some(sid));
    assert_eq!(key(None, turn("task one", &[])), None);
}

// js: conversation.test.js:174
#[test]
fn a_pin_key_fits_the_bound_of_the_tracker() {
    // Past its bound the tracker cuts a key short, which would merge conversations.
    use crate::session_tracker::{MAX_KEY_LENGTH, MAX_SESSION_ID_LENGTH};
    let session = "x".repeat(MAX_SESSION_ID_LENGTH);
    let longest = pin_key_for(Some(&session), digest(&turn("task one", &[])).as_deref()).unwrap();
    assert!(longest.len() > MAX_SESSION_ID_LENGTH && longest.len() <= MAX_KEY_LENGTH, "{}", longest.len());
}

#[test]
fn stray_closers_do_not_underflow() {
    assert_eq!(digest_str("}}]]{\"messages\":[1]}"), None);
    assert_eq!(conversation_digest(b"]"), None);
}
