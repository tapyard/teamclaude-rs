//! A frame: header, body, footer; the list layout and its panes (`src/tui.js`, 2781–3520, 3852–3873, 4271–4343).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::columns::model_paren;
use super::columns::{
    BAR_MAX, BAR_MIN, FAMILY_BAR_KEYS, HEAD_GAP, LIST_MIN, NAME_MIN, PANE_BAR_FLOOR, PANE_GUTTER, PANE_MIN,
    PROVIDER_ORDER, RowCategory, barred_families, bw_live, credit_tag, ends_tag, extra_usage_tag, fit_line, link_text,
    list_rank, pane_title, reset_credit_tag, reset_kind_label, reset_rank, routing_tag, row_category, sort_reset,
    spend_tag, switch_threshold_tag, tail_text, type_column, wrap_words,
};
use super::text::{
    ESC, SPINNER, bold, cyan, dim, display_width as vw, fg, gray, green, red, route_color_code, route_family, strip,
    truncate, yellow,
};
use super::{Mode, SelAction, Tui, Ui};
use crate::clock::now_ms;
use crate::js;
use crate::login_flow::LoginProvider;
use crate::model;
use crate::provider::{Provider, is_local_upstream, provider_of};
use crate::safe_text::{safe_line, sanitize_text};
use crate::status_renderer::show_session_row;

/// The width budget of the rows of one category.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Budget {
    pub(crate) bw: usize,
    pub(crate) show_both: bool,
    pub(crate) show_family: bool,
    pub(crate) any_fable: bool,
    pub(crate) any_sonnet: bool,
    pub(crate) slack: i64,
    pub(crate) short_bar: bool,
    pub(crate) route_tags: bool,
    pub(crate) complete: bool,
    /// The widths at which bars, names, then caps fit.
    pub(crate) stages: [i64; 3],
}

/// What `list_layout` found for one list.
pub(crate) struct Layout {
    pub(crate) routes: Vec<Value>,
    /// The routes of no family, each with a column at the row start.
    pub(crate) gen_routes: Vec<Value>,
    pub(crate) budgets: HashMap<RowCategory, Budget>,
    pub(crate) name_w: usize,
    /// The account each secondary bucket routes to now.
    pub(crate) fable_target: Option<usize>,
    pub(crate) sonnet_target: Option<usize>,
    pub(crate) compact: bool,
    pub(crate) width: usize,
    pub(crate) complete: bool,
    pub(crate) stages: [i64; 3],
}

pub(crate) struct Split {
    left_w: usize,
    right_w: usize,
    pub(crate) left: Layout,
    pub(crate) right: Layout,
}

/// A link to splice into the line that is exactly its text.
struct Link {
    line: String,
    url: String,
    id: String,
}

const HEADER_H: usize = 2;
const FOOTER_H: usize = 2;

impl Tui {
    pub(crate) fn draw(&self, force: bool) {
        // A quota window that has run out reads as reset at once, not at the next request.
        self.am.refresh_expired_quotas();
        let (width, height) = self.term.size();

        if width < 40 || height < 8 {
            self.paint(format!("{ESC}H{ESC}2JTerminal too small (need 40x8+)\r\n"), force);
            return;
        }
        let rows = self.rows_for_frame();
        let mut ui = self.ui.borrow_mut();
        let ui = &mut *ui;
        let mut lines = Vec::new();
        let mut links: Vec<Link> = Vec::new();
        lines.push(self.header(width));
        lines.push(format!(" {}", dim(&"─".repeat(width - 2))));

        // While a prompt is open the screen it was launched from stays behind it. The add chooser is a settings flow.
        let view = match ui.mode {
            Mode::Input => ui.input_return,
            Mode::Add => Mode::Settings,
            mode => mode,
        };
        match view {
            Mode::Settings => {
                let sel_line = self.render_settings(ui, &rows, &mut lines);
                // The body scrolls, following the cursor row, so that the footer is never pushed off.
                let body = lines.split_off(HEADER_H);
                let sel = sel_line - HEADER_H as i64;
                lines.extend(viewport(&mut ui.set_scroll, body, sel, height - FOOTER_H - HEADER_H));
            }
            Mode::Routes => self.render_routes(ui, &mut lines),
            Mode::Pick => self.render_pick(ui, &mut lines),
            Mode::Blocklist => self.render_blocklist(ui, &mut lines),
            _ => {
                // The accounts, or the login or reset panel in their place; the activity pane stays under either.
                if view == Mode::Login {
                    self.login_lines(ui, width, &mut lines, &mut links);
                } else if view == Mode::Resets {
                    lines.extend(self.resets_lines(ui.resets_panel.as_ref(), width));
                } else if rows.is_empty() {
                    lines.push(String::new());
                    lines.push(yellow(if self.o.remote {
                        "  The server reports no accounts."
                    } else {
                        "  No accounts configured. Press [g] → Add account."
                    }));
                } else {
                    self.account_lines(ui, &rows, width, &mut lines);
                }
                self.activity_lines(ui, width, height, &mut lines);
            }
        }

        // A body taller than the terminal is a window that follows the cursor row.
        let body_room = height - FOOTER_H - HEADER_H;
        if lines.len() - HEADER_H > body_room {
            let mut body = lines.split_off(HEADER_H);
            let at = body.iter().position(|l| strip(l).contains('▸')).unwrap_or(0);
            let from = at.saturating_sub(body_room / 2).min(body.len() - body_room);
            body.drain(..from);
            body.truncate(body_room);
            lines.extend(body);
        }
        while lines.len() < height - FOOTER_H {
            lines.push(String::new());
        }

        lines.push(format!(" {}", dim(&"─".repeat(width - 2))));
        lines.push(self.footer(ui, width));

        let mut buf = format!("{ESC}H");
        for i in 0..height {
            let line = lines.get(i).map_or("", String::as_str);
            let row = fit_line(line, width);
            // A link is spliced in only after the line is fitted: neither the width measure nor `truncate` knows
            // OSC 8, and `truncate` must not learn it. A link line that was cut stays plain.
            match links.iter().find(|l| l.line == line) {
                Some(link) => {
                    let linked = crate::osc::hyperlink(&link.url, &link.line, Some(&link.id));
                    buf += &row.replacen(&link.line, &linked, 1);
                }
                None => buf += &row,
            }
            if i < height - 1 {
                buf += "\r\n";
            }
        }
        // The cursor shows in input mode only.
        buf += &format!("{ESC}?25{}", if ui.mode == Mode::Input { 'h' } else { 'l' });
        self.paint(buf, force);
    }

