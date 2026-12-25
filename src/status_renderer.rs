//! `teamclaude status` as text (`src/status-renderer.js`).
//!
//! The input is the answer of `/teamclaude/status`, possibly from an older or a Node server, so every field may be
//! missing or of another type. The output is the sample's, byte for byte: values are converted as JS converts them.
//! Where the sample would throw a `TypeError` (a `null` where an object is due), this renders what it can.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::io::IsTerminal;

use serde_json::Value;

use crate::account_refusal::is_refused_row;
use crate::clock::now_ms;
use crate::ends_at::describe_ends_at;
use crate::js::number::{to_exponential, to_locale_string};
use crate::js::string::pad_end;
use crate::js::{self, date, utf16_slice};
use crate::model::{
    family_label, find_family_block, gating_utilization, held_family_refusals, model_glob_overlaps,
    resolve_fleet_threshold, resolve_max_spend_minor, resolve_max_usage, resolve_switch_threshold, spend_cap_reached,
    switch_threshold_diffs,
};
use crate::refresh_token_expiry::{account_refresh_token_expiry, login_command_for};
use crate::safe_text::{SAFE_LINE_MAX, safe_line, sanitize_text};

const ESC: &str = "\x1b[";
const RESET: &str = "\x1b[0m";

// ── JS values ────────────────────────────────────────────────

/// `a?.b`: `None` is `undefined`.
type Js<'a> = Option<&'a Value>;

static NULL: Value = Value::Null;

fn get<'a>(value: &'a Value, key: &str) -> Js<'a> {
    value.as_object().and_then(|map| map.get(key))
}

/// The value, with `undefined` read as `null`: for the functions which tell the two apart no more.
fn or_null(value: Js<'_>) -> &Value {
    value.unwrap_or(&NULL)
}

