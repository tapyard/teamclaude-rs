use serde_json::{Value, json};

use super::*;

const H: f64 = 3_600_000.0;
const MIN: f64 = 60_000.0;
const T0: f64 = 1_800_000_000_000.0;
const WEEK: &str = "unified7d";

fn learner() -> BurnRateLearner {
    BurnRateLearner::new(ADAPTIVE_DEFAULTS)
}

fn base() -> Candidate {
    Candidate { threshold: 0.98, reserve: 0.05, conc_cap: 6.0, max_remaining: 0.5, ..Candidate::default() }
}

fn score(c: Candidate) -> Score {
    score_candidate(&c, &ADAPTIVE_DEFAULTS)
}

fn refused(block: Value) -> String {
    validate_adaptive_config(&block).expect_err(&format!("{block} should be refused")).message.clone()
}

// js: adaptive-distribution.test.js:267
#[test]
fn the_concurrency_cap_backs_off_on_a_throttle_and_creeps_back_up() {
    let mut c = ConcurrencyLearner::new(ADAPTIVE_DEFAULTS);
    let start = c.cap(0);
    c.note_throttled(0, 8.0);
    let backed_off = c.cap(0);
    assert!(backed_off < 8.0, "should retreat below the throttling load: {backed_off}");
    for _ in 0..200 {
        let load = c.cap(0).ceil();
        c.note_success(0, load);
    }
    assert!(c.cap(0) > backed_off, "sustained success should recover the cap");
    assert!(start > 0.0);
}

// js: adaptive-distribution.test.js:278
#[test]
fn success_below_the_cap_teaches_nothing() {
    let mut c = ConcurrencyLearner::new(ADAPTIVE_DEFAULTS);
    let before = c.cap(0);
    c.note_success(0, 1.0);
    assert_eq!(c.cap(0), before);
}

// js: adaptive-distribution.test.js:623
#[test]
fn the_taper_reaches_zero_exactly_at_the_threshold() {
    let at = |u| score(Candidate { utilization: Some(u), ..base() }).score;
    assert_eq!(at(0.98), 0.0);
    assert_eq!(at(0.99), 0.0);
    assert!(at(0.90) > 0.0);
}

// js: adaptive-distribution.test.js:630
#[test]
fn the_burn_boost_is_capped_so_the_taper_can_overpower_it() {
    let near = score(Candidate { utilization: Some(0.9799), ..base() });
    assert!(near.burn <= ADAPTIVE_DEFAULTS.max_burn_boost);
    assert!(near.score < 0.01, "share at the wall must collapse, got {}", near.score);
}

// js: adaptive-distribution.test.js:641
#[test]
fn load_reduces_the_score_monotonically() {
    let at = |load| score(Candidate { utilization: Some(0.5), load, conc_cap: 4.0, ..base() }).score;
    assert!(at(0.0) > at(2.0));
    assert!(at(2.0) > at(10.0));
    assert!(at(10.0) > 0.0, "load throttles the share but never bans the account");
}

// js: adaptive-distribution.test.js:651
#[test]
fn the_reserve_widens_with_the_observed_burn_rate() {
    let mut l = learner();
    l.observe_utilization(0, WEEK, 0.10, T0);
    l.observe_utilization(0, WEEK, 0.14, T0 + 5.0 * MIN);
    let fast = l.reserve(0, WEEK);
    l.observe_utilization(1, WEEK, 0.10, T0);
    l.observe_utilization(1, WEEK, 0.101, T0 + 5.0 * MIN);
    let slow = l.reserve(1, WEEK);
    assert!(fast > slow, "fast burner needs the wider margin: {fast} vs {slow}");
    assert!(fast <= ADAPTIVE_DEFAULTS.max_reserve && slow >= ADAPTIVE_DEFAULTS.min_reserve);
}

