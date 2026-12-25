//! Quota and balance of third-party backends (`src/backend-quota.js`).
//!
//! The only file that knows a particular provider. The prober that schedules a read, the field that keeps it and the
//! renderer that draws it work on a normalized reading. No other provider states its limits on every answer as
//! Anthropic does: each has an endpoint, a shape and quirks of its own, or says nothing and reads as unknown.

use serde_json::Value;

use crate::abort::AbortSignal;
use crate::account_manager::{BackendQuota, WindowReading};
use crate::account_routing::RoutingProxy;
use crate::clock::now_ms;
use crate::codex_usage::number_or_nan;
use crate::error::{Error, Result};
use crate::js::{self, date, round, to_fixed, truthy};
use crate::safe_text::safe_line;
use crate::transport::fetch::FetchResponse;
use crate::transport::{Headers, parse_url};
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};

/// The host is whatever the account's `upstream` names, so what it may make this process hold is bounded.
const RESPONSE_LIMIT: usize = 64 * 1024;
const TIMEOUT_MS: f64 = 10_000.0;
const BALANCE_TIMEOUT_MS: f64 = 5_000.0;

/// How the credential is presented.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Auth {
    Bearer,
    /// Z.ai's monitor takes the bare key only, though the chat endpoint on the same host takes either.
    BareKey,
}

/// A pay-as-you-go balance beside a plan, read as an extra.
struct Balance {
    symbol: &'static str,
    /// The console's host, where that is not the API's.
    origin: Option<&'static str>,
}

/// A provider whose quota can be read.
pub struct BackendQuotaProvider {
    host: &'static str,
    /// From the root of the upstream's host.
    path: &'static str,
    auth: Auth,
    parse: fn(&Value) -> Option<BackendQuota>,
    balance: Option<Balance>,
}

const fn provider(
    host: &'static str,
    path: &'static str,
    parse: fn(&Value) -> Option<BackendQuota>,
) -> BackendQuotaProvider {
    BackendQuotaProvider { host, path, auth: Auth::Bearer, parse, balance: None }
}

const fn zai(host: &'static str, symbol: &'static str, origin: Option<&'static str>) -> BackendQuotaProvider {
    BackendQuotaProvider {
        host,
        path: "/api/monitor/usage/quota/limit",
        auth: Auth::BareKey,
        parse: parse_zai,
        balance: Some(Balance { symbol, origin }),
    }
}

static PROVIDERS: [BackendQuotaProvider; 8] = [
    provider("api.deepseek.com", "/user/balance", parse_deepseek),
    provider("api.nano-gpt.com", "/api/subscription/v1/usage", parse_nanogpt),
    zai("api.z.ai", "$", None),
    zai("open.bigmodel.cn", "\u{a5}", Some("https://www.bigmodel.cn")),
    provider("api.kimi.com", "/coding/v1/usages", parse_kimi),
    provider("api.kimi.ai", "/coding/v1/usages", parse_kimi),
    provider("api.moonshot.ai", "/v1/users/me/balance", |body| parse_moonshot(body, "$")),
    provider("api.moonshot.cn", "/v1/users/me/balance", |body| parse_moonshot(body, "\u{a5}")),
];

/// `value.key` as a number, NaN when it is missing or `null`, which `Number()` would take for 0.
fn stated(value: &Value, key: &str) -> f64 {
    number_or_nan(value.get(key).filter(|v| !v.is_null()))
}

/// `-$3.00`: the minus leads the symbol.
fn money_text(symbol: &str, amount: f64) -> String {
    let sign = if amount < 0.0 { "-" } else { "" };
    format!("{sign}{symbol}{}", to_fixed(amount.abs(), 2))
}

/// `2h10m`, `3d4h`, `now`.
fn format_until(ms: f64) -> String {
    let minutes = (ms / 60_000.0).floor() as i64;
    let with = |n: i64, unit: char, rest: i64, small: char| {
        if rest == 0 { format!("{n}{unit}") } else { format!("{n}{unit}{rest}{small}") }
    };
    if ms.is_nan() || ms <= 0.0 {
        "now".into()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        with(minutes / 60, 'h', minutes % 60, 'm')
    } else {
        with(minutes / 60 / 24, 'd', minutes / 60 % 24, 'h')
    }
}

