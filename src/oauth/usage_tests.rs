use std::cell::Cell;

use super::*;
use crate::js::value::deep_equal;
use crate::transport::fetch::{FetchOptions, override_fetch};

fn read(bucket: Value) -> WindowReading {
    normalize_usage_bucket(&bucket).unwrap()
}

// js: quota-probe.test.js:14
// js: quota-probe.test.js:28
#[test]
fn a_bucket_is_a_fraction_and_a_time() {
    for (bucket, expected) in [
        (json!({"used_percentage": 42}), Some(0.42)),
        (json!({"utilization": 1}), Some(0.01)),
        (json!({"utilization": 2}), Some(0.02)),
        (json!({"utilization": 100}), Some(1.0)),
        (json!({"used_percentage": "30"}), Some(0.3)),
        (json!({"used_percentage": 1}), Some(0.01)),
        (json!({"used_percentage": "1"}), Some(0.01)),
        (json!({"usedPercentage": "1"}), Some(0.01)),
        (json!({"utilization": "1"}), Some(0.01)),
        (json!({"used_percentage": null, "utilization": 5}), Some(0.05)),
        (json!({"utilization": null}), None),
        (json!({}), None),
    ] {
        assert_eq!(read(bucket.clone()).utilization, expected, "{bucket}");
    }
    assert_eq!(normalize_usage_bucket(&json!(null)), None);
    for (reset, expected) in [
        (json!(1_700_000_000), Some(1.7e12)),
        (json!(1_700_000_000_000_i64), Some(1.7e12)),
        (json!("1700000000"), Some(1.7e12)),
        (json!("2026-01-01T00:00:00Z"), Some(date::parse("2026-01-01T00:00:00Z"))),
        (json!("soon"), None),
        (json!(" "), None),
        (json!(null), None),
    ] {
        assert_eq!(read(json!({"resets_at": reset})).reset_at, expected, "{reset}");
    }
}

fn scoped(name: &str, percent: i64, resets_at: Value) -> Value {
    json!({"kind": "weekly_scoped", "group": "weekly", "percent": percent, "resets_at": resets_at, "scope": {"model": {"display_name": name}}})
}

fn unscoped(kind: &str, group: &str, percent: i64) -> Value {
    json!({"kind": kind, "group": group, "percent": percent, "scope": null})
}

// js: quota-probe.test.js:36
#[test]
fn a_models_weekly_limit_is_found_in_the_list() {
    let data = json!({"limits": [
        unscoped("session", "session", 47), unscoped("weekly_all", "weekly", 8), scoped("Fable", 100, json!("2026-07-03T17:00:00Z")),
    ]});
    let find = |data: &Value, name: &'static str| find_scoped_weekly_limit(data, |n| n.eq_ignore_ascii_case(name));
    let bucket = read(find(&data, "fable").unwrap());
    assert_eq!((bucket.utilization, bucket.reset_at), (Some(1.0), Some(date::parse("2026-07-03T17:00:00Z"))));
    assert_eq!(find(&data, "sonnet"), None);
    assert_eq!(find(&json!({}), "fable"), None);
    assert_eq!(find(&json!({"limits": []}), "fable"), None);
}

// js: scoped-weekly.test.js:28
// js: scoped-weekly.test.js:37
// js: scoped-weekly.test.js:43
#[test]
fn every_scoped_limit_is_read_by_upstreams_name() {
    let limits = scoped_weekly_limits(&json!({"limits": [
        unscoped("session", "session", 44),
        unscoped("weekly_all", "weekly", 18),
        scoped("Fable", 0, json!(null)),
        scoped(" Opus ", 95, json!("2026-09-05T00:00:00Z")),
    ]}));
    assert_eq!(limits.keys().collect::<Vec<_>>(), ["fable", "opus"]);
    assert_eq!(limits["fable"], WindowReading { utilization: Some(0.0), reset_at: None });
    let opus = WindowReading { utilization: Some(0.95), reset_at: Some(date::parse("2026-09-05T00:00:00Z")) };
    assert_eq!(limits["opus"], opus);
    for bad in [
        json!(null),
        json!({}),
        json!({"limits": "nope"}),
        json!({"limits": [{"group": "weekly", "scope": {"model": {}}}, null]}),
    ] {
        assert!(scoped_weekly_limits(&bad).is_empty(), "{bad}");
    }
}

