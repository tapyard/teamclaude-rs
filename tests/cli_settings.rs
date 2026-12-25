//! `probe`, `warmup`, `threshold`, `distribute`, `expiry`, `route` and `rename` on a throwaway config whose port has
//! nothing listening, so that the reload notification is a no-op.
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod cli_common;
mod support;

use cli_common::{api_key, code, config_dir, config_text, read_config, run};
use serde_json::{Value, json};
use support::TempDir;

/// The config of the sample's settings tests, with more keys on top.
fn dir(more: Value) -> TempDir {
    let mut config = json!({
        "proxy": {"port": 3, "apiKey": "tc-test"},
        "upstream": "https://api.anthropic.com",
        "upstreamProxy": false,
        "accounts": [api_key("a@example.com", "k1")],
    });
    for (key, value) in more.as_object().unwrap() {
        config[key] = value.clone();
    }
    config_dir(&config)
}

/// Run a command that succeeds; its stdout.
async fn ok(dir: &TempDir, args: &[&str]) -> String {
    let finished = run(dir, args).await;
    assert_eq!(code(&finished), 0, "{args:?}: {}", finished.stderr);
    finished.stdout
}

/// Run a command that is refused with `message` on stderr, and check that the config is untouched.
async fn refused(dir: &TempDir, args: &[&str], message: &str) -> String {
    let before = config_text(dir);
    let finished = run(dir, args).await;
    assert_eq!(code(&finished), 1, "{args:?}: {}", finished.stderr);
    assert!(finished.stderr.contains(message), "{args:?}: {}", finished.stderr);
    assert_eq!(config_text(dir), before, "{args:?} must not write the config");
    finished.stderr
}

// ── distribute ───────────────────────────────────────────────

// js: cli-distribute.test.js:52
#[tokio::test(flavor = "local")]
async fn distribute_reports_the_current_state() {
    let out = ok(&dir(json!({})), &["distribute"]).await;
    assert!(out.contains("Session distribution: off"), "{out}");
}

// js: cli-distribute.test.js:60
#[tokio::test(flavor = "local")]
async fn distribute_on_writes_the_setting() {
    let dir = dir(json!({}));
    let out = ok(&dir, &["distribute", "on"]).await;
    assert_eq!(read_config(&dir)["distributeSessions"], true);
    assert!(out.contains("Session distribution on"), "{out}");
}

// js: cli-distribute.test.js:68
#[tokio::test(flavor = "local")]
async fn distribute_adaptive_writes_and_reports_the_third_mode() {
    let dir = dir(json!({}));
    let out = ok(&dir, &["distribute", "adaptive"]).await;
    assert_eq!(read_config(&dir)["distributeSessions"], "adaptive");
    assert!(out.contains("Session distribution adaptive"), "{out}");
    let out = ok(&dir, &["distribute"]).await;
    assert!(out.contains("Session distribution: adaptive"), "{out}");
}

// js: cli-distribute.test.js:80
#[tokio::test(flavor = "local")]
async fn distribute_off_says_the_running_sessions_drain() {
    let dir = dir(json!({"distributeSessions": true}));
    let out = ok(&dir, &["distribute", "off"]).await;
    assert_eq!(read_config(&dir)["distributeSessions"], false);
    assert!(out.contains("drain"), "{out}");
}

// js: cli-distribute.test.js:88
#[tokio::test(flavor = "local")]
async fn setting_the_distribution_already_set_does_not_rewrite() {
    let dir = dir(json!({"distributeSessions": true}));
    let before = config_text(&dir);
    ok(&dir, &["distribute", "on"]).await;
    assert_eq!(config_text(&dir), before);
}

// js: cli-distribute.test.js:96
#[tokio::test(flavor = "local")]
async fn an_unknown_distribution_is_refused() {
    refused(&dir(json!({})), &["distribute", "maybe"], "Usage: teamrouter distribute").await;
}

// js: cli-distribute.test.js:109
#[tokio::test(flavor = "local")]
async fn the_report_names_the_adaptive_scoring() {
    let out = ok(&dir(json!({"distributeSessions": "adaptive"})), &["distribute"]).await;
    assert!(out.contains("Session distribution: adaptive (scoring: burndown)"), "{out}");
}