/// `week 37% (resets 3d4h)`.
fn window_text(name: &str, used: f64, reset_at: Option<f64>) -> String {
    let until = reset_at.map(|at| format!(" (resets {})", format_until(at - now_ms()))).unwrap_or_default();
    format!("{name} {}%{until}", round(used * 100.0))
}

fn reading(used: f64, reset_at: Option<f64>) -> WindowReading {
    WindowReading { utilization: Some(used), reset_at }
}

fn balance_quota(text: String) -> BackendQuota {
    BackendQuota { label: "Balance".into(), text, ..BackendQuota::default() }
}

/// A plan's reading: the text names each window, the bar is the fullest, which decides whether the account can serve.
fn plan_quota(parts: &[String], fullest: f64) -> BackendQuota {
    BackendQuota {
        label: "Plan".into(),
        text: parts.join(" \u{b7} "),
        utilization: Some(fullest),
        ..BackendQuota::default()
    }
}

/// DeepSeek: a balance.
fn parse_deepseek(body: &Value) -> Option<BackendQuota> {
    let info = body["balance_infos"].get(0).filter(|info| truthy(info))?;
    let amount = number_or_nan(info.get("total_balance"));
    if !amount.is_finite() {
        return None;
    }
    // Anything but these two reaches the operator's terminal as it is.
    let named = if truthy(&info["currency"]) { js::string_of(&info["currency"]) } else { String::new() };
    let currency = safe_line(&named, 8).to_uppercase();
    let text = match currency.as_str() {
        "USD" => money_text("$", amount),
        "CNY" => money_text("\u{a5}", amount),
        _ => format!("{} {currency}", money_text("", amount)),
    };
    // It cannot spend, whatever the number says.
    let blocked = if body["is_available"] == Value::Bool(false) { " (unavailable)" } else { "" };
    Some(balance_quota(format!("{text}{blocked}")))
}

/// NanoGPT: windows as used fractions, which may exceed 1, and the gateway's own advice on whether the next request
/// bills the balance. That is the part worth showing: a subscription that has run out does not stop, it starts
/// spending.
fn parse_nanogpt(body: &Value) -> Option<BackendQuota> {
    if !body["active"].as_bool()? {
        let state = if truthy(&body["state"]) { js::string_of(&body["state"]) } else { "inactive".into() };
        let text = format!("subscription {}", safe_line(&state, 16));
        return Some(BackendQuota { label: "Plan".into(), text, ..BackendQuota::default() });
    }
    let mut parts = Vec::new();
    let mut fullest: Option<f64> = None;
    // A token trial has a window of its own instead of the first two.
    for (name, key) in [("day", "dailyInputTokens"), ("week", "weeklyInputTokens"), ("trial", "tokens")] {
        let window = &body[key];
        let used = number_or_nan(window.get("percentUsed"));
        if !js::is_object(window) || !used.is_finite() || used < 0.0 {
            continue;
        }
        let reset = number_or_nan(window.get("resetAt"));
        let approximate = if window["degraded"] == Value::Bool(true) { "~" } else { "" };
        let text = window_text(name, used, (reset.is_finite() && reset > 0.0).then_some(reset));
        parts.push(format!("{approximate}{text}"));
        fullest = Some(fullest.map_or(used, |held| held.max(used)));
    }
    let fullest = fullest?;
    let routing = &body["routing"];
    match routing["recommendedMode"].as_str() {
        Some("paygo") if routing["paidSpendPolicyAllowsBalance"] == Value::Bool(false) => {
            parts.push("balance not allowed".into());
        }
        Some("paygo") => parts.push("billing balance".into()),
        Some("unavailable") => parts.push("unavailable".into()),
        _ => {}
    }
    if body["state"] == "grace" {
        parts.push("grace period".into());
    }
    Some(plan_quota(&parts, fullest.min(1.0)))
}

