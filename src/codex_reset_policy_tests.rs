use serde_json::json;

use super::*;
use crate::js::date;

const DAY: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

fn now() -> f64 {
    date::utc(2026, 11, 3, 12, 0, 0, 0)
}

/// A Codex account whose weekly reset is `days` away, changed by `extra`.
fn codex_with(name: &str, days: impl Into<Option<f64>>, extra: impl FnOnce(&mut Account)) -> AccountRef {
    let mut account = Account {
        name: name.into(),
        provider: Provider::Codex,
        kind: "oauth".into(),
        account_id: Some(format!("acct-{name}")),
        auto_redeem_reset: true,
        ..Account::default()
    };
    account.quota.unified_7d = Some(1.0);
    account.quota.unified_5h = Some(0.1);
    account.quota.unified_7d_reset = days.into().map(|d: f64| now() + d * DAY);
    extra(&mut account);
    AccountRef::new(account)
}

fn codex(name: &str, days: impl Into<Option<f64>>) -> AccountRef {
    codex_with(name, days, |_| {})
}

fn resetting_at(name: &str, at: f64) -> AccountRef {
    codex_with(name, None, |a| a.quota.unified_7d_reset = Some(at))
}

fn policy(min_days_to_reset: f64, max_share: f64, max_per_day: f64) -> RedeemPolicy {
    RedeemPolicy { min_days_to_reset, max_share, max_per_day }
}

fn record(account: &AccountRef, cohort: Option<f64>, at: f64, manual: bool) -> RedeemRecord {
    RedeemRecord { account: account.clone(), name: account.name(), cohort, at, manual }
}

/// A record of an account that is nobody's in particular (`account: {}`).
fn stranger(name: &str, cohort: f64, at: f64, manual: bool) -> RedeemRecord {
    let account = AccountRef::new(Account { name: name.into(), ..Account::default() });
    record(&account, Some(cohort), at, manual)
}

fn standing(
    account: &AccountRef,
    on: bool,
    p: &RedeemPolicy,
    members: &[AccountRef],
    ledger: &[RedeemRecord],
) -> Standing {
    auto_redeem_standing(account, on, p, members, ledger, now())
}

fn reason_of(account: &AccountRef, minimum: f64) -> Option<String> {
    account.with(|a| min_days_reason(a, minimum, now()))
}

// js: codex-reset-policy.test.js:37
#[test]
fn an_absent_config_reads_as_every_knob_off() {
    for config in [Value::Null, json!({}), json!({"autoRedeemResets": true})] {
        assert_eq!(redeem_policy_from(&config), DEFAULT_REDEEM_POLICY);
    }
}

// js: codex-reset-policy.test.js:43
#[test]
fn each_knob_is_normalised_to_its_own_range() {
    let read = |min: Value, share: Value, per_day: Value| {
        redeem_policy_from(&json!({
            "autoRedeemMinDaysToReset": min, "autoRedeemMaxShare": share, "autoRedeemMaxPerDay": per_day,
        }))
    };
    assert_eq!(read(json!(2.5), json!(0.5), json!(3)), policy(2.5, 0.5, 3.0));
    assert_eq!(read(json!(-1), json!(1), json!(0)), DEFAULT_REDEEM_POLICY);
    assert_eq!(read(json!("two"), json!("half"), json!("many")), DEFAULT_REDEEM_POLICY);
    assert_eq!(redeem_policy_from(&json!({"autoRedeemMaxShare": 0})).max_share, 1.0);
    assert_eq!(redeem_policy_from(&json!({"autoRedeemMaxShare": 1.5})).max_share, 1.0);
    assert_eq!(redeem_policy_from(&json!({"autoRedeemMaxPerDay": 1.5})).max_per_day, 0.0);
    assert_eq!(redeem_policy_from(&json!({"autoRedeemMaxPerDay": "2"})).max_per_day, 2.0);
    assert_eq!(read(json!(true), json!([0.5]), json!(true)), DEFAULT_REDEEM_POLICY);
    assert_eq!(read(Value::Null, json!(""), json!([3])), DEFAULT_REDEEM_POLICY);
}

