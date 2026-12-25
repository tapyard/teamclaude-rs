use serde_json::{Value, json};

use super::*;
use crate::console;

#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T>, parts: &[&str]) {
    let err = result.expect_err("a refusal");
    assert_eq!(err.name, CONFIG_OP_ERROR);
    for part in parts {
        assert!(err.message.contains(part), "{part}: {}", err.message);
    }
}

fn same(a: &Value, b: &Value) {
    assert!(js::value::deep_equal(a, b), "{} != {}", js::stringify(a), js::stringify(b));
}

// js: config-ops.test.js:29
#[test]
fn the_probe_interval_is_off_or_between_the_floor_and_the_ceiling() {
    let mut config = json!({});
    for seconds in [300.0, 0.0, MAX_PROBE_SECONDS] {
        set_probe_seconds(&mut config, &js::value::number(seconds)).unwrap();
        assert_eq!(config["quotaProbeSeconds"].as_f64(), Some(seconds));
    }
    refused(set_probe_seconds(&mut config, &json!(29)), &["Minimum probe interval is 30s"]);
    let over = js::value::number(MAX_PROBE_SECONDS + 1.0);
    refused(set_probe_seconds(&mut config, &over), &["Maximum probe interval"]);
    refused(set_probe_seconds(&mut config, &json!(-1)), &["whole number of seconds"]);
    refused(set_probe_seconds(&mut config, &json!(1.5)), &["whole number of seconds"]);
    assert_eq!(config["quotaProbeSeconds"].as_f64(), Some(MAX_PROBE_SECONDS), "a refused value is not stored");
}

// js: config-ops.test.js:45
#[test]
fn an_interval_keep_warm_replaces_a_schedule_and_the_floor_is_a_minute() {
    let mut config = json!({"warmupSchedule": {"resetTime": "15:30", "timezone": "Europe/Moscow"}});
    set_warmup_seconds(&mut config, &json!(120)).unwrap();
    assert_eq!(config["warmupSeconds"].as_f64(), Some(120.0));
    assert_eq!(config.get("warmupSchedule"), None);
    refused(set_warmup_seconds(&mut config, &json!(59)), &["Minimum keep-warm interval is 60s"]);
    refused(set_warmup_seconds(&mut config, &json!(-5)), &["whole number of seconds"]);
    assert_eq!(config["warmupSeconds"].as_f64(), Some(120.0));
}

fn moscow(time: &str) -> Value {
    json!({"resetTime": time, "timezone": "Europe/Moscow"})
}

// js: config-ops.test.js:56
#[test]
fn a_reset_schedule_stores_the_target_and_switches_the_interval_off() {
    let mut config = json!({"warmupSeconds": 300});
    set_warmup_schedule(&mut config, "reset", &moscow("15:30")).unwrap();
    assert_eq!(config["warmupSchedule"], moscow("15:30"));
    assert_eq!(config["warmupSeconds"], 0);
}

// js: config-ops.test.js:63
#[test]
fn a_rolling_schedule_carries_its_anchor() {
    let mut config = json!({});
    set_warmup_schedule(&mut config, "rolling", &moscow("15:30")).unwrap();
    assert_eq!(config["warmupSchedule"]["mode"], "rolling");
    assert!(date::parse(config["warmupSchedule"]["anchorResetAt"].as_str().unwrap()).is_finite());
}

// js: config-ops.test.js:70
#[test]
fn a_schedule_the_resolver_rejects_leaves_the_config_alone() {
    let mut config = json!({"warmupSeconds": 300});
    let bad_zone = json!({"resetTime": "15:30", "timezone": "Not/AZone"});
    refused(set_warmup_schedule(&mut config, "reset", &bad_zone), &["invalid IANA timezone"]);
    refused(set_warmup_schedule(&mut config, "reset", &moscow("25:00")), &["HH:MM"]);
    refused(set_warmup_schedule(&mut config, "weekly", &moscow("15:30")), &["reset or rolling"]);
    assert_eq!(config, json!({"warmupSeconds": 300}));
}

