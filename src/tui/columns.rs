//! What the columns of the account list say (`src/tui.js`, 277–900).
//!
//! An account is a row of the status payload, a JSON object in which any field may be missing or of another type.

use serde_json::{Map, Value};

use crate::account_refusal::ACCOUNT_REFUSAL_CODES;
use crate::clock::now_ms;
use crate::js::string::utf16_slice_from;
use crate::js::{self, date, utf16_len, utf16_slice};
use crate::model::{
    EFFORT_SEP, family_label, gating_utilization, held_family_refusals, resolve_max_spend_minor, switch_threshold_diffs,
};
use crate::provider::{Provider, is_subscription_account, provider_of};
use crate::safe_text::{is_control_like, safe_line};
use crate::status_renderer::{
    describe_routing_value, format_money_value, format_percent, held_fable_resets, held_reset_credits,
};
use crate::tui::text::{ESC, RESET, bold, cyan, dim, display_width, fg, red, truncate, yellow};

/// Bar width bounds: narrow enough that a `2d14h` label fits, wide enough that a wide terminal does not turn the
/// row into one long bar.
pub const BAR_MIN: usize = 5;
pub const BAR_MAX: usize = 20;

/// The floor of the account name column.
pub const NAME_MIN: usize = 12;
/// Providers in declaration order, the order rows and panes are drawn in.
pub const PROVIDER_ORDER: [Provider; 2] = Provider::ALL;
/// The gutter between two provider pools side by side.
pub const PANE_GUTTER: &str = " │ ";
pub const PANE_BAR_FLOOR: usize = 8;
/// The narrowest a list draws both shared bars in, full width and in a pane.
pub const LIST_MIN: usize = 70;
pub const PANE_MIN: usize = 62;
/// Clear space the centred version label needs on each side, or it is left out.
pub const HEAD_GAP: usize = 2;

/// How long a reorder waits after the last move before it is written; longer than a key repeat.
pub const ORDER_SAVE_DELAY_MS: f64 = 400.0;

/// `a?.b` on a value of any type.
fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|map| map.get(key))
}

/// `x != null`.
fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

/// `Number(x)`, a missing key being `undefined`.
fn num(value: Option<&Value>) -> f64 {
    value.map_or(f64::NAN, js::number_of)
}

fn is_true(value: Option<&Value>) -> bool {
    js::value::truthy_opt(value)
}

// ── Order of the account list ────────────────────────────────

/// Where an account sits in the list the operator arranged. One never placed lists after all that were.
pub fn list_rank(account: &Value) -> f64 {
    get(account, "displayOrder").and_then(Value::as_f64).unwrap_or(f64::INFINITY)
}

/// A backend window past its reset is stale, not current; one without a reset is live but unpaced.
pub fn bw_live(window: Option<&Value>) -> Option<&Value> {
    window.filter(|w| js::truthy(w) && (present(get(w, "resetAt")).is_none() || num(get(w, "resetAt")) > now_ms()))
}

fn backend_window<'a>(quota: &'a Value, window: &str) -> Option<&'a Value> {
    bw_live(get(&quota["backend"]["windows"], window))
}

/// The reset the weekly sorts read, backend windows included. A live window without a reset stays unknown: it does
/// not fall through to the monthly one.
fn weekly_reset_of(quota: &Value) -> Option<&Value> {
    if let Some(reset) = present(get(quota, "unified7dReset")) {
        return Some(reset);
    }
    match backend_window(quota, "weekly") {
        Some(weekly) => get(weekly, "resetAt"),
        None => backend_window(quota, "monthly").and_then(|w| get(w, "resetAt")),
    }
}

/// `arranged` is the operator's own order; each of the others puts the account whose window ends soonest first.
pub const ACCOUNT_SORTS: [&str; 5] = ["arranged", "session-reset", "weekly-reset", "sonnet-reset", "fable-reset"];

pub fn account_sort_label(sort: &str) -> Option<&'static str> {
    Some(match sort {
        "arranged" => "arranged",
        "session-reset" => "session reset",
        "weekly-reset" => "weekly reset",
        "sonnet-reset" => "S7 reset",
        "fable-reset" => "F7 reset",
        _ => return None,
    })
}

