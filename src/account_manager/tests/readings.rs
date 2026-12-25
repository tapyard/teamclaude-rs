//! Quota readings: headers, probes, profiles.

use super::*;
use crate::clock::freeze;
use crate::codex_usage::{CodexModelLimit, CodexUsage, ResetCreditCounts, normalize_codex_usage_payload};
use crate::console;
use crate::js::date;
use crate::oauth::{Usage, normalize_usage_payload};
use crate::outside_spend::OutsideSpendState;

fn now0() -> f64 {
    date::parse("2026-11-02T12:00:00Z")
}

fn one(extra: Value) -> (Rc<AccountManager>, AccountRef) {
    let m = manager(json!([oauth("a", extra)]));
    let account = m.account(0).unwrap();
    (m, account)
}

fn codex(extra: Value) -> (Rc<AccountManager>, AccountRef) {
    let mut entry = json!({"provider": "codex", "accountId": "a-id"});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    one(entry)
}

/// The quota, copied out to be compared.
fn q(a: &AccountRef) -> Quota {
    a.borrow().quota.clone()
}

fn iso(ms: f64) -> String {
    date::iso_string(ms)
}

fn probe(m: &AccountManager, payload: Value) {
    m.apply_usage_data(0, &normalize_usage_payload(&payload, now_ms()));
}

fn week() -> Value {
    json!({"utilization": 40, "resets_at": iso(now_ms() + 3.0 * DAY)})
}

fn x_codex(fields: &[(&str, &str)]) -> Headers {
    headers("x-codex-", &fields.iter().map(|(name, value)| (*name, (*value).to_string())).collect::<Vec<_>>())
}

// ── Near a limit ─────────────────────────────────────────────

// js: near-quota-bucket.test.js:19
// js: near-quota-bucket.test.js:26
// js: near-quota-bucket.test.js:34
// js: near-quota-bucket.test.js:41
// js: near-quota-bucket.test.js:48
// js: near-quota-bucket.test.js:58
#[test]
fn the_bucket_that_fired_is_named_with_its_own_number() {
    let (m, a) = one(json!({}));
    for (readings, model, bucket, pct) in [
        (json!({"unified5h": 0.99, "unified7d": 0.52}), None, Some("unified5h"), 99.0),
        (json!({"unified5h": 0.10, "unified7d": 0.99}), None, Some("unified7d"), 99.0),
        (json!({"unified5h": 0.10, "unified7dFable": 0.99, "unified7d": 0.20}), FABLE, Some("unified7dFable"), 99.0),
        (json!({"unified5h": 0.40, "unified7d": 0.52}), None, None, 0.0),
        (json!({"unified5h": null, "tokensLimit": 1000, "tokensRemaining": 10}), None, Some("tokens"), 99.0),
    ] {
        set_quota(&a, readings.clone());
        assert_eq!(m.near_quota_bucket(&a, model).as_deref(), bucket, "{readings}");
        assert_eq!(m.is_near_quota(&a, model), bucket.is_some());
        if let Some(bucket) = bucket {
            assert_eq!(m.bucket_pct(&a, bucket, model), Some(pct));
        }
    }
}

// js: near-quota-bucket.test.js:69
#[test]
fn an_answer_says_that_the_next_request_moves() {
    let printed = console::capture();
    let (m, a) = one(json!({}));
    set_quota(&a, json!({"unified5h": 0.99, "unified7d": 0.52}));
    m.update_quota(0, &Headers::new(), None, None);
    assert_eq!(printed.lines(), ["[TeamRouter] Account \"a\" at 99% unified5h usage — will switch on next request"]);
}

fn standard(bucket: &str, limit: &str, remaining: &str, reset: &str) -> Headers {
    headers(
        &format!("anthropic-ratelimit-{bucket}-"),
        &[("limit", limit.into()), ("remaining", remaining.into()), ("reset", reset.into())],
    )
}

// js: near-quota-bucket.test.js:101
// js: near-quota-bucket.test.js:189
// js: near-quota-bucket.test.js:200
#[test]
fn a_limit_that_is_no_positive_number_is_no_reading() {
    let soon = iso(now_ms() + 60_000.0);
    let long = "9".repeat(400);
    for (limit, remaining) in [("0", "0"), ("0", "5"), ("-10", "5"), (long.as_str(), "500"), ("abc", "1")] {
        for bucket in ["tokens", "requests"] {
            let (m, a) = one(json!({"maxUsage": 0.6}));
            m.update_quota(0, &standard(bucket, limit, remaining, &soon), None, None);
            let what = format!("{bucket} {limit}");
            assert_eq!((m.near_quota_bucket(&a, None), m.bucket_pct(&a, bucket, None)), (None, None), "{what}");
            assert_eq!((m.cap_exceeded(&a, None), m.max_utilization(&a.borrow(), None)), (None, 0.0), "{what}");
            let q = q(&a);
            assert_eq!(
                (q.tokens_limit, q.tokens_remaining, q.requests_limit, q.requests_remaining),
                (None, None, None, None)
            );
            assert_eq!(q.resets_at, None, "{what}");
            // The usage summary leaves such a quota out.
            assert_eq!(m.get_quota_summary()["accounts"][0]["buckets"].get(bucket), None);
        }
    }
}

// js: near-quota-bucket.test.js:124
// js: near-quota-bucket.test.js:137
// js: near-quota-bucket.test.js:153
// js: near-quota-bucket.test.js:163
#[test]
fn a_refused_reading_leaves_the_held_pair_whole() {
    let soon = iso(now_ms() + 60_000.0);
    for bucket in ["tokens", "requests"] {
        let (m, a) = one(json!({"maxUsage": 0.6}));
        m.update_quota(0, &standard(bucket, "1000", "100", &soon), None, None);
        let is_held = |pct: f64| {
            assert_eq!(m.cap_exceeded(&a, None).as_deref(), Some(bucket));
            assert_eq!(m.bucket_pct(&a, bucket, None), Some(pct));
            assert_eq!(q(&a).resets_at.as_deref(), Some(soon.as_str()));
        };
        is_held(90.0);
        for (limit, remaining, reset) in [
            ("0", "0", soon.clone()),
            ("abc", "0", soon.clone()),
            ("0", "950", soon.clone()),
            ("0", "5000", soon.clone()),
            ("0", "950", iso(now_ms() - 1000.0)),
            ("0", "950", "9999-12-31T23:59:59Z".into()),
        ] {
            m.update_quota(0, &standard(bucket, limit, remaining, &reset), None, None);
            is_held(90.0);
        }
        let remaining = [(format!("anthropic-ratelimit-{bucket}-remaining"), "50")];
        m.update_quota(0, &Headers::from([(remaining[0].0.as_str(), "50")]), None, None);
        is_held(95.0);
    }
}

// js: near-quota-bucket.test.js:174
#[test]
fn the_shared_reset_is_taken_from_the_quota_that_was_read() {
    let (m, a) = one(json!({"maxUsage": 0.6}));
    m.update_quota(0, &standard("tokens", "1000", "100", &iso(now_ms() + 60_000.0)), None, None);
    let requests_reset = iso(now_ms() + 120_000.0);
    let mut both = standard("tokens", "0", "950", "9999-12-31T23:59:59Z");
    for (name, value) in standard("requests", "50", "49", &requests_reset).iter() {
        both.set(name, value);
    }
    m.update_quota(0, &both, None, None);
    let quota = q(&a);
    assert_eq!(
        (quota.resets_at.as_deref(), quota.tokens_limit, quota.tokens_remaining),
        (Some(requests_reset.as_str()), Some(1000.0), Some(100.0))
    );
    assert_eq!(m.cap_exceeded(&a, None).as_deref(), Some("tokens"));
}

// ── Response headers ─────────────────────────────────────────

