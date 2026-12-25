use super::*;
use crate::js::date;

const MIN: f64 = 60_000.0;
const HOUR: f64 = 60.0 * MIN;
const DAY: f64 = 24.0 * HOUR;
const TH: BucketThresholds = BucketThresholds { weekly: 0.98, five_hour: 0.98 };

/// An arbitrary fixed instant at 17:00 UTC.
fn now() -> f64 {
    date::utc(2027, 1, 13, 17, 0, 0, 0)
}

struct History {
    hours: f64,
    weekly_per_hour: Box<dyn Fn(f64) -> f64>,
    five_hour_per_hour: f64,
    weekly_start: f64,
}

fn history(hours: f64) -> History {
    History { hours, weekly_per_hour: Box::new(|_| 0.0), five_hour_per_hour: 0.0, weekly_start: now() - 8.0 * DAY }
}

impl History {
    fn weekly(mut self, rate: f64) -> Self {
        self.weekly_per_hour = Box::new(move |_| rate);
        self
    }

    fn weekly_at(mut self, rate: impl Fn(f64) -> f64 + 'static) -> Self {
        self.weekly_per_hour = Box::new(rate);
        self
    }

    fn five_hour(mut self, rate: f64) -> Self {
        self.five_hour_per_hour = rate;
        self
    }

    /// A sample every 15 minutes up to now; both windows count up from zero.
    fn build(self) -> Vec<QuotaSample> {
        let now = now();
        let five_start = now - 100.0 * FIVE_HOUR_PERIOD_MS;
        let mut samples = Vec::new();
        let mut weekly = 0.0;
        let mut weekly_reset = self.weekly_start + WEEKLY_PERIOD_MS;
        let mut t = self.weekly_start;
        while t <= now {
            // Windows are (start, start + period].
            if t > weekly_reset {
                weekly = 0.0;
                weekly_reset += WEEKLY_PERIOD_MS;
            }
            if t > self.weekly_start {
                weekly += (self.weekly_per_hour)(t - 15.0 * MIN) * 0.25;
            }
            if t >= now - self.hours * HOUR {
                let window_start =
                    five_start + (((t - five_start) / FIVE_HOUR_PERIOD_MS).ceil() - 1.0) * FIVE_HOUR_PERIOD_MS;
                samples.push(QuotaSample {
                    t,
                    weekly: Some(weekly),
                    weekly_reset_at: Some(weekly_reset),
                    five_hour: Some(self.five_hour_per_hour * (t - window_start) / HOUR),
                    five_hour_reset_at: Some(window_start + FIVE_HOUR_PERIOD_MS),
                });
            }
            t += 15.0 * MIN;
        }
        samples
    }
}

fn series<const N: usize>(entries: [(&str, Vec<QuotaSample>); N]) -> Series {
    entries.into_iter().map(|(id, samples)| (id.to_string(), samples)).collect()
}

fn account(id: &str, weekly: f64, weekly_reset_at: f64) -> FleetAccount {
    FleetAccount {
        id: id.into(),
        weekly: Some(weekly),
        weekly_reset_at: Some(weekly_reset_at),
        ..FleetAccount::default()
    }
}

fn thresholds(accounts: &[FleetAccount]) -> IndexMap<String, BucketThresholds> {
    accounts.iter().map(|a| (a.id.clone(), TH)).collect()
}

fn forecast_with(
    series: &Series,
    accounts: &[FleetAccount],
    th: &IndexMap<String, BucketThresholds>,
) -> Option<FleetForecast> {
    forecast_fleet(&FleetInput { series, accounts, thresholds: th, now: now(), load_factor: 1.0 })
}

fn forecast(series: &Series, accounts: &[FleetAccount]) -> Option<FleetForecast> {
    forecast_with(series, accounts, &thresholds(accounts))
}

fn timeline(series: &Series, accounts: &[FleetAccount], load_factor: f64) -> Option<FleetTimeline> {
    fleet_timeline(&FleetInput { series, accounts, thresholds: &thresholds(accounts), now: now(), load_factor })
}

fn rates(series: &Series) -> Option<Rates> {
    measure_rates(series, now(), &|_| 1.0)
}

#[track_caller]
fn near(actual: f64, expected: f64) {
    assert!((actual - expected).abs() <= 1000.0, "{} vs {}", date::iso_string(actual), date::iso_string(expected));
}

