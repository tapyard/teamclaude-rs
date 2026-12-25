use serde_json::json;

use super::*;

/// A snapshot every rule passes but the last: out of band with somewhere to go.
fn snap() -> AdviceSnapshot {
    AdviceSnapshot {
        now: 1000.0,
        enabled: true,
        max_context_tokens: 150_000.0,
        expiry_on: true,
        account: Some("a".into()),
        via: Some(Via::Affinity),
        context: Some(20_000.0),
        current_available: true,
        router_moves: false,
        in_band: false,
        destination: Some("b".into()),
        cooldown_until: None,
    }
}

fn recommend(reread: Option<f64>, reason: AdviceReason) -> AdviceDecision {
    AdviceDecision { recommendation: Some(Recommendation { to: "b".into(), reread }), reason }
}

fn reason(s: AdviceSnapshot) -> AdviceReason {
    decide_advice(&s).reason
}

// js: session-advice.test.js:123
#[test]
fn out_of_band_with_a_destination_recommends_it() {
    assert_eq!(decide_advice(&snap()), recommend(Some(20_000.0), AdviceReason::OutOfBand));
}

// js: session-advice.test.js:127
#[test]
fn five_snapshots_that_recommend_nothing() {
    use AdviceReason as R;
    for (snapshot, expected) in [
        (AdviceSnapshot { enabled: false, ..snap() }, R::Disabled),
        (AdviceSnapshot { account: None, via: None, ..snap() }, R::UnknownSession),
        (AdviceSnapshot { expiry_on: false, ..snap() }, R::ExpiryRoutingOff),
        (AdviceSnapshot { destination: None, ..snap() }, R::NoDestination),
        (
            AdviceSnapshot { via: Some(Via::Manual), current_available: false, destination: None, ..snap() },
            R::PinnedUnavailable,
        ),
    ] {
        assert_eq!(decide_advice(&snapshot), AdviceDecision { recommendation: None, reason: expected });
    }
}

// js: session-advice.test.js:140
#[test]
fn rules_five_to_nine_each_hold_the_advice() {
    use AdviceReason as R;
    assert_eq!(reason(AdviceSnapshot { cooldown_until: Some(1001.0), ..snap() }), R::Cooldown);
    assert_eq!(reason(AdviceSnapshot { cooldown_until: Some(1000.0), ..snap() }), R::OutOfBand);
    assert_eq!(reason(AdviceSnapshot { context: Some(150_001.0), ..snap() }), R::ContextOverCeiling);
    assert_eq!(reason(AdviceSnapshot { context: Some(150_000.0), ..snap() }), R::OutOfBand);
    assert_eq!(reason(AdviceSnapshot { current_available: false, ..snap() }), R::CurrentUnavailable);
    let both = AdviceSnapshot { current_available: false, router_moves: true, ..snap() };
    assert_eq!(reason(both), R::CurrentUnavailable);
    assert_eq!(reason(AdviceSnapshot { router_moves: true, ..snap() }), R::RouterMoves);
    assert_eq!(reason(AdviceSnapshot { router_moves: true, in_band: true, ..snap() }), R::RouterMoves);
    assert_eq!(reason(AdviceSnapshot { in_band: true, ..snap() }), R::InBand);
}

// js: session-advice.test.js:152
#[test]
fn an_unusable_manual_pin_is_advised_ahead_of_expiry_cooldown_and_ceiling() {
    let pinned = AdviceSnapshot {
        via: Some(Via::Manual),
        current_available: false,
        in_band: true,
        expiry_on: false,
        cooldown_until: Some(9999.0),
        context: Some(900_000.0),
        ..snap()
    };
    assert_eq!(decide_advice(&pinned), recommend(Some(900_000.0), AdviceReason::PinnedUnavailable));
    let unknown = AdviceSnapshot { context: None, ..pinned.clone() };
    assert_eq!(decide_advice(&unknown), recommend(None, AdviceReason::PinnedUnavailable));
    assert_eq!(reason(AdviceSnapshot { enabled: false, ..pinned }), AdviceReason::Disabled, "off is off");
}

// js: session-advice.test.js:161
#[test]
fn only_a_literal_true_turns_a_switch_on_and_numbers_must_be_positive() {
    assert_eq!(normalize_session_advice(&Value::Null), SESSION_ADVICE_DEFAULTS);
    // Infinity is `null` in a config file.
    let odd = json!({"enabled": "true", "ask": 1, "maxContextTokens": -5, "cooldownMinutes": null});
    assert_eq!(normalize_session_advice(&odd), SESSION_ADVICE_DEFAULTS);
    let set = json!({"enabled": true, "ask": true, "maxContextTokens": 9, "cooldownMinutes": 0.5});
    assert_eq!(
        normalize_session_advice(&set),
        SessionAdviceConfig { enabled: true, ask: true, max_context_tokens: 9.0, cooldown_minutes: 0.5 }
    );
}