// js: upstream-header-hardening.test.js:26
// js: upstream-header-hardening.test.js:54
#[test]
fn a_reset_that_does_not_parse_is_ignored() {
    let (m, a) = one(json!({}));
    let reset = seconds(now_ms() + HOUR);
    m.update_quota(0, &unified(&[("5h-utilization", "1"), ("5h-reset", &reset)]), None, None);
    m.update_quota(0, &unified(&[("5h-utilization", "1"), ("5h-reset", "never")]), None, None);
    assert_eq!(q(&a).unified_5h_reset, Some(reset.parse::<f64>().unwrap() * 1000.0));
    assert!(m.is_near_quota(&a, None));
    set_quota(&a, json!({"unified5hReset": now_ms() - 1.0}));
    assert!(!m.is_near_quota(&a, None) && q(&a).unified_5h.is_none());

    let (m, a) = one(json!({}));
    let mut bad = unified(&[("5h-reset", "never"), ("7d-reset", "-5"), ("7d_oi-reset", "NaN")]);
    bad.set("anthropic-ratelimit-tokens-reset", "tomorrow-ish");
    m.update_quota(0, &bad, None, None);
    let quota = q(&a);
    assert_eq!((quota.unified_5h_reset, quota.unified_7d_reset, quota.unified_7d_fable_reset), (None, None, None));
    assert_eq!(quota.resets_at, None);
    let mut good = unified(&[("5h-reset", "1900000000")]);
    good.set("anthropic-ratelimit-tokens-reset", "2030-01-01T00:00:00Z");
    m.update_quota(0, &good, None, None);
    assert_eq!((q(&a).unified_5h_reset, q(&a).resets_at.as_deref()), (Some(1.9e12), Some("2030-01-01T00:00:00Z")));
}

// js: upstream-header-hardening.test.js:78
// js: upstream-header-hardening.test.js:87
// js: upstream-header-hardening.test.js:94
#[test]
fn text_from_upstream_is_cleaned_before_it_is_kept() {
    let (m, a) = one(json!({}));
    m.update_quota(0, &unified(&[("status", &format!("rejected\x1b[2J\n{}", "x".repeat(100)))]), None, None);
    let status = q(&a).unified_status.unwrap();
    assert!(status.starts_with("rejected") && status.len() <= 32 && !status.contains(char::is_control));
    m.update_quota(0, &unified(&[("status", "rejected")]), None, None);
    assert_eq!(q(&a).unified_status.as_deref(), Some("rejected"));
    assert_eq!(m.unavailable_reason(&a, None, None), Some("upstream-rejected"));

    let (m, a) = codex(json!({}));
    m.update_quota(
        0,
        &x_codex(&[
            ("plan-type", "pro\x1b[31m"),
            ("fox-primary-used-percent", "10"),
            ("fox-primary-window-minutes", "10080"),
            ("fox-limit-name", "GPT\x1b[1;1H-Spark"),
        ]),
        None,
        None,
    );
    assert_eq!(
        (q(&a).plan_type.as_deref(), q(&a).codex_model_buckets["fox"].name.as_str()),
        (Some("pro"), "GPT -Spark")
    );
}

// js: upstream-header-hardening.test.js:107
// js: codex-model-limits.test.js:111
#[test]
fn tables_keyed_by_upstream_and_clients_are_bounded() {
    let (m, a) = codex(json!({}));
    let family = |i: u32| {
        x_codex(&[
            (&format!("fam{i}-primary-used-percent"), "10"),
            (&format!("fam{i}-primary-window-minutes"), "10080"),
        ])
    };
    for i in 0..40 {
        m.update_quota(0, &family(i), None, None);
        a.update(|a| a.quota.codex_model_buckets.values_mut().for_each(|b| b.seen_at -= 1.0));
    }
    m.update_quota(0, &family(39), None, None);
    let buckets = q(&a).codex_model_buckets;
    assert_eq!((buckets.len(), buckets.contains_key("fam0"), buckets.contains_key("fam39")), (32, false, true));

    let (m, a) = codex(json!({}));
    let active =
        |limit: &str, model: String| m.update_quota(0, &x_codex(&[("active-limit", limit)]), Some(&model), None);
    (0..100).for_each(|i| active("codex", format!("m{i}")));
    active("premium", "m80".into());
    (0..20).for_each(|i| active("codex", format!("new{i}")));
    let limits = q(&a).codex_model_limits;
    let get = |model: &str| limits.get(model).map(String::as_str);
    assert_eq!(
        (limits.len(), get("m80"), get("new19"), get("m88"), get("m89")),
        (32, Some("premium"), Some("codex"), None, Some("codex"))
    );
    assert_eq!(a.borrow().usage.recent_models.len(), 8);
}

// js: unified-status-family.test.js:34
// js: unified-status-family.test.js:44
// js: unified-status-family.test.js:56
#[test]
fn a_rejection_of_a_family_does_not_bar_the_account() {
    let haiku = Some("claude-haiku-4-5-20251001");
    let reset = seconds(now_ms() + 3.0 * DAY);
    let cap_hit = |status_5h: &str, used_5h: &str| {
        unified(&[
            ("5h-status", status_5h),
            ("5h-utilization", used_5h),
            ("5h-reset", &reset),
            ("7d-status", "allowed"),
            ("7d-utilization", "0.52"),
            ("7d-reset", &reset),
            ("7d_oi-status", "rejected"),
            ("7d_oi-utilization", "1.01"),
            ("7d_oi-reset", &reset),
            ("status", "rejected"),
        ])
    };
    let (m, a) = one(json!({}));
    m.update_quota(0, &cap_hit("allowed", "0.01"), None, None);
    assert_eq!((m.unavailable_reason(&a, FABLE, None), m.unavailable_reason(&a, haiku, None)), (Some("quota"), None));
    assert_eq!(q(&a).unified_status.as_deref(), Some("allowed"));
    let (m, a) = one(json!({}));
    m.update_quota(0, &cap_hit("rejected", "0.90"), None, None);
    assert_eq!(m.unavailable_reason(&a, haiku, None), Some("upstream-rejected"));
    let (m, a) = one(json!({}));
    set_quota(&a, json!({"unified5h": 0.1, "unified7d": 0.2, "unified7dReset": now_ms() + 3.0 * DAY}));
    m.update_quota(0, &unified(&[("status", "rejected")]), None, None);
    assert_eq!(m.unavailable_reason(&a, haiku, None), Some("upstream-rejected"));
}

// js: quota-probe.test.js:207
#[test]
fn fables_week_comes_from_its_own_headers() {
    let (m, a) = one(json!({}));
    let reset = seconds(now_ms() + HOUR);
    m.update_quota(
        0,
        &unified(&[
            ("7d-utilization", "0.56"),
            ("7d-reset", &reset),
            ("7d_oi-utilization", "1.01"),
            ("7d_oi-reset", &reset),
        ]),
        None,
        None,
    );
    let quota = q(&a);
    assert_eq!((quota.unified_7d, quota.unified_7d_fable), (Some(0.56), Some(1.01)));
    assert_eq!(quota.unified_7d_fable_reset, Some(reset.parse::<f64>().unwrap() * 1000.0));
}

// js: adaptive-distribution.test.js:204
#[test]
fn only_the_windows_an_answer_refreshed_reach_the_learner() {
    let (m, _) = one(json!({}));
    let last = |bucket: &str| m.burn_rate_learner.borrow().slot(0, bucket).and_then(|s| s.last_u);
    m.update_quota(0, &unified(&[("7d-utilization", "0.10"), ("7d_oi-utilization", "0.20")]), None, None);
    assert_eq!((last("unified7d"), last("unified7dFable"), last("unified5h")), (Some(0.10), Some(0.20), None));
    m.burn_rate_learner.borrow_mut().forget(0);
    m.update_quota(0, &unified(&[("7d-utilization", "0.11")]), None, None);
    assert_eq!((last("unified7d"), last("unified7dFable")), (Some(0.11), None));
}

// ── When a window was seen ───────────────────────────────────

fn seen(a: &AccountRef) -> (Option<f64>, Option<f64>) {
    a.with(|a| (a.quota.unified_5h_seen_at, a.quota.unified_7d_seen_at))
}

