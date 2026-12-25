//! Upstream refusals that are about the account, not the request (`src/account-refusal.js`).
//!
//! Anthropic names them in `error.details.error_code`: an identity check the owner has to pass, a hold, a disabled
//! organization, an organization that does not admit this endpoint or address. Every request on the account gets the
//! same answer, so it leaves rotation and status shows upstream's own words. `oauth_not_allowed_for_organization` is
//! not here: it has a cooldown of its own.

use serde_json::Value;

use crate::account_manager::{Account, AccountStatus};
use crate::js;
use crate::js::string::is_space;
use crate::safe_text::{safe_line, sanitize_text};
use crate::transport::parse_url;

/// The `error_code` values that refuse the account itself.
pub const ACCOUNT_REFUSAL_CODES: [&str; 6] = [
    "verification_required",
    "account_on_hold",
    "organization_on_hold",
    "organization_disabled",
    "restricted_regime_endpoint",
    "ip_not_in_allowed_range",
];

fn refusal_code(code: &str) -> Option<&'static str> {
    ACCOUNT_REFUSAL_CODES.into_iter().find(|known| *known == code)
}

/// Whether the account is out of rotation over one of these refusals.
pub fn is_refused(account: &Account) -> bool {
    account.status == AccountStatus::Error
        && account.error_reason.as_ref().is_some_and(|reason| refusal_code(&reason.code).is_some())
}

/// `is_refused` for an account's row in a status answer.
pub fn is_refused_row(row: &Value) -> bool {
    row["status"] == "error" && row["errorReason"]["code"].as_str().and_then(refusal_code).is_some()
}

/// Older answers carried no code, only a 400 that starts with one of these.
const LEGACY_MESSAGES: [(&str, &str); 2] = [
    ("This organization has been disabled", "organization_disabled"),
    ("Identity verification is required", "verification_required"),
];

fn legacy_code(message: &str) -> Option<&'static str> {
    LEGACY_MESSAGES.into_iter().find_map(|(start, code)| {
        let (head, rest) = message.split_at_checked(start.len())?;
        let word_ends = !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        (head.eq_ignore_ascii_case(start) && word_ends).then_some(code)
    })
}

const LINK_HOSTS: [&str; 3] = ["claude.ai", "platform.claude.com", "portal.anthropic.com"];
const LINK_DOMAINS: [&str; 2] = ["claude.ai", "anthropic.com"];
const LINK_MAX: usize = 2048;

/// `candidate` as a link to show the operator as upstream's: plain https on one of Anthropic's hosts, without port,
/// credentials or fragment, and not too long.
pub fn anthropic_link(candidate: &str) -> Option<String> {
    let url = parse_url(candidate).ok()?;
    let host = url.host_str()?;
    let under = |domain: &str| host.strip_suffix(domain).is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
    let anthropic = LINK_HOSTS.contains(&host) || LINK_DOMAINS.into_iter().any(under);
    let plain = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none_or(str::is_empty)
        && url.port().is_none()
        && url.fragment().is_none_or(str::is_empty);
    (anthropic && plain && url.as_str().len() <= LINK_MAX).then(|| url.into())
}

/// The first Anthropic link in a message.
fn message_link(message: &str) -> Option<String> {
    let mut rest = message;
    while let Some(at) = rest.find("https://") {
        let from = &rest[at..];
        let end = from.find(|c| is_space(c) || matches!(c, '"' | '\'' | '<' | '>')).unwrap_or(from.len());
        let text = from[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
        if let Some(link) = anthropic_link(text) {
            return Some(link);
        }
        rest = &from[end.max(1)..];
    }
    None
}

/// An account-level refusal, in upstream's words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountRefusal {
    pub code: String,
    pub message: String,
    pub link: Option<String>,
}

/// The account-level refusal in an upstream 400 or 403 body, `None` when the answer is about the request.
pub fn account_refusal(status: u16, body: Option<&[u8]>) -> Option<AccountRefusal> {
    if !matches!(status, 400 | 403) {
        return None;
    }
    let parsed = js::parse_bytes(body?).ok()?;
    let error = &parsed["error"];
    let message = js::trim(error["message"].as_str().unwrap_or(""));
    let structured = &error["details"]["error_code"];
    let code = match structured.as_str().and_then(refusal_code) {
        Some(code) => code,
        None if status == 400 && structured.is_null() => legacy_code(message)?,
        None => return None,
    };
    let shown = sanitize_text(message);
    Some(AccountRefusal {
        code: code.into(),
        message: if shown.is_empty() { code.into() } else { shown },
        link: message_link(message),
    })
}

const CREDITS_REQUIRED_MESSAGE: &str = "Usage credits are required for this model.";