/// Z.ai's coding plan. Each `TOKENS_LIMIT` row is a window with a percentage; newer plans answer `CREDIT_LIMIT` rows,
/// whose percentage is a whole number and whose credits are finer. Of two rows for one window the fuller one counts. A
/// `TIME_LIMIT` row is the monthly allowance of tools and no token quota.
fn parse_zai(body: &Value) -> Option<BackendQuota> {
    let mut windows: Vec<(&str, f64, Option<f64>)> = Vec::new();
    for row in body["data"]["limits"].as_array()? {
        let credits = row["type"] == "CREDIT_LIMIT";
        if !credits && row["type"] != "TOKENS_LIMIT" {
            continue;
        }
        let number = |key: &str| number_or_nan(row.get(key));
        let (spent, allowance) = (number("currentValue"), number("usage"));
        let fraction = if credits && spent.is_finite() && allowance.is_finite() && allowance > 0.0 {
            spent / allowance
        } else {
            number("percentage") / 100.0
        };
        let name = match (row["unit"].as_f64(), row["number"].as_f64()) {
            (Some(3.0), Some(5.0)) => "5h",
            (Some(6.0), Some(1.0)) => "week",
            _ => continue,
        };
        if !fraction.is_finite() {
            continue;
        }
        let reset = number("nextResetTime");
        let window = (name, fraction.clamp(0.0, 1.0), (reset.is_finite() && reset > 0.0).then_some(reset));
        match windows.iter_mut().find(|held| held.0 == name) {
            Some(held) if window.1 > held.1 => *held = window,
            Some(_) => {}
            None => windows.push(window),
        }
    }
    let fullest = windows.iter().map(|w| w.1).reduce(f64::max)?;
    let parts: Vec<String> = windows.iter().map(|(name, used, reset)| window_text(name, *used, *reset)).collect();
    let find = |name: &str| windows.iter().find(|w| w.0 == name).map(|w| reading(w.1, w.2));
    Some(BackendQuota { five_hour: find("5h"), weekly: find("week"), ..plan_quota(&parts, fullest) })
}

/// The console's account report behind Z.ai's balance: undocumented, and zero for a plain subscription.
fn parse_zai_balance(body: &Value) -> Option<f64> {
    if body["success"] != Value::Bool(true) {
        return None;
    }
    let data = &body["data"];
    ["availableBalance", "balance"].into_iter().map(|key| stated(data, key)).find(|amount| amount.is_finite())
}

/// Moonshot's open platform: a balance, in the currency of the region. Negative cash is a debt being collected.
fn parse_moonshot(body: &Value, symbol: &str) -> Option<BackendQuota> {
    if body["status"] != Value::Bool(true) || body["code"].as_f64() != Some(0.0) {
        return None;
    }
    let balance = stated(&body["data"], "available_balance");
    if !balance.is_finite() {
        return None;
    }
    let cash = number_or_nan(body["data"].get("cash_balance"));
    let deficit = if cash.is_finite() && cash < 0.0 {
        format!(" \u{b7} {} in deficit", money_text(symbol, cash.abs()))
    } else {
        String::new()
    };
    Some(balance_quota(format!("{}{deficit}", money_text(symbol, balance))))
}

/// One of Kimi's pools: a used ratio and an ISO time. A ratio that is not stated is no pool.
fn kimi_ratio(pool: &Value) -> Option<WindowReading> {
    let ratio = if pool["used_ratio"] == "" { f64::NAN } else { stated(pool, "used_ratio") };
    (ratio.is_finite() && ratio >= 0.0).then(|| reading(ratio.min(1.0), kimi_time(&pool["reset_time"])))
}

fn kimi_time(value: &Value) -> Option<f64> {
    value.as_str().map(date::parse).filter(|at| at.is_finite())
}

/// One of Kimi's older counters, its numbers as strings.
struct KimiCount {
    used: f64,
    /// Neither `used` nor `remaining` could be read when `false`; the counter then reads 0 and stands for nothing.
    reliable: bool,
    reading: WindowReading,
}

