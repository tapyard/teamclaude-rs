//! Codex rate-limit headers (`src/codex-quota.js`).
//!
//! Limits arrive in families: the unnamed one is account-wide, the named ones (with `-limit-name`) are scoped to a
//! model. `primary` and `secondary` are positions, not durations, so windows are told apart by `window-minutes`.

use indexmap::IndexMap;

use crate::js;
use crate::transport::Headers;

const FIVE_HOUR_MINUTES: f64 = 300.0;
const SEVEN_DAY_MINUTES: f64 = 10080.0;
const WINDOW_TOLERANCE: f64 = 0.1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowBucket {
    FiveHour,
    Weekly,
}

/// The bucket of a window of this many minutes; any other length is dropped.
pub fn window_bucket(minutes: f64) -> Option<WindowBucket> {
    let near = |target: f64| (minutes - target).abs() <= target * WINDOW_TOLERANCE;
    if near(FIVE_HOUR_MINUTES) {
        Some(WindowBucket::FiveHour)
    } else if near(SEVEN_DAY_MINUTES) {
        Some(WindowBucket::Weekly)
    } else {
        None
    }
}

#[derive(Default)]
struct RawWindow {
    used_percent: Option<f64>,
    window_minutes: Option<f64>,
    reset_at: Option<f64>,
}

#[derive(Default)]
struct Family {
    name: Option<String>,
    /// `primary` and `secondary`, in the order first stated.
    windows: IndexMap<&'static str, RawWindow>,
}

/// `x-codex-[<slug>-](primary|secondary)-(used-percent|window-minutes|reset-at)`.
fn window_header(key: &str) -> Option<(&str, &'static str, &'static str)> {
    let rest = key.strip_prefix("x-codex-")?;
    for field in ["used-percent", "window-minutes", "reset-at"] {
        let Some(head) = rest.strip_suffix(field).and_then(|h| h.strip_suffix('-')) else { continue };
        for position in ["primary", "secondary"] {
            let Some(slug) = head.strip_suffix(position) else { continue };
            if slug.is_empty() {
                return Some(("", position, field));
            }
            if let Some(slug) = slug.strip_suffix('-').filter(|s| !s.is_empty()) {
                return Some((slug, position, field));
            }
        }
    }
    None
}

/// The `x-codex-*` headers by family slug, `""` for the account-wide one.
fn collect_families(headers: &Headers) -> IndexMap<String, Family> {
    let mut families: IndexMap<String, Family> = IndexMap::new();
    for (name, value) in headers.iter() {
        let key = name.to_lowercase();
        let value = js::trim(&value);
        if value.is_empty() {
            continue;
        }
        let named = key.strip_prefix("x-codex-").and_then(|k| k.strip_suffix("-limit-name"));
        if let Some(slug) = named.filter(|s| !s.is_empty()) {
            families.entry(slug.into()).or_default().name = Some(value.into());
            continue;
        }
        let Some((slug, position, field)) = window_header(&key) else { continue };
        let window = families.entry(slug.into()).or_default().windows.entry(position).or_default();
        let number = Some(js::parse_number(value));
        match field {
            "used-percent" => window.used_percent = number,
            "window-minutes" => window.window_minutes = number,
            _ => window.reset_at = number,
        }
    }
    families
}

/// One window reading: utilization 0 to 1, reset epoch ms.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuotaWindow {
    pub utilization: f64,
    pub reset_at: Option<f64>,
}

#[derive(Clone, Copy, Default)]
struct Classified {
    five_hour: Option<QuotaWindow>,
    weekly: Option<QuotaWindow>,
}

/// A window with no duration, a zero one or an unparseable utilization is dropped: a zeroed window is how this API
/// says "not applicable", and 0% used would look like full headroom.
fn classify(windows: &IndexMap<&'static str, RawWindow>) -> Classified {
    let mut out = Classified::default();
    for w in windows.values() {
        let Some(minutes) = w.window_minutes.filter(|m| m.is_finite() && *m > 0.0) else { continue };
        let Some(percent) = w.used_percent.filter(|p| p.is_finite()) else { continue };
        let Some(bucket) = window_bucket(minutes) else { continue };
        let reading = Some(QuotaWindow {
            utilization: percent / 100.0,
            // Epoch seconds upstream.
            reset_at: w.reset_at.filter(|r| r.is_finite() && *r > 0.0).map(|r| r * 1000.0),
        });
        match bucket {
            WindowBucket::FiveHour => out.five_hour = reading,
            WindowBucket::Weekly => out.weekly = reading,
        }
    }
    out
}