    /// The rows this frame reads. Only an account list asks the live manager why a row is out of rotation, which
    /// clears what has run out: in the order the sample asks, since each clearing is logged.
    fn rows_for_frame(&self) -> Vec<Value> {
        let rows = self.am.rows();
        let mode = {
            let ui = self.ui.borrow();
            match ui.mode {
                Mode::Input => ui.input_return,
                Mode::Add => Mode::Settings,
                mode => mode,
            }
        };
        if !matches!(mode, Mode::Normal | Mode::Select) || rows.is_empty() {
            return rows;
        }
        let order = self.display_order(&rows);
        self.current_rows(&rows);
        self.am.routes();
        for (key, model) in [("unified7dFable", "claude-fable-5"), ("unified7dSonnet", "claude-sonnet-4-6")] {
            if rows.iter().any(|a| !a["quota"][key].is_null()) {
                self.am.preview_route_index(model);
            }
        }
        self.am.drawn_rows(rows, &order)
    }

    fn header(&self, width: usize) -> String {
        let left = bold(" TeamClaude");
        let port = Some(self.setting("proxy")["port"].clone())
            .filter(js::truthy)
            .map_or_else(|| "3456".into(), |p| js::string_of(&p));
        let stats = self.am.session_stats();
        let sessions = if js::truthy(&stats["active"]) || js::truthy(&stats["known"]) {
            let mode = if self.am.distribute_sessions() {
                green(match self.am.distribution_mode().as_str() {
                    "adaptive" => " adapt",
                    "load" => " load",
                    _ => " dist",
                })
            } else if js::truthy(&stats["draining"]) {
                yellow(&format!(" drain {}", js::string_of(&stats["draining"])))
            } else {
                String::new()
            };
            let active = stats.get("active").map_or_else(|| "undefined".into(), js::string_of);
            format!("{active} sess{mode}  ")
        } else {
            String::new()
        };
        // ▼ marks a screen that lost contact with the server it polls: what is shown is the last snapshot.
        let live = if self.am.connected() { green("▲") } else { red("▼") };
        let right = format!("{sessions}Port {port} {live} ");
        // An attached screen names the server's build, not this process's, and nothing before the first poll.
        let (label, update) =
            self.am.version().unwrap_or_else(|| (self.o.version_label.clone(), self.o.update_available));
        let mid = if label.is_empty() {
            String::new()
        } else {
            dim(&label) + &if update { format!(" {}", green("▲")) } else { String::new() }
        };
        let (lw, rw, mw) = (vw(&left) as i64, vw(&right) as i64, vw(&mid) as i64);
        let width = width as i64;
        // Centred on the line, not in the gap, so the label holds still as the session segment comes and goes.
        let start = (width - mw).div_euclid(2);
        let gap = HEAD_GAP as i64;
        let spaces = |n: i64| " ".repeat(usize::try_from(n).unwrap_or(0));
        if mw > 0 && start - lw >= gap && (width - rw) - (start + mw) >= gap {
            left + &spaces(start - lw) + &mid + &spaces(width - rw - start - mw) + &right
        } else {
            left + &spaces((width - lw - rw).max(1)) + &right
        }
    }