// js: adaptive-distribution.test.js:765
#[test]
fn concurrent_readings_do_not_inflate_the_burn_rate() {
    let mut l = learner();
    l.observe_utilization(0, WEEK, 0.10, T0);
    let mut u = 0.10;
    for minute in 1..=10 {
        for i in 0..12 {
            u += 0.02 / 120.0;
            l.observe_utilization(0, WEEK, u, T0 + f64::from(minute) * MIN + f64::from(i) * 3.0);
        }
    }
    let rate = l.burn_rate(0, WEEK);
    let truth = 0.02 / (10.0 * MIN);
    assert!(rate < truth * 3.0, "burn rate must track wall-clock, got {rate} vs truth {truth}");
    assert!(l.reserve(0, WEEK) < ADAPTIVE_DEFAULTS.max_reserve);
}

// js: adaptive-distribution.test.js:792
#[test]
fn a_flat_reading_is_a_zero_rate_sample() {
    let mut l = learner();
    l.observe_utilization(0, WEEK, 0.50, T0);
    for i in 1..=12 {
        l.observe_utilization(0, WEEK, 0.50, T0 + f64::from(i) * MIN);
    }
    assert_eq!(l.burn_rate(0, WEEK), 0.0, "an idle account burns nothing");
    assert_eq!(l.reserve(0, WEEK), ADAPTIVE_DEFAULTS.min_reserve);
}

// js: adaptive-distribution.test.js:804
#[test]
fn a_fast_burner_still_earns_a_wide_reserve() {
    let mut l = learner();
    l.observe_utilization(0, WEEK, 0.10, T0);
    let mut u = 0.10;
    for i in 1..=12 {
        u += 0.30 / 12.0;
        l.observe_utilization(0, WEEK, u, T0 + f64::from(i) * MIN);
    }
    let reserve = l.reserve(0, WEEK);
    assert!(reserve > ADAPTIVE_DEFAULTS.min_reserve * 5.0, "a real fast burner needs a wide margin, got {reserve}");
}

// js: adaptive-distribution.test.js:819
#[test]
fn a_window_reset_does_not_leak_across_the_burn_measurement() {
    let mut l = learner();
    l.observe_utilization(0, WEEK, 0.90, T0);
    l.observe_utilization(0, WEEK, 0.95, T0 + 6.0 * MIN);
    let before = l.burn_rate(0, WEEK);
    l.observe_utilization(0, WEEK, 0.02, T0 + 7.0 * MIN);
    l.observe_utilization(0, WEEK, 0.03, T0 + 13.0 * MIN);
    let after = l.burn_rate(0, WEEK);
    assert!(after >= 0.0 && after < before * 2.0, "the reset must reopen the window");
}

fn every_default() -> Value {
    let d = ADAPTIVE_DEFAULTS;
    json!({
        "maxSampleAgeMs": d.max_sample_age_ms, "lookaheadMs": d.lookahead_ms, "burnAlpha": d.burn_alpha,
        "burnWindowMs": d.burn_window_ms, "minReserve": d.min_reserve, "maxReserve": d.max_reserve,
        "initialBurnRate": d.initial_burn_rate, "initialConcCap": d.initial_conc_cap, "minConcCap": d.min_conc_cap,
        "maxConcCap": d.max_conc_cap, "concBackoff": d.conc_backoff, "concBackoffTo": d.conc_backoff_to,
        "concGrowth": d.conc_growth, "maxBurnBoost": d.max_burn_boost, "scoring": "burndown",
        "pressureFiveHour": false, "fiveHourSoftMargin": d.five_hour_soft_margin,
    })
}

// js: adaptive-distribution.test.js:838
#[test]
fn validation_accepts_nothing_an_empty_block_and_in_range_overrides() {
    for empty in [Value::Null, json!({})] {
        assert_eq!(validate_adaptive_config(&empty).unwrap(), json!({}));
    }
    let block = json!({"burnWindowMs": 60_000, "burnAlpha": 1, "minReserve": 0, "maxReserve": 0.5});
    assert_eq!(validate_adaptive_config(&block).unwrap(), block);
    assert_eq!(validate_adaptive_config(&every_default()).unwrap(), every_default());
    assert_eq!(AdaptiveOptions::from_validated(&every_default()), ADAPTIVE_DEFAULTS);
}