/// The reset the sort `sort` reads off a quota; `None` for `arranged`, which reads none. A family without a weekly
/// bucket of its own is governed by the shared weekly, as `quota_summary.rs` resolves it.
pub fn sort_reset<'a>(sort: &str, quota: &'a Value) -> Option<&'a Value> {
    let family = |bucket: &str, reset: &str| {
        if present(get(quota, bucket)).is_some() { get(quota, reset) } else { weekly_reset_of(quota) }
    };
    match sort {
        "session-reset" => present(get(quota, "unified5hReset"))
            .or_else(|| backend_window(quota, "fiveHour").and_then(|w| get(w, "resetAt"))),
        "weekly-reset" => weekly_reset_of(quota),
        "sonnet-reset" => family("unified7dSonnet", "unified7dSonnetReset"),
        "fable-reset" => family("unified7dFable", "unified7dFableReset"),
        _ => None,
    }
}

/// The sort key. No reading and a reset already passed both sort last: the second is a window just started over.
pub fn reset_rank(reset: Option<&Value>, now: f64) -> f64 {
    reset.and_then(Value::as_f64).filter(|t| *t > now).unwrap_or(f64::INFINITY)
}

// ── Row categories and tags ──────────────────────────────────

/// Which bars a row draws. The three kinds share no bar, so each is budgeted on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowCategory {
    /// Ses/Wk and the family bars: a subscription, or any unified reading.
    Unified,
    /// The same slots filled from a third-party backend's probed windows.
    Backend,
    /// The Tok/Req pair of an API key.
    Metered,
}

pub fn row_category(account: &Value) -> RowCategory {
    let quota = &account["quota"];
    let read = ["unified5h", "unified7d", "unified7dSonnet", "unified7dFable"];
    if is_subscription_account(account) || read.iter().any(|k| present(get(quota, k)).is_some()) {
        RowCategory::Unified
    } else if present(get(&quota["backend"], "windows")).is_some() {
        RowCategory::Backend
    } else {
        RowCategory::Metered
    }
}

/// The row tag of an account that bills past its plan limits: the month's amount once something is billed, `$`
/// while it merely can be, empty when it cannot; a money cap trails it. ASCII, since the row is budgeted to the cell.
pub fn spend_tag(quota: &Value, max_spend: Option<f64>) -> String {
    let spend = &quota["spend"];
    if !is_true(get(spend, "enabled")) {
        return String::new();
    }
    let used = get(spend, "usedMinor").filter(|u| js::truthy(u)).map_or(0.0, js::number_of);
    let cap = max_spend
        .and_then(|max| resolve_max_spend_minor(Some(max), present(get(spend, "exponent")).map(exponent_of)))
        .map_or_else(String::new, |minor| format!("/{}", compact_money(minor, spend)));
    if used <= 0.0 {
        return format!("${cap}");
    }
    let mut shown = spend.as_object().cloned().unwrap_or_default();
    shown.insert("limitMinor".into(), Value::Null);
    format!("{}{cap}", format_money_value(&Value::Object(shown)))
}

/// An exponent that is no number is no currency's minor unit, not the default.
fn exponent_of(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

/// `20` for a whole-unit cap, `12.5` otherwise.
fn compact_money(minor: f64, spend: &Value) -> String {
    let exponent = present(get(spend, "exponent")).map_or(2.0, exponent_of);
    js::to_string(minor / 10f64.powf(exponent))
}

/// The type column: the auth kind, or the provider's name in a mixed pool; `(mixed, width)`.
pub fn type_column(accounts: &[Value]) -> (bool, usize) {
    let pooled: Vec<Provider> =
        PROVIDER_ORDER.into_iter().filter(|p| accounts.iter().any(|a| provider_of(a) == *p)).collect();
    let mixed = pooled.len() > 1;
    let width = if mixed { pooled.iter().map(|p| p.label().len()).max().unwrap_or(7) } else { 7 };
    (mixed, width)
}

/// `RC1`, `RC2`: the free rate-limit reset credits the account holds (not how many would apply now); Claude's Fable
/// resets count apart as `FR<n>`, since they give back only what Fable used. A reading too old draws nothing.
pub fn reset_credit_tag(quota: &Value, now: f64) -> String {
    let available = held_reset_credits(quota, now);
    let fable = held_fable_resets(quota, now);
    let general = available - fable;
    let tag = |prefix: &str, n: f64| (n != 0.0).then(|| format!("{prefix}{}", js::to_string(n)));
    [tag("RC", general), tag("FR", fable)].into_iter().flatten().collect::<Vec<_>>().join(" ")
}

/// `xu!` while the account serves past its quota and bills for it, `xu` while it is merely allowed to.
pub fn extra_usage_tag(allowed: bool, serving: bool) -> &'static str {
    match (serving, allowed) {
        (true, _) => "xu!",
        (false, true) => "xu",
        _ => "",
    }
}

