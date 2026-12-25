//! The organization's spend since a moment, from Anthropic's Admin API (`src/anthropic-cost-report.js`).
//!
//! `GET /v1/organizations/cost_report` with `x-api-key: <admin key>`: daily buckets, oldest first, `amount` a
//! decimal string in US cents, paged by `has_more` / `next_page`. It sends no message and spends nothing. Chosen
//! over the analytics API for freshness (minutes against up to a day).

use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use serde_json::Value;

use crate::abort::AbortSignal;
use crate::account_routing::RoutingProxy;
use crate::error::Result;
use crate::js;
use crate::safe_text::safe_line;
use crate::transport::Headers;
use crate::transport::fetch::FetchResponse;
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};

pub const COST_REPORT_URL: &str = "https://api.anthropic.com/v1/organizations/cost_report";
/// The version the cost report's own reference is written against.
pub const ADMIN_API_VERSION: &str = "2026-10-21";
/// 31 one-day buckets cover any billing cycle, so a cycle is normally one page.
const PAGE_LIMIT: u32 = 31;
/// A reply that keeps saying `has_more` past this is not paging through a cycle.
const MAX_PAGES: u32 = 8;
const RESPONSE_LIMIT: usize = 1024 * 1024;
const DEFAULT_TIMEOUT_MS: f64 = 15_000.0;