// js: config-ops.test.js:78
#[test]
fn a_percentage_is_stored_as_a_ratio_in_tenths_of_a_percent() {
    assert_eq!(threshold_ratio(&json!(90)), Some(0.9));
    assert_eq!(threshold_ratio(&json!("97.25")), Some(0.973));
    let refused = [
        json!(0),
        json!(101),
        json!("ninety"),
        Value::Null,
        json!(""),
        json!(" "),
        json!(true),
        json!(false),
        json!([95]),
        json!({}),
    ];
    for value in refused {
        assert_eq!(threshold_ratio(&value), None, "{value}");
    }
}

// js: config-ops.test.js:94
#[test]
fn one_threshold_replaces_a_table_and_names_what_it_dropped() {
    let mut config = json!({"switchThreshold": {"default": 0.98, "unified7d": 0.9}});
    assert_eq!(set_threshold(&mut config, &json!(85)).unwrap(), ["unified7d"]);
    assert_eq!(config["switchThreshold"].as_f64(), Some(0.85));
    assert!(set_threshold(&mut config, &json!(80)).unwrap().is_empty());
    refused(set_threshold(&mut config, &json!(0)), &["percentage from 1 to 100"]);
    assert_eq!(config["switchThreshold"].as_f64(), Some(0.8));
}

fn pair(bucket: &str, percent: Value) -> (String, Value) {
    (bucket.into(), percent)
}

// js: config-ops.test.js:104
#[test]
fn bucket_thresholds_build_a_table_that_collapses_with_the_last_override() {
    let mut config = json!({"switchThreshold": 0.95});
    set_bucket_thresholds(&mut config, &[pair("unified7d", json!(90)), pair("default", json!(97))]).unwrap();
    same(&config["switchThreshold"], &json!({"default": 0.97, "unified7d": 0.9}));
    set_bucket_thresholds(&mut config, &[pair("unified7d", Value::Null)]).unwrap();
    assert_eq!(config["switchThreshold"].as_f64(), Some(0.97));
}

// js: config-ops.test.js:113
#[test]
fn a_bucket_threshold_is_refused_as_a_whole_when_any_pair_is_bad() {
    let mut config = json!({"switchThreshold": 0.95});
    let cases = [
        (vec![pair("unified7d", json!(90)), pair("weekly", json!(80))], "Unknown quota bucket \"weekly\""),
        (vec![pair("default", Value::Null)], "default threshold is the fallback"),
        (vec![pair("unified7d", json!(500))], "percentage from 1 to 100"),
        (vec![pair("unified7d", json!(true))], "percentage from 1 to 100"),
        (vec![pair("unified7d", json!([95]))], "percentage from 1 to 100"),
    ];
    for (pairs, message) in cases {
        refused(set_bucket_thresholds(&mut config, &pairs), &[message]);
    }
    assert_eq!(config["switchThreshold"].as_f64(), Some(0.95));
}

// js: config-ops.test.js:123
#[test]
fn distribution_stores_what_the_router_reads_and_reports_a_change() {
    let mut config = json!({});
    assert!(set_distribution(&mut config, "adaptive").unwrap());
    assert_eq!(config["distributeSessions"], "adaptive");
    assert!(!set_distribution(&mut config, "adaptive").unwrap());
    assert!(set_distribution(&mut config, "even").unwrap());
    assert_eq!(config["distributeSessions"], true);
    assert!(set_distribution(&mut config, "off").unwrap());
    assert_eq!(config["distributeSessions"], false);
    assert!(set_distribution(&mut config, "load").unwrap());
    assert_eq!(config["distributeSessions"], "load");
    assert!(!set_distribution(&mut config, "load").unwrap());
    refused(set_distribution(&mut config, "sometimes"), &["off, even, adaptive or load"]);
}

// js: config-ops.test.js:139
#[test]
fn a_route_is_added_then_replaced_in_place_under_the_same_name() {
    let mut config = json!({"accounts": [{"name": "a"}]});
    let first = json!({"name": "opus", "match": ["claude-opus-*"], "accounts": ["a"], "color": "red"});
    let spec = json!({"name": " opus ", "match": ["claude-opus-*"], "accounts": ["a"], "color": "RED"});
    let added = upsert_route(&mut config, &spec).unwrap();
    assert_eq!(added, UpsertedRoute { route: first.clone(), updated: false, unknown_accounts: vec![] });
    assert_eq!(config["routes"], json!([first]));

    let second = json!({"name": "opus", "match": ["claude-opus-5"], "accounts": ["ghost", "2"], "bucket": "unified7d"});
    let replaced = upsert_route(&mut config, &second).unwrap();
    let expected = UpsertedRoute { route: second.clone(), updated: true, unknown_accounts: vec!["ghost".into()] };
    assert_eq!(replaced, expected);
    assert_eq!(config["routes"], json!([second]));
}