/// The row tag of an API key's prepaid credit (a `creditView`): what is left or by how much it is exceeded. `~` is
/// the local estimate, `?` an estimate with unpriced replies, `!` a cost-report read that is failing.
pub fn credit_tag(credit: &Value) -> String {
    if !js::truthy(credit) {
        return String::new();
    }
    let error = get(credit, "error").filter(|e| js::truthy(e));
    if present(get(credit, "remainingMinor")).is_none() {
        return match error {
            Some(e) if get(e, "kind").is_some_and(|k| k == "credential") => "cr key!",
            Some(_) => "cr err",
            None => "cr ?",
        }
        .into();
    }
    let money = |minor: &str| {
        let mut spend = Map::new();
        spend.insert("usedMinor".into(), credit[minor].clone());
        spend.insert("limitMinor".into(), Value::Null);
        if let Some(currency) = get(credit, "currency") {
            spend.insert("currency".into(), currency.clone());
        }
        spend.insert("exponent".into(), present(get(credit, "exponent")).cloned().unwrap_or_else(|| 2.into()));
        format_money_value(&Value::Object(spend))
    };
    let estimate = if get(credit, "source").is_some_and(|s| s == "local") { "~" } else { "" };
    let incomplete = if is_true(get(credit, "incomplete")) { "?" } else { "" };
    let failing = if error.is_some() { "!" } else { "" };
    if num(get(credit, "exceededMinor")) > 0.0 {
        return format!("{estimate}{} over{incomplete}{failing}", money("exceededMinor"));
    }
    format!("{estimate}{} left{incomplete}{failing}", money("remainingMinor"))
}

/// The tag's colour: red once nothing is left or nothing could be read, yellow while the figure is short of
/// something, else cyan.
pub fn credit_color(credit: &Value) -> fn(&str) -> String {
    let failing = is_true(get(credit, "error"));
    if present(get(credit, "remainingMinor")).is_none() {
        return if failing { red } else { dim };
    }
    if num(get(credit, "remainingMinor")) <= 0.0 {
        return red;
    }
    if failing || is_true(get(credit, "incomplete")) { yellow } else { cyan }
}

/// What a blocked bucket's bar label reads instead of its name, at the same width.
pub fn blocked_mark(family: &str) -> Option<&'static str> {
    Some(match family {
        "Wk" => "⊘Wk",
        "Sonnet" => "⊘S",
        "Fable" => "⊘F",
        _ => return None,
    })
}

/// The quota key behind each family bar (S7, F7).
pub const FAMILY_BAR_KEYS: [(&str, &str); 2] = [("Sonnet", "unified7dSonnet"), ("Fable", "unified7dFable")];

/// The families this account cannot serve by its quota. A spent shared weekly bars every model and is named `Wk`.
/// A family is judged as the router gates it: its own bucket or the shared weekly, whichever is higher.
pub fn blocked_families(quota: &Value, threshold: impl Fn(&str) -> f64) -> Vec<&'static str> {
    let read = |key: &str| present(get(quota, key)).map(js::number_of);
    if read("unified7d").is_some_and(|used| used >= threshold("unified7d")) {
        return vec!["Wk"];
    }
    FAMILY_BAR_KEYS
        .into_iter()
        .filter(|(_, key)| read(key).is_some())
        .filter(|(_, key)| gating_utilization(key, read).is_some_and(|used| used >= threshold(key)))
        .map(|(label, _)| label)
        .collect()
}

