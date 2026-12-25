use super::*;

const H: f64 = 3_600_000.0;
const NOW: f64 = 1_800_000_000_000.0;

/// `hours` is how far out the governing window resets; `used` the fraction already spent.
fn acct(index: i64, used: impl Into<Option<f64>>, hours: impl Into<Option<f64>>, priority: f64) -> BandAccount {
    BandAccount {
        index,
        priority,
        utilization: used.into(),
        reset_at: hours.into().map(|h: f64| NOW + h * H),
        limit: None,
    }
}

fn snap_with(accounts: Vec<BandAccount>, tolerance: f64, enabled: bool) -> BandSnapshot {
    BandSnapshot { now: NOW, enabled, tolerance, accounts }
}

fn snap(accounts: Vec<BandAccount>) -> BandSnapshot {
    snap_with(accounts, 1.5, true)
}

fn near(actual: f64, expected: f64) {
    assert!((actual - expected).abs() <= expected.abs() * 1e-12, "{actual} is not {expected}");
}

/// Pressures: the maximum, 1.2x behind it, 10x behind it.
const TOP_PRESSURE: f64 = 1.0 / (10.0 * 3600.0);

fn three() -> Vec<BandAccount> {
    vec![acct(0, 0.0, 10.0, 0.0), acct(1, 0.5, 6.0, 0.0), acct(2, 0.9, 10.0, 0.0)]
}

fn known(p: Pressure) -> f64 {
    match p {
        Pressure::Known { value } => value,
        Pressure::Absent { .. } => panic!("not known: {p:?}"),
    }
}

fn absent(reason: AbsentReason, lower_bound: Option<f64>) -> Pressure {
    Pressure::Absent { reason, lower_bound }
}

fn banded(snapshot: &BandSnapshot) -> (Vec<i64>, f64) {
    match decide_band(snapshot) {
        BandDecision::Banded { keep, floor } => (keep, floor),
        other => panic!("not banded: {other:?}"),
    }
}

// js: band-decision.test.js:30
#[test]
fn pressure_is_headroom_per_second_in_the_governing_window() {
    assert_eq!(pressure_of(&acct(0, 0.25, 5.0, 0.0), NOW), Pressure::Known { value: 0.75 / (5.0 * 3600.0) });
}

// js: band-decision.test.js:34
#[test]
fn pressure_prefers_ample_quota_over_a_soon_reset() {
    let drained = known(pressure_of(&acct(0, 0.95, 2.0, 0.0), NOW));
    let ample = known(pressure_of(&acct(1, 0.05, 10.0, 0.0), NOW));
    assert!(ample > drained, "ample {ample} should out-pressure drained {drained}");
}

// js: band-decision.test.js:45
#[test]
fn an_unreported_utilization_or_window_is_absent_and_says_which() {
    assert_eq!(pressure_of(&acct(0, None, 10.0, 0.0), NOW), absent(AbsentReason::NoUtilization, None));
    assert_eq!(
        pressure_of(&acct(0, 0.5, None, 0.0), NOW),
        absent(AbsentReason::NoReset, Some(0.5 / (7.0 * 24.0 * 3600.0)))
    );
}

// js: band-decision.test.js:51
#[test]
fn a_known_utilization_with_no_clock_carries_the_least_it_can_be_worth() {
    let bound = |u: f64| match pressure_of(&acct(0, u, None, 0.0), NOW) {
        Pressure::Absent { lower_bound: Some(bound), .. } => bound,
        other => panic!("no bound: {other:?}"),
    };
    near(bound(0.05), 0.95 / (7.0 * 24.0 * 3600.0));
    near(bound(0.95), 0.05 / (7.0 * 24.0 * 3600.0));
    assert!(bound(0.05) > bound(0.95), "the bound must order by headroom");
    assert_eq!(bound(1.4), 0.0);
    for p in [pressure_of(&acct(0, None, 10.0, 0.0), NOW), pressure_of(&acct(0, f64::NAN, None, 0.0), NOW)] {
        assert!(matches!(p, Pressure::Absent { lower_bound: None, .. }), "{p:?}");
    }
}

// js: band-decision.test.js:62
#[test]
fn a_malformed_utilization_is_absent_never_clamped_into_a_perfect_score() {
    for used in [f64::NAN, f64::INFINITY] {
        assert_eq!(pressure_of(&acct(0, used, 10.0, 0.0), NOW), absent(AbsentReason::UtilizationNotFinite, None));
    }
}

// js: band-decision.test.js:67
#[test]
fn a_passed_reset_is_a_known_pressure_of_zero() {
    assert_eq!(pressure_of(&acct(0, 0.2, -1.0, 0.0), NOW), Pressure::Known { value: 0.0 });
    assert_eq!(pressure_of(&acct(0, 0.2, 0.0, 0.0), NOW), Pressure::Known { value: 0.0 });
}

// js: band-decision.test.js:73
#[test]
fn utilization_above_one_clamps_to_zero_headroom() {
    assert_eq!(pressure_of(&acct(0, 1.4, 10.0, 0.0), NOW), Pressure::Known { value: 0.0 });
}