/// `x != null`.
fn present(value: Js<'_>) -> Js<'_> {
    value.filter(|v| !v.is_null())
}

/// `x || undefined`.
fn truthy(value: Js<'_>) -> Js<'_> {
    value.filter(|v| js::truthy(v))
}

fn is_true(value: Js<'_>) -> bool {
    truthy(value).is_some()
}

/// `String(x)`.
fn string(value: Js<'_>) -> String {
    value.map_or_else(|| "undefined".into(), js::string_of)
}

/// `String(x || fallback)`.
fn string_or(value: Js<'_>, fallback: &str) -> String {
    truthy(value).map_or_else(|| fallback.into(), js::string_of)
}

/// `Number(x)`.
fn num(value: Js<'_>) -> f64 {
    value.map_or(f64::NAN, js::number_of)
}

/// `Number(x || 0)`.
fn num_or_zero(value: Js<'_>) -> f64 {
    truthy(value).map_or(0.0, js::number_of)
}

/// The number, only when it is one (`Number.isFinite(x)`; no JSON number is not finite).
fn finite(value: Js<'_>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

/// `===` with a string.
fn is_str(value: Js<'_>, expected: &str) -> bool {
    value.and_then(Value::as_str) == Some(expected)
}

/// `safeLine(x, max)`.
fn line(value: Js<'_>, max: usize) -> String {
    safe_line(&string(value), max)
}

/// A name-sized field, fit to print: an account or route name, a glob, a pin.
fn name_text(value: Js<'_>) -> String {
    line(value, 64)
}

/// The elements of `[...(x || [])]`: of an array, or the characters of a string.
fn spread(value: Js<'_>) -> Vec<Cow<'_, Value>> {
    match value {
        Some(Value::Array(items)) => items.iter().map(Cow::Borrowed).collect(),
        Some(Value::String(s)) => s.chars().map(|c| Cow::Owned(Value::String(c.to_string()))).collect(),
        _ => Vec::new(),
    }
}

/// The elements of `x || []` where an array method is called on it.
fn items(value: Js<'_>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// `Object.entries(x || {})`, in JS key order.
fn entries(value: Js<'_>) -> Vec<(String, Cow<'_, Value>)> {
    match value {
        Some(Value::Object(map)) => {
            js::json::js_order(map).into_iter().map(|(k, v)| (k.clone(), Cow::Borrowed(v))).collect()
        }
        _ => spread(value).into_iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect(),
    }
}

/// What `+` makes of two values: text once either side is text, an array or an object.
struct Sum {
    number: f64,
    text: String,
    is_text: bool,
}

impl Sum {
    /// `x || 0`.
    fn of(value: Js<'_>) -> Self {
        let Some(v) = truthy(value) else { return Self { number: 0.0, text: "0".into(), is_text: false } };
        let is_text = matches!(v, Value::String(_) | Value::Array(_) | Value::Object(_));
        Self { number: js::number_of(v), text: js::string_of(v), is_text }
    }

    fn add(self, other: Self) -> Self {
        if self.is_text || other.is_text {
            let text = self.text + &other.text;
            return Self { number: js::parse_number(&text), text, is_text: true };
        }
        let number = self.number + other.number;
        Self { number, text: js::to_string(number), is_text: false }
    }
}

/// `array.sort(compare)` as V8 does it for a short array: binary insertion, after the leading run from eight
/// elements on. It matters only where the comparison is inconsistent (`NaN` out of a subtraction), where the order
/// depends on the algorithm.
fn js_sort<T>(list: &mut [T], compare: impl Fn(&T, &T) -> f64) {
    if list.len() < 2 {
        return;
    }
    let less = |a: &T, b: &T| compare(a, b) < 0.0;
    let mut sorted = 1;
    if list.len() >= 8 {
        let descending = less(&list[1], &list[0]);
        sorted = 2;
        while sorted < list.len() && less(&list[sorted], &list[sorted - 1]) == descending {
            sorted += 1;
        }
        if descending {
            list[..sorted].reverse();
        }
    }
    for start in sorted..list.len() {
        let (mut left, mut right) = (0, start);
        while left < right {
            let mid = (left + right) / 2;
            if less(&list[start], &list[mid]) {
                right = mid;
            } else {
                left = mid + 1;
            }
        }
        list[left..=start].rotate_right(1);
    }
}

// ── Paint ────────────────────────────────────────────────────

/// The colours of the output, or plain text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Paint {
    pub color: bool,
}

impl Paint {
    pub fn new(color: bool) -> Self {
        Self { color }
    }

    pub fn plain() -> Self {
        Self { color: false }
    }

    fn wrap(self, code: &str, value: &str) -> String {
        if self.color { format!("{ESC}{code}m{value}{RESET}") } else { value.to_string() }
    }

    pub fn rgb(self, [r, g, b]: [u8; 3], value: &str) -> String {
        self.wrap(&format!("38;2;{r};{g};{b}"), value)
    }

    pub fn bold(self, value: &str) -> String {
        self.wrap("1", value)
    }

    pub fn dim(self, value: &str) -> String {
        self.wrap("2", value)
    }

    pub fn gray(self, value: &str) -> String {
        self.wrap("90", value)
    }

    pub fn green(self, value: &str) -> String {
        self.wrap("32", value)
    }

    pub fn yellow(self, value: &str) -> String {
        self.wrap("33", value)
    }

    pub fn red(self, value: &str) -> String {
        self.wrap("31", value)
    }

    pub fn blue(self, value: &str) -> String {
        self.wrap("34", value)
    }

    pub fn magenta(self, value: &str) -> String {
        self.wrap("35", value)
    }

    pub fn cyan(self, value: &str) -> String {
        self.wrap("36", value)
    }

    /// The label column of an account's row.
    fn label(self, text: &str) -> String {
        self.dim(&pad_end(text, 8, ' '))
    }
}

/// How `render_status` draws. The default is colour on a terminal and the time now.
#[derive(Clone, Copy, Debug)]
pub struct RenderOptions {
    pub color: bool,
    pub now: f64,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self { color: std::io::stdout().is_terminal(), now: now_ms() }
    }
}

// ── The document ─────────────────────────────────────────────

/// The status readout of a `/teamclaude/status` answer.
pub fn render_status(status: &Value, options: RenderOptions) -> String {
    let now = options.now;
    let paint = Paint::new(options.color);
    let mut lines = Vec::new();
    let off = Value::Null;
    let probe = truthy(get(status, "probe")).unwrap_or(&off);
    let warm = truthy(get(status, "warm")).unwrap_or(&off);
    // In preference order: the account the fleet reaches for first is at the top, the last resort at the bottom.
    let mut accounts = spread(get(status, "accounts"));
    js_sort(&mut accounts, |a, b| num_or_zero(get(a, "priority")) - num_or_zero(get(b, "priority")));
    let blocked: Vec<String> = items(get(status, "blockedModels"))
        .iter()
        .filter_map(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(|p| safe_line(p, 64))
        .collect();
    // Names are cut down once and compared in that form, so a stripped account still matches a stripped marker.
    let current = present(get(status, "currentAccount")).map(|v| name_text(Some(v)));
    // Only adaptive distribution swaps the Active row for a Serving row and lets `>` follow the sessions.
    let adaptive_mode = is_str(get(or_null(get(status, "sessions")), "mode"), "adaptive");

    let row = |label: &str, value: String| format!("{} {value}", paint.dim(&pad_end(label, 12, ' ')));
    lines.push(paint.bold("TeamClaude status"));
    lines.push(row(
        if adaptive_mode { "Serving" } else { "Active" },
        format_active(status, current.as_deref(), adaptive_mode, paint),
    ));
    lines.push(row("Switch at", format_percent_value(get(status, "switchThreshold"))));
    // Only when something is blocked. Without the row a blocked model reads as available.
    if !blocked.is_empty() {
        lines.push(row("Blocked", paint.red(&blocked.join(", "))));
    }
    if let Some(sessions) = truthy(get(status, "sessions")) {
        lines.push(row("Sessions", format_sessions(sessions, paint)));
    }
    let pins = items(get(status, "sessionPins"));
    if !pins.is_empty() {
        lines.push(row("Pinned", format_session_pins(pins, paint)));
    }
    lines.push(row("Probe", format_probe_summary(probe, now, paint)));
    if is_true(get(warm, "enabled")) {
        lines.push(row("Keep-warm", format_probe_summary(warm, now, paint)));
    }
    let server = or_null(get(status, "server"));
    if is_true(get(server, "startedAt")) || present(get(server, "uptimeSeconds")).is_some() {
        lines.push(row("Server", format_server_summary(server, now)));
    }
    // The managed oxinfer instance, only when the config has one.
    let local = or_null(get(status, "localAI"));
    if is_true(get(local, "enabled")) || is_str(get(local, "state"), "error") {
        lines.push(row("Local AI", local_ai_text(local)));
    }
    if let Some(forecast) = fleet_forecast_text(or_null(get(status, "fleetForecast")), now) {
        lines.push(row("Fleet", paint.yellow(&forecast)));
    }
    lines.push(String::new());

    lines.extend(routing_lines(get(status, "routes"), &blocked, paint));

    for account in &accounts {
        account_block(&mut lines, status, probe, account, current.as_deref(), &blocked, adaptive_mode, now, paint);
    }

    // Per-client usage, only when something was attributed.
    let clients = entries(get(status, "clients"));
    if !clients.is_empty() {
        lines.push(paint.bold("Clients"));
        render_usage_entries(&mut lines, clients, now, paint);
        lines.push(String::new());
    }

    // One section per configured usage dimension.
    for (dimension, group) in entries(get(status, "usageDimensions")) {
        let rows = entries(Some(&group));
        if rows.is_empty() {
            continue;
        }
        lines.push(paint.bold(&usage_dimension_title(&dimension)));
        render_usage_entries(&mut lines, rows, now, paint);
        lines.push(String::new());
    }

    js::string::trim_end(&lines.join("\n")).to_string()
}

#[allow(clippy::too_many_arguments, reason = "one account's lines read what the whole document was built from")]
fn account_block(
    lines: &mut Vec<String>,
    status: &Value,
    probe: &Value,
    account: &Value,
    current: Option<&str>,
    blocked: &[String],
    adaptive_mode: bool,
    now: f64,
    paint: Paint,
) {
    lines.push(account_header(account, current, paint, now, adaptive_mode));
    lines.extend(quota_lines(account, now, paint).into_iter().map(|l| format!("  {l}")));
    let own = or_null(get(account, "switchThreshold"));
    let fleet_switch = or_null(get(status, "switchThreshold"));
    let fleet_table = or_null(get(status, "switchThresholds"));
    // The account's OWN threshold for each bucket the row judges, so a table that overrides only one bucket reddens
    // that family alone.
    let threshold_for = |bucket: &str| {
        resolve_switch_threshold(own, bucket, resolve_fleet_threshold(fleet_switch, fleet_table, bucket))
    };
    let mut push = |line: Option<String>| lines.extend(line.map(|l| format!("  {l}")));
    push(model_routing_line(account, threshold_for, blocked, now, paint));
    push(threshold_line(account, status, paint));
    push(egress_proxy_line(account, paint));
    push(ends_at_line(account, now, paint));
    push(unavailable_line(account, paint));
    push(entitlement_line(account, now, paint));
    push(model_denial_line(account, now, paint));
    push(family_refusal_line(account, now, paint));
    push(login_expiry_line(account, paint, now));
    push(long_lived_line(account, paint));
    push(subscription_lost_line(account, paint, now));
    push(spend_line(account, paint));
    let credit = or_null(get(account, "credit"));
    if let Some(text) = credit_text(credit, now).filter(|t| !t.is_empty()) {
        let short = is_true(get(credit, "error"))
            || is_true(get(credit, "incomplete"))
            || finite(get(credit, "remainingMinor")) == Some(0.0);
        let text = safe_line(&text, 400);
        push(Some(format!("{} {}", paint.label("Credit"), if short { paint.yellow(&text) } else { text })));
    }
    push(reset_credit_line(account, paint, now));
    push(auto_redeem_line(account, paint));
    let quota = or_null(get(account, "quota"));
    push(
        outside_spend_text(or_null(get(quota, "outsideSpend")))
            .filter(|t| !t.is_empty())
            .map(|t| format!("{} {t}", paint.label("Outside"))),
    );
    push(forecast_text(or_null(get(quota, "forecast")), now).map(|t| format!("{} {t}", paint.label("Forecast"))));
    push(Some(format!("{} {}", paint.label("Usage"), format_usage(get(account, "usage"), now))));
    let account_name = name_text(get(account, "name"));
    push(Some(format!("{} {}", paint.label("Probe"), format_account_probe(&account_name, probe, now, paint))));
    push(
        adaptive_for(status, &account_name)
            .map(|a| format!("{} {}", paint.label("Adaptive"), format_adaptive(a, paint))),
    );
    lines.push(String::new());
}

fn render_usage_entries(lines: &mut Vec<String>, mut rows: Vec<(String, Cow<'_, Value>)>, now: f64, paint: Paint) {
    let total = |c: &Value| Sum::of(get(c, "inputTokens")).add(Sum::of(get(c, "outputTokens"))).number;
    js_sort(&mut rows, |(_, a), (_, b)| total(b) - total(a));
    for (name, c) in &rows {
        let tokens = format!(
            "{} in / {} out",
            format_number(num(get(c, "inputTokens"))),
            format_number(num(get(c, "outputTokens")))
        );
        let last = parse_ts(get(c, "lastUsed")).filter(|t| *t != 0.0);
        let last = last.map_or_else(String::new, |last| format!(", last {}", format_ago(last, now)));
        // WebSocket channels (Remote Control) are counted apart and shown only where a client opened one.
        let connections =
            truthy(get(c, "connections")).map_or_else(String::new, |n| format!(", {} ws", js::string_of(n)));
        let name = paint.cyan(&pad_end(&safe_line(name, SAFE_LINE_MAX), 20, ' '));
        lines.push(format!("  {name} {} req{connections}, {tokens}{last}", string_or(get(c, "requests"), "0")));
    }
}

fn usage_dimension_title(name: &str) -> String {
    let safe = safe_line(name, SAFE_LINE_MAX);
    format!("{} usage", capitalized(&safe))
}

/// `s.charAt(0).toUpperCase() + s.slice(1)`: a character outside the BMP is half a pair to `charAt`, and stays.
fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) if first.len_utf16() == 1 => first.to_uppercase().chain(chars).collect(),
        _ => s.to_string(),
    }
}

// ── Why an account is out of rotation ────────────────────────

/// What `unavailable` in a status row means, in the operator's terms: whether the refusal was upstream's or the
/// proxy's own policy.
pub const UNAVAILABLE_TEXT: [(&str, &str); 20] = [
    ("disabled", "disabled by operator"),
    ("throttled", "upstream 429 hold"),
    ("exhausted", "marked exhausted"),
    ("error", "account error (see logs)"),
    ("upstream-rejected", "upstream reports quota rejected"),
    ("quota", "local switch threshold reached"),
    ("capped", "account usage cap reached (maxUsage)"),
    ("spend-capped", "extra-usage spend cap reached (maxSpend)"),
    ("advisor-capped", "advisor model's usage cap reached (maxUsage)"),
    ("entitlement", "upstream refused this account for the organization (cooldown)"),
    ("credits-required", "the plan needs usage credits for this model's family (held, then re-checked)"),
    ("routing", "the account's routing proxy is unreachable (cooldown)"),
    ("billing", "upstream billing refused usage (held, then retried); check billing or purchase credits"),
    ("credential", "upstream rejected its API key with a 401 (cooldown, then retried)"),
    ("route", "no route allows this account"),
    ("local-only", "local AI: serves only the models its modelMap or a route sends it"),
    ("advisor-quota", "advisor model's weekly bucket spent"),
    ("advisor-route", "no route allows the advisor model"),
    ("advisor-stripped", "drops the advisor tool (stripRequestFields: tools.advisor)"),
    ("cordoned", "cordoned: takes no new conversations"),
];

/// The `billing` reason on a key with a `credit` setting, held until the credit renews rather than for a cooldown.
const BILLING_CREDIT_TEXT: &str =
    "upstream billing refused usage: the credit is spent until the cycle renews (re-enable to retry sooner)";

/// The local AI instance in one line, from the status payload's `localAI`.
pub fn local_ai_text(local: &Value) -> String {
    if !js::truthy(local) {
        return "not configured".into();
    }
    let version =
        truthy(get(local, "version")).map_or_else(|| "oxinfer".into(), |v| format!("oxinfer {}", line(Some(v), 16)));
    let count = |key: &str| {
        let n = num(get(local, key));
        if n == 0.0 || n.is_nan() { "?".to_string() } else { js::to_string(n) }
    };
    let state = get(local, "state");
    match state.and_then(Value::as_str) {
        Some("running") => format!("running: {version}, pid {}, port {}", count("pid"), count("port")),
        Some("starting") => format!("starting {version}"),
        Some("installing") => "installing oxinfer".into(),
        Some("stopped") if is_true(get(local, "idle")) => {
            format!("stopped after {} idle minutes; the next local request starts it", count("idleShutdownMinutes"))
        }
        Some("stopped") => "stopped; the next local request starts it".into(),
        Some("error") => {
            let why = safe_line(&string_or(get(local, "error"), "unknown"), 160);
            let retry = truthy(get(local, "restartAt"))
                .map_or_else(String::new, |at| format!(" (retry at {})", line(Some(at), 30)));
            format!("error: {why}{retry}")
        }
        Some("disabled") => "not enabled".into(),
        _ => line(state, 20),
    }
}

/// A spend record of the wire as text (`formatMoney`).
pub(crate) fn format_money_value(spend: &Value) -> String {
    let unknown = || "unknown".to_string();
    if !js::truthy(spend) {
        return unknown();
    }
    let exponent = present(get(spend, "exponent")).map_or(Some(2.0), Value::as_f64);
    let Some(exponent) = exponent.filter(|e| js::is_integer(*e) && (0.0..=6.0).contains(e)) else {
        return unknown();
    };
    let digits = exponent as usize;
    let currency = get(spend, "currency");
    let symbol = match currency.map(js::string_of).as_deref() {
        Some("USD") => "$",
        Some("EUR") => "\u{20ac}",
        Some("GBP") => "\u{a3}",
        Some("JPY") => "\u{a5}",
        _ => "",
    };
    let unit = |minor: &Value| {
        let text = to_locale_string(js::number_of(minor) / 10f64.powi(digits as i32), digits, digits);
        // The code instead of a symbol nobody has for it.
        if !symbol.is_empty() {
            format!("{symbol}{text}")
        } else {
            match truthy(currency) {
                Some(code) => format!("{text} {}", js::string_of(code)),
                None => text,
            }
        }
    };
    match (present(get(spend, "usedMinor")).map(unit), present(get(spend, "limitMinor")).map(unit)) {
        (None, None) => unknown(),
        (None, Some(limit)) => format!("cap {limit}"),
        (Some(used), None) => used,
        (Some(used), Some(limit)) => format!("{used} of {limit}"),
    }
}

/// `maxSpend` in the minor units of the `spend` record, `None` without a valid cap.
fn spend_cap_minor(max_spend: Js<'_>, spend: &Value) -> Option<f64> {
    resolve_max_spend_minor(finite(max_spend), present(get(spend, "exponent")).map(|e| e.as_f64().unwrap_or(f64::NAN)))
}

/// The paid-overage warning, or `None` when this account cannot bill and never has: the quota bars measure an
/// allowance that simply runs out, and this says that running out is billable here.
pub fn spend_line(account: &Value, paint: Paint) -> Option<String> {
    let spend = truthy(get(&account["quota"], "spend"))?;
    let spent = num_or_zero(get(spend, "usedMinor")) > 0.0;
    let enabled = is_true(get(spend, "enabled"));
    if !enabled && !spent {
        return None;
    }
    let amount = format_money_value(spend);
    // The operator's own ceiling, beside the figure it is judged against.
    let max_spend = get(account, "maxSpend");
    let cap = spend_cap_minor(max_spend, spend).map_or_else(String::new, |minor| {
        let mut shown = spend.as_object().cloned().unwrap_or_default();
        shown.insert("usedMinor".into(), js::value::number(minor));
        shown.insert("limitMinor".into(), Value::Null);
        format!(", cap {}", format_money_value(&Value::Object(shown)))
    });
    let label = paint.label("Spend");
    if enabled {
        let reached = spend_cap_reached(
            finite(max_spend),
            enabled,
            Some(num_or_zero(get(spend, "usedMinor"))),
            present(get(spend, "exponent")).map(|e| e.as_f64().unwrap_or(f64::NAN)),
        );
        let text = if reached {
            format!("spend cap reached — {amount} used this month{cap}")
        } else if spent {
            format!("billing real money — {amount} used this month{cap}")
        } else {
            format!("can bill real money past its plan limits — {amount} used{cap}")
        };
        let text = format!("\u{26a0} {text}");
        return Some(format!("{label} {}", if spent { paint.red(&text) } else { paint.yellow(&text) }));
    }
    // Not enabled, but money was spent this month: say why it is off now.
    let why = if is_true(get(spend, "userDisabled")) {
        "now disabled by the account holder".to_string()
    } else if let Some(reason) = truthy(get(spend, "disabledReason")) {
        format!("now off ({})", line(Some(reason), 64))
    } else {
        "now off".into()
    };
    Some(format!("{label} {}", paint.yellow(&format!("{amount} spent this month, {why}"))))
}

// ── Read-outs shared with the other screens ──────────────────

/// The order of the weekly windows: the shared one first, then by name as JS compares strings.
fn window_order(a: &str, b: &str) -> Ordering {
    match (a == "unified7d", b == "unified7d") {
        (true, _) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => a.encode_utf16().cmp(b.encode_utf16()),
    }
}

/// `week`, `Fable week`, for a quota key.
fn week_label(key: &str) -> String {
    let family = match key {
        "unified7d" => String::new(),
        "unified7dFable" => "fable".into(),
        "unified7dSonnet" => "sonnet".into(),
        _ => key.strip_prefix("scoped:").unwrap_or(key).to_string(),
    };
    if family.is_empty() { "week".into() } else { format!("{} week", capitalized(&family)) }
}

/// The windows of an object, in the order they are read out.
fn windows(value: &Value) -> Vec<(String, Cow<'_, Value>)> {
    let mut windows = entries(Some(value));
    windows.sort_by(|(a, _), (b, _)| window_order(a, b));
    windows
}

/// Spend elsewhere, one phrase per weekly window, or `None` when the account reports none. A window nobody could
/// measure never reads `0%`: that would be "nothing", not "no answer".
pub fn outside_spend_text(outside_spend: &Value) -> Option<String> {
    let parts: Vec<String> = windows(outside_spend)
        .iter()
        .map(|(key, v)| {
            let label = week_label(key);
            let state = get(v, "state");
            match finite(get(v, "share")) {
                Some(share) if is_str(state, "measured") => {
                    let percent = js::to_fixed(js::round(share * 1000.0) / 10.0, 1);
                    format!("{percent}% of the {label} went elsewhere")
                }
                _ if is_str(state, "not_measurable") => format!("{label}: not measurable"),
                _ => format!("{label}: not observed (quota probe off?)"),
            }
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" \u{00b7} "))
}

/// The prepaid-credit read-out of an API key (a `creditView`), or `None` when it has none. A spend that was not
/// read never shows as zero.
pub fn credit_text(credit: &Value, now: f64) -> Option<String> {
    if !matches!(credit, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    let exp = finite(get(credit, "exponent")).unwrap_or(2.0);
    // Outside what `toLocaleString` takes the sample throws.
    let digits = if (0.0..=100.0).contains(&exp.floor()) { exp.floor() as usize } else { 2 };
    let currency = get(credit, "currency");
    let symbol = if is_str(currency, "USD") { "$" } else { "" };
    let money = |minor: Js<'_>| {
        let text = to_locale_string(num(minor) / 10f64.powf(exp), digits, digits);
        match truthy(currency) {
            _ if !symbol.is_empty() => format!("{symbol}{text}"),
            Some(code) => format!("{text} {}", js::string_of(code)),
            None => text,
        }
    };
    let ago = |stamp: Js<'_>| {
        let t = stamp.and_then(Value::as_str).map(date::parse).filter(|t| t.is_finite())?;
        let minutes = js::round((now - t) / 60_000.0).max(0.0);
        Some(if minutes < 1.0 {
            "just now".to_string()
        } else if minutes < 60.0 {
            format!("{}m ago", js::to_string(minutes))
        } else {
            let hours = js::round(minutes / 60.0);
            if hours < 48.0 {
                format!("{}h ago", js::to_string(hours))
            } else {
                format!("{}d ago", js::to_string(js::round(hours / 24.0)))
            }
        })
    };
    let mut parts = Vec::new();
    let amount = get(credit, "amountMinor").filter(|v| v.is_number());
    let amount = amount.map_or_else(|| "?".to_string(), |v| money(Some(v)));
    match get(credit, "remainingMinor").filter(|v| v.is_number()) {
        None => parts.push(format!("{amount} credit, spend not read yet")),
        Some(remaining) => {
            let at_most = if is_true(get(credit, "upperBound")) { "at most " } else { "" };
            let mut left = format!("{at_most}{} of {amount} left", money(Some(remaining)));
            let exceeded = get(credit, "exceededMinor");
            if num(exceeded) > 0.0 {
                left += &format!(", exceeded by {}", money(exceeded));
            } else {
                let zero = Value::from(0);
                left += &format!(" ({} spent)", money(truthy(get(credit, "spentMinor")).or(Some(&zero))));
            }
            parts.push(left);
        }
    }
    let cycle_end = get(credit, "cycleEnd").and_then(Value::as_str);
    if let Some(cycle_end) = cycle_end
        && let end = date::parse(cycle_end)
        && end.is_finite()
    {
        let hours = ((end - now) / 3_600_000.0).floor().max(0.0);
        let left = if hours >= 48.0 {
            format!("{}d", js::to_string((hours / 24.0).floor()))
        } else {
            format!("{}h", js::to_string(hours))
        };
        parts.push(format!("renews in {left} ({})", utf16_slice(cycle_end, 0, 10)));
    }
    if is_str(get(credit, "source"), "admin") {
        let read = ago(get(credit, "asOf")).map_or_else(String::new, |read| format!(", read {read}"));
        parts.push(format!("Admin API cost report{read}"));
    } else if is_str(get(credit, "source"), "local") {
        let since = get(credit, "trackedSince").and_then(Value::as_str);
        let since = since.map_or_else(String::new, |s| format!(", since {}", utf16_slice(s, 0, 10)));
        parts.push(format!("estimate: replies through this proxy only{since}"));
    }
    if let Some(incomplete) = truthy(get(credit, "incomplete")) {
        let replies = get(incomplete, "replies");
        let names = items(get(incomplete, "models"))
            .iter()
            .map(|m| present(get(m, "model")).map_or_else(String::new, js::string_of))
            .collect::<Vec<_>>()
            .join(", ");
        let ending = if finite(replies) == Some(1.0) { "y" } else { "ies" };
        let names = if names.is_empty() { names } else { format!(" ({names})") };
        parts.push(format!("incomplete: {} unpriced repl{ending}{names}", string_or(replies, "0")));
    }
    if let Some(error) = truthy(get(credit, "error")) {
        let failed = ago(get(error, "at")).map_or_else(String::new, |at| format!(" ({at})"));
        parts.push(format!("cost report failed: {}{failed}", string(get(error, "message"))));
    }
    Some(parts.join(" \u{00b7} "))
}

/// A span in the two read-outs of a forecast: `45m`, `31h`, `3d5h`.
fn forecast_span(ms: f64) -> String {
    let minutes = js::round(ms / 60_000.0).max(1.0);
    if minutes < 60.0 {
        return format!("{}m", js::to_string(minutes));
    }
    let hours = js::round(minutes / 60.0);
    if hours < 48.0 {
        return format!("{}h", js::to_string(hours));
    }
    let days = (hours / 24.0).floor();
    let rest = hours % 24.0;
    if rest != 0.0 {
        format!("{}d{}h", js::to_string(days), js::to_string(rest))
    } else {
        format!("{}d", js::to_string(days))
    }
}

/// The fleet forecast as one line, or `None` when there is none.
pub fn fleet_forecast_text(fleet: &Value, now: f64) -> Option<String> {
    let all_out = finite(get(fleet, "allOutAt"))?;
    let out = all_out > now;
    let bucket = if is_str(get(fleet, "boundBy"), "5h") { "5h" } else { "weekly" };
    let when = if out { format!("in ~{}", forecast_span(all_out - now)) } else { "now".into() };
    let mut text = format!("all accounts out {when} ({bucket})");
    if let Some(back) = finite(get(fleet, "firstBackAt")).filter(|back| *back > now) {
        text += &if out {
            format!(", first back {} later", forecast_span(back - all_out))
        } else {
            format!(", first back in {}", forecast_span(back - now))
        };
    }
    Some(text)
}

/// The burn-rate forecast of one account, one phrase per weekly window which at the learned rate reaches its switch
/// threshold before it resets; `None` when there is nothing to warn about.
pub fn forecast_text(forecast: &Value, now: f64) -> Option<String> {
    let parts: Vec<String> = windows(forecast)
        .iter()
        .filter_map(|(key, v)| {
            let at = finite(get(v, "reachesThresholdAt")).filter(|at| *at > now)?;
            let reset = finite(get(v, "resetAt")).filter(|reset| *reset > now);
            if reset.is_some_and(|reset| at >= reset) {
                return None;
            }
            let pct = finite(get(v, "threshold"))
                .map_or_else(|| "its threshold".into(), |t| format!("{}%", js::to_string(js::round(t * 100.0))));
            let reach = forecast_span(at - now);
            // Rounded apart, the two can print alike; the threshold still comes first.
            let resets = match reset.map(|reset| forecast_span(reset - now)) {
                None => String::new(),
                Some(text) if text == reach => ", just before it resets".into(),
                Some(text) => format!(", resets in {text}"),
            };
            Some(format!("{} reaches {pct} in ~{reach}{resets}", week_label(key)))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" \u{00b7} "))
}

/// Whether an account's Session row is drawn. A plan without a five-hour window has none to draw; a reading that is
/// still there is drawn whatever the flag says, as it may keep the account out of rotation.
pub fn show_session_row(quota: &Value) -> bool {
    get(quota, "sessionWindowStated") != Some(&Value::Bool(false)) || present(get(quota, "unified5h")).is_some()
}

/// `show_session_row`'s rule for the shared weekly window, which a Team seat lacks.
pub fn show_weekly_row(quota: &Value) -> bool {
    get(quota, "weeklyWindowStated") != Some(&Value::Bool(false)) || present(get(quota, "unified7d")).is_some()
}

// ── Reset credits ────────────────────────────────────────────

/// How long a reset-credit reading is worth showing: only the usage probe refreshes the count, and it is off by
/// default. A week is the longest Codex window.
pub const RESET_CREDIT_MAX_AGE_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// The reported resets by kind, each with when it lapses: `general` (every Codex credit, and a Claude reset of the
/// shared windows) and `fable`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ResetKinds {
    pub general: f64,
    pub fable: f64,
    pub general_expires_at: Option<f64>,
    pub fable_expires_at: Option<f64>,
}

