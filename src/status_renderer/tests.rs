use regex_lite::Regex;
use serde_json::{Value, json};

use super::*;
use crate::clock;
use crate::tui::columns::reset_credit_tag;

const HOUR: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * HOUR;

/// `status-renderer.test.js`: `Date.parse('2026-07-03T12:00:00Z')`.
const NOW: f64 = 1_783_080_000_000.0;

fn render(status: &Value) -> String {
    render_status(status, RenderOptions { color: false, now: NOW })
}

fn render_at(status: &Value, now: f64) -> String {
    render_status(status, RenderOptions { color: false, now })
}

#[track_caller]
fn matches(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "no /{pattern}/ in:\n{text}");
}

#[track_caller]
fn matches_not(text: &str, pattern: &str) {
    assert!(!Regex::new(pattern).unwrap().is_match(text), "/{pattern}/ in:\n{text}");
}

fn sample_status() -> Value {
    json!({
        "currentAccount": "a",
        "switchThreshold": 0.98,
        "probe": {
            "enabled": true,
            "intervalSeconds": 300,
            "lastRunFinishedAt": "2026-07-03T11:58:00Z",
            "nextRunAt": "2026-07-03T12:03:00Z",
            "accounts": [{"name": "a", "status": "ok", "lastProbedAt": "2026-07-03T11:58:00Z", "durationMs": 42}],
        },
        "accounts": [{
            "name": "a",
            "type": "oauth",
            "priority": 0,
            "status": "active",
            "quota": {"unified5h": 0.95, "unified5hReset": NOW + 60_000.0},
            "usage": {"totalInputTokens": 1000, "totalOutputTokens": 500, "totalRequests": 2,
                "lastUsed": "2026-07-03T11:59:00Z"},
        }],
    })
}

/// The sample status with the first account's fields replaced.
fn with_account(fields: Value) -> Value {
    let mut status = sample_status();
    for (key, value) in fields.as_object().unwrap() {
        status["accounts"][0][key] = value.clone();
    }
    status
}

// js: status-renderer.test.js:30
#[test]
fn prints_core_status() {
    let output = render(&sample_status());
    matches(&output, r"Active\s+a");
    matches(&output, r"Session\s+\[█████████████████░\] 95% reset 1m");
    matches(&output, r"Probe\s+ok 2m ago");
    matches(&output, r"2 req, 1.5k tok");
}

// js: status-renderer.test.js:42
#[test]
fn leaves_out_the_session_row_for_a_plan_without_a_session_window() {
    let output = render(&with_account(json!({"quota": {
        "unified5h": null, "unified7d": 0.4, "unified7dReset": NOW + DAY, "sessionWindowStated": false}})));
    matches_not(&output, "Session");
    matches(&output, r"Weekly\s+\[");
}

// js: status-renderer.test.js:50
#[test]
fn still_draws_a_session_reading_the_flag_says_is_absent() {
    let output = render(&with_account(json!({"quota": {"unified5h": 0.99, "unified5hReset": NOW + HOUR,
        "unified7d": 0.1, "unified7dReset": NOW + DAY, "sessionWindowStated": false}})));
    matches(&output, r"Session\s+\[.*\] 99%");
}

// js: status-renderer.test.js:60
#[test]
fn leaves_out_the_weekly_row_for_a_plan_without_a_shared_weekly_window() {
    let output = render(&with_account(json!({"quota": {"unified5h": 0.38, "unified5hReset": NOW + HOUR,
        "unified7d": null, "weeklyWindowStated": false}})));
    matches(&output, r"Session\s+\[.*\] 38%");
    matches_not(&output, "Weekly");
}

// js: status-renderer.test.js:68
#[test]
fn still_draws_a_weekly_reading_the_flag_says_is_absent() {
    let output = render(&with_account(json!({"quota": {"unified5h": 0.38, "unified5hReset": NOW + HOUR,
        "unified7d": 0.25, "unified7dReset": NOW + DAY, "weeklyWindowStated": false}})));
    matches(&output, r"Weekly\s+\[.*\] 25%");
}

// js: status-renderer.test.js:75
#[test]
fn shows_an_entitlement_cooldown_apart_from_the_status() {
    let until = date::iso_string(NOW + 4.0 * 60_000.0);
    let output = render(&with_account(json!({"entitlementDeniedUntil": until})));
    matches(&output, "active / entitlement cooldown 4m");
}

// js: status-renderer.test.js:83
#[test]
fn names_an_entitlement_denial_in_upstreams_words() {
    let output = render(&with_account(json!({"entitlementDenial": {
        "detail": "OAuth authentication is currently not allowed for this organization.",
        "since": NOW - 2.0 * HOUR, "count": 3}})));
    matches(
        &output,
        r"Denied\s+OAuth authentication is currently not allowed for this organization\. — 3 in a row, first 2h ago",
    );
}

// js: status-renderer.test.js:95
#[test]
fn names_an_entitlement_denial_without_a_message() {
    let output =
        render(&with_account(json!({"entitlementDenial": {"detail": null, "since": NOW - 60_000.0, "count": 1}})));
    matches(&output, r"Denied\s+OAuth entitlement denied — 1m ago");
    matches_not(&output, "null");
}

// js: status-renderer.test.js:104
#[test]
fn does_not_trust_a_denial_count_off_the_wire() {
    for count in [json!("2\n"), json!({"valueOf": 1, "toString": 1})] {
        let output = render(&with_account(
            json!({"entitlementDenial": {"detail": "denied", "since": NOW - 60_000.0, "count": count}}),
        ));
        matches(&output, r"Denied\s+denied — 1m ago\n");
    }
}

// js: status-renderer.test.js:113
#[test]
fn describes_a_reset_warmup_schedule() {
    let mut status = sample_status();
    status["warm"] = json!({"enabled": true, "mode": "reset", "timezone": "Europe/Moscow", "resetTime": "15:30",
        "warmupTime": "10:30", "nextWarmupAt": "2026-07-04T07:30:00Z", "accounts": []});
    let output = render(&status);
    matches(&output, r"Keep-warm\s+daily 10:30 Europe/Moscow → reset 15:30, next");
    matches_not(&output, "on every 0s");
}

// js: status-renderer.test.js:131
#[test]
fn describes_a_rolling_warmup_schedule() {
    let mut status = sample_status();
    status["warm"] = json!({"enabled": true, "mode": "rolling", "timezone": "Europe/Moscow", "resetTime": "15:30",
        "anchorResetAt": "2026-07-03T12:30:00Z", "cadenceSeconds": 18000, "nextWarmupAt": "2026-07-03T12:30:00Z",
        "nextTargetResetAt": "2026-07-03T17:30:00Z", "accounts": []});
    let output = render(&status);
    matches(&output, r"Keep-warm\s+rolling every 5h, reset anchor 15:30 Europe/Moscow, next");
    matches_not(&output, "on every 0s");
}

fn with_sessions(sessions: Value) -> Value {
    let mut status = sample_status();
    status["sessions"] = sessions;
    status
}

// js: status-renderer.test.js:151
#[test]
fn shows_the_sessions_line_and_the_per_account_count() {
    let mut status = with_sessions(json!({"known": 3, "active": 2, "perAccount": {"0": 2}, "distribute": true}));
    status["accounts"][0]["sessions"] = json!(2);
    let output = render(&status);
    matches(&output, r"Sessions\s+2 active / 3 known · distributing");
    matches(&output, r"a \(oauth, prio 0\).*2 sess");
}

// js: status-renderer.test.js:160
#[test]
fn names_the_load_distribution_mode() {
    let status =
        with_sessions(json!({"known": 3, "active": 2, "perAccount": {"0": 2}, "distribute": true, "mode": "load"}));
    matches(&render(&status), r"Sessions\s+2 active / 3 known · distributing by load");
}

// js: status-renderer.test.js:167
#[test]
fn reports_a_draining_toggle() {
    let status =
        with_sessions(json!({"known": 3, "active": 2, "perAccount": {"0": 2}, "distribute": false, "draining": 2}));
    matches(&render(&status), r"Sessions\s+2 active / 3 known · draining 2");
}