    fn account_lines(&self, ui: &Ui, rows: &[Value], width: usize, lines: &mut Vec<String>) {
        // Two providers, two panes, their titles on the spacer line. One column when the panes cannot draw every bar.
        let current = self.current_rows(rows);
        let groups = self.provider_groups(ui, rows);
        let split = match groups.as_slice() {
            [a, b] => self.split_layout(rows, a, b, width).map(|split| (a, b, split)),
            _ => None,
        };
        if let Some((a, b, split)) = split {
            let gutter = dim(PANE_GUTTER);
            lines.push(pane_title(a.0.label(), split.left_w) + &gutter + &pane_title(b.0.label(), split.right_w));
            let draw = |indices: &[usize], layout: &Layout| -> Vec<String> {
                indices.iter().flat_map(|i| self.row_lines(ui, rows, *i, layout, &current)).collect()
            };
            let (left, right) = (draw(&a.1, &split.left), draw(&b.1, &split.right));
            for r in 0..left.len().max(right.len()) {
                let cell = |list: &[String]| list.get(r).cloned().unwrap_or_default();
                lines.push(fit_line(&cell(&left), split.left_w) + &gutter + &cell(&right));
            }
        } else {
            lines.push(String::new());
            let order = self.order_of(ui.mode, ui.sel_action, rows, false);
            let layout = self.list_layout(rows, &order, width, None, false);
            for i in order {
                lines.extend(self.row_lines(ui, rows, i, &layout, &current));
            }
        }
    }

    fn activity_lines(&self, ui: &Ui, width: usize, height: usize, lines: &mut Vec<String>) {
        // Attach mode sees no request traffic, so the pane is named for what it holds.
        lines.push(String::new());
        let count = ui.active.len();
        let tag = if count > 0 { format!("  {}", cyan(&format!("{count} active"))) } else { String::new() };
        let header = if self.o.remote { " Messages ".to_string() } else { format!(" Activity{tag} ") };
        let rule = "─".repeat((width as i64 - vw(&header) as i64).max(1) as usize);
        lines.push(header + &dim(&rule));

        let now = now_ms();
        for r in ui.active.values() {
            let info = &r.info;
            let elapsed = js::to_fixed((now - r.started) / 1000.0, 1);
            let spinner = cyan(SPINNER.get(ui.frame).copied().unwrap_or(""));
            let label = model::model_label(info.model.as_deref(), info.effort.as_deref());
            let model = model_paren(&label, info.effort.as_deref(), true);
            let pin = if info.pinned { dim(" [pin]") } else { String::new() };
            let account =
                r.account.as_ref().filter(|a| !a.is_empty()).map_or_else(String::new, |a| format!(" → {a}{pin}"));
            let shown = |s: &Option<String>| s.clone().unwrap_or_else(|| "undefined".into());
            lines.push(format!(
                " {spinner} {}  {} {} {}{model}{account} {}",
                gray(&r.t),
                self.session_tag_of(info.session_id.as_deref()),
                shown(&info.method),
                shown(&info.path),
                dim(&format!("({elapsed}s...)"))
            ));
        }

        let space = height.saturating_sub(lines.len() + FOOTER_H);
        for entry in self.log.borrow().iter().take(space) {
            lines.push(format!("   {}  {}", gray(&entry.t), entry.msg));
        }
    }

