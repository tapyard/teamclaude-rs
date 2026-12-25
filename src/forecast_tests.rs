use serde_json::json;

use super::*;

const HOUR: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * HOUR;
const NOW: f64 = 1_800_000_000_000.0;

fn input() -> ForecastInput {
    ForecastInput {
        utilization: Some(0.5),
        threshold: 0.98,
        rate_per_ms: Some(0.01 / HOUR),
        reset_at: Some(NOW + DAY),
        seen_at: None,
        now: NOW,
    }
}

// js: forecast.test.js:23
#[test]
fn at_one_percent_an_hour_from_half_the_threshold_is_two_days_away() {
    let f = forecast_window(&ForecastInput { reset_at: Some(NOW + 3.0 * DAY), ..input() });
    assert_eq!(f.rate_per_hour, Some(0.01));
    assert_eq!(f.threshold, 0.98);
    assert_eq!(f.reaches_threshold_at, Some(NOW + 48.0 * HOUR));
    assert_eq!(f.reset_at, Some(NOW + 3.0 * DAY));
}

// js: forecast.test.js:31
#[test]
fn a_reach_past_the_reset_is_still_reported() {
    let f = forecast_window(&ForecastInput { rate_per_ms: Some(0.005 / HOUR), ..input() });
    assert_eq!(f.reaches_threshold_at, Some(NOW + 4.0 * DAY));
}

// js: forecast.test.js:37
#[test]
fn with_no_learned_rate_every_derived_field_is_null() {
    let f = forecast_window(&ForecastInput { rate_per_ms: None, ..input() });
    assert_eq!(
        f,
        ForecastView { rate_per_hour: None, threshold: 0.98, reaches_threshold_at: None, reset_at: Some(NOW + DAY) }
    );
    assert_eq!(
        crate::js::stringify(&f.to_json()),
        crate::js::stringify(&json!({
            "ratePerHour": null, "threshold": 0.98, "reachesThresholdAt": null, "resetAt": 1_800_086_400_000_u64,
        }))
    );
}

// js: forecast.test.js:42
#[test]
fn a_rate_of_zero_reaches_nothing() {
    let f = forecast_window(&ForecastInput { rate_per_ms: Some(0.0), ..input() });
    assert_eq!((f.rate_per_hour, f.reaches_threshold_at), (Some(0.0), None));
}

// js: forecast.test.js:48
#[test]
fn at_or_above_the_threshold_there_is_no_reach_time() {
    for utilization in [0.98, 0.99, 1.2] {
        let f = forecast_window(&ForecastInput { utilization: Some(utilization), ..input() });
        assert_eq!(f.reaches_threshold_at, None, "at {utilization}");
    }
}

// js: forecast.test.js:55
#[test]
fn a_passed_reset_leaves_no_reach_time_and_no_reset() {
    let f = forecast_window(&ForecastInput { reset_at: Some(NOW - 1.0), ..input() });
    assert_eq!((f.reaches_threshold_at, f.reset_at, f.rate_per_hour), (None, None, Some(0.01)));
}

// js: forecast.test.js:62
#[test]
fn with_no_known_reset_the_reach_time_stands_alone() {
    let f = forecast_window(&ForecastInput { reset_at: None, ..input() });
    assert_eq!((f.reaches_threshold_at, f.reset_at), (Some(NOW + 48.0 * HOUR), None));
}

// js: forecast.test.js:68
#[test]
fn a_missing_utilization_or_a_bad_rate_gives_no_reach_time() {
    let none = forecast_window(&ForecastInput { utilization: None, reset_at: None, ..input() });
    assert_eq!(none.reaches_threshold_at, None);
    for rate in [-1.0, f64::NAN, f64::INFINITY] {
        let f = forecast_window(&ForecastInput { rate_per_ms: Some(rate), reset_at: None, ..input() });
        assert_eq!((f.rate_per_hour, f.reaches_threshold_at), (None, None), "{rate}");
    }
}

// js: forecast.test.js:191
#[test]
fn the_projection_starts_when_the_reading_was_taken() {
    let reach = |seen: f64| {
        let base = ForecastInput { reset_at: Some(NOW + 3.0 * DAY), seen_at: Some(seen), ..input() };
        forecast_window(&base).reaches_threshold_at
    };
    assert_eq!(reach(NOW - 10.0 * HOUR), Some(NOW + 38.0 * HOUR));
    assert_eq!(reach(NOW - 50.0 * HOUR), Some(NOW - 2.0 * HOUR), "past: the reader shows nothing");
    assert_eq!(reach(NOW + HOUR), Some(NOW + 48.0 * HOUR), "a future stamp is not trusted");
}

fn idle(rate_per_ms: f64) -> ForecastInput {
    ForecastInput {
        utilization: Some(0.2),
        threshold: 0.99,
        rate_per_ms: Some(rate_per_ms),
        reset_at: Some(NOW + 3.0 * DAY),
        ..input()
    }
}

// js: forecast.test.js:235
#[test]
fn an_almost_zero_rate_reports_no_reach_time() {
    let f = forecast_window(&idle(1.6e-89 / HOUR));
    assert_eq!(f.reaches_threshold_at, None);
    assert!(f.rate_per_hour.unwrap() > 0.0);
}

// js: forecast.test.js:241
#[test]
fn fourteen_days_ahead_is_reported_a_millisecond_more_is_not() {
    let left = 0.99 - 0.2;
    let at_horizon = forecast_window(&idle(left / FORECAST_HORIZON_MS));
    assert_eq!(at_horizon.reaches_threshold_at, Some(NOW + FORECAST_HORIZON_MS));
    assert_eq!(forecast_window(&idle(left / (FORECAST_HORIZON_MS + 1.0))).reaches_threshold_at, None);
    assert_eq!(FORECAST_HORIZON_MS, 14.0 * DAY);
}

// js: forecast.test.js:250
#[test]
fn the_horizon_is_measured_from_now() {
    let seen = NOW - 2.0 * DAY;
    let f = forecast_window(&ForecastInput { seen_at: Some(seen), ..idle((0.99 - 0.2) / (15.0 * DAY)) });
    assert_eq!(f.reaches_threshold_at, Some(seen + 15.0 * DAY));
}
