//! The settings the constructor and a reload take, and the quota summary.

use super::*;
use crate::adaptive_distribution::validate_adaptive_config;
use crate::codex_usage::CodexUsage;
use crate::console;
use crate::js;

fn with(options: ManagerOptions) -> Rc<AccountManager> {
    manager_with(json!([api_key("a", json!({})), api_key("b", json!({}))]), json!(0.98), options)
}

fn routing(cfg: Value) -> ExpiryRouting {
    with(ManagerOptions { expiry_routing: cfg, ..Default::default() }).expiry_routing.get()
}

const OFF: ExpiryRouting = ExpiryRouting {
    enabled: false,
    tolerance: 1.5,
    preempt: true,
    reclaim_hours: 0.0,
    reclaim_across_organizations: false,
};

// js: expiry-routing-config.test.js:15
// js: expiry-routing-config.test.js:23
// js: expiry-routing-config.test.js:29
// js: expiry-routing-config.test.js:37
// js: expiry-routing-config.test.js:44
// js: expiry-routing-config.test.js:52
#[test]
fn expiry_routing_takes_only_what_is_meant() {
    for enabled in
        [json!(null), json!(false), json!(0), json!(1), json!("true"), json!("false"), json!("yes"), json!({})]
    {
        assert!(!routing(json!({"enabled": enabled})).enabled, "{enabled}");
    }
    assert!(routing(json!({"enabled": true})).enabled);
    assert_eq!((routing(json!(null)), routing(json!({}))), (OFF, OFF));
    for (tolerance, read) in [
        (json!(null), 1.5),
        (json!(""), 1.5),
        (json!("2"), 1.5),
        (json!({}), 1.5),
        (json!(3), 3.0),
        (json!(0), 1.0),
        (json!(0.5), 1.0),
        (json!(-4), 1.0),
    ] {
        assert_eq!(routing(json!({"tolerance": tolerance})).tolerance, read, "{tolerance}");
    }
    assert!(!routing(json!({"preempt": false})).preempt);
    for preempt in [json!(null), json!("false"), json!(0), json!(1)] {
        assert!(routing(json!({"preempt": preempt})).preempt, "{preempt}");
    }
    assert_eq!(routing(json!({"reclaimHours": 12})).reclaim_hours, 12.0);
    for hours in [json!(-1), json!(0), json!("12")] {
        assert_eq!(routing(json!({"reclaimHours": hours})).reclaim_hours, 0.0);
    }
    let m = with(ManagerOptions { expiry_routing: json!({"enabled": true, "tolerance": 4}), ..Default::default() });
    m.set_expiry_routing(&json!({"enabled": false, "tolerance": 0.25}));
    assert_eq!(m.expiry_routing.get(), ExpiryRouting { tolerance: 1.0, ..OFF });
    m.set_expiry_routing(&Value::Null);
    assert_eq!(m.expiry_routing.get(), OFF);
}

// js: load-distribution.test.js:18
// js: switch-on-session-reset.test.js:67
#[test]
fn modes_and_switches_as_written_in_a_config() {
    let printed = console::capture();
    use DistributionMode::{Adaptive, Even, Load, Off};
    for (setting, mode) in [
        (json!("load"), Load),
        (json!("LOAD "), Load),
        (json!("adaptive"), Adaptive),
        (json!(true), Even),
        (json!("on"), Even),
        (json!(null), Off),
        (json!(false), Off),
        (json!("no"), Off),
        (json!(0), Off),
    ] {
        assert_eq!(distribution_mode(&setting), mode, "{setting}");
    }
    assert!(printed.lines().is_empty());
    assert_eq!((distribution_mode(&json!("adaptve")), distribution_mode(&json!("Adaptve"))), (Even, Even));
    assert_eq!(
        printed.lines(),
        [
            "[TeamClaude] distributeSessions: unrecognised value \"adaptve\", distributing evenly (valid: true, false, \"adaptive\", \"load\")"
        ]
    );
    let m = with(ManagerOptions { distribute_sessions: json!("load"), ..Default::default() });
    assert_eq!((m.distribution_mode.get(), m.distribute_sessions()), (Load, true));

    for (setting, on) in
        [(json!(null), true), (json!(true), true), (json!("false"), true), (json!(0), true), (json!(false), false)]
    {
        let m = with(ManagerOptions { switch_on_session_reset: setting.clone(), ..Default::default() });
        assert_eq!(m.switch_on_session_reset.get(), on, "{setting}");
    }
    for (setting, on) in [(json!(null), false), (json!("true"), false), (json!(true), true)] {
        let m = with(ManagerOptions { prefer_soonest_weekly_reset: setting, ..Default::default() });
        assert_eq!(m.prefer_soonest_weekly_reset.get(), on);
    }
    let said = printed.lines().len();
    use AdvisorEligibility::{Prefer, Strict};
    for (setting, mode) in [
        (json!(null), Strict),
        (json!(" Prefer "), Prefer),
        (json!("strict"), Strict),
        (json!("perfer"), Strict),
        (json!("perfer"), Strict),
    ] {
        assert_eq!(advisor_eligibility_mode(&setting), mode);
    }
    assert_eq!(
        printed.lines()[said..],
        [
            "[TeamClaude] advisorEligibility: unrecognised value \"perfer\", using \"strict\" (valid: \"strict\", \"prefer\")"
        ]
    );
}