// js: cli-distribute.test.js:116
#[tokio::test(flavor = "local")]
async fn distribute_adaptive_scoring_writes_the_mode_and_the_scoring() {
    let dir = dir(json!({"adaptiveDistribution": {"maxBurnBoost": 2}}));
    let out = ok(&dir, &["distribute", "adaptive", "--scoring", "pressure"]).await;
    assert_eq!(read_config(&dir)["distributeSessions"], "adaptive");
    assert_eq!(read_config(&dir)["adaptiveDistribution"], json!({"maxBurnBoost": 2, "scoring": "pressure"}));
    assert!(out.contains("Adaptive scoring: pressure"), "{out}");
    let out = ok(&dir, &["distribute"]).await;
    assert!(out.contains("Session distribution: adaptive (scoring: pressure)"), "{out}");
    // The = spelling too, and back to the default.
    ok(&dir, &["distribute", "adaptive", "--scoring=burndown"]).await;
    assert_eq!(read_config(&dir)["adaptiveDistribution"], json!({"maxBurnBoost": 2, "scoring": "burndown"}));
}

// js: cli-distribute.test.js:134
#[tokio::test(flavor = "local")]
async fn the_scoring_outside_adaptive_mode_is_not_reported() {
    let dir = dir(json!({"distributeSessions": true, "adaptiveDistribution": {"scoring": "pressure"}}));
    let out = ok(&dir, &["distribute"]).await;
    assert!(out.contains("Session distribution: even\n"), "{out}");
}

// js: cli-distribute.test.js:141
#[tokio::test(flavor = "local")]
async fn a_scoring_already_set_is_not_rewritten() {
    let dir = dir(json!({"distributeSessions": "adaptive", "adaptiveDistribution": {"scoring": "pressure"}}));
    let before = config_text(&dir);
    ok(&dir, &["distribute", "adaptive", "--scoring", "pressure"]).await;
    assert_eq!(config_text(&dir), before);
}

// js: cli-distribute.test.js:149
#[tokio::test(flavor = "local")]
async fn scoring_is_refused_outside_adaptive_mode_and_when_unknown() {
    let dir = dir(json!({}));
    for args in [
        &["distribute", "on", "--scoring", "pressure"][..],
        &["distribute", "--scoring", "pressure"],
        &["distribute", "adaptive", "--scoring"],
        &["distribute", "adaptive", "--soring", "pressure"],
    ] {
        refused(&dir, args, "Usage: teamrouter distribute").await;
    }
    // A refused scoring leaves the mode unwritten as well.
    refused(&dir, &["distribute", "adaptive", "--scoring", "soonest"], "burndown or pressure").await;
}

// ── threshold ────────────────────────────────────────────────

// js: cli-threshold.test.js:53
#[tokio::test(flavor = "local")]
async fn threshold_prints_the_effective_value() {
    let out = ok(&dir(json!({"switchThreshold": 0.98})), &["threshold"]).await;
    assert!(out.contains("Switch threshold: 98%"), "{out}");
}

// js: cli-threshold.test.js:61
#[tokio::test(flavor = "local")]
async fn threshold_lists_the_per_bucket_table() {
    let out = ok(&dir(json!({"switchThreshold": {"default": 0.98, "unified7d": 0.9}})), &["threshold"]).await;
    assert!(out.contains("Switch threshold: 98%") && out.contains("unified7d: 90%"), "{out}");
}

// js: cli-threshold.test.js:69
#[tokio::test(flavor = "local")]
async fn threshold_keeps_tenths() {
    let dir = dir(json!({"switchThreshold": 0.98}));
    ok(&dir, &["threshold", "99.5"]).await;
    assert_eq!(read_config(&dir)["switchThreshold"], 0.995);
}

// js: cli-threshold.test.js:76
#[tokio::test(flavor = "local")]
async fn a_bucket_turns_a_number_into_a_table() {
    let dir = dir(json!({"switchThreshold": 0.95}));
    ok(&dir, &["threshold", "unified7d=90"]).await;
    assert_eq!(read_config(&dir)["switchThreshold"], json!({"default": 0.95, "unified7d": 0.9}));
}

