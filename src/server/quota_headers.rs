//! Quota headers on the way to the client (`src/server.js`, 435–592): dropping the billing state of a foreign
//! organization, stating a third-party backend's windows, stating the pool's headroom.
//!
//! The three settings are read once per request, when it is dispatched. All of it touches only the client's copy: the
//! account's own readings come from what upstream sent.

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::account_manager::{BackendQuota, PoolReading};
use crate::js;
use crate::transport::Headers;

const PREFIX: &str = "anthropic-ratelimit-unified-";

/// Whether a header states the billing of the organization that served the answer: extra usage and upgrades. Claude Code
/// takes it for the user's own, and then blocks models or offers to enable paid usage in the wrong place. The windows of
/// the plan itself always pass.
pub fn is_overage_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("anthropic-ratelimit-unified-overage-") || name == "anthropic-ratelimit-unified-upgrade-paths"
}

pub fn should_strip_overage_headers(config: &Value) -> bool {
    config["stripOverageHeaders"] == true
}

pub fn should_synthesize_quota_headers(config: &Value) -> bool {
    config["synthesizeQuotaHeaders"] == true
}

pub fn should_pool_quota_headers(config: &Value) -> bool {
    config["poolQuotaHeaders"] == true
}

/// The three settings as a reload copies them off the config on disk.
pub fn reloaded_header_flags(disk_config: &Value) -> Value {
    json!({
        "stripOverageHeaders": should_strip_overage_headers(disk_config),
        "synthesizeQuotaHeaders": should_synthesize_quota_headers(disk_config),
        "poolQuotaHeaders": should_pool_quota_headers(disk_config),
    })
}

/// The windows a backend's probe read, as Claude Code parses them: a share and a reset in epoch seconds. One without a
/// reset ahead is left out, since Claude Code drops it, and nothing it reads describes a month.
pub fn backend_quota_headers(backend: Option<&BackendQuota>, now: f64) -> Headers {
    let mut out = Headers::new();
    let windows = backend.map_or([("5h", None), ("7d", None)], |b| [("5h", b.five_hour), ("7d", b.weekly)]);
    for (name, window) in windows {
        let Some((used, reset)) = window.and_then(|w| Some((w.utilization?, w.reset_at?))) else { continue };
        if used.is_finite() && reset > now {
            out.set(&format!("{PREFIX}{name}-utilization"), js::to_string(used));
            out.set(&format!("{PREFIX}{name}-reset"), js::to_string((reset / 1000.0).floor()));
        }
    }
    if !out.is_empty() {
        out.set(&format!("{PREFIX}status"), "allowed");
    }
    out
}

/// Put the pool's lowest reading in place of the serving account's. Claude Code winds a session down as its window
/// nears the cap, which is wrong while the proxy is about to rotate off that account.
pub fn pool_quota_headers(headers: &mut Headers, pool: &IndexMap<&'static str, PoolReading>) {
    for window in ["5h", "7d", "7d_oi"] {
        let name = |part: &str| format!("{PREFIX}{window}-{part}");
        headers.remove(&name("surpassed-threshold"));
        if headers.contains(&name("status")) {
            headers.set(&name("status"), "allowed");
        }
        if !headers.contains(&name("utilization")) {
            continue;
        }
        if let Some(reading) = pool.get(window) {
            headers.set(&name("utilization"), js::to_string(reading.utilization));
            headers.set(&name("reset"), js::to_string((reading.reset_at / 1000.0).floor()));
        } else {
            // Nobody has read this window yet. The account's own reading is the very thing to hide.
            headers.remove(&name("utilization"));
            headers.remove(&name("reset"));
        }
    }
    headers.retain(|name| !name.starts_with("anthropic-ratelimit-unified-grace-"));
    if headers.get("anthropic-ratelimit-unified-status") == Some("allowed_warning") {
        headers.set("anthropic-ratelimit-unified-status", "allowed");
    }
}

#[cfg(test)]
mod tests;
