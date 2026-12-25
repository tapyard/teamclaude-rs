use std::collections::HashSet;

use bytes::Bytes;
use serde_json::{Value, json};

use super::*;
use crate::js::{self, stringify};

mod tree;

const MESSAGES: &str = "/v1/messages";
const JSON_CT: Option<&str> = Some("application/json");

fn buf(value: &Value) -> Bytes {
    Bytes::from(stringify(value))
}

fn parse(body: &[u8]) -> Value {
    js::parse_bytes(body).unwrap()
}

fn run_at(value: Value, url: &str) -> Value {
    parse(&sanitize_tool_pairs(buf(&value), url, JSON_CT).whole())
}

fn run(value: Value) -> Value {
    run_at(value, MESSAGES)
}

/// The very same buffer came back.
fn untouched(input: Bytes, url: &str, content_type: Option<&str>) {
    assert!(sanitize_tool_pairs(input.clone(), url, content_type).is_just(&input));
}

fn ids_of(message: Option<&Value>, kind: &str, key: &str) -> HashSet<String> {
    let content = message.and_then(|m| m["content"].as_array()).cloned().unwrap_or_default();
    content.iter().filter(|b| b["type"] == kind).filter_map(|b| b[key].as_str().map(str::to_string)).collect()
}

/// Anthropic's rule, positionally.
fn is_paired(body: &Value) -> bool {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    (0..messages.len()).all(|i| {
        let next = ids_of(messages.get(i + 1), "tool_result", "tool_use_id");
        let prev = ids_of(i.checked_sub(1).and_then(|p| messages.get(p)), "tool_use", "id");
        messages[i]["content"].as_array().into_iter().flatten().all(|b| {
            !(b["type"] == "tool_use" && !next.contains(b["id"].as_str().unwrap()))
                && !(b["type"] == "tool_result" && !prev.contains(b["tool_use_id"].as_str().unwrap()))
        })
    })
}

fn roles(body: &Value) -> Vec<String> {
    body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap().to_string()).collect()
}

fn roles_alternate(body: &Value) -> bool {
    roles(body).windows(2).all(|w| w[0] != w[1])
}

fn tool_use(id: &str, name: &str) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": {}})
}

fn result(id: &str, content: &str) -> Value {
    json!({"type": "tool_result", "tool_use_id": id, "content": content})
}

// js: tool-pair-sanitize.test.js:41
#[test]
fn strips_a_tail_tool_use_that_has_no_tool_result_and_drops_the_emptied_turn() {
    let body = run(json!({"model": "claude", "messages": [
        {"role": "user", "content": "do the thing"},
        {"role": "assistant", "content": [tool_use("toolu_a", "a"), tool_use("toolu_b", "b")]},
    ]}));
    assert!(is_paired(&body));
    assert_eq!(roles(&body), ["user"]);
}

// js: tool-pair-sanitize.test.js:58
#[test]
fn a_tool_free_body_is_a_same_buffer_no_op() {
    let original = buf(&json!({"model": "claude", "messages": [
        {"role": "user", "content": "just a plain question"},
        {"role": "assistant", "content": [{"type": "text", "text": "a plain answer"}]},
    ]}));
    untouched(original, MESSAGES, JSON_CT);
}

// js: tool-pair-sanitize.test.js:69
#[test]
fn a_well_formed_body_is_returned_as_the_same_buffer() {
    let original = buf(&json!({"model": "claude", "messages": [
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": [tool_use("toolu_ok", "a")]},
        {"role": "user", "content": [result("toolu_ok", "done")]},
        {"role": "assistant", "content": "all set"},
    ]}));
    untouched(original, MESSAGES, JSON_CT);
}

// js: tool-pair-sanitize.test.js:82
#[test]
fn removes_a_dangling_tool_result_and_keeps_sibling_content() {
    let body = run(json!({"model": "claude", "messages": [
        {"role": "user", "content": [result("toolu_missing", "orphan"), {"type": "text", "text": "and here is my next ask"}]},
    ]}));
    assert!(is_paired(&body));
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert!(body["messages"][0]["content"].as_array().unwrap().iter().any(|b| b["type"] == "text"));
}