#[track_caller]
fn close(actual: f64, expected: f64, tolerance: f64) {
    assert!((actual - expected).abs() < tolerance, "{actual} vs {expected}");
}

// js: fleet-forecast.test.js:52
#[test]
fn no_answer_with_less_than_48_hours_of_samples() {
    let s = series([("account-a", history(47.0).weekly(0.05).build())]);
    assert_eq!(forecast(&s, &[account("account-a", 0.5, now() + 5.0 * DAY)]), None);
    assert_eq!(MIN_HISTORY_MS, 48.0 * HOUR);
}

// js: fleet-forecast.test.js:59
#[test]
fn no_answer_with_no_accounts_or_an_empty_series() {
    let s = series([("account-a", history(72.0).weekly(0.05).build())]);
    assert_eq!(forecast(&s, &[]), None);
    let bare = FleetAccount { id: "account-a".into(), weekly: Some(0.5), ..FleetAccount::default() };
    assert_eq!(forecast(&Series::new(), &[bare]), None);
}

// js: fleet-forecast.test.js:65
#[test]
fn no_answer_when_nothing_runs_out_within_the_horizon() {
    let idle = series([("account-a", history(72.0).build())]);
    assert_eq!(forecast(&idle, &[account("account-a", 0.5, now() + 5.0 * DAY)]), None);
    let slow = series([("account-a", history(72.0).weekly(0.001).build())]);
    assert_eq!(forecast(&slow, &[account("account-a", 0.1, now() + 5.0 * DAY)]), None);
}

// js: fleet-forecast.test.js:76
#[test]
fn one_account_at_one_percent_an_hour_is_out_in_48h_and_back_at_its_reset() {
    let s = series([("account-a", history(72.0).weekly(0.01).build())]);
    let f = forecast(&s, &[account("account-a", 0.5, now() + 4.0 * DAY)]).unwrap();
    near(f.all_out_at, now() + 48.0 * HOUR);
    assert_eq!(f.first_back_at, Some(now() + 4.0 * DAY));
    assert_eq!(f.bound_by, Bound::Weekly);
    close(f.rate_per_day, 0.24, 1e-9);
}

fn two(rate: f64, five_hour: f64) -> Series {
    let one = || history(72.0).weekly(rate).five_hour(five_hour).build();
    series([("account-a", one()), ("account-b", one())])
}

// js: fleet-forecast.test.js:86
#[test]
fn the_headroom_of_the_whole_fleet_is_spent() {
    let accounts = [account("account-a", 0.9, now() + 5.0 * DAY), account("account-b", 0.5, now() + 4.0 * DAY)];
    let f = forecast(&two(0.005, 0.0), &accounts).unwrap();
    near(f.all_out_at, now() + 56.0 * HOUR);
    assert_eq!(f.first_back_at, Some(now() + 4.0 * DAY));
}

// js: fleet-forecast.test.js:102
#[test]
fn spend_is_shared_until_an_account_is_full_then_the_rest_carry_it() {
    let s = series([("account-a", history(72.0).weekly(0.1).build())]);
    let accounts = [account("account-a", 0.5, now() + 2.0 * HOUR), account("account-b", 0.9, now() + 100.0 * HOUR)];
    let f = forecast(&s, &accounts).unwrap();
    near(f.all_out_at, now() + 11.8 * HOUR);
    assert_eq!(f.first_back_at, Some(now() + 100.0 * HOUR));
}

// js: fleet-forecast.test.js:116
#[test]
fn each_account_is_held_to_its_own_threshold() {
    let s = series([("account-a", history(72.0).weekly(0.01).build())]);
    let accounts = [account("account-a", 0.5, now() + 4.0 * DAY)];
    let th = IndexMap::from([("account-a".to_string(), BucketThresholds { weekly: 0.8, five_hour: 0.98 })]);
    near(forecast_with(&s, &accounts, &th).unwrap().all_out_at, now() + 30.0 * HOUR);
}

// js: fleet-forecast.test.js:124
#[test]
fn a_fleet_already_out_reports_now() {
    let s = series([("account-a", history(72.0).weekly(0.01).build())]);
    let accounts = [account("account-a", 0.99, now() + 30.0 * HOUR), account("account-b", 0.98, now() + 20.0 * HOUR)];
    let f = forecast(&s, &accounts).unwrap();
    assert_eq!(f.all_out_at, now());
    assert_eq!(f.first_back_at, Some(now() + 20.0 * HOUR));
    assert_eq!(f.bound_by, Bound::Weekly);
}