// js: config-ops.test.js:150
#[test]
fn a_route_needs_a_name_a_match_and_a_known_color() {
    let mut config = json!({"accounts": []});
    refused(upsert_route(&mut config, &json!({"name": "", "match": ["x"]})), &["needs a name and at least one match"]);
    refused(upsert_route(&mut config, &json!({"name": "r", "match": []})), &["needs a name and at least one match"]);
    let colored = json!({"name": "r", "match": ["x"], "color": "notacolor"});
    refused(upsert_route(&mut config, &colored), &["Unknown color \"notacolor\""]);
    assert_eq!(config.get("routes"), None);
}

// js: config-ops.test.js:160
#[test]
fn a_control_character_is_refused_in_every_string_a_route_or_the_blocklist_stores() {
    let mut config = json!({"accounts": [], "blockedModels": ["kept"]});
    let ok = json!({"name": "r", "match": ["claude-*"]});
    let with = |key: &str, value: Value| {
        let mut spec = ok.clone();
        spec[key] = value;
        spec
    };
    // ESC, a bare newline, DEL, and the 8-bit CSI that needs no ESC in front.
    for bad in ["\u{1b}[2J", "a\nb", "a\u{7f}", "\u{9b}31m", "trailing\n"] {
        let cases = [
            (with("name", json!(format!("opus{bad}"))), "route name"),
            (with("match", json!(["fine", format!("x{bad}")])), "route match glob"),
            (with("accounts", json!([format!("a{bad}")])), "route account"),
            (with("bucket", json!(format!("unified7d{bad}"))), "route bucket"),
        ];
        for (spec, field) in cases {
            refused(upsert_route(&mut config, &spec), &[&format!("{field} must not contain control characters")]);
        }
        refused(
            set_blocked_models(&mut config, &json!(["fine", format!("gpt-{bad}")])),
            &["blocked-model pattern must not contain control characters"],
        );
    }
    assert_eq!(config.get("routes"), None, "a refused route is not stored");
    assert_eq!(config["blockedModels"], json!(["kept"]));
    // Printable text outside ASCII is not a control character.
    upsert_route(&mut config, &json!({"name": "opus — équipe", "match": ["claude-opus-*"]})).unwrap();
    assert_eq!(config["routes"][0]["name"], "opus — équipe");
}

// js: config-ops.test.js:179
#[test]
fn removing_a_route_that_is_not_there_is_refused() {
    let mut config = json!({"routes": [{"name": "opus", "match": ["x"]}]});
    refused(remove_route(&mut config, "sonnet"), &["Route \"sonnet\" not found"]);
    remove_route(&mut config, "opus").unwrap();
    assert_eq!(config["routes"], json!([]));
}

// js: config-ops.test.js:186
#[test]
fn the_blocklist_is_replaced_as_a_whole_trimmed_and_deduplicated() {
    let mut config = json!({"blockedModels": ["old"]});
    set_blocked_models(&mut config, &json!([" claude-opus-* ", "claude-opus-*", "gpt-*"])).unwrap();
    assert_eq!(config["blockedModels"], json!(["claude-opus-*", "gpt-*"]));
    set_blocked_models(&mut config, &json!([])).unwrap();
    assert_eq!(config["blockedModels"], json!([]));
    refused(set_blocked_models(&mut config, &json!(["ok", ""])), &["non-empty string"]);
    refused(set_blocked_models(&mut config, &json!("claude-*")), &["list of model patterns"]);
}

// js: config-ops.test.js:197
#[test]
fn the_default_client_mode_is_one_of_the_two_the_launcher_understands() {
    let mut config = json!({});
    set_default_client_mode(&mut config, "base-url").unwrap();
    assert_eq!(config["defaultClientMode"], "base-url");
    set_default_client_mode(&mut config, "mitm").unwrap();
    assert_eq!(config["defaultClientMode"], "mitm");
    refused(set_default_client_mode(&mut config, "socks"), &["mitm or base-url"]);
}