/// `blocked_families`, plus the families the account's plan wants usage credits for.
pub fn barred_families(account: &Value, threshold: impl Fn(&str) -> f64, now: f64) -> Vec<String> {
    let mut out: Vec<String> = blocked_families(&account["quota"], threshold).into_iter().map(str::to_string).collect();
    if out.iter().any(|f| f == "Wk") {
        return out;
    }
    for family in held_family_refusals(&account["familyRefusals"], now) {
        let label = family_label(&family);
        if !out.contains(&label) {
            out.push(label);
        }
    }
    out
}

/// `switch at 100%`, `switch 7d 90%, fable 80%`: where the account's own `switchThreshold` differs from the
/// fleet's, in the words `teamclaude status` uses; empty otherwise.
pub fn switch_threshold_tag(account: &Value, fleet_for: impl Fn(&str) -> f64) -> String {
    let diffs = switch_threshold_diffs(&account["switchThreshold"], fleet_for);
    let parts: Vec<String> = diffs
        .iter()
        .map(|d| format!("{} {}", crate::status_renderer::bucket_tag_label(&d.bucket), format_percent(d.value)))
        .collect();
    if parts.is_empty() { String::new() } else { format!("switch {}", parts.join(", ")) }
}

/// `via socks5h://alice:***@host:1080` for an account with a proxy of its own. Takes the parsed object or the
/// masked string of a status row.
pub fn routing_tag(account: &Value) -> String {
    let routing = &account["routing"];
    let text = match routing {
        _ if !js::truthy(routing) => return String::new(),
        Value::String(s) => s.clone(),
        other => describe_routing_value(other),
    };
    if text.is_empty() { String::new() } else { format!("via {text}") }
}

/// `ends 6d`, `ended`: how long until the end time the operator set; empty without one.
pub fn ends_tag(account: &Value, now: f64) -> String {
    let Some(ends_at) = get(account, "endsAt").and_then(Value::as_f64).filter(|t| *t > 0.0) else {
        return String::new();
    };
    let left = ends_at - now;
    if left <= 0.0 {
        "ended".into()
    } else if left >= 86_400_000.0 {
        format!("ends {}d", js::to_string((left / 86_400_000.0).floor()))
    } else if left >= 3_600_000.0 {
        format!("ends {}h", js::to_string((left / 3_600_000.0).floor()))
    } else {
        format!("ends {}m", js::to_string((left / 60_000.0).floor().max(1.0)))
    }
}

/// The status cell's name for an `errorReason` code.
pub fn error_label(code: Option<&str>) -> &'static str {
    match code {
        Some("account_on_hold") => "on hold",
        Some("refresh_rejected" | "credential_rejected") => "re-login",
        Some(code) if ACCOUNT_REFUSAL_CODES.contains(&code) => "refused",
        _ => "error",
    }
}

// ── Fitting and times ────────────────────────────────────────

/// Fit a line to exactly `w` columns: cut or pad. A cut drops a wide glyph that would straddle the limit, so that
/// too is padded; a short line would leave the last frame's cell on screen.
pub fn fit_line(s: &str, w: usize) -> String {
    let width = display_width(s);
    if width > w {
        let cut = truncate(s, w);
        let pad = w.saturating_sub(display_width(&cut));
        return cut + &" ".repeat(pad);
    }
    s.to_string() + &" ".repeat(w - width)
}

/// A pane's title, `w` columns wide: the label, then a rule to the pane's edge.
pub fn pane_title(label: &str, w: usize) -> String {
    let rule = "─".repeat(w.saturating_sub(display_width(label) + 2).max(1));
    fit_line(&format!(" {} {}", bold(label), dim(&rule)), w)
}

/// A time as these functions take it: `None` where the value is falsy, NaN where it is something but no number.
pub fn reset_arg(value: Option<&Value>) -> Option<f64> {
    value.filter(|v| js::truthy(v)).map(js::number_of)
}