// js: cli-threshold.test.js:83
#[tokio::test(flavor = "local")]
async fn dropping_the_override_collapses_back_to_a_number() {
    let dir = dir(json!({"switchThreshold": {"default": 0.98, "unified7d": 0.9}}));
    ok(&dir, &["threshold", "unified7d=default"]).await;
    assert_eq!(read_config(&dir)["switchThreshold"], 0.98);
}

// js: cli-threshold.test.js:90
#[tokio::test(flavor = "local")]
async fn a_bare_number_replaces_a_table_and_names_what_it_dropped() {
    let dir = dir(json!({"switchThreshold": {"default": 0.98, "unified7d": 0.9}}));
    let out = ok(&dir, &["threshold", "90"]).await;
    assert!(out.contains("Dropped the per-bucket thresholds (unified7d)"), "{out}");
    assert_eq!(read_config(&dir)["switchThreshold"], 0.9);
}

// js: cli-threshold.test.js:98
#[tokio::test(flavor = "local")]
async fn an_out_of_range_percentage_is_refused() {
    let dir = dir(json!({"switchThreshold": 0.98}));
    for bad in ["0", "101", "abc"] {
        refused(&dir, &["threshold", bad], "Usage: teamrouter threshold").await;
    }
}

// js: cli-threshold.test.js:109
#[tokio::test(flavor = "local")]
async fn an_unknown_bucket_is_refused_with_the_known_ones() {
    let dir = dir(json!({"switchThreshold": 0.98}));
    let errors = refused(&dir, &["threshold", "weekly=90"], "Unknown quota bucket \"weekly\"").await;
    assert!(errors.contains("unified7d"), "{errors}");
}

// js: cli-threshold.test.js:119
#[tokio::test(flavor = "local")]
async fn mixing_a_number_with_a_bucket_is_refused() {
    let dir = dir(json!({"switchThreshold": 0.98}));
    refused(&dir, &["threshold", "90", "unified7d=80"], "Usage: teamrouter threshold").await;
}

// ── expiry ───────────────────────────────────────────────────

// js: cli-expiry.test.js:52
#[tokio::test(flavor = "local")]
async fn expiry_reports_the_setting_as_resolved() {
    let out = ok(&dir(json!({})), &["expiry"]).await;
    assert!(out.contains("Expiry routing: off (tolerance 1.5, preempt on, reclaim off)"), "{out}");
}

// js: cli-expiry.test.js:60
#[tokio::test(flavor = "local")]
async fn expiry_on_writes_the_tuning() {
    let dir = dir(json!({}));
    let wanted = "Expiry routing: on (tolerance 3, preempt off, reclaim within 24h)";
    let out = ok(&dir, &["expiry", "on", "--tolerance", "3", "--reclaim-hours=24", "--no-preempt"]).await;
    let stored = json!({"enabled": true, "tolerance": 3, "reclaimHours": 24, "preempt": false});
    assert_eq!(read_config(&dir)["expiryRouting"], stored);
    assert!(out.contains(wanted), "{out}");
    let out = ok(&dir, &["expiry"]).await;
    assert!(out.contains(wanted), "{out}");
}

// js: cli-expiry.test.js:72
#[tokio::test(flavor = "local")]
async fn expiry_off_keeps_the_other_fields() {
    let held = json!({"enabled": true, "tolerance": 2, "reclaimHours": 12, "reclaimAcrossOrganizations": true});
    let dir = dir(json!({"expiryRouting": held}));
    let out = ok(&dir, &["expiry", "off"]).await;
    let mut expected = held.clone();
    expected["enabled"] = json!(false);
    assert_eq!(read_config(&dir)["expiryRouting"], expected);
    assert!(out.contains("Expiry routing: off"), "{out}");
    let out = ok(&dir, &["expiry", "on", "--preempt"]).await;
    expected["enabled"] = json!(true);
    expected["preempt"] = json!(true);
    assert_eq!(read_config(&dir)["expiryRouting"], expected);
    assert!(out.contains("reclaim within 12h, across organizations"), "{out}");
}

// js: cli-expiry.test.js:85
#[tokio::test(flavor = "local")]
async fn an_expiry_setting_already_set_is_not_rewritten() {
    let dir = dir(json!({"expiryRouting": {"enabled": true, "tolerance": 3}}));
    let before = config_text(&dir);
    ok(&dir, &["expiry", "on", "--tolerance", "3"]).await;
    assert_eq!(config_text(&dir), before);
}