// js: quota-seen-at.test.js:27
#[test]
fn an_anthropic_answer_stamps_the_windows_it_states() {
    let start = now0();
    let clock = freeze(start);
    let (m, a) = one(json!({}));
    assert_eq!(seen(&a), (None, None));
    let update = |fields: &[(&str, &str)]| m.update_quota(0, &unified(fields), None, None);
    update(&[("5h-utilization", "0.2"), ("5h-reset", &seconds(start + 3.0 * HOUR)), ("7d-utilization", "0.4")]);
    assert_eq!(seen(&a), (Some(start), Some(start)));
    clock.advance(60_000.0);
    update(&[]);
    update(&[("7d-reset", &seconds(start + DAY))]);
    update(&[("5h-utilization", "oops"), ("7d-utilization", "")]);
    update(&[("7d_oi-utilization", "0.9")]);
    assert_eq!((seen(&a), q(&a).unified_7d_fable_seen_at), ((Some(start), Some(start)), Some(start + 60_000.0)));
    clock.advance(60_000.0);
    update(&[("7d-utilization", "0")]);
    assert_eq!(seen(&a), (Some(start), Some(start + 120_000.0)));
}

// js: quota-seen-at.test.js:63
// js: quota-seen-at.test.js:156
#[test]
fn a_probe_stamps_the_windows_it_states_and_a_reset_drops_the_stamp() {
    let start = now0();
    let clock = freeze(start);
    let (m, a) = one(json!({}));
    let window =
        |utilization: Option<f64>, reset_at: f64| Some(WindowReading { utilization, reset_at: Some(reset_at) });
    let read = |five_hour, seven_day, seven_day_fable| {
        m.apply_usage_data(0, &Usage { five_hour, seven_day, seven_day_fable, ..Default::default() });
    };
    read(window(Some(0.2), start + HOUR), window(Some(0.4), start + DAY), None);
    clock.advance(60_000.0);
    read(None, None, None);
    read(window(None, start + 2.0 * HOUR), None, None);
    read(None, window(None, start + 2.0 * DAY), None);
    read(None, None, window(Some(0.5), start + DAY));
    assert_eq!(seen(&a), (Some(start), Some(start)));
    assert_eq!((q(&a).unified_5h_reset, q(&a).unified_7d_reset), (Some(start + 2.0 * HOUR), Some(start + 2.0 * DAY)));
    read(window(Some(0.3), start + HOUR), None, None);
    assert_eq!(seen(&a), (Some(start + 60_000.0), Some(start)));
    clock.set(start + HOUR);
    m.sweep_expired_quotas();
    assert_eq!((q(&a).unified_5h, seen(&a)), (None, (None, Some(start))));
    clock.advance(2.0 * DAY);
    m.sweep_expired_quotas();
    assert_eq!((q(&a).unified_7d, seen(&a)), (None, (None, None)));
}

// js: quota-seen-at.test.js:90
#[test]
fn a_codex_answer_stamps_the_windows_it_states() {
    let start = now0();
    let clock = freeze(start);
    let (m, a) = codex(json!({}));
    let update = |fields: &[(&str, &str)]| m.update_quota(0, &x_codex(fields), None, None);
    update(&[("primary-used-percent", "35"), ("primary-window-minutes", "10080")]);
    assert_eq!(seen(&a), (None, Some(start)));
    clock.advance(60_000.0);
    update(&[]);
    update(&[("secondary-used-percent", "0"), ("secondary-window-minutes", "0")]);
    update(&[("bengalfox-primary-used-percent", "12"), ("bengalfox-primary-window-minutes", "10080")]);
    update(&[("primary-reset-at", &seconds(start + DAY)), ("primary-window-minutes", "10080")]);
    update(&[("primary-used-percent", "oops"), ("primary-window-minutes", "10080")]);
    assert_eq!(seen(&a), (None, Some(start)));
    assert_eq!(q(&a).codex_model_buckets["bengalfox"].seen_at, start + 60_000.0);
    update(&[("secondary-used-percent", "5"), ("secondary-window-minutes", "300")]);
    assert_eq!(seen(&a), (Some(start + 60_000.0), Some(start)));
    clock.advance(60_000.0);
    update(&[("bengalfox-secondary-used-percent", "9"), ("bengalfox-secondary-window-minutes", "300")]);
    assert_eq!((q(&a).unified_5h, seen(&a)), (Some(0.09), (Some(start + 120_000.0), Some(start))));
}

// js: quota-seen-at.test.js:133
#[test]
fn a_codex_usage_read_stamps_the_windows_it_states() {
    let start = now0();
    let clock = freeze(start);
    let (m, a) = codex(json!({}));
    let window =
        |utilization, reset_at| Some(WindowReading { utilization: Some(utilization), reset_at: Some(reset_at) });
    m.apply_codex_usage_data(0, &CodexUsage { seven_day: window(0.5, start + DAY), ..Default::default() });
    clock.advance(60_000.0);
    m.apply_codex_usage_data(0, &CodexUsage::default());
    let credits = ResetCreditCounts { available: 1.0, applicable: Some(1.0) };
    m.apply_codex_usage_data(0, &CodexUsage { reset_credits: Some(credits), ..Default::default() });
    let limit =
        CodexModelLimit { slug: "bengalfox".into(), name: "GPT-5.6-Sol".into(), utilization: 0.1, reset_at: None };
    m.apply_codex_usage_data(0, &CodexUsage { model_buckets: vec![limit], ..Default::default() });
    assert_eq!(seen(&a), (None, Some(start)));
    let held = q(&a).reset_credits.unwrap();
    assert_eq!((held.available, held.applicable, held.seen_at, held.fable), (1.0, Some(1.0), start + 60_000.0, None));
    m.apply_codex_usage_data(0, &CodexUsage { five_hour: window(0.1, start + HOUR), ..Default::default() });
    assert_eq!(seen(&a), (Some(start + 60_000.0), Some(start)));
}

// ── The session window of a plan ─────────────────────────────

/// A session reading from before the plan changed, spent and with an hour to go.
fn stale_session(a: &AccountRef, more: Value) {
    set_quota(
        a,
        json!({"unified5h": 0.99, "unified5hReset": now_ms() + HOUR, "unified5hSeenAt": now_ms() - 60_000.0,
        "sessionWindowStated": true}),
    );
    set_quota(a, more);
}

fn five_hour(a: &AccountRef) -> (Option<f64>, Option<f64>, Option<f64>) {
    a.with(|a| (a.quota.unified_5h, a.quota.unified_5h_reset, a.quota.unified_5h_seen_at))
}

fn stated(a: &AccountRef) -> Option<bool> {
    a.borrow().quota.session_window_stated
}

// js: claude-session-window.test.js:55
#[test]
fn a_probe_with_a_week_and_no_session_window_clears_the_old_reading() {
    for payload in [
        json!({"five_hour": null, "seven_day": week()}),
        json!({"seven_day": week()}),
        json!({"five_hour": {"utilization": null, "resets_at": null}, "seven_day": week()}),
    ] {
        let (m, a) = one(json!({}));
        stale_session(&a, json!({"unifiedStatus": "rejected", "unifiedStatusSeenAt": now_ms() - 60_000.0}));
        assert_eq!(m.unavailable_reason(&a, None, None), Some("quota"));
        probe(&m, payload);
        let quota = q(&a);
        assert_eq!((stated(&a), five_hour(&a)), (Some(false), (None, None, None)));
        assert_eq!((quota.unified_7d, quota.weekly_window_stated, quota.unified_status), (Some(0.4), Some(true), None));
        assert_eq!(m.unavailable_reason(&a, None, None), None);
    }
}