// js: status-renderer.test.js:174
#[test]
fn says_single_account_once_drained() {
    let status =
        with_sessions(json!({"known": 3, "active": 2, "perAccount": {"0": 2}, "distribute": false, "draining": 0}));
    matches(&render(&status), r"Sessions\s+2 active / 3 known · single-account");
}

// js: status-renderer.test.js:181
#[test]
fn omits_the_sessions_line_without_sessions() {
    matches_not(&render(&sample_status()), r"Sessions\s");
}

// js: status-renderer.test.js:186
#[test]
fn colours_active_accounts_and_bars() {
    let output = render_status(&sample_status(), RenderOptions { color: true, now: NOW });
    matches(&output, r"\x1b\[32mactive");
    let cell = Regex::new(r"\x1b\[38;2;(\d+);(\d+);(\d+)m█").unwrap();
    let cells: Vec<[u32; 2]> =
        cell.captures_iter(&output).map(|m| [m[1].parse().unwrap(), m[2].parse().unwrap()]).collect();
    assert!(cells.len() > 2);
    assert!(cells[0][1] > cells[0][0], "the bar starts green");
    let last = cells.last().unwrap();
    assert!(last[0] > last[1], "the bar ends red");
}

// js: status-renderer.test.js:197
#[test]
fn shows_eligibility_per_model_family() {
    let output = render(&with_account(json!({"quota": {
        "unified5h": 0.2, "unified5hReset": NOW + 60_000.0,
        "unified7d": 0.3, "unified7dReset": NOW + 600_000.0,
        "unified7dFable": 1.0, "unified7dFableReset": NOW + DAY}})));
    matches(&output, r"Models\s+Opus ✓");
    matches(&output, "Fable ✗ 1d");
}

// js: status-renderer.test.js:212
#[test]
fn omits_the_models_line_without_a_family_bucket() {
    matches_not(&render(&sample_status()), "Models");
}

// js: status-renderer.test.js:222
#[test]
fn the_models_row_uses_the_accounts_threshold_of_each_bucket() {
    let output = render(&with_account(json!({"switchThreshold": {"unified7dFable": 0.5}, "quota": {
        "unified5h": 0.2, "unified5hReset": NOW + 60_000.0,
        "unified7d": 0.3, "unified7dReset": NOW + 600_000.0,
        "unified7dFable": 0.6, "unified7dFableReset": NOW + DAY}})));
    matches(&output, r"Models\s+Opus ✓");
    matches(&output, "Fable ✗");
}

// js: status-renderer.test.js:236
#[test]
fn a_bucket_without_override_is_judged_by_the_fleet_value() {
    let output = render(&with_account(json!({"switchThreshold": {"unified7dFable": 0.99}, "quota": {
        "unified5h": 0.2, "unified5hReset": NOW + 60_000.0,
        "unified7d": 0.9, "unified7dReset": NOW + 600_000.0,
        "unified7dFable": 0.3, "unified7dFableReset": NOW + DAY}})));
    matches(&output, r"Models\s+Opus ✓");
    matches(&output, "Fable ✓");
}

fn with_routes(routes: Value) -> Value {
    let mut status = sample_status();
    status["routes"] = routes;
    status
}

// js: status-renderer.test.js:251
#[test]
fn prints_configured_and_auto_routes() {
    let output = render(&with_routes(json!([
        {"name": "fable", "match": ["*fable*"], "autocreated": false, "bucket": null,
            "accounts": [{"name": "personal", "eligible": true}, {"name": "a", "eligible": false}]},
        {"name": "sonnet", "match": ["*sonnet*"], "autocreated": true, "bucket": null,
            "accounts": [{"name": "a", "eligible": true}]},
    ])));
    matches(&output, "Routing");
    matches(&output, r"\*fable\*\s+→ personal a");
    matches(&output, r"\*sonnet\*\s+→ a \(auto\)");
}

// js: status-renderer.test.js:265
#[test]
fn shows_a_route_colour_and_pin() {
    let status = with_routes(json!([{"name": "fable", "match": ["*fable*"], "autocreated": false, "bucket": null,
        "color": "magenta", "pinned": "personal",
        "accounts": [{"name": "personal", "eligible": true}, {"name": "a", "eligible": true}]}]));
    matches(&render(&status), r"\*fable\*\s+→ personal a \[pinned: personal\]");
    let colored = render_status(&status, RenderOptions { color: true, now: NOW });
    matches(&colored, r"\x1b\[35m\*fable\*");
}

// js: status-renderer.test.js:279
#[test]
fn omits_the_routing_table_without_routes() {
    matches_not(&render(&sample_status()), "Routing");
}

// js: status-renderer.test.js:284
#[test]
fn sanitizes_probe_errors() {
    let mut status = sample_status();
    status["probe"]["accounts"][0] = json!({"name": "a", "status": "error",
        "lastProbedAt": "2026-07-03T11:58:00Z", "error": "bad\n\x1b[31mred"});
    let output = render(&status);
    matches(&output, "bad red");
    matches_not(&output, r"\x1b\[31m");
}

// js: status-renderer.test.js:298
#[test]
fn prints_usage_dimensions_with_sanitized_labels() {
    let mut status = sample_status();
    status["usageDimensions"] = json!({
        "project": {"KarpelesLab/teamclaude":
            {"requests": 2, "inputTokens": 1000, "outputTokens": 250, "lastUsed": "2026-07-03T11:59:00Z"}},
        "bad\x1b[31mname": {"value\nred": {"requests": 1, "inputTokens": 1, "outputTokens": 1}},
    });
    let output = render(&status);
    matches(&output, "Project usage");
    matches(&output, r"KarpelesLab/teamclaude\s+2 req, 1.0k in / 250 out, last 1m ago");
    matches(&output, "Bad name usage");
    matches(&output, "value red");
    matches_not(&output, r"\x1b\[31m");
}

// js: status-renderer.test.js:317
#[test]
fn counts_websocket_connections_apart() {
    let mut status = sample_status();
    status["clients"] = json!({
        "alice": {"requests": 2, "connections": 1, "inputTokens": 1000, "outputTokens": 250,
            "lastUsed": "2026-07-03T11:59:00Z"},
        "bob": {"requests": 1, "connections": 0, "inputTokens": 10, "outputTokens": 5},
    });
    let output = render(&status);
    matches(&output, r"alice\s+2 req, 1 ws, 1.0k in / 250 out, last 1m ago");
    matches(&output, r"bob\s+1 req, 10 in / 5 out");
}

// js: status-renderer.test.js:328
#[test]
fn never_grows_a_per_session_section() {
    let items: Vec<Value> = (0..300)
        .map(|i| {
            json!({"id": format!("session-{i}"), "client": "alice", "dimensions": {"project": "p"},
                "requests": 1, "lastSeen": 0, "firstSeen": 0, "active": true, "inFlight": 0, "pins": {}, "tokens": {}})
        })
        .collect();
    let output = render(&with_sessions(json!({"known": 3, "active": 2, "perAccount": {}, "items": items})));
    matches_not(&output, "Session usage|Sessions usage");
    matches_not(&output, "session-0");
}

fn blocked_status(blocked: Value) -> Value {
    let mut status = with_account(json!({"quota": {
        "unified5h": 0.02, "unified5hReset": NOW + HOUR,
        "unified7d": 0.49, "unified7dReset": NOW + DAY,
        "unified7dFable": 0.11, "unified7dFableReset": NOW + DAY}}));
    status["blockedModels"] = blocked;
    status
}

// js: status-renderer.test.js:364
#[test]
fn lists_the_blocked_patterns() {
    matches(&render(&blocked_status(json!(["*fable*"]))), r"Blocked\s+\*fable\*");
}

// js: status-renderer.test.js:369
#[test]
fn omits_the_blocked_row_when_nothing_is_blocked() {
    matches_not(&render(&blocked_status(json!([]))), "Blocked");
    matches_not(&render(&sample_status()), "Blocked");
}

// js: status-renderer.test.js:374
#[test]
fn marks_a_blocked_family_despite_free_quota() {
    let output = render(&blocked_status(json!(["*fable*"])));
    matches(&output, "Fable ⊘ blocked");
    matches_not(&output, "Fable ✓");
    matches(&output, "Opus ✓");
}