/// Days, hours and minutes of a span in minutes: `45m`, `2h30m`, `3d4h`.
fn span(mins: f64) -> String {
    let n = js::to_string;
    if mins < 60.0 {
        return format!("{}m", n(mins));
    }
    let hours = (mins / 60.0).floor();
    let rest_mins = mins % 60.0;
    if hours < 24.0 {
        return if rest_mins > 0.0 { format!("{}h{}m", n(hours), n(rest_mins)) } else { format!("{}h", n(hours)) };
    }
    let days = (hours / 24.0).floor();
    let rest_hours = hours % 24.0;
    if rest_hours > 0.0 { format!("{}d{}h", n(days), n(rest_hours)) } else { format!("{}d", n(days)) }
}

/// The countdown to a reset; empty without one or once it has passed. See `reset_arg` for `reset`.
pub fn format_reset(reset: Option<f64>, now: f64) -> String {
    let Some(reset) = reset.filter(|r| *r != 0.0) else { return String::new() };
    let ms = reset - now;
    if ms <= 0.0 {
        return String::new();
    }
    span((ms / 60_000.0).ceil())
}

/// The time until `until`, rounded up to one unit (`59m`, `23h`, `31d`): short enough for a status column.
pub fn coarse_wait(until: Option<f64>, now: f64) -> String {
    let Some(until) = until.filter(|u| u.is_finite() && *u != 0.0) else { return String::new() };
    let ms = until - now;
    if ms <= 0.0 {
        return String::new();
    }
    let (unit, name) = if ms <= 3_600_000.0 {
        (60_000.0, "m")
    } else if ms <= 86_400_000.0 {
        (3_600_000.0, "h")
    } else {
        (86_400_000.0, "d")
    };
    format!("{}{name}", js::to_string((ms / unit).ceil()))
}

// ── Bars ─────────────────────────────────────────────────────

/// The windows of the subscription buckets, to colour a bar by burn rate. A month is taken as 30 days.
pub const FIVE_HOUR_MS: f64 = 5.0 * 60.0 * 60.0 * 1000.0;
pub const SEVEN_DAY_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;
pub const MONTH_MS: f64 = 30.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// SGR parameters of a bar's fill and label. White on red, black on the lighter colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarColor {
    pub bg: &'static str,
    pub fg: &'static str,
}

pub const BAR_GREEN: BarColor = BarColor { bg: "42", fg: "30" };
pub const BAR_YELLOW: BarColor = BarColor { bg: "43", fg: "30" };
pub const BAR_ORANGE: BarColor = BarColor { bg: "48;5;208", fg: "30" };
pub const BAR_RED: BarColor = BarColor { bg: "41", fg: "97" };

/// Red at or above the switch threshold whatever the pace, as routing stops there. Below it, with a window still
/// running, by how far usage is ahead of the share of the window elapsed; else by raw use.
pub fn bar_color(ratio: f64, reset: Option<f64>, window_ms: Option<f64>, threshold: Option<f64>) -> BarColor {
    if threshold.is_some_and(|t| ratio >= t) {
        return BAR_RED;
    }
    let remaining = reset.filter(|r| !r.is_nan() && *r != 0.0).map_or(0.0, |r| r - now_ms());
    if let Some(window) = window_ms.filter(|w| *w != 0.0)
        && remaining > 0.0
    {
        let elapsed = (window - remaining).max(0.0);
        let ahead = ratio * 100.0 - elapsed / window * 100.0;
        return match ahead {
            a if a <= 0.0 => BAR_GREEN,
            a if a <= 5.0 => BAR_YELLOW,
            a if a <= 15.0 => BAR_ORANGE,
            _ => BAR_RED,
        };
    }
    if ratio < 0.7 {
        BAR_GREEN
    } else if ratio < 0.9 {
        BAR_YELLOW
    } else {
        BAR_RED
    }
}

/// The label cut to `w` and centred in it.
fn centred(label: &str, w: usize) -> String {
    let text = utf16_slice(label, 0, w);
    let pad = w.saturating_sub(utf16_len(&text));
    format!("{}{text}{}", " ".repeat(pad / 2), " ".repeat(pad - pad / 2))
}