// js: adaptive-distribution.test.js:848
#[test]
fn validation_rejects_bad_values_by_name() {
    // NaN and Infinity are `null` in a config file, which the `null` case covers.
    for (block, field) in [
        (json!({"burnAlpha": null}), "burnAlpha"),
        (json!({"burnAlpha": 0}), "burnAlpha"),
        (json!({"burnAlpha": 1.5}), "burnAlpha"),
        (json!({"burnAlpha": "0.3"}), "burnAlpha"),
        (json!({"burnWindowMs": 0}), "burnWindowMs"),
        (json!({"burnWindowMs": -1}), "burnWindowMs"),
        (json!({"lookaheadMs": null}), "lookaheadMs"),
        (json!({"maxSampleAgeMs": true}), "maxSampleAgeMs"),
        (json!({"concBackoff": 0}), "concBackoff"),
        (json!({"concBackoffTo": 2}), "concBackoffTo"),
        (json!({"concGrowth": -0.1}), "concGrowth"),
        (json!({"minReserve": -0.1}), "minReserve"),
        (json!({"maxReserve": 1.1}), "maxReserve"),
        (json!({"minReserve": 0.5}), "minReserve"),
        (json!({"maxReserve": 0.001}), "minReserve"),
        (json!({"initialBurnRate": -1}), "initialBurnRate"),
        (json!({"minConcCap": 0}), "minConcCap"),
        (json!({"minConcCap": 100}), "minConcCap"),
        (json!({"initialConcCap": 0.5}), "initialConcCap"),
        (json!({"maxConcCap": 2}), "initialConcCap"),
        (json!({"maxBurnBoost": 0.5}), "maxBurnBoost"),
        (json!({"burnAlfa": 0.3}), "burnAlfa"),
    ] {
        let message = refused(block.clone());
        assert!(message.contains(&format!("adaptiveDistribution.{field}")), "{block}: {message}");
    }
    assert!(refused(json!("adaptive")).contains("must be an object"));
    assert!(refused(json!([0.3])).contains("must be an object"));
}

// js: adaptive-distribution.test.js:883
#[test]
fn a_bad_value_names_itself_and_its_value() {
    assert_eq!(
        refused(json!({"burnAlpha": "lots"})),
        "adaptiveDistribution.burnAlpha must be a finite number, got \"lots\""
    );
    assert_eq!(refused(json!({"burnWindowMs": 0})), "adaptiveDistribution.burnWindowMs must be > 0, got 0");
}

// js: adaptive-distribution.test.js:888
#[test]
fn restore_clamps_a_future_burn_anchor_to_now() {
    let mut l = learner();
    let skewed = T0 + 6.0 * H;
    let saved = json!({WEEK: {
        "burnRate": null, "lastU": 0.10, "lastAt": skewed, "burnAnchorU": 0.10, "burnAnchorAt": skewed,
    }});
    l.restore(0, &saved, T0);
    let slot = *l.slot(0, WEEK).unwrap();
    assert_eq!((slot.last_at, slot.burn_anchor_at, slot.last_u), (Some(T0), Some(T0), Some(0.10)));
    l.observe_utilization(0, WEEK, 0.12, T0 + ADAPTIVE_DEFAULTS.burn_window_ms);
    let rate = l.burn_rate(0, WEEK);
    assert!(rate.is_finite() && rate > 0.0 && rate != ADAPTIVE_DEFAULTS.initial_burn_rate);
    let past = json!({WEEK: {
        "burnRate": 1e-9, "lastU": 0.5, "lastAt": T0 - 1000.0, "burnAnchorU": 0.5, "burnAnchorAt": T0 - 1000.0,
    }});
    l.restore(1, &past, T0);
    assert_eq!(l.slot(1, WEEK).unwrap().burn_anchor_at, Some(T0 - 1000.0));
}

// js: adaptive-distribution.test.js:915
#[test]
fn readings_a_percent_apart_are_one_level() {
    let mut l = learner();
    let t0 = 1_000_000.0;
    for i in 0..12 {
        l.observe_utilization(0, WEEK, 0.96, t0 + f64::from(i) * 5.0 * MIN);
        if i % 2 == 0 {
            l.observe_utilization(0, WEEK, 0.95, t0 + (f64::from(i) * 5.0 + 1.0) * MIN);
        }
    }
    assert_eq!(l.learned_rate(0, WEEK), Some(0.0));
}