// js: claude-session-window.test.js:85
// js: claude-session-window.test.js:108
#[test]
fn a_rejection_stays_while_a_weekly_reading_of_this_payload_explains_it() {
    let seen = now_ms() - 60_000.0;
    let fable = |used: f64| json!({"unified7dFable": used, "unified7dFableReset": now_ms() + DAY, "unified7dFableSeenAt": seen});
    let mut spent_week = week();
    spent_week["utilization"] = json!(99);
    let open_fable = json!([
        {"kind": "weekly_all", "group": "weekly", "percent": 40, "scope": null},
        {"kind": "weekly_scoped", "group": "weekly", "percent": 0, "resets_at": null, "scope": {"model": {"display_name": "Fable"}}},
    ]);
    for (payload, more, verdict, left) in [
        (json!({"five_hour": null, "seven_day": spent_week}), json!({}), "rejected", Some("rejected")),
        (json!({"five_hour": null, "seven_day": week()}), fable(0.99), "rejected", Some("rejected")),
        (json!({"five_hour": null, "seven_day": week()}), json!({}), "allowed_warning", Some("allowed_warning")),
        (json!({"five_hour": null, "seven_day": week(), "limits": open_fable}), fable(1.0), "rejected", None),
    ] {
        let (m, a) = one(json!({}));
        stale_session(&a, more);
        set_quota(&a, json!({"unifiedStatus": verdict, "unifiedStatusSeenAt": seen}));
        probe(&m, payload);
        assert_eq!((q(&a).unified_5h, q(&a).unified_status.as_deref()), (None, left));
        if left.is_none() {
            assert_eq!((q(&a).unified_7d_fable, m.unavailable_reason(&a, None, None)), (Some(0.0), None));
        }
    }
}

// js: claude-session-window.test.js:130
#[test]
fn clearing_a_reading_that_held_the_account_is_a_session_reset() {
    for (used, extra, pending) in [
        (0.99, json!({}), true),
        (0.5, json!({}), false),
        (0.7, json!({"maxUsage": 0.6}), true),
        (0.3, json!({"maxUsage": 0}), true),
    ] {
        let (m, a) = one(extra);
        stale_session(&a, json!({"unified5h": used}));
        probe(&m, json!({"five_hour": null, "seven_day": week()}));
        assert_eq!((q(&a).unified_5h, a.borrow().session_reset_pending), (None, pending), "{used}");
    }
}

// js: claude-session-window.test.js:153
// js: claude-session-window.test.js:198
#[test]
fn a_partial_payload_concludes_nothing_about_the_session_window() {
    let session = |percent: Value| json!({"kind": "session", "group": "session", "percent": percent, "scope": null});
    let weekly = json!({"kind": "weekly_all", "group": "weekly", "percent": 40, "scope": null});
    let in_an_hour = iso(now_ms() + HOUR);
    for (payload, new_reset) in [
        (json!({"five_hour": {"utilization": null, "resets_at": in_an_hour}, "seven_day": week()}), true),
        (json!({"five_hour": null, "seven_day": week(), "limits": [session(json!(99)), weekly]}), false),
        (json!({"seven_day": week(), "limits": [session(json!(null)), weekly]}), false),
        (json!({}), false),
        (json!({"five_hour": null, "seven_day": null}), false),
        (
            json!({"five_hour": {"utilization": null}, "seven_day": {"utilization": null, "resets_at": in_an_hour}}),
            false,
        ),
    ] {
        let (m, a) = one(json!({}));
        stale_session(&a, json!({}));
        let before = five_hour(&a);
        probe(&m, payload.clone());
        assert_eq!(
            (stated(&a), q(&a).unified_5h, q(&a).unified_5h_seen_at),
            (Some(true), before.0, before.2),
            "{payload}"
        );
        assert!(q(&a).unified_5h_reset.is_some() && (new_reset || q(&a).unified_5h_reset == before.1));
        if payload["seven_day"]["utilization"].is_number() {
            assert_eq!(q(&a).unified_7d, Some(0.4));
        }
        assert_eq!(m.unavailable_reason(&a, None, None), Some("quota"));
    }
    let (m, a) = one(json!({}));
    stale_session(&a, json!({}));
    probe(&m, json!({"five_hour": null, "seven_day": week(), "limits": [weekly]}));
    assert_eq!((stated(&a), five_hour(&a)), (Some(false), (None, None, None)));
}

/// What a subscription's answer carries, without the session window.
fn weekly_only(more: &[(&str, &str)]) -> Headers {
    let mut out = unified(&[
        ("7d-status", "allowed"),
        ("7d-utilization", "0.4"),
        ("7d-reset", &seconds(now_ms() + 3.0 * DAY)),
        ("status", "allowed"),
    ]);
    for (name, value) in more {
        out.set(&format!("{UNIFIED}{name}"), *value);
    }
    out
}

// js: claude-session-window.test.js:188
// js: claude-session-window.test.js:350
#[test]
fn a_session_reading_says_that_there_is_a_window() {
    let (m, a) = one(json!({}));
    set_quota(&a, json!({"sessionWindowStated": false}));
    probe(&m, json!({"five_hour": {"utilization": 0, "resets_at": null}, "seven_day": week()}));
    assert_eq!((stated(&a), q(&a).unified_5h), (Some(true), Some(0.0)));

    let reset = seconds(now_ms() + 3.0 * HOUR);
    m.update_quota(0, &weekly_only(&[]), None, None);
    assert_eq!(stated(&a), Some(false));
    m.update_quota(
        0,
        &weekly_only(&[("5h-status", "allowed"), ("5h-utilization", "0.2"), ("5h-reset", &reset)]),
        None,
        None,
    );
    assert_eq!((stated(&a), q(&a).unified_5h), (Some(true), Some(0.2)));
    probe(&m, json!({"five_hour": null, "seven_day": week()}));
    assert_eq!(stated(&a), Some(false));
    probe(&m, json!({"five_hour": {"utilization": 10, "resets_at": iso(now_ms() + HOUR)}, "seven_day": week()}));
    assert_eq!((stated(&a), q(&a).unified_5h), (Some(true), Some(0.1)));
}

// js: claude-session-window.test.js:219
// js: claude-session-window.test.js:235
// js: claude-session-window.test.js:248
// js: claude-session-window.test.js:271
#[test]
fn headers_note_the_missing_window_only_when_nothing_speaks_against_it() {
    let (m, a) = one(json!({}));
    stale_session(&a, json!({}));
    let before = five_hour(&a);
    m.update_quota(0, &weekly_only(&[]), None, None);
    assert_eq!((stated(&a), five_hour(&a)), (Some(false), before), "one answer does not clear the reading");
    assert_eq!(m.unavailable_reason(&a, None, None), Some("quota"));

    let day = seconds(now_ms() + DAY);
    let rejection = || {
        unified(&[
            ("status", "rejected"),
            ("7d-status", "rejected"),
            ("7d-utilization", "1.0"),
            ("7d-reset", &seconds(now_ms() + 3.0 * DAY)),
        ])
    };
    for (what, answer, status) in [
        ("5h status", weekly_only(&[("5h-status", "allowed")]), None),
        ("5h reset", weekly_only(&[("5h-reset", &day)]), None),
        ("5h unparseable", weekly_only(&[("5h-utilization", "n/a")]), None),
        ("nothing", unified(&[]), None),
        ("Fable only", unified(&[("7d_oi-utilization", "0.5"), ("7d_oi-reset", &day)]), None),
        ("weekly reset only", unified(&[("7d-reset", &day)]), None),
        ("verdict only", unified(&[("status", "allowed")]), None),
        (
            "overage only",
            unified(&[("overage-status", "rejected"), ("overage-disabled-reason", "org_level_disabled")]),
            None,
        ),
        ("a weekly 429", rejection(), Some(429)),
        ("the same without a status", rejection(), None),
        ("a rejected verdict on a 200", weekly_only(&[("status", "rejected")]), Some(200)),
        ("a rejected week", weekly_only(&[("7d-status", "rejected")]), None),
        ("a throttle", weekly_only(&[]), Some(429)),
        ("a 5xx", weekly_only(&[]), Some(529)),
    ] {
        for start in [None, Some(true), Some(false)] {
            let (m, a) = one(json!({}));
            set_quota(&a, json!({"sessionWindowStated": start}));
            m.update_quota(0, &answer, None, status);
            assert_eq!(stated(&a), start, "{what} from {start:?}");
        }
    }
    let (m, a) = one(json!({}));
    m.update_quota(0, &rejection(), None, Some(429));
    assert_eq!(q(&a).unified_7d, Some(1.0));
    set_quota(&a, json!({"sessionWindowStated": false}));
    let mut with_session = rejection();
    with_session.set("anthropic-ratelimit-unified-5h-utilization", "0.3");
    m.update_quota(0, &with_session, None, Some(429));
    assert_eq!(stated(&a), Some(true));
}