/// What an answer about usage credits says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreditsRefusal {
    /// The plan does not include this model family. It is about this account and this family: another account serves
    /// the same request, and this one still serves the others.
    Family {
        model: Option<String>,
        /// `allowance-spent` when upstream says the included allowance is used up, else `not-in-plan`.
        reason: &'static str,
        detail: String,
    },
    /// About an option of the request, or not clear.
    Request,
}

/// The credits refusal in an upstream error body, `None` for an unrelated error.
pub fn credits_required_refusal(status: u16, body: Option<&[u8]>) -> Option<CreditsRefusal> {
    if !matches!(status, 400 | 402 | 403 | 429) {
        return None;
    }
    let parsed = js::parse_bytes(body?).ok()?;
    let error = &parsed["error"];
    let details = &error["details"];
    let message = error["message"].as_str().unwrap_or("");
    if details["error_code"] != "credits_required" {
        return (message == CREDITS_REQUIRED_MESSAGE).then_some(CreditsRefusal::Request);
    }
    // A named model alone does not tell a plan refusal from a paid option.
    if !message.to_ascii_lowercase().contains("required for this model") {
        return Some(CreditsRefusal::Request);
    }
    let detail = safe_line(message, 200);
    Some(CreditsRefusal::Family {
        model: details["model"].as_str().filter(|m| !js::trim(m).is_empty()).map(str::to_string),
        reason: if details["exhausted_included_allowance"] == Value::Bool(true) {
            "allowance-spent"
        } else {
            "not-in-plan"
        },
        detail: if detail.is_empty() { CREDITS_REQUIRED_MESSAGE.into() } else { detail },
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::account_manager::ErrorReason;

    fn error_body(kind: &str, message: &str, code: Option<&str>) -> String {
        let mut error = json!({"type": kind, "message": message});
        if let Some(code) = code {
            error["details"] = json!({"error_code": code});
        }
        js::stringify(&json!({"type": "error", "error": error, "request_id": "req_test"}))
    }

    const KYC: &str =
        "Identity verification is required to keep using Claude. Verify at https://claude.ai/settings/verify.";
    const HOLD: &str =
        "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted";

    // js: account-refusal.test.js:29
    #[test]
    fn account_level_refusals_and_nothing_else() {
        const PERMISSION: &str = "permission_error";
        const INVALID: &str = "invalid_request_error";
        type Case<'a> = (u16, &'a str, &'a str, Option<&'a str>, Option<(&'a str, Option<&'a str>)>);
        let cases: &[Case] = &[
            (
                403,
                PERMISSION,
                KYC,
                Some("verification_required"),
                Some(("verification_required", Some("https://claude.ai/settings/verify"))),
            ),
            (
                403,
                PERMISSION,
                HOLD,
                Some("account_on_hold"),
                Some(("account_on_hold", Some("https://claude.ai/restricted"))),
            ),
            (
                403,
                PERMISSION,
                "This organization is on hold.",
                Some("organization_on_hold"),
                Some(("organization_on_hold", None)),
            ),
            (
                400,
                INVALID,
                "This organization has been disabled.",
                Some("organization_disabled"),
                Some(("organization_disabled", None)),
            ),
            (
                403,
                PERMISSION,
                "Not available from this endpoint.",
                Some("restricted_regime_endpoint"),
                Some(("restricted_regime_endpoint", None)),
            ),
            (
                403,
                PERMISSION,
                "Your IP is not allowed. See https://platform.claude.com/settings/network",
                Some("ip_not_in_allowed_range"),
                Some(("ip_not_in_allowed_range", Some("https://platform.claude.com/settings/network"))),
            ),
            (
                403,
                PERMISSION,
                "Verify (https://portal.anthropic.com/verify)",
                Some("verification_required"),
                Some(("verification_required", Some("https://portal.anthropic.com/verify"))),
            ),
            // The older form: a 400 with only the message.
            (400, INVALID, "This organization has been disabled.", None, Some(("organization_disabled", None))),
            (
                400,
                INVALID,
                "Identity verification is required to continue.",
                None,
                Some(("verification_required", None)),
            ),
            // A link is taken only from an Anthropic host, over https.
            (
                403,
                PERMISSION,
                "Verify at https://claude.ai.example.com/verify",
                Some("verification_required"),
                Some(("verification_required", None)),
            ),
            (
                403,
                PERMISSION,
                "Verify at https://example.com/claude.ai",
                Some("verification_required"),
                Some(("verification_required", None)),
            ),
            (
                403,
                PERMISSION,
                "Verify at http://claude.ai/verify",
                Some("verification_required"),
                Some(("verification_required", None)),
            ),
            // Not account refusals.
            (
                403,
                PERMISSION,
                "OAuth authentication is currently not allowed for this organization.",
                Some("oauth_not_allowed_for_organization"),
                None,
            ),
            (403, PERMISSION, "Request not allowed", None, None),
            // The older messages count only as a 400 that carries no code at all.
            (403, PERMISSION, "This organization has been disabled.", None, None),
            (
                400,
                INVALID,
                "Identity verification is required to continue.",
                Some("oauth_not_allowed_for_organization"),
                None,
            ),
            (401, "authentication_error", KYC, Some("verification_required"), None),
            (400, INVALID, "messages: Field required", None, None),
            (400, INVALID, "messages.0.content: unexpected text 'This organization has been disabled.'", None, None),
        ];
        for (status, kind, message, code, expected) in cases {
            let refusal = account_refusal(*status, Some(error_body(kind, message, *code).as_bytes()));
            let expected = expected.map(|(code, link)| AccountRefusal {
                code: code.into(),
                message: (*message).into(),
                link: link.map(str::to_string),
            });
            assert_eq!(refusal, expected, "{status} {message}");
        }
        assert_eq!(account_refusal(400, Some(b"<html>Bad Request</html>")), None);
        assert_eq!(account_refusal(400, None), None);
    }

    // js: account-refusal.test.js:75
    #[test]
    fn a_long_refusal_is_kept_whole_with_its_link() {
        let message =
            format!("{}Verify at https://claude.ai/settings/verify", "Your account needs attention. ".repeat(12));
        let body = error_body("permission_error", &message, Some("verification_required"));
        let refusal = account_refusal(403, Some(body.as_bytes())).unwrap();
        assert_eq!((refusal.message, refusal.link.as_deref()), (message, Some("https://claude.ai/settings/verify")));
    }

    #[test]
    fn a_link_is_plain_https_on_anthropics_own_hosts() {
        for good in ["https://claude.ai/x", "https://support.anthropic.com/appeal", "https://claude.ai:443/x"] {
            assert!(anthropic_link(good).is_some(), "{good}");
        }
        for bad in [
            "http://claude.ai/x",
            "https://notclaude.ai/x",
            "https://user@claude.ai/x",
            "https://claude.ai:8443/x",
            "https://claude.ai/x#y",
            "https://status.claude.com/",
            "claude.ai/x",
            "",
        ] {
            assert_eq!(anthropic_link(bad), None, "{bad}");
        }
        assert_eq!(anthropic_link(&format!("https://claude.ai/{}", "a".repeat(2048))), None);
        // The first link that qualifies, past one that does not.
        assert_eq!(
            message_link("See https://example.com, or <https://claude.ai/a>.").as_deref(),
            Some("https://claude.ai/a")
        );
    }

    #[test]
    fn refused_means_in_error_with_one_of_the_codes() {
        let reason = |code: &str| Some(ErrorReason { code: code.into(), ..ErrorReason::default() });
        let mut account =
            Account { status: AccountStatus::Error, error_reason: reason("account_on_hold"), ..Account::default() };
        assert!(is_refused(&account));
        account.status = AccountStatus::Active;
        assert!(!is_refused(&account));
        account.status = AccountStatus::Error;
        account.error_reason = reason("refresh_rejected");
        assert!(!is_refused(&account));
        assert!(is_refused_row(&json!({"status": "error", "errorReason": {"code": "organization_disabled"}})));
        assert!(!is_refused_row(&json!({"status": "error"})));
    }

    // js: credits-required-failover.test.js:95
    #[test]
    fn the_plan_refusal_is_told_from_the_fast_mode_one() {
        let refusal = |exhausted: bool| {
            js::stringify(&json!({"type": "error", "error": {
                "type": "rate_limit_error",
                "message": "Usage credits are required for this model.",
                "details": {
                    "error_code": "credits_required", "can_user_purchase_credits": true,
                    "exhausted_included_allowance": exhausted, "model": "claude-fable-5-2", "model_display_name": "Fable",
                },
            }, "request_id": "req_test"}))
        };
        let family = |reason| {
            Some(CreditsRefusal::Family {
                model: Some("claude-fable-5-2".into()),
                reason,
                detail: "Usage credits are required for this model.".into(),
            })
        };
        assert_eq!(credits_required_refusal(429, Some(refusal(false).as_bytes())), family("not-in-plan"));
        assert_eq!(credits_required_refusal(429, Some(refusal(true).as_bytes())), family("allowance-spent"));
        assert_eq!(credits_required_refusal(403, Some(refusal(false).as_bytes())), family("not-in-plan"));
        assert_eq!(credits_required_refusal(500, Some(refusal(false).as_bytes())), None);
        let fast = |details: Value| {
            let mut error = json!({"type": "rate_limit_error", "message": "Usage credits are required for fast mode."});
            error["details"] = details;
            js::stringify(&json!({"type": "error", "error": error}))
        };
        assert_eq!(credits_required_refusal(429, Some(fast(json!(null)).as_bytes())), None);
        assert_eq!(
            credits_required_refusal(429, Some(fast(json!({"error_code": "credits_required"})).as_bytes())),
            Some(CreditsRefusal::Request)
        );
    }
}