// js: status-renderer.test.js:383
#[test]
fn a_concrete_model_id_blocks_the_family() {
    matches(&render(&blocked_status(json!(["claude-fable-5"]))), "Fable ⊘ blocked");
}

// js: status-renderer.test.js:388
#[test]
fn an_unrelated_block_leaves_the_families() {
    let output = render(&blocked_status(json!(["*sonnet*"])));
    matches(&output, "Fable ✓");
    matches(&output, "Opus ✓");
}

fn auto_route(glob: &str) -> Value {
    json!([{"name": glob, "match": [glob], "autocreated": true, "accounts": [{"name": "a", "eligible": true}]}])
}

// js: status-renderer.test.js:394
#[test]
fn a_fully_blocked_route_lists_no_accounts() {
    let mut status = blocked_status(json!(["*fable*"]));
    status["routes"] = auto_route("*fable*");
    matches(&render(&status), r"\*fable\*\s+→ blocked \(auto\)");
}

// js: status-renderer.test.js:406
#[test]
fn a_route_the_blocklist_does_not_cover_keeps_its_accounts() {
    let mut status = blocked_status(json!(["*fable*"]));
    status["routes"] = auto_route("*sonnet*");
    matches(&render(&status), r"\*sonnet\*\s+→ a \(auto\)");
}

fn capped_status(quota: Value, max_usage: Value) -> Value {
    json!({"currentAccount": "a", "switchThreshold": 0.98, "accounts": [{
        "name": "a", "type": "oauth", "priority": 0, "status": "active",
        "quota": quota, "maxUsage": max_usage, "usage": {}}]})
}

// js: status-renderer.test.js:431
#[test]
fn marks_and_names_the_cap() {
    let out = render(&capped_status(
        json!({"unified5h": 0.1, "unified7d": 0.1}),
        json!({"unified5h": 0.6, "unified7d": 0.6}),
    ));
    matches(&out, r"Session\s+\[██░░░░░░░░░┃░░░░░░\] 10% cap 60%");
}

// js: status-renderer.test.js:439
#[test]
fn a_capped_bar_is_as_wide_as_an_uncapped_one() {
    let capped = render(&capped_status(json!({"unified7d": 0.1}), json!({"unified7d": 0.6})));
    let plain = render(&capped_status(json!({"unified7d": 0.1}), Value::Null));
    let bar = Regex::new(r"Weekly\s+\[([^\]]*)\]").unwrap();
    let width = |out: &str| bar.captures(out).unwrap()[1].chars().count();
    assert_eq!(width(&capped), width(&plain));
    matches_not(&plain, "cap ");
}

// js: status-renderer.test.js:447
#[test]
fn an_uncapped_bucket_is_left_alone() {
    let out = render(&capped_status(json!({"unified5h": 0.1, "unified7d": 0.1}), json!({"unified7d": 0.6})));
    matches(&out, r"(?m)Session\s+\[██░░░░░░░░░░░░░░░░\] 10%$");
    matches(&out, r"Weekly\s+.*cap 60%");
}

// js: status-renderer.test.js:454
#[test]
fn a_family_over_its_cap_reads_unavailable() {
    let out = render(&capped_status(
        json!({"unified5h": 0.1, "unified7d": 0.1, "unified7dFable": 0.85}),
        json!({"unified7d": 0.6, "unified7dFable": 0.8}),
    ));
    matches(&out, r"Models\s+Opus ✓\s+Fable ✗");
}

// js: status-renderer.test.js:463
#[test]
fn a_shared_weekly_cap_stops_every_family() {
    let out = render(&capped_status(
        json!({"unified5h": 0.1, "unified7d": 0.62, "unified7dFable": 0.1}),
        json!({"unified7d": 0.6, "unified7dFable": 0.8}),
    ));
    matches(&out, r"Models\s+Opus ✗\s+Fable ✗");
}

// js: status-renderer.test.js:470
#[test]
fn the_blocked_line_names_the_cap() {
    let mut status = capped_status(json!({"unified7d": 0.7}), json!({"unified7d": 0.6}));
    status["accounts"][0]["unavailable"] = json!("capped");
    matches(&render(&status), r"Blocked\s+account usage cap reached \(maxUsage\)");
}

fn thresholded(own: Value, table: Value) -> Value {
    let row = |name: &str, threshold: Value| {
        json!({"name": name, "type": "oauth", "priority": 0, "status": "active", "quota": {}, "usage": {},
            "switchThreshold": threshold})
    };
    json!({"currentAccount": "a", "switchThreshold": 0.98, "switchThresholds": table,
        "accounts": [row("a", Value::Null), row("b", own)]})
}

// js: status-renderer.test.js:490
#[test]
fn a_differing_threshold_gets_its_own_line() {
    let out = render(&thresholded(json!(1.0), Value::Null));
    matches(&out, r"Switch\s+switch at 100%");
    matches_not(out.split("b (oauth").next().unwrap(), r"Switch\s+switch");
}

// js: status-renderer.test.js:497
#[test]
fn a_repeated_fleet_value_stays_silent() {
    matches_not(&render(&thresholded(json!(0.98), Value::Null)), r"Switch\s+switch");
}

// js: status-renderer.test.js:502
#[test]
fn a_table_names_the_differing_buckets() {
    let out = render(&thresholded(json!({"unified7d": 0.9, "unified7dFable": 0.8}), Value::Null));
    matches(&out, r"Switch\s+switch 7d 90%, fable 80%");
}

// js: status-renderer.test.js:507
#[test]
fn a_table_entry_matching_the_fleet_table_is_left_out() {
    let out = render(&thresholded(
        json!({"unified7d": 0.9, "unified7dFable": 0.7}),
        json!({"default": 0.98, "unified7d": 0.9}),
    ));
    matches(&out, r"Switch\s+switch fable 70%");
    matches_not(&out, "7d 90%");
}

// js: status-renderer.test.js:517
#[test]
fn an_array_override_is_refused() {
    matches_not(&render(&thresholded(json!([0.5]), Value::Null)), r"Switch\s+switch");
}

fn distributed(mode: &str) -> Value {
    let row = |name: &str, sessions: u32| {
        json!({"name": name, "type": "oauth", "priority": 0, "status": "active", "sessions": sessions,
            "quota": {}, "usage": {}})
    };
    json!({"currentAccount": "a", "switchThreshold": 0.98,
        "sessions": {"active": 12, "known": 12, "distribute": mode != "off", "mode": mode},
        "accounts": [row("a", 3), row("b", 9), row("c", 0)]})
}

// js: status-renderer.test.js:543
#[test]
fn without_distribution_the_cursor_is_active() {
    let out = render(&distributed("off"));
    matches(&out, r"(?m)^Active {7}a$");
    matches_not(&out, r"(?m)^Serving");
    matches(&out, r"(?m)^> a \(oauth");
    matches(&out, r"(?m)^ {2}b \(oauth");
}

// js: status-renderer.test.js:553
#[test]
fn adapting_names_every_serving_account_and_the_cursor() {
    let out = render(&distributed("adaptive"));
    matches_not(&out, r"(?m)^Active");
    matches(&out, r"(?m)^Serving {6}b 9 · a 3 {2}cursor a$");
}

// js: status-renderer.test.js:560
#[test]
fn adapting_the_marker_follows_the_sessions() {
    let out = render(&distributed("adaptive"));
    matches(&out, r"(?m)^> a \(oauth");
    matches(&out, r"(?m)^> b \(oauth");
    matches(&out, r"(?m)^ {2}c \(oauth");
}

// js: status-renderer.test.js:567
#[test]
fn adapting_but_idle_says_so() {
    let mut status = distributed("adaptive");
    for account in status["accounts"].as_array_mut().unwrap() {
        account["sessions"] = json!(0);
    }
    matches(&render(&status), r"(?m)^Serving {6}idle cursor a$");
}

// js: status-renderer.test.js:574
#[test]
fn even_mode_keeps_the_active_row() {
    let out = render(&distributed("even"));
    matches(&out, r"(?m)^Active {7}a$");
    matches_not(&out, r"(?m)^Serving");
    matches(&out, r"(?m)^> a \(oauth");
    matches(&out, r"(?m)^ {2}b \(oauth");
}

