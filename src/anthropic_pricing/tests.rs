use serde_json::{Value, json};

use super::*;

const MTOK: u64 = 1_000_000;
const UNKNOWN: &str = "claude-nonesuch-9";

fn both(extra: Value) -> Value {
    let mut usage = json!({"input_tokens": MTOK, "output_tokens": MTOK});
    for (key, value) in extra.as_object().into_iter().flatten() {
        usage[key] = value.clone();
    }
    usage
}

fn cents(model: &str, usage: Value) -> f64 {
    price_usage(Some(model), &usage).unwrap()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

// js: usage-limit-cost.test.js:10
#[test]
fn a_priced_model_costs_its_list_price_in_micro_dollars() {
    let usage = both(json!({"cache_read_input_tokens": 500_000, "server_tool_use": {"web_search_requests": 3}}));
    let listed = cents("claude-sonnet-5-5", usage.clone());
    assert_eq!(limit_cost_micro(Some("claude-sonnet-5-5"), &usage), js::round(listed * 10_000.0));
}

// js: usage-limit-cost.test.js:17
#[test]
fn an_unpriceable_reply_is_charged_the_dearest_rate_in_each_category() {
    for (usage, micro) in [
        (json!({"input_tokens": MTOK}), 15_000_000.0),
        (json!({"output_tokens": MTOK}), 75_000_000.0),
        (json!({"cache_read_input_tokens": MTOK}), 1_500_000.0),
        (json!({"cache_creation_input_tokens": MTOK}), 18_750_000.0),
        (
            json!({"cache_creation_input_tokens": MTOK, "cache_creation": {"ephemeral_1h_input_tokens": MTOK}}),
            30_000_000.0,
        ),
        (json!({"server_tool_use": {"web_search_requests": 2}}), 20_000.0),
    ] {
        assert_eq!(limit_cost_micro(Some(UNKNOWN), &usage), micro, "{usage}");
    }
}

// js: usage-limit-cost.test.js:31
#[test]
fn a_reply_the_caller_made_unpriceable_is_not_free() {
    let ceiling = limit_cost_micro(Some(UNKNOWN), &both(json!({})));
    let micro = |model: &str, extra: Value| limit_cost_micro(Some(model), &both(extra));
    assert_eq!(micro("claude-sonnet-5-5", json!({"service_tier": "priority"})), ceiling);
    assert_eq!(micro("claude-sonnet-5-5", json!({"speed": "fast"})), ceiling);
    assert_eq!(micro(UNKNOWN, json!({"service_tier": "batch"})), ceiling, "no batch discount on the charge");
    assert_eq!(micro(UNKNOWN, json!({"inference_geo": "us"})), js::round(ceiling * 1.1));
}

// js: usage-limit-cost.test.js:39
#[test]
fn a_reply_with_no_usage_costs_nothing_whatever_its_model() {
    for model in [Some(UNKNOWN), Some("__proto__"), None] {
        assert_eq!(limit_cost_micro(model, &json!({})), 0.0);
        assert_eq!(limit_cost_micro(model, &Value::Null), 0.0);
    }
}

// js: api-credit-local.test.js:19
#[test]
fn price_keys_fold_snapshots_suffixes_and_aliases() {
    let key = |m: &str| price_key(Some(m));
    let some = |s: &str| Some(s.to_string());
    assert_eq!(key("claude-haiku-4-5-20251001"), some("claude-haiku-4-5"));
    assert_eq!(key("claude-opus-4-5-20251101"), some("claude-opus-4-5"));
    assert_eq!(key("claude-opus-5-5[1m]"), some("claude-opus-5-5"));
    assert_eq!(key("Claude-Sonnet-5-5"), some("claude-sonnet-5-5"));
    assert_eq!(key("claude-opus-4-0"), some("claude-opus-4"));
    assert_eq!(key(""), None);
    assert_eq!(price_key(None), None);
}

// js: api-credit-local.test.js:29
#[test]
fn a_reply_is_priced_per_token_type() {
    let got = cents(
        "claude-opus-5-5",
        json!({
            "input_tokens": 1000, "output_tokens": 2000, "cache_read_input_tokens": 100_000,
            "cache_creation_input_tokens": 6000,
            "cache_creation": {"ephemeral_5m_input_tokens": 4000, "ephemeral_1h_input_tokens": 2000},
        }),
    );
    assert!(close(got, 10.0), "{got}");
}

// js: api-credit-local.test.js:40
#[test]
fn cache_creation_the_split_leaves_out_is_priced_at_the_five_minute_rate() {
    assert!(close(cents("claude-sonnet-5-5", json!({"cache_creation_input_tokens": 1_000_000})), 250.0));
}

// js: api-credit-local.test.js:45
#[test]
fn fast_mode_us_inference_batch_and_web_search_move_the_price() {
    let base = |extra: Value| {
        let mut usage = both(extra);
        usage["cache_read_input_tokens"] = json!(1_000_000);
        usage
    };
    let fast = cents("claude-opus-5-5", base(json!({"speed": "fast"})));
    assert!(close(fast, (8.0 + 40.0 + 0.4) * 100.0), "{fast}");
    assert!(close(cents("claude-sonnet-5-5", base(json!({"inference_geo": "us"}))), (2.0 + 10.0 + 0.1) * 1.1 * 100.0));
    assert!(close(
        cents("claude-sonnet-5-5", base(json!({"service_tier": "batch"}))),
        (2.0 + 10.0 + 0.1) * 0.5 * 100.0
    ));
    let search = json!({"server_tool_use": {"web_search_requests": 3, "web_fetch_requests": 9}});
    assert!(close(cents("claude-sonnet-5-5", search), 3.0));
}

// js: api-credit-local.test.js:58
#[test]
fn haiku_over_100k_prompt_tokens_pays_the_long_context_row() {
    let usage = |read: u32| json!({"input_tokens": 50_000, "cache_read_input_tokens": read, "output_tokens": 1000});
    let short = cents("claude-haiku-5-5", usage(50_000));
    assert!(close(short, (50_000.0 * 0.1 + 50_000.0 * 0.01 + 1000.0 * 0.5) / 1e6 * 100.0));
    let long = cents("claude-haiku-5-5", usage(50_001));
    assert!(close(long, (50_000.0 * 0.5 + 50_001.0 * 0.05 + 1000.0 * 2.5) / 1e6 * 100.0));
}

// js: api-credit-local.test.js:65
#[test]
fn unknown_fast_and_priority_replies_are_unpriced_never_zero() {
    for (model, usage, reason) in [
        ("claude-nonexistent-9", json!({"input_tokens": 10}), "no price"),
        ("claude-sonnet-5-5", json!({"input_tokens": 10, "speed": "fast"}), "fast-mode"),
        ("claude-opus-5-5", json!({"input_tokens": 10, "service_tier": "priority"}), "Priority"),
    ] {
        let got = price_usage(Some(model), &usage).unwrap_err();
        assert_eq!(got.model, model);
        assert!(got.reason.contains(reason), "{}", got.reason);
    }
}
