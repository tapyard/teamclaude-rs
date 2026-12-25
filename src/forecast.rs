//! Burn-rate forecast (`src/forecast.js`): at the learned rate, when an account reaches its switch threshold,
//! compared with when the window resets. `None` means "no answer", never "never".

use serde_json::{Value, json};

use crate::js;

const HOUR_MS: f64 = 60.0 * 60.0 * 1000.0;

/// How far ahead a reach time is reported: a rate that has decayed towards zero gives a time centuries out.
pub const FORECAST_HORIZON_MS: f64 = 14.0 * 24.0 * HOUR_MS;

/// The arguments of `forecastWindow`; times are epoch ms.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ForecastInput {
    pub utilization: Option<f64>,
    pub threshold: f64,
    pub rate_per_ms: Option<f64>,
    pub reset_at: Option<f64>,
    /// When the utilization was read; the projection starts there, so an old reading counts down.
    pub seen_at: Option<f64>,
    pub now: f64,
}

/// One window's forecast.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ForecastView {
    pub rate_per_hour: Option<f64>,
    pub threshold: f64,
    /// Reported even when it lies past `reset_at`: the reader decides what that means.
    pub reaches_threshold_at: Option<f64>,
    pub reset_at: Option<f64>,
}

impl ForecastView {
    pub fn to_json(&self) -> Value {
        let num = |v: Option<f64>| v.map_or(Value::Null, js::value::number);
        json!({
            "ratePerHour": num(self.rate_per_hour),
            "threshold": js::value::number(self.threshold),
            "reachesThresholdAt": num(self.reaches_threshold_at),
            "resetAt": num(self.reset_at),
        })
    }
}

pub fn forecast_window(input: &ForecastInput) -> ForecastView {
    let ForecastInput { utilization, threshold, rate_per_ms, reset_at, seen_at, now } = *input;
    let finite = |v: Option<f64>| v.filter(|x| x.is_finite());
    let reset = finite(reset_at).filter(|r| *r > now);
    let rate = finite(rate_per_ms).filter(|r| *r >= 0.0);
    let mut out = ForecastView {
        rate_per_hour: rate.map(|r| r * HOUR_MS),
        threshold,
        reaches_threshold_at: None,
        reset_at: reset,
    };
    let (Some(rate), Some(utilization)) = (rate.filter(|r| *r > 0.0), finite(utilization)) else { return out };
    // A reset that has passed leaves a reading from the old window.
    if !threshold.is_finite() || finite(reset_at).is_some_and(|r| r <= now) {
        return out;
    }
    let left = threshold - utilization;
    if left <= 0.0 {
        return out;
    }
    let from = finite(seen_at).filter(|s| *s <= now).unwrap_or(now);
    let at = js::round(from + left / rate);
    if at - now <= FORECAST_HORIZON_MS {
        out.reaches_threshold_at = Some(at);
    }
    out
}

#[cfg(test)]
#[path = "forecast_tests.rs"]
mod tests;