// js: status-renderer.test.js:582
#[test]
fn adaptive_diagnostics_name_the_target_weight_and_split() {
    let mut status = distributed("adaptive");
    status["accounts"][0]["sessionsByBucket"] = json!({"unified7d": 2, "unified7dFable": 1});
    status["adaptive"] = json!([{"name": "a", "bucket": "unified7d", "window": "unified7d", "competing": true,
        "next": true, "weight": 0.6, "sessions": 3, "inFlight": 1, "headroom": 0.28, "threshold": 0.98,
        "planWeight": 20, "concCap": 6}]);
    let out = render(&status);
    matches(&out, r"(?m)^> a .*3 sess \(opus\+ 2, fable 1\)$");
    matches(&out, r"Adaptive\s+next · weight 60% of opus\+");
    matches(&out, "plan 20x");
}

fn adaptive_line(out: &str) -> &str {
    out.split('\n').find(|l| l.starts_with("  Adaptive ")).expect("an Adaptive row")
}

fn codex_row(plan: Value) -> Value {
    json!({"name": "a", "provider": "codex", "bucket": "unified7d", "window": "unified7d", "competing": true,
        "next": true, "weight": 0.95, "sessions": 0, "inFlight": 0, "headroom": 0.95, "threshold": 1,
        "planWeight": null, "concCap": 6, "planType": plan})
}

fn adaptive_status(rows: Value) -> Value {
    let mut status = distributed("adaptive");
    status["adaptive"] = rows;
    status
}

// js: status-renderer.test.js:611
#[test]
fn a_codex_row_names_its_own_window() {
    let out = render(&adaptive_status(json!([codex_row(Value::Null)])));
    let line = adaptive_line(&out);
    matches(line, "weight 95% of codex weekly");
    matches_not(line, r"opus\+");
    matches(line, "plan unknown");
}

// js: status-renderer.test.js:620
#[test]
fn a_codex_row_shows_the_plan_name() {
    let out = render(&adaptive_status(json!([codex_row(json!("pro"))])));
    let line = adaptive_line(&out);
    matches(line, r"plan pro {2}·  conc 6\.0$");
    matches_not(line, r"plan unknown|plan \d+x");
}

// js: status-renderer.test.js:628
#[test]
fn an_anthropic_row_reads_byte_for_byte_as_before() {
    let expected =
        "  Adaptive next · weight 36% of opus+  ·  3 sess / 3 inflight  ·  head 36.0% of 98%  ·  plan 20x  ·  conc 6.0";
    let base = json!({"name": "a", "bucket": "unified7d", "window": "unified7d", "competing": true, "next": true,
        "weight": 0.36, "sessions": 3, "inFlight": 3, "headroom": 0.36, "threshold": 0.98, "planWeight": 20,
        "concCap": 6});
    let mut anthropic = base.clone();
    anthropic["provider"] = json!("anthropic");
    for row in [base, anthropic] {
        assert_eq!(adaptive_line(&render(&adaptive_status(json!([row])))), expected);
    }
}

const CLIP: &str = "\x1b]52;c;aGVsbG8=\x07";

// js: status-renderer.test.js:643
#[test]
fn a_hostile_adaptive_row_renders_as_question_marks() {
    let mut status = distributed("adaptive");
    let name = format!("a{CLIP}");
    status["accounts"][0]["name"] = json!(name);
    status["accounts"][0]["sessionsByBucket"] =
        json!({"unified7d\x1b[2J": 2, "unified7dFable": 1, "other": "9", "bad": null});
    status["adaptive"] = json!([null, "garbage", {
        "name": name, "bucket": "opus\x1b[2Jforged", "window": "w\r\n", "competing": true,
        "next": "yes", "weight": "lots", "sessions": "3", "inFlight": null,
        "headroom": null, "planWeight": "x", "concCap": "6"}]);
    let out = render(&status);
    matches_not(&out, r"[\x1b\x07\x{9b}\r]");
    matches(&out, r"Adaptive\s+next · weight \? of opus forged");
    matches(&out, r"\? sess / \? inflight");
    matches(&out, r"head \? of \?");
    matches(&out, r"plan \?x");
    matches(&out, r"conc \?");
    matches(&out, r"(?m)^> a .*3 sess \(unified7d 2, fable 1\)$");
}

// js: status-renderer.test.js:669
#[test]
fn accounts_are_listed_in_priority_order() {
    let row = |name: &str, priority: i32| json!({"name": name, "type": "oauth", "status": "active", "priority": priority, "quota": {}, "usage": {}});
    let out = render(&json!({"currentAccount": "first", "switchThreshold": 0.98,
        "accounts": [row("first", -1), row("last-resort", 300), row("fallback", 100)]}));
    let order: Vec<&str> = out
        .split('\n')
        .filter(|l| l.contains("(oauth, prio"))
        .map(|l| l.trim().trim_start_matches('>').trim_start().split(' ').next().unwrap())
        .collect();
    assert_eq!(order, ["first", "fallback", "last-resort"]);
}

// js: status-renderer.test.js:687
#[test]
fn strips_control_characters_from_account_and_route_strings() {
    let named = format!("a{CLIP}");
    let mut status = sample_status();
    status["currentAccount"] = json!(named);
    status["accounts"][0]["name"] = json!(named);
    status["accounts"][0]["orgName"] = json!("Org\x1b[2J\r\nforged");
    status["accounts"][0]["type"] = json!("oauth\u{9b}2J");
    status["accounts"][0]["status"] = json!(format!("weird{CLIP}"));
    status["accounts"][0]["unavailable"] = json!("custom\x1b[2Jreason");
    status["accounts"][0]["quota"]["spend"] =
        json!({"enabled": false, "usedMinor": 500, "currency": "USD", "disabledReason": "out\x1b[2J"});
    status["probe"]["accounts"][0]["status"] = json!(format!("boom{CLIP}"));
    status["routes"] = json!([{"name": "r", "match": [format!("*fable*{CLIP}")], "bucket": "b\x1b[2J",
        "pinned": named,
        "accounts": [{"name": named, "eligible": true}, {"name": "b\x1b[2J", "eligible": false}]}]);
    let output = render(&status);
    matches_not(&output, r"[\x1b\x07\x{9b}\r]");
    matches(&output, r"(?m)^> a ");
    matches(&output, r"Blocked\s+custom");
    matches(&output, "pinned: a");
    assert_eq!(output.split('\n').filter(|l| l.contains("forged")).count(), 1);
}

// js: status-renderer.test.js:713
#[test]
fn the_session_row_hides_only_without_window_and_reading() {
    assert!(!show_session_row(&json!({"sessionWindowStated": false, "unified5h": null})));
    assert!(!show_session_row(&json!({"sessionWindowStated": false})));
    assert!(show_session_row(&json!({"sessionWindowStated": false, "unified5h": 0.99})));
    assert!(show_session_row(&json!({"sessionWindowStated": false, "unified5h": 0})));
    assert!(show_session_row(&json!({"sessionWindowStated": true, "unified5h": null})));
    assert!(show_session_row(&json!({"unified5h": null})));
    assert!(show_session_row(&Value::Null));
}

// js: status-renderer.test.js:730
#[test]
fn the_weekly_row_hides_only_without_window_and_reading() {
    assert!(!show_weekly_row(&json!({"weeklyWindowStated": false, "unified7d": null})));
    assert!(!show_weekly_row(&json!({"weeklyWindowStated": false})));
    assert!(show_weekly_row(&json!({"weeklyWindowStated": false, "unified7d": 0.25})));
    assert!(show_weekly_row(&json!({"weeklyWindowStated": false, "unified7d": 0})));
    assert!(show_weekly_row(&json!({"weeklyWindowStated": true, "unified7d": null})));
    assert!(show_weekly_row(&json!({"unified7d": null})));
    assert!(show_weekly_row(&Value::Null));
}

// js: account-cordon.test.js:330
#[test]
fn a_cordoned_account_is_not_called_blocked() {
    let line = |account: Value| unavailable_line(&account, Paint::plain()).unwrap();
    assert_eq!(
        line(json!({"unavailable": "cordoned", "cordonRemaining": 2})),
        "Cordoned takes no new conversations; 2 still on it"
    );
    matches(&line(json!({"unavailable": "disabled"})), "^Blocked");
}