    /// The login panel, drawn where the account rows go. The URL is drawn in full, one piece per line, every piece
    /// the same link: a terminal that does neither the link nor the clipboard still leaves it to select by hand. The
    /// paste line carries the ▸ the body scroll follows.
    fn login_lines(&self, ui: &Ui, width: usize, lines: &mut Vec<String>, links: &mut Vec<Link>) {
        lines.push(String::new());
        let Some(login) = &ui.login else { return };
        let prompt = login.prompt.as_ref();
        let brand = match prompt.map(|p| p.provider) {
            Some(LoginProvider::Codex) => "OpenAI",
            Some(LoginProvider::Claude) => "Claude",
            None => "",
        };
        let of = if brand.is_empty() { String::new() } else { dim(&format!(" · {brand}")) };
        lines.push(format!(" {}{of}", bold(&format!("Sign in \"{}\"", safe_line(&login.account, 60)))));
        lines.push(String::new());
        let Some(prompt) = prompt else {
            lines.push(dim("   Starting the sign-in..."));
            return;
        };

        let text_w = width.saturating_sub(4).max(20);
        // A numbered step wraps under its own text, not under its number.
        let prose = |lines: &mut Vec<String>, text: &str, paint: fn(&str) -> String| {
            let digits = text.bytes().take_while(u8::is_ascii_digit).count();
            let numbered = digits > 0 && text.get(digits..).is_some_and(|rest| rest.starts_with(". "));
            let hang = if numbered { 3 } else { 0 };
            for (i, line) in wrap_words(text, text_w - hang).iter().enumerate() {
                let indent = if i > 0 { " ".repeat(hang) } else { String::new() };
                lines.push(format!("   {indent}{}", paint(line)));
            }
        };
        let plain: fn(&str) -> String = str::to_string;

        lines.push(format!("   {}", bold(&format!("Open the {brand} sign-in page:"))));
        let len = js::utf16_len(&prompt.url);
        for i in (0..len).step_by(width.max(1)) {
            let line = link_text(&js::utf16_slice(&prompt.url, i, i + width));
            links.push(Link { line: line.clone(), url: prompt.url.clone(), id: login.link_id.clone() });
            lines.push(line);
        }
        let notice = login.notice.map_or_else(String::new, |n| format!(" {n}"));
        prose(lines, &format!("Link sent to your clipboard (if your terminal allows OSC 52).{notice}"), dim);
        lines.push(String::new());

        // A browser was opened here only when the flow listens for it on a local terminal. Said as what was done on
        // this machine: a server whose terminal only looks local opened it where nobody is.
        let automatic = prompt.listening && !prompt.remote;
        if automatic {
            prose(
                lines,
                "A browser was opened on this machine. Approving the sign-in there finishes it by itself.",
                plain,
            );
        }
        if prompt.provider == LoginProvider::Claude {
            if automatic {
                prose(
                    lines,
                    "Not at this machine? Open the link on your device, sign in, and paste the code the page shows.",
                    plain,
                );
            } else {
                prose(lines, "1. Open the link on any device and sign in.", plain);
                prose(lines, "2. The page then shows a code. Copy it and paste it below.", plain);
            }
        } else {
            if automatic {
                prose(
                    lines,
                    "Not at this machine? Open the link on your device. Its browser ends on a localhost:1455 page that does not load; copy that address and paste it below.",
                    plain,
                );
            } else {
                prose(lines, "1. Open the link on any device and sign in.", plain);
                prose(
                    lines,
                    "2. The browser then lands on a localhost:1455 page that does not load. Copy that address from the address bar and paste it below.",
                    plain,
                );
            }
            // The listener is up but out of reach of a browser elsewhere; one ssh flag puts it within reach.
            if prompt.listening && prompt.remote {
                prose(
                    lines,
                    "Tip: connect with ssh -L 1455:localhost:1455 and the browser reaches this machine, so the sign-in finishes by itself.",
                    dim,
                );
            }
            if let Some(note) = prompt.note.as_ref().filter(|n| !n.is_empty()) {
                let line = format!("{}, so only a pasted address can finish this sign-in.", safe_line(note, 200));
                prose(lines, &line, yellow);
            }
        }

        lines.push(String::new());
        let label = format!("   {} {} ", bold("Paste"), cyan("▸"));
        let room = (width as i64 - vw(&label) as i64 - 2).max(1) as usize;
        lines.push(format!("{label}{}█", tail_text(&login.buf, room)));
        if let Some(error) = login.error.as_ref().filter(|e| !e.is_empty()) {
            prose(lines, &format!("✗ {error}"), red);
        }
    }