// js: codex-reset-policy.test.js:61
#[test]
fn a_knob_it_cannot_read_is_named_in_a_warning() {
    let config = json!({"autoRedeemMinDaysToReset": "3d", "autoRedeemMaxShare": 50, "autoRedeemMaxPerDay": 2.5});
    assert_eq!(
        redeem_policy_warnings(&config),
        [
            "[TeamClaude] autoRedeemMinDaysToReset is \"3d\", which is not a number of days above 0, so the minimum-days floor is off",
            "[TeamClaude] autoRedeemMaxShare is 50, which is not a fraction strictly between 0 and 1, so the cohort share cap is off",
            "[TeamClaude] autoRedeemMaxPerDay is 2.5, which is not a whole number above 0, so the per-day cap is off",
        ]
    );
    for (config, said) in [
        (json!({"autoRedeemMaxShare": "50%"}), "autoRedeemMaxShare is \"50%\", "),
        (json!({"autoRedeemMaxShare": 0}), "autoRedeemMaxShare is 0, "),
        (json!({"autoRedeemMinDaysToReset": -1}), "autoRedeemMinDaysToReset is -1, "),
        (json!({"autoRedeemMaxPerDay": true}), "autoRedeemMaxPerDay is true, "),
    ] {
        assert!(redeem_policy_warnings(&config)[0].contains(said), "{config}");
    }
    let knobs = |min: Value, share: Value, per_day: Value| json!({"autoRedeemMinDaysToReset": min, "autoRedeemMaxShare": share, "autoRedeemMaxPerDay": per_day});
    for config in [
        Value::Null,
        json!({}),
        knobs(Value::Null, Value::Null, Value::Null),
        knobs(json!(0), json!(1), json!(0)),
        knobs(json!("0"), json!("1"), json!("0")),
        knobs(json!(2), json!(0.5), json!(3)),
        json!({"autoRedeemMinDaysToReset": 6.9}),
    ] {
        assert_eq!(redeem_policy_warnings(&config), Vec::<String>::new(), "{config}");
    }
}

// js: codex-reset-policy.test.js:83
#[test]
fn a_floor_of_seven_days_or_more_is_kept_and_reported() {
    for days in [7, 10] {
        let config = json!({"autoRedeemMinDaysToReset": days});
        assert_eq!(redeem_policy_from(&config).min_days_to_reset, f64::from(days));
        let line = format!(
            "[TeamClaude] autoRedeemMinDaysToReset is {days}, but an account whose 7-day weekly window has run out is always less than 7 days from its reset, so no Codex credit on such a window is redeemed automatically (the usage parser also reads a window of up to 7.7 days as weekly)"
        );
        assert_eq!(redeem_policy_warnings(&config), [line]);
    }
}

// js: codex-reset-policy.test.js:95
#[test]
fn a_credit_is_worth_the_days_to_the_natural_reset_over_seven() {
    let value = |days: f64| codex("a", days).with(|a| credit_value_weeks(a, now()));
    assert_eq!(codex("a", 3.5).with(|a| days_to_reset(a, now())), Some(3.5));
    assert_eq!(value(3.5), Some(0.5));
    assert_eq!(value(7.0), Some(1.0));
    assert_eq!(value(9.0), Some(1.0));
    assert_eq!(value(-1.0), Some(0.0));
}

// js: codex-reset-policy.test.js:104
#[test]
fn a_credit_on_an_account_with_no_stated_reset_has_no_value() {
    let unknown = codex("a", None);
    assert_eq!(unknown.with(|a| days_to_reset(a, now())), None);
    assert_eq!(unknown.with(|a| credit_value_weeks(a, now())), None);
    assert_eq!(credit_value_weeks(&Account::default(), now()), None);
}

// js: codex-reset-policy.test.js:113
#[test]
fn with_the_floor_off_nothing_is_stopped() {
    assert_eq!(reason_of(&codex("a", 0.1), 0.0), None);
    assert_eq!(reason_of(&codex("a", None), 0.0), None);
}

// js: codex-reset-policy.test.js:118
#[test]
fn the_floor_stops_an_account_whose_reset_is_too_close() {
    let reason = reason_of(&codex("a", 1.4), 2.0).unwrap();
    for said in ["1.4d away", "under the 2d minimum", "0.20 of a week"] {
        assert!(reason.contains(said), "{reason}");
    }
    assert_eq!(reason_of(&codex("a", 2.0), 2.0), None, "exactly at the floor clears it");
    assert_eq!(reason_of(&codex("a", 5.0), 2.0), None);
}

// js: codex-reset-policy.test.js:127
#[test]
fn the_floors_reason_never_rounds_the_days_up() {
    for (days, minimum, start) in [
        (1.96, 2.0, "natural weekly reset is 1.9d away, under the 2d minimum "),
        (2.96, 3.0, "natural weekly reset is 2.9d away, under the 3d minimum "),
        (1.04, 2.0, "natural weekly reset is 1d away, under the 2d minimum "),
        (2.03, 2.04, "natural weekly reset is 2d away, under the 2.04d minimum "),
    ] {
        let reason = reason_of(&codex("a", days), minimum).unwrap();
        assert!(reason.starts_with(start), "{reason}");
    }
}