// js: unified-status.test.js:111
#[test]
fn the_reason_is_spelled_out() {
    let line = |reason: Value| unavailable_line(&json!({"unavailable": reason}), Paint::plain());
    matches(&line(json!("upstream-rejected")).unwrap(), "upstream reports quota rejected");
    matches(&line(json!("quota")).unwrap(), "local switch threshold");
    assert_eq!(line(Value::Null), None);
}

// js: entitlement-reason.test.js:50
#[test]
fn the_entitlement_reason_has_text() {
    assert!(UNAVAILABLE_TEXT.iter().any(|(reason, text)| *reason == "entitlement" && !text.is_empty()));
}

// js: account-ends-at.test.js:451
#[test]
fn shows_the_end_date_and_ended_once_past() {
    let end = date::local(2030, 12, 1, 0, 0, 0, 0);
    let status = |ends_at: Value| {
        json!({"currentAccount": "a", "switchThreshold": 0.98, "accounts": [{"name": "a", "type": "oauth",
            "priority": 0, "status": "active", "quota": {}, "usage": {}, "endsAt": ends_at}]})
    };
    matches(&render_at(&status(json!(end)), end - 6.0 * DAY - HOUR), r"(?m)^ {2}Ends {5}2030-12-01 \(in 6 days\)$");
    matches(&render_at(&status(json!(end)), end + HOUR), r"(?m)^ {2}Ends {5}2030-12-01 \(ended\)$");
    matches_not(&render_at(&status(Value::Null), end), "Ends");
    let mut absent = status(Value::Null);
    absent["accounts"][0].as_object_mut().unwrap().remove("endsAt");
    matches_not(&render_at(&absent, end), "Ends");
    // NaN is no JSON number.
    for bad in [json!("2030-12-01"), json!(0), json!(-5), json!({})] {
        assert_eq!(ends_at_line(&json!({"endsAt": bad}), end, Paint::plain()), None);
    }
}

/// `forecast.test.js`, `fleet-forecast.test.js`.
const FUTURE: f64 = 1_800_000_000_000.0;

fn view(reach: f64, reset: Option<f64>, threshold: f64) -> Value {
    json!({"ratePerHour": 0.01, "threshold": threshold, "reachesThresholdAt": FUTURE + reach * HOUR,
        "resetAt": reset.map(|h| FUTURE + h * HOUR)})
}

// js: forecast.test.js:148
#[test]
fn only_a_window_reaching_its_threshold_first_gets_a_sentence() {
    let text = |forecast: Value| forecast_text(&forecast, FUTURE);
    assert_eq!(
        text(json!({"unified7d": view(31.0, Some(40.0), 0.98)})).as_deref(),
        Some("week reaches 98% in ~31h, resets in 40h")
    );
    assert_eq!(
        text(json!({"unified7d": view(31.0, Some(52.0), 0.98)})).as_deref(),
        Some("week reaches 98% in ~31h, resets in 2d4h")
    );
    assert_eq!(text(json!({"unified7d": view(60.0, Some(52.0), 0.98)})), None);
    assert_eq!(text(json!({"unified7d": view(31.0, None, 0.98)})).as_deref(), Some("week reaches 98% in ~31h"));
    assert_eq!(
        text(json!({
            "unified7dFable": view(5.0, Some(52.0), 0.95),
            "unified7d": view(31.0, Some(100.0), 0.98),
            "scoped:opus": view(200.0, Some(100.0), 0.98),
        }))
        .as_deref(),
        Some("week reaches 98% in ~31h, resets in 4d4h · Fable week reaches 95% in ~5h, resets in 2d4h")
    );
}

// js: forecast.test.js:163
#[test]
fn nothing_to_warn_about() {
    assert_eq!(forecast_text(&Value::Null, FUTURE), None);
    assert_eq!(forecast_text(&json!({}), FUTURE), None);
    for (rate, reach) in [(Value::Null, Value::Null), (json!(0.1), json!(FUTURE - 1.0))] {
        let forecast = json!({"unified7d": {"ratePerHour": rate, "threshold": 0.98, "reachesThresholdAt": reach,
            "resetAt": FUTURE + DAY}});
        assert_eq!(forecast_text(&forecast, FUTURE), None);
    }
}

// js: forecast.test.js:170
#[test]
fn short_spans_read_in_minutes() {
    let forecast = json!({"unified7d": {"ratePerHour": 1, "threshold": 0.98,
        "reachesThresholdAt": FUTURE + 20.0 * 60_000.0, "resetAt": FUTURE + 90.0 * 60_000.0}});
    assert_eq!(forecast_text(&forecast, FUTURE).as_deref(), Some("week reaches 98% in ~20m, resets in 2h"));
}

// js: forecast.test.js:175
#[test]
fn the_forecast_line_appears_only_with_a_warning() {
    let now = now_ms();
    let _clock = clock::freeze(now);
    let status = |forecast: Value| {
        json!({"accounts": [{"name": "a", "type": "oauth", "quota": {"unified7d": 0.5, "forecast": forecast},
            "usage": {}}]})
    };
    let window = |rate: f64, reach: f64| {
        json!({"unified7d": {"ratePerHour": rate, "threshold": 0.98, "reachesThresholdAt": now + reach * HOUR,
            "resetAt": now + 52.0 * HOUR}})
    };
    let warn = render_status(&status(window(0.01, 31.0)), RenderOptions::default());
    matches(&warn, "Forecast.*week reaches 98% in ~31h, resets in 2d4h");
    matches_not(&render_status(&status(window(0.001, 99.0)), RenderOptions::default()), "Forecast");
}

// js: forecast.test.js:226
#[test]
fn reach_and_reset_rounding_alike_say_the_threshold_comes_first() {
    let forecast = json!({"unified7d": {"ratePerHour": 0.01, "threshold": 0.98,
        "reachesThresholdAt": FUTURE + 52.0 * HOUR, "resetAt": FUTURE + 52.0 * HOUR + 600_000.0}});
    assert_eq!(forecast_text(&forecast, FUTURE).as_deref(), Some("week reaches 98% in ~2d4h, just before it resets"));
}

/// `Date.UTC(2027, 0, 13, 17, 0, 0)`.
fn fleet_now() -> f64 {
    date::utc(2027, 1, 13, 17, 0, 0, 0)
}

// js: fleet-forecast.test.js:244
#[test]
fn the_fleet_forecast_is_one_line_or_nothing() {
    let now = fleet_now();
    let text = |fleet: Value| fleet_forecast_text(&fleet, now);
    let fleet = |all_out: f64, back: Value, bound: &str| json!({"allOutAt": all_out, "firstBackAt": back, "boundBy": bound, "ratePerDay": 1});
    assert_eq!(text(Value::Null), None);
    assert_eq!(text(json!({"allOutAt": null})), None);
    assert_eq!(
        text(fleet(now + 31.0 * HOUR, json!(now + 35.0 * HOUR), "weekly")).as_deref(),
        Some("all accounts out in ~31h (weekly), first back 4h later")
    );
    assert_eq!(
        text(fleet(now, json!(now + 2.0 * HOUR), "5h")).as_deref(),
        Some("all accounts out now (5h), first back in 2h")
    );
    assert_eq!(
        text(fleet(now + 3.0 * DAY + 5.0 * HOUR, Value::Null, "weekly")).as_deref(),
        Some("all accounts out in ~3d5h (weekly)")
    );
}

// js: fleet-forecast.test.js:255
#[test]
fn the_fleet_line_appears_only_with_a_forecast() {
    let now = fleet_now();
    let status = |fleet: Value| json!({"accounts": [], "switchThreshold": 0.98, "fleetForecast": fleet});
    let with = json!({"allOutAt": now + 31.0 * HOUR, "firstBackAt": now + 35.0 * HOUR, "boundBy": "weekly",
        "ratePerDay": 1.4});
    matches(&render_at(&status(with), now), r"Fleet\s+all accounts out in ~31h \(weekly\), first back 4h later");
    matches_not(&render_at(&status(Value::Null), now), "Fleet");
}