// js: cli-expiry.test.js:93
#[tokio::test(flavor = "local")]
async fn bad_expiry_arguments_are_refused() {
    let dir = dir(json!({"expiryRouting": {"enabled": true, "tolerance": 2}}));
    for args in [
        &["expiry", "maybe"][..],
        &["expiry", "--tolerance", "3"],
        &["expiry", "on", "off"],
        &["expiry", "on", "--tolerance"],
        &["expiry", "on", "--preempt", "--no-preempt"],
        &["expiry", "on", "--tolrance", "3"],
    ] {
        refused(&dir, args, "Usage: teamrouter expiry").await;
    }
    refused(&dir, &["expiry", "on", "--tolerance", "0.5"], "at least 1").await;
    refused(&dir, &["expiry", "on", "--reclaim-hours", "-2"], "number of hours").await;
}

// ── probe ────────────────────────────────────────────────────

// js: cli-probe.test.js:50
#[tokio::test(flavor = "local")]
async fn probe_refuses_an_interval_past_seven_days() {
    let dir = dir(json!({"quotaProbeSeconds": 300}));
    for arg in ["604801", "2147484", "99999999999"] {
        refused(&dir, &["probe", arg], "Maximum probe interval is 604800s").await;
    }
}

// js: cli-probe.test.js:60
#[tokio::test(flavor = "local")]
async fn probe_accepts_the_ceiling() {
    let dir = dir(json!({"quotaProbeSeconds": 300}));
    ok(&dir, &["probe", "604800"]).await;
    assert_eq!(read_config(&dir)["quotaProbeSeconds"], 604_800);
}

// ── warmup ───────────────────────────────────────────────────

fn warmup_dir(more: Value) -> TempDir {
    let mut config = json!({
        "proxy": {"port": 0, "apiKey": "tc-test"},
        "upstream": "https://api.anthropic.com",
        "switchThreshold": 0.98,
        "accounts": [],
    });
    for (key, value) in more.as_object().unwrap() {
        config[key] = value.clone();
    }
    config_dir(&config)
}

fn has_line(text: &str, label: &str, rest: &str) -> bool {
    text.lines().any(|l| {
        let after = l.split_once(label).map(|(_, after)| after);
        after.is_some_and(|after| after.starts_with(char::is_whitespace) && after.trim_start().starts_with(rest))
    })
}

// js: cli-warmup.test.js:35
#[tokio::test(flavor = "local")]
async fn warmup_reset_saves_a_schedule_and_confirms_the_times() {
    let dir = warmup_dir(json!({}));
    let out = ok(&dir, &["warmup", "reset", "15:30", "--timezone", "Europe/Moscow"]).await;
    assert!(has_line(&out, "Target reset:", "daily at 15:30 Europe/Moscow (UTC+03:00)"), "{out}");
    assert!(has_line(&out, "Warm-up:", "daily at 10:30 Europe/Moscow (07:30 UTC)"), "{out}");
    assert!(has_line(&out, "Quota window:", "5 hours (Anthropic-defined)"), "{out}");
    assert!(has_line(&out, "Missed runs:", "skipped"), "{out}");
    let config = read_config(&dir);
    assert_eq!(config["warmupSchedule"], json!({"resetTime": "15:30", "timezone": "Europe/Moscow"}));
    assert_eq!(config["warmupSeconds"], 0);
}

// js: cli-warmup.test.js:54
#[tokio::test(flavor = "local")]
async fn warmup_reset_rejects_an_invalid_timezone() {
    let dir = warmup_dir(json!({}));
    refused(&dir, &["warmup", "reset", "15:30", "--timezone", "Moscow"], "invalid IANA timezone").await;
    assert!(read_config(&dir).get("warmupSchedule").is_none());
}