/// Nothing for a reading too old or without a positive count, and nothing for a kind past its own expiry. A reading
/// without `fableExpiresAt` has one `expiresAt` for all it holds.
pub fn held_reset_kinds(quota: &Value, now: f64) -> ResetKinds {
    let Some(credits) = get(quota, "resetCredits") else { return ResetKinds::default() };
    let Some(available) = finite(get(credits, "available")).filter(|a| *a > 0.0) else {
        return ResetKinds::default();
    };
    if finite(get(credits, "seenAt")).is_some_and(|seen| now - seen > RESET_CREDIT_MAX_AGE_MS) {
        return ResetKinds::default();
    }
    let general_expires_at = finite(get(credits, "expiresAt"));
    let fable_expires_at = match get(credits, "fableExpiresAt") {
        Some(own) => own.as_f64(),
        None => general_expires_at,
    };
    let mut fable = finite(get(credits, "fable")).filter(|f| *f > 0.0).map_or(0.0, |f| f.min(available));
    let mut general = available - fable;
    // A grant past its stated expiry is gone whatever the last reading said.
    if general_expires_at.is_some_and(|at| at <= now) {
        general = 0.0;
    }
    if fable_expires_at.is_some_and(|at| at <= now) {
        fable = 0.0;
    }
    ResetKinds {
        general,
        fable,
        general_expires_at: general_expires_at.filter(|_| general != 0.0),
        fable_expires_at: fable_expires_at.filter(|_| fable != 0.0),
    }
}

