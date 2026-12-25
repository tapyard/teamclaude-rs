use serde_json::{Value, json};

use super::*;
use crate::support::TempDir;

const MIN: f64 = 60_000.0;
const HOUR: f64 = 60.0 * MIN;
const NOW: f64 = 1_800_000_000_000.0;

fn reading() -> QuotaReading {
    QuotaReading {
        weekly: Some(0.5),
        weekly_reset_at: Some(NOW + 50.0 * HOUR),
        five_hour: Some(0.2),
        five_hour_reset_at: Some(NOW + 2.0 * HOUR),
    }
}

fn times(series: &QuotaSeries, id: &str) -> Vec<f64> {
    series.samples(id).iter().map(|s| s.t).collect()
}

// js: quota-series.test.js:28
#[test]
fn one_sample_per_account_per_interval() {
    let mut s = QuotaSeries::new();
    assert!(s.record("account-a", reading(), NOW));
    assert!(!s.record("account-a", reading(), NOW + SAMPLE_INTERVAL_MS - 1.0));
    assert!(s.record("account-b", reading(), NOW + 1.0), "the interval is per account");
    assert!(s.record("account-a", reading(), NOW + SAMPLE_INTERVAL_MS));
    assert_eq!(s.samples("account-a").len(), 2);
    let QuotaReading { weekly, weekly_reset_at, five_hour, five_hour_reset_at } = reading();
    assert_eq!(
        s.samples("account-a")[0],
        QuotaSample { t: NOW, weekly, weekly_reset_at, five_hour, five_hour_reset_at }
    );
}

// js: quota-series.test.js:38
#[test]
fn a_missing_reading_is_stored_as_null() {
    let mut s = QuotaSeries::new();
    let partial = QuotaReading { weekly: Some(0.4), five_hour: Some(f64::NAN), ..QuotaReading::default() };
    s.record("account-a", partial, NOW);
    assert_eq!(s.samples("account-a")[0], QuotaSample { t: NOW, weekly: Some(0.4), ..QuotaSample::default() });
}

// js: quota-series.test.js:44
#[test]
fn prune_drops_samples_older_than_seven_days() {
    let mut s = QuotaSeries::new();
    s.record("account-a", reading(), NOW - SERIES_MAX_AGE_MS - SAMPLE_INTERVAL_MS);
    s.record("account-a", reading(), NOW - SERIES_MAX_AGE_MS);
    s.record("account-a", reading(), NOW);
    assert!(s.prune(["account-a"], NOW));
    assert_eq!(times(&s, "account-a"), [NOW - SERIES_MAX_AGE_MS, NOW]);
    assert!(!s.prune(["account-a"], NOW), "nothing left to drop");
}

// js: quota-series.test.js:54
#[test]
fn prune_drops_the_history_of_an_account_that_is_gone() {
    let mut s = QuotaSeries::new();
    s.record("account-a", reading(), NOW);
    s.record("account-b", reading(), NOW);
    s.prune(["account-b"], NOW);
    assert_eq!(s.all().keys().collect::<Vec<_>>(), ["account-b"]);
}

// js: quota-series.test.js:62
#[test]
fn a_clock_that_went_back_does_not_block_sampling() {
    let mut s = QuotaSeries::new();
    s.record("account-a", reading(), NOW + 10.0 * HOUR);
    assert!(s.record("account-a", reading(), NOW));
    s.prune(["account-a"], NOW);
    assert_eq!(times(&s, "account-a"), [NOW]);
}

// js: quota-series.test.js:70
#[test]
fn the_per_account_cap_holds_whatever_the_timestamps_say() {
    let rows: Vec<Value> =
        (0..SERIES_MAX_SAMPLES + 300).map(|i| json!([NOW - i as f64 * MIN, 0.1, null, null, null])).collect();
    let mut s = QuotaSeries::from_json(&json!({"version": 1, "accounts": {"account-a": rows}}));
    assert_eq!(s.samples("account-a").len(), SERIES_MAX_SAMPLES);
    assert_eq!(s.samples("account-a").last().unwrap().t, NOW, "the newest are kept");
    s.record("account-a", reading(), NOW + SAMPLE_INTERVAL_MS);
    assert_eq!(s.samples("account-a").len(), SERIES_MAX_SAMPLES);
    assert_eq!(s.samples("account-a").last().unwrap().t, NOW + SAMPLE_INTERVAL_MS);
}