/// A progress bar drawn with background colours, its label on top: percentage and countdown where both fit, else
/// the countdown whole, since half of one reads as a different number. `show_pct` false (`quotaBarPercent`) drops
/// the percentage wherever a countdown can stand in its place. `ratio` is `None` without a reading.
pub fn bar(
    ratio: Option<f64>,
    w: usize,
    reset: Option<f64>,
    window_ms: Option<f64>,
    threshold: Option<f64>,
    show_pct: bool,
) -> String {
    let countdown = format_reset(reset, now_ms());
    let Some(ratio) = ratio.filter(|r| !r.is_nan()) else {
        let label = if countdown.is_empty() { "-" } else { &countdown };
        return format!("{ESC}100m{}{RESET}", centred(label, w));
    };
    let ratio = ratio.clamp(0.0, 1.0);
    let filled = js::round(ratio * w as f64) as usize;
    let color = bar_color(ratio, reset, window_ms, threshold);

    let pct = format!("{}%", js::to_fixed(ratio * 100.0, 0));
    let both = (show_pct && !countdown.is_empty()).then(|| format!("{pct} · {countdown}"));
    let label = match both {
        Some(both) if display_width(&both) <= w => both,
        _ if countdown.is_empty() => pct,
        _ => countdown,
    };
    let chars = centred(&label, w);

    let mut out = String::new();
    let head = utf16_slice(&chars, 0, filled);
    let tail = utf16_slice_from(&chars, filled);
    if !head.is_empty() {
        out += &format!("{ESC}{};{}m{head}", color.bg, color.fg);
    }
    if !tail.is_empty() {
        out += &format!("{ESC}100;37m{tail}");
    }
    out + RESET
}

// ── Request lines ────────────────────────────────────────────

/// The request fields that come from the client, and how long each may be.
pub const REQ_FIELD_MAX: [(&str, usize); 6] =
    [("method", 16), ("path", 256), ("model", 64), ("effort", 16), ("account", 64), ("sessionId", 64)];

/// A hook's request info, cut down once before it is stored, drawn and logged.
pub fn clean_request_info(info: &Value) -> Value {
    let mut out = info.as_object().cloned().unwrap_or_default();
    for (key, max) in REQ_FIELD_MAX {
        if let Some(value) = out.get_mut(key)
            && !value.is_null()
        {
            *value = Value::String(safe_line(&js::string_of(value), max));
        }
    }
    Value::Object(out)
}

/// ` (model·effort)`, the effort in a fixed grey a step under the model: dim on dim would be no step at all.
pub fn model_paren(label: &str, effort: Option<&str>, dim_model: bool) -> String {
    if label.is_empty() {
        return String::new();
    }
    let paint = |s: &str| if dim_model { dim(s) } else { s.to_string() };
    let suffix = effort.filter(|e| !e.is_empty()).map(|e| format!("{EFFORT_SEP}{e}"));
    let split = suffix.as_deref().and_then(|s| label.strip_suffix(s).map(|head| (head, s)));
    match split {
        Some((head, suffix)) => {
            format!("{}{ESC}38;5;244m{suffix}{RESET}{}", paint(&format!(" ({head}")), paint(")"))
        }
        None => paint(&format!(" ({label})")),
    }
}

/// A stored key, enough to recognise it and no more: first and last four of a short one would be all of it.
pub fn mask_key(key: &str) -> String {
    let len = utf16_len(key);
    if len <= 4 {
        "****".into()
    } else if len < 12 {
        format!("…{}", utf16_slice_from(key, len - 4))
    } else {
        format!("{}…{}", utf16_slice(key, 0, 4), utf16_slice_from(key, len - 4))
    }
}

/// The time of day of an activity line.
pub fn timestamp() -> String {
    date::local_time_24h(now_ms())
}

// ── Login panel helpers ──────────────────────────────────────

/// Bracketed paste (DEC mode 2004): asked for while the login panel is open, to tell a paste from typing.
pub const PASTE_ON: &str = "\x1b[?2004h";
pub const PASTE_OFF: &str = "\x1b[?2004l";
pub const PASTE_START: &str = "\x1b[200~";
pub const PASTE_END: &str = "\x1b[201~";
pub const PASTE_MARKERS: [&str; 2] = [PASTE_START, PASTE_END];
/// A lone ESC is the Esc key only once nothing followed it this long: a read can end inside a paste marker.
pub const ESC_WAIT_MS: f64 = 100.0;
/// A paste still unclosed after this long has lost its end marker.
pub const PASTE_IDLE_MS: f64 = 2_000.0;
pub const UNDERLINE: &str = "\x1b[4m";