/// How many reset credits to report for this quota.
pub fn held_reset_credits(quota: &Value, now: f64) -> f64 {
    let kinds = held_reset_kinds(quota, now);
    kinds.general + kinds.fable
}

/// How many of the reported resets are Fable resets.
pub fn held_fable_resets(quota: &Value, now: f64) -> f64 {
    held_reset_kinds(quota, now).fable
}

/// The free-reset-credit line, or `None` when the account holds none. The reading's age rides along, since it says
/// how much the count is worth.
pub fn reset_credit_line(account: &Value, paint: Paint, now: f64) -> Option<String> {
    let quota = &account["quota"];
    let credits = &quota["resetCredits"];
    let ResetKinds { general, fable, general_expires_at, fable_expires_at } = held_reset_kinds(quota, now);
    if general == 0.0 && fable == 0.0 {
        return None;
    }
    // Both kinds held on different dates are dated in place; else the one date goes with the notes.
    let both = general > 0.0 && fable > 0.0 && general_expires_at != fable_expires_at;
    let dated = |text: String, at: Option<f64>| match at {
        Some(at) if both => format!("{text} (expires {})", format_duration(at - now)),
        _ => text,
    };
    let mut held = Vec::new();
    if general != 0.0 {
        let unit = if general == 1.0 { "credit" } else { "credits" };
        held.push(dated(format!("{} free rate-limit reset {unit}", js::to_string(general)), general_expires_at));
    }
    if fable != 0.0 {
        let unit = if fable == 1.0 { "reset" } else { "resets" };
        held.push(dated(format!("{} Fable {unit}", js::to_string(fable)), fable_expires_at));
    }
    let mut notes = Vec::new();
    if finite(get(credits, "applicable")) == Some(0.0) {
        notes.push("none applicable to a window right now".to_string());
    }
    let sole = if general != 0.0 { general_expires_at } else { fable_expires_at };
    if let Some(at) = sole.filter(|_| !both) {
        notes.push(format!("expires {}", format_duration(at - now)));
    }
    if let Some(seen) = finite(get(credits, "seenAt")) {
        notes.push(format!("as of {}", format_ago(seen.min(now), now)));
    }
    let note = if notes.is_empty() { String::new() } else { format!(" — {}", notes.join(", ")) };
    Some(format!("{} {}{}", paint.label("Reset"), paint.cyan(&held.join(", ")), paint.gray(&note)))
}

/// Whether the automatic policy may spend one of the account's reset credits, why not, and what a credit spent now
/// would buy. Only where the payload carries the block.
pub fn auto_redeem_line(account: &Value, paint: Paint) -> Option<String> {
    let view = get(account, "autoRedeem").filter(|v| matches!(v, Value::Object(_) | Value::Array(_)))?;
    let weeks = get(view, "creditValueWeeks");
    // As the server states them, so that the two cannot disagree on one line; worked back for an older server.
    let days = finite(get(view, "daysToReset")).unwrap_or_else(|| num(weeks) * 7.0);
    let value = finite(weeks).map_or_else(
        || "credit value unknown (no reset time)".to_string(),
        |weeks| format!("credit worth {} of a week ({}d to reset)", js::to_fixed(weeks, 2), js::to_fixed(days, 1)),
    );
    let state = if is_true(get(view, "armed")) {
        paint.green("armed")
    } else {
        let why = truthy(get(view, "exemptReason"))
            .map_or_else(String::new, |r| paint.gray(&format!(" — {}", line(Some(r), 160))));
        format!("{}{why}", paint.yellow("exempt"))
    };
    Some(format!("{} {state}{}", paint.label("Redeem"), paint.gray(&format!(", {value}"))))
}

// ── Lines of one account ─────────────────────────────────────

/// Upstream refused the account itself: its words, and its link when the shortened words lost it.
fn refusal_text(err: &Value) -> String {
    let detail = line(get(err, "detail"), 200);
    let link = truthy(get(err, "link"))
        .map(js::string_of)
        .filter(|link| !detail.contains(link.as_str()))
        .map_or_else(String::new, |link| format!(" {}", sanitize_text(&link)));
    format!("refused by upstream: {detail}{link} — once resolved, run: {}", line(get(err, "remedy"), 40))
}

