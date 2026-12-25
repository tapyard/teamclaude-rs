//! One account's row (`src/tui.js`, 3521–3850).

use std::collections::HashSet;

use serde_json::{Value, json};

use super::columns::{
    FIVE_HOUR_MS, MONTH_MS, RowCategory, SEVEN_DAY_MS, bar, barred_families, blocked_mark, bw_live, coarse_wait,
    credit_color, credit_tag, ends_tag, error_label, extra_usage_tag, format_reset, reset_arg, reset_credit_tag,
    routing_tag, row_category, spend_tag, switch_threshold_tag, type_column, wrap_words,
};
use super::render::{Layout, on_extra_usage};
use super::text::{
    bold, cyan, dim, fg, gray, green, red, route_color_code, route_family, route_glyph, rpad, truncate, yellow,
};
use super::{Mode, SelAction, Tui, Ui};
use crate::clock::now_ms;
use crate::js;
use crate::model::resolve_max_usage;
use crate::provider::provider_of;
use crate::refresh_token_expiry::refresh_token_expiry_warning;
use crate::status_renderer::{Paint, show_session_row, show_weekly_row, unavailable_line};

/// The furthest instant a JS date holds.
const MAX_DATE_MS: f64 = 8.64e15;

fn present(v: &Value) -> Option<&Value> {
    Some(v).filter(|v| !v.is_null())
}

fn number(v: &Value) -> Option<f64> {
    present(v).map(js::number_of)
}

/// `Date.parse` of a string, else the number.
fn time_of(v: &Value) -> Option<f64> {
    let t = match v {
        Value::String(s) => js::date::parse(s),
        other => return reset_arg(Some(other)),
    };
    Some(t).filter(|t| *t != 0.0 && !t.is_nan())
}

impl Tui {
    /// The row, then what needs saying under it: for an account out of rotation as `error` the line
    /// `teamclaude status` prints, wrapped to the pane so the command at its end is not cut off.
    pub(crate) fn row_lines(
        &self,
        ui: &Ui,
        rows: &[Value],
        idx: usize,
        layout: &Layout,
        current: &HashSet<i64>,
    ) -> Vec<String> {
        let Some(a) = rows.get(idx) else { return Vec::new() };
        let row = self.render_row(ui, rows, idx, layout, current);
        let indented = |text: &str| {
            wrap_words(text, layout.width.saturating_sub(4)).into_iter().map(|l| format!("    {}", yellow(&l)))
        };
        let mut lines = vec![row];
        if a["unavailable"] != "error" {
            // A known refresh-token expiry gets a line only once it is close: on every row it would double the list.
            if let Some(soon) = refresh_token_expiry_warning(a, now_ms()) {
                lines.extend(indented(&soon));
            }
            return lines;
        }
        let why = unavailable_line(a, Paint::plain()).unwrap_or_default();
        lines.extend(indented(&why));
        lines
    }

    pub(crate) fn render_row(
        &self,
        ui: &Ui,
        rows: &[Value],
        idx: usize,
        layout: &Layout,
        current: &HashSet<i64>,
    ) -> String {
        let Some(a) = rows.get(idx) else { return String::new() };
        let Some(budget) = layout.budgets.get(&row_category(a)) else { return String::new() };
        let line = self.render_account(ui, rows, idx, layout, budget, current);
        #[cfg(test)]
        self.drawn.borrow_mut().push(line.clone());
        line
    }

