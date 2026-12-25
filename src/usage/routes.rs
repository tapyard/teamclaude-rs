//! `GET /teamclaude/usage?window=…` (`src/usage/routes.js`).

use serde_json::json;

use crate::js;
use crate::transport::server::{Request, Response};
use crate::usage::db::Store;
use crate::usage::query::{WINDOW_KEYS, usage_summary};

/// Answer the usage route; `true` when the request was handled. The prefix is tested before the URL is parsed, so
/// the forwarded path pays nothing for this route.
pub fn handle_usage_route(req: &Request, res: &Response, store: Option<&Store>) -> bool {
    if req.method != "GET" || !req.url.starts_with("/teamclaude/usage") {
        return false;
    }
    let base = url::Url::parse("http://localhost").and_then(|base| base.join(&req.url));
    let Ok(url) = base else { return false };
    if url.path() != "/teamclaude/usage" {
        return false;
    }
    let window = url.query_pairs().find(|(name, _)| name == "window").map(|(_, value)| value.into_owned());
    let window = window.unwrap_or_default();
    let Some(summary) = store.and_then(|store| usage_summary(store, &window, store.now())) else {
        res.write_head(400, [("Content-Type", "application/json")]);
        res.end_with(js::stringify(&json!({"error": "unknown window", "windows": WINDOW_KEYS})));
        return true;
    };
    // A polling reader must see the memo's freshness, not a browser cache's.
    res.write_head(200, [("Content-Type", "application/json"), ("Cache-Control", "no-store")]);
    res.end_with(js::stringify(&summary));
    true
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