/// `; last good refresh 3d ago` beside a rejected refresh token, when this process saw one succeed. The sample
/// counts from the real time here, not from the time the document is rendered at.
fn last_good_refresh(account: &Value, err: &Value) -> String {
    match finite(get(account, "lastRefreshAt")) {
        Some(at) if is_str(get(err, "code"), "refresh_rejected") => {
            format!("; last good refresh {}", format_ago(at, now_ms()))
        }
        _ => String::new(),
    }
}

/// Why the account is out of rotation, or `None` while it is in it.
pub fn unavailable_line(account: &Value, paint: Paint) -> Option<String> {
    let reason = truthy(get(account, "unavailable"))?;
    let is = |name: &str| reason.as_str() == Some(name);
    // Not blocked: it keeps serving the conversations on it, and says how many.
    if is("cordoned") {
        let left = finite(get(account, "cordonRemaining"))
            .map_or_else(String::new, |n| format!("; {} still on it", js::to_string(n)));
        let text = paint.yellow(&format!("takes no new conversations{left}"));
        return Some(format!("{} {text}", paint.label("Cordoned")));
    }
    // A refusal outlasts a cap or a cooldown ranked above it, so it is named whatever `unavailable` says, short of
    // the operator's own disable.
    let refused = !is("disabled") && is_refused_row(account);
    let err = if is("error") { truthy(get(account, "errorReason")) } else { None };
    let text = if refused {
        refusal_text(&account["errorReason"])
    } else if is("billing") && is_str(get(account, "billingHold"), "credit") {
        BILLING_CREDIT_TEXT.to_string()
    } else if let Some(err) = err {
        format!(
            "needs a re-login: {}{} — run: {}",
            line(get(err, "detail"), 120),
            last_good_refresh(account, err),
            line(get(err, "remedy"), 40)
        )
    } else {
        let key = js::string_of(reason);
        UNAVAILABLE_TEXT
            .iter()
            .find(|(known, _)| *known == key)
            .map_or_else(|| safe_line(&key, 64), |(_, text)| (*text).to_string())
    };
    // An account serving as the extra-usage fallback reads as out of quota like any other, yet is taking traffic
    // and billing for it.
    if is_true(get(account, "onExtraUsage")) {
        // Past its threshold by the operator's own choice, the line says what it is doing, not that it is blocked.
        if get(account, "preferExtraUsage") == Some(&Value::Bool(true)) && is_true(get(account, "fallbackTier")) {
            let text = paint.red("serving on extra usage (paid overage), billing");
            return Some(format!("{} {text}", paint.label("Usage")));
        }
        let serving = paint.red("\u{2014} serving on extra usage (paid overage), billing");
        return Some(format!("{} {} {serving}", paint.label("Blocked"), paint.yellow(&text)));
    }
    // Past its switch threshold, yet the fallback could still serve from it. Paid credits are claimed only when the
    // spend reading says overage is on upstream.
    let tier = get(account, "fallbackTier");
    let spend = &account["quota"]["spend"];
    let capacity = if is_str(tier, "free") {
        Some("included quota available past switch threshold")
    } else if is_str(tier, "paid") && get(spend, "enabled") == Some(&Value::Bool(true)) {
        Some("subscription usage credits available")
    } else {
        None
    };
    if let Some(capacity) = capacity {
        let policy = if get(account, "preferExtraUsage") == Some(&Value::Bool(true)) {
            "extra-usage preference enabled"
        } else {
            "fallback after normal rotation"
        };
        return Some(format!("{} {} ({policy})", paint.label("Fallback"), paint.yellow(capacity)));
    }
    Some(format!("{} {}", paint.label("Blocked"), paint.yellow(&text)))
}

/// When the account's refresh token (or long-lived token) lapses; yellow, with the command, once close or past.
pub fn login_expiry_line(account: &Value, paint: Paint, now: f64) -> Option<String> {
    if !js::truthy(account) {
        return None;
    }
    let view = account_refresh_token_expiry(account, now)?;
    let label = paint.label("Login");
    if !view.warn {
        return Some(format!("{label} {}", view.text));
    }
    let run = paint.gray(&format!("\u{2014} run: {}", login_command_for(account)));
    Some(format!("{label} {} {run}", paint.yellow(&view.text)))
}

/// Why a `login --long-lived` account shows less than its neighbours.
pub fn long_lived_line(account: &Value, paint: Paint) -> Option<String> {
    (get(account, "longLived") == Some(&Value::Bool(true))).then(|| {
        format!(
            "{} long-lived, inference only: plan and usage are not read, quota is taken from response headers",
            paint.label("Token")
        )
    })
}

/// A whole number is a count; anything else off the wire is one.
fn count_of(value: Js<'_>) -> f64 {
    finite(value).filter(|n| js::is_safe_integer(*n)).unwrap_or(1.0)
}

/// Upstream's refusal outlives its cooldown, so the account reads as denied until it serves again.
fn entitlement_line(account: &Value, now: f64, paint: Paint) -> Option<String> {
    let denial = truthy(get(account, "entitlementDenial"))?;
    let since = format_ago(num(get(denial, "since")), now);
    let count = count_of(get(denial, "count"));
    let when = if count > 1.0 { format!("{} in a row, first {since}", js::to_string(count)) } else { since };
    let detail = present(get(denial, "detail")).map_or_else(String::new, js::string_of);
    let text = Some(safe_line(&detail, 200)).filter(|t| !t.is_empty());
    let text = text.unwrap_or_else(|| "OAuth entitlement denied".into());
    Some(format!("{} {} {}", paint.label("Denied"), paint.yellow(&text), paint.dim(&format!("\u{2014} {when}"))))
}

/// `safeLine(x ?? '', max)`.
fn line_or_empty(value: Js<'_>, max: usize) -> String {
    present(value).map_or_else(String::new, |v| safe_line(&js::string_of(v), max))
}

/// A plan that does not serve a model bars only that model, so the account still reads active above.
fn model_denial_line(account: &Value, now: f64, paint: Paint) -> Option<String> {
    let denials = items(get(account, "modelDenials"));
    if denials.is_empty() {
        return None;
    }
    let models: Vec<String> = denials
        .iter()
        .map(|d| {
            let count = count_of(get(d, "count"));
            let wait = match parse_ts(get(d, "until")) {
                Some(until) if until > now => format!("retry in {}", format_duration(until - now)),
                _ => "re-admitted".into(),
            };
            let model = Some(line_or_empty(get(d, "model"), 64)).filter(|m| !m.is_empty());
            let row = if count > 1.0 { format!(", {} in a row", js::to_string(count)) } else { String::new() };
            format!("{} ({wait}{row})", model.as_deref().unwrap_or("?"))
        })
        .collect();
    let text = paint.yellow(&format!("plan does not serve {}", models.join(", ")));
    Some(format!("{} {text}", paint.label("Models")))
}

/// A family the plan wants usage credits for bars only that family.
pub fn family_refusal_line(account: &Value, now: f64, paint: Paint) -> Option<String> {
    let refusals = items(get(account, "familyRefusals"));
    if refusals.is_empty() {
        return None;
    }
    let families: Vec<String> = refusals
        .iter()
        .map(|r| {
            let count = count_of(get(r, "count"));
            let why =
                if is_str(get(r, "reason"), "allowance-spent") { "included allowance spent" } else { "not in plan" };
            let wait = match parse_ts(get(r, "until")) {
                Some(until) if until > now => format!("re-check in {}", format_duration(until - now)),
                _ => "re-checked on the next request".into(),
            };
            let family = Some(line_or_empty(get(r, "family"), 16)).filter(|f| !f.is_empty());
            let family = family_label(family.as_deref().unwrap_or("other"));
            let row = if count > 1.0 { format!(", {} in a row", js::to_string(count)) } else { String::new() };
            format!("{family} {why} (usage credits required; {wait}{row})")
        })
        .collect();
    Some(format!("{} {}", paint.label("Credits"), paint.yellow(&families.join(", "))))
}

pub fn subscription_lost_line(account: &Value, paint: Paint, now: f64) -> Option<String> {
    let lost = truthy(get(account, "subscriptionLost"))?;
    let since = parse_ts(get(lost, "since")).filter(|t| *t != 0.0);
    let when = since.map_or_else(String::new, |since| format!(" (since {})", format_ago(since.min(now), now)));
    let text = format!("its OAuth profile no longer shows the Claude {} plan{when}", line(get(lost, "plan"), 16));
    let remedy = paint.gray("\u{2014} renew the plan or disable the account");
    Some(format!("{} {} {remedy}", paint.label("Plan"), paint.yellow(&text)))
}

/// The short name of a threshold's bucket, as `teamclaude threshold <bucket>=<pct>` takes it.
pub(crate) fn bucket_tag_label(bucket: &str) -> &str {
    match bucket {
        // The account's own bare number or table default is no quota window a reader would recognise.
        "default" => "at",
        "unified5h" => "5h",
        "unified7d" => "7d",
        "unified7dSonnet" => "sonnet",
        "unified7dFable" => "fable",
        other => other,
    }
}

/// `switch at 100%`: the account's own `switchThreshold`, only where it moves rotation away from the fleet's.
pub fn threshold_line(account: &Value, status: &Value, paint: Paint) -> Option<String> {
    let fleet = or_null(get(status, "switchThreshold"));
    let table = or_null(get(status, "switchThresholds"));
    let diffs = switch_threshold_diffs(or_null(get(account, "switchThreshold")), |bucket| {
        resolve_fleet_threshold(fleet, table, bucket)
    });
    if diffs.is_empty() {
        return None;
    }
    let parts: Vec<String> =
        diffs.iter().map(|d| format!("{} {}", bucket_tag_label(&d.bucket), format_percent(d.value))).collect();
    Some(format!("{} {}", paint.label("Switch"), paint.cyan(&format!("switch {}", parts.join(", ")))))
}