// js: quota-probe.test.js:106
// js: quota-probe.test.js:114
// js: quota-probe.test.js:124
#[test]
fn a_family_is_read_from_the_list_which_also_says_what_is_missing() {
    let payload = |data: Value| normalize_usage_payload(&data, 0.0);
    let usage = payload(json!({
        "five_hour": {"utilization": 15, "resets_at": "2026-09-02T13:59:59Z"},
        "seven_day": {"utilization": 6, "resets_at": "2026-09-04T03:59:59Z"},
        "seven_day_sonnet": null,
        "limits": [unscoped("session", "session", 15), unscoped("weekly_all", "weekly", 6), scoped("Fable", 0, json!(null))],
    }));
    assert_eq!(usage.five_hour.unwrap().utilization, Some(0.15));
    assert_eq!(usage.seven_day_fable, Some(WindowReading { utilization: Some(0.0), reset_at: None }));
    assert_eq!(usage.seven_day_sonnet, None);
    assert!(usage.scoped_weekly_listed && usage.session_listed);

    let listed = payload(json!({"limits": [scoped("Sonnet", 40, json!("2026-09-04T03:59:59Z"))]}));
    assert_eq!(listed.seven_day_sonnet.unwrap().utilization, Some(0.4));
    assert!(!listed.session_listed);
    let old_key = payload(json!({"seven_day_sonnet": {"utilization": 70}, "limits": []}));
    assert_eq!(old_key.seven_day_sonnet.unwrap().utilization, Some(0.7));

    let silent = payload(json!({"five_hour": {"utilization": 3}}));
    assert_eq!((silent.seven_day_fable, silent.seven_day_sonnet), (None, None));
    assert!(!silent.scoped_weekly_listed && !silent.session_listed);
}

// ── Money ────────────────────────────────────────────────────

fn out_of_credits() -> Value {
    json!({
        "extra_usage": {"is_enabled": false, "currency": "EUR", "decimal_places": 2, "disabled_reason": "out_of_credits", "user_disabled": false},
        "spend": {"used": {"amount_minor": 1500, "currency": "EUR", "exponent": 2}, "limit": {"amount_minor": 2000, "currency": "EUR", "exponent": 2}},
    })
}

