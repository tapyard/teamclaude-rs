use serde_json::{Value, json};

use super::*;
use crate::js::value::deep_equal;

fn wire() -> Value {
    json!({
        "input_tokens": 54904,
        "input_tokens_details": {"cached_tokens": 46592},
        "output_tokens": 132,
        "output_tokens_details": {"reasoning_tokens": 18},
        "total_tokens": 55036,
    })
}

fn normalized(usage: Value) -> Value {
    normalize_responses_usage(&usage).unwrap_or(Value::Null)
}

fn shape(input: u32, output: u32, cached: u32) -> Value {
    json!({"input_tokens": input, "output_tokens": output, "cache_read_input_tokens": cached})
}

// js: responses-usage.test.js:43
#[test]
fn the_cached_prefix_moves_out_of_the_input_side() {
    let u = normalized(wire());
    assert!(deep_equal(&u, &shape(54904 - 46592, 132, 46592)), "{u}");
    assert_eq!(u["input_tokens"].as_f64().unwrap() + u["cache_read_input_tokens"].as_f64().unwrap(), 54904.0);
}

// js: responses-usage.test.js:57
#[test]
fn reasoning_tokens_are_not_added_to_the_output_side() {
    assert_eq!(normalized(wire())["output_tokens"].as_f64(), Some(132.0));
}

// js: responses-usage.test.js:63
#[test]
fn a_usage_object_with_no_cache_breakdown_passes_through() {
    let u = normalized(json!({"input_tokens": 10, "output_tokens": 3}));
    assert!(deep_equal(&u, &shape(10, 3, 0)), "{u}");
}

// js: responses-usage.test.js:73
#[test]
fn a_malformed_usage_object_records_nothing() {
    for bad in [
        json!(null),
        json!(0),
        json!(""),
        json!("usage"),
        json!([]),
        json!({}),
        json!({"input_tokens": null}),
        json!({"input_tokens": "many"}),
        json!({"input_tokens": -5, "output_tokens": -5}),
    ] {
        assert_eq!(normalize_responses_usage(&bad), None, "{bad}");
    }
}

// js: responses-usage.test.js:83
#[test]
fn a_cached_count_larger_than_the_input_cannot_make_the_remainder_negative() {
    let u =
        normalized(json!({"input_tokens": 100, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 1}));
    assert!(deep_equal(&u, &shape(0, 1, 100)), "{u}");
}

// js: responses-usage.test.js:91
#[test]
fn a_fractional_count_is_truncated() {
    assert_eq!(normalized(json!({"input_tokens": 10.7, "output_tokens": 0}))["input_tokens"].as_f64(), Some(10.0));
}

// js: responses-usage.test.js:97
#[test]
fn a_terminal_stream_event_yields_the_turns_usage() {
    for kind in ["response.completed", "response.incomplete"] {
        let u = responses_event_usage(&json!({"type": kind, "response": {"usage": wire()}})).unwrap();
        assert_eq!(u["cache_read_input_tokens"].as_f64(), Some(46592.0), "{kind}");
    }
}

// js: responses-usage.test.js:110
#[test]
fn an_in_flight_event_reports_nothing() {
    for kind in ["response.created", "response.in_progress", "response.queued"] {
        let event = json!({"type": kind, "response": {"id": "resp_1", "usage": null}});
        assert_eq!(responses_event_usage(&event), None, "{kind}");
    }
}

// js: responses-usage.test.js:116
#[test]
fn the_events_a_stream_is_mostly_made_of_report_nothing() {
    for event in [
        json!({"type": "response.output_text.delta", "delta": "hello"}),
        json!({"type": "response.reasoning_summary_text.delta", "delta": "thinking"}),
        json!({"type": "response.output_item.done"}),
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}}),
        json!(null),
        json!("response.completed"),
        json!({}),
    ] {
        assert_eq!(responses_event_usage(&event), None, "{event}");
    }
}

// js: responses-usage.test.js:131
#[test]
fn a_failed_response_records_its_figures_only_when_it_has_them() {
    let failed =
        |usage: Value| responses_event_usage(&json!({"type": "response.failed", "response": {"usage": usage}}));
    assert_eq!(failed(Value::Null), None);
    assert_eq!(failed(wire()).unwrap()["output_tokens"].as_f64(), Some(132.0));
}

// js: responses-usage.test.js:138
#[test]
fn a_buffered_responses_body_is_recognised() {
    assert!(is_responses_body(&json!({"object": "response", "status": "completed", "usage": wire()})));
    assert!(is_responses_body(&json!({"usage": wire()})));
    assert!(is_responses_body(&json!({"object": "response"})));
}

// js: responses-usage.test.js:151
#[test]
fn an_anthropic_body_is_not_mistaken_for_a_responses_one() {
    let anthropic = json!({"type": "message", "content": [],
        "usage": {"input_tokens": 2, "cache_read_input_tokens": 377127, "output_tokens": 714}});
    assert!(!is_responses_body(&anthropic));
    for bad in [json!(null), json!("response"), json!(42), json!([]), json!({}), json!({"usage": "many"})] {
        assert!(!is_responses_body(&bad), "{bad}");
    }
}
