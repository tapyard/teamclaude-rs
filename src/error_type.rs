//! What an activity line says about a non-2xx answer: the upstream's error type and nothing else from its body
//! (`src/error-type.js`). An error body can quote the request, and the activity log is shared.

use crate::js;

const MAX_LENGTH: usize = 32;

fn is_identifier(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `error.details.error_code` of an upstream error body, else its `error.type`; `None` when neither is a plain
/// identifier.
pub fn upstream_error_type(body: &[u8]) -> Option<String> {
    let parsed = js::parse_bytes(body).ok()?;
    let error = &parsed["error"];
    [&error["details"]["error_code"], &error["type"]]
        .into_iter()
        .filter_map(|v| v.as_str())
        .find(|s| is_identifier(s))
        .map(|s| s.chars().take(MAX_LENGTH).collect())
}

/// The status as an activity line shows it: `404 thread_not_found`, or just `200`.
pub fn status_label(status: impl std::fmt::Display, error_type: Option<&str>) -> String {
    match error_type {
        Some(t) if !t.is_empty() => format!("{status} {t}"),
        _ => status.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn of(v: &Value) -> Option<String> {
        upstream_error_type(js::stringify(v).as_bytes())
    }

    // js: activity-error-type.test.js:14
    #[test]
    fn the_type_comes_from_error_code_then_error_type() {
        let threads = json!({"type": "error", "error": {"type": "not_found_error", "message": "No thread state",
            "details": {"error_code": "thread_not_found"}}});
        assert_eq!(of(&threads).as_deref(), Some("thread_not_found"));
        let rate = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "x"}});
        assert_eq!(of(&rate).as_deref(), Some("rate_limit_error"));
        let overloaded = json!({"type": "error", "error": {"type": "overloaded_error"}});
        assert_eq!(of(&overloaded).as_deref(), Some("overloaded_error"));
        let number = json!({"error": {"type": "invalid_request_error", "details": {"error_code": 5}}});
        assert_eq!(of(&number).as_deref(), Some("invalid_request_error"), "a non-string code is skipped");
    }

    // js: activity-error-type.test.js:21
    #[test]
    fn no_type_no_label() {
        assert_eq!(upstream_error_type(b""), None);
        assert_eq!(upstream_error_type(b"<html>502 Bad Gateway</html>"), None);
        for v in [json!({"detail": "a bare Codex detail"}), json!({"error": "text"}), json!([])] {
            assert_eq!(of(&v), None, "{v}");
        }
    }

    // js: activity-error-type.test.js:30
    #[test]
    fn only_a_short_identifier_gets_through() {
        for v in [
            json!({"error": {"type": "Please summarise my private notes"}}),
            json!({"error": {"type": "bad\nTHREAD", "details": {"error_code": "x y"}}}),
            json!({"error": {"type": "\u{1b}[2Jerror"}}),
            json!({"error": {"type": ""}}),
        ] {
            assert_eq!(of(&v), None, "{v}");
        }
        assert_eq!(of(&json!({"error": {"type": "a".repeat(100)}})), Some("a".repeat(32)));
    }

    // js: activity-error-type.test.js:38
    #[test]
    fn the_status_label_adds_the_type_only_when_there_is_one() {
        assert_eq!(status_label(404, Some("thread_not_found")), "404 thread_not_found");
        assert_eq!(status_label(200, None), "200");
        assert_eq!(status_label(404, None), "404");
    }
}