fn kimi_count(detail: &Value) -> Option<KimiCount> {
    let limit = number_or_nan(detail.get("limit"));
    if !js::is_object(detail) || !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    let (used, remaining) = (stated(detail, "used"), stated(detail, "remaining"));
    let used = if used.is_finite() && used >= 0.0 {
        Some(used)
    } else {
        (0.0..=limit).contains(&remaining).then_some(limit - remaining)
    };
    let share = (used.unwrap_or(0.0) / limit).clamp(0.0, 1.0);
    let reading = reading(share, kimi_time(&detail["resetTime"]));
    Some(KimiCount { used: used.unwrap_or(0.0), reliable: used.is_some(), reading })
}

/// Kimi's pools lag behind a session: they read 0 while the counters move. A zero beside a counter that has moved,
/// with almost the same reset, is a placeholder, and the counter counts. A monthly pool marks an account whose ratios
/// are real, and the weekly counter has to be readable for either fallback.
fn kimi_resolve(
    ratio: Option<WindowReading>,
    count: Option<&KimiCount>,
    weekly: Option<&KimiCount>,
    has_monthly: bool,
) -> Option<WindowReading> {
    if let (Some(ratio), Some(count)) = (ratio, count)
        && ratio.utilization == Some(0.0)
        && !has_monthly
        && weekly.is_some_and(|w| w.reliable)
        && count.used > 0.0
        && let (Some(counted), Some(pooled)) = (count.reading.reset_at, ratio.reset_at)
        && (counted - pooled).abs() <= 2000.0
    {
        return Some(count.reading);
    }
    ratio.or(count.filter(|c| c.reliable).map(|c| c.reading))
}

/// Kimi for Coding: pools under `usages`, and older counters beside them.
fn parse_kimi(body: &Value) -> Option<BackendQuota> {
    let pools = &body["usages"];
    let monthly = kimi_ratio(&pools["limit_month_total"]);
    let weekly_count = kimi_count(&body["usage"]);
    // The entry whose window is 300 minutes, in whatever unit.
    let session = body["limits"].as_array().into_iter().flatten().find(|entry| {
        let window = &entry["window"];
        let unit = match window["timeUnit"].as_str() {
            Some("TIME_UNIT_MINUTE") => 1.0,
            Some("TIME_UNIT_HOUR") => 60.0,
            Some("TIME_UNIT_DAY") => 1440.0,
            _ => 0.0,
        };
        number_or_nan(window.get("duration")) * unit == 300.0
    });
    let session_count = session.and_then(|entry| kimi_count(&entry["detail"]));
    // Plans differ in their windows. In an answer with pools a window it does not name does not exist; one without is
    // the old format, where the counters are all there is.
    let resolve = |key: &str, count: Option<&KimiCount>| {
        let named = !js::is_object(pools) || pools.get(key).is_some();
        named.then(|| kimi_resolve(kimi_ratio(&pools[key]), count, weekly_count.as_ref(), monthly.is_some())).flatten()
    };
    let five_hour = resolve("limit_5h", session_count.as_ref());
    let weekly = resolve("limit_7d", weekly_count.as_ref());
    let windows: Vec<(&str, f64, Option<f64>)> = [("5h", five_hour), ("week", weekly), ("month", monthly)]
        .into_iter()
        .filter_map(|(name, window)| window.map(|w| (name, w.utilization.unwrap_or(0.0), w.reset_at)))
        .collect();
    let fullest = windows.iter().map(|w| w.1).reduce(f64::max)?;
    let parts: Vec<String> = windows.iter().map(|(name, used, reset)| window_text(name, *used, *reset)).collect();
    Some(BackendQuota { five_hour, weekly, monthly, ..plan_quota(&parts, fullest) })
}

/// The provider of an upstream URL, `None` for one we cannot read. By its host, a subdomain included.
pub fn provider_for(upstream: Option<&str>) -> Option<&'static BackendQuotaProvider> {
    let url = parse_url(upstream?).ok()?;
    let name = url.host_str()?;
    let host = url.port().map_or_else(|| name.to_string(), |port| format!("{name}:{port}")).to_lowercase();
    PROVIDERS.iter().find(|p| host.strip_suffix(p.host).is_some_and(|rest| rest.is_empty() || rest.ends_with('.')))
}