    /// The width budget for a list `width` wide, per row category, as one provider's pane when `pane` is set.
    pub(crate) fn list_layout(
        &self,
        rows: &[Value],
        indices: &[usize],
        width: usize,
        pane: Option<Provider>,
        measure: bool,
    ) -> Layout {
        let accounts: Vec<&Value> = indices.iter().filter_map(|i| rows.get(*i)).collect();
        // A pane only holds its own provider's routes.
        let routes = self.am.routes();
        let gen_routes: Vec<Value> = routes
            .iter()
            .filter(|r| route_family(r).is_none() && pane.is_none_or(|pane| provider_of(*r) == pane))
            .cloned()
            .collect();
        // Bars are budgeted per row category: a subscription row, a third-party backend row and an API-key row share
        // none, and no category pays for bars it never draws. Within one they are shared, so that equal lengths mean
        // equal percentages. The budget counts every column the widest row of the category draws, or fit_line cuts
        // the tail off without saying so.
        let route_cells = if gen_routes.is_empty() { 0 } else { gen_routes.len() as i64 + 1 };
        let type_cell = if pane.is_none() { type_column(rows).1 as i64 + 1 } else { 0 };
        let floor = if pane.is_none() { LIST_MIN } else { PANE_MIN } as i64;
        let longest = accounts.iter().map(|a| vw(a["name"].as_str().unwrap_or(""))).max().unwrap_or(0) as i64;
        let name_want = (longest - NAME_MIN as i64).max(0);
        let width_i = width as i64;

        let now = now_ms();
        let budget_for = |category: RowCategory, members: &[&Value]| -> Budget {
            let present = |v: &Value| !v.is_null();
            let any_fable = members.iter().any(|a| present(&a["quota"]["unified7dFable"]));
            let any_sonnet = members.iter().any(|a| present(&a["quota"]["unified7dSonnet"]));
            let any_monthly = members.iter().any(|a| {
                let windows = &a["quota"]["backend"]["windows"];
                bw_live(windows.get("monthly")).is_some() && bw_live(windows.get("weekly")).is_some()
            });
            // A metered row with prepaid credit draws a Cr bar, budgeted like a family bar.
            let credits: Vec<Value> = if category == RowCategory::Metered {
                members.iter().map(|a| self.am.credit(a)).collect()
            } else {
                Vec::new()
            };
            let any_credit = credits.iter().any(|c| !c.is_null());
            let families =
                i64::from(any_fable) + i64::from(any_sonnet) + i64::from(any_monthly) + i64::from(any_credit);
            // No Ses bar once every account here has said it meters no 5h window.
            let short_bar = category != RowCategory::Unified || members.iter().any(|a| show_session_row(&a["quota"]));
            // The trailing `⊘` tag carries only what the layout leaves undrawn.
            let tag_w = |family_bars: bool, two_bars: bool| -> i64 {
                members.iter().fold(0, |w, a| {
                    let barred = barred_families(a, |key| self.am.threshold_for(key, Some(a)), now);
                    let names: Vec<String> = barred
                        .into_iter()
                        .filter(|n| {
                            if n == "Wk" {
                                !(!short_bar || !show_session_row(&a["quota"]) || two_bars)
                            } else {
                                // A family bar is drawn only once its bucket is reported, and a family with no bar
                                // of its own never is.
                                let bar = FAMILY_BAR_KEYS.iter().find(|(family, _)| family == n);
                                !(family_bars && bar.is_some_and(|(_, key)| present(&a["quota"][*key])))
                            }
                        })
                        .collect();
                    if names.is_empty() { w } else { w.max(4 + vw(&names.join(" ")) as i64) }
                })
            };
            // The widest of each tag over the members, with the two columns before it.
            let widest = |tag: &dyn Fn(&Value) -> String| -> i64 {
                members.iter().fold(0, |w, a| {
                    let tag = tag(a);
                    if tag.is_empty() { w } else { w.max(2 + vw(&tag) as i64) }
                })
            };
            // The money tag and the extra-usage tag share a row, so their reserve is the two together.
            let spend_w = members.iter().fold(0, |w, a| {
                let tag = spend_tag(&a["quota"], a["maxSpend"].as_f64());
                let xu = extra_usage_tag(a["allowExtraUsage"] == Value::Bool(true), on_extra_usage(a));
                let cells = |s: &str| if s.is_empty() { 0 } else { 2 + vw(s) as i64 };
                w.max(cells(&tag) + cells(xu))
            });
            let credit_w = widest(&|a| reset_credit_tag(&a["quota"], now));
            // Silent on the common row, so it costs nothing there.
            let switch_w = widest(&|a| switch_threshold_tag(a, |key| self.am.threshold_for(key, None)));
            let ends_w = widest(&|a| ends_tag(a, now));
            let route_w = widest(&routing_tag);
            // The amount of credit left is drawn on every width: the bar may yield, it may not.
            let prepaid_w = credits.iter().fold(0, |w, c| {
                let tag = credit_tag(c);
                if tag.is_empty() { w } else { w.max(2 + vw(&tag) as i64) }
            });
            let (bar_min, bar_max) = (BAR_MIN as i64, BAR_MAX as i64);
            // The routing tag is the first to yield when not even one bar fits beside the rest.
            let layout = |tag_w: i64| -> (i64, bool) {
                let with_route = 20
                    + type_cell
                    + NAME_MIN as i64
                    + route_cells
                    + tag_w
                    + spend_w
                    + credit_w
                    + switch_w
                    + ends_w
                    + route_w
                    + prepaid_w;
                let route_tags = route_w == 0 || with_route + bar_min <= width_i;
                (if route_tags { with_route } else { with_route - route_w }, route_tags)
            };
            let fits = |fixed: i64, n: i64| width_i >= floor && fixed + 6 * (n - 1) + n * bar_min <= width_i;
            // Widest layout first: it needs the smallest tag.
            let (mut fixed, mut route_tags) = layout(tag_w(true, true));
            if !(families > 0 && fits(fixed, 2 + families)) {
                (fixed, route_tags) = layout(tag_w(false, true));
                if !fits(fixed, 2) {
                    (fixed, route_tags) = layout(tag_w(false, false));
                }
            }
            let span = |n: i64, bar: i64| fixed + 6 * (n - 1) + n * bar;
            let room_for = |n: i64| span(n, bar_min) <= width_i;
            // The family bars go first, then the second shared bar.
            let show_both = width_i >= floor && room_for(2);
            let show_family = show_both && families > 0 && room_for(2 + families);
            let bars = if show_both && short_bar { 2 } else { 1 } + if show_family { families } else { 0 };
            // When even one bar at the minimum overruns, the minimum yields.
            let bar_room = |reserved: i64| (width_i - fixed - reserved - 6 * (bars - 1)).div_euclid(bars);
            let avail = bar_room(0);
            let mut bw = if avail < bar_min { avail.max(1) } else { bar_max.min(avail) };
            // A pane gives names the columns before bars grow past the floor.
            let pane_floor = PANE_BAR_FLOOR as i64;
            if pane.is_some() && avail >= bar_min {
                let named = bar_room(name_want);
                bw = if named >= pane_floor { bar_max.min(named) } else { pane_floor.min(avail) };
            }
            let slack = (width_i - fixed - 6 * (bars - 1) - bars * bw).max(0);
            let drawn = if short_bar { 2 } else { 1 } + families;
            let s1 = floor.max(span(2 + families, bar_min)).max(span(drawn, pane_floor));
            let s2 = s1.max(span(drawn, pane_floor) + name_want);
            let s3 = s2.max(span(drawn, bar_max) + name_want);
            Budget {
                bw: usize::try_from(bw).unwrap_or(1),
                show_both,
                show_family,
                any_fable,
                any_sonnet,
                slack,
                short_bar,
                route_tags,
                complete: show_both && (families == 0 || show_family),
                stages: [s1, s2, s3],
            }
        };
        let mut budgets: HashMap<RowCategory, Budget> = HashMap::new();
        for a in &accounts {
            let category = row_category(a);
            budgets.entry(category).or_insert_with(|| {
                let members: Vec<&Value> = accounts.iter().filter(|m| row_category(m) == category).copied().collect();
                budget_for(category, &members)
            });
        }
        let any_fable = budgets.values().any(|b| b.any_fable);
        let any_sonnet = budgets.values().any(|b| b.any_sonnet);

        // The name column is one width for the whole list: it grows by the smallest slack any category has left.
        let slack = budgets.values().map(|b| b.slack).min().unwrap_or(i64::MAX);
        let name_w = (NAME_MIN as i64).max(longest.min((NAME_MIN as i64).saturating_add(slack)));

        let target = |any: bool, model: &str| {
            if any && !measure { self.am.preview_route_index(model) } else { None }
        };
        let mut stages = [0; 3];
        for (k, stage) in stages.iter_mut().enumerate() {
            *stage = budgets.values().filter_map(|b| b.stages.get(k).copied()).max().unwrap_or(0);
        }
        Layout {
            fable_target: target(any_fable, "claude-fable-5"),
            sonnet_target: target(any_sonnet, "claude-sonnet-4-6"),
            routes,
            gen_routes,
            complete: budgets.values().all(|b| b.complete),
            budgets,
            name_w: usize::try_from(name_w).unwrap_or(NAME_MIN),
            compact: pane.is_some(),
            width,
            stages,
        }
    }