// js: adaptive-reload.test.js:20
// js: adaptive-reload.test.js:34
#[test]
fn adaptive_settings_change_and_what_was_learned_stays() {
    let set = |cfg: Value| validate_adaptive_config(&cfg).unwrap();
    let m =
        with(ManagerOptions { distribute_sessions: json!("adaptive"), adaptive: set(json!({})), ..Default::default() });
    let now = 1.7e12;
    m.burn_rate_learner.borrow_mut().observe_utilization(0, "unified7d", 0.1, now);
    m.burn_rate_learner.borrow_mut().observe_utilization(0, "unified7d", 0.2, now + 5.0 * 60_000.0);
    let rate = || m.burn_rate_learner.borrow().learned_rate(0, "unified7d");
    let learned = rate();
    assert!(learned.unwrap() > 0.0);
    m.concurrency_learner.borrow_mut().restore(0, &json!(10));
    m.concurrency_learner.borrow_mut().restore(1, &json!(3));
    let held = || (m.scoring.get(), m.pressure_five_hour.get(), m.five_hour_soft_margin.get());
    assert_eq!(held(), (Scoring::Burndown, false, 0.0));
    m.set_adaptive(&set(json!({"scoring": "pressure", "pressureFiveHour": true, "fiveHourSoftMargin": 0.1, "maxConcCap": 8, "burnAlpha": 0.5})));
    assert_eq!(held(), (Scoring::Pressure, true, 0.1));
    assert_eq!((rate(), m.burn_rate_learner.borrow().opts.burn_alpha), (learned, 0.5));
    {
        let caps = m.concurrency_learner.borrow();
        assert_eq!((caps.cap(0), caps.cap(1), caps.opts.max_conc_cap), (8.0, 3.0, 8.0));
    }
    m.set_adaptive(&set(json!(null)));
    assert_eq!(held(), (Scoring::Burndown, false, 0.0));
}

