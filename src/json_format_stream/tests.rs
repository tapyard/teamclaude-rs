use serde_json::{Value, json};

use super::*;
use crate::js::{stringify, stringify_indent};

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap()
}

fn fmt(value: &Value) -> String {
    text(JsonStreamFormatter::default().push(stringify(value).as_bytes()))
}

// js: json-format-stream.test.js:11
#[test]
fn streaming_format_matches_json_stringify_with_indent() {
    for value in [
        json!({"a": 1, "b": "two", "c": [1, 2, 3], "d": {"e": true, "f": null}}),
        json!([]),
        json!({}),
        json!({"empty": {}, "arr": [], "nested": {"x": [{"y": 1}]}}),
        json!({"with spaces": "and : colons, commas {}[] inside", "n": -3.14e10}),
        json!("a bare string"),
        json!(42),
        json!([{"a": 1}, {"b": 2}]),
    ] {
        assert_eq!(fmt(&value), stringify_indent(&value, 2), "{value}");
    }
}

// js: json-format-stream.test.js:27
#[test]
fn the_result_is_identical_however_the_input_is_chunked() {
    let value = json!({"metadata": {"user_id": "x", "items": [1, 2, {"deep": "value, with comma"}]}, "list": [true, false, null]});
    let mut formatter = JsonStreamFormatter::default();
    let mut out = Vec::new();
    for b in stringify(&value).as_bytes() {
        out.extend(formatter.push(&[*b]));
    }
    assert_eq!(text(out), stringify_indent(&value, 2));
}

// js: json-format-stream.test.js:39
#[test]
fn strings_with_braces_quotes_and_escapes_are_copied_verbatim() {
    let value = json!({"s": "he said \"{ , : }\" and \\ backslash", "t": "tab\tnewline\n"});
    assert_eq!(fmt(&value), stringify_indent(&value, 2));
}

// js: json-format-stream.test.js:44
#[test]
fn existing_white_space_is_normalized_away() {
    let messy = b"{  \"a\" :\n\t1 ,   \"b\":[ 2,3 ]  }";
    assert_eq!(text(JsonStreamFormatter::default().push(messy)), stringify_indent(&json!({"a": 1, "b": [2, 3]}), 2));
}

// js: json-format-stream.test.js:50
#[test]
fn more_closers_than_openers_never_fails() {
    let mut formatter = JsonStreamFormatter::default();
    let out = text(formatter.push(br#"{"a":1}}}]"#));
    assert_eq!(formatter.depth, 0);
    assert!(out.contains(r#""a": 1"#));
}

#[test]
fn indentation_stops_growing_past_the_bound() {
    let out = JsonStreamFormatter::default().push(&[b'['; 10_000]);
    assert!(out.len() < 10_000 * (2 * MAX_INDENT_DEPTH + 2));
}