// js: fleet-forecast.test.js:137
#[test]
fn a_reading_whose_reset_has_passed_starts_from_zero() {
    let s = series([("account-a", history(72.0).weekly(0.01).build())]);
    let f = forecast(&s, &[account("account-a", 0.97, now() - HOUR)]).unwrap();
    near(f.all_out_at, now() + 98.0 * HOUR);
    assert_eq!(f.first_back_at, Some(now() - HOUR + WEEKLY_PERIOD_MS));
}

// js: fleet-forecast.test.js:147
#[test]
fn an_account_with_no_current_reading_falls_back_to_its_last_sample() {
    let samples = history(72.0).weekly(0.01).build();
    let last = samples[samples.len() - 1];
    let s = series([("account-a", samples)]);
    let current = account("account-a", last.weekly.unwrap(), last.weekly_reset_at.unwrap());
    let bare = FleetAccount { id: "account-a".into(), ..FleetAccount::default() };
    assert_eq!(forecast(&s, &[bare]), forecast(&s, &[current]));
}

// js: fleet-forecast.test.js:156
#[test]
fn the_weekly_rate_is_shaped_by_hour_of_day() {
    let working = |t: f64| {
        let hour = date::utc_fields(t).unwrap().hour;
        if (8..16).contains(&hour) { 0.09 } else { 0.0 }
    };
    let s = series([("account-a", history(72.0).weekly_at(working).build())]);
    let f = forecast(&s, &[account("account-a", 0.7, now() + 5.0 * DAY)]).unwrap();
    assert!(f.all_out_at > now() + 13.0 * HOUR, "out at {}", date::iso_string(f.all_out_at));
    assert!(f.all_out_at < now() + 24.0 * HOUR, "out at {}", date::iso_string(f.all_out_at));
    close(f.rate_per_day, 0.72, 1e-9);
}

// js: fleet-forecast.test.js:169
#[test]
fn the_last_day_sets_the_rate_until_the_series_spans_seven() {
    let rate = |t: f64| if t >= now() - DAY { 0.05 } else { 0.01 };
    let short = rates(&series([("account-a", history(72.0).weekly_at(rate).build())])).unwrap();
    close(short.weekly_per_ms * DAY, 1.2, 1e-9);
    let long = rates(&series([("account-a", history(7.0 * 24.0).weekly_at(rate).build())])).unwrap();
    close(long.weekly_per_ms * DAY, (6.0 * 0.24 + 1.2) / 7.0, 1e-9);
}

// js: fleet-forecast.test.js:178
#[test]
fn a_window_reset_in_the_series_is_not_negative_spend() {
    let mut with_reset = history(72.0).weekly(0.01);
    with_reset.weekly_start = now() - 12.0 * HOUR - WEEKLY_PERIOD_MS;
    let r = rates(&series([("account-a", with_reset.build())])).unwrap();
    close(r.weekly_per_ms * DAY, 0.24, 1e-9);
    let mut noisy = history(72.0).weekly(0.01).build();
    let i = noisy.len() - 2;
    noisy[i].weekly = noisy[i].weekly.map(|w| w + 0.2);
    let n = rates(&series([("account-a", noisy)])).unwrap();
    close(n.weekly_per_ms * DAY, 0.24 + 0.2 - 0.0025, 1e-9);
}

// js: fleet-forecast.test.js:194
#[test]
fn the_five_hour_bucket_can_run_the_fleet_out_first() {
    let spent = |id, reset_in: f64| FleetAccount {
        five_hour: Some(0.5),
        five_hour_reset_at: Some(now() + reset_in),
        ..account(id, 0.1, now() + 5.0 * DAY)
    };
    let accounts = [spent("account-a", 4.0 * HOUR), spent("account-b", 3.0 * HOUR)];
    let f = forecast(&two(0.005, 0.2), &accounts).unwrap();
    near(f.all_out_at, now() + 2.4 * HOUR);
    assert_eq!(f.first_back_at, Some(now() + 3.0 * HOUR));
    assert_eq!(f.bound_by, Bound::FiveHour);
}