/// A model-scoped weekly bucket.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelBucket {
    pub slug: String,
    pub name: String,
    pub utilization: f64,
    pub reset_at: Option<f64>,
}

/// The fields of `account.quota` the headers stated; each absent one is left as it was. `model_buckets` is empty
/// where the sample leaves `modelBuckets` out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexQuota {
    pub unified_5h: Option<f64>,
    pub unified_5h_reset: Option<f64>,
    pub unified_7d: Option<f64>,
    pub unified_7d_reset: Option<f64>,
    pub model_buckets: Vec<ModelBucket>,
}

/// Parse Codex rate-limit headers. All absent means "this response carried no quota", which is normal.
pub fn parse_codex_quota(headers: &Headers) -> CodexQuota {
    let families = collect_families(headers);
    let mut quota = CodexQuota::default();
    let account = families.get("").map(|f| classify(&f.windows)).unwrap_or_default();
    if let Some(w) = account.five_hour {
        quota.unified_5h = Some(w.utilization);
        quota.unified_5h_reset = w.reset_at.filter(|r| *r != 0.0);
    }
    if let Some(w) = account.weekly {
        quota.unified_7d = Some(w.utilization);
        quota.unified_7d_reset = w.reset_at.filter(|r| *r != 0.0);
    }
    let mut scoped_five_hour: Option<QuotaWindow> = None;
    for (slug, family) in &families {
        if slug.is_empty() {
            continue;
        }
        let scoped = classify(&family.windows);
        // Tightest wins, taken before the weekly guard drops a family that states only a 5h window.
        if let Some(w) = scoped.five_hour
            && scoped_five_hour.is_none_or(|held| w.utilization > held.utilization)
        {
            scoped_five_hour = Some(w);
        }
        let Some(weekly) = scoped.weekly else { continue };
        quota.model_buckets.push(ModelBucket {
            slug: slug.clone(),
            name: family.name.clone().unwrap_or_else(|| slug.clone()),
            utilization: weekly.utilization,
            reset_at: weekly.reset_at,
        });
    }
    // A subscription states its only 5h window inside a named family: the account's session window wearing a
    // model's name. It fills the shared bucket only when the account-wide family left it empty.
    if quota.unified_5h.is_none()
        && let Some(w) = scoped_five_hour
    {
        quota.unified_5h = Some(w.utilization);
        quota.unified_5h_reset = w.reset_at.filter(|r| *r != 0.0);
    }
    quota
}

/// Upstream keeps counting past a limit, so `>=`; a window not stated is not spent.
fn is_spent(utilization: Option<f64>) -> bool {
    utilization.is_some_and(|u| u >= 1.0)
}

/// The windows these headers report as spent: `5h` and `weekly` are account-wide, `<name> weekly` is one model
/// family's bucket. Every family is read, since a subscription states its 5h window inside a named one.
pub fn codex_spent_windows(headers: &Headers) -> Vec<String> {
    let quota = parse_codex_quota(headers);
    let mut spent = Vec::new();
    if is_spent(quota.unified_5h) {
        spent.push("5h".to_string());
    }
    if is_spent(quota.unified_7d) {
        spent.push("weekly".to_string());
    }
    spent.extend(
        quota.model_buckets.iter().filter(|b| is_spent(Some(b.utilization))).map(|b| format!("{} weekly", b.name)),
    );
    spent
}

/// Whether a `codex_spent_windows` label is a window the whole account shares; only those hold the account.
pub fn is_account_wide_codex_window(label: &str) -> bool {
    label == "5h" || label == "weekly"
}

/// The subscription plan upstream reports.
pub fn parse_codex_plan_type(headers: &Headers) -> Option<String> {
    let value = js::trim(headers.get("x-codex-plan-type")?);
    (!value.is_empty()).then(|| value.to_string())
}

/// The limit that metered this response, spelled as the usage probe keys its buckets.
pub fn parse_codex_active_limit(headers: &Headers) -> Option<String> {
    let value = js::trim(headers.get("x-codex-active-limit")?).to_lowercase();
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
#[path = "codex_quota_tests.rs"]
mod tests;