// js: config-ops.test.js:209
#[test]
fn an_unknown_route_bucket_is_refused_with_the_valid_ones_named() {
    let mut config = json!({"routes": [], "accounts": []});
    let spec = |bucket: &str| json!({"name": "opus", "match": ["claude-opus-*"], "bucket": bucket});
    refused(
        upsert_route(&mut config, &spec("unified7dFabel")),
        &["Unknown route bucket \"unified7dFabel\"", "unified7dFable"],
    );
    assert_eq!(config["routes"], json!([]), "a refused route writes nothing");
    let added = upsert_route(&mut config, &spec("unified7dFable")).unwrap();
    assert_eq!(added.route["bucket"], "unified7dFable");
}

// js: config-ops.test.js:221
#[test]
fn an_array_switch_threshold_is_the_default_table() {
    let log = console::capture();
    let table = Value::Object(threshold_table(&json!([0.9])));
    same(&table, &json!({"default": 0.98}));
    let said = log.lines();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("switchThreshold is an array"));
}

fn accounts() -> Value {
    json!({"accounts": [
        {"name": "a@x.com (Acme)", "accountUuid": "u-1", "orgName": "Acme", "priority": 0},
        {"name": "a@x.com (Beta)", "accountUuid": "u-1", "orgName": "Beta", "priority": 3},
        {"name": "solo@x.com", "accountUuid": "u-2", "priority": 7},
    ]})
}

// js: config-ops.test.js:240
#[test]
fn an_ambiguous_name_is_refused_rather_than_picked() {
    let config = accounts();
    refused(resolve_configured_account(&config, "a@x.com", None), &["matches 2 accounts", "Acme", "Beta"]);
    assert_eq!(resolve_configured_account(&config, "a@x.com", Some("Acme")).unwrap()["orgName"], "Acme");
    assert_eq!(resolve_configured_account(&config, "solo@x.com", None).unwrap()["name"], "solo@x.com");
    refused(resolve_configured_account(&config, "nobody@x.com", None), &["no account matches"]);
    refused(resolve_configured_account(&config, "  ", None), &["name an account"]);
}

// js: config-ops.test.js:258
#[test]
fn a_priority_is_placed_relative_to_the_rest_or_taken_exactly() {
    let mut config = accounts();
    let mut set = |place: Priority<'_>| set_account_priority(&mut config, "solo@x.com", place, None);
    let solo = |priority: f64| ("solo@x.com".to_string(), priority);
    assert_eq!(set(Priority::First).unwrap(), solo(-1.0));
    assert_eq!(set(Priority::Last).unwrap(), solo(4.0));
    assert_eq!(set(Priority::At(&json!(2))).unwrap(), solo(2.0));
    // Zero is a real priority, not a missing one.
    assert_eq!(set(Priority::At(&json!(0))).unwrap(), solo(0.0));
    refused(set(Priority::At(&json!(1.5))), &["must be an integer"]);
    refused(set(Priority::At(&Value::Null)), &["must be an integer"]);
    refused(set_account_priority(&mut config, "a@x.com", Priority::First, None), &["matches 2 accounts"]);
}

// js: config-ops.test.js:275
#[test]
fn enabling_deletes_the_key() {
    let mut config = accounts();
    let done = set_account_disabled(&mut config, "solo@x.com", &json!(true), None).unwrap();
    assert_eq!(done, ("solo@x.com".to_string(), true));
    assert_eq!(config["accounts"][2]["disabled"], true);
    let done = set_account_disabled(&mut config, "solo@x.com", &json!(false), None).unwrap();
    assert_eq!(done, ("solo@x.com".to_string(), false));
    assert_eq!(config["accounts"][2].get("disabled"), None, "enabling removes the key");
    refused(set_account_disabled(&mut config, "solo@x.com", &json!("yes"), None), &["true or false"]);
    assert_eq!(config["accounts"][2].get("disabled"), None);
}