// js: claude-session-window.test.js:368
// js: claude-session-window.test.js:381
// js: claude-session-window.test.js:389
#[test]
fn the_fact_is_an_anthropic_subscriptions_and_survives_a_restart() {
    let m = manager(json!([
        oauth("backend", json!({"upstream": "https://api.example.com/anthropic"})),
        api_key("key", json!({}))
    ]));
    m.update_quota(0, &weekly_only(&[]), None, None);
    m.update_quota(1, &weekly_only(&[]), None, None);
    assert!(m.list().iter().all(|a| stated(a).is_none()));

    let entry = json!({"accountUuid": "p1"});
    let (m, a) = one(entry.clone());
    m.update_quota(0, &weekly_only(&[]), None, None);
    assert_eq!(m.unavailable_reason(&a, None, None), None);
    let saved = m.export_quota_state();
    assert_eq!(saved[0]["quota"]["sessionWindowStated"], json!(false));
    m.update_quota(0, &weekly_only(&[("7d-utilization", "0.99")]), None, None);
    assert_eq!(m.unavailable_reason(&a, None, None), Some("quota"));
    let (m, a) = one(entry);
    m.restore_quota_state(&saved);
    assert_eq!(stated(&a), Some(false));
    m.update_quota(0, &weekly_only(&[("5h-utilization", "0.2")]), None, None);
    assert_eq!(stated(&a), Some(true));
}

// ── The usage probe ──────────────────────────────────────────

// js: quota-probe.test.js:56
// js: quota-probe.test.js:76
#[test]
fn a_probe_fills_every_window_and_counts_no_request() {
    let window = |u, r| Some(WindowReading { utilization: Some(u), reset_at: Some(r) });
    let usage = Usage {
        five_hour: window(0.2, 111.0),
        seven_day: window(0.4, 222.0),
        seven_day_sonnet: window(0.6, 333.0),
        seven_day_fable: window(0.5, 444.0),
        ..Default::default()
    };
    let (m, a) = one(json!({"accountUuid": "p1"}));
    m.apply_usage_data(0, &usage);
    {
        let a = a.borrow();
        assert_eq!((a.quota.unified_5h, a.quota.unified_7d), (Some(0.2), Some(0.4)));
        assert_eq!((a.quota.unified_7d_sonnet, a.quota.unified_7d_sonnet_reset), (Some(0.6), Some(333.0)));
        assert_eq!((a.quota.unified_7d_fable, a.quota.unified_7d_fable_reset), (Some(0.5), Some(444.0)));
        assert_eq!((a.usage.total_requests, a.probing, a.requalify), (0, false, true));
    }
    let (after, b) = one(json!({"accountUuid": "p1"}));
    after.restore_quota_state(&m.export_quota_state());
    assert_eq!(q(&b), q(&a));
    assert!(!b.borrow().probing);
}

fn scoped(name: &str, percent: Value, reset: Value) -> Value {
    json!({"kind": "weekly_scoped", "group": "weekly", "percent": percent, "resets_at": reset,
        "scope": {"model": {"display_name": name}}})
}

// js: quota-probe.test.js:558
// js: quota-probe.test.js:172
#[test]
fn a_probe_payload_and_what_it_stores() {
    let _clock = freeze(now0());
    let (r5h, r7d) = (now0() + 2.0 * HOUR, now0() + 3.0 * DAY);
    let run = |quota: Value, payload: Value| {
        let (m, a) = one(json!({}));
        set_quota(&a, quota);
        probe(&m, payload);
        (q(&a), m, a)
    };
    let session = json!({"utilization": 20, "resets_at": iso(r5h)});
    let (got, ..) =
        run(json!({}), json!({"five_hour": session, "seven_day": {"utilization": 40, "resets_at": iso(r7d)}}));
    assert_eq!((got.unified_5h, got.unified_5h_reset), (Some(0.2), Some(r5h)));
    assert_eq!((got.unified_7d, got.unified_7d_reset), (Some(0.4), Some(r7d)));
    assert_eq!((got.weekly_window_stated, got.session_window_stated), (Some(true), Some(true)));
    let (got, ..) = run(json!({"unified7dReset": r7d}), json!({"seven_day": {"utilization": 40, "resets_at": null}}));
    assert_eq!((got.unified_7d, got.unified_7d_reset), (Some(0.4), Some(r7d)));
    let (got, ..) = run(json!({}), json!({"five_hour": session}));
    assert_eq!(got.weekly_window_stated, Some(false));
    let no_reading = json!({"five_hour": {"utilization": null, "resets_at": iso(r5h)}});
    let (got, ..) = run(json!({"weeklyWindowStated": true}), no_reading);
    assert_eq!(got.weekly_window_stated, Some(true));

    let spent = json!({"unified7dFable": 0.99, "unified7dFableReset": r7d, "unified7dFableSeenAt": now0() - 60_000.0});
    let kept = (Some(0.99), Some(r7d), Some(now0() - 60_000.0));
    for payload in
        [json!({"limits": [scoped("Fable", json!(null), json!(null))]}), json!({"five_hour": {"utilization": 3}})]
    {
        let (got, ..) = run(spent.clone(), payload);
        assert_eq!((got.unified_7d_fable, got.unified_7d_fable_reset, got.unified_7d_fable_seen_at), kept);
    }

    let reset = json!(iso(r7d));
    let limits = json!([scoped("Fable", json!(50), reset.clone()), scoped("Mythos", json!(30), reset)]);
    let (_, m, _) = run(json!({}), json!({"seven_day": {"utilization": 40, "resets_at": iso(r7d)}, "limits": limits}));
    let learner = m.burn_rate_learner.borrow();
    for (bucket, used) in [("scoped:fable", 0.5), ("scoped:mythos", 0.3), ("unified7d", 0.4), ("unified7dFable", 0.5)] {
        assert_eq!(learner.slot(0, bucket).unwrap().last_u, Some(used), "{bucket}");
    }
    let (got, _, a) = run(
        json!({"unified5h": 0.99, "unified5hReset": r5h, "sessionWindowStated": true}),
        json!({"five_hour": {"utilization": 99, "resets_at": iso(r5h)}}),
    );
    assert_eq!((got.unified_5h, a.borrow().session_reset_pending), (Some(0.99), false));
}

/// A family that a listing payload leaves out has no limit any more; one it lists as open is open.
#[test]
fn a_probe_can_break_the_seal_of_a_family() {
    let printed = console::capture();
    for limits in
        [json!([scoped("Fable", json!(0), json!(null))]), json!([{"group": "weekly", "percent": 6, "scope": null}])]
    {
        let (m, a) = one(json!({}));
        set_quota(
            &a,
            json!({"unified7dFable": 0.99, "unified7dFableReset": now_ms() + 7.0 * DAY, "unified7dFableSeenAt": now_ms()}),
        );
        assert!(!m.is_available(&a, FABLE, None));
        probe(&m, json!({"limits": limits}));
        assert!(m.is_available(&a, FABLE, None) && q(&a).unified_7d_fable_reset.is_none());
    }
    let confirmed = "[TeamRouter] Account \"a\" Fable weekly quota confirmed available by probe";
    assert_eq!(printed.lines(), [confirmed, confirmed]);
}