    /// Two pane layouts, or `None` when the width cannot fit both. Width goes stage by stage, both panes reaching
    /// one before either starts the next; width past the last stage stays unused on the right.
    pub(crate) fn split_layout(
        &self,
        rows: &[Value],
        a: &(Provider, Vec<usize>),
        b: &(Provider, Vec<usize>),
        width: usize,
    ) -> Option<Split> {
        let avail = width as i64 - vw(PANE_GUTTER) as i64;
        let size = |g: &(Provider, Vec<usize>)| {
            self.list_layout(rows, &g.1, usize::try_from(avail).unwrap_or(0), Some(g.0), true).stages
        };
        let (sa, sb) = (size(a), size(b));
        if sa[0] + sb[0] > avail {
            return None;
        }
        let (mut left_w, mut right_w) = (sa[0], sb[0]);
        for k in 1..sa.len() {
            let (want_a, want_b) = (sa[k] - left_w, sb[k] - right_w);
            let room = avail - left_w - right_w;
            if room < want_a + want_b {
                let give = js::round(room as f64 * want_a as f64 / (want_a + want_b) as f64) as i64;
                left_w += give;
                right_w += room - give;
                break;
            }
            left_w += want_a;
            right_w += want_b;
        }
        let (left_w, right_w) = (usize::try_from(left_w).ok()?, usize::try_from(right_w).ok()?);
        let left = self.list_layout(rows, &a.1, left_w, Some(a.0), false);
        let right = self.list_layout(rows, &b.1, right_w, Some(b.0), false);
        (left.complete && right.complete).then_some(Split { left_w, right_w, left, right })
    }