// js: fleet-forecast.test.js:211
#[test]
fn the_five_hour_rate_is_the_last_six_hours_flat() {
    let r = rates(&series([("account-a", history(72.0).five_hour(0.3).build())])).unwrap();
    close(r.five_hour_per_ms * HOUR, 0.3, 1e-9);
    assert_eq!(r.weekly_per_ms, 0.0);
}

// js: fleet-forecast.test.js:217
#[test]
fn bound_by_names_the_bucket_that_blocks_most_of_the_fleet() {
    let s = series([("account-a", history(72.0).build())]);
    let spent = |id, reset_in: f64| FleetAccount {
        five_hour: Some(0.99),
        five_hour_reset_at: Some(now() + reset_in),
        ..account(id, 0.2, now() + 50.0 * HOUR)
    };
    let accounts = [
        account("account-a", 0.99, now() + 50.0 * HOUR),
        spent("account-b", 2.0 * HOUR),
        spent("account-c", 3.0 * HOUR),
    ];
    let f = forecast(&s, &accounts).unwrap();
    assert_eq!(f.all_out_at, now());
    assert_eq!(f.bound_by, Bound::FiveHour);
    assert_eq!(f.first_back_at, Some(now() + 2.0 * HOUR));
}

// js: fleet-forecast.test.js:232
#[test]
fn a_time_past_the_horizon_is_never_reported() {
    let s = series([("account-a", history(72.0).weekly(0.0001).build())]);
    let bare = FleetAccount { id: "account-a".into(), weekly: Some(0.9), ..FleetAccount::default() };
    assert_eq!(forecast(&s, &[bare]), None);
    assert_eq!(FORECAST_HORIZON_MS, 14.0 * DAY);
}

// js: fleet-forecast.test.js:270
#[test]
fn a_downtime_gap_does_not_dilute_the_rate() {
    let down = |t: f64| t >= now() - 20.0 * HOUR && t < now() - 10.0 * HOUR;
    let full = history(72.0).weekly_at(move |t| if down(t) { 0.0 } else { 0.01 }).build();
    let gapped = full.into_iter().filter(|s| !(s.t > now() - 20.0 * HOUR && s.t < now() - 10.0 * HOUR)).collect();
    let r = rates(&series([("account-a", gapped)])).expect("enough coverage for an answer");
    close(r.weekly_per_ms * DAY, 0.24, 0.24 * 0.05);
}

// js: fleet-forecast.test.js:281
#[test]
fn old_samples_and_half_an_hour_of_fresh_ones_give_no_answer() {
    let mut samples: Vec<QuotaSample> = history(7.0 * 24.0)
        .weekly(0.05)
        .build()
        .into_iter()
        .filter(|s| s.t >= now() - 7.0 * DAY && s.t <= now() - 5.0 * DAY)
        .collect();
    samples.extend(history(1.0).weekly(0.05).build().into_iter().filter(|s| s.t >= now() - 30.0 * MIN));
    let s = series([("account-a", samples)]);
    assert_eq!(rates(&s), None);
    assert_eq!(forecast(&s, &[account("account-a", 0.5, now() + 5.0 * DAY)]), None);
}

// js: fleet-forecast.test.js:290
#[test]
fn spend_after_a_reset_counts_when_the_sample_at_it_had_the_bucket_cleared() {
    let mut samples = history(72.0).five_hour(0.3).build();
    for s in &mut samples {
        let age = s.t - (s.five_hour_reset_at.unwrap() - FIVE_HOUR_PERIOD_MS);
        if age > 0.0 && age <= 15.0 * MIN {
            (s.five_hour, s.five_hour_reset_at) = (None, None);
        }
    }
    assert!(samples.iter().any(|s| s.five_hour.is_none()), "the fixture has cleared samples");
    let r = rates(&series([("account-a", samples)])).unwrap();
    close(r.five_hour_per_ms * HOUR, 0.3, 1e-9);
}

// js: fleet-forecast.test.js:306
#[test]
fn spend_is_weighed_by_plan() {
    let s = series([("big", history(72.0).weekly(0.01).build()), ("small", history(72.0).build())]);
    let sized = |id, weekly, reset_in: f64, weight| FleetAccount { weight, ..account(id, weekly, now() + reset_in) };
    let mut accounts = [sized("big", 0.98, 6.0 * DAY, Some(20.0)), sized("small", 0.5, 5.0 * DAY, Some(5.0))];
    near(forecast(&s, &accounts).unwrap().all_out_at, now() + 12.0 * HOUR);
    accounts[1].weight = None;
    near(forecast(&s, &accounts).unwrap().all_out_at, now() + 48.0 * HOUR);
}