// js: per-model-routing.test.js:155
// js: per-model-routing.test.js:163
// js: per-model-routing.test.js:175
// js: per-model-routing.test.js:230
#[test]
fn routes_decide_who_serves_a_model_and_which_bucket_it_spends() {
    let two = |more: Value, routes: Value| {
        manager_with(
            json!([oauth("a", json!({})), oauth("b", more)]),
            json!(0.98),
            ManagerOptions { routes, ..Default::default() },
        )
    };
    let serve = |m: &AccountManager, model| m.list().iter().map(|a| m.is_available(a, model, None)).collect::<Vec<_>>();
    let m = two(json!({}), json!([{"name": "fable", "match": ["*fable*"], "accounts": [1]}]));
    assert_eq!((serve(&m, FABLE), serve(&m, OPUS)), (vec![false, true], vec![true, true]));
    let m = two(json!({}), json!([{"name": "custom", "match": ["deepseek-*"], "bucket": "unified7dFable"}]));
    set_quota(&m.account(0).unwrap(), json!({"unified5h": 0.1, "unified7d": 0.1, "unified7dFable": 1.0}));
    assert_eq!((serve(&m, Some("deepseek-v4-pro"))[0], serve(&m, OPUS)[0]), (false, true));
    let m = two(json!({"models": ["claude-fable-5", "deepseek-v4-pro[1m]"]}), Value::Null);
    assert_eq!((serve(&m, FABLE), serve(&m, Some("deepseek-v4-pro"))), (vec![false, true], vec![false, true]));

    assert!(m.routes.borrow().is_empty());
    m.set_routes(&json!([{"match": ["", 3]}, {"match": "*fable*", "accounts": ["a", 2]}]));
    m.route_pins.borrow_mut().extend([("route-2".to_string(), 1), ("fable".to_string(), 1)]);
    let expected = Route {
        name: "route-2".into(),
        r#match: vec!["*fable*".into()],
        accounts: vec!["a".into(), "2".into()],
        bucket: None,
        color: None,
    };
    assert_eq!(*m.routes.borrow(), [expected]);
    m.set_routes(&Value::Null);
    assert!(m.routes.borrow().is_empty());
    assert_eq!(m.route_pins.borrow().keys().collect::<Vec<_>>(), ["fable"]);
}

/// A local-AI account serves only what is sent to it by name, except to a pin.
// js: local-ai-routing.test.js:95
#[test]
fn a_local_account_takes_only_the_models_it_maps() {
    let m = manager(json!([
        oauth("cloud", json!({})),
        api_key("local", json!({"localAI": true, "modelMap": {"qwen": "qwen3"}}))
    ]));
    let reason = |i: i64, model| m.unavailable_reason(&m.account(i).unwrap(), model, None);
    assert_eq!(
        (reason(1, None), reason(1, OPUS), reason(1, Some("qwen"))),
        (Some("local-only"), Some("local-only"), None)
    );
    assert_eq!((reason(0, OPUS), reason(0, Some("qwen"))), (None, Some("route")));
    let named = super::super::availability::AvailabilityQuery { named: true, ..Default::default() };
    assert_eq!(m.unavailable_reason_for(&m.account(1).unwrap(), SONNET, None, named), None);
}