/// How many bytes at the end of `s` could be the start of one of `markers`, cut off by the end of a read. Markers
/// are ASCII, so these are also characters.
pub fn marker_tail(s: &str, markers: &[&str]) -> usize {
    (1..PASTE_START.len().min(s.len() + 1))
        .rev()
        .find(|n| s.get(s.len() - n..).is_some_and(|tail| markers.iter().any(|m| m.starts_with(tail))))
        .unwrap_or(0)
}

/// How a link looks: underlined cyan.
pub fn link_text(s: &str) -> String {
    format!("{UNDERLINE}{}", fg(36, s))
}

/// What the login field keeps of a paste or a key: no control or format character, C1 included.
pub fn field_text(s: &str) -> String {
    s.chars().filter(|c| !is_control_like(*c)).collect()
}

/// Plain text wrapped at spaces to `w` columns; a longer word keeps a line to itself.
pub fn wrap_words(text: &str, w: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split(js::string::is_space).filter(|word| !word.is_empty()) {
        if line.is_empty() {
            line = word.to_string();
        } else if display_width(&line) + 1 + display_width(word) <= w {
            line.push(' ');
            line.push_str(word);
        } else {
            out.push(std::mem::replace(&mut line, word.to_string()));
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// The end of `s` in at most `w` columns, led by `…` when cut: a pasted address differs at its end.
pub fn tail_text(s: &str, w: usize) -> String {
    if display_width(s) <= w {
        return s.to_string();
    }
    if w <= 1 {
        return "…".into();
    }
    let chars: Vec<char> = s.chars().collect();
    let tail: String = chars.iter().skip(chars.len().saturating_sub(w - 1)).collect();
    format!("…{tail}")
}

// ── Reset panel texts ────────────────────────────────────────

/// The name of a grant by its `kind`.
pub fn reset_kind_label(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "weekly" => "Weekly reset",
        "fable" => "Fable reset",
        "session" => "Session reset",
        "codex" => "Codex reset credit",
        _ => return None,
    })
}

pub fn reset_limit_label(limit: &str) -> Option<&'static str> {
    Some(match limit {
        "five_hour" => "5h",
        "seven_day" => "week",
        "seven_day_overage_included" => "Fable week",
        _ => return None,
    })
}

/// The month names `en-GB` abbreviates.
const GB_MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sept", "Oct", "Nov", "Dec"];

/// A local calendar date (`5 Sept`), with the year only when it differs from today's; `with_time` adds the weekday
/// and the time (`Thu 5 Sept 14:30`).
pub fn reset_local_date(at: f64, now: f64, with_time: bool) -> String {
    let Some(d) = date::local_fields(at) else { return "Invalid Date".into() };
    let month = GB_MONTHS.get((d.month as usize).saturating_sub(1)).copied().unwrap_or("");
    let year = match date::local_fields(now) {
        Some(today) if today.year == d.year => String::new(),
        _ => format!(" {}", d.year),
    };
    if !with_time {
        return format!("{} {month}{year}", d.day);
    }
    let weekday = date::WEEKDAYS.get(d.weekday).copied().unwrap_or("");
    format!("{weekday} {} {month}{year} {:02}:{:02}", d.day, d.hour, d.minute)
}

/// The time of day, or the date and time when it is another day or `with_day` asks.
pub fn reset_local_time(at: f64, now: f64, with_day: bool) -> String {
    let day = |t: f64| date::local_fields(t).map(|d| (d.year, d.month, d.day));
    if with_day || day(at) != day(now) {
        return reset_local_date(at, now, true);
    }
    date::local_fields(at).map_or_else(|| "Invalid Date".into(), |d| format!("{:02}:{:02}", d.hour, d.minute))
}

/// When a grant lapses.
pub fn reset_expiry(at: f64, now: f64) -> String {
    if at <= now {
        "expired".into()
    } else if at - now > 86_400_000.0 {
        format!("expires {}", reset_local_date(at, now, false))
    } else {
        format!("expires in {}", format_reset(Some(at), now))
    }
}

#[cfg(test)]
#[path = "columns_tests.rs"]
mod tests;