// js: outside-spend.test.js:333
#[test]
fn outside_spend_names_each_window_and_never_guesses_zero() {
    let since = "2026-10-05T08:00:00.000Z";
    let window = |share: Value, state: &str| json!({"share": share, "state": state, "since": since});
    assert_eq!(outside_spend_text(&Value::Null), None);
    assert_eq!(outside_spend_text(&json!({})), None);
    let text = outside_spend_text(&json!({
        "scoped:opus": window(json!(0.1), "measured"),
        "unified7dFable": window(Value::Null, "not_measurable"),
        "unified7d": window(json!(0.04), "measured"),
    }));
    assert_eq!(
        text.as_deref(),
        Some("4.0% of the week went elsewhere · 10.0% of the Opus week went elsewhere · Fable week: not measurable")
    );
    assert_eq!(
        outside_spend_text(&json!({"unified7d": window(json!(0), "measured")})).as_deref(),
        Some("0.0% of the week went elsewhere")
    );
    let unknown = outside_spend_text(&json!({"unified7d": {"share": null, "state": "not_observed", "since": null}}));
    assert_eq!(unknown.as_deref(), Some("week: not observed (quota probe off?)"));
}

// js: api-credit-display.test.js:25
#[test]
fn credit_says_what_is_left_of_what_until_when_and_from_where() {
    let now = date::parse("2026-11-06T12:00:00Z");
    let base = json!({"currency": "USD", "exponent": 2, "amountMinor": 20000, "spentMinor": 4567,
        "remainingMinor": 15433, "exceededMinor": 0, "usedFraction": 0.22835,
        "cycleStart": "2026-11-02T00:00:00.000Z", "cycleEnd": "2026-12-02T00:00:00.000Z",
        "trackedSince": null, "lastReplyAt": null, "replies": null, "nextRefreshAt": null, "incomplete": null,
        "error": null});
    let view = |extra: Value| {
        let mut view = base.clone();
        for (key, value) in extra.as_object().unwrap() {
            view[key] = value.clone();
        }
        credit_text(&view, now)
    };
    assert_eq!(
        view(json!({"source": "admin", "asOf": "2026-11-06T11:56:00.000Z"})).as_deref(),
        Some(
            "$154.33 of $200.00 left ($45.67 spent) · renews in 25d (2026-12-02) · Admin API cost report, read 4m ago"
        )
    );
    assert_eq!(
        view(json!({"source": "local", "upperBound": true, "asOf": "2026-11-06T12:00:00.000Z",
            "trackedSince": "2026-11-03T08:00:00.000Z", "replies": 12,
            "incomplete": {"replies": 2,
                "models": [{"model": "claude-nonexistent-9", "replies": 2, "reason": "no price for this model"}]}}))
        .as_deref(),
        Some(
            "at most $154.33 of $200.00 left ($45.67 spent) · renews in 25d (2026-12-02) · estimate: replies through this proxy only, since 2026-11-03 · incomplete: 2 unpriced replies (claude-nonexistent-9)"
        )
    );
    assert_eq!(
        view(json!({"source": "admin", "asOf": "2026-11-06T11:00:00.000Z", "spentMinor": 21230,
            "remainingMinor": 0, "exceededMinor": 1230}))
        .as_deref(),
        Some(
            "$0.00 of $200.00 left, exceeded by $12.30 · renews in 25d (2026-12-02) · Admin API cost report, read 1h ago"
        )
    );
    assert_eq!(
        view(json!({"source": "admin", "asOf": null, "spentMinor": null, "remainingMinor": null,
            "exceededMinor": null, "usedFraction": null,
            "error": {"kind": "credential", "status": 401, "message": "Admin API key rejected (HTTP 401)",
                "at": "2026-11-06T11:58:00.000Z"}}))
        .as_deref(),
        Some(
            "$200.00 credit, spend not read yet · renews in 25d (2026-12-02) · Admin API cost report · cost report failed: Admin API key rejected (HTTP 401) (2m ago)"
        )
    );
    assert_eq!(credit_text(&Value::Null, now), None);
}

// js: backend-quota.test.js:122
#[test]
fn status_draws_whatever_a_backend_reading_says() {
    let account = |name: &str, quota: Value| json!({"name": name, "type": "oauth", "status": "active", "priority": 100, "quota": quota, "usage": {}});
    let at = now_ms();
    let out = render_status(
        &json!({"currentAccount": "x", "switchThreshold": 0.98, "accounts": [
            account("a", json!({"backend": {"label": "Balance", "text": "$25.81", "utilization": null, "at": at}})),
            account("b", json!({"backend": {"label": "Credits", "text": "42% used", "utilization": 0.42, "at": at}})),
            account("c", json!({})),
        ]}),
        RenderOptions { color: false, now: at },
    );
    matches(&out, r"Balance\s+\$25\.81");
    matches(&out, r"Credits\s+\[█+░+\] 42% used");
    matches(&out, r"Quota\s+unknown");
}

// ── Reset credits ────────────────────────────────────────────

/// `claude-banked-resets.test.js`: `Date.parse('2026-10-04T00:00:00Z')`.
const BANKED: f64 = 1_791_072_000_000.0;

fn banked(over: Value) -> Value {
    let mut credits =
        json!({"available": 1, "applicable": 1, "expiresAt": BANKED + 19.0 * DAY, "seenAt": BANKED - 60_000.0});
    for (key, value) in over.as_object().unwrap() {
        credits[key] = value.clone();
    }
    json!({"resetCredits": credits})
}

fn banked_line(quota: &Value) -> Option<String> {
    reset_credit_line(&json!({"quota": quota}), Paint::plain(), BANKED)
}

// The dashboard's badges, which these cases check too, were left out by the owner.
// js: claude-banked-resets.test.js:154
#[test]
fn every_surface_shows_a_held_reset() {
    assert_eq!(reset_credit_tag(&banked(json!({})), BANKED), "RC1");
    matches(&banked_line(&banked(json!({}))).unwrap(), "1 free rate-limit reset credit — expires 19d");
    let mut quota = banked(json!({}));
    quota["unified5h"] = json!(0);
    quota["unified7d"] = json!(1);
    let account = json!({"name": "a", "type": "oauth", "status": "active", "quota": quota, "usage": {}, "sessions": 0});
    let out = render_at(
        &json!({"currentAccount": "a", "switchThreshold": 0.98, "routes": [], "sessions": {}, "accounts": [account]}),
        BANKED,
    );
    matches(&out, r"Reset\s+1 free rate-limit reset credit");
}

// js: claude-banked-resets.test.js:165
#[test]
fn an_expired_reset_is_gone() {
    let past = banked(json!({"expiresAt": BANKED - 1.0}));
    assert_eq!(reset_credit_tag(&past, BANKED), "");
    assert_eq!(banked_line(&past), None);
}

// js: claude-banked-resets.test.js:173
#[test]
fn a_codex_reading_without_an_expiry_has_none() {
    let codex = json!({"resetCredits": {"available": 2, "applicable": 2, "seenAt": BANKED - 60_000.0}});
    matches_not(&banked_line(&codex).unwrap(), "expires");
}

// js: claude-banked-resets.test.js:215
#[test]
fn fable_resets_are_named() {
    let fable_only = banked(json!({"available": 3, "applicable": 3, "fable": 3}));
    let mixed = banked(json!({"available": 3, "applicable": 3, "fable": 2}));
    assert_eq!(reset_credit_tag(&fable_only, BANKED), "FR3");
    assert_eq!(reset_credit_tag(&mixed, BANKED), "RC1 FR2");
    matches(&banked_line(&fable_only).unwrap(), r"Reset\s+3 Fable resets — expires 19d");
    matches(&banked_line(&mixed).unwrap(), "1 free rate-limit reset credit, 2 Fable resets");
    assert_eq!(reset_credit_tag(&banked(json!({"available": 1, "fable": 5})), BANKED), "FR1");
    assert_eq!(reset_credit_tag(&banked(json!({"fable": 1, "expiresAt": BANKED - 1.0})), BANKED), "");
}