fn round_trip(series: &QuotaSeries) -> QuotaSeries {
    QuotaSeries::from_json(&js::parse(&js::stringify(&series.to_json())).unwrap())
}

// js: quota-series.test.js:84
#[test]
fn a_round_trip_keeps_every_sample() {
    let mut s = QuotaSeries::new();
    s.record("account-a", reading(), NOW);
    let second = QuotaReading { weekly: Some(0.6), ..QuotaReading::default() };
    s.record("account-a", second, NOW + SAMPLE_INTERVAL_MS);
    assert_eq!(round_trip(&s).all(), s.all());
}

// js: quota-series.test.js:92
#[test]
fn anything_not_shaped_like_a_series_reads_as_empty() {
    for bad in [
        Value::Null,
        json!("x"),
        json!(42),
        json!([]),
        json!({}),
        json!({"version": 2, "accounts": {"account-a": [[NOW, 0.1, null, null, null]]}}),
        json!({"version": 1, "accounts": "x"}),
    ] {
        assert!(QuotaSeries::from_json(&bad).all().is_empty(), "{bad}");
    }
    let rows =
        json!([[NOW, 0.1, null, null, null], ["x"], [null, 0.2, 1, 2, 3], "row", [NOW + 1.0, "x", null, null, null]]);
    let s = QuotaSeries::from_json(&json!({"version": 1, "accounts": {"account-a": rows}}));
    assert_eq!(
        s.samples("account-a"),
        [
            QuotaSample { t: NOW, weekly: Some(0.1), ..QuotaSample::default() },
            QuotaSample { t: NOW + 1.0, ..QuotaSample::default() },
        ]
    );
}

// js: quota-series.test.js:103
#[test]
fn every_change_bumps_the_revision_and_only_a_change() {
    let mut s = QuotaSeries::new();
    let r0 = s.revision;
    s.record("account-a", reading(), NOW);
    assert!(s.revision > r0);
    let r1 = s.revision;
    s.record("account-a", reading(), NOW + 1.0);
    s.prune(["account-a"], NOW + 1.0);
    assert_eq!(s.revision, r1);
}

// js: quota-series.test.js:116
#[tokio::test(flavor = "local")]
async fn a_missing_file_and_a_corrupt_one_are_empty_history() {
    let dir = TempDir::new();
    assert!(load_quota_series(&dir.join("absent.json")).await.all().is_empty());
    let corrupt = dir.write("corrupt.json", "{\"version\":1,\"accounts\":{\"account-a\":[[1,");
    assert!(load_quota_series(&corrupt).await.all().is_empty());
}

// js: quota-series.test.js:128
#[tokio::test(flavor = "local")]
async fn saved_atomically_and_compact_and_loaded_back() {
    let dir = TempDir::new();
    let path = dir.join("teamclaude.quota-series.json");
    let mut s = QuotaSeries::new();
    s.record("account-a", reading(), NOW);
    save_quota_series(&path, &s).await.unwrap();
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["teamclaude.quota-series.json"], "no temp file left behind");
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.trim().lines().count(), 1, "one line, not one number per line");
    assert_eq!(
        text,
        "{\"version\":1,\"accounts\":{\"account-a\":[[1800000000000,0.5,1800180000000,0.2,1800007200000]]}}\n"
    );
    assert_eq!(load_quota_series(&path).await.all(), s.all());
}

// js: quota-series.test.js:237
#[test]
fn an_account_id_of_proto_is_an_ordinary_id() {
    let mut s = QuotaSeries::new();
    s.record("__proto__", reading(), NOW);
    assert_eq!(s.all().get("__proto__").map(Vec::len), Some(1));
    let copy = round_trip(&s);
    assert_eq!(copy.samples("__proto__").len(), 1);
    assert!(copy.all().contains_key("__proto__"));
}