// js: config-ops.test.js:286
#[test]
fn a_rename_is_carried_into_every_route_that_listed_the_old_name() {
    let mut config = accounts();
    config["routes"] = json!([
        {"name": "fable", "match": ["*fable*"], "accounts": ["solo@x.com", "a@x.com (Acme)"]},
        {"name": "opus", "match": ["*opus*"], "accounts": ["a@x.com (Beta)"]},
        {"name": "ahead", "match": ["*"], "accounts": ["solo@x.com", "S1"]},
    ]);
    let renamed = rename_account(&mut config, "solo@x.com", &json!("  S1 "), None).unwrap();
    let expected =
        RenamedAccount { from: "solo@x.com".into(), name: "S1".into(), routes: vec!["fable".into(), "ahead".into()] };
    assert_eq!(renamed, expected);
    assert_eq!(config["accounts"][2]["name"], "S1");
    assert_eq!(config["routes"][0]["accounts"], json!(["S1", "a@x.com (Acme)"]));
    assert_eq!(config["routes"][1]["accounts"], json!(["a@x.com (Beta)"]));
    assert_eq!(config["routes"][2]["accounts"], json!(["S1"]), "the old and new name do not both stay");
    refused(rename_account(&mut config, "a@x.com", &json!("A"), None), &["matches 2 accounts"]);
    let beta = rename_account(&mut config, "a@x.com", &json!("A"), Some("Beta")).unwrap();
    assert_eq!(beta.from, "a@x.com (Beta)");
}

// js: config-ops.test.js:304
#[test]
fn a_rename_to_a_name_that_would_reach_another_account_changes_nothing() {
    let mut config = accounts();
    config["routes"] = json!([{"name": "r", "match": ["*"], "accounts": ["solo@x.com"]}]);
    let before = config.clone();
    let cases = [
        ("solo@x.com", "a@x.com (Acme)", "already names another account"),
        ("solo@x.com", "a@x.com", "already names another account"),
        ("solo@x.com", "2", "all digits"),
        ("solo@x.com", "   ", "new account name"),
        ("solo@x.com", "S\n1", "control characters"),
        ("nobody@x.com", "S1", "no account matches"),
    ];
    for (query, name, message) in cases {
        refused(rename_account(&mut config, query, &json!(name), None), &[message]);
    }
    assert_eq!(config, before);
}

// js: config-ops.test.js:318
#[test]
fn adaptive_scoring_is_written_keeping_the_rest_of_the_block() {
    let mut config = json!({"adaptiveDistribution": {"maxBurnBoost": 2}});
    assert!(set_adaptive_scoring(&mut config, &json!("pressure")).unwrap());
    assert_eq!(config["adaptiveDistribution"], json!({"maxBurnBoost": 2, "scoring": "pressure"}));
    assert!(!set_adaptive_scoring(&mut config, &json!("pressure")).unwrap(), "the same again is no change");
    assert!(set_adaptive_scoring(&mut config, &json!("burndown")).unwrap());
    assert_eq!(config["adaptiveDistribution"], json!({"maxBurnBoost": 2, "scoring": "burndown"}));
}

// js: config-ops.test.js:327
#[test]
fn an_absent_scoring_reads_as_burndown() {
    let mut config = json!({});
    assert!(!set_adaptive_scoring(&mut config, &json!("burndown")).unwrap());
    assert_eq!(config.get("adaptiveDistribution"), None, "nothing is written for the default");
    assert!(set_adaptive_scoring(&mut config, &json!("pressure")).unwrap());
    assert_eq!(config["adaptiveDistribution"], json!({"scoring": "pressure"}));
}

// js: config-ops.test.js:336
#[test]
fn an_unknown_scoring_and_a_block_the_server_would_refuse_are_refused() {
    let mut config = json!({"adaptiveDistribution": {"maxBurnBoost": 2}});
    let before = config.clone();
    refused(set_adaptive_scoring(&mut config, &json!("soonest")), &["burndown or pressure"]);
    refused(set_adaptive_scoring(&mut config, &Value::Null), &["burndown or pressure"]);
    assert_eq!(config, before);
    let mut bad = json!({"adaptiveDistribution": {"maxBurnBoost": 0.5}});
    refused(set_adaptive_scoring(&mut bad, &json!("pressure")), &["maxBurnBoost"]);
    assert_eq!(bad["adaptiveDistribution"], json!({"maxBurnBoost": 0.5}));
    let mut text = json!({"adaptiveDistribution": "pressure"});
    refused(set_adaptive_scoring(&mut text, &json!("pressure")), &["must be an object"]);
    assert_eq!(text["adaptiveDistribution"], "pressure");
}

