use serde_json::{Value, json};

use super::*;

fn parts(read: u32, written: u32, input: u32) -> Value {
    json!({"cache_read_input_tokens": read, "cache_creation_input_tokens": written, "input_tokens": input})
}

// js: activity-cache-usage.test.js:11
#[test]
fn the_label_rounds_to_k_and_reads_a_missing_figure_as_zero() {
    assert_eq!(cache_usage_label(&parts(180_400, 2_600, 1_200)), "cache r180k w3k in1k");
    assert_eq!(cache_usage_label(&json!({"input_tokens": 7, "output_tokens": 3})), "cache r0 w0 in7");
    assert_eq!(cache_usage_label(&json!({"cache_read_input_tokens": "x", "input_tokens": -4})), "cache r0 w0 in0");
}

// js: activity-cache-usage.test.js:17
#[test]
fn no_usage_no_label() {
    assert_eq!(cache_usage_label(&Value::Null), "");
    assert_eq!(cache_usage_label(&json!({})), "");
}

// js: activity-cache-usage.test.js:23
#[test]
fn the_state_follows_the_share_read_from_the_cache() {
    assert_eq!(cache_usage_state(&parts(90, 5, 5)), "hit");
    assert_eq!(cache_usage_state(&parts(89, 6, 5)), "partial");
    assert_eq!(cache_usage_state(&parts(50, 50, 0)), "partial");
    assert_eq!(cache_usage_state(&parts(49, 51, 0)), "miss");
    assert_eq!(cache_usage_state(&json!({"input_tokens": 100})), "none", "no cache use is not a miss");
    assert_eq!(cache_usage_label(&parts(0, 180_000, 1_000)), "cache r0 w180k in1k MISS");
    assert!(!cache_usage_label(&json!({"input_tokens": 100})).contains("MISS"));
}