// js: scoped-weekly.test.js:50
// js: scoped-weekly.test.js:62
// js: scoped-weekly.test.js:71
// js: scoped-weekly.test.js:81
// js: scoped-weekly.test.js:109
// js: scoped-weekly.test.js:121
// js: scoped-weekly.test.js:131
#[test]
fn a_family_without_a_field_is_gated_by_its_learned_window() {
    let reset = now_ms() + 3.0 * DAY;
    let haiku = Some("claude-haiku-4-5");
    let usage = |shared: f64, families: &[(&str, f64, f64)], listed: bool| Usage {
        seven_day: Some(WindowReading { utilization: Some(shared), reset_at: Some(reset) }),
        scoped_weekly: families
            .iter()
            .map(|(name, used, at)| {
                ((*name).to_string(), WindowReading { utilization: Some(*used), reset_at: Some(*at) })
            })
            .collect(),
        scoped_weekly_listed: listed,
        ..Default::default()
    };
    let (m, a) = one(json!({}));
    let serves = |model| m.is_available(&a, model, None);
    m.apply_usage_data(0, &usage(0.18, &[("opus", 0.99, reset)], true));
    assert_eq!((serves(OPUS), serves(haiku)), (false, true));
    let restored = manager(json!([oauth("a", json!({}))]));
    restored.restore_quota_state(&m.export_quota_state());
    assert!(!restored.is_available(&restored.account(0).unwrap(), OPUS, None));
    // A read without the list says nothing of it; one with the list and without the family ends it.
    m.apply_usage_data(0, &usage(0.2, &[], false));
    assert_eq!((q(&a).scoped_weekly["opus"].utilization, serves(OPUS)), (Some(0.99), false));
    m.apply_usage_data(0, &usage(0.2, &[], true));
    assert!(serves(OPUS));
    m.apply_usage_data(0, &usage(0.99, &[("opus", 0.1, reset)], true));
    assert!(!serves(OPUS), "the shared week is the tighter one");
    m.apply_usage_data(0, &usage(0.2, &[("opus", 0.99, now_ms() - 1.0)], true));
    assert!(serves(OPUS) && q(&a).scoped_weekly.is_empty());
    let mut fable = usage(0.2, &[("fable", 0.99, reset)], true);
    fable.seven_day_fable = Some(WindowReading { utilization: Some(0.99), reset_at: Some(reset) });
    m.apply_usage_data(0, &fable);
    assert_eq!((q(&a).unified_7d_fable, serves(FABLE)), (Some(0.99), false));
}

// js: scoped-weekly.test.js:95
#[test]
fn a_learned_window_counts_against_the_weekly_cap() {
    let m = manager_with(json!([oauth("a", json!({"maxUsage": 0.95}))]), json!(1), ManagerOptions::default());
    let a = m.account(0).unwrap();
    set_quota(
        &a,
        json!({"unified7d": 0.2, "scopedWeekly": {"opus": {"utilization": 0.97, "resetAt": now_ms() + DAY}}}),
    );
    let haiku = Some("claude-haiku-4-5");
    assert_eq!((m.cap_exceeded(&a, OPUS).as_deref(), m.cap_exceeded(&a, haiku)), (Some("scopedWeekly"), None));
    let reason = |model, advisor| m.unavailable_reason(&a, model, advisor);
    assert_eq!(
        (reason(OPUS, None), reason(OPUS, haiku), reason(haiku, OPUS)),
        (Some("capped"), Some("capped"), Some("advisor-capped"))
    );
}

// js: spend-warning.test.js:112
#[test]
fn billing_is_announced_once_when_it_can_start_and_once_when_it_does() {
    let printed = console::capture();
    let (m, a) = one(json!({}));
    let money = |cents: f64| json!({"amount_minor": cents, "currency": "USD", "exponent": 2});
    let payload = |enabled: bool, used: f64| {
        json!({"limits": [], "extra_usage": {"is_enabled": enabled, "currency": "USD", "decimal_places": 2},
            "spend": {"used": money(used), "limit": money(1_000_000.0)}})
    };
    probe(&m, payload(false, 0.0));
    assert!(!q(&a).spend.unwrap().enabled && printed.lines().is_empty());
    probe(&m, payload(true, 0.0));
    probe(&m, payload(true, 0.0));
    probe(&m, payload(true, 4237.0));
    probe(&m, payload(true, 4300.0));
    assert_eq!(
        printed.lines(),
        [
            "[TeamRouter] Account \"a\" can bill real money past its plan limits (extra usage is enabled upstream)",
            "[TeamRouter] Account \"a\" has started spending real money: $42.37 of $10,000.00",
        ]
    );
}

// js: claude-banked-resets.test.js:135
#[test]
fn banked_resets_are_stamped_and_a_silent_payload_leaves_them() {
    let (m, a) = one(json!({}));
    let grant = json!({"resets_left": 1, "usable_now": true, "ends_at": iso(now_ms() + 19.0 * DAY)});
    probe(&m, json!({"cedar_ember": {"eligible": true, "grants": [grant]}}));
    let held = q(&a).reset_credits.unwrap();
    assert!(held.available == 1.0 && held.seen_at > 0.0 && held.fable == Some(0.0));
    probe(&m, json!({"five_hour": {"utilization": 10}}));
    assert_eq!(q(&a).reset_credits, Some(held));
    probe(&m, json!({"cedar_ember": {"eligible": true, "grants": []}}));
    assert_eq!(q(&a).reset_credits.unwrap().available, 0.0);
}

// ── Codex ────────────────────────────────────────────────────

// js: provider-routing.test.js:68
// js: provider-routing.test.js:90
// js: provider-routing.test.js:99
#[test]
fn codex_headers_land_in_the_same_fields() {
    let (m, a) = codex(json!({}));
    assert!(a.borrow().probing);
    let answer = |used: &str| {
        x_codex(&[
            ("plan-type", "pro"),
            ("primary-used-percent", used),
            ("primary-window-minutes", "10080"),
            ("primary-reset-at", "1900000000"),
        ])
    };
    m.update_quota(0, &answer("42"), None, None);
    m.update_quota(0, &Headers::from([("content-type", "application/json")]), None, None);
    let quota = q(&a);
    assert_eq!(
        (quota.unified_7d, quota.unified_7d_reset, quota.plan_type.as_deref()),
        (Some(0.42), Some(1.9e12), Some("pro"))
    );
    assert_eq!((a.borrow().probing, a.borrow().requalify, a.borrow().usage.total_requests), (false, true, 2));
}

// js: codex-quota.test.js:71
#[test]
fn a_spent_session_window_of_a_model_family_bars_the_account() {
    let (m, a) = codex(json!({}));
    let answer = x_codex(&[
        ("primary-used-percent", "10"),
        ("primary-window-minutes", "10080"),
        ("bengalfox-primary-used-percent", "99"),
        ("bengalfox-primary-window-minutes", "300"),
        ("bengalfox-primary-reset-at", &seconds(now_ms() + HOUR)),
    ]);
    m.update_quota(0, &answer, None, None);
    assert_eq!((q(&a).unified_5h, m.is_available(&a, Some("gpt-5.3-codex"), None)), (Some(0.99), false));
}

// js: codex-quota.test.js:173
#[test]
fn a_codex_probe_clears_a_session_reading_and_headers_do_not() {
    let week = Some(WindowReading { utilization: Some(0.1), reset_at: Some(now_ms() + DAY) });
    let (m, a) = codex(json!({}));
    stale_session(&a, json!({}));
    let before = five_hour(&a);
    m.update_quota(
        0,
        &x_codex(&[
            ("primary-used-percent", "10"),
            ("primary-window-minutes", "10080"),
            ("primary-reset-at", &seconds(now_ms() + DAY)),
        ]),
        None,
        None,
    );
    assert_eq!(five_hour(&a), before);
    let fresh = now_ms() + 2.0 * HOUR;
    let session = Some(WindowReading { utilization: Some(0.4), reset_at: Some(fresh) });
    m.apply_codex_usage_data(0, &CodexUsage { five_hour: session, seven_day: week, ..Default::default() });
    assert_eq!((q(&a).unified_5h, q(&a).unified_5h_reset), (Some(0.4), Some(fresh)));
    m.apply_codex_usage_data(0, &CodexUsage { seven_day: week, ..Default::default() });
    assert_eq!(five_hour(&a), (None, None, None));
}