// js: claude-banked-resets.test.js:248
#[test]
fn both_kinds_are_dated_each() {
    let both = banked(json!({"available": 3, "applicable": 3, "fable": 2, "expiresAt": BANKED + 22.0 * DAY,
        "fableExpiresAt": BANKED + 111.0 * DAY}));
    assert_eq!(reset_credit_tag(&both, BANKED), "RC1 FR2");
    matches(
        &banked_line(&both).unwrap(),
        r"Reset\s+1 free rate-limit reset credit \(expires 22d\), 2 Fable resets \(expires 111d\) — as of ",
    );
}

// js: claude-banked-resets.test.js:257
#[test]
fn one_kind_lapsing_leaves_the_other() {
    let held = |expires: f64, fable_expires: f64| {
        banked(json!({"available": 3, "applicable": 3, "fable": 2, "expiresAt": BANKED + expires,
            "fableExpiresAt": BANKED + fable_expires}))
    };
    let general_gone = held(-1.0, 111.0 * DAY);
    assert_eq!(reset_credit_tag(&general_gone, BANKED), "FR2");
    matches(&banked_line(&general_gone).unwrap(), r"Reset\s+2 Fable resets — expires 111d");
    let fable_gone = held(22.0 * DAY, -1.0);
    assert_eq!(reset_credit_tag(&fable_gone, BANKED), "RC1");
    matches(&banked_line(&fable_gone).unwrap(), r"Reset\s+1 free rate-limit reset credit — expires 22d");
    let all_gone =
        banked(json!({"available": 3, "fable": 2, "expiresAt": BANKED - 1.0, "fableExpiresAt": BANKED - 1.0}));
    assert_eq!(reset_credit_tag(&all_gone, BANKED), "");
    assert_eq!(banked_line(&all_gone), None);
}

// js: claude-banked-resets.test.js:273
#[test]
fn a_fable_only_reading_is_dated_by_the_fable_expiry() {
    let fable_only = banked(json!({"available": 2, "applicable": 2, "fable": 2, "expiresAt": null,
        "fableExpiresAt": BANKED + 111.0 * DAY}));
    assert_eq!(reset_credit_tag(&fable_only, BANKED), "FR2");
    matches(&banked_line(&fable_only).unwrap(), r"Reset\s+2 Fable resets — expires 111d");
}

fn credits(available: u32, applicable: u32) -> Value {
    json!({"quota": {"resetCredits": {"available": available, "applicable": applicable}}})
}

// js: codex-reset-credits.test.js:853
#[test]
fn the_row_tag_marks_an_account_holding_credits() {
    let now = now_ms();
    let tag = |quota: Value| reset_credit_tag(&quota, now);
    assert_eq!(tag(json!({"resetCredits": {"available": 1, "applicable": 0}})), "RC1");
    assert_eq!(tag(json!({"resetCredits": {"available": 2, "applicable": 2}})), "RC2");
    assert_eq!(tag(json!({"resetCredits": {"available": 0, "applicable": 0}})), "");
    assert_eq!(tag(json!({"resetCredits": null})), "");
    assert_eq!(tag(json!({})), "");
}

// js: codex-reset-credits.test.js:861
#[test]
fn the_status_names_the_credits() {
    let line = |account: Value| reset_credit_line(&account, Paint::plain(), now_ms());
    assert_eq!(line(json!({"quota": {}})), None);
    assert_eq!(line(credits(0, 0)), None);
    let one = line(credits(1, 0)).unwrap();
    matches(&one, "1 free rate-limit reset credit");
    matches(&one, "none applicable to a window right now");
    let two = line(credits(2, 1)).unwrap();
    matches(&two, "2 free rate-limit reset credits");
    matches_not(&two, "none applicable");
}

fn holding(quota: Value) -> Value {
    json!({"currentAccount": "a", "switchThreshold": 0.98, "routes": [], "sessions": {}, "accounts": [
        {"name": "a", "type": "oauth", "status": "active", "quota": quota, "usage": {}, "sessions": 0}]})
}

// js: codex-reset-credits.test.js:875
#[test]
fn the_status_is_silent_without_credits() {
    let options = || RenderOptions { color: false, ..RenderOptions::default() };
    let out = render_status(&holding(json!({"unified5h": 0.2, "unified7d": 0.3})), options());
    matches_not(&out, "Reset");
    let shown = render_status(
        &holding(json!({"unified5h": 0.2, "unified7d": 0.3, "resetCredits": {"available": 1, "applicable": 0}})),
        options(),
    );
    matches(&shown, r"Reset\s+1 free rate-limit reset credit");
}

// js: codex-reset-credits.test.js:1031
#[test]
fn an_old_reading_is_hidden() {
    let now = now_ms();
    let at = |seen: f64| json!({"resetCredits": {"available": 1, "applicable": 1, "seenAt": seen}});
    let fresh = at(now - (RESET_CREDIT_MAX_AGE_MS - 60_000.0));
    let stale = at(now - (RESET_CREDIT_MAX_AGE_MS + 60_000.0));
    assert_eq!(reset_credit_tag(&fresh, now), "RC1");
    assert_eq!(reset_credit_tag(&stale, now), "");
    let line = |quota: &Value| reset_credit_line(&json!({"quota": quota}), Paint::plain(), now);
    matches(&line(&fresh).unwrap(), "1 free rate-limit reset credit");
    assert_eq!(line(&stale), None);
    let mut quota = stale;
    quota["unified5h"] = json!(0.2);
    quota["unified7d"] = json!(0.3);
    matches_not(&render_at(&holding(quota), now), "Reset");
}

// js: codex-reset-credits.test.js:1054
#[test]
fn the_line_says_how_old_the_reading_is() {
    let now = now_ms();
    let line = |available: u32, applicable: u32, seen: f64| {
        let quota = json!({"resetCredits": {"available": available, "applicable": applicable, "seenAt": seen}});
        reset_credit_line(&json!({"quota": quota}), Paint::plain(), now).unwrap()
    };
    matches(&line(2, 2, now - 3.0 * HOUR), "2 free rate-limit reset credits — as of 3h ago$");
    matches(&line(1, 0, now - DAY), "none applicable to a window right now, as of 1d ago$");
}

// js: codex-reset-strategy.test.js:584
#[test]
fn a_redeem_line_per_codex_account() {
    let line = |account: Value| auto_redeem_line(&account, Paint::plain());
    assert_eq!(line(json!({"quota": {}})), None);
    assert_eq!(line(json!({"autoRedeem": null})), None);
    let armed = line(json!({"autoRedeem": {"armed": true, "exemptReason": null, "creditValueWeeks": 0.43}})).unwrap();
    matches(&armed, r"^Redeem\s+armed, credit worth 0\.43 of a week \(3\.0d to reset\)$");
    let exempt = line(json!({"autoRedeem": {"armed": false, "exemptReason": "auto-redeem is switched off",
        "creditValueWeeks": null}}))
    .unwrap();
    matches(&exempt, r"^Redeem\s+exempt — auto-redeem is switched off, credit value unknown \(no reset time\)$");

    let mut row = json!({"name": "a", "type": "oauth", "provider": "codex", "status": "active",
        "quota": {"unified5h": 0.2, "unified7d": 1}, "usage": {}, "sessions": 0,
        "autoRedeem": {"armed": true, "exemptReason": null, "creditValueWeeks": 0.5}});
    let status = |row: &Value| {
        render_status(
            &json!({"currentAccount": "a", "switchThreshold": 0.98, "routes": [], "sessions": {}, "accounts": [row]}),
            RenderOptions { color: false, ..RenderOptions::default() },
        )
    };
    matches(&status(&row), r"Redeem\s+armed, credit worth 0\.50 of a week");
    row.as_object_mut().unwrap().remove("autoRedeem");
    matches_not(&status(&row), "Redeem");
}

// ── Sign-ins ─────────────────────────────────────────────────

/// `long-lived-account.test.js`, `refresh-token-expiry.test.js`.
const SIGNED: f64 = 1_700_000_000_000.0;

fn signed_status(name: &str, account: Value) -> Value {
    let mut row = json!({"name": name, "type": "oauth", "priority": 0, "status": "active", "quota": {}, "usage": {}});
    for (key, value) in account.as_object().unwrap() {
        row[key] = value.clone();
    }
    json!({"currentAccount": name, "switchThreshold": 0.98, "accounts": [row]})
}

