use serde_json::json;

use super::*;
use crate::js::stringify;

#[test]
fn only_a_billing_refusal_counts() {
    let error = |kind: &str, message: &str| {
        is_billing_error(stringify(&json!({"type": "error", "error": {"type": kind, "message": message}})).as_bytes())
    };
    assert!(error("billing_error", "Billing is unavailable."));
    assert!(error("invalid_request_error", &format!("{LOW_CREDIT} Please go to Plans & Billing.")));
    assert!(!error("invalid_request_error", "messages: field required"));
    assert!(!error("overloaded_error", LOW_CREDIT));
    for body in ["", "not JSON", "null", r#"{"error":{"type":"billing_error"}}"#] {
        assert!(!is_billing_error(body.as_bytes()), "{body}");
    }
}