// js: extra-usage-fallback.test.js:486
// js: extra-usage-fallback.test.js:492
#[test]
fn extra_usage_is_for_anthropic_subscriptions_that_say_so() {
    let printed = console::capture();
    let on = |more: Value| {
        let mut extra = json!({"allowExtraUsage": true, "preferExtraUsage": true});
        for (key, value) in more.as_object().unwrap() {
            extra[key] = value.clone();
        }
        extra
    };
    let m = manager(json!([
        api_key("key", on(json!({}))),
        oauth("backend", on(json!({"upstream": "https://api.example.com/anthropic"}))),
        oauth("codex", on(json!({"provider": "codex"}))),
        oauth("paid", on(json!({}))),
        oauth("loose", json!({"allowExtraUsage": "yes"})),
    ]));
    let flags: Vec<_> =
        m.list().iter().map(|a| (a.borrow().allow_extra_usage, a.borrow().prefer_extra_usage)).collect();
    assert_eq!(flags, [(false, false), (false, false), (false, false), (true, true), (false, false)]);
    let ignored = |key: &str| {
        let what = format!("{key} is ignored");
        printed
            .lines()
            .iter()
            .filter(|l| l.contains(&what))
            .map(|l| l.split('"').nth(1).unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (ignored("allowExtraUsage"), ignored("preferExtraUsage").len()),
        (vec!["key".into(), "backend".into(), "codex".into()], 3)
    );
}

// js: account-routing-manager.test.js:25
// js: account-routing-manager.test.js:32
// js: account-routing-manager.test.js:39
// js: strip-request-fields.test.js:52
#[test]
fn an_entrys_routing_and_fields_reach_the_account() {
    let printed = console::capture();
    let entries = json!([
        oauth(
            "a",
            json!({"routing": "socks5h://alice:s3cret@proxy.example.com:1080", "stripRequestFields": ["context_management"]})
        ),
        oauth("b", json!({"routing": "https://proxy.example.com"})),
        oauth("c", json!({"routing": "http://localhost:3456"})),
        oauth("d", json!({"routing": "socks5://127.0.0.1:1080"})),
    ]);
    let listener = Some(ListenAddress { host: "127.0.0.1".into(), port: 3456 });
    let m = manager_with(entries, json!(0.98), ManagerOptions { listener, ..Default::default() });
    let routing = |i: i64| m.account(i).unwrap().borrow().routing.clone();
    let a = routing(0).unwrap();
    assert_eq!((a.protocol.as_str(), a.host.as_str(), a.port), ("socks5h", "proxy.example.com", 1080));
    assert_eq!((a.username.as_deref(), a.password.as_deref()), (Some("alice"), Some("s3cret")));
    assert_eq!(m.account(0).unwrap().borrow().strip_request_fields, json!(["context_management"]));
    assert_eq!((routing(1), routing(2), routing(3).unwrap().port), (None, None, 1080));
    let ignored: Vec<String> = printed.lines().into_iter().filter(|l| l.contains("ignoring routing")).collect();
    assert_eq!(ignored.len(), 2, "{ignored:?}");
    assert!(
        ignored[0].contains("\"b\"")
            && ignored[1].contains("\"c\"")
            && ignored[1].contains("that address is this server")
    );
    let added = m.add_account(&oauth("e", json!({"routing": "http://127.0.0.1:3456"})));
    assert_eq!(routing(added), None);
    let bare = manager(json!([oauth("a", json!({"routing": "http://localhost:3456"}))]));
    assert_eq!(bare.account(0).unwrap().borrow().routing.as_ref().unwrap().port, 3456);
}

// ── The quota summary ────────────────────────────────────────

/// The summary of these accounts, each with its quota.
fn summary(accounts: &[(&Value, Value)]) -> Value {
    let entries: Vec<&Value> = accounts.iter().map(|(entry, _)| *entry).collect();
    let m = manager(json!(entries));
    for (i, (_, quota)) in accounts.iter().enumerate() {
        set_quota(&m.account(i as i64).unwrap(), quota.clone());
    }
    m.get_quota_summary()
}

fn tier(name: &str, rate: &str, seat: Option<&str>) -> Value {
    json!({"name": name, "type": "oauth", "accessToken": format!("token-{name}"), "rateLimitTier": rate, "seatTier": seat})
}

#[track_caller]
fn assert_json(actual: &Value, expected: Value) {
    assert_eq!(js::stringify(actual), js::stringify(&expected));
}

// js: quota-summary.test.js:9
// js: quota-summary.test.js:15
// js: quota-summary.test.js:49
#[test]
fn tiers_have_their_weights_and_unknown_ones_are_listed() {
    let mut pro = tier("pro", "default_claude_ai", None);
    pro["organizationType"] = json!("claude_pro");
    let accounts = [
        (pro, Some(1)),
        (tier("max-5", "default_claude_max_x5", None), Some(5)),
        (tier("max-20", "default_claude_max_20x", None), Some(20)),
        (tier("team-standard", "default_raven", Some("team_standard")), Some(1)),
        (tier("team-tier-1", "default_raven", Some("team_tier_1")), Some(5)),
        (tier("team-tier-2", "default_raven", Some("team_tier_2")), Some(20)),
        (tier("ultra", "default_claude_ultra", None), Some(20)),
        (tier("ultra-upper", "DEFAULT_CLAUDE_ULTRA", None), Some(20)),
        (tier("max-5x", "default_claude_max_5x", None), Some(5)),
        (tier("future-tier", "default_heron", Some("team_tier_9")), None),
    ];
    let rows: Vec<_> = accounts.iter().map(|(entry, _)| (entry, json!({}))).collect();
    let s = summary(&rows);
    for (row, (entry, weight)) in s["accounts"].as_array().unwrap().iter().zip(&accounts) {
        assert_eq!((&row["name"], row["tier"]["weight"].as_f64()), (&entry["name"], weight.map(f64::from)));
    }
    assert_json(
        &s["unknownTiers"],
        json!([{"name": "future-tier", "rateLimitTier": "default_heron", "seatTier": "team_tier_9"}]),
    );
    assert_eq!(summary(&[])["accounts"], json!([]));
}

// js: quota-summary.test.js:65
// js: quota-summary.test.js:88
#[test]
fn an_account_without_a_session_window_joins_the_weeks_only() {
    let reset = now_ms() + DAY;
    let ultra = tier("ultra", "default_claude_ultra", None);
    let max = tier("max-5", "default_claude_max_5x", None);
    let s = summary(&[
        (&ultra, json!({"unified7d": 0.5, "unified7dReset": reset, "sessionWindowStated": false})),
        (&max, json!({"unified5h": 0.4, "unified5hReset": reset, "unified7d": 0.2, "unified7dReset": reset})),
    ]);
    let (five, week) = (&s["aggregate"]["fiveHour"], &s["aggregate"]["weeklyShared"]);
    assert_eq!(s["accounts"][0]["buckets"]["fiveHour"], Value::Null);
    assert_eq!((five["knownAccounts"].as_f64(), five["capacityWeight"].as_f64()), (Some(1.0), Some(5.0)));
    assert_eq!(
        (week["knownAccounts"].as_f64(), week["capacityWeight"].as_f64(), week["usedWeight"].as_f64()),
        (Some(2.0), Some(25.0), Some(11.0))
    );

    let without = json!({"unified7d": 0.3, "unified7dReset": reset, "sessionWindowStated": false});
    let metered = json!({"unified5h": 0.95, "unified5hReset": reset, "unified7d": 0.5, "unified7dReset": reset, "sessionWindowStated": true});
    // Its reading from before the change is still there, so it still counts.
    let stale = json!({"unified5h": 0.5, "unified5hReset": reset, "unified7d": 0.1, "unified7dReset": reset, "sessionWindowStated": false});
    let s = summary(&[
        (&tier("ultra-1", "default_claude_max_20x", None), without.clone()),
        (&ultra, without.clone()),
        (&tier("pro", "default_claude_ai", None), metered),
        (&max, json!({})),
        (&max, stale),
    ]);
    let windows: Vec<&Value> = s["accounts"].as_array().unwrap().iter().map(|a| &a["sessionWindow"]).collect();
    assert_eq!(windows, [&json!(false), &json!(false), &json!(true), &json!(null), &json!(false)]);
    let five = &s["aggregate"]["fiveHour"];
    let numbers =
        ["knownAccounts", "capacityWeight", "exemptAccounts", "exemptWeight"].map(|key| five[key].as_f64().unwrap());
    assert_eq!(numbers, [2.0, 6.0, 2.0, 40.0]);
    assert_eq!(s["aggregate"]["weeklyShared"].get("exemptAccounts"), None);
    let s = summary(&[(&ultra, without)]);
    assert_eq!((&s["aggregate"]["fiveHour"], &s["accounts"][0]["sessionWindow"]), (&Value::Null, &json!(false)));
}

// js: quota-summary.test.js:125
#[test]
fn the_summary_has_a_row_per_account_and_weighted_totals() {
    let (pro_reset, max_reset) = (now_ms() + HOUR, now_ms() + 2.0 * HOUR);
    let s = summary(&[
        (
            &tier("pro", "default_claude_ai", None),
            json!({"unified5h": 0.2, "unified5hReset": pro_reset, "unified7d": 0.4,
            "unified7dReset": pro_reset, "unified7dSonnet": 0.6, "unified7dSonnetReset": max_reset}),
        ),
        (
            &tier("max-5", "default_claude_max_5x", None),
            json!({"unified5h": 0.8, "unified5hReset": max_reset, "unified7d": 0.2,
            "unified7dReset": max_reset, "unified7dFable": 0.5, "unified7dFableReset": pro_reset}),
        ),
        (
            &tier("unknown", "default_heron", None),
            json!({"unified5h": 0, "unified5hReset": pro_reset, "unified7d": 0, "unified7dReset": pro_reset}),
        ),
    ]);
    let bucket = |used: f64, left: f64, reset: f64, source: &str| json!({"utilization": used, "remaining": left, "resetAt": reset, "source": source});
    assert_json(
        &s["accounts"][0]["buckets"],
        json!({
            "fiveHour": bucket(0.2, 0.8, pro_reset, "unified5h"),
            "weeklyShared": bucket(0.4, 0.6, pro_reset, "unified7d"),
            "weeklySonnet": bucket(0.6, 0.4, max_reset, "unified7dSonnet"),
            "weeklyFable": bucket(0.4, 0.6, pro_reset, "unified7d"),
        }),
    );
    assert_json(&s["accounts"][1]["buckets"]["weeklySonnet"], bucket(0.2, 0.8, max_reset, "unified7d"));
    let total = |used: f64, remaining: f64, utilization: f64, left: f64, reset: f64| {
        json!({"capacityWeight": 6, "usedWeight": used, "remainingWeight": remaining, "utilization": utilization,
            "remaining": left, "knownAccounts": 2, "nextResetAt": reset})
    };
    let mut five = total(4.2, 1.8, 0.7, 0.3, pro_reset);
    five["exemptAccounts"] = json!(0);
    five["exemptWeight"] = json!(0);
    assert_json(&s["aggregate"]["fiveHour"], five);
    assert_json(&s["aggregate"]["weeklyShared"], total(1.4, 4.6, 0.233333333333, 0.766666666667, pro_reset));
    assert_json(&s["aggregate"]["weeklySonnet"], total(1.6, 4.4, 0.266666666667, 0.733333333333, max_reset));
    assert_json(&s["aggregate"]["weeklyFable"], total(2.9, 3.1, 0.483333333333, 0.516666666667, pro_reset));
}

// js: quota-summary.test.js:199
// js: quota-summary.test.js:226
#[test]
fn a_keys_limits_stay_out_of_the_totals_and_expired_windows_out_of_the_rows() {
    let pro = tier("subscription", "default_claude_ai", None);
    let at = "2030-03-17T17:46:40Z";
    let key = api_key("api", json!({}));
    let s = summary(&[
        (&pro, json!({"unified5h": 0.5, "unified7d": 0.25})),
        (
            &key,
            json!({"tokensLimit": 1000, "tokensRemaining": 250, "requestsLimit": 100, "requestsRemaining": 40, "resetsAt": at}),
        ),
    ]);
    let buckets = &s["accounts"][1]["buckets"];
    assert_json(
        &buckets["tokens"],
        json!({"utilization": 0.75, "remaining": 0.25, "resetAt": at, "source": "tokens", "limit": 1000, "remainingAmount": 250}),
    );
    assert_json(
        &buckets["requests"],
        json!({"utilization": 0.6, "remaining": 0.4, "resetAt": at, "source": "requests", "limit": 100, "remainingAmount": 40}),
    );
    assert_eq!((s["aggregate"]["fiveHour"]["capacityWeight"].as_f64(), &s["unknownTiers"]), (Some(1.0), &json!([])));
    let s = summary(&[(&pro, json!({"unified5h": 0.9, "unified5hReset": now_ms() - 1.0}))]);
    assert_eq!((&s["accounts"][0]["buckets"]["fiveHour"], &s["aggregate"]["fiveHour"]), (&Value::Null, &Value::Null));
}

/// The buckets of one account with this backend reading, and the totals.
fn backend(entry: Value, quota: Value, reading: BackendQuota) -> (Value, Value) {
    let m = manager(json!([entry]));
    set_quota(&m.account(0).unwrap(), quota);
    m.apply_backend_quota(0, reading);
    let s = m.get_quota_summary();
    (s["accounts"][0]["buckets"].clone(), s["aggregate"].clone())
}

// js: quota-summary.test.js:236
// js: quota-summary.test.js:265
// js: quota-summary.test.js:277
// js: quota-summary.test.js:283
// js: quota-summary.test.js:297
// js: quota-summary.test.js:313
// js: quota-summary.test.js:330
#[test]
fn a_backends_windows_fill_in_and_say_when_they_were_read() {
    let now = now_ms();
    let at = now - 4.0 * HOUR;
    let window = |used: f64, reset_at: Option<f64>| Some(WindowReading { utilization: Some(used), reset_at });
    let plan = |five_hour, weekly, monthly| BackendQuota {
        label: "Plan".into(),
        text: "5h 52%".into(),
        utilization: Some(0.52),
        at,
        five_hour,
        weekly,
        monthly,
    };
    let key = || api_key("kimi", json!({}));
    let read = |used: f64, left: f64, reset: Option<f64>, source: &str| json!({"utilization": used, "remaining": left, "resetAt": reset, "source": source, "observedAt": at});
    let (soon, days, month) = (now + HOUR, now + 3.0 * DAY, now + 22.0 * DAY);
    let (buckets, totals) =
        backend(key(), json!({}), plan(window(0.52, Some(soon)), window(0.12, Some(days)), window(0.05, Some(month))));
    assert_json(&buckets["fiveHour"], read(0.52, 0.48, Some(soon), "backendFiveHour"));
    assert_json(&buckets["weeklyShared"], read(0.12, 0.88, Some(days), "backendWeekly"));
    assert_json(&buckets["monthly"], read(0.05, 0.95, Some(month), "backendMonthly"));
    assert_eq!((&buckets["weeklySonnet"], totals.get("monthly")), (&Value::Null, None));
    // Without a reset it never expires; its age is what says how much it is worth.
    let (buckets, _) = backend(key(), json!({}), plan(window(0.4, None), None, None));
    assert_json(&buckets["fiveHour"], read(0.4, 0.6, None, "backendFiveHour"));

    let tiered = api_key("kimi", json!({"rateLimitTier": "default_claude_ai"}));
    let (_, totals) = backend(tiered, json!({}), plan(window(0.52, Some(soon)), None, None));
    assert_eq!(totals["fiveHour"], Value::Null);
    let unified = json!({"unified5h": 0.9, "unified5hReset": soon});
    let (buckets, _) =
        backend(tier("pro", "default_claude_ai", None), unified, plan(window(0.52, Some(days)), None, None));
    assert_json(
        &buckets["fiveHour"],
        json!({"utilization": 0.9, "remaining": 0.1, "resetAt": soon, "source": "unified5h"}),
    );
    let (buckets, _) = backend(key(), json!({}), plan(window(0.52, Some(now - 1.0)), window(0.12, Some(days)), None));
    assert_eq!((&buckets["fiveHour"], buckets["weeklyShared"]["utilization"].as_f64()), (&Value::Null, Some(0.12)));
    let balance = BackendQuota { label: "Balance".into(), text: "$25.81".into(), at, ..Default::default() };
    let (buckets, _) = backend(key(), json!({}), balance);
    assert_eq!((&buckets["fiveHour"], buckets.get("monthly")), (&Value::Null, None));
}

/// `applyCodexUsageData` on an account that is gone, and its like, do nothing.
#[test]
fn an_index_without_an_account_is_ignored() {
    let m = manager(json!([]));
    m.apply_codex_usage_data(-1, &CodexUsage::default());
    m.update_quota(3, &Headers::new(), None, None);
    m.set_disabled(-1, true);
    m.pause_account(-1, 5.0, None);
    m.remove_account(-1);
    assert_eq!(
        (m.release(-1, true), m.mark_billing_rejected(0, 0.0), m.mark_routing_failed(0, None)),
        (None, None, None)
    );
    assert!(!m.set_current_account(0) && !m.refresh_expired_quotas(None, None, None));
}

#[test]
fn waits_come_from_the_environment_unless_given() {
    let _env = crate::env::scoped(&[
        ("TEAMCLAUDE_THROTTLE_PROBE_FLOOR_MS", Some("1000")),
        ("TEAMCLAUDE_FAMILY_STALE_MS", Some("0")),
        ("TEAMCLAUDE_STATUS_STALE_MS", Some("soon")),
    ]);
    let waits =
        |m: &AccountManager| (m.throttle_probe_floor_ms.get(), m.family_stale_ms.get(), m.status_stale_ms.get());
    assert_eq!(waits(&with(ManagerOptions::default())), (1000.0, 1_800_000.0, 1_800_000.0));
    let given = ManagerOptions { throttle_probe_floor_ms: Some(0.0), status_stale_ms: Some(5.0), ..Default::default() };
    assert_eq!(waits(&with(given)), (0.0, 1_800_000.0, 5.0));
}