// js: tool-pair-sanitize.test.js:98
#[test]
fn an_orphan_alongside_real_content_drops_only_the_orphan() {
    let body = run(json!({"model": "claude", "messages": [
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": [{"type": "text", "text": "let me check"}, tool_use("toolu_dead", "a")]},
    ]}));
    assert!(is_paired(&body));
    assert_eq!(body["messages"][1]["content"], json!([{"type": "text", "text": "let me check"}]));
}

// js: tool-pair-sanitize.test.js:115
#[test]
fn dropping_a_whole_message_coalesces_same_role_neighbors() {
    let body = run(json!({"model": "claude", "messages": [
        {"role": "user", "content": "start"},
        {"role": "assistant", "content": [{"type": "text", "text": "first"}]},
        {"role": "user", "content": [result("toolu_gone", "x")]},
        {"role": "assistant", "content": [{"type": "text", "text": "second"}]},
    ]}));
    assert!(is_paired(&body));
    assert!(roles_alternate(&body));
    assert_eq!(roles(&body).iter().filter(|r| *r == "assistant").count(), 1);
}

fn orphan_body() -> Value {
    json!({"model": "x", "messages": [{"role": "assistant", "content": [tool_use("toolu_z", "a")]}]})
}

// js: tool-pair-sanitize.test.js:131
#[test]
fn leaves_other_paths_non_json_and_unparseable_bodies_untouched() {
    untouched(buf(&orphan_body()), "/v1/complete", JSON_CT);
    untouched(Bytes::from_static(b"not json at all"), MESSAGES, JSON_CT);
    untouched(buf(&orphan_body()), MESSAGES, Some("text/plain"));
}

// js: tool-pair-sanitize.test.js:141
#[test]
fn also_covers_count_tokens() {
    assert!(is_paired(&run_at(orphan_body(), "/v1/messages/count_tokens")));
}

// js: tool-pair-sanitize.test.js:149
#[test]
fn strips_a_separated_pair() {
    let body = run(json!({"model": "claude", "messages": [
        {"role": "user", "content": "start"},
        {"role": "assistant", "content": [{"type": "text", "text": "ok"}]},
        {"role": "assistant", "content": [tool_use("toolu_gap", "noop")]},
        {"role": "user", "content": "unrelated next turn"},
        {"role": "user", "content": [result("toolu_gap", "late")]},
    ]}));
    assert!(is_paired(&body));
    assert!(roles_alternate(&body));
    assert!(!stringify(&body).contains("toolu_gap"));
}

// js: tool-pair-sanitize.test.js:169
#[test]
fn dropping_one_turn_exposes_the_next_orphan_and_keeps_the_valid_pair() {
    let body = run(json!({"model": "claude", "messages": [
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": [tool_use("toolu_A", "a")]},
        {"role": "user", "content": [result("toolu_A", "ra")]},
        {"role": "assistant", "content": [tool_use("toolu_B", "b")]},
        {"role": "user", "content": "chatter"},
        {"role": "user", "content": [result("toolu_B", "rb late")]},
    ]}));
    assert!(is_paired(&body));
    assert!(roles_alternate(&body));
    assert!(stringify(&body).contains("toolu_A"));
    assert!(!stringify(&body).contains("toolu_B"));
}

fn continue_thread() -> Value {
    json!({"type": "continue", "previous_message_id": "msg_prev"})
}

fn thread_result() -> Value {
    json!({"role": "user", "content": [result("toolu_thread", "done")]})
}

fn reminder() -> Value {
    json!({"role": "system", "content": [{"type": "text", "text": "a mid-conversation reminder"}]})
}