// js: band-decision.test.js:77
#[test]
fn pressure_rank_sorts_higher_pressure_first_and_discovery_at_the_front() {
    let rank = |value| pressure_rank(&Pressure::Known { value });
    assert!(rank(9.0) < rank(1.0));
    for reason in [AbsentReason::NoUtilization, AbsentReason::UtilizationNotFinite, AbsentReason::ExpiryRoutingOff] {
        assert_eq!(pressure_rank(&absent(reason, None)), f64::NEG_INFINITY, "{reason:?}");
    }
    assert!(pressure_rank(&pressure_of(&acct(0, None, None, 0.0), NOW)) < rank(f64::MAX));
}

// js: band-decision.test.js:86
#[test]
fn a_clockless_account_does_not_outrank_a_measured_one_it_is_worse_than() {
    let spent_no_clock = pressure_of(&acct(0, 0.95, None, 0.0), NOW);
    let ample_expiring = pressure_of(&acct(1, 0.05, 1.0, 0.0), NOW);
    assert!(pressure_rank(&ample_expiring) < pressure_rank(&spent_no_clock));
}

// js: band-decision.test.js:96
#[test]
fn a_clockless_account_still_outranks_a_measured_one_it_is_better_than() {
    let ample_no_clock = pressure_of(&acct(0, 0.05, None, 0.0), NOW);
    let spent_far_out = pressure_of(&acct(1, 0.95, 24.0 * 7.0, 0.0), NOW);
    assert!(pressure_rank(&ample_no_clock) < pressure_rank(&spent_far_out));
}

// js: band-decision.test.js:105
#[test]
fn the_band_keeps_accounts_within_the_tolerance_ratio_of_the_best() {
    let (keep, floor) = banded(&snap(three()));
    assert_eq!(keep, [0, 1]);
    assert_eq!(floor, TOP_PRESSURE / 1.5);
}

// js: band-decision.test.js:113
#[test]
fn a_wider_tolerance_admits_the_account_a_narrow_one_bands_out() {
    assert_eq!(banded(&snap_with(three(), 12.0, true)).0, [0, 1, 2]);
    assert_eq!(banded(&snap_with(three(), 1.0, true)).0, [0]);
}

// js: band-decision.test.js:120
#[test]
fn an_account_with_no_comparable_pressure_stays_in_the_band() {
    let accounts = vec![acct(0, 0.0, 10.0, 0.0), acct(1, 0.9, 10.0, 0.0), acct(2, None, None, 0.0)];
    assert_eq!(banded(&snap_with(accounts, 1.0, true)).0, [0, 2]);
}

// js: band-decision.test.js:126
#[test]
fn a_known_but_clockless_account_is_admitted_too() {
    let (keep, floor) = banded(&snap_with(vec![acct(0, 0.0, 10.0, 0.0), acct(1, 0.95, None, 0.0)], 1.0, true));
    assert_eq!(keep, [0, 1]);
    assert_eq!(floor, TOP_PRESSURE);
}

// js: band-decision.test.js:136
#[test]
fn the_band_never_empties_a_non_empty_tier() {
    for tolerance in [1.0, 0.5, 0.0, -3.0, f64::NAN, f64::INFINITY] {
        let accounts = vec![acct(0, 0.0, 10.0, 0.0), acct(1, 0.9, 10.0, 0.0)];
        let (keep, _) = banded(&snap_with(accounts, tolerance, true));
        assert!(keep.contains(&0), "tolerance {tolerance} banded out the maximum");
    }
}

// js: band-decision.test.js:144
#[test]
fn only_the_top_priority_tier_is_banded() {
    let accounts = vec![acct(0, 0.0, 10.0, 0.0), acct(1, 0.9, 10.0, 0.0), acct(2, 0.0, 1.0, 1.0)];
    assert_eq!(banded(&snap(accounts)).0, [0, 2]);
}

// js: band-decision.test.js:155
#[test]
fn passthrough_names_its_reason() {
    let passthrough = |reason| BandDecision::Passthrough { reason };
    let two = vec![acct(0, 0.0, 10.0, 0.0), acct(1, 0.9, 10.0, 0.0)];
    assert_eq!(decide_band(&snap_with(two, 1.5, false)), passthrough(PassthroughReason::Disabled));
    assert_eq!(decide_band(&snap(vec![acct(0, 0.0, 10.0, 0.0)])), passthrough(PassthroughReason::SingleCandidate));
    assert_eq!(
        decide_band(&snap(vec![acct(0, None, None, 0.0), acct(1, 0.5, None, 0.0)])),
        passthrough(PassthroughReason::NoKnownPressure)
    );
}

// js: band-decision.test.js:164
#[test]
fn the_decision_is_a_pure_function_of_its_snapshot() {
    let s = snap(three());
    let first = decide_band(&s);
    assert_eq!(decide_band(&s), first);
    assert_eq!(decide_band(&snap(three())), first);
}