    /// The accounts of each provider present, in the order its rows are drawn.
    fn provider_groups(&self, ui: &Ui, rows: &[Value]) -> Vec<(Provider, Vec<usize>)> {
        let mut groups: Vec<(Provider, Vec<usize>)> = Vec::new();
        for i in self.order_of(ui.mode, ui.sel_action, rows, false) {
            let Some(provider) = rows.get(i).map(provider_of) else { continue };
            match groups.iter_mut().find(|g| g.0 == provider) {
                Some(group) => group.1.push(i),
                None => groups.push((provider, vec![i])),
            }
        }
        groups
    }

    /// Manager indices in the order the rows are drawn: by provider, then accounts served by a local process last,
    /// the rest in the order the operator arranged. Display only: everything else keeps addressing manager indices.
    /// With a reset sort the soonest reset goes before the arrangement, except on the reorder screen.
    fn order_of(&self, mode: Mode, action: Option<SelAction>, rows: &[Value], arranged: bool) -> Vec<usize> {
        let sort = self.account_sort();
        let reordering = mode == Mode::Select && action == Some(SelAction::Reorder);
        let by_reset = (!arranged && !reordering && sort != "arranged").then_some(sort);
        let now = now_ms();
        let rank = |p: Provider| PROVIDER_ORDER.iter().position(|q| *q == p);
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|x, y| {
            let (Some(a), Some(b)) = (rows.get(*x), rows.get(*y)) else { return x.cmp(y) };
            rank(provider_of(a))
                .cmp(&rank(provider_of(b)))
                .then_with(|| is_local_upstream(a).cmp(&is_local_upstream(b)))
                .then_with(|| match by_reset {
                    Some(sort) => {
                        let key = |row: &Value| reset_rank(sort_reset(sort, &row["quota"]), now);
                        key(a).total_cmp(&key(b))
                    }
                    None => std::cmp::Ordering::Equal,
                })
                .then_with(|| list_rank(a).total_cmp(&list_rank(b)))
        });
        order
    }

    pub(crate) fn display_order(&self, rows: &[Value]) -> Vec<usize> {
        let (mode, action) = {
            let ui = self.ui.borrow();
            (ui.mode, ui.sel_action)
        };
        self.order_of(mode, action, rows, false)
    }

    /// The rows the operator can arrange, in the arranged order whatever the sort says: a move renumbers from this.
    pub(crate) fn arrangeable(&self, rows: &[Value]) -> Vec<usize> {
        let mut order = self.order_of(Mode::Normal, None, rows, true);
        order.retain(|i| rows.get(*i).is_some_and(|a| !is_local_upstream(a)));
        order
    }

    /// The rows that carry ►: the cursor, or in a mixed pool each provider's current account.
    pub(crate) fn current_rows(&self, rows: &[Value]) -> HashSet<i64> {
        let providers: HashSet<Provider> = rows.iter().map(provider_of).collect();
        if providers.len() < 2 {
            return HashSet::from([self.am.current_index()]);
        }
        providers.into_iter().filter_map(|p| self.am.current_index_for(p)).map(|i| i as i64).collect()
    }

    fn footer(&self, ui: &Ui, width: usize) -> String {
        let hints = |text: &str| dim(text);
        let up_down = hints("↑↓");
        let left_right = hints("←→");
        let enter = bold("Enter");
        let esc = bold("Esc");
        match ui.mode {
            Mode::Normal if self.o.remote => {
                format!(" {}witch  {}eload  {}uit", bold("s"), bold("R"), bold("q"))
            }
            Mode::Normal => {
                let login = if self.o.login_account.is_some() { format!("{}ogin  ", bold("l")) } else { String::new() };
                let resets = if self.o.reset_actions.is_some() && !self.am.is_empty() {
                    format!("{}esets  ", bold("r"))
                } else {
                    String::new()
                };
                format!(
                    " {}witch  {}isable  {login}{resets}{}robe quota  {}eload  {} settings  {}uit",
                    bold("s"),
                    bold("d"),
                    bold("p"),
                    bold("R"),
                    bold("g"),
                    bold("q")
                )
            }
            Mode::Settings => format!(" {up_down} navigate  {left_right} change  {enter} edit  {esc} back"),
            Mode::Routes => {
                format!(" {up_down} select  {}dd  {}dit  {}elete  {esc} back", bold("a"), bold("e"), bold("d"))
            }
            Mode::Pick if ui.pick.as_ref().is_some_and(|p| p.multi) => {
                format!(" {up_down} move  {} toggle  {enter} confirm  {esc} cancel", bold("Space"))
            }
            Mode::Pick => format!(" {up_down} move  {enter} select  {esc} cancel"),
            Mode::Blocklist => format!(" {up_down} select  {}dd  {}elete  {esc} back", bold("a"), bold("d")),
            Mode::Select => match ui.sel_action {
                Some(SelAction::Switch) if self.o.remote => {
                    format!(" {up_down} select  {enter} switch  {esc} cancel")
                }
                Some(SelAction::Switch) => {
                    let target = ui.sel_route.as_ref().map_or_else(
                        || "default".to_string(),
                        |route| {
                            let name = route.get("name").map_or_else(|| "undefined".into(), js::string_of);
                            fg(route_color_code(route["color"].as_str()), &format!("route {name}"))
                        },
                    );
                    format!(" {up_down} select  {left_right} target: {target}  {enter} pin  {esc} cancel")
                }
                // Each move is applied as it is made, so there is nothing for a "cancel" to throw away.
                Some(SelAction::Reorder) => format!(" {up_down} select  {left_right} move  {enter}/{esc} done"),
                Some(SelAction::Resets) => format!(" {up_down} select  {enter} resets  {esc} cancel"),
                Some(SelAction::Login) => format!(" {up_down} select  {enter} sign in via browser  {esc} cancel"),
                action => {
                    let act = match action {
                        Some(SelAction::Toggle) => "enable/disable",
                        Some(SelAction::Routing) => "set its proxy",
                        _ => "remove",
                    };
                    format!(" {up_down} select  {enter} {act}  {esc} cancel")
                }
            },
            Mode::Add => format!(" {}mport Claude Code  {} API key  {esc} cancel", bold("i"), bold("k")),
            Mode::Input => {
                let shown =
                    if ui.input_secret { "*".repeat(js::utf16_len(&ui.input_buf)) } else { ui.input_buf.clone() };
                format!(" {}: {shown}█", ui.input_prompt)
            }
            Mode::Resets => self.resets_footer(ui, width),
            Mode::Login => {
                // `c` is a key only while the field is empty, so it is offered only then.
                let copy = ui.login.as_ref().is_some_and(|l| l.prompt.is_some() && l.buf.is_empty());
                let copy = if copy { format!("  {} copy link", bold("c")) } else { String::new() };
                format!(" {enter} submit  {esc} cancel{copy}")
            }
        }
    }

    fn resets_footer(&self, ui: &Ui, width: usize) -> String {
        let panel = ui.resets_panel.as_ref();
        if panel.is_some_and(|p| p.busy) {
            return yellow(&bold(" spending…"));
        }
        let grant = panel.and_then(|p| Some((p, p.details.as_ref()?.grants.get(p.idx)?)));
        if let Some((panel, grant)) = grant
            && panel.confirming
        {
            let kind = reset_kind_label(grant.kind).unwrap_or(grant.kind).to_lowercase();
            let prefix = format!("Spend 1 {kind} on \"");
            let suffix = "\"? y/N";
            let room = (width as i64 - vw(&format!("{prefix}{suffix}")) as i64 - 1).max(0) as usize;
            let name = strip(&truncate(&safe_line(&panel.account.name(), 64), room));
            let warnings = if grant.warnings.is_empty() {
                String::new()
            } else {
                let list: Vec<String> = grant.warnings.iter().map(|w| sanitize_text(w)).collect();
                format!(" · {}", list.join(" · "))
            };
            return yellow(&bold(&truncate(&format!(" {prefix}{name}{suffix}{warnings}"), width)));
        }
        format!(" {} move  {} spend  {} re-read  {} close", dim("↑↓"), bold("Enter"), bold("r"), bold("Esc"))
    }
}