fn threaded(thread: Option<Value>, messages: Vec<Value>) -> Value {
    let mut body = json!({"model": "claude"});
    if let Some(thread) = thread {
        body["thread"] = thread;
    }
    body["messages"] = Value::Array(messages);
    body
}

// js: tool-pair-sanitize.test.js:197
#[test]
fn a_thread_continue_keeps_the_tool_result_its_thread_grounds() {
    untouched(buf(&threaded(Some(continue_thread()), vec![thread_result()])), MESSAGES, JSON_CT);
}

// js: tool-pair-sanitize.test.js:202
#[test]
fn a_thread_continue_is_not_left_opening_on_its_system_turn() {
    let original = buf(&threaded(Some(continue_thread()), vec![thread_result(), reminder()]));
    assert_eq!(roles(&parse(&original)), ["user", "system"]);
    untouched(original, MESSAGES, JSON_CT);
}

// js: tool-pair-sanitize.test.js:212
#[test]
fn a_create_and_a_body_with_no_thread_are_still_repaired() {
    for thread in [None, Some(json!({"type": "create"})), Some(json!({})), Some(json!("continue")), Some(Value::Null)] {
        let body = run(threaded(thread.clone(), vec![thread_result(), reminder()]));
        assert!(is_paired(&body), "{thread:?}");
        assert!(!stringify(&body).contains("toolu_thread"), "{thread:?}");
    }
}

// js: tool-pair-sanitize.test.js:222
#[test]
fn a_thread_continue_is_forwarded_as_sent_past_its_first_message_too() {
    let directive = json!({"role": "system", "content": [], "output_config": {"effort": "high"}});
    let lost = json!({"role": "assistant", "content": [tool_use("toolu_lost", "noop")]});
    let next = json!({"role": "user", "content": "no result for it"});
    let delta = vec![thread_result(), directive, lost.clone(), next.clone()];
    untouched(buf(&threaded(Some(continue_thread()), delta)), MESSAGES, JSON_CT);

    let resent = run(threaded(
        Some(json!({"type": "create"})),
        vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": [tool_use("toolu_thread", "noop")]}),
            thread_result(),
            lost,
            next,
        ],
    ));
    assert!(is_paired(&resent));
    assert!(stringify(&resent).contains("toolu_thread"));
    assert!(!stringify(&resent).contains("toolu_lost"));
}

// js: tool-pair-sanitize.test.js:245
#[test]
fn a_thread_continue_is_kept_on_count_tokens_as_well() {
    let original = buf(&threaded(Some(continue_thread()), vec![thread_result(), reminder()]));
    untouched(original, "/v1/messages/count_tokens", JSON_CT);
}

