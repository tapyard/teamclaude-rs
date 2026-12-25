//! Whether an upstream error refuses the account's billing (`src/billing-error.js`).

use crate::js;

const LOW_CREDIT: &str = "Your credit balance is too low to access the Anthropic API.";

/// Whether a complete JSON error body refuses the account's billing.
pub fn is_billing_error(body: &[u8]) -> bool {
    let Ok(data) = js::parse_bytes(body) else { return false };
    let error = &data["error"];
    data["type"] == "error"
        && (error["type"] == "billing_error"
            || (error["type"] == "invalid_request_error"
                && error["message"].as_str().is_some_and(|m| m.starts_with(LOW_CREDIT))))
}

#[cfg(test)]
mod tests;