fn owl() -> CodexModelBucket {
    CodexModelBucket {
        name: "Owl".into(),
        utilization: Some(0.5),
        reset_at: Some(now0() + 3.0 * DAY),
        seen_at: now0() - HOUR,
    }
}

fn spark() -> CodexModelBucket {
    CodexModelBucket {
        name: "Spark".into(),
        utilization: Some(0.1),
        reset_at: Some(now0() + 3.0 * DAY),
        seen_at: now0(),
    }
}

/// The outside-spend tracker's reading of the shared week.
fn week_tracked(m: &AccountManager) -> Option<(Option<f64>, Option<f64>)> {
    let saved = m.outside_spend.borrow().export(0);
    saved.get("unified7d").map(|s| (s["lastU"].as_f64(), s["resetAt"].as_f64()))
}

// js: codex-quota.test.js:214
#[test]
fn a_codex_answer_and_what_it_stores() {
    let _clock = freeze(now0());
    let (r5h, r7d) = (now0() + 2.0 * HOUR, now0() + 3.0 * DAY);
    let (r5h_s, r7d_s) = (seconds(r5h), seconds(r7d));
    let weekly = [("primary-used-percent", "35"), ("primary-window-minutes", "10080")];
    let reset = [("primary-reset-at", r7d_s.as_str())];
    let session =
        [("secondary-used-percent", "5"), ("secondary-window-minutes", "300"), ("secondary-reset-at", r5h_s.as_str())];
    let run = |seed: &dyn Fn(&mut Account), fields: &[&[(&str, &str)]]| {
        let (m, a) = codex(json!({}));
        a.update(seed);
        m.update_quota(0, &x_codex(&fields.concat()), None, None);
        (m, a)
    };
    let (m, a) = run(&|_| {}, &[&weekly, &reset, &session]);
    let got = q(&a);
    assert_eq!(
        (got.unified_5h, got.unified_5h_reset, got.unified_7d, got.unified_7d_reset),
        (Some(0.05), Some(r5h), Some(0.35), Some(r7d))
    );
    assert_eq!((got.session_window_stated, week_tracked(&m)), (Some(true), Some((Some(0.35), Some(r7d)))));
    assert_eq!(m.burn_rate_learner.borrow().slot(0, "unified7d").unwrap().last_u, Some(0.35));
    let (_, a) = run(&|a| a.quota.unified_7d_reset = Some(r7d), &[&weekly]);
    assert_eq!((stated(&a), q(&a).unified_7d, q(&a).unified_7d_reset), (Some(false), Some(0.35), Some(r7d)));
    let (m, a) = run(
        &|a| {
            a.quota.session_window_stated = Some(true);
            a.quota.plan_type = Some("pro".into());
        },
        &[],
    );
    assert_eq!((stated(&a), q(&a).plan_type.as_deref(), week_tracked(&m)), (Some(true), Some("pro"), None));
    for (probing, fields, after) in [
        (true, vec![&weekly[..], &reset], (false, true)),
        (true, vec![&session[..]], (true, false)),
        (false, vec![&weekly, &reset], (false, false)),
    ] {
        let (_, a) = run(&|a| a.probing = probing, &fields);
        assert_eq!((a.borrow().probing, a.borrow().requalify), after);
    }
    let fox = [
        ("fox-primary-used-percent", "10"),
        ("fox-primary-window-minutes", "10080"),
        ("fox-primary-reset-at", r7d_s.as_str()),
        ("fox-limit-name", "Spark"),
    ];
    let (_, a) = run(&|a| _ = a.quota.codex_model_buckets.insert("owl".into(), owl()), &[&fox]);
    assert_eq!(
        q(&a).codex_model_buckets,
        [("owl".to_string(), owl()), ("fox".to_string(), spark())].into_iter().collect::<IndexMap<_, _>>()
    );
}

// js: codex-quota.test.js:249
#[test]
fn a_codex_usage_payload_and_what_it_stores() {
    let _clock = freeze(now0());
    let (r5h, r7d) = (now0() + 2.0 * HOUR, now0() + 3.0 * DAY);
    let window = |percent: f64, length: f64, reset: Option<f64>| json!({"used_percent": percent, "limit_window_seconds": length, "reset_at": reset.map(|r| r / 1000.0)});
    let weekly = json!({"rate_limit": {"primary_window": window(35.0, 604_800.0, Some(r7d))}});
    let run = |seed: &dyn Fn(&mut Account), payload: &Value| {
        let (m, a) = codex(json!({}));
        a.update(seed);
        m.apply_codex_usage_data(0, &normalize_codex_usage_payload(payload));
        (m, a)
    };
    let both = json!({"rate_limit": {"primary_window": window(5.0, 18_000.0, Some(r5h)), "secondary_window": window(35.0, 604_800.0, Some(r7d))}});
    let (m, a) = run(&|_| {}, &both);
    let got = q(&a);
    assert_eq!(
        (got.unified_5h, got.unified_5h_reset, got.unified_7d, got.unified_7d_reset),
        (Some(0.05), Some(r5h), Some(0.35), Some(r7d))
    );
    assert_eq!((got.session_window_stated, week_tracked(&m)), (Some(true), Some((Some(0.35), Some(r7d)))));
    let (_, a) = run(&|a| a.quota.plan_type = Some("pro".into()), &weekly);
    assert_eq!(q(&a).plan_type.as_deref(), Some("pro"));
    let no_reset = json!({"rate_limit": {"primary_window": window(35.0, 604_800.0, None)}});
    for (probing, payload, after) in
        [(true, &weekly, (false, true)), (true, &no_reset, (true, false)), (false, &weekly, (false, false))]
    {
        let (_, a) = run(&|a| a.probing = probing, payload);
        assert_eq!((a.borrow().probing, a.borrow().requalify), after);
    }
    let with_owl = |a: &mut Account| _ = a.quota.codex_model_buckets.insert("owl".into(), owl());
    let fox = json!({"additional_rate_limits": [{"metered_feature": "codex_fox", "limit_name": "Spark",
        "rate_limit": {"primary_window": window(10.0, 604_800.0, Some(r7d))}}]});
    let (_, a) = run(&with_owl, &fox);
    assert_eq!(q(&a).codex_model_buckets, [("fox".to_string(), spark())].into_iter().collect::<IndexMap<_, _>>());
    let (_, a) = run(&with_owl, &weekly);
    assert!(q(&a).codex_model_buckets.is_empty());
}

// ── Which window gates a model ───────────────────────────────

// js: weekly-gate.test.js:47
// js: weekly-gate.test.js:56
// js: weekly-gate.test.js:67
// js: weekly-gate.test.js:75
// js: weekly-gate.test.js:81
// js: weekly-gate.test.js:89
// js: weekly-gate.test.js:99
// js: weekly-gate.test.js:130
// js: weekly-gate.test.js:137
// js: per-model-routing.test.js:34
// js: per-model-routing.test.js:46
// js: per-model-routing.test.js:58
// js: per-model-routing.test.js:66
#[test]
fn a_model_is_gated_by_the_higher_of_its_own_week_and_the_shared_one() {
    // The readings, then the week that gates Fable, Sonnet, Opus and no model at all.
    for (readings, weeks) in [
        (json!({"unified7d": 1.0, "unified7dFable": 0.2}), [Some(1.0), Some(1.0), Some(1.0), Some(1.0)]),
        (json!({"unified7d": 0.2, "unified7dFable": 1.0}), [Some(1.0), Some(0.2), Some(0.2), Some(0.2)]),
        (json!({"unified7d": 0.3, "unified7dFable": 0.2}), [Some(0.3), Some(0.3), Some(0.3), Some(0.3)]),
        (json!({"unified7dFable": 0.5}), [Some(0.5), None, None, None]),
        (json!({}), [None; 4]),
        (json!({"unified7d": 0.7}), [Some(0.7); 4]),
        (json!({"unified7d": 0.99}), [Some(0.99); 4]),
        (json!({"unified7d": 0, "unified7dFable": 0.4}), [Some(0.4), Some(0.0), Some(0.0), Some(0.0)]),
        (json!({"unified7d": 1.0, "unified7dSonnet": 0.2}), [Some(1.0); 4]),
        (
            json!({"unified7d": 0.2, "unified7dSonnet": 1.0, "unified7dFable": 0.1}),
            [Some(0.2), Some(1.0), Some(0.2), Some(0.2)],
        ),
        (json!({"unified5h": 0.1, "unified7d": 1.0}), [Some(1.0); 4]),
    ] {
        let m = manager(json!([api_key("a", json!({}))]));
        let a = m.account(0).unwrap();
        set_quota(&a, readings.clone());
        for (model, week) in [FABLE, SONNET, OPUS, None].into_iter().zip(weeks) {
            assert_eq!(m.governing_weekly(&a.borrow(), model), week, "{readings} {model:?}");
            let spent = week.is_some_and(|w| w >= 0.98);
            assert_eq!(
                (m.is_near_quota(&a, model), m.is_available(&a, model, None)),
                (spent, !spent),
                "{readings} {model:?}"
            );
        }
    }
    let (m, a) = one(json!({}));
    set_quota(&a, json!({"unified5h": 0.99}));
    assert!([OPUS, SONNET, FABLE, None].iter().all(|model| !m.is_available(&a, *model, None)));
}