/// `describeRouting` of whatever a payload holds as a routing object.
pub(crate) fn describe_routing_value(routing: &Value) -> String {
    let field = |key: &str| string(get(routing, key));
    let auth = truthy(get(routing, "username")).map_or_else(String::new, |user| {
        let password = if is_true(get(routing, "password")) { ":***" } else { "" };
        format!("{}{password}@", js::string_of(user))
    });
    format!("{}://{auth}{}:{}", field("protocol"), field("host"), field("port"))
}

/// The account's own egress proxy, password masked, or `None`: the fleet path needs no line.
pub fn egress_proxy_line(account: &Value, paint: Paint) -> Option<String> {
    let routing = truthy(get(account, "routing"))?;
    let text = match routing {
        Value::String(s) => s.clone(),
        other => describe_routing_value(other),
    };
    Some(format!("{} {}", paint.label("Egress"), paint.cyan(&format!("via {text}"))))
}

/// The end time the operator set for the account; yellow while ahead, when it moves traffic.
pub fn ends_at_line(account: &Value, now: f64, paint: Paint) -> Option<String> {
    let ends_at = finite(get(account, "endsAt")).filter(|t| *t > 0.0)?;
    let text = describe_ends_at(ends_at, now);
    let text = if ends_at > now { paint.yellow(&text) } else { paint.gray(&text) };
    Some(format!("{} {text}", paint.label("Ends")))
}

// ── Header rows ──────────────────────────────────────────────

/// Paint a route's globs in its configured colour, cyan by default.
fn paint_route(paint: Paint, color: Js<'_>, value: &str) -> String {
    match color.and_then(Value::as_str).map(str::to_lowercase).as_deref() {
        Some("red") => paint.red(value),
        Some("green") => paint.green(value),
        Some("yellow") => paint.yellow(value),
        Some("blue") => paint.blue(value),
        Some("magenta") => paint.magenta(value),
        _ => paint.cyan(value),
    }
}

/// The routing table: the model globs of each route and the accounts it can use, coloured by eligibility.
fn routing_lines(routes: Js<'_>, blocked: &[String], paint: Paint) -> Vec<String> {
    let routes = items(routes);
    if routes.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![paint.bold("Routing")];
    for route in routes {
        let globs: Vec<String> = items(get(route, "match")).iter().map(|g| name_text(Some(g))).collect();
        // A route whose every glob is blocked carries no traffic: say so, not the accounts it will never reach.
        let route_blocked =
            !globs.is_empty() && globs.iter().all(|g| blocked.iter().any(|p| model_glob_overlaps(p, g)));
        let accounts = if route_blocked {
            paint.red("blocked")
        } else {
            let names: Vec<String> = items(get(route, "accounts"))
                .iter()
                .map(|a| {
                    let name = name_text(get(a, "name"));
                    if is_true(get(a, "eligible")) { paint.green(&name) } else { paint.red(&name) }
                })
                .collect();
            Some(names.join(" ")).filter(|n| !n.is_empty()).unwrap_or_else(|| paint.gray("(none)"))
        };
        let tag = if is_true(get(route, "autocreated")) {
            paint.dim(" (auto)")
        } else {
            truthy(get(route, "bucket")).map_or_else(String::new, |b| paint.dim(&format!(" [{}]", name_text(Some(b)))))
        };
        let pin = truthy(get(route, "pinned"))
            .map_or_else(String::new, |p| paint.dim(&format!(" [pinned: {}]", name_text(Some(p)))));
        // Padded as plain text, painted after, so that the codes do not count.
        let label = paint_route(paint, get(route, "color"), &pad_end(&globs.join(", "), 16, ' '));
        lines.push(format!("  {label} {} {accounts}{tag}{pin}", paint.dim("→")));
    }
    lines.push(String::new());
    lines
}

/// A session count off the wire: anything that is no number is zero.
fn session_count(account: &Value) -> f64 {
    finite(get(account, "sessions")).unwrap_or(0.0)
}

/// Not adaptive, the rotation cursor is the active account. Adaptive distribution never moves the cursor, so the
/// accounts that carry sessions are named instead and the cursor is called what it is.
fn format_active(status: &Value, current: Option<&str>, adaptive_mode: bool, paint: Paint) -> String {
    let current = current.filter(|c| !c.is_empty()).unwrap_or("none");
    if !adaptive_mode {
        return paint.cyan(current);
    }
    let mut serving: Vec<&Value> = items(get(status, "accounts")).iter().filter(|a| session_count(a) > 0.0).collect();
    let cursor = paint.dim(&format!("cursor {current}"));
    if serving.is_empty() {
        return format!("{} {cursor}", paint.dim("idle"));
    }
    serving.sort_by(|a, b| session_count(b).total_cmp(&session_count(a)));
    let named: Vec<String> = serving
        .iter()
        .map(|a| format!("{} {}", paint.cyan(&name_text(get(a, "name"))), paint.dim(&js::to_string(session_count(a)))))
        .collect();
    format!("{}  {cursor}", named.join(&paint.dim(" · ")))
}

fn account_header(account: &Value, current: Option<&str>, paint: Paint, now: f64, follow_sessions: bool) -> String {
    let name = name_text(get(account, "name"));
    let sessions = session_count(account);
    let is_current = if follow_sessions { sessions > 0.0 } else { current == Some(name.as_str()) };
    let marker = if is_current { paint.cyan(">") } else { " ".into() };
    let shown = if is_current { paint.bold(&name) } else { name };
    let state = format_account_status(account, now, paint);
    let org = truthy(get(account, "orgName"))
        .map_or_else(String::new, |org| format!(" {}", paint.dim(&name_text(Some(org)))));
    let sess = if sessions != 0.0 {
        let buckets = format_session_buckets(get(account, "sessionsByBucket"));
        format!(" {}", paint.dim(&format!("{} sess{buckets}", js::to_string(sessions))))
    } else {
        String::new()
    };
    let flag = |key: &str, text: &'static str| {
        if get(account, key) == Some(&Value::Bool(true)) { text } else { "" }
    };
    // The opt-in shows even while unused, so that one can tell which accounts would start billing.
    let extra = flag("allowExtraUsage", ", extra usage allowed");
    let last = flag("afterResets", ", after resets");
    let detail =
        format!("({}, prio {}{extra}{last})", line(get(account, "type"), 16), string_or(get(account, "priority"), "0"));
    format!("{marker} {shown} {} {state}{org}{sess}", paint.dim(&detail))
}

/// `3f2a1b9c → api-1, 9d0e4c11 → work`: each pinned session and the account it is held on.
pub fn format_session_pins(pins: &[Value], paint: Paint) -> String {
    let text = |p: &Value, key: &str| safe_line(&present(get(p, key)).map_or_else(String::new, js::string_of), 64);
    pins.iter()
        .map(|p| format!("{} → {}", text(p, "session"), paint.cyan(&text(p, "account"))))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `2 active / 3 known · distributing`, naming which rule distributes, or how many are left while it drains.
fn format_sessions(sessions: &Value, paint: Paint) -> String {
    let count = |key: &str| string_or(get(sessions, key), "0");
    let mode = if is_str(get(sessions, "mode"), "adaptive") {
        paint.green("adapting")
    } else if is_str(get(sessions, "mode"), "load") {
        paint.green("distributing by load")
    } else if is_true(get(sessions, "distribute")) {
        paint.green("distributing")
    } else if let Some(draining) = truthy(get(sessions, "draining")) {
        paint.yellow(&format!("draining {}", js::string_of(draining)))
    } else {
        paint.dim("single-account")
    };
    format!("{} active / {} known {} {mode}", count("active"), count("known"), paint.dim("·"))
}

/// A weekly bucket by the family an operator thinks in. `unified7d` is shared, hence `opus+`.
fn bucket_label(key: Js<'_>) -> String {
    match key.map(js::string_of).as_deref() {
        Some("unified7d") => "opus+".into(),
        Some("unified7dFable") => "fable".into(),
        Some("unified7dSonnet") => "sonnet".into(),
        _ => line(key, 24),
    }
}

/// ` (opus+ 2, fable 1)`, only where there is a split to show.
fn format_session_buckets(by_bucket: Js<'_>) -> String {
    let mut held: Vec<(String, f64)> = entries(by_bucket)
        .into_iter()
        .filter_map(|(bucket, n)| n.as_f64().filter(|n| *n > 0.0).map(|n| (bucket, n)))
        .collect();
    if held.len() < 2 {
        return String::new();
    }
    held.sort_by(|a, b| b.1.total_cmp(&a.1));
    let parts: Vec<String> = held
        .into_iter()
        .map(|(bucket, n)| format!("{} {}", bucket_label(Some(&Value::String(bucket))), js::to_string(n)))
        .collect();
    format!(" ({})", parts.join(", "))
}

// ── Adaptive distribution ────────────────────────────────────

/// A number of the adaptive read-out, or `?` when the payload did not carry one.
fn pct(value: Js<'_>, digits: usize) -> String {
    finite(value).map_or_else(|| "?".into(), |x| format!("{}%", js::to_fixed(x * 100.0, digits)))
}

fn fixed(value: Js<'_>, digits: usize) -> String {
    finite(value).map_or_else(|| "?".into(), |x| js::to_fixed(x, digits))
}

/// The adaptive row of an account, matched on the stripped name its header was drawn with.
fn adaptive_for<'a>(status: &'a Value, name: &str) -> Option<&'a Value> {
    items(get(status, "adaptive"))
        .iter()
        .find(|r| matches!(r, Value::Object(_) | Value::Array(_)) && name_text(get(r, "name")) == name)
}

/// What the score is measured against: a Codex row names its own window, any other the Claude bucket.
fn adaptive_label(a: &Value) -> String {
    if !is_str(get(a, "provider"), "codex") {
        return bucket_label(get(a, "bucket"));
    }
    let window = match get(a, "window").map(js::string_of).as_deref() {
        Some("unified7d") => "weekly",
        Some("unified5h") => "5h",
        _ => "window",
    };
    format!("codex {window}")
}

