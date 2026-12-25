use serde_json::{Value, json};

use super::*;
use crate::js::{self, stringify};

const OLD: &str = "4c39e915-eb47-450d-9bf4-4cbbcd049a08";
const NEW: &str = "11111111-2222-3333-4444-555555555555";

fn body(value: Value) -> Bytes {
    Bytes::from(stringify(&value))
}

fn patched(input: &Bytes, uuid: &str) -> Bytes {
    patch_account_uuid(input.clone().into(), Some(uuid)).whole()
}

fn parsed(buf: &[u8]) -> (Value, Value) {
    let parsed = js::parse_bytes(buf).unwrap();
    let inner = js::parse(parsed["metadata"]["user_id"].as_str().unwrap()).unwrap();
    (parsed, inner)
}

// js: account-uuid-rewrite.test.js:8
#[test]
fn patches_account_uuid_inside_metadata_user_id_same_length() {
    let input = body(json!({
        "model": "claude",
        "metadata": {"user_id": stringify(&json!({"device_id": "abc", "account_uuid": OLD, "x": 1}))},
    }));
    let out = patched(&input, NEW);
    assert_eq!(out.len(), input.len());
    let text = std::str::from_utf8(&out).unwrap();
    assert!(text.contains(NEW) && !text.contains(OLD));
    let (_, inner) = parsed(&out);
    assert_eq!(inner["account_uuid"], NEW);
    assert_eq!(inner["device_id"], "abc");
}

// js: account-uuid-rewrite.test.js:24
#[test]
fn does_not_touch_account_uuid_outside_metadata_user_id() {
    let input = body(json!({
        "messages": [{"role": "user", "content": format!(r#"here is some json: {{"account_uuid":"{OLD}"}}"#)}],
        "metadata": {"user_id": stringify(&json!({"account_uuid": OLD}))},
    }));
    let out = patched(&input, NEW);
    let (parsed, inner) = parsed(&out);
    assert_eq!(inner["account_uuid"], NEW);
    let content = parsed["messages"][0]["content"].as_str().unwrap();
    assert!(content.contains(OLD) && !content.contains(NEW));
}

// js: account-uuid-rewrite.test.js:37
#[test]
fn byte_by_byte_chunks_produce_the_same_result_as_one_shot() {
    let input = body(json!({
        "model": "claude",
        "big": "q".repeat(50_000),
        "metadata": {"user_id": stringify(&json!({"device_id": "d", "account_uuid": OLD}))},
        "messages": [{"role": "user", "content": format!(r#"not me: account_uuid":"{OLD}""#)}],
    }));
    let in_bytes: Parts = (0..input.len()).map(|i| input.slice(i..=i)).collect();
    let streamed = patch_account_uuid(in_bytes, Some(NEW)).whole();
    assert_eq!(streamed.len(), input.len());
    assert_eq!(streamed, patched(&input, NEW));
    let (parsed, inner) = parsed(&streamed);
    assert_eq!(inner["account_uuid"], NEW);
    assert!(parsed["messages"][0]["content"].as_str().unwrap().contains(OLD));
}

// js: account-uuid-rewrite.test.js:56
#[test]
fn no_op_when_already_the_target_no_user_id_or_bad_uuid_length() {
    let inner = |uuid: &str| body(json!({"metadata": {"user_id": stringify(&json!({"account_uuid": uuid}))}}));
    let unchanged = |input: Bytes, uuid: &str| {
        assert!(patch_account_uuid(input.clone().into(), Some(uuid)).is_just(&input));
    };
    unchanged(inner(NEW), NEW);
    unchanged(Bytes::from_static(br#"{"hello":"world"}"#), NEW);
    unchanged(inner(OLD), "not-a-uuid");
}

/// Nearly every request is patched and held until its answer begins, for each attempt from the body as it came.
#[test]
fn a_patched_body_shares_the_bytes_around_the_uuid() {
    let inner = stringify(&json!({"device_id": "d", "account_uuid": OLD, "session_id": "s"}));
    let input = body(json!({"metadata": {"user_id": inner}, "messages": [{"content": "q".repeat(1 << 20)}]}));
    for uuid in [NEW, "99999999-2222-3333-4444-555555555555"] {
        let out = patch_account_uuid(input.clone().into(), Some(uuid));
        let own: usize = out.iter().filter(|part| !input.as_ptr_range().contains(&part.as_ptr())).map(Bytes::len).sum();
        assert_eq!(own, 36, "{uuid}");
        let text = String::from_utf8(out.whole().to_vec()).unwrap();
        assert_eq!(text, std::str::from_utf8(&input).unwrap().replace(OLD, uuid));
    }
}

/// Claude Code without a sign-in to claude.ai sends an empty one. The sample writes over what follows it.
#[test]
fn only_a_uuid_is_replaced() {
    for value in [
        "",
        "x",
        "4c39e915-eb47-450d-9bf4-4cbbcd049a08f",
        "4c39e915eb47450d9bf44cbbcd049a08",
        "not-hexadecimal-but-36-characters-!!",
        "\u{444}",
    ] {
        let user = stringify(&json!({"account_uuid": value, "session_id": OLD}));
        let input =
            body(json!({"metadata": {"user_id": user}, "messages": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]}));
        assert!(patch_account_uuid(input.clone().into(), Some(NEW)).is_just(&input), "{value:?}");
        // The body may end anywhere.
        for end in 0..input.len() {
            let cut = input.slice(..end);
            assert!(patch_account_uuid(cut.clone().into(), Some(NEW)).is_just(&cut));
        }
    }
}