/// Whether the account behind a row serves on extra usage.
pub(crate) fn on_extra_usage(row: &Value) -> bool {
    row["onExtraUsage"] == Value::Bool(true)
}

/// The `view_h` lines of `body` to draw, scrolled so that line `sel` (the cursor row, or -1) is on screen and never
/// under an edge marker. The position persists between frames and moves only when the cursor would leave.
pub(crate) fn viewport(scroll: &mut usize, mut body: Vec<String>, sel: i64, view_h: usize) -> Vec<String> {
    let n = body.len();
    if n <= view_h || view_h < 3 {
        *scroll = 0;
        body.truncate(view_h);
        return body;
    }
    let (n_i, h) = (n as i64, view_h as i64);
    let mut top = (*scroll as i64).clamp(0, n_i - h);
    if sel >= 0 {
        // One line of margin at each edge is where a marker may be drawn.
        if sel < top + 1 {
            top = (sel - 1).max(0);
        }
        if sel > top + h - 2 {
            top = (n_i - h).min(sel - h + 2);
        }
    }
    let top = usize::try_from(top).unwrap_or(0);
    *scroll = top;
    let mut out: Vec<String> = body.drain(top..top + view_h).collect();
    if top > 0
        && let Some(first) = out.first_mut()
    {
        *first = dim(&format!("  ↑ {top} more"));
    }
    if top + view_h < n
        && let Some(last) = out.last_mut()
    {
        *last = dim(&format!("  ↓ {} more", n - top - view_h));
    }
    out
}