// js: long-lived-account.test.js:181
#[test]
fn a_long_lived_account_says_why_it_shows_less() {
    let _clock = clock::freeze(SIGNED);
    let text = |account: Value| render_at(&signed_status("year", account), SIGNED);
    let far = text(json!({"longLived": true, "expiresAt": SIGNED + 200.0 * DAY + HOUR}));
    matches(
        &far,
        r"(?m)^\s+Token\s+long-lived, inference only: plan and usage are not read, quota is taken from response headers$",
    );
    let day = crate::refresh_token_expiry::local_date(SIGNED + 200.0 * DAY + HOUR);
    matches(&far, &format!(r"(?m)^\s+Login\s+long-lived token expires in 200 days \({day}\)$"));
    matches_not(&far, "teamrouter login");
    matches(
        &text(json!({"longLived": true, "expiresAt": SIGNED + 9.0 * DAY + HOUR})),
        r"(?m)Login\s+long-lived token expires in 9 days \(\d{4}-\d\d-\d\d\) — run: teamrouter login --long-lived$",
    );
    matches_not(&text(json!({"expiresAt": SIGNED + HOUR})), r"(?m)^\s+(Token|Login)\s|long-lived");
}

// js: refresh-token-expiry.test.js:353
#[test]
fn a_login_row_only_with_a_known_date() {
    let _clock = clock::freeze(SIGNED);
    let text = |account: Value| render_at(&signed_status("a", account), SIGNED);
    matches_not(&text(json!({})), "Login|refresh token");
    matches_not(&text(json!({"refreshTokenExpiresAt": "soon"})), "Login|refresh token");
    let far = text(json!({"refreshTokenExpiresAt": SIGNED + 20.0 * DAY}));
    let day = crate::refresh_token_expiry::local_date(SIGNED + 20.0 * DAY);
    matches(&far, &format!(r"(?m)Login\s+refresh token expires in 20 days \({day}\)$"));
    matches_not(&far, "teamrouter login");
}

// js: refresh-token-expiry.test.js:362
#[test]
fn warns_inside_the_window_with_the_providers_command() {
    let _clock = clock::freeze(SIGNED);
    let text = |account: Value| render_at(&signed_status("a", account), SIGNED);
    let soon = json!({"refreshTokenExpiresAt": SIGNED + 3.0 * DAY});
    matches(
        &text(soon.clone()),
        r"(?m)Login\s+refresh token expires in 3 days \(\d{4}-\d\d-\d\d\) — run: teamrouter login$",
    );
    matches(
        &text(json!({"provider": "codex", "refreshTokenExpiresAt": SIGNED + 3.0 * DAY})),
        r"(?m)— run: teamrouter login --codex$",
    );
    matches(
        &text(json!({"refreshTokenExpiresAt": SIGNED - 2.0 * DAY})),
        r"(?m)Login\s+refresh token expired \(\d{4}-\d\d-\d\d\) — run: teamrouter login$",
    );
    let painted = |account: Value| {
        render_status(&signed_status("a", account), RenderOptions { color: true, now: SIGNED })
            .split('\n')
            .find(|l| l.contains("refresh token"))
            .unwrap_or_default()
            .to_string()
    };
    matches(&painted(soon), r"\x1b\[33mrefresh token");
    matches_not(&painted(json!({"refreshTokenExpiresAt": SIGNED + 20.0 * DAY})), r"\x1b\[33m");
}

// ── Money ────────────────────────────────────────────────────

/// `spend-warning.test.js`: what `normalizeSpend` makes of its payloads.
fn spend_of(payload: Value) -> Value {
    let spend = crate::oauth::normalize_spend(&payload);
    spend.map_or(Value::Null, |s| {
        let amount = |n: Option<f64>| n.map(js::value::number);
        json!({"enabled": s.enabled, "usedMinor": amount(s.used_minor), "limitMinor": amount(s.limit_minor),
            "currency": s.currency, "exponent": js::value::number(s.exponent), "userDisabled": s.user_disabled,
            "disabledReason": s.disabled_reason})
    })
}

fn billable(used: u32) -> Value {
    spend_of(json!({
        "extra_usage": {"is_enabled": true, "monthly_limit": 1000000, "used_credits": 0, "utilization": null,
            "currency": "USD", "decimal_places": 2, "disabled_reason": null, "user_disabled": false,
            "spend_limit_reached": false, "credits_ever_enabled": true},
        "spend": {"used": {"amount_minor": used, "currency": "USD", "exponent": 2},
            "limit": {"amount_minor": 1000000, "currency": "USD", "exponent": 2},
            "percent": 0, "severity": "normal", "enabled": true},
    }))
}

fn out_of_credits() -> Value {
    spend_of(json!({
        "extra_usage": {"is_enabled": false, "monthly_limit": 2000, "used_credits": 0, "utilization": 0,
            "currency": "EUR", "decimal_places": 2, "disabled_reason": "out_of_credits",
            "user_disabled": false, "spend_limit_reached": false, "credits_ever_enabled": true},
        "spend": {"used": {"amount_minor": 1500, "currency": "EUR", "exponent": 2},
            "limit": {"amount_minor": 2000, "currency": "EUR", "exponent": 2}},
    }))
}

fn never_enabled() -> Value {
    spend_of(json!({
        "extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null, "currency": null,
            "decimal_places": null, "disabled_reason": null, "user_disabled": false, "credits_ever_enabled": false},
        "spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2}, "enabled": false},
    }))
}

fn money_line(spend: Value, max_spend: Value) -> Option<String> {
    spend_line(&json!({"maxSpend": max_spend, "quota": {"spend": spend}}), Paint::plain())
}

// js: spend-warning.test.js:141
#[test]
fn warns_while_it_can_bill_and_louder_once_it_has() {
    assert_eq!(money_line(Value::Null, Value::Null), None);
    assert_eq!(money_line(never_enabled(), Value::Null), None);
    let can_bill = money_line(billable(0), Value::Null).unwrap();
    matches(&can_bill, "can bill real money");
    matches(&can_bill, r"\$0\.00 of \$10,000\.00");
    matches(&money_line(billable(4237), Value::Null).unwrap(), "billing real money");
    let past = money_line(out_of_credits(), Value::Null).unwrap();
    matches(&past, "€15\\.00 of €20\\.00 spent this month");
    matches(&past, "out_of_credits");
}

// js: spend-warning.test.js:161
#[test]
fn silent_for_accounts_that_cannot_bill() {
    let account = |name: &str, spend: Value| {
        json!({"name": name, "type": "oauth", "status": "active",
            "quota": {"unified5h": 0.2, "unified7d": 0.3, "spend": spend}, "usage": {}, "sessions": 0})
    };
    let out = render(&json!({"currentAccount": "a", "switchThreshold": 0.98, "routes": [], "sessions": {},
        "accounts": [account("plain", never_enabled()), account("noprobe", Value::Null)]}));
    matches_not(&out, "Spend");
}

// js: spend-warning.test.js:198
#[test]
fn draws_the_money_cap_beside_the_figure() {
    let line = |used: u32| money_line(billable(used), json!(20)).unwrap();
    matches(&line(1435), r"billing real money — \$14\.35 of \$10,000\.00 used this month, cap \$20\.00");
    matches(&line(0), r"can bill real money.*\$0\.00 of \$10,000\.00 used, cap \$20\.00");
    matches(&line(2000), r"spend cap reached — \$20\.00 of \$10,000\.00 used this month, cap \$20\.00");
    matches_not(&money_line(billable(1435), Value::Null).unwrap(), "cap");
}

// js: switch-threshold.test.js:89
#[test]
fn prints_the_threshold_as_set() {
    let status = json!({"currentAccount": "a", "switchThreshold": 0.995, "accounts": [], "blockedModels": []});
    matches(&render(&status), r"Switch at\s+99\.5%");
}

// js: switch-threshold.test.js:94
#[test]
fn whole_percentages_stay_whole() {
    let status = json!({"currentAccount": "a", "switchThreshold": 0.98, "accounts": [], "blockedModels": []});
    matches(&render(&status), r"Switch at\s+98%");
}