// js: codex-reset-policy.test.js:136
#[test]
fn a_standing_states_weeks_and_days_from_one_reading_each_to_the_step_below() {
    let at = |ms: f64| {
        let s = standing(&resetting_at("a", now() + ms), true, &DEFAULT_REDEEM_POLICY, &[], &[]);
        (s.credit_value_weeks.unwrap(), s.days_to_reset.unwrap())
    };
    assert_eq!(at(6.199 * DAY), (0.88, 6.1));
    assert_eq!(at(1.96 * DAY), (0.28, 1.9));
    assert_eq!(at(7.5 * DAY), (1.0, 7.5));
    let week = 7.0 * DAY;
    let mut ms = 0.0;
    while ms <= week {
        let (weeks, days) = at(ms);
        let hundredths = (weeks * 100.0).round();
        let tenths = (days * 10.0).round();
        assert!(
            hundredths * week / 100.0 <= ms && (ms < (hundredths + 1.0) * week / 100.0 || hundredths == 100.0),
            "weeks at {ms}ms"
        );
        assert!(tenths * DAY / 10.0 <= ms && ms < (tenths + 1.0) * DAY / 10.0, "days at {ms}ms");
        ms += 37.0 * 60.0 * 1000.0;
    }
}

// js: codex-reset-policy.test.js:161
#[test]
fn a_reset_already_behind_reads_as_zero() {
    let past = resetting_at("a", now() - 60.0 * 60.0 * 1000.0);
    let s = standing(&past, true, &DEFAULT_REDEEM_POLICY, &[], &[]);
    assert_eq!((s.credit_value_weeks, s.days_to_reset), (Some(0.0), Some(0.0)));
    assert_eq!(
        reason_of(&past, 2.0).unwrap(),
        "natural weekly reset is 0d away, under the 2d minimum (the credit would buy 0.00 of a week)"
    );
}

// js: codex-reset-policy.test.js:169
#[test]
fn with_the_floor_on_an_unknown_reset_cannot_clear_it() {
    assert!(reason_of(&codex("a", None), 2.0).unwrap().contains("reset time is unknown"));
}

// js: codex-reset-policy.test.js:175
#[test]
fn resets_on_the_same_utc_day_share_a_cohort() {
    let cohort = |a: &AccountRef| a.with(reset_cohort);
    let a = codex("a", 2.0);
    let b = resetting_at("a", a.borrow().quota.unified_7d_reset.unwrap() + 6.0 * 60.0 * 60.0 * 1000.0);
    assert_eq!(cohort(&a), cohort(&b));
    assert_ne!(cohort(&a), cohort(&codex("c", 3.0)));
    assert_eq!(cohort(&codex("d", None)), None);
    let late_evening = resetting_at("a", now() + 11.0 * 60.0 * 60.0 * 1000.0);
    let early_morning = resetting_at("a", now() + 13.0 * 60.0 * 60.0 * 1000.0);
    assert_ne!(cohort(&late_evening), cohort(&early_morning));
}

// js: codex-reset-policy.test.js:189
#[test]
fn only_an_armed_codex_account_is_counted() {
    let armed = |a: &AccountRef, on| a.with(|a| auto_redeem_armed(a, on));
    assert!(armed(&codex("a", 2.0), true));
    assert!(!armed(&codex("a", 2.0), false));
    assert!(!armed(&codex_with("a", 2.0, |a| a.auto_redeem_reset = false), true));
    let anthropic = Account { name: "c".into(), kind: "oauth".into(), auto_redeem_reset: true, ..Account::default() };
    assert!(!auto_redeem_armed(&anthropic, true), "an Anthropic account");
}

// js: codex-reset-policy.test.js:198
#[test]
fn with_the_share_cap_off_the_verdict_is_always_yes() {
    let members = [codex("a", 2.0), codex("b", 2.0)];
    assert!(share_cap_verdict(&members[0], &members, &[], 1.0, now()).ok);
}

