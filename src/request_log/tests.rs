use std::cell::RefCell;

use super::*;

fn written(content_type: &str, max: u64, chunks: &[&[u8]]) -> String {
    let out = RefCell::new(Vec::new());
    let mut writer = BodyWriter::new(|b: &[u8]| out.borrow_mut().extend_from_slice(b), "B", Some(content_type), max);
    for chunk in chunks {
        writer.chunk(chunk);
    }
    writer.end();
    drop(writer);
    String::from_utf8_lossy(&out.into_inner()).into_owned()
}

#[test]
fn json_is_pretty_printed_and_streams_are_raw() {
    assert_eq!(written("application/json", 0, &[b"  {\"a\"", b":1}"]), "\n\n=== B ===\n{\n  \"a\": 1\n}");
    assert_eq!(written("text/event-stream", 0, &[b"{\"a\":1}"]), "\n\n=== B ===\n{\"a\":1}");
    assert_eq!(written("text/plain", 0, &[b"", b"plain {"]), "\n\n=== B ===\nplain {");
    assert_eq!(written("application/json", 0, &[b""]), "");
}

#[test]
fn a_body_past_the_cap_is_noted() {
    let out = written("text/plain", 4, &[b"abc", b"def", b"ghi"]);
    assert_eq!(out, "\n\n=== B ===\nabcd\n... truncated 5 bytes ...\n");
}
