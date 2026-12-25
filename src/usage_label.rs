//! The cache figures of one response, as the tail of an activity line (`src/usage-label.js`):
//! `cache r180k w3k in1k` is tokens read from the prompt cache, written to it, and sent uncached.

use serde_json::Value;

use crate::js;

/// A figure that is not a count reads as zero rather than as a number nobody sent.
fn count(n: &Value) -> f64 {
    n.as_f64().filter(|x| *x > 0.0).map_or(0.0, js::round)
}

/// 1000 and up in whole k.
fn k(n: &Value) -> String {
    let c = count(n);
    if c >= 1000.0 { format!("{}k", js::to_string(js::round(c / 1000.0))) } else { js::to_string(c) }
}

/// Share of the prompt read from the cache at or above which it held, and below which it missed.
const HIT_SHARE: f64 = 0.9;
const MISS_SHARE: f64 = 0.5;

/// Whether the cache held: `hit`, `partial`, `miss`, or `none` for a request that did not use it.
pub fn cache_usage_state(usage: &Value) -> &'static str {
    let read = count(&usage["cache_read_input_tokens"]);
    let written = count(&usage["cache_creation_input_tokens"]);
    if read == 0.0 && written == 0.0 {
        return "none";
    }
    let ratio = read / (read + written + count(&usage["input_tokens"]));
    if ratio >= HIT_SHARE {
        "hit"
    } else if ratio >= MISS_SHARE {
        "partial"
    } else {
        "miss"
    }
}

/// Empty when the response carried no usage. A miss ends with `MISS`, since the log files carry no colour.
pub fn cache_usage_label(usage: &Value) -> String {
    let empty = match usage {
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => true,
    };
    if empty {
        return String::new();
    }
    let label = format!(
        "cache r{} w{} in{}",
        k(&usage["cache_read_input_tokens"]),
        k(&usage["cache_creation_input_tokens"]),
        k(&usage["input_tokens"])
    );
    if cache_usage_state(usage) == "miss" { format!("{label} MISS") } else { label }
}

#[cfg(test)]
mod tests;