// js: adaptive-distribution.test.js:930
#[test]
fn a_climb_read_through_both_sources_is_learned_at_its_own_slope() {
    let mut l = learner();
    let t0 = 1_000_000.0;
    for i in 0..12 {
        let i = f64::from(i);
        l.observe_utilization(0, WEEK, 0.50 + i * 0.01, t0 + i * 5.0 * MIN);
        l.observe_utilization(0, WEEK, 0.49 + i * 0.01, t0 + (i * 5.0 + 1.0) * MIN);
    }
    let per_hour = l.learned_rate(0, WEEK).unwrap() * H;
    assert!((per_hour - 0.12).abs() < 1e-9, "{per_hour} is not 12% an hour");
}

// js: adaptive-distribution.test.js:945
#[test]
fn a_drop_past_the_rounding_step_is_still_a_reset() {
    assert_eq!(settle_reading(0.96, 0.95), 0.96);
    assert_eq!(settle_reading(0.96, 0.97), 0.97);
    assert_eq!(settle_reading(0.96, 0.94), 0.94);
    const { assert!(READING_JITTER > 0.01 && READING_JITTER < 0.02) };
    let mut l = learner();
    let t0 = 1_000_000.0;
    l.observe_utilization(0, WEEK, 0.90, t0);
    l.observe_utilization(0, WEEK, 0.02, t0 + 4.0 * MIN);
    l.observe_utilization(0, WEEK, 0.03, t0 + 9.0 * MIN);
    let per_hour = l.learned_rate(0, WEEK).unwrap() * H;
    assert!((per_hour - 0.12).abs() < 1e-9, "{per_hour} is not 12% an hour");
}

// js: forecast.test.js:79
#[test]
fn learned_rate_is_none_until_a_rate_is_learned() {
    let mut l = learner();
    assert_eq!(l.learned_rate(0, WEEK), None);
    assert!(l.burn_rate(0, WEEK) > 0.0, "burn_rate falls back to the initial one");
    l.observe_utilization(0, WEEK, 0.5, T0);
    assert_eq!(l.learned_rate(0, WEEK), None, "one reading is not a rate");
    l.observe_utilization(0, WEEK, 0.52, T0 + 5.0 * MIN);
    assert!((l.learned_rate(0, WEEK).unwrap() - 0.02 / (5.0 * MIN)).abs() < 1e-18);
}

// js: adaptive-five-hour-soft-margin.test.js:37
#[test]
fn the_soft_margin_defaults_off_and_must_be_a_fraction() {
    assert_eq!(ADAPTIVE_DEFAULTS.five_hour_soft_margin, 0.0);
    let block = json!({"fiveHourSoftMargin": 0.15});
    assert_eq!(validate_adaptive_config(&block).unwrap(), block);
    for bad in [-0.1, 1.5] {
        assert!(refused(json!({"fiveHourSoftMargin": bad})).contains("fiveHourSoftMargin must be a fraction"));
    }
    assert!(refused(json!({"fiveHourSoftMargin": "x"})).contains("fiveHourSoftMargin must be a finite number"));
}

// js: adaptive-pressure-five-hour.test.js:40
#[test]
fn pressure_five_hour_defaults_off_and_must_be_a_boolean() {
    const { assert!(!ADAPTIVE_DEFAULTS.pressure_five_hour) };
    let block = json!({"pressureFiveHour": true});
    assert_eq!(validate_adaptive_config(&block).unwrap(), block);
    for bad in [json!("true"), json!(1), Value::Null] {
        assert!(refused(json!({"pressureFiveHour": bad})).contains("pressureFiveHour must be true or false"));
    }
}

// js: adaptive-pressure-five-hour.test.js:48
#[test]
fn the_five_hour_fraction_runs_from_one_to_zero_at_the_limit() {
    for (used, limit, free) in [(0.0, 0.7, 1.0), (0.35, 0.7, 0.5), (0.7, 0.7, 0.0), (0.9, 0.7, 0.0), (0.1, 0.0, 0.0)] {
        assert_eq!(five_hour_headroom_fraction(used, limit), free, "{used}/{limit}");
    }
}