// js: codex-reset-policy.test.js:203
#[test]
fn a_half_share_of_a_cohort_of_four_allows_two_and_the_cohort_does_not_shrink() {
    let members: Vec<AccountRef> = ["a", "b", "c", "d"]
        .iter()
        .enumerate()
        .map(|(i, name)| codex_with(name, 2.0, |a| a.index = i as i64))
        .collect();
    let cohort = members[0].with(reset_cohort);
    let mut ledger = Vec::new();
    let ask = |account: &AccountRef, ledger: &[RedeemRecord]| share_cap_verdict(account, &members, ledger, 0.5, now());
    let counts = |v: &ShareVerdict| (v.ok, v.size, v.allowed, v.used);

    assert_eq!(counts(&ask(&members[0], &ledger)), (true, 4, 2, 0));
    ledger.push(record(&members[0], cohort, now(), false));
    members[0].update(|a| a.quota.unified_7d_reset = Some(now() + 7.0 * DAY));
    assert_eq!(counts(&ask(&members[1], &ledger)), (true, 4, 2, 1));

    ledger.push(record(&members[1], cohort, now() + 1000.0, false));
    members[1].update(|a| a.quota.unified_7d_reset = Some(now() + 7.0 * DAY));
    let third = ask(&members[2], &ledger);
    assert_eq!((third.ok, third.used, third.allowed), (false, 2, 2));
    assert!(third.reason.unwrap().contains("cohort of 4 already had 2 redeemed, the 50% share cap allows 2"));
}

// js: codex-reset-policy.test.js:228
#[test]
fn the_share_is_rounded_up() {
    let members = [codex("a", 2.0)];
    let v = share_cap_verdict(&members[0], &members, &[], 0.25, now());
    assert_eq!((v.ok, v.allowed), (true, 1));
    let three = [codex("a", 2.0), codex("b", 2.0), codex("c", 2.0)];
    assert_eq!(share_cap_verdict(&three[0], &three, &[], 0.5, now()).allowed, 2);
}

// js: codex-reset-policy.test.js:237
#[test]
fn a_share_not_exact_in_binary_does_not_round_up_to_the_next_one() {
    let pool: Vec<AccountRef> = (0..25).map(|i| codex_with(&format!("m{i}"), 2.0, |a| a.index = i)).collect();
    assert_eq!(share_cap_verdict(&pool[0], &pool, &[], 0.28, now()).allowed, 7);
    let cohort = pool[0].with(reset_cohort);
    let ledger: Vec<RedeemRecord> = pool[..7].iter().map(|a| record(a, cohort, now(), false)).collect();
    assert!(!share_cap_verdict(&pool[7], &pool, &ledger, 0.28, now()).ok);
}

// js: codex-reset-policy.test.js:246
#[test]
fn a_manual_redemption_takes_a_slot_of_its_cohort() {
    let members = [codex("a", 2.0), codex("b", 2.0)];
    let cohort = members[0].with(reset_cohort);
    let ledger = [record(&members[0], cohort, now(), true)];
    members[0].update(|a| a.quota.unified_7d_reset = Some(now() + 7.0 * DAY));
    let v = share_cap_verdict(&members[1], &members, &ledger, 0.5, now());
    assert_eq!((v.ok, v.size, v.allowed, v.used), (false, 2, 1, 1));
}

// js: codex-reset-policy.test.js:255
#[test]
fn a_redemption_up_to_a_week_old_still_holds_its_slot() {
    let a = codex("a", 2.0);
    let b = codex("b", 1.0);
    let ledger = [record(&a, b.with(reset_cohort), now() - 5.0 * DAY, false)];
    let v = share_cap_verdict(&b, &[a.clone(), b.clone()], &ledger, 0.5, now());
    assert_eq!((v.ok, v.size, v.allowed, v.used), (false, 2, 1, 1));
    assert_eq!(recent_redemptions(&ledger, now() + 2.0 * DAY - 1.0).len(), 1, "just under a week old");
    assert_eq!(recent_redemptions(&ledger, now() + 2.0 * DAY).len(), 0, "a week old");
}

// js: codex-reset-policy.test.js:268
#[test]
fn a_redemption_from_another_cohort_or_older_than_a_week_is_not_charged() {
    let members = [codex("a", 2.0), codex("b", 5.0)];
    let ledger = [
        record(&members[1], members[1].with(reset_cohort), now(), false),
        stranger("old", members[0].with(reset_cohort).unwrap(), now() - 8.0 * DAY, false),
    ];
    let v = share_cap_verdict(&members[0], &members, &ledger, 0.5, now());
    assert_eq!((v.ok, v.used, v.size), (true, 0, 1));
}

// js: codex-reset-policy.test.js:280
#[test]
fn the_account_asked_about_is_in_its_own_cohort() {
    let a = codex("a", 2.0);
    let v = share_cap_verdict(&a, &[codex("b", 5.0)], &[], 0.5, now());
    assert_eq!((v.ok, v.size, v.allowed, v.used), (true, 1, 1, 0));
}