/// The plan: the ChatGPT plan's name for Codex, else the Claude multiplier.
fn adaptive_plan(a: &Value, paint: Paint) -> String {
    if is_str(get(a, "provider"), "codex") {
        let plan = get(a, "planType").and_then(Value::as_str).map_or_else(String::new, |p| safe_line(p, 32));
        return if plan.is_empty() { paint.dim("plan unknown") } else { format!("plan {plan}") };
    }
    match present(get(a, "planWeight")) {
        None => paint.dim("plan unknown"),
        Some(w) => format!("plan {}x", w.as_f64().map_or_else(|| "?".into(), js::to_string)),
    }
}

/// `next` is the deterministic routing result; `weight` is the score normalised across competitors.
fn format_adaptive(a: &Value, paint: Paint) -> String {
    let mut parts = Vec::new();
    let family = adaptive_label(a);
    let prefix =
        if is_true(get(a, "next")) { format!("{} {} ", paint.green("next"), paint.dim("·")) } else { String::new() };
    let pressure = is_str(get(a, "scoring"), "pressure");
    parts.push(match present(get(a, "weight")) {
        // Every candidate scored zero; `0%` everywhere would read as a router that stopped.
        None => {
            let why = if pressure { "all zero" } else { "all reserved" };
            format!("{prefix}{}", paint.yellow(&format!("weight n/a ({why}, {family})")))
        }
        Some(_) => format!("{prefix}{}", paint.bold(&format!("weight {} of {family}", pct(get(a, "weight"), 0)))),
    });
    parts.push(format!("{} sess / {} inflight", fixed(get(a, "sessions"), 0), fixed(get(a, "inFlight"), 0)));
    if pressure {
        // The score is P over load: no head, plan weight or concurrency cap went into it.
        let p = finite(get(a, "placementPressure")).map_or_else(|| "?".into(), |p| to_exponential(p, 2));
        parts.push(format!("P {p}"));
        if let Some(room) = get(a, "fiveHourFactor").filter(|v| v.is_number()) {
            parts.push(format!("5h room {}", pct(Some(room), 0)));
        }
    } else {
        parts.push(format!("head {} of {}", pct(get(a, "headroom"), 1), pct(get(a, "threshold"), 0)));
        parts.push(adaptive_plan(a, paint));
        parts.push(format!("conc {}", fixed(get(a, "concCap"), 1)));
    }
    let text = parts.join(&paint.dim("  ·  "));
    if is_true(get(a, "competing")) { text } else { format!("{} {text}", paint.dim("(not competing)")) }
}

fn format_account_status(account: &Value, now: f64, paint: Paint) -> String {
    let mut parts = Vec::new();
    if is_true(get(account, "disabled")) {
        parts.push(paint.gray("disabled"));
    }
    if get(account, "cordoned") == Some(&Value::Bool(true)) {
        parts.push(paint.yellow("cordoned"));
    }
    let status = Some(safe_line(&string_or(get(account, "status"), "unknown"), 32)).filter(|s| !s.is_empty());
    let status = status.unwrap_or_else(|| "unknown".into());
    parts.push(match status.as_str() {
        "active" => paint.green(&status),
        "throttled" => paint.yellow(&status),
        "error" | "exhausted" => paint.red(&status),
        _ => status,
    });
    let until = |key: &str| parse_ts(get(account, key)).filter(|at| *at != 0.0 && *at > now);
    if let Some(at) = until("rateLimitedUntil") {
        parts.push(format!("throttle {}", format_duration(at - now)));
    }
    if let Some(at) = until("entitlementDeniedUntil") {
        parts.push(paint.yellow(&format!("entitlement cooldown {}", format_duration(at - now))));
    }
    if let Some(at) = until("routingFailedUntil") {
        parts.push(paint.yellow(&format!("routing proxy down, retry in {}", format_duration(at - now))));
    }
    if let Some(at) = until("credentialRejectedUntil") {
        parts.push(paint.yellow(&format!("API key rejected (401), retry in {}", format_duration(at - now))));
    }
    // A credit hold can last weeks, so it names the date as well as the wait.
    if let Some(at) = until("billingRejectedUntil") {
        let wait = format_duration(at - now);
        parts.push(paint.yellow(&if is_str(get(account, "billingHold"), "credit") {
            let date = utf16_slice(&date::iso_string(at), 0, 16).replacen('T', " ", 1);
            format!("credit spent, held until {date} UTC (in {wait})")
        } else {
            format!("billing refused, retry in {wait}")
        }));
    }
    parts.join(" / ")
}

// ── Model eligibility and quota ──────────────────────────────

/// Which model families the account can serve, only for one that meters a family apart. The mark mirrors routing:
/// the threshold gates on the higher of the family's bucket and the shared weekly, each family against its own
/// bucket's threshold, the cap against the family's own spend.
fn model_routing_line(
    account: &Value,
    threshold_for: impl Fn(&str) -> f64,
    blocked: &[String],
    now: f64,
    paint: Paint,
) -> Option<String> {
    let q = or_null(truthy(get(account, "quota")));
    // Also metered while only the learned reading is there: a spent one is cleared for revalidation.
    let metered = |family: &str| {
        present(get(q, &format!("unified7d{family}"))).is_some()
            || present(get(or_null(get(q, "scopedWeekly")), &family.to_lowercase())).is_some()
    };
    if !metered("Sonnet") && !metered("Fable") {
        return None;
    }
    let read = |key: &str| present(get(q, key)).map(js::number_of);
    let over_threshold = |v: Option<f64>, bucket: &str| v.is_some_and(|v| v >= threshold_for(bucket));
    let max_usage = or_null(get(account, "maxUsage"));
    // Without the cap a capped family reads ✓ right beside the Blocked line saying it cannot serve.
    let over_cap = |v: Option<f64>, bucket: &str| {
        resolve_max_usage(max_usage, bucket).is_some_and(|cap| v.is_some_and(|v| v >= cap))
    };
    // Blocks every family: the five-hour bucket, and the shared weekly at its cap.
    let shared_over = over_threshold(read("unified5h"), "unified5h")
        || over_cap(read("unified5h"), "unified5h")
        || over_cap(read("unified7d"), "unified7d");
    let credits = held_family_refusals(or_null(get(account, "familyRefusals")), now);
    let patterns = Value::Array(blocked.iter().cloned().map(Value::String).collect());
    let cell = |label: &str, bucket: &str, reset: &str| {
        if credits.contains(&label.to_lowercase()) {
            return format!("{label} {}{}", paint.red("⊘"), paint.dim(" needs credits"));
        }
        // The blocklist outranks quota.
        if find_family_block(&patterns, label).is_some() {
            return format!("{label} {}{}", paint.red("⊘"), paint.dim(" blocked"));
        }
        let weekly_over = over_threshold(gating_utilization(bucket, read), bucket) || over_cap(read(bucket), bucket);
        let mark = if shared_over || weekly_over { paint.red("✗") } else { paint.green("✓") };
        // The weekly half of the mark is a maximum, so it clears once BOTH weekly blockers have rolled: the latest
        // of their resets, or nothing when one is unknown.
        let t = threshold_for(bucket);
        let mut over = Vec::new();
        if read(bucket).is_some_and(|v| v >= t) {
            over.push(parse_ts(get(q, reset)));
        }
        if bucket != "unified7d" && read("unified7d").is_some_and(|v| v >= t) {
            over.push(parse_ts(get(q, "unified7dReset")));
        }
        let reset_at = (!over.is_empty() && over.iter().all(|r| r.is_some_and(|r| r != 0.0)))
            .then(|| over.iter().flatten().fold(f64::NEG_INFINITY, |a, b| a.max(*b)));
        let when = match reset_at {
            Some(at) if weekly_over && at != 0.0 && at > now => paint.dim(&format!(" {}", format_duration(at - now))),
            _ => String::new(),
        };
        format!("{label} {mark}{when}")
    };
    let mut cells = vec![cell("Opus", "unified7d", "unified7dReset")];
    if metered("Sonnet") {
        cells.push(cell("Sonnet", "unified7dSonnet", "unified7dSonnetReset"));
    }
    if metered("Fable") {
        cells.push(cell("Fable", "unified7dFable", "unified7dFableReset"));
    }
    Some(format!("{} {}", paint.label("Models"), cells.join("   ")))
}

fn quota_lines(account: &Value, now: f64, paint: Paint) -> Vec<String> {
    let quota = or_null(truthy(get(account, "quota")));
    let mut lines = Vec::new();
    // A configured cap is drawn on the bucket it caps, so that the budget shows before it binds.
    let max_usage = or_null(get(account, "maxUsage"));
    let cap = |bucket: &str| resolve_max_usage(max_usage, bucket);
    let read = |key: &str| present(get(quota, key));
    let row = |label: &str, key: &str, reset: &str| {
        quota_line(label, read(key).map(js::number_of), get(quota, reset), now, paint, cap(key))
    };
    let buckets = ["unified5h", "unified7d", "unified7dSonnet", "unified7dFable"];
    if buckets.iter().any(|k| read(k).is_some()) {
        if show_session_row(quota) {
            lines.push(row("Session", "unified5h", "unified5hReset"));
        }
        if show_weekly_row(quota) {
            lines.push(row("Weekly", "unified7d", "unified7dReset"));
        }
        if read("unified7dSonnet").is_some() {
            lines.push(row("Sonnet", "unified7dSonnet", "unified7dSonnetReset"));
        }
        if read("unified7dFable").is_some() {
            lines.push(row("Fable", "unified7dFable", "unified7dFableReset"));
        }
        return lines;
    }
    for (label, bucket, limit, remaining) in [
        ("Tokens", "tokens", "tokensLimit", "tokensRemaining"),
        ("Requests", "requests", "requestsLimit", "requestsRemaining"),
    ] {
        if let (Some(limit), Some(remaining)) = (read(limit), read(remaining)) {
            let ratio = 1.0 - js::number_of(remaining) / js::number_of(limit);
            lines.push(quota_line(label, Some(ratio), get(quota, "resetsAt"), now, paint, cap(bucket)));
        }
    }
    // A third-party backend publishes its own figure: a bar where it reports a fraction, its text where not.
    if let Some(backend) = get(quota, "backend")
        && let Some(text) = truthy(get(backend, "text"))
    {
        let label = pad_end(&string_or(get(backend, "label"), "Quota"), 8, ' ');
        let bar = present(get(backend, "utilization"))
            .map_or_else(String::new, |u| format!("{} ", usage_bar(Some(js::number_of(u)), paint, None)));
        lines.push(format!("{} {bar}{}", paint.dim(&label), js::string_of(text)));
    }
    if lines.is_empty() {
        lines.push(format!("{} {}", paint.label("Quota"), paint.gray("unknown")));
    }
    lines
}