// js: fleet-forecast.test.js:325
#[test]
fn an_outage_of_three_minutes_is_still_found() {
    let s = series([("a", history(72.0).weekly(0.01).build()), ("b", history(72.0).build())]);
    let accounts = [account("a", 0.98 - 0.01 * 61.0 / 60.0, now() + 5.0 * DAY), account("b", 0.99, now() + 64.0 * MIN)];
    let f = forecast(&s, &accounts).unwrap();
    near(f.all_out_at, now() + 61.0 * MIN);
    assert_eq!(f.first_back_at, Some(now() + 64.0 * MIN));
}

// js: fleet-forecast.test.js:341
#[test]
fn the_timeline_gives_state_changes_and_outages_for_a_week() {
    let s = series([("account-a", history(72.0).weekly(0.01).build())]);
    let accounts = [account("account-a", 0.5, now() + 4.0 * DAY)];
    let tl = timeline(&s, &accounts, 1.0).unwrap();
    assert_eq!((tl.from, tl.to), (now(), now() + WEEKLY_PERIOD_MS));
    let states: Vec<(f64, bool, Option<Bound>)> =
        tl.accounts["account-a"].iter().map(|x| (((x.at - now()) / HOUR).round(), x.usable, x.bucket)).collect();
    assert_eq!(states, [(0.0, true, None), (48.0, false, Some(Bound::Weekly)), (96.0, true, None)]);
    assert_eq!(tl.outages.len(), 1);
    near(tl.outages[0].from, now() + 48.0 * HOUR);
    assert_eq!(tl.outages[0].to, Some(now() + 4.0 * DAY));
    let busier = timeline(&s, &accounts, BUSIER_LOAD_FACTOR).unwrap();
    near(busier.outages[0].from, now() + 48.0 * HOUR / 1.25);
    let stuck = timeline(&s, &[account("account-a", 0.99, now() + 6.0 * DAY)], 1.0).unwrap();
    assert_eq!(stuck.outages, [Outage { from: now(), to: Some(now() + 6.0 * DAY) }]);
    let bare = FleetAccount { id: "account-a".into(), weekly: Some(0.99), ..FleetAccount::default() };
    assert_eq!(timeline(&s, &[bare], 1.0).unwrap().outages, [Outage { from: now(), to: None }]);
}

// js: fleet-forecast.test.js:370
#[test]
fn the_timeline_answers_when_nothing_runs_out() {
    let idle = series([("account-a", history(72.0).build())]);
    let tl = timeline(&idle, &[account("account-a", 0.5, now() + 5.0 * DAY)], 1.0).unwrap();
    assert!(tl.outages.is_empty());
    assert_eq!(tl.accounts["account-a"], [AccountState { at: now(), usable: true, bucket: None }]);
    let short = series([("account-a", history(47.0).weekly(0.05).build())]);
    let bare = FleetAccount { id: "account-a".into(), weekly: Some(0.5), ..FleetAccount::default() };
    assert_eq!(timeline(&short, &[bare], 1.0), None);
}

// js: fleet-forecast.test.js:380
#[test]
fn a_20x_and_a_5x_account_fill_together() {
    let s = series([("big", history(72.0).weekly(0.01).build()), ("small", history(72.0).build())]);
    let sized = |id, weight| FleetAccount { weight: Some(weight), ..account(id, 0.5, now() + 6.0 * DAY) };
    let tl = timeline(&s, &[sized("big", 20.0), sized("small", 5.0)], 1.0).unwrap();
    for id in ["big", "small"] {
        let [_, out, back] = tl.accounts[id][..] else { panic!("{id}: {:?}", tl.accounts[id]) };
        near(out.at, now() + 60.0 * HOUR);
        assert!(!out.usable);
        assert_eq!(back.at, now() + 6.0 * DAY);
    }
    near(tl.outages[0].from, now() + 60.0 * HOUR);
    assert_eq!(tl.outages[0].to, Some(now() + 6.0 * DAY));
}