// js: config-ops.test.js:352
#[test]
fn expiry_routing_writes_the_fields_given_and_keeps_the_others() {
    let mut config = json!({"expiryRouting": {"enabled": false, "reclaimAcrossOrganizations": true}});
    let mut set = |change: Value| set_expiry_routing(&mut config, &change).unwrap();
    assert!(set(json!({"enabled": true, "tolerance": "3", "reclaimHours": "24", "preempt": false})));
    assert!(!set(json!({"enabled": true})), "the same setting again is no change");
    assert!(set(json!({"enabled": false})));
    assert!(set(json!({"reclaimHours": 0})));
    same(
        &config["expiryRouting"],
        &json!({"enabled": false, "reclaimAcrossOrganizations": true, "tolerance": 3, "reclaimHours": 0,
            "preempt": false}),
    );
}

// js: config-ops.test.js:367
#[test]
fn expiry_routing_refuses_values_the_router_would_not_apply() {
    let mut config = json!({"expiryRouting": {"enabled": true, "tolerance": 2}});
    let before = config.clone();
    let cases = [
        (json!({"tolerance": "0.5"}), "at least 1"),
        (json!({"tolerance": "wide"}), "at least 1"),
        (json!({"tolerance": ""}), "at least 1"),
        (json!({"reclaimHours": "-1"}), "number of hours"),
        (json!({"reclaimHours": "soon"}), "number of hours"),
        (json!({"enabled": "yes"}), "on or off"),
        (json!({"preempt": "no"}), "on or off"),
    ];
    for (change, message) in cases {
        refused(set_expiry_routing(&mut config, &change), &[message]);
    }
    assert_eq!(config, before);
}

#[test]
fn cordon_end_time_and_removal_change_one_entry() {
    let mut config = accounts();
    set_account_cordoned(&mut config, "solo@x.com", &json!(true), None).unwrap();
    assert_eq!(config["accounts"][2]["cordoned"], true);
    set_account_cordoned(&mut config, "solo@x.com", &json!(false), None).unwrap();
    assert_eq!(config["accounts"][2].get("cordoned"), None);
    let (_, ends) = set_account_ends_at(&mut config, "solo@x.com", &json!("2026-12-01T09:00:00Z"), None).unwrap();
    assert_eq!(config["accounts"][2]["endsAt"], "2026-12-01T09:00:00.000Z");
    set_account_ends_at(&mut config, "solo@x.com", &json!("1796115600000"), None).unwrap();
    assert_eq!(config["accounts"][2]["endsAt"].as_f64(), Some(1_796_115_600_000.0));
    assert!(ends.is_some());
    refused(set_account_ends_at(&mut config, "solo@x.com", &json!("soon"), None), &["ISO 8601"]);
    set_account_ends_at(&mut config, "solo@x.com", &Value::Null, None).unwrap();
    assert_eq!(config["accounts"][2].get("endsAt"), None);
    assert_eq!(remove_account(&mut config, "solo@x.com", None).unwrap(), "solo@x.com");
    assert_eq!(config["accounts"].as_array().unwrap().len(), 2);
}

// js: account-cordon.test.js:305
#[test]
fn a_cordon_is_a_flag_that_uncordoning_deletes() {
    let mut config = json!({"accounts": [{"name": "a@example.com"}, {"name": "b@example.com"}]});
    let mut set = |cordoned: Value| set_account_cordoned(&mut config, "a@example.com", &cordoned, None);
    assert_eq!(set(json!(true)).unwrap(), ("a@example.com".to_string(), true));
    refused(set(json!(1)), &["true or false"]);
    assert_eq!(config["accounts"][0]["cordoned"], true);
    let done = set_account_cordoned(&mut config, "a@example.com", &json!(false), None).unwrap();
    assert_eq!(done, ("a@example.com".to_string(), false));
    assert_eq!(config["accounts"][0].get("cordoned"), None);
}

