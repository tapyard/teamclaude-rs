//! Usage as OpenAI's Responses API reports it, in the shape the rest of the proxy books (`src/responses-usage.js`).
//!
//! The two vocabularies share field names and disagree: Responses `input_tokens` is the whole prompt with the
//! cached part named again under it, Anthropic's is the uncached input alone. So the cached tokens move out of
//! `input_tokens` into `cache_read_input_tokens`. Reasoning tokens are part of the output, not added to it.

use serde_json::{Value, json};

use crate::js::value::number;

/// The only events that carry a settled usage object. Named rather than inferred from the presence of `usage`:
/// lifecycle events carry the whole envelope too.
const TERMINAL_EVENTS: [&str; 3] = ["response.completed", "response.incomplete", "response.failed"];

/// A wire figure as a non-negative integer; anything else is "nothing reported".
fn count(v: &Value) -> f64 {
    v.as_f64().filter(|x| *x > 0.0).map_or(0.0, f64::trunc)
}

/// A Responses `usage` object in Anthropic's disjoint shape, or `None` when there is nothing to record.
pub fn normalize_responses_usage(usage: &Value) -> Option<Value> {
    let prompt = count(&usage["input_tokens"]);
    let output = count(&usage["output_tokens"]);
    // Clamped to the prompt it is a part of, or the remainder could go negative.
    let cached = count(&usage["input_tokens_details"]["cached_tokens"]).min(prompt);
    if prompt == 0.0 && output == 0.0 {
        return None;
    }
    Some(json!({
        "input_tokens": number(prompt - cached),
        "output_tokens": number(output),
        "cache_read_input_tokens": number(cached),
    }))
}

/// The usage of one parsed SSE event of a Responses stream, `None` unless it is a terminal one.
pub fn responses_event_usage(event: &Value) -> Option<Value> {
    if !event["type"].as_str().is_some_and(|t| TERMINAL_EVENTS.contains(&t)) {
        return None;
    }
    normalize_responses_usage(&event["response"]["usage"])
}

/// Whether a non-streaming body is a Responses one. A predicate, because a Responses body whose figures are
/// unusable must book nothing rather than fall back to the Anthropic reading.
pub fn is_responses_body(json: &Value) -> bool {
    json["object"] == "response" || !json["usage"]["input_tokens_details"].is_null()
}

#[cfg(test)]
mod tests;