/// Reading along finds an orphan exactly where the walk over the tree does, and the repaired text is what the pruned
/// tree is written as, in whatever spelling the body came.
#[test]
fn a_body_is_left_as_it_came_or_becomes_what_the_pruned_tree_is_written_as() {
    let mut state = 7_u32;
    let mut pick = |n: u32| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 16) % n
    };
    let (mut paired, mut pruned) = (0, 0);
    for _ in 0..4000 {
        // Mostly a proper exchange, with something odd now and then.
        let messages: Vec<Value> = (0..1 + pick(6))
            .map(|i| {
                let id = json!(format!("t{}", if pick(12) == 0 { 9 } else { i / 2 }));
                let call = json!({"type": "tool_use", "id": id, "input": {"type": "tool_result", "tool_use_id": "x"}});
                let block = match pick(30) {
                    0 => json!("text"),
                    1 => json!({"type": "tool_use", "id": 5}),
                    2 => json!({"type": ["tool_use"], "id": id}),
                    3 => json!({"tool_use_id": id}),
                    _ if i % 2 == 0 => call,
                    _ => {
                        json!({"type": "tool_result", "tool_use_id": id, "content": [{"type": "tool_use", "id": "y"}]})
                    }
                };
                let content = match pick(24) {
                    0 => json!([]),
                    1 => json!("tool_use"),
                    2 => json!({"0": block}),
                    3 => json!([block, block]),
                    _ => json!([{"type": "text", "text": "x"}, block]),
                };
                match pick(40) {
                    0 => content,
                    1 => json!(null),
                    2 => json!({"role": "user"}),
                    _ => json!({"content": content, "role": if i % 2 == 0 { "assistant" } else { "user" }}),
                }
            })
            .collect();
        let body = stringify(&json!({"model": "m", "messages": messages, "tools": [1.5, true, "tool_use"]}));
        let mut kept = messages.clone();
        let nothing = !tree::prune_orphans(&mut kept);
        assert_eq!(serde_json::from_str::<Paired>(&body).is_ok(), nothing, "{body}");
        *if nothing { &mut paired } else { &mut pruned } += 1;
        let expected = stringify(&json!({"model": "m", "messages": kept, "tools": [1.5, true, "tool_use"]}));
        let input = Bytes::from(body.clone());
        assert_eq!(text::repaired(&input).unwrap().is_none(), nothing, "{body}");
        let spaced = Bytes::from(body.replace(':', ": "));
        assert_eq!(text::repaired(&spaced).err(), Some(text::OtherSpelling));
        for input in [input, spaced] {
            let expected = if nothing { input.clone() } else { expected.clone().into() };
            assert_eq!(sanitize_tool_pairs(input, MESSAGES, JSON_CT).whole(), expected, "{body}");
        }
    }
    assert!(paired > 500 && pruned > 500, "{paired} and {pruned}");
}

/// An orphan stays in the conversation for good, and the body is held until its answer begins.
#[test]
fn a_repaired_body_shares_what_stays_with_the_one_that_came() {
    let mut messages = vec![json!({"role": "user", "content": "go"})];
    for i in 0..200 {
        let id = format!("t{i}");
        messages.push(json!({"role": "assistant", "content": [tool_use(&id, "Read")]}));
        let text = "source \"text\"\n".repeat(400);
        messages
            .push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": text}]}));
    }
    messages.insert(1, json!({"role": "assistant", "content": [tool_use("lost", "Bash")]}));
    messages.insert(2, json!({"role": "user", "content": "go on"}));
    let input = buf(&json!({"model": "m", "messages": messages}));
    let out = sanitize_tool_pairs(input.clone(), MESSAGES, JSON_CT);
    let own: usize = out.iter().filter(|part| !input.as_ptr_range().contains(&part.as_ptr())).map(Bytes::len).sum();
    assert!(own < 100, "{own}");
    // The two turns of the user that met became one.
    assert!(tree::prune_orphans(&mut messages));
    assert_eq!(out.whole(), buf(&json!({"model": "m", "messages": messages})));
}