// js: cli-warmup.test.js:65
#[tokio::test(flavor = "local")]
async fn warmup_rolling_saves_a_restart_stable_anchor() {
    let dir = warmup_dir(json!({}));
    let before = teamrouter::clock::now_ms();
    let out = ok(&dir, &["warmup", "rolling", "15:30", "--timezone", "Europe/Moscow"]).await;
    let anchor = out.lines().find_map(|l| l.split_once("Reset anchor:")).unwrap().1.trim_start();
    let (date, rest) = anchor.split_at(10);
    let digits = |b: &u8| if b.is_ascii_digit() { b'0' } else { *b };
    assert_eq!(date.as_bytes().iter().map(digits).collect::<Vec<u8>>(), b"0000-00-00", "{out}");
    assert!(rest.starts_with(" 15:30 Europe/Moscow (UTC+03:00; "), "{out}");
    assert!(anchor.ends_with("Z)"), "{out}");
    assert!(has_line(&out, "Cadence:", "every 5 hours"), "{out}");
    assert!(has_line(&out, "Near reset:", "wait up to 2 minutes; warm 10s after reset"), "{out}");
    assert!(has_line(&out, "Missed runs:", "skipped"), "{out}");
    let config = read_config(&dir);
    let schedule = &config["warmupSchedule"];
    assert_eq!((&schedule["mode"], &schedule["resetTime"]), (&json!("rolling"), &json!("15:30")));
    assert_eq!(schedule["timezone"], "Europe/Moscow");
    assert!(teamrouter::js::date::parse(schedule["anchorResetAt"].as_str().unwrap()) > before);
    assert_eq!(config["warmupSeconds"], 0);
}

// js: cli-warmup.test.js:85
#[tokio::test(flavor = "local")]
async fn warmup_off_clears_both_modes() {
    let schedule = json!({"resetTime": "15:30", "timezone": "Europe/Moscow"});
    let dir = warmup_dir(json!({"warmupSchedule": schedule, "warmupSeconds": 300}));
    ok(&dir, &["warmup", "off"]).await;
    let config = read_config(&dir);
    assert!(config.get("warmupSchedule").is_none());
    assert_eq!(config["warmupSeconds"], 0);
}

// ── route ────────────────────────────────────────────────────

// js: cli-route.test.js:48
#[tokio::test(flavor = "local")]
async fn route_with_an_unknown_subcommand_prints_usage() {
    refused(&dir(json!({})), &["route", "bogus-subcommand"], "Usage: teamrouter route").await;
}

// js: cli-route.test.js:56
#[tokio::test(flavor = "local")]
async fn route_add_with_an_unknown_color_is_rejected() {
    let args = ["route", "add", "testname", "--match", "foo-*", "--color", "notacolor"];
    refused(&dir(json!({})), &args, "Unknown color \"notacolor\"").await;
}

/// Where the sample removes every route that has no name, a forgotten name is refused.
#[tokio::test(flavor = "local")]
async fn route_rm_without_a_name_removes_nothing() {
    let dir = dir(json!({"routes": [{"match": "x-*"}]}));
    refused(&dir, &["route", "rm"], "Route \"undefined\" not found").await;
}

// ── rename ───────────────────────────────────────────────────

fn rename_dir() -> TempDir {
    dir(json!({
        "accounts": [api_key("a@example.com", "k1"), api_key("b@example.com", "k2")],
        "routes": [{"name": "fable", "match": ["*fable*"], "accounts": ["a@example.com", "b@example.com"]}],
    }))
}

// js: cli-rename.test.js:51
#[tokio::test(flavor = "local")]
async fn rename_writes_the_account_and_its_routes() {
    let dir = rename_dir();
    let out = ok(&dir, &["rename", "a@example.com", "A1"]).await;
    assert!(out.contains("Renamed \"a@example.com\" to \"A1\" (updated route: fable)"), "{out}");
    let config = read_config(&dir);
    let names: Vec<&Value> = config["accounts"].as_array().unwrap().iter().map(|a| &a["name"]).collect();
    assert_eq!(names, ["A1", "b@example.com"]);
    assert_eq!(config["routes"][0]["accounts"], json!(["A1", "b@example.com"]));
}

// js: cli-rename.test.js:61
#[tokio::test(flavor = "local")]
async fn rename_refuses_a_taken_name() {
    refused(&rename_dir(), &["rename", "a@example.com", "b@example.com"], "already names another account").await;
}

// js: cli-rename.test.js:70
#[tokio::test(flavor = "local")]
async fn rename_without_a_new_name_prints_usage() {
    refused(&rename_dir(), &["rename", "a@example.com"], "Usage: teamrouter rename").await;
}
