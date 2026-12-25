//! The CLIProxyAPI-compatible usage API, read-only (`src/cliproxy-api.js`).
//!
//! CLIProxyAPI is another multi-account proxy, and some usage dashboards read a fleet's quota through its management
//! API: `GET /v0/management/auth-files` lists the accounts, `POST /v0/management/api-call` asks the proxy to call the
//! provider's usage endpoint for one. There the second is a generic relay with a `$TOKEN$` placeholder; served like
//! that, any key holder could spend the pool or read a token out through a URL of their choosing. So nothing here
//! relays: the URL is matched against the provider usage endpoints, the answer is built from the quota already tracked,
//! no credential is read, and the caller's `header` and `data` are never looked at.
//!
//! Three states are kept apart. A window with no live reading is sent as the provider sends one that has not started:
//! 0 % and no reset. A window the plan does not meter is null. An account that was never read or whose login is dead
//! answers a non-2xx `status_code`, so that it shows as unreadable and not as idle.

use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use url::Url;

use crate::account_manager::{Account, AccountManager, AccountRef, AccountStatus, Quota};
use crate::clock::now_ms;
use crate::config::Live;
use crate::error::Result;
use crate::identity::email_of;
use crate::js::value::number;
use crate::js::{self, date::iso_string};
use crate::provider::{Provider, provider_of};
use crate::transport::{Headers, Request, Response, parse_url};

/// The path prefix every route of this API is served under.
pub const CLIPROXY_PREFIX: &str = "/v0/management";

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// These list and spend Codex reset credits, which this API does not offer.
const CODEX_CREDIT_URLS: [&str; 2] = [
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
];

const FIVE_HOUR_SECONDS: u32 = 5 * 3600;
const WEEK_SECONDS: u32 = 7 * 24 * 3600;

/// Whether `proxy.cliproxyApi` serves the API: `"read"` spelled exactly, so that a typo cannot open it.
fn enabled(proxy_config: &Value) -> bool {
    proxy_config["cliproxyApi"] == "read"
}

/// Whether a classified path belongs to this API.
pub fn is_cliproxy_path(path: &str) -> bool {
    path.strip_prefix(CLIPROXY_PREFIX).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The key a CLIProxyAPI client shows: `X-Management-Key`, else a bearer. Only for this API's own paths: elsewhere
/// `Authorization` is the client's provider credential.
pub fn presented_management_key(headers: &Headers) -> Option<String> {
    if let Some(key) = headers.get("x-management-key").filter(|k| !k.is_empty()) {
        return Some(key.into());
    }
    let authorization = headers.get("authorization")?;
    let rest = authorization.get(..6).filter(|s| s.eq_ignore_ascii_case("bearer")).map(|_| &authorization[6..])?;
    let token = js::trim(rest);
    (rest.starts_with(js::string::is_space) && !token.is_empty()).then(|| token.to_string())
}

/// What CLIProxyAPI calls the provider, `None` for an account this API does not list: only subscription logins have
/// the usage endpoints it reads.
fn cliproxy_provider(account: &Account) -> Option<&'static str> {
    if account.kind != "oauth" || account.upstream.as_deref().is_some_and(|u| !u.is_empty()) {
        return None;
    }
    Some(match provider_of(account) {
        Provider::Codex => "codex",
        Provider::Anthropic => "claude",
    })
}

/// The handle an account is listed under: its config id, since places shift and names repeat.
fn auth_index(account: &Account) -> String {
    account.id.clone().filter(|id| !id.is_empty()).unwrap_or_else(|| account.index.to_string())
}

/// CLIProxyAPI's page size when a request pages without naming one.
const DEFAULT_PAGE_SIZE: f64 = 50.0;