/// Only then are the ranges that stay what the sample would write.
#[test]
fn a_text_is_edited_only_in_the_spelling_of_json_stringify() {
    let body = |value: &str| {
        Bytes::from(format!(
            r#"{{"a":{value},"messages":[{{"content":[{{"type":"tool_use","id":"x"}}]}},{{"role":""}}]}}"#
        ))
    };
    for value in [
        r#""é😀\"\\\b\f\n\r\t\u0000\u001f\ud83d""#,
        r#""\ude00\ud83d""#,
        "\"/\u{7f}\u{2028}\"",
        "0",
        "-1",
        "1.5",
        "1e+21",
        "1e-7",
        "9007199254740992",
        "12345678901234567000",
        r#"{"1":0,"2":0,"10":0,"a":0,"01":0,"__proto__":0}"#,
        "[[],{},true,false,null]",
    ] {
        let out = text::repaired(&body(value)).unwrap_or_else(|_| panic!("{value}")).unwrap().whole();
        assert_eq!(out, format!(r#"{{"a":{value},"messages":[{{"role":""}}]}}"#), "{value}");
    }
    let many = |last: usize| {
        let keys: Vec<String> = (0..40).map(|i| format!("\"k{}\":0", if i == 39 { last } else { i })).collect();
        body(&format!("{{{}}}", keys.join(",")))
    };
    assert!(text::repaired(&many(39)).is_ok());
    for repeated in [0, 20, 38] {
        assert!(text::repaired(&many(repeated)).is_err(), "{repeated}");
    }
    for value in [
        r#""\u00e9""#,
        r#""\/""#,
        r#""\u000a""#,
        r#""\u001F""#,
        r#""\u0022""#,
        r#""\u007f""#,
        r#""\ud83d\ude00""#,
        r#""\ud83d\uDE00""#,
        "-0",
        "1.0",
        "1e3",
        "01",
        "1E400",
        "+1",
        "NaN",
        "Infinity",
        "9007199254740993",
        r#"{"2":0,"1":0}"#,
        r#"{"a":0,"1":0}"#,
        r#"{"1":0,"1":0}"#,
        r#"{"a":0,"a":0}"#,
        "[1, 2]",
        " 1",
        "[1,]",
        "{}}",
        "\"\t\"",
        "",
    ] {
        assert_eq!(text::repaired(&body(value)).err(), Some(text::OtherSpelling), "{value}");
    }
    // The body is one level itself.
    let deep = |levels: usize| body(&format!("{}{}", "[".repeat(levels), "]".repeat(levels)));
    let spaced = |body: Bytes| Bytes::from([&body[..], b" "].concat());
    for levels in [1, 90, 126] {
        let expected = format!(r#"{{"a":{}{},"messages":[{{"role":""}}]}}"#, "[".repeat(levels), "]".repeat(levels));
        for input in [deep(levels), spaced(deep(levels))] {
            assert_eq!(sanitize_tool_pairs(input, MESSAGES, JSON_CT).whole(), expected, "{levels}");
        }
    }
    for input in [deep(127), spaced(deep(127))] {
        untouched(input, MESSAGES, JSON_CT);
    }
    assert!(text::repaired(&deep(200)).is_err());
    untouched(deep(200), MESSAGES, JSON_CT);
    assert!(text::repaired(&Bytes::from_static(b"{\"a\":\"\xff\"}")).is_err());
}

#[test]
fn what_reads_differently_as_a_stream_is_read_whole() {
    let read = |body: &str| serde_json::from_str::<Paired>(body).is_ok();
    // The last of a repeated key counts, and an escaped one is the same key.
    assert!(!read(r#"{"messages":[],"messages":[{"content":[{"type":"text","type":"tool_use","id":"a"}]}]}"#));
    assert!(read(r#"{"messages":[{"content":[{"type":"tool_use","id":"a","type":"text"}]}]}"#));
    assert!(read(r#"{"messages":{"content":[]}, "a":1}"#));
    for body in ["", "[]", "{\"messages\":[]", "{} x", "1"] {
        assert!(!read(body), "{body}");
        untouched(Bytes::from(format!("{body}\"tool_use\"")), MESSAGES, JSON_CT);
    }
}

/// A tree takes 72 bytes for a value that is two in the body: past the bound the body goes on as it came.
#[test]
fn a_body_of_countless_values_is_not_made_a_tree() {
    let orphan = r#"{"role":"assistant","content":[{"type":"tool_use","id":"a"}]}"#;
    let body = |zeros: usize| Bytes::from(format!(r#"{{"messages":[{orphan}],"tools":[{}0]}}"#, "0,".repeat(zeros)));
    let within = body(990_000);
    assert_eq!(parse(&sanitize_tool_pairs(within, MESSAGES, JSON_CT).whole())["messages"], json!([]));
    untouched(body(1_000_000), MESSAGES, JSON_CT);
    // Only values count: a long text may hold any number of commas.
    let text = Bytes::from(format!(r#"{{"messages":[{orphan}],"system":"{}\"{}"}}"#, ",".repeat(2_000_000), "["));
    assert_eq!(parse(&sanitize_tool_pairs(text, MESSAGES, JSON_CT).whole())["messages"], json!([]));
}
