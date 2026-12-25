use serde_json::{Value, json};

use super::*;
use crate::js::stringify;

const FABLE: &str = "claude-fable-5";
const SONNET: &str = "claude-sonnet-4-6";
const OPUS: &str = "claude-opus-4-8";

fn model_of(body: &str) -> Option<String> {
    parse_request_model(body.as_bytes())
}

fn effort_of(body: &str) -> Option<String> {
    parse_request_effort(body.as_bytes(), "anthropic")
}

fn some(s: &str) -> Option<String> {
    Some(s.to_string())
}

// js: model.test.js:5
#[test]
fn is_fable_model_matches_the_fable_family_only() {
    assert!(is_fable_model(Some("claude-fable-5")));
    assert!(!is_fable_model(Some("claude-opus-4-8")));
    assert!(!is_fable_model(Some("claude-sonnet-5")));
    assert!(!is_fable_model(None));
}

// js: model.test.js:13
#[test]
fn parse_request_model_reads_the_top_level_model() {
    assert_eq!(model_of(r#"{"model":"claude-fable-5","max_tokens":1}"#), some("claude-fable-5"));
    assert_eq!(model_of(r#"{ "model" : "claude-opus-4-8" }"#), some("claude-opus-4-8"));
    assert_eq!(model_of(r#"{"max_tokens":1}"#), None);
    assert_eq!(model_of(""), None);
}

// js: model.test.js:21
#[test]
fn parse_request_model_ignores_a_model_key_nested_in_conversation_content() {
    let body = stringify(&json!({
        "messages": [{"role": "user", "content": r#"here is json: {"model":"DECOY-should-be-ignored"}"#}],
        "system": [{"type": "text", "text": r#""model": "ALSO-DECOY""#}],
        "model": "claude-fable-5",
    }));
    assert_eq!(model_of(&body), some("claude-fable-5"));
}

// js: model.test.js:33
#[test]
fn parse_request_model_ignores_a_nested_model_even_when_it_appears_first() {
    let body = r#"{"metadata":{"model":"nested-decoy"},"model":"claude-opus-4-8"}"#;
    assert_eq!(model_of(body), some("claude-opus-4-8"));
}

// js: model.test.js:38
#[test]
fn the_top_level_finder_resolves_across_chunk_boundaries() {
    let full = br#"{"max_tokens":1,"model":"claude-fable-5","stream":true}"#;
    let mut finder = TopLevelFieldFinder::new("model");
    for chunk in full.chunks(3) {
        finder.push(chunk);
        if finder.done {
            break;
        }
    }
    assert_eq!(finder.value(), Some("claude-fable-5"));
    assert!(finder.done);
}

// js: model.test.js:51
#[test]
fn the_top_level_finder_is_done_once_the_root_object_closes() {
    let mut finder = TopLevelFieldFinder::new("model");
    assert_eq!(finder.push(br#"{"max_tokens":1}"#), None);
    assert!(finder.done);
}

// js: model.test.js:57
#[test]
fn find_family_block_matches_by_glob_concrete_id_and_catch_all() {
    let block = |patterns: Value, family: &str| find_family_block(&patterns, family);
    assert_eq!(block(json!(["*fable*"]), "Fable"), some("*fable*"));
    assert_eq!(block(json!(["claude-fable-5"]), "Fable"), some("claude-fable-5"));
    assert_eq!(block(json!(["*"]), "Fable"), some("*"));
    assert_eq!(block(json!(["*opus*"]), "Fable"), None);
    assert_eq!(block(json!([]), "Fable"), None);
    assert_eq!(block(json!(["*fable*"]), ""), None);
    assert_eq!(block(json!(null), "Fable"), None);
    assert_eq!(block(json!([null, 42, "*fable*"]), "Fable"), some("*fable*"));
}

// js: model.test.js:68
#[test]
fn model_glob_overlaps_compares_literal_cores_in_both_directions() {
    assert!(model_glob_overlaps("*fable*", "*fable*"));
    assert!(model_glob_overlaps("claude-fable-5", "*fable*"));
    assert!(model_glob_overlaps("*fable*", "claude-fable-5"));
    assert!(model_glob_overlaps("*", "*fable*"));
    assert!(!model_glob_overlaps("*opus*", "*fable*"));
}

// js: model.test.js:77
#[test]
fn parse_request_stream_reads_only_the_top_level_stream_field() {
    let stream = |body: &str| parse_request_stream(body.as_bytes());
    assert!(stream(r#"{"model":"m","stream":true}"#));
    assert!(stream(r#"{"model":"m","stream": true ,"input":[]}"#));
    assert!(!stream(r#"{"model":"m","stream":false}"#));
    assert!(!stream(r#"{"model":"m"}"#));
    assert!(!stream(r#"{"input":[{"stream":true}],"model":"m"}"#), "nested stream is not the field");
    assert!(!stream(r#"{"messages":[{"content":"\"stream\": true"}]}"#), "text is not the field");
    assert!(!stream(r#"{"stream":"true"}"#), "a string is not the literal");
    assert!(!stream(""));
    // The finder still reads string fields as before, scalar support notwithstanding.
    assert_eq!(TopLevelFieldFinder::new("n").push(br#"{"n": 42, "model":"m"}"#), Some("42"));
    assert_eq!(TopLevelFieldFinder::new("model").push(br#"{"n": 42, "model":"m"}"#), Some("m"));
}

// js: model.test.js:97
#[test]
fn parse_request_effort_reads_output_config_effort() {
    let body = stringify(&json!({"model": "claude-opus-5-5", "messages": [], "output_config": {"effort": "xhigh"}}));
    assert_eq!(effort_of(&body), some("xhigh"));
    assert_eq!(parse_request_effort(body.as_bytes(), "anthropic"), some("xhigh"));
}

// js: model.test.js:103
#[test]
fn parse_request_effort_reads_reasoning_effort_on_a_codex_body_and_only_there() {
    let codex = stringify(&json!({"model": "gpt-6", "input": [], "reasoning": {"summary": "auto", "effort": "max"}}));
    assert_eq!(parse_request_effort(codex.as_bytes(), "codex"), some("max"));
    assert_eq!(parse_request_effort(codex.as_bytes(), "anthropic"), None);
    assert_eq!(parse_request_effort(br#"{"output_config":{"effort":"low"}}"#, "codex"), None);
    assert_eq!(parse_request_effort(br#"{"reasoning":{"summary":"auto"}}"#, "codex"), None);
    assert_eq!(parse_request_effort(br#"{"output_config":{"effort":"low"}}"#, "nope"), None);
}

// js: model.test.js:115
#[test]
fn parse_request_effort_is_none_when_the_body_sets_no_effort() {
    assert_eq!(effort_of(r#"{"model":"m","messages":[]}"#), None);
    assert_eq!(effort_of(r#"{"model":"m","output_config":{}}"#), None);
    assert_eq!(effort_of(r#"{"model":"m","output_config":{"effort":""}}"#), None);
    assert_eq!(effort_of(""), None);
}

// js: model.test.js:123
#[test]
fn parse_request_effort_ignores_an_effort_key_nested_in_messages_and_tools() {
    let mut body = json!({
        "model": "m",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": r#"{"output_config":{"effort":"low"}}"#}]},
            {"role": "user", "content": [{"type": "tool_result", "content": {"output_config": {"effort": "low"}}}]},
        ],
        "tools": [{"name": "t", "input_schema": {"properties": {"output_config": {"effort": "medium"}}}}],
        "metadata": {"output_config": {"effort": "high"}},
        "effort": "top-level",
    });
    assert_eq!(effort_of(&stringify(&body)), None);
    body["output_config"] = json!({"effort": "xhigh"});
    assert_eq!(effort_of(&stringify(&body)), some("xhigh"));
}

// js: model.test.js:138
#[test]
fn parse_request_effort_does_not_depend_on_key_order() {
    let low = r#"{"output_config":{"effort":"low","format":{"type":"json"}},"model":"m"}"#;
    assert_eq!(effort_of(low), some("low"));
    let high = r#"{"model":"m","output_config":{"format":{"type":"json","effort":"no"},"effort":"high"}}"#;
    assert_eq!(effort_of(high), some("high"));
    assert_eq!(effort_of(r#"{ "output_config" : { "task_budget" : 9 , "effort" : "medium" } }"#), some("medium"));
}

// js: model.test.js:144
#[test]
fn parse_request_effort_reads_a_non_string_effort_as_absent() {
    for body in [
        r#"{"output_config":{"effort":5}}"#,
        r#"{"output_config":{"effort":null}}"#,
        r#"{"output_config":{"effort":{"level":"high"}}}"#,
        r#"{"output_config":{"effort":["high"]}}"#,
        r#"{"output_config":"effort"}"#,
        r#"{"output_config":[{"effort":"high"}]}"#,
    ] {
        assert_eq!(effort_of(body), None, "{body}");
    }
}

// js: model.test.js:154
#[test]
fn parse_request_effort_keeps_a_client_supplied_value_as_sent() {
    assert_eq!(effort_of(r#"{"output_config":{"effort":"ludicrous"}}"#), some("ludicrous"));
}

// js: model.test.js:158
#[test]
fn the_nested_finder_resolves_across_chunk_boundaries() {
    let body = br#"{"model":"m","output_config":{"effort":"xhigh"}}"#;
    for cut in 1..body.len() {
        let mut finder = NestedFieldFinder::new("output_config", "effort");
        finder.push(&body[..cut]);
        assert_eq!(finder.push(&body[cut..]), Some("xhigh"), "split at byte {cut}");
    }
    let mut finder = NestedFieldFinder::new("reasoning", "effort");
    for b in br#"{"input":"say \"reasoning\": {","reasoning":{"effort":"low"}}"# {
        finder.push(&[*b]);
    }
    assert_eq!(finder.value(), Some("low"));
}

// js: model.test.js:171
#[test]
fn the_nested_finder_stops_once_the_parent_object_closes_without_the_field() {
    let mut finder = NestedFieldFinder::new("output_config", "effort");
    finder.push(br#"{"output_config":{"format":{}}"#);
    assert!(finder.done);
    assert_eq!(finder.value(), None);
}

// js: model.test.js:178
#[test]
fn model_label_joins_model_and_effort() {
    assert_eq!(model_label(Some("claude-opus-5-5"), Some("xhigh")), "claude-opus-5-5·xhigh");
    assert_eq!(model_label(Some("claude-opus-5-5"), None), "claude-opus-5-5");
    assert_eq!(model_label(None, Some("xhigh")), "");
}

/// The answers of a finder fed `text` split at every position, and a byte at a time.
fn effort_all_splits(text: &str) -> Vec<Option<String>> {
    let buf = text.as_bytes();
    let mut seen: Vec<Option<String>> = Vec::new();
    let mut add = |v: Option<&str>| {
        let v = v.map(str::to_string);
        if !seen.contains(&v) {
            seen.push(v);
        }
    };
    for cut in 0..=buf.len() {
        let mut finder = NestedFieldFinder::new("output_config", "effort");
        finder.push(&buf[..cut]);
        add(finder.push(&buf[cut..]));
    }
    let mut finder = NestedFieldFinder::new("output_config", "effort");
    for b in buf {
        finder.push(&[*b]);
    }
    add(finder.value());
    seen
}

// js: model.test.js:201
#[test]
fn the_nested_finder_decodes_the_escapes_of_a_value_it_reads() {
    assert_eq!(effort_all_splits(r#"{"output_config":{"effort":"x\"y\\z\u00e9"}}"#), [some("x\"y\\zé")]);
    // A key spelled with an escape is still the key.
    assert_eq!(effort_all_splits(r#"{"output_config":{"eff\u006frt":"high"}}"#), [some("high")]);
    let mut finder = NestedFieldFinder::new("output_config", "effort");
    assert_eq!(finder.push(br#"{"output_config":{"effort":"a\qb"}}"#), None);
}

// js: model.test.js:210
#[test]
fn the_nested_finder_skips_a_long_string_by_its_quotes() {
    for run in 0..6 {
        let slashes = "\\".repeat(run);
        let decoy = if run % 2 == 0 {
            format!(r#""text":"pad {slashes}""#)
        } else {
            format!(r#""text":"pad {slashes}" , \"output_config\": {{\"effort\": \"planted\"}} ""#)
        };
        let filler = "x".repeat(5000);
        let body = format!(r#"{{{decoy},"messages":["{filler}"],"output_config":{{"effort":"low"}}}}"#);
        assert_eq!(effort_all_splits(&body), [some("low")], "run of {run}");
    }
}

// js: model.test.js:223
#[test]
fn the_nested_finder_keeps_multi_byte_utf8_split_across_chunks() {
    let body = r#"{"messages":["héllo 😀"],"output_config":{"effort":"é😀"}}"#;
    assert_eq!(effort_all_splits(body), [some("é😀")]);
}

// js: account-max-spend.test.js:21
#[test]
fn the_money_cap_is_written_in_dollars_and_compared_in_cents() {
    assert_eq!(resolve_max_spend_minor(Some(20.0), Some(2.0)), Some(2000.0));
    assert_eq!(resolve_max_spend_minor(Some(12.5), Some(2.0)), Some(1250.0));
    assert_eq!(resolve_max_spend_minor(Some(20.0), Some(0.0)), Some(20.0));
    for bad in [None, Some(-1.0), Some(f64::NAN), Some(f64::INFINITY)] {
        assert_eq!(resolve_max_spend_minor(bad, Some(2.0)), None, "{bad:?}");
    }
    assert_eq!(resolve_max_spend_minor(Some(20.0), Some(12.0)), None);
}

// js: account-max-spend.test.js:30
#[test]
fn the_money_cap_is_reached_at_the_cap_and_zero_admits_an_unspent_account() {
    let reached = |cap: f64, used: f64| spend_cap_reached(Some(cap), true, Some(used), Some(2.0));
    assert!(!reached(20.0, 1999.0));
    assert!(reached(20.0, 2000.0));
    assert!(reached(20.0, 5000.0));
    assert!(!reached(0.0, 0.0));
    assert!(reached(0.0, 1.0));
}

// js: account-max-spend.test.js:38
#[test]
fn an_account_that_cannot_bill_is_never_spend_capped() {
    assert!(!spend_cap_reached(Some(20.0), false, Some(5000.0), Some(2.0)));
    assert!(!spend_cap_reached(Some(20.0), false, None, None));
}

fn advisor_body() -> String {
    stringify(&json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {"name": "Bash", "input_schema": {"type": "object"}},
            {"type": "advisor_20260301", "name": "advisor", "model": "claude-fable-5"},
        ],
    }))
}

// js: advisor-routing.test.js:21
#[test]
fn parse_advisor_model_extracts_the_advisor_model_from_tools() {
    assert_eq!(parse_advisor_model(advisor_body().as_bytes()), some("claude-fable-5"));
}

// js: advisor-routing.test.js:26
#[test]
fn parse_advisor_model_ignores_requests_without_an_advisor_tool() {
    let none = |body: &str| assert_eq!(parse_advisor_model(body.as_bytes()), None, "{body}");
    none(r#"{"model":"claude-opus-4-8","tools":[{"name":"Bash"}]}"#);
    none(r#"{"model":"claude-opus-4-8"}"#);
    none("");
    none("not json {");
}

// js: advisor-routing.test.js:34
#[test]
fn parse_advisor_model_never_matches_nested_or_decoy_fields() {
    let decoy = stringify(&json!({
        "model": "claude-opus-4-8",
        "messages": [{"role": "user", "content": r#"{"tools":[{"type":"advisor_20260301","model":"claude-fable-5"}]}"#}],
    }));
    assert_eq!(parse_advisor_model(decoy.as_bytes()), None);
    let nested = stringify(&json!({
        "model": "claude-opus-4-8",
        "tools": [{
            "name": "my-tool",
            "input_schema": {"type": "object", "properties": {"type": {"const": "advisor_20260301"}, "model": {"const": "claude-fable-5"}}},
        }],
    }));
    assert_eq!(parse_advisor_model(nested.as_bytes()), None);
}

// js: advisor-routing.test.js:50
#[test]
fn parse_advisor_model_handles_field_order_and_chunked_feeding() {
    let reordered = stringify(&json!({
        "tools": [{"model": "claude-fable-5", "name": "advisor", "type": "advisor_20260301"}],
        "model": "claude-opus-4-8",
    }));
    assert_eq!(parse_advisor_model(reordered.as_bytes()), some("claude-fable-5"));
    let mut finder = AdvisorModelFinder::new();
    for chunk in advisor_body().as_bytes().chunks(7) {
        finder.push(chunk);
    }
    assert_eq!(finder.value(), Some("claude-fable-5"));
}

// js: per-model-routing.test.js:16
#[test]
fn model_family_classifies_the_known_families() {
    assert_eq!(model_family(Some(FABLE)), "fable");
    assert_eq!(model_family(Some(SONNET)), "sonnet");
    assert_eq!(model_family(Some(OPUS)), "opus");
    assert_eq!(model_family(Some("claude-haiku-4-5-20251001")), "haiku");
    assert_eq!(model_family(Some("deepseek-v4-pro[1m]")), "other");
    assert_eq!(model_family(None), "other");
}

// js: per-model-routing.test.js:25
#[test]
fn weekly_bucket_for_model_maps_each_family_to_its_bucket() {
    assert_eq!(weekly_bucket_for_model(Some(FABLE)), "unified7dFable");
    assert_eq!(weekly_bucket_for_model(Some(SONNET)), "unified7dSonnet");
    assert_eq!(weekly_bucket_for_model(Some(OPUS)), "unified7d");
    assert_eq!(weekly_bucket_for_model(Some("deepseek-x")), "unified7d");
}

// js: per-model-routing.test.js:93
#[test]
fn the_top_level_model_resolves_from_the_first_chunk() {
    let mut finder = TopLevelFieldFinder::new("model");
    let first = br#"{"model":"claude-fable-5","max_tokens":1024,"messages":[{"role":"user","content":"x"#;
    assert_eq!(finder.push(first), Some("claude-fable-5"));
    assert!(finder.done);
}

// js: per-model-routing.test.js:107
#[test]
fn a_model_key_nested_in_conversation_content_is_never_the_request_model() {
    let body = stringify(&json!({
        "messages": [{"role": "user", "content": r#"{"model":"claude-fable-5"}"#}],
        "model": OPUS,
    }));
    let mut finder = TopLevelFieldFinder::new("model");
    assert_eq!(finder.push(body.as_bytes()), Some(OPUS));
}

// js: per-model-routing.test.js:118
#[test]
fn model_glob_matches_gives_the_same_answers_for_many_patterns() {
    for i in 0..600 {
        assert!(model_glob_matches(&format!("model-{i}-*"), &format!("model-{i}-x")));
        assert!(!model_glob_matches(&format!("model-{i}-*"), &format!("model-{}-x", i + 1)));
    }
    assert!(model_glob_matches("*fable*", FABLE));
    assert!(!model_glob_matches("*fable*", OPUS));
}

// js: per-model-routing.test.js:131
#[test]
fn model_glob_matches_supports_star_and_is_case_insensitive() {
    assert!(model_glob_matches("*fable*", FABLE));
    assert!(model_glob_matches("claude-opus-*", OPUS));
    assert!(model_glob_matches("CLAUDE-SONNET-4-6", SONNET));
    assert!(model_glob_matches("*", "anything"));
    assert!(!model_glob_matches("*fable*", OPUS));
    assert!(!model_glob_matches("claude-opus", OPUS));
    assert!(!model_glob_matches("deepseek.v4", "deepseekXv4"));
}

// js: per-account-threshold.test.js:258
#[test]
fn a_bare_number_equal_to_the_fleet_default_still_reports_a_bucket_set_apart() {
    let table = json!({"default": 0.98, "unified7d": 0.85});
    let fleet = |bucket: &str| resolve_fleet_threshold(&json!(0.98), &table, bucket);
    let weekly = [ThresholdDiff { bucket: "unified7d".into(), value: 0.98 }];
    assert_eq!(switch_threshold_diffs(&json!(0.98), fleet), weekly);
    assert_eq!(switch_threshold_diffs(&json!({"default": 0.98}), fleet), weekly);
}

// js: per-account-threshold.test.js:270
#[test]
fn inherited_buckets_are_not_repeated_once_the_default_itself_is_shown() {
    let table = json!({"default": 0.98, "unified7d": 0.85});
    let fleet = |bucket: &str| resolve_fleet_threshold(&json!(0.98), &table, bucket);
    let diff = |bucket: &str, value| vec![ThresholdDiff { bucket: bucket.into(), value }];
    assert_eq!(switch_threshold_diffs(&json!(1.0), fleet), diff("default", 1.0));
    assert_eq!(switch_threshold_diffs(&json!({"default": 0.98, "unified7d": 0.85}), fleet), []);
    assert_eq!(switch_threshold_diffs(&json!({"unified7dFable": 0.8}), fleet), diff("unified7dFable", 0.8));
}

// js: weekly-gate.test.js:108
#[test]
fn gating_utilization_keeps_none_as_unreported() {
    for own in [None, Some(0.0), Some(0.5)] {
        for shared in [None, Some(0.0), Some(0.7)] {
            let got = gating_utilization("unified7dFable", |key| if key == "unified7d" { shared } else { own });
            let want = match (own, shared) {
                (None, s) => s,
                (o, None) => o,
                (Some(o), Some(s)) => Some(o.max(s)),
            };
            assert_eq!(got, want, "{own:?} {shared:?}");
        }
    }
}

#[test]
fn caps_thresholds_and_refusals() {
    assert_eq!(resolve_max_usage(&json!({"default": 0.5, "unified7d": 0.2}), "unified7d"), Some(0.2));
    assert_eq!(resolve_max_usage(&json!({"default": 0.5, "unified7d": "x"}), "unified7d"), None);
    assert_eq!(resolve_max_usage(&json!([0.5]), "unified7d"), None);
    assert_eq!(resolve_switch_threshold(&json!([0.9]), "unified5h", 0.98), 0.98);
    let (value, rejected) = sanitize_switch_threshold(&json!({"unified5h": 0.5, "tokens": 98, "default": 0}));
    assert_eq!(value, json!({"unified5h": 0.5}));
    assert_eq!(rejected, ["switchThreshold.tokens", "switchThreshold.default"]);
    assert_eq!(sanitize_switch_threshold(&json!(98)), (Value::Null, vec!["switchThreshold".to_string()]));
    let held = held_family_refusals(
        &json!([{"family": "fable", "until": "2030-01-01T00:00:00Z"}, {"family": "opus", "until": 5}]),
        1000.0,
    );
    assert_eq!(held.iter().collect::<Vec<_>>(), ["fable"]);
    assert_eq!(family_label("sonnet"), "Sonnet");
    assert_eq!(family_label("other"), "other models");
    assert!(!model_glob_matches("a*b", "a\nb"));
    assert!(model_glob_matches("a*b*c", "a-b-b-c"));
}
