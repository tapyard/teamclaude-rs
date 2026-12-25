//! `JSON.parse` and `JSON.stringify`. Files and replies have to match the sample byte for byte, so output goes
//! through this writer and never through `serde_json::to_string`.

use serde_json::{Map, Value};

use super::number;
use crate::error::Error;

/// `JSON.stringify(value)`.
pub fn stringify(value: &Value) -> String {
    stringify_indent(value, 0)
}

/// `JSON.stringify(value, null, indent)`.
pub fn stringify_indent(value: &Value, indent: usize) -> String {
    let mut out = String::new();
    write_value(&mut out, value, &" ".repeat(indent.min(10)), 0);
    out
}

fn write_value(out: &mut String, value: &Value, pad: &str, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_text(n)),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            write_items(out, items.iter(), ('[', ']'), pad, depth, |out, item, depth| {
                write_value(out, item, pad, depth);
            });
        }
        Value::Object(map) => {
            write_items(out, js_order(map).into_iter(), ('{', '}'), pad, depth, |out, (key, item), depth| {
                write_string(out, key);
                out.push(':');
                if !pad.is_empty() {
                    out.push(' ');
                }
                write_value(out, item, pad, depth);
            });
        }
    }
}

fn write_items<T>(
    out: &mut String,
    items: impl ExactSizeIterator<Item = T>,
    (open, close): (char, char),
    pad: &str,
    depth: usize,
    mut write: impl FnMut(&mut String, T, usize),
) {
    out.push(open);
    let empty = items.len() == 0;
    let newline = |out: &mut String, depth: usize| {
        if !pad.is_empty() {
            out.push('\n');
            for _ in 0..depth {
                out.push_str(pad);
            }
        }
    };
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push(',');
        }
        newline(out, depth + 1);
        write(out, item, depth + 1);
    }
    if !empty {
        newline(out, depth);
    }
    out.push(close);
}

/// A JS object lists its integer-like keys first, ascending, whatever order they were added in.
pub fn js_order(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    if entries.iter().any(|(k, _)| array_index(k).is_some()) {
        entries.sort_by_key(|(k, _)| array_index(k).map_or((1, 0), |i| (0, i)));
    }
    entries
}

/// A key that JS takes for the index of an array.
pub(crate) fn array_index(key: &str) -> Option<u32> {
    if key.len() > 10 || !key.bytes().all(|b| b.is_ascii_digit()) || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    key.parse::<u32>().ok().filter(|i| *i != u32::MAX)
}

fn number_text(n: &serde_json::Number) -> String {
    // An integer past 2^53 is a rounded double in JS.
    match n.as_i64() {
        Some(i) if i.unsigned_abs() <= 1 << 53 => i.to_string(),
        _ => match n.as_f64() {
            Some(x) if x.is_finite() => number::to_string(x),
            _ => "null".into(),
        },
    }
}

/// `JSON.stringify(string)`, appended to `out`.
pub fn write_string(out: &mut String, s: &str) {
    out.push('"');
    let mut plain = 0;
    for (i, b) in s.bytes().enumerate() {
        let escape = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..=0x1f => "",
            _ => continue,
        };
        out.push_str(&s[plain..i]);
        if escape.is_empty() {
            out.push_str(&format!("\\u{b:04x}"));
        } else {
            out.push_str(escape);
        }
        plain = i + 1;
    }
    out.push_str(&s[plain..]);
    out.push('"');
}

/// `JSON.stringify(string)`.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    write_string(&mut out, s);
    out
}

/// `JSON.parse(text)`. Differences from V8: a lone surrogate escape becomes U+FFFD (a Rust string cannot hold
/// one), and nesting is limited to 127 levels.
pub fn parse(text: &str) -> Result<Value, Error> {
    match serde_json::from_str(text) {
        Ok(value) => Ok(value),
        Err(err) => {
            if text.contains("\\u")
                && let Some(fixed) = replace_lone_surrogates(text)
                && let Ok(value) = serde_json::from_str(&fixed)
            {
                return Ok(value);
            }
            Err(syntax_error(text, &err))
        }
    }
}

/// `JSON.parse(buffer.toString('utf8'))`.
pub fn parse_bytes(bytes: &[u8]) -> Result<Value, Error> {
    parse(&String::from_utf8_lossy(bytes))
}

/// The walk below works on a UTF-16 copy. A larger text is a request body, whose reader drops the message: it must not
/// cost several times its size.
const EXPLAINED_BYTES: usize = 1 << 20;

fn syntax_error(text: &str, err: &serde_json::Error) -> Error {
    // V8 takes what this parser refuses for its size: a number past every double, or nesting deeper than 127 levels.
    let explained = if text.len() <= EXPLAINED_BYTES { super::json_error::message(text) } else { None };
    let message = explained.unwrap_or_else(|| format!("cannot read this JSON: {err}"));
    Error::new(message).with_name("SyntaxError")
}

/// `text` with every `\uD8xx` escape that has no partner replaced by `�`, or `None` when there is none.
fn replace_lone_surrogates(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let unit = |at: usize| -> Option<u32> {
        if bytes.get(at) != Some(&b'\\') || bytes.get(at + 1) != Some(&b'u') {
            return None;
        }
        text.get(at + 2..at + 6).and_then(|h| u32::from_str_radix(h, 16).ok())
    };
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut from = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        match unit(i) {
            Some(0xd800..=0xdbff) if matches!(unit(i + 6), Some(0xdc00..=0xdfff)) => i += 12,
            Some(0xd800..=0xdfff) => {
                out.push_str(&text[from..i]);
                out.push_str("\\ufffd");
                changed = true;
                i += 6;
                from = i;
            }
            _ => i += 2,
        }
    }
    out.push_str(text.get(from..)?);
    changed.then_some(out)
}