// ── The profile ──────────────────────────────────────────────

fn max() -> Value {
    json!({"organizationType": "claude_max", "rateLimitTier": "default_claude_max_20x", "hasClaudeMax": true, "hasClaudePro": false})
}

fn pro() -> Value {
    json!({"organizationType": "claude_pro", "rateLimitTier": "default_claude_pro", "hasClaudeMax": false, "hasClaudePro": true})
}

fn free() -> Value {
    json!({"organizationType": "claude_free", "rateLimitTier": "default_claude_ai", "hasClaudeMax": false, "hasClaudePro": false})
}

fn lost(a: &AccountRef) -> Option<SubscriptionLost> {
    a.borrow().subscription_lost.clone()
}

// js: profile-recheck.test.js:65
// js: profile-recheck.test.js:89
// js: profile-recheck.test.js:78
#[test]
fn a_lost_plan_is_reported_from_when_it_was_first_seen() {
    let clock = freeze(now0());
    let (m, a) = one(max());
    m.apply_profile_data(0, &free());
    let first = Some(SubscriptionLost { plan: "Max".into(), since: now0() });
    assert_eq!((lost(&a), a.borrow().status), (first.clone(), AccountStatus::Active));
    assert_eq!(
        (a.borrow().has_claude_max, a.borrow().rate_limit_tier.as_deref()),
        (Some(false), Some("default_claude_ai"))
    );
    clock.advance(HOUR);
    m.apply_profile_data(0, &free());
    // A reload puts back the plan the row was signed in with.
    a.update(|a| a.has_claude_max = Some(true));
    clock.advance(HOUR);
    m.apply_profile_data(0, &free());
    assert_eq!(lost(&a), first);

    let (after, b) = one(max());
    after.restore_quota_state(&m.export_quota_state());
    assert_eq!(lost(&b), first);
    // New tokens may be of a renewed plan.
    b.update(|b| b.has_claude_max = Some(true));
    let fresh = Tokens { access_token: Some("t-new".into()), refresh_token: Some("r-new".into()), ..Tokens::default() };
    after.update_account_tokens(0, &fresh);
    assert_eq!(lost(&b), None);
    after.apply_profile_data(0, &free());
    assert_eq!(lost(&b).unwrap().plan, "Max");
}

// js: profile-recheck.test.js:104
// js: profile-recheck.test.js:113
// js: profile-recheck.test.js:121
// js: profile-recheck.test.js:134
// js: profile-recheck.test.js:142
// js: profile-recheck.test.js:153
#[test]
fn only_a_profile_that_shows_a_plan_clears_the_report() {
    let printed = console::capture();
    let (m, a) = one(max());
    m.apply_profile_data(0, &free());
    a.update(|a| a.has_claude_max = Some(true));
    m.apply_profile_data(0, &json!({"organizationType": "claude_max"}));
    let before = lost(&a);
    assert!(before.is_some());
    for failed in
        [json!({"error": "HTTP 503", "status": 503}), json!({"error": "fetch failed", "status": null}), Value::Null]
    {
        m.apply_profile_data(0, &failed);
        assert_eq!((lost(&a), a.borrow().has_claude_max), (before.clone(), Some(true)));
    }
    m.apply_profile_data(0, &pro());
    assert_eq!((lost(&a), a.borrow().has_claude_pro), (None, Some(true)));

    let (m, a) = one(max());
    m.apply_profile_data(0, &json!({"organizationType": "claude_max", "rateLimitTier": "default_claude_max_5x"}));
    assert_eq!(
        (lost(&a), a.borrow().has_claude_max, a.borrow().rate_limit_tier.as_deref()),
        (None, Some(true), Some("default_claude_max_5x"))
    );
    let (m, a) = one(max());
    let said = printed.lines().len();
    m.apply_profile_data(0, &pro());
    assert_eq!((lost(&a), a.borrow().has_claude_pro), (None, Some(true)));
    assert_eq!(
        printed.lines()[said..],
        [
            "[TeamRouter] Account \"a\": plan changed from Claude Max (default_claude_max_20x) to Claude Pro (default_claude_pro)"
        ]
    );
    let team = |seat: &str| json!({"organizationType": "claude_team", "seatTier": seat, "hasClaudeMax": false, "hasClaudePro": false});
    let (m, a) = one(team("team_standard"));
    m.apply_profile_data(0, &team("team_premium"));
    assert_eq!((lost(&a), a.borrow().seat_tier.as_deref()), (None, Some("team_premium")));
}

#[test]
fn another_plan_ends_the_holds_over_usage_credits() {
    let (m, a) = one(json!({"hasClaudeMax": true, "seatTier": "old"}));
    let refused = || m.unavailable_reason(&a, FABLE, None) == Some("credits-required");
    for profile in [
        json!({"seatTier": "new"}),
        json!({"rateLimitTier": "new"}),
        json!({"hasClaudeMax": false, "hasClaudePro": false}),
        json!({"hasClaudeMax": true}),
    ] {
        m.mark_family_refused(0, FABLE, "not-in-plan", None);
        assert!(refused());
        m.apply_profile_data(0, &json!({"seatTier": a.borrow().seat_tier}));
        assert!(refused(), "nothing changed");
        m.apply_profile_data(0, &profile);
        assert!(!refused(), "{profile}");
    }
}

#[test]
fn a_probe_that_closes_an_idle_interval_measures_outside_spend() {
    let clock = freeze(now0());
    let (m, a) = one(json!({}));
    let read = |used: f64| {
        m.apply_usage_data(
            0,
            &Usage {
                seven_day: Some(WindowReading { utilization: Some(used), reset_at: Some(now0() + 3.0 * DAY) }),
                ..Default::default()
            },
        );
        m.outside_spend_status(&a, now_ms())["unified7d"].clone()
    };
    assert_eq!(read(0.10).state, OutsideSpendState::NotObserved);
    clock.advance(10.0 * 60_000.0);
    let view = read(0.15);
    assert_eq!((view.state, (view.share.unwrap() * 100.0).round()), (OutsideSpendState::Measured, 5.0));
}

// js: codex-model-limits.test.js:84
#[test]
fn the_limit_of_a_model_is_kept_on_the_account_that_served_it() {
    let codex = |name: &str| oauth(name, json!({"provider": "codex", "accountId": name}));
    let m = manager(json!([codex("a"), codex("b")]));
    let headers = headers("x-codex-", &[("active-limit", "base_model_inference".into())]);
    m.update_quota(1, &headers, Some("gpt-reserve"), None);
    let limits = |index: i64| m.account(index).unwrap().borrow().quota.codex_model_limits.clone();
    assert!(limits(0).is_empty());
    assert_eq!(
        limits(1).into_iter().collect::<Vec<_>>(),
        [("gpt-reserve".to_string(), "base_model_inference".to_string())]
    );
}