/// US cents, unrounded, summed over every bucket from the start on.
#[derive(Clone, Debug, PartialEq)]
pub struct SpendReading {
    pub spent_minor: f64,
    pub buckets: u32,
    pub pages: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// A 401 or 403: the key, not the spend, is the problem.
    Credential,
    Http,
    Network,
    Parse,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Credential => "credential",
            Self::Http => "http",
            Self::Network => "network",
            Self::Parse => "parse",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpendFailure {
    pub kind: FailureKind,
    pub status: Option<u16>,
    pub message: String,
}

/// A failure is never a reading of zero.
pub type SpendResult = std::result::Result<SpendReading, SpendFailure>;

/// `fetchImpl`: the request the report is read with.
pub type ReportFetch = Rc<dyn Fn(String, UpstreamOptions) -> LocalBoxFuture<'static, Result<FetchResponse>>>;

/// The options of `fetch_org_spend`.
#[derive(Clone)]
pub struct SpendRequest {
    pub admin_key: String,
    /// A UTC day boundary.
    pub start_ms: f64,
    /// Buckets starting at or after it are left out.
    pub end_ms: Option<f64>,
    /// The account's own egress proxy.
    pub routing: Option<RoutingProxy>,
    /// `None`: `proxy_fetch`.
    pub fetch: Option<ReportFetch>,
    pub url: String,
    pub timeout_ms: f64,
}

impl Default for SpendRequest {
    fn default() -> Self {
        Self {
            admin_key: String::new(),
            start_ms: f64::NAN,
            end_ms: None,
            routing: None,
            fetch: None,
            url: COST_REPORT_URL.into(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

/// Replace every occurrence of `secret` in `text`: a reply or an error may quote the key back.
pub fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.encode_utf16().count() < 8 {
        return text.to_string();
    }
    text.replace(secret, "[admin key]")
}

/// A reply body read within `RESPONSE_LIMIT`.
enum Body {
    Json(Value),
    TooLarge,
    Unreadable,
}

async fn read_json_bounded(mut res: FetchResponse) -> Body {
    let declared = res.header("content-length").map_or(0.0, js::parse_number);
    if declared.is_finite() && declared > RESPONSE_LIMIT as f64 {
        return Body::TooLarge;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res.body.next().await {
        let Ok(chunk) = chunk else { return Body::Unreadable };
        if bytes.len() + chunk.len() > RESPONSE_LIMIT {
            return Body::TooLarge;
        }
        bytes.extend_from_slice(&chunk);
    }
    js::parse_bytes(&bytes).map_or(Body::Unreadable, Body::Json)
}

/// Sum the organization's cost from `start_ms` up to now.
pub async fn fetch_org_spend(request: SpendRequest) -> SpendResult {
    let SpendRequest { admin_key, start_ms, end_ms, routing, fetch, url, timeout_ms } = request;
    let fail = |kind, status, message: &str| {
        Err(SpendFailure { kind, status, message: safe_line(&scrub_secret(message, &admin_key), 200) })
    };
    let starting_at = js::date::iso(start_ms);
    let (false, Some(starting_at)) = (admin_key.is_empty(), starting_at) else {
        return fail(FailureKind::Parse, None, "no admin key or start");
    };
    let fetch = fetch.unwrap_or_else(|| {
        Rc::new(|url: String, options| async move { proxy_fetch(&url, options).await }.boxed_local())
    });

    let mut spent_minor = 0.0;
    let mut buckets = 0;
    let mut page: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    for pages in 1..=MAX_PAGES {
        let mut query = match url::Url::parse(&url) {
            Ok(query) => query,
            Err(_) => return fail(FailureKind::Network, None, "Invalid URL"),
        };
        {
            let mut pairs = query.query_pairs_mut();
            pairs.append_pair("starting_at", &starting_at);
            pairs.append_pair("bucket_width", "1d");
            pairs.append_pair("limit", &PAGE_LIMIT.to_string());
            if let Some(page) = &page {
                pairs.append_pair("page", page);
            }
        }
        let options = UpstreamOptions {
            headers: Headers::from([
                ("x-api-key", admin_key.as_str()),
                ("anthropic-version", ADMIN_API_VERSION),
                ("accept", "application/json"),
            ]),
            signal: Some(AbortSignal::timeout(timeout_ms)),
            routing: routing.clone(),
            ..UpstreamOptions::default()
        };
        let res = match fetch(query.to_string(), options).await {
            Ok(res) => res,
            Err(err) => return fail(FailureKind::Network, None, &err.message),
        };
        let (status, ok) = (res.status, res.ok());
        let body = read_json_bounded(res).await;
        if !ok {
            let detail = match &body {
                Body::Json(body) if js::truthy(&body["error"]["message"]) => {
                    format!(": {}", js::string_of(&body["error"]["message"]))
                }
                _ => String::new(),
            };
            if status == 401 || status == 403 {
                let message = format!("Admin API key rejected (HTTP {status}){detail}");
                return fail(FailureKind::Credential, Some(status), &message);
            }
            return fail(FailureKind::Http, Some(status), &format!("cost report answered HTTP {status}{detail}"));
        }
        let parse = |message: &str| fail(FailureKind::Parse, Some(status), message);
        let body = match body {
            Body::Json(body) => body,
            Body::TooLarge => return parse("cost report reply too large"),
            Body::Unreadable => Value::Null,
        };
        let Some(data) = body["data"].as_array() else { return parse("cost report reply has no data list") };
        for bucket in data {
            let at = bucket.get("starting_at").map_or(f64::NAN, |at| js::date::parse(&js::string_of(at)));
            // Only keeps out a bucket that names a day outside the cycle; an unreadable stamp is kept.
            if at.is_finite() && (at < start_ms || end_ms.is_some_and(|end| at >= end)) {
                continue;
            }
            buckets += 1;
            // No results list is no reading of that day, not an empty day.
            let Some(results) = bucket["results"].as_array() else {
                return parse("cost report bucket without a results list");
            };
            for row in results {
                let currency = &row["currency"];
                if !currency.is_null() && *currency != "USD" {
                    let currency = safe_line(&js::string_of(currency), 8);
                    return parse(&format!("cost report row in {currency}, not USD"));
                }
                let amount = match &row["amount"] {
                    Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                    Value::String(s) if !js::trim(s).is_empty() => js::parse_number(s),
                    _ => f64::NAN,
                };
                if !amount.is_finite() {
                    return parse("cost report row with an unreadable amount");
                }
                spent_minor += amount;
            }
        }
        if body["has_more"] != true {
            return Ok(SpendReading { spent_minor, buckets, pages });
        }
        let next = body["next_page"].as_str().filter(|n| !n.is_empty() && !seen.iter().any(|s| s == n));
        let Some(next) = next else { return parse("cost report says has_more without a new next_page") };
        seen.push(next.to_string());
        page = Some(next.to_string());
    }
    fail(FailureKind::Parse, None, &format!("cost report still has_more after {MAX_PAGES} pages"))
}

#[cfg(test)]
mod tests;
