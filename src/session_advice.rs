//! Session move advice (`src/session-advice.js`), as pure functions. The server only advises: moving a session is
//! the operator's session pin.

use serde_json::{Value, json};

use crate::js;

/// The resolved `sessionAdvice` config block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SessionAdviceConfig {
    pub enabled: bool,
    pub max_context_tokens: f64,
    pub cooldown_minutes: f64,
    pub ask: bool,
}

pub const SESSION_ADVICE_DEFAULTS: SessionAdviceConfig =
    SessionAdviceConfig { enabled: false, max_context_tokens: 150_000.0, cooldown_minutes: 60.0, ask: false };

impl Default for SessionAdviceConfig {
    fn default() -> Self {
        SESSION_ADVICE_DEFAULTS
    }
}

/// Only a literal `true` turns a switch on, so a hand-edited `"false"` reads as off.
pub fn normalize_session_advice(cfg: &Value) -> SessionAdviceConfig {
    let positive = |v: &Value, fallback: f64| v.as_f64().filter(|x| x.is_finite() && *x > 0.0).unwrap_or(fallback);
    SessionAdviceConfig {
        enabled: cfg["enabled"] == true,
        max_context_tokens: positive(&cfg["maxContextTokens"], SESSION_ADVICE_DEFAULTS.max_context_tokens),
        cooldown_minutes: positive(&cfg["cooldownMinutes"], SESSION_ADVICE_DEFAULTS.cooldown_minutes),
        ask: cfg["ask"] == true,
    }
}

/// How the shown account is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Manual,
    Affinity,
}

/// One session as the decision sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdviceSnapshot {
    pub now: f64,
    pub enabled: bool,
    pub max_context_tokens: f64,
    pub expiry_on: bool,
    /// The shown account's name; `None` when the session is unknown.
    pub account: Option<String>,
    pub via: Option<Via>,
    /// The cost conversation's last context; `None` when only a manual pin is known.
    pub context: Option<f64>,
    /// Whether its requests are served there (for a manual pin: forwarded).
    pub current_available: bool,
    /// Whether the router's reclaim window moves it on its next request.
    pub router_moves: bool,
    pub in_band: bool,
    /// The account a move would go to.
    pub destination: Option<String>,
    pub cooldown_until: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdviceReason {
    Disabled,
    UnknownSession,
    PinnedUnavailable,
    ExpiryRoutingOff,
    Cooldown,
    ContextOverCeiling,
    CurrentUnavailable,
    RouterMoves,
    InBand,
    OutOfBand,
    NoDestination,
}

impl AdviceReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::UnknownSession => "unknown-session",
            Self::PinnedUnavailable => "pinned-unavailable",
            Self::ExpiryRoutingOff => "expiry-routing-off",
            Self::Cooldown => "cooldown",
            Self::ContextOverCeiling => "context-over-ceiling",
            Self::CurrentUnavailable => "current-unavailable",
            Self::RouterMoves => "router-moves",
            Self::InBand => "in-band",
            Self::OutOfBand => "out-of-band",
            Self::NoDestination => "no-destination",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Recommendation {
    pub to: String,
    pub reread: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AdviceDecision {
    pub recommendation: Option<Recommendation>,
    pub reason: AdviceReason,
}

impl AdviceDecision {
    pub fn to_json(&self) -> Value {
        let recommendation = self
            .recommendation
            .as_ref()
            .map(|r| json!({"to": r.to, "reread": r.reread.map_or(Value::Null, js::value::number)}));
        json!({"recommendation": recommendation, "reason": self.reason.as_str()})
    }
}

/// Whether to suggest moving the session, and why. A refused manual pin is checked before cooldown, ceiling and
/// expiry routing: it never fails over, so every request is already failing and a move is the only way out.
pub fn decide_advice(s: &AdviceSnapshot) -> AdviceDecision {
    use AdviceReason as R;
    let moved = || {
        s.destination.as_ref().filter(|d| !d.is_empty()).map(|to| Recommendation { to: to.clone(), reread: s.context })
    };
    let hold = |reason| AdviceDecision { recommendation: None, reason };
    if !s.enabled {
        return hold(R::Disabled);
    }
    if s.account.is_none() {
        return hold(R::UnknownSession);
    }
    if s.via == Some(Via::Manual) && !s.current_available {
        return AdviceDecision { recommendation: moved(), reason: R::PinnedUnavailable };
    }
    if !s.expiry_on {
        return hold(R::ExpiryRoutingOff);
    }
    if s.cooldown_until.is_some_and(|until| s.now < until) {
        return hold(R::Cooldown);
    }
    if s.context.is_some_and(|context| context > s.max_context_tokens) {
        return hold(R::ContextOverCeiling);
    }
    if !s.current_available {
        return hold(R::CurrentUnavailable);
    }
    if s.router_moves {
        return hold(R::RouterMoves);
    }
    if s.in_band {
        return hold(R::InBand);
    }
    match moved() {
        Some(to) => AdviceDecision { recommendation: Some(to), reason: R::OutOfBand },
        None => hold(R::NoDestination),
    }
}

#[cfg(test)]
#[path = "session_advice_tests.rs"]
mod tests;