// js: codex-reset-policy.test.js:289
#[test]
fn an_account_with_no_stated_reset_is_in_no_cohort() {
    let members = [codex("a", None)];
    assert!(share_cap_verdict(&members[0], &members, &[], 0.5, now()).ok);
}

// js: codex-reset-policy.test.js:296
#[test]
fn the_per_day_cap_counts_a_rolling_24_hours() {
    let hour = 60.0 * 60.0 * 1000.0;
    let ledger = [stranger("a", 1.0, now() - 23.0 * hour, false), stranger("b", 1.0, now() - 25.0 * hour, false)];
    assert_eq!(redeemed_last_24h(&ledger, now()), 1);
    assert_eq!(recent_redemptions(&ledger, now()).len(), 2);
    assert_eq!(daily_cap_verdict(&ledger, 0.0, now()), DailyVerdict { ok: true, reason: None, redeemed_last_24h: 1 });
    assert!(daily_cap_verdict(&ledger, 2.0, now()).ok);
    let capped = daily_cap_verdict(&ledger, 1.0, now());
    assert!(!capped.ok);
    assert!(capped.reason.unwrap().contains("daily cap of 1 auto-redemption is reached (1 in the last 24h)"));
}

// js: codex-reset-policy.test.js:310
#[test]
fn the_per_day_cap_counts_automatic_redemptions_only() {
    let manual = stranger("a", 1.0, now() - 60.0 * 60.0 * 1000.0, true);
    assert_eq!(redeemed_last_24h(std::slice::from_ref(&manual), now()), 0);
    assert!(daily_cap_verdict(std::slice::from_ref(&manual), 1.0, now()).ok);
    let automatic = RedeemRecord { manual: false, ..manual.clone() };
    let both = [manual, automatic];
    assert!(!daily_cap_verdict(&both, 1.0, now()).ok);
    assert_eq!(daily_cap_verdict(&both, 1.0, now()).redeemed_last_24h, 1);
}

// js: codex-reset-policy.test.js:321
#[test]
fn most_exhausted_first() {
    let mut rows = [
        codex_with("d", 2.0, |a| a.index = 3),
        codex_with("c", 5.0, |a| a.index = 2),
        codex_with("b", 2.0, |a| (a.index, a.quota.unified_5h) = (1, Some(0.9))),
        codex_with("a", 2.0, |a| (a.index, a.quota.unified_7d) = (0, Some(1.2))),
    ];
    rows.sort_by(|a, b| by_exhaustion(&a.borrow(), &b.borrow()));
    assert_eq!(rows.map(|r| r.name()), ["a", "b", "c", "d"]);
}

// js: codex-reset-policy.test.js:333
#[test]
fn standing_names_the_first_thing_that_exempts_an_account() {
    let rules = policy(2.0, 0.5, 1.0);
    let a = codex("a", 3.5);
    let members = [a.clone()];
    let of = |armed, exempt_reason: Option<&str>| Standing {
        armed,
        exempt_reason: exempt_reason.map(str::to_string),
        credit_value_weeks: Some(0.5),
        days_to_reset: Some(3.5),
    };
    assert_eq!(standing(&a, true, &rules, &members, &[]), of(true, None));
    assert_eq!(standing(&a, false, &rules, &members, &[]), of(false, Some("auto-redeem is switched off")));

    let opted_out = codex_with("a", 3.5, |a| a.auto_redeem_reset = false);
    let out = standing(&opted_out, true, &rules, &members, &[]);
    assert_eq!(out.exempt_reason.unwrap(), "auto-redeem is switched off for this account");

    let close = standing(&codex("z", 1.0), true, &rules, &members, &[]);
    assert!(close.exempt_reason.unwrap().contains("under the 2d minimum"));
    assert_eq!(close.credit_value_weeks, Some(0.14));

    let full = standing(&a, true, &rules, &members, &[stranger("x", 0.0, now(), false)]);
    assert!(full.exempt_reason.unwrap().contains("daily cap"));

    let b = codex("b", 3.5);
    let by_hand = [record(&b, a.with(reset_cohort), now(), true)];
    let shared = standing(&a, true, &policy(2.0, 0.5, 0.0), &members, &by_hand);
    assert!(!shared.armed);
    assert_eq!(
        shared.exempt_reason.unwrap(),
        "its reset cohort of 2 already had 1 redeemed, the 50% share cap allows 1"
    );

    let unknown = standing(&codex("u", None), true, &DEFAULT_REDEEM_POLICY, &[], &[]);
    assert_eq!(unknown, Standing { armed: true, exempt_reason: None, credit_value_weeks: None, days_to_reset: None });
}