/// The first value of a query parameter.
fn param(query: &Url, key: &str) -> Option<String> {
    query.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

/// A paging parameter: absent, or a positive whole number.
fn page_param(query: &Url, key: &str) -> Result<Option<f64>, Value> {
    let Some(raw) = param(query, key) else { return Ok(None) };
    let raw = js::trim(&raw);
    let number = if raw.bytes().all(|b| b.is_ascii_digit()) { js::parse_number(raw) } else { 0.0 };
    if raw.is_empty() || number <= 0.0 {
        return Err(json!({"error": format!("{key} must be a positive integer")}));
    }
    Ok(Some(number))
}

/// `GET auth-files`: every subscription account in the shape CLIProxyAPI lists its credential files, without a
/// credential, an account id or an organization id. `name` (an id or a name) and `auth_index` narrow it, `page` and
/// `page_size` page it. The order is the fleet's own.
pub fn auth_files(manager: &AccountManager, query: &Url) -> (u16, Value) {
    let (page, page_size) = match (page_param(query, "page"), page_param(query, "page_size")) {
        (Err(refused), _) | (_, Err(refused)) => return (400, refused),
        (Ok(page), Ok(size)) => (page, size),
    };
    let wanted = |key: &str| js::trim(&param(query, key).unwrap_or_default()).to_string();
    let (name, index) = (wanted("name"), wanted("auth_index"));

    let list = manager.list();
    let rows = list.iter().filter_map(|account| {
        let a = account.borrow();
        let provider = cliproxy_provider(&a)?;
        let id = auth_index(&a);
        if (!name.is_empty() && id != name && a.name != name) || (!index.is_empty() && id != index) {
            return None;
        }
        let email = email_of(&*a);
        let mut row = Map::new();
        let mut put = |key: &str, value: Value| _ = row.insert(key.into(), value);
        put("id", json!(id));
        put("auth_index", json!(id));
        put("name", json!(a.name));
        put("type", json!(provider));
        put("provider", json!(provider));
        put("label", json!(a.name));
        if email.contains('@') {
            put("email", json!(email));
        }
        put("status", json!(if a.disabled { "disabled" } else { a.status.as_str() }));
        put("disabled", json!(a.disabled));
        // Where CLIProxyAPI's clients look for the Codex plan when the usage reading does not state one.
        if let Some(plan) = a.quota.plan_type.as_deref().filter(|p| provider == "codex" && !p.is_empty()) {
            put("id_token", json!({"plan_type": plan}));
        }
        Some(Value::Object(row))
    });
    let mut files: Vec<Value> = rows.collect();
    let observed_at = iso_string(now_ms());
    if page.is_none() && page_size.is_none() {
        return (200, json!({"observed_at": observed_at, "files": files}));
    }
    let (page, size) = (page.unwrap_or(1.0), page_size.unwrap_or(DEFAULT_PAGE_SIZE));
    let total = files.len();
    let start = ((page - 1.0) * size).min(total as f64);
    let end = (start + size).min(total as f64);
    let shown: Vec<Value> = files.drain(start as usize..end as usize).collect();
    let body = json!({
        "observed_at": observed_at,
        "files": shown,
        "total": total,
        "page": number(page),
        "page_size": number(size),
        "has_more": end < total as f64,
    });
    (200, body)
}

/// A 0–1 ratio as a percentage to two decimals.
fn percent(ratio: f64) -> Value {
    number(js::round(ratio * 10_000.0) / 100.0)
}

fn iso_or_null(ms: Option<f64>) -> Value {
    ms.filter(|ms| ms.is_finite()).and_then(js::date::iso).map_or(Value::Null, Value::String)
}

/// Whether this proxy ever read the account's windows. The `stated` flags are set by every reading and persisted, so
/// they answer after a reset cleared the readings.
fn ever_read(provider: &str, quota: &Quota) -> bool {
    let stated = if provider == "claude" { quota.weekly_window_stated } else { quota.session_window_stated };
    stated.is_some() || quota.unified_5h.is_some() || quota.unified_7d.is_some()
}

/// One Anthropic window: 0–100 and an ISO time.
fn claude_window(ratio: Option<f64>, reset_at: Option<f64>) -> Value {
    match ratio {
        None => json!({"utilization": 0, "resets_at": null}),
        Some(ratio) => json!({"utilization": percent(ratio), "resets_at": iso_or_null(reset_at)}),
    }
}

/// An Anthropic account's quota as `GET /api/oauth/usage` would state it.
///
/// The weekly caps per model go into `limits` as `weekly_scoped`. The two families with fields of their own come from
/// those first: response headers keep them current and selection gates on them, while `scoped_weekly` moves only with
/// the probe and supplies the rest.
pub fn claude_usage_payload(quota: &Quota) -> Value {
    let mut families: IndexMap<&str, (String, f64, Option<f64>)> = IndexMap::new();
    let own = [
        ("fable", "Fable", quota.unified_7d_fable, quota.unified_7d_fable_reset),
        ("sonnet", "Sonnet", quota.unified_7d_sonnet, quota.unified_7d_sonnet_reset),
    ];
    for (key, name, used, reset_at) in own {
        if let Some(used) = used {
            families.insert(key, (name.into(), used, reset_at));
        }
    }
    for (key, bucket) in &quota.scoped_weekly {
        let Some(used) = bucket.utilization.filter(|_| !families.contains_key(key.as_str())) else { continue };
        let mut letters = key.chars();
        let name = letters.next().map_or_else(String::new, |c| c.to_uppercase().chain(letters).collect());
        families.insert(key, (name, used, bucket.reset_at));
    }
    let limits: Vec<Value> = families
        .into_values()
        .map(|(name, used, reset_at)| {
            json!({
                "kind": "weekly_scoped",
                "group": "weekly",
                "percent": percent(used),
                "resets_at": iso_or_null(reset_at),
                "scope": {"model": {"display_name": name}},
            })
        })
        .collect();
    let metered = |stated: Option<bool>, window: Value| if stated == Some(false) { Value::Null } else { window };
    json!({
        "five_hour": metered(quota.session_window_stated, claude_window(quota.unified_5h, quota.unified_5h_reset)),
        "seven_day": metered(quota.weekly_window_stated, claude_window(quota.unified_7d, quota.unified_7d_reset)),
        "limits": limits,
    })
}

/// One Codex window: 0–100 and epoch seconds.
fn codex_window(ratio: Option<f64>, reset_at: Option<f64>, seconds: u32) -> Value {
    let Some(ratio) = ratio else {
        return json!({"used_percent": 0, "reset_at": null, "limit_window_seconds": seconds});
    };
    let reset_at = reset_at.filter(|at| at.is_finite()).map_or(Value::Null, |at| number((at / 1000.0).floor()));
    json!({"used_percent": percent(ratio), "reset_at": reset_at, "limit_window_seconds": seconds})
}

/// A Codex account's quota as `GET /wham/usage` would state it: the shorter window first, and on a plan that meters no
/// session window the weekly one is the primary.
pub fn codex_usage_payload(quota: &Quota) -> Value {
    let session = quota.session_window_stated.unwrap_or(quota.unified_5h.is_some());
    let weekly = codex_window(quota.unified_7d, quota.unified_7d_reset, WEEK_SECONDS);
    let (primary, secondary) = if session {
        (codex_window(quota.unified_5h, quota.unified_5h_reset, FIVE_HOUR_SECONDS), weekly)
    } else {
        (weekly, Value::Null)
    };
    let mut out = Map::new();
    if let Some(plan) = quota.plan_type.as_deref().filter(|p| !p.is_empty()) {
        out.insert("plan_type".into(), plan.into());
    }
    out.insert("rate_limit".into(), json!({"primary_window": primary, "secondary_window": secondary}));
    Value::Object(out)
}

/// A request URL as the allowlist compares it: origin and path, without query and trailing slashes. `None` for
/// anything but a plain absolute https URL.
fn comparable_url(raw: &Value) -> Option<String> {
    let url = parse_url(raw.as_str()?).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some_and(|p| !p.is_empty()) {
        return None;
    }
    Some(format!("{}{}", url.origin().ascii_serialization(), url.path().trim_end_matches('/')))
}

/// What the provider would have answered, in CLIProxyAPI's envelope. The outer reply is 200 whatever `status_code`
/// says: the management call itself succeeded.
fn provider_reply(status_code: u16, payload: &Value) -> (u16, Value) {
    let header = json!({"Content-Type": ["application/json"]});
    (200, json!({"status_code": status_code, "header": header, "body": js::stringify(payload)}))
}

/// `POST api-call`, answered without leaving this process.
///
/// Codex reset credits are refused with 501: listed, they would put a "redeem" control in front of the user that this
/// API cannot honour, and spending one cannot be undone.
pub fn answer_api_call(manager: &AccountManager, request: &Value) -> (u16, Value) {
    let refused = |status: u16, error: &str| (status, json!({"error": error}));
    if !js::is_object(request) {
        return refused(400, "invalid body");
    }
    let index = ["auth_index", "authIndex", "AuthIndex"].into_iter().map(|k| &request[k]).find(|v| !v.is_null());
    let method = request["method"].as_str().unwrap_or("").to_uppercase();
    if method.is_empty() {
        return refused(400, "missing method");
    }
    let Some(target) = comparable_url(&request["url"]) else { return refused(400, "invalid url") };
    if CODEX_CREDIT_URLS.contains(&target.as_str()) {
        return refused(501, "reset credits are not offered through this API");
    }
    let provider = match target.as_str() {
        CLAUDE_USAGE_URL if method == "GET" => "claude",
        CODEX_USAGE_URL if method == "GET" => "codex",
        _ => return refused(403, "only GET of a provider usage endpoint is answered; nothing is relayed upstream"),
    };
    let index = index.filter(|v| v.is_string() || v.is_number()).map(js::string_of);
    let named = |a: &AccountRef| a.with(|a| cliproxy_provider(a).is_some() && Some(auth_index(a)) == index);
    let Some(account) = manager.list().into_iter().find(named) else {
        return refused(404, "no account with that auth_index");
    };
    let own = account.with(cliproxy_provider).unwrap_or_default();
    if own != provider {
        return refused(403, &format!("that URL is not a {own} usage endpoint"));
    }
    // A dead login serves nothing and its last reading says nothing about now: the 401 its provider would give.
    if account.with(|a| a.status == AccountStatus::Error) {
        return provider_reply(401, &json!({"error": "this account's login was rejected; log it in again"}));
    }
    // Idle windows would claim a reading that nobody took.
    if !account.with(|a| ever_read(provider, &a.quota)) {
        return provider_reply(503, &json!({"error": "no usage reading for this account yet"}));
    }
    // So that a reading from before a reset is not reported as current.
    manager.sweep_expired_quotas();
    let payload = account
        .with(|a| if provider == "claude" { claude_usage_payload(&a.quota) } else { codex_usage_payload(&a.quota) });
    provider_reply(200, &payload)
}

/// Serve one request under `CLIPROXY_PREFIX`; the caller has run the key gates. `read_body` fails with the message
/// `body too large` past its cap.
pub async fn serve_cliproxy_api(
    mut req: Request,
    res: Response,
    manager: &AccountManager,
    config: &Live,
    read_body: impl AsyncFnOnce(&mut Request) -> Result<String>,
) {
    let reply = |(status, body): (u16, Value)| {
        res.write_head(status, [("content-type", "application/json"), ("cache-control", "no-store")]);
        res.end_with(js::stringify(&body));
    };
    let error = |status: u16, message: &str| reply((status, json!({"error": message})));
    // Answered here, on or off: an unclaimed path would go upstream with a fleet credential.
    if !enabled(&config.borrow()["proxy"]) {
        return error(
            404,
            "the CLIProxyAPI-compatible usage API is off; set proxy.cliproxyApi to \"read\" to serve it",
        );
    }
    let path = crate::classification_path::classification_path(&req.url);
    let route = path.strip_prefix(CLIPROXY_PREFIX).unwrap_or("").trim_end_matches('/');
    match (route, req.method.as_str()) {
        ("/auth-files", "GET") => match parse_url("http://localhost").map(|base| base.join(&req.url)) {
            Ok(Ok(url)) => reply(auth_files(manager, &url)),
            _ => error(400, "invalid url"),
        },
        ("/api-call", "POST") => {
            let request = match read_body(&mut req).await {
                Ok(text) if text.is_empty() => Ok(Value::Null),
                Ok(text) => js::parse(&text),
                Err(err) => Err(err),
            };
            match request {
                Ok(request) => reply(answer_api_call(manager, &request)),
                Err(err) if err.message == "body too large" => {
                    res.set_header("connection", "close");
                    error(413, "request body too large");
                }
                Err(_) => error(400, "invalid body"),
            }
        }
        // CLIProxyAPI clears its own cooldown here after a credit was spent; without credits there is none.
        ("/reset-quota", _) => error(501, "reset-quota is not offered through this API"),
        _ => error(404, "unknown management route (this API serves GET auth-files and POST api-call)"),
    }
}

#[cfg(test)]
mod tests;