/// Whether an account with this upstream has a reading that can be fetched.
pub fn has_backend_quota(upstream: Option<&str>) -> bool {
    provider_for(upstream).is_some()
}

/// Read one backend's quota: `None` when there is nothing to read, an error text for a failure. The caller records the
/// failure and keeps the last value.
pub async fn fetch_backend_quota(
    upstream: Option<&str>,
    credential: &str,
    routing: Option<&RoutingProxy>,
) -> Option<Result<BackendQuota, String>> {
    let provider = provider_for(upstream).filter(|_| !credential.is_empty())?;
    let read = read_quota(provider, upstream?, credential, routing).await;
    Some(match read {
        Ok(read) => read,
        Err(err) => Err(if err.message.is_empty() { err.name.to_string() } else { err.message.clone() }),
    })
}

async fn read_quota(
    provider: &BackendQuotaProvider,
    upstream: &str,
    credential: &str,
    routing: Option<&RoutingProxy>,
) -> Result<Result<BackendQuota, String>> {
    let get = |url: String, timeout_ms: f64| {
        let mut headers = Headers::from([("accept", "application/json")]);
        match provider.auth {
            Auth::Bearer => headers.set("authorization", format!("Bearer {credential}")),
            Auth::BareKey => {
                headers.set("authorization", credential);
                headers.set("accept-language", "en-US,en");
            }
        }
        let options = UpstreamOptions {
            headers,
            signal: Some(AbortSignal::timeout(timeout_ms)),
            routing: routing.cloned(),
            ..UpstreamOptions::default()
        };
        async move { proxy_fetch(&url, options).await }
    };
    let res = get(resolve_url(upstream, provider.path)?, TIMEOUT_MS).await?;
    if !res.ok() {
        return Ok(Err(format!("HTTP {}", res.status)));
    }
    let Some(body) = read_json_bounded(res, RESPONSE_LIMIT).await? else { return Ok(Err("response too large".into())) };
    let mut quota = (provider.parse)(&body);
    if let Some(balance) = &provider.balance {
        // An extra: its failure costs nothing but itself, and its own deadline bounds the wait. A zero says nothing:
        // it is what a healthy subscription reads, and alone it would hide that the plan was not understood.
        let read = async {
            const REPORT: &str = "/api/biz/account/query-customer-account-report";
            let res = get(resolve_url(balance.origin.unwrap_or(upstream), REPORT)?, BALANCE_TIMEOUT_MS).await?;
            if res.ok() { read_json_bounded(res, RESPONSE_LIMIT).await } else { Ok(None) }
        };
        let amount = read.await.ok().flatten().as_ref().and_then(parse_zai_balance).filter(|amount| *amount != 0.0);
        if let Some(amount) = amount {
            let text = money_text(balance.symbol, amount);
            quota = Some(match quota {
                Some(quota) => BackendQuota { text: format!("{} \u{b7} balance {text}", quota.text), ..quota },
                None => balance_quota(text),
            });
        }
    }
    Ok(quota.map(|quota| BackendQuota { at: now_ms(), ..quota }).ok_or_else(|| "unrecognized response".into()))
}

/// `new URL(path, base)`.
fn resolve_url(base: &str, path: &str) -> Result<String> {
    let url = parse_url(base)?.join(path).map_err(|err| Error::type_error(err.to_string()))?;
    Ok(url.into())
}

/// A JSON body of at most `limit` bytes; `None` when it is larger, by its own word or in fact.
pub async fn read_json_bounded(res: FetchResponse, limit: usize) -> Result<Option<Value>> {
    let declared = res.header("content-length").map_or(0.0, js::parse_number);
    if declared.is_finite() && declared > limit as f64 {
        return Ok(None);
    }
    let mut body = res.body;
    let mut read = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if read.len() + chunk.len() > limit {
            return Ok(None);
        }
        read.extend_from_slice(&chunk);
    }
    js::parse_bytes(&read).map(Some)
}

#[cfg(test)]
mod tests;