// js: account-remove.test.js:17
#[test]
fn a_removal_takes_the_one_entry_that_is_meant() {
    let mut config = json!({"accounts": [
        {"name": "alice@example.com", "type": "apikey", "apiKey": "k0"},
        {"name": "dup@example.com", "type": "apikey", "apiKey": "k1", "orgName": "Alpha", "orgUuid": "org-a"},
        {"name": "dup@example.com", "type": "apikey", "apiKey": "k2", "orgName": "Beta", "orgUuid": "org-b"},
    ]});
    let orgs = |config: &Value| -> Vec<Value> {
        config["accounts"].as_array().unwrap().iter().map(|a| a["orgUuid"].clone()).collect()
    };
    assert_eq!(remove_account(&mut config, "alice@example.com", None).unwrap(), "alice@example.com");
    assert_eq!(orgs(&config), ["org-a", "org-b"]);
    refused(remove_account(&mut config, "nobody@example.com", None), &["no account matches"]);
    refused(remove_account(&mut config, "dup@example.com", None), &["matches 2 accounts"]);
    assert_eq!(remove_account(&mut config, "dup@example.com", Some("Beta")).unwrap(), "dup@example.com");
    assert_eq!(orgs(&config), ["org-a"]);
}

// js: account-ends-at.test.js:397
// js: account-ends-at.test.js:419
#[test]
fn an_end_time_is_stored_as_the_instant_it_names() {
    let start = date::parse("2030-03-10T12:00:00Z");
    let mut config = json!({"accounts": [
        {"name": "a@example.com", "type": "oauth"},
        {"name": "dup@example.com", "type": "oauth", "orgName": "One", "orgUuid": "o1", "accountUuid": "u"},
        {"name": "dup@example.com", "type": "oauth", "orgName": "Two", "orgUuid": "o2", "accountUuid": "u"},
    ]});
    let set = |config: &mut Value, value: Value| set_account_ends_at(config, "a@example.com", &value, None);
    let named = |at: Option<f64>| ("a@example.com".to_string(), at);
    assert_eq!(set(&mut config, json!("2030-03-10T21:00:00+09:00")).unwrap(), named(Some(start)));
    assert_eq!(config["accounts"][0]["endsAt"], "2030-03-10T12:00:00.000Z");
    assert_eq!(config["accounts"][1].get("endsAt"), None);
    // A bare date is that day here.
    let day = date::parse("2030-12-01T00:00:00");
    assert_eq!(set(&mut config, json!("2030-12-01")).unwrap(), named(Some(day)));
    assert_eq!(config["accounts"][0]["endsAt"], json!(date::iso_string(day)));
    // Epoch milliseconds stay a number, typed as one or as digits.
    set(&mut config, js::value::number(start)).unwrap();
    assert_eq!(config["accounts"][0]["endsAt"].as_f64(), Some(start));
    set(&mut config, json!(js::to_string(start + 1.0))).unwrap();
    assert_eq!(config["accounts"][0]["endsAt"].as_f64(), Some(start + 1.0));

    let before = js::stringify(&config);
    for bad in [json!("soon"), json!(""), json!("2030-02-31"), json!({}), json!(true)] {
        let result = set(&mut config, bad.clone());
        assert_eq!(result.unwrap_err().name, CONFIG_OP_ERROR, "{bad}");
    }
    let number = js::value::number(start);
    refused(set_account_ends_at(&mut config, "nobody@example.com", &number, None), &["no account matches"]);
    refused(set_account_ends_at(&mut config, "dup@example.com", &number, None), &["matches 2 accounts"]);
    refused(set_account_ends_at(&mut config, "", &Value::Null, None), &["name an account"]);
    assert_eq!(js::stringify(&config), before);
    let done = set_account_ends_at(&mut config, "dup@example.com", &number, Some("Two")).unwrap();
    assert_eq!(done.1, Some(start));
    assert_eq!((config["accounts"][1].get("endsAt"), config["accounts"][2]["endsAt"].as_f64()), (None, Some(start)));

    assert_eq!(set(&mut config, Value::Null).unwrap(), named(None));
    assert_eq!(config["accounts"][0].get("endsAt"), None);
}