// js: spend-warning.test.js:50
// js: spend-warning.test.js:61
// js: spend-warning.test.js:73
#[test]
fn spending_is_what_the_account_itself_can_bill() {
    let billable = json!({
        "extra_usage": {"is_enabled": true, "monthly_limit": 1_000_000, "currency": "USD", "decimal_places": 2, "disabled_reason": null, "user_disabled": false},
        "spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2}, "limit": {"amount_minor": 1_000_000, "currency": "USD", "exponent": 2}, "enabled": true},
    });
    assert!(normalize_spend(&billable).unwrap().enabled);
    let refused = normalize_spend(&out_of_credits()).unwrap();
    assert_eq!(
        refused,
        Spend {
            enabled: false,
            used_minor: Some(1500.0),
            limit_minor: Some(2000.0),
            currency: Some("EUR".into()),
            exponent: 2.0,
            user_disabled: false,
            disabled_reason: Some("out_of_credits".into()),
        }
    );
    // `spend.enabled` is not the authority.
    let never = json!({"extra_usage": {"is_enabled": false, "currency": null, "decimal_places": null}, "spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2}, "enabled": true}});
    assert!(!normalize_spend(&never).unwrap().enabled);
    assert_eq!(normalize_spend(&json!({})), None);
    let mine =
        normalize_spend(&json!({"extra_usage": {"is_enabled": false, "user_disabled": true}, "spend": {}})).unwrap();
    assert!(mine.user_disabled);
    let yen = normalize_spend(&json!({
        "extra_usage": {"is_enabled": true, "currency": "JPY", "decimal_places": 0},
        "spend": {"used": {"amount_minor": 500, "currency": "JPY", "exponent": 0}},
    }));
    assert_eq!(format_money(yen.as_ref()), "\u{a5}500");
}

// js: spend-warning.test.js:79
#[test]
fn money_is_shown_in_its_own_currency() {
    let shown = |used: Option<f64>, limit: Option<f64>, currency: &str, exponent: f64| {
        format_money(Some(&Spend {
            used_minor: used,
            limit_minor: limit,
            currency: Some(currency.into()),
            exponent,
            ..Spend::default()
        }))
    };
    assert_eq!(shown(Some(0.0), Some(1e6), "USD", 2.0), "$0.00 of $10,000.00");
    assert_eq!(shown(Some(4237.0), None, "USD", 2.0), "$42.37");
    assert_eq!(shown(Some(42.0), Some(100.0), "XYZ", 2.0), "0.42 XYZ of 1.00 XYZ");
    assert_eq!(shown(None, Some(100.0), "GBP", 2.0), "cap \u{a3}1.00");
    assert_eq!(shown(None, None, "GBP", 2.0), "unknown");
    assert_eq!(format_money(None), "unknown");
    // No currency has such a minor unit.
    for exponent in [-1.0, 101.0, 7.0, 2.5] {
        assert_eq!(shown(Some(4237.0), None, "USD", exponent), "unknown", "{exponent}");
    }
    assert_eq!(shown(Some(1_234_567.0), None, "USD", 6.0), "$1.234567");
}

// ── Banked resets ────────────────────────────────────────────

fn now() -> f64 {
    date::parse("2026-10-04T00:00:00Z")
}

fn ends() -> f64 {
    date::parse("2026-10-22T16:00:00Z")
}

fn changed(mut value: Value, changes: Value) -> Value {
    for (key, change) in changes.as_object().unwrap() {
        value[key] = change.clone();
    }
    value
}

/// A grant as a live account had it, its id included.
fn grant(changes: Value) -> Value {
    let live = json!({
        "id": "grant-handle-that-spends-it",
        "label": "Claude Opus 5.5 launch: one usage-limit reset for Pro and Max",
        "resets_total": 1,
        "resets_left": 1,
        "starts_at": "2026-09-22T16:00:00+00:00",
        "ends_at": "2026-10-22T16:00:00+00:00",
        "clears": ["five_hour", "seven_day", "seven_day_overage_included"],
        "paused": false,
        "usable_now": true,
    });
    changed(live, changes)
}

fn fable_grant() -> Value {
    grant(json!({"ends_at": "2027-03-09T07:59:00+00:00", "clears": ["seven_day_overage_included"]}))
}

fn block(grants: Value) -> Value {
    json!({"eligible": true, "ineligible_reason": null, "grants": grants, "next_grant_id": "next-grant-handle"})
}

fn held(grants: Value) -> BankedResets {
    banked_resets(&block(grants), now()).unwrap()
}

fn general(available: f64, applicable: f64, expires_at: Option<f64>) -> BankedResets {
    BankedResets { available, applicable, expires_at, ..BankedResets::default() }
}

// js: claude-banked-resets.test.js:48
// js: claude-banked-resets.test.js:52
// js: claude-banked-resets.test.js:58
// js: claude-banked-resets.test.js:80
// js: claude-banked-resets.test.js:85
// js: claude-banked-resets.test.js:92
#[test]
fn live_grants_are_counted_with_their_end() {
    let one = general(1.0, 1.0, Some(ends()));
    assert_eq!(held(json!([grant(json!({}))])), one);
    let usage = normalize_usage_payload(
        &json!({"five_hour": {"utilization": 0}, "seven_day": {"utilization": 100}, "cedar_ember": block(json!([grant(json!({}))]))}),
        now(),
    );
    assert_eq!((usage.seven_day.unwrap().utilization, usage.reset_credits), (Some(1.0), Some(one)));
    assert!(!format!("{usage:?}").contains("grant-handle"));

    let at = |time| banked_resets(&block(json!([grant(json!({}))])), time).unwrap().available;
    assert_eq!((at(ends()), at(ends() - 1.0)), (0.0, 1.0));
    for unusable in [json!({"usable_now": false}), json!({"paused": true})] {
        assert_eq!(held(json!([grant(unusable)])), general(1.0, 0.0, Some(ends())));
    }
    let sooner = grant(json!({"ends_at": "2026-10-10T00:00:00+00:00", "usable_now": false}));
    assert_eq!(held(json!([grant(json!({})), sooner])), general(2.0, 1.0, Some(date::parse("2026-10-10T00:00:00Z"))));
}

// js: claude-banked-resets.test.js:63
// js: claude-banked-resets.test.js:74
// js: claude-banked-resets.test.js:98
#[test]
fn nothing_said_is_not_zero_and_a_count_is_bounded() {
    for silent in [
        json!(null),
        json!("yes"),
        json!({"eligible": false, "ineligible_reason": "cli_version", "grants": []}),
        json!({"eligible": false, "ineligible_reason": "surface"}),
        json!({"eligible": true}),
    ] {
        assert_eq!(banked_resets(&silent, now()), None, "{silent}");
    }
    assert_eq!(normalize_usage_payload(&json!({"five_hour": {"utilization": 5}}), now()).reset_credits, None);
    assert_eq!(held(json!([])), BankedResets::default());
    assert_eq!(held(json!([grant(json!({"resets_left": 0}))])), BankedResets::default());
    let hostile = held(json!([
        grant(json!({"resets_left": "lots"})),
        grant(json!({"resets_left": -3})),
        null,
        "x",
        grant(json!({"resets_left": 1e9})),
        grant(json!({"resets_left": 1.7, "ends_at": null})),
    ]));
    assert_eq!((hostile.available, hostile.expires_at), (99.0, Some(ends())));
}

// js: claude-banked-resets.test.js:202
// js: claude-banked-resets.test.js:236
#[test]
fn fable_resets_are_counted_and_dated_apart() {
    let three = held(json!([grant(json!({})), fable_grant(), fable_grant()]));
    assert_eq!((three.available, three.fable), (3.0, 2.0));
    assert_eq!(held(json!([grant(json!({}))])).fable, 0.0);
    // On one plan it clears the five-hour window as well.
    let team = changed(fable_grant(), json!({"clears": ["five_hour", "seven_day_overage_included"]}));
    assert_eq!(held(json!([team])).fable, 1.0);
    assert_eq!(held(json!([grant(json!({"clears": "seven_day_overage_included"}))])).fable, 0.0);

    let fable_ends = Some(date::parse("2027-03-09T07:59:00Z"));
    let mixed = held(json!([fable_grant(), grant(json!({}))]));
    assert_eq!((mixed.expires_at, mixed.fable_expires_at), (Some(ends()), fable_ends));
    let only = held(json!([fable_grant()]));
    assert_eq!((only.expires_at, only.fable_expires_at), (None, fable_ends));
    assert_eq!(held(json!([grant(json!({}))])).fable_expires_at, None);
}

// js: claude-banked-resets.test.js:109
#[tokio::test(flavor = "local")]
async fn the_read_asks_as_claude_code() {
    let calls = Rc::new(RefCell::new(Vec::new()));
    let seen = calls.clone();
    let payload = json!({"cedar_ember": block(json!([grant(json!({}))]))});
    let answer = payload.clone();
    let _fetch = override_fetch(move |url, options: FetchOptions| {
        seen.borrow_mut().push((url, options.headers));
        std::future::ready(Ok(FetchResponse::json_body(200, &answer)))
    });
    let _clock = clock::freeze(now());
    let raw = Rc::new(Cell::new(false));
    let on_payload = |data: &Value| raw.set(deep_equal(data, &payload));
    let usage = fetch_usage("tok", None, Some(&on_payload)).await.unwrap();
    assert_eq!(usage.reset_credits.unwrap().available, 1.0);
    assert!(raw.get());
    let calls = calls.borrow();
    let (url, headers) = &calls[0];
    assert!(calls.len() == 1 && url.ends_with("/api/oauth/usage?cedar_ember=1"));
    assert_eq!(headers.get("authorization"), Some("Bearer tok"));
    assert_eq!(headers.get("anthropic-beta"), Some("oauth-2025-04-20"));
    let agent = headers.get("user-agent").unwrap();
    let version = agent.strip_prefix("claude-cli/").and_then(|a| a.strip_suffix(" (external, cli)")).unwrap();
    let parts: Vec<u32> = version.split('.').map(|n| n.parse().unwrap()).collect();
    assert!(parts >= vec![2, 1, 280], "{version} is below the floor of the endpoint");
}

#[tokio::test(flavor = "local")]
async fn a_failed_read_says_when_to_come_back() {
    let _clock = clock::freeze(now());
    let answer = |status: u16, retry: Option<&'static str>| {
        override_fetch(move |_, _| {
            let mut headers = Headers::new();
            if let Some(retry) = retry {
                headers.set("retry-after", retry);
            }
            std::future::ready(Ok(FetchResponse::new(status, headers, r#"{"error":{"message":"slow down"}}"#)))
        })
    };
    for (retry, expected) in [
        (Some("30"), Some(now() + 30_000.0)),
        (Some("Sun, 04 Oct 2026 00:01:00 GMT"), Some(now() + 60_000.0)),
        (Some("Sat, 03 Oct 2026 00:01:00 GMT"), Some(now())),
        (Some("soon"), None),
        (None, None),
    ] {
        let _fetch = answer(429, retry);
        let expected = UsageError { error: "HTTP 429: slow down".into(), status: Some(429), retry_at: expected };
        assert_eq!(fetch_usage("tok", None, None).await, Err(expected));
    }
    let _fetch = override_fetch(|_, _| std::future::ready(Err(Error::type_error("fetch failed"))));
    let expected = UsageError { error: "fetch failed".into(), status: None, retry_at: None };
    assert_eq!(fetch_usage("tok", None, None).await, Err(expected));
}