/// One bar row. `ratio` is `None` without a reading, NaN for one that is no number.
fn quota_line(label: &str, ratio: Option<f64>, reset_at: Js<'_>, now: f64, paint: Paint, cap: Option<f64>) -> String {
    let reset = parse_ts(reset_at).filter(|at| *at != 0.0 && *at > now);
    let reset = reset.map_or_else(String::new, |at| format!(" reset {}", format_duration(at - now)));
    // The cap is named as well as marked: one bar cell is about 6%.
    let cap_text = cap.map_or_else(String::new, |cap| {
        let text = format!("cap {}", format_percent(cap));
        let reached = ratio.is_some_and(|r| r >= cap);
        format!(" {}", if reached { paint.red(&text) } else { paint.yellow(&text) })
    });
    let percent = ratio.map_or_else(|| "-".into(), format_percent);
    format!("{} {} {percent}{cap_text}{reset}", paint.label(label), usage_bar(ratio, paint, cap))
}

const BAR_WIDTH: usize = 18;

fn usage_bar(ratio: Option<f64>, paint: Paint, cap: Option<f64>) -> String {
    let Some(ratio) = ratio.filter(|r| !r.is_nan()) else {
        return format!("[{}]", paint.gray(&"?".repeat(BAR_WIDTH)));
    };
    let ratio = ratio.clamp(0.0, 1.0);
    let width = BAR_WIDTH as f64;
    let full = js::round(ratio * width) as usize;
    let mut cells: Vec<String> =
        (0..BAR_WIDTH).map(|i| if i >= full { paint.gray("░") } else { paint.rgb(gradient_color(i), "█") }).collect();
    // The cap sits where the bar may not pass, inside it, so that capped and uncapped rows line up.
    if let Some(cap) = cap.filter(|c| *c > 0.0 && *c < 1.0) {
        let at = (BAR_WIDTH - 1).min(js::round(cap * width) as usize);
        if let Some(cell) = cells.get_mut(at) {
            *cell = if ratio >= cap { paint.red("┃") } else { paint.yellow("┃") };
        }
    }
    format!("[{}]", cells.concat())
}

fn gradient_color(index: usize) -> [u8; 3] {
    const GREEN: [f64; 3] = [35.0, 209.0, 96.0];
    const AMBER: [f64; 3] = [245.0, 185.0, 40.0];
    const RED: [f64; 3] = [239.0, 68.0, 68.0];
    let t = index as f64 / (BAR_WIDTH - 1) as f64;
    let (from, to, p) = if t < 0.5 { (GREEN, AMBER, t * 2.0) } else { (AMBER, RED, (t - 0.5) * 2.0) };
    std::array::from_fn(|i| js::round(from[i] + (to[i] - from[i]) * p) as u8)
}

// ── Probes, usage, numbers and times ─────────────────────────

fn format_probe_summary(probe: &Value, now: f64, paint: Paint) -> String {
    if !is_true(get(probe, "enabled")) {
        return paint.gray("off (passive only)");
    }
    let field = |key: &str| string(get(probe, key));
    let mut bits = vec![if is_str(get(probe, "mode"), "reset") {
        format!("daily {} {} → reset {}", field("warmupTime"), field("timezone"), field("resetTime"))
    } else if is_str(get(probe, "mode"), "rolling") {
        let every = format_duration(num(get(probe, "cadenceSeconds")) * 1000.0);
        format!("rolling every {every}, reset anchor {} {}", field("resetTime"), field("timezone"))
    } else {
        format!("on every {}", format_duration(num_or_zero(get(probe, "intervalSeconds")) * 1000.0))
    }];
    if is_true(get(probe, "running")) {
        bits.push(paint.yellow("running"));
    }
    if let Some(last) = parse_ts(get(probe, "lastRunFinishedAt")).filter(|t| *t != 0.0) {
        bits.push(format!("last {}", format_ago(last, now)));
    }
    let next = truthy(get(probe, "nextWarmupAt")).or_else(|| get(probe, "nextRunAt"));
    if let Some(next) = parse_ts(next).filter(|t| *t != 0.0 && *t > now) {
        bits.push(format!("next {}", format_duration(next - now)));
    }
    bits.join(", ")
}

fn format_account_probe(account_name: &str, probe: &Value, now: f64, paint: Paint) -> String {
    let row = items(get(probe, "accounts")).iter().find(|a| is_str(get(a, "name"), account_name));
    if !is_true(get(probe, "enabled")) {
        return paint.gray("off");
    }
    let Some(row) = row else { return paint.gray("never") };
    let state = get(row, "status");
    if is_str(state, "not-applicable") {
        return paint.gray("not applicable");
    }
    let state = match state.and_then(Value::as_str) {
        Some("ok") => paint.green("ok"),
        Some("running") => paint.yellow("running"),
        Some("never") => paint.gray("never"),
        _ => {
            let text = Some(line(state, 32)).filter(|s| !s.is_empty());
            paint.red(text.as_deref().unwrap_or("error"))
        }
    };
    let last = truthy(get(row, "lastProbedAt")).or_else(|| get(row, "startedAt"));
    let when = parse_ts(last).filter(|t| *t != 0.0);
    let when = when.map_or_else(String::new, |last| format!(" {}", format_ago(last, now)));
    let duration =
        finite(get(row, "durationMs")).map_or_else(String::new, |ms| format!(", {}ms", js::to_string(js::round(ms))));
    let error = truthy(get(row, "error")).map_or_else(String::new, |e| format!(", {}", line(Some(e), SAFE_LINE_MAX)));
    format!("{state}{when}{duration}{error}")
}

fn format_usage(usage: Js<'_>, now: f64) -> String {
    let usage = or_null(usage);
    let requests = string_or(get(usage, "totalRequests"), "0");
    let tokens = Sum::of(get(usage, "totalInputTokens")).add(Sum::of(get(usage, "totalOutputTokens"))).number;
    let last = parse_ts(get(usage, "lastUsed")).filter(|t| *t != 0.0);
    let last = last.map_or_else(String::new, |last| format!(", last {}", format_ago(last, now)));
    format!("{requests} req, {} tok{last}", format_number(tokens))
}

fn format_server_summary(server: &Value, now: f64) -> String {
    if let Some(uptime) = present(get(server, "uptimeSeconds")) {
        return format!("up {}", format_duration(js::number_of(uptime) * 1000.0));
    }
    parse_ts(get(server, "startedAt"))
        .filter(|t| *t != 0.0)
        .map_or_else(|| "unknown".into(), |started| format!("up {}", format_duration(now - started)))
}

/// A ratio as a percentage, to a tenth: the switch threshold can be set that finely.
pub fn format_percent(value: f64) -> String {
    if value.is_nan() { "-".into() } else { format!("{}%", js::to_string(js::round(value * 1000.0) / 10.0)) }
}

/// `format_percent` of a payload field.
pub fn format_percent_value(value: Option<&Value>) -> String {
    present(value).map_or_else(|| "-".into(), |v| format_percent(js::number_of(v)))
}

fn format_number(value: f64) -> String {
    let n = if value.is_nan() { 0.0 } else { value };
    if n >= 1_000_000.0 {
        format!("{}m", js::to_fixed(n / 1_000_000.0, 1))
    } else if n >= 1_000.0 {
        format!("{}k", js::to_fixed(n / 1_000.0, 1))
    } else {
        js::to_string(n)
    }
}

fn format_ago(timestamp: f64, now: f64) -> String {
    let delta = now - timestamp;
    if delta < 0.0 { format!("in {}", format_duration(-delta)) } else { format!("{} ago", format_duration(delta)) }
}

fn format_duration(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return "-".into();
    }
    let n = js::to_string;
    let seconds = js::round(ms / 1000.0).max(1.0);
    if seconds < 60.0 {
        return format!("{}s", n(seconds));
    }
    let total = (seconds / 60.0).ceil();
    if total < 60.0 {
        return format!("{}m", n(total));
    }
    let hours = (total / 60.0).floor();
    let minutes = total % 60.0;
    if hours < 24.0 {
        return if minutes != 0.0 { format!("{}h{}m", n(hours), n(minutes)) } else { format!("{}h", n(hours)) };
    }
    let days = (hours / 24.0).floor();
    let rest = hours % 24.0;
    if rest != 0.0 { format!("{}d{}h", n(days), n(rest)) } else { format!("{}d", n(days)) }
}

/// A time of the payload as epoch ms: a number as it is, else what `Date.parse` makes of it.
fn parse_ts(value: Js<'_>) -> Option<f64> {
    match present(value)? {
        Value::Number(n) => n.as_f64(),
        other => Some(date::parse(&js::string_of(other))).filter(|t| !t.is_nan()),
    }
}

#[cfg(test)]
mod tests;