fn pressure_opts() -> AdaptiveOptions {
    AdaptiveOptions { scoring: Scoring::Pressure, ..ADAPTIVE_DEFAULTS }
}

// js: adaptive-pressure-five-hour.test.js:56
#[test]
fn the_pressure_score_is_multiplied_by_the_five_hour_factor() {
    let candidate = |five_hour_factor| {
        let c = Candidate { pressure: Some(8e-6), load: 1.0, five_hour_factor, ..Candidate::default() };
        score_candidate(&c, &pressure_opts()).score
    };
    assert_eq!(candidate(None), 4e-6);
    assert_eq!(candidate(Some(0.5)), 2e-6);
    assert_eq!(candidate(Some(0.0)), 0.0);
}

// js: adaptive-pressure.test.js:85
#[test]
fn scoring_defaults_to_burndown_and_takes_two_values_only() {
    assert_eq!(ADAPTIVE_DEFAULTS.scoring, Scoring::Burndown);
    for block in [json!({"scoring": "pressure"}), json!({"scoring": "burndown", "maxBurnBoost": 2})] {
        assert_eq!(validate_adaptive_config(&block).unwrap(), block);
    }
    for bad in [json!("proportional"), json!("Pressure"), json!(""), json!(1), json!(true), Value::Null] {
        let message = refused(json!({"scoring": bad}));
        assert!(message.contains("adaptiveDistribution.scoring must be \"burndown\" or \"pressure\""), "{message}");
    }
}

// js: adaptive-pressure.test.js:97
#[test]
fn a_pressure_score_is_p_over_one_plus_load() {
    let opts = pressure_opts();
    let base = Candidate {
        pressure: Some(6e-6),
        utilization: Some(0.97),
        threshold: 0.98,
        reserve: 0.2,
        conc_cap: 1.0,
        max_remaining: 1.0,
        ..Candidate::default()
    };
    let of = |c: &Candidate| score_candidate(c, &opts).score;
    assert_eq!(of(&base), 6e-6);
    assert_eq!(of(&Candidate { load: 2.0, ..base }), 2e-6);
    let other = Candidate {
        utilization: Some(0.0),
        threshold: 0.5,
        reserve: 0.01,
        conc_cap: 64.0,
        max_remaining: 0.01,
        ..base
    };
    assert_eq!(of(&other), 6e-6);
    assert_ne!(score(other).score, score(base).score);
    for bad in [Some(0.0), Some(-1.0), Some(f64::NAN), Some(f64::INFINITY), None] {
        assert_eq!(of(&Candidate { pressure: bad, ..base }), 0.0, "pressure {bad:?}");
    }
}

#[test]
fn learned_state_round_trips_in_the_samples_key_order_and_follows_a_reindex() {
    let mut l = learner();
    l.observe_utilization(0, WEEK, 0.5, T0);
    let fresh = l.export(0);
    assert_eq!(
        crate::js::stringify(&fresh),
        format!(
            r#"{{"unified7d":{{"burnRate":null,"lastU":0.5,"lastAt":{T0},"burnAnchorU":0.5,"burnAnchorAt":{T0}}}}}"#
        )
    );
    l.restore(0, &fresh, T0);
    assert_eq!(
        crate::js::stringify(&l.export(0)),
        format!(
            r#"{{"unified7d":{{"burnRate":null,"lastU":0.5,"burnAnchorU":0.5,"lastAt":{T0},"burnAnchorAt":{T0}}}}}"#
        )
    );
    l.remap_accounts(&|i| Some(i + 2));
    assert!(l.slot(2, WEEK).is_some() && l.slot(0, WEEK).is_none());
    l.forget(2);
    assert_eq!(l.export(2), json!({}));

    let mut c = ConcurrencyLearner::new(ADAPTIVE_DEFAULTS);
    c.restore(1, &json!(500));
    assert_eq!(c.export(1), Some(64.0));
    c.configure(AdaptiveOptions { max_conc_cap: 10.0, ..ADAPTIVE_DEFAULTS });
    assert_eq!(c.cap(1), 10.0);
    c.remap_accounts(&|_| None);
    assert_eq!(c.export(1), None);
}