    fn render_account(
        &self,
        ui: &Ui,
        rows: &[Value],
        idx: usize,
        layout: &Layout,
        budget: &super::render::Budget,
        current: &HashSet<i64>,
    ) -> String {
        let Some(a) = rows.get(idx) else { return String::new() };
        let now = now_ms();
        let (bw, show_both, show_family) = (budget.bw, budget.show_both, budget.show_family);
        let is_current = current.contains(&(idx as i64));
        let selected = ui.mode == Mode::Select && idx as i64 == ui.sel_idx;
        let q = &a["quota"];

        // In switch mode with a family route as the target, the cursor moves to that family's bar, where the pin's ►
        // will land, and the row start keeps a dim `>`.
        let sel_family = if selected && ui.sel_action == Some(SelAction::Switch) {
            ui.sel_route.as_ref().and_then(route_family)
        } else {
            None
        };
        let bar_shown = |family: &str| {
            let key = if family == "fable" { "unified7dFable" } else { "unified7dSonnet" };
            show_both && show_family && present(&q[key]).is_some()
        };
        let cursor_at = sel_family.filter(|family| bar_shown(family));
        let sel = if !selected {
            " ".to_string()
        } else if cursor_at.is_some() {
            dim(">")
        } else {
            cyan(">")
        };
        let cur = if is_current { green("►") } else { " ".into() };
        let lead = |family: &str| if cursor_at == Some(family) { cyan(">") } else { " ".into() };

        // One fixed column per general route: a member shows its coloured ►, others a blank.
        let name = a["name"].as_str().unwrap_or("");
        let glyph = |color: &Value, eligible: bool, pinned: bool| {
            let code = route_color_code(color.as_str());
            route_glyph(|s| fg(code, s), eligible, pinned)
        };
        let is_pinned = |route: &Value| route["pinned"] == name;
        let mut start = String::new();
        for r in &layout.gen_routes {
            let member = r["accounts"].as_array().into_iter().flatten().find(|x| x["name"] == name);
            match member {
                Some(m) => start += &glyph(&r["color"], js::truthy(&m["eligible"]), is_pinned(r)),
                None => start.push(' '),
            }
        }
        if !layout.gen_routes.is_empty() {
            start.push(' ');
        }

        // One ► on the one account a family's bucket routes to now: every account meters the bucket, so membership
        // means nothing here.
        let family_mark = |family: &str| {
            let target = if family == "fable" { layout.fable_target } else { layout.sonnet_target };
            if target != Some(idx) {
                return " ".to_string();
            }
            let route = layout.routes.iter().find(|r| route_family(r) == Some(family));
            let color = route.map_or(&Value::Null, |r| &r["color"]);
            glyph(color, true, route.is_some_and(is_pinned))
        };

        // Cut and padded in display columns.
        let raw_name = rpad(&truncate(name, layout.name_w), layout.name_w);
        let shown_name = if selected { bold(&raw_name) } else { raw_name };

        // The type, or the provider once the pool serves more than one. A pane's title names the provider.
        let (mixed, type_w) = type_column(rows);
        let kind = if layout.compact {
            String::new()
        } else {
            let label =
                if mixed { provider_of(a).label().to_string() } else { a["type"].as_str().unwrap_or("").to_string() };
            format!("{} ", gray(&js::string::pad_end(&label, type_w, ' ')))
        };

        // A disabled account shows as such whatever its quota; so does one rotation will not reach although its own
        // status says active.
        let barred = a["unavailable"].as_str();
        let status = if js::truthy(&a["disabled"]) {
            gray("disabled")
        } else if barred == Some("entitlement") {
            let left = format_reset(time_of(&a["entitlementDeniedUntil"]), now);
            yellow(&if left.is_empty() { "denied".into() } else { format!("denied {left}") })
        } else if barred == Some("billing") {
            // One unit, to fit the column: a credit hold runs for weeks.
            let left = coarse_wait(time_of(&a["billingRejectedUntil"]), now);
            yellow(&if left.is_empty() { "billing".into() } else { format!("bill {left}") })
        } else if barred.is_some_and(|b| b.ends_with("capped")) {
            yellow("capped")
        } else if barred == Some("cordoned") {
            yellow("cordoned")
        } else {
            match a["status"].as_str() {
                // Re-admitted after an entitlement cooldown, not yet proven by a served request.
                Some("active") if js::truthy(&a["entitlementDenial"]) => {
                    let count = a["entitlementDenial"]["count"].as_f64().filter(|n| js::is_safe_integer(*n));
                    let n = count.unwrap_or(1.0);
                    yellow(&if n > 99.0 {
                        "denied 99+".into()
                    } else if n > 1.0 {
                        format!("denied ×{}", js::to_string(n))
                    } else {
                        "denied".into()
                    })
                }
                Some("active") => {
                    if is_current {
                        green("active")
                    } else {
                        "active".into()
                    }
                }
                Some("throttled") => yellow("throttled"),
                Some("exhausted") => red("exhausted"),
                Some("error") => red(error_label(a["errorReason"]["code"].as_str())),
                Some("") => "ready".into(),
                Some(other) => other.to_string(),
                None => "ready".into(),
            }
        };
        let status = rpad(&status, 10);

        // The two shared slots.
        let windows = &q["backend"]["windows"];
        let windows = js::truthy(windows);
        let window = |name: &str| bw_live(q["backend"]["windows"].get(name)).filter(|_| windows);
        let (five_hour, weekly, monthly) = (window("fiveHour"), window("weekly"), window("monthly"));
        let of = |w: Option<&Value>, key: &str| w.map(|w| w[key].clone()).unwrap_or(Value::Null);
        let or = |own: &Value, fallback: Value| if own.is_null() { fallback } else { own.clone() };
        let category = row_category(a);
        let credit = if category == RowCategory::Metered { self.am.credit(a) } else { Value::Null };

        #[derive(Clone)]
        struct Slot {
            label: &'static str,
            ratio: Option<f64>,
            reset: Option<f64>,
            window: Option<f64>,
            threshold: Option<f64>,
        }
        // The live routing threshold, further lowered by a per-account cap: past it the account is sent nothing.
        let limit = |bucket: &str| {
            let threshold = self.am.threshold_for(bucket, Some(a));
            resolve_max_usage(&a["maxUsage"], bucket).map_or(threshold, |cap| threshold.min(cap))
        };
        let reset = |v: &Value| reset_arg(Some(v));
        let mut second_is_monthly = false;
        let (mut first, mut second) = if category != RowCategory::Metered {
            // A backend has no unified readings: its probed windows fill the same slots, with no threshold, since
            // rotation gates nothing on a backend.
            let r1 = or(&q["unified5h"], of(five_hour, "utilization"));
            let mut r2 = or(&q["unified7d"], of(weekly, "utilization"));
            let t1 = or(&q["unified5hReset"], of(five_hour, "resetAt"));
            let mut t2 = or(&q["unified7dReset"], of(weekly, "resetAt"));
            let mut label = "Wk ";
            let mut window = SEVEN_DAY_MS;
            // A plan with a month and no week puts the month in the second slot.
            if r2.is_null()
                && q["unified7d"].is_null()
                && let Some(monthly) = monthly
            {
                label = "Mon";
                r2 = monthly["utilization"].clone();
                t2 = monthly["resetAt"].clone();
                window = MONTH_MS;
                second_is_monthly = true;
            }
            (
                Slot {
                    label: "Ses",
                    ratio: number(&r1),
                    reset: reset(&t1),
                    window: Some(FIVE_HOUR_MS),
                    threshold: None,
                },
                Slot { label, ratio: number(&r2), reset: reset(&t2), window: Some(window), threshold: None },
            )
        } else {
            let used = |limit: &str, remaining: &str| {
                let (limit, remaining) = (present(&q[limit])?, present(&q[remaining])?);
                Some(1.0 - js::number_of(remaining) / js::number_of(limit))
            };
            // `new Date(resetsAt).getTime()`: NaN past what a date holds, which reads as no reset.
            let resets = Some(&q["resetsAt"]).filter(|v| js::truthy(v)).map(|v| match v {
                Value::String(s) => js::date::parse(s),
                other => js::number_of(other),
            });
            let resets = resets.filter(|t| t.abs() <= MAX_DATE_MS);
            let slot = |label, ratio| Slot { label, ratio, reset: resets, window: None, threshold: None };
            (
                slot("Tok", used("tokensLimit", "tokensRemaining")),
                slot("Req", used("requestsLimit", "requestsRemaining")),
            )
        };

        // Each bar reddens at its bucket's threshold. A slot filled from a backend window carries none.
        let reading = |key: &str| number(&q[key]);
        if !(q["unified5h"].is_null() && five_hour.is_some()) {
            let own = first.ratio.is_some() && first.ratio == reading("unified5h");
            first.threshold = Some(limit(if own { "unified5h" } else { "tokens" }));
        }
        if !((q["unified7d"].is_null() && weekly.is_some()) || second_is_monthly) {
            let own = second.ratio.is_some() && second.ratio == reading("unified7d");
            second.threshold = Some(limit(if own { "unified7d" } else { "requests" }));
        }

        // A list with no five-hour window starts its rows at the weekly bar. A row that meters no five-hour window
        // draws only the weekly bar, across both columns; a plan with no weekly window only the session bar.
        // `quotaBarStretch: false` keeps the lone bar in its own column beside a blank.
        let weekly_first = !budget.short_bar && category != RowCategory::Metered;
        let weekly_only = !weekly_first && category == RowCategory::Unified && !show_session_row(q);
        let session_only = !weekly_first && show_both && category == RowCategory::Unified && !show_weekly_row(q);
        let lone = weekly_only || session_only;
        let unstretched = show_both && lone && self.setting("quotaBarStretch") == Value::Bool(false);
        let blank = " ".repeat(3 + 1 + bw);
        if weekly_first || (weekly_only && !unstretched) {
            first = second.clone();
        }
        let first_w = if show_both && lone && !unstretched { bw * 2 + 6 } else { bw };
        let percent = self.setting("quotaBarPercent") == Value::Bool(true);

        // A bucket the account cannot serve from, marked on the label of its bar; one with no bar drawn falls back to
        // the `⊘` tag.
        let blocked = barred_families(a, limit, now);
        let mut marked: Vec<&str> = Vec::new();
        let mut mark = |bucket: &'static str, label: &str| {
            if !blocked.iter().any(|b| b == bucket) {
                return label.to_string();
            }
            marked.push(bucket);
            red(blocked_mark(bucket).unwrap_or(bucket))
        };
        let slot_label = |label: &'static str, mark: &mut dyn FnMut(&'static str, &str) -> String| {
            if label == "Wk " { mark("Wk", label) } else { label.to_string() }
        };
        let draw = |slot: &Slot, width: usize| bar(slot.ratio, width, slot.reset, slot.window, slot.threshold, percent);

        let first_cell = if unstretched && weekly_only {
            blank.clone()
        } else {
            format!("{} {}", slot_label(first.label, &mut mark), draw(&first, first_w))
        };
        let mut line = format!(" {sel}{cur} {start}{shown_name} {kind}{status} {first_cell}");
        if show_both {
            if !weekly_first && ((!weekly_only && !session_only) || (unstretched && weekly_only)) {
                line += &format!("  {} {}", slot_label(second.label, &mut mark), draw(&second, bw));
            } else if unstretched && session_only {
                line += &format!("  {blank}");
            }
            let family_bar = |key: &str, reset_key: &str| {
                let ratio = number(&q[key])?;
                let reset = reset_arg(Some(&q[reset_key]));
                Some(bar(Some(ratio), bw, reset, Some(SEVEN_DAY_MS), Some(limit(key)), percent))
            };
            // A backend's monthly window has no unified slot: its own bar.
            if show_family
                && let Some(monthly) = monthly
                && second.label != "Mon"
            {
                let cell = bar(
                    number(&monthly["utilization"]),
                    bw,
                    reset_arg(Some(&monthly["resetAt"])),
                    Some(MONTH_MS),
                    None,
                    percent,
                );
                line += &format!("  Mon {cell}");
            }
            if show_family && let Some(cell) = family_bar("unified7dSonnet", "unified7dSonnetReset") {
                line += &format!("{}{}{}  {cell}", lead("sonnet"), family_mark("sonnet"), mark("Sonnet", "S7"));
            }
            if show_family && let Some(cell) = family_bar("unified7dFable", "unified7dFableReset") {
                line += &format!("{}{}{}  {cell}", lead("fable"), family_mark("fable"), mark("Fable", "F7"));
            }
            // Prepaid credit used this cycle, paced against the cycle like a weekly bar.
            if show_family && js::truthy(&credit) {
                let parse = |key: &str| credit[key].as_str().map_or(f64::NAN, js::date::parse);
                let (end, start) = (parse("cycleEnd"), parse("cycleStart"));
                let span = if end.is_finite() && start.is_finite() && end > start { end - start } else { MONTH_MS };
                let ends = Some(end).filter(|e| e.is_finite() && *e != 0.0);
                let cell = bar(number(&credit["usedFraction"]), bw, ends, Some(span), None, percent);
                line += &format!("  Cr  {cell}");
            }
        }
        let untagged: Vec<&str> =
            blocked.iter().map(String::as_str).filter(|bucket| !marked.contains(bucket)).collect();
        if !untagged.is_empty() {
            line += &format!("  {}", red(&format!("⊘ {}", untagged.join(" "))));
        }
        let mut tag = |text: String, paint: fn(&str) -> String| {
            if !text.is_empty() {
                line += &format!("  {}", paint(&text));
            }
        };
        tag(credit_tag(&credit), credit_color(&credit));
        // Red once money has moved (the tag then carries an amount), yellow while it only could.
        let money = spend_tag(q, a["maxSpend"].as_f64());
        let billed = money.split('/').next().is_some_and(|head| head.bytes().any(|b| b.is_ascii_digit()));
        tag(money, if billed { red } else { yellow });
        // Allowed reads like a bare `$`; serving on it bills now.
        let xu = extra_usage_tag(a["allowExtraUsage"] == json!(true), on_extra_usage(a));
        tag(xu.to_string(), if xu == "xu!" { red } else { yellow });
        tag(reset_credit_tag(q, now), cyan);
        tag(switch_threshold_tag(a, |key| self.am.threshold_for(key, None)), cyan);
        let ends = ends_tag(a, now);
        let ended = ends == "ended";
        tag(ends, if ended { dim } else { yellow });
        // Left out when the row's budget had no room for it.
        tag(if budget.route_tags { routing_tag(a) } else { String::new() }, cyan);
        line
    }
}
