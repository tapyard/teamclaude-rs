//! The routes editor, its pickers and the blocked-models editor (`src/tui.js`, 3991–4270).

use std::collections::HashSet;
use std::rc::Rc;

use serde_json::{Map, Value, json};

use super::input::InputCb;
use super::text::{bold, cyan, dim, fg, gray, green, is_route_color, red, route_color_code, rpad, split_csv};
use super::{Mode, Tui, Ui, turn};
use crate::config_ops::ROUTE_COLORS;
use crate::js;

/// A route being added or edited.
#[derive(Clone, Debug, Default)]
pub struct RouteDraft {
    pub name: String,
    pub globs: String,
    pub accounts: String,
    pub bucket: String,
    pub color: String,
    /// The route being edited: its place and what it was.
    pub orig: Option<(usize, Value)>,
}

#[derive(Clone, Debug)]
pub struct PickItem {
    pub label: String,
    pub value: String,
    /// The SGR code the label is painted with.
    pub paint: Option<u32>,
}

#[derive(Clone, Debug)]
pub enum PickCb {
    Accounts(Box<RouteDraft>),
    Bucket(Box<RouteDraft>),
    Color(Box<RouteDraft>),
}

/// A modal list, so that fixed choices are selected rather than typed.
#[derive(Clone, Debug)]
pub struct Picker {
    pub title: &'static str,
    pub hint: &'static str,
    pub items: Vec<PickItem>,
    /// A checkbox multi-select.
    pub multi: bool,
    pub cb: PickCb,
    pub idx: usize,
    pub sel: HashSet<String>,
}

/// `[].concat(x).join(', ')` of a route field.
fn joined(value: &Value) -> String {
    let text = |v: &Value| if v.is_null() { String::new() } else { js::string_of(v) };
    match value {
        Value::Array(items) => items.iter().map(text).collect::<Vec<_>>().join(", "),
        other => text(other),
    }
}

fn list_of(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

impl Tui {
    fn route_count(&self) -> usize {
        list_of(&self.setting("routes")).len()
    }

    pub(crate) fn key_routes(self: &Rc<Self>, k: &str) {
        let n = self.route_count();
        let at = {
            let mut ui = self.ui.borrow_mut();
            if ui.route_idx >= n {
                ui.route_idx = n.saturating_sub(1);
            }
            ui.route_idx
        };
        if (k == "up" || k == "k") && n > 0 {
            self.ui.borrow_mut().route_idx = (at + n - 1) % n;
        } else if (k == "down" || k == "j") && n > 0 {
            self.ui.borrow_mut().route_idx = (at + 1) % n;
        } else if k == "a" {
            self.route_edit(None);
        } else if k == "e" && n > 0 {
            let route = self.setting("routes")[at].clone();
            self.route_edit(Some((at, route)));
        } else if k == "d" && n > 0 {
            self.route_delete(at);
        } else if k == "esc" || k == "q" {
            let mut ui = self.ui.borrow_mut();
            ui.mode = Mode::Settings;
            ui.set_idx = 0;
        }
    }

    /// Prompt for one route field, prefilled. Unlike the settings prompt it passes an empty value through.
    fn route_prompt(&self, label: &str, prefill: &str, cb: InputCb) {
        let mut ui = self.ui.borrow_mut();
        ui.mode = Mode::Input;
        ui.input_return = Mode::Routes;
        ui.input_prompt = label.into();
        ui.input_buf = prefill.into();
        ui.input_cb = Some(cb);
    }

    fn open_picker(&self, picker: Picker) {
        let mut ui = self.ui.borrow_mut();
        ui.mode = Mode::Pick;
        ui.pick = Some(picker);
    }

    fn single(&self, title: &'static str, hint: &'static str, current: &str, items: Vec<PickItem>, cb: PickCb) {
        let idx = items.iter().position(|it| it.value == current).unwrap_or(0);
        self.open_picker(Picker { title, hint, items, multi: false, cb, idx, sel: HashSet::new() });
    }

    /// The loaded accounts; none selected means all of them.
    fn pick_accounts(&self, draft: Box<RouteDraft>) {
        let items = self.am.rows().into_iter().map(|a| {
            let name = a["name"].as_str().unwrap_or("").to_string();
            PickItem { label: name.clone(), value: name, paint: None }
        });
        let sel = split_csv(&draft.accounts).into_iter().collect();
        self.open_picker(Picker {
            title: "Route accounts",
            hint: "Space toggles — none selected = all accounts",
            items: items.collect(),
            multi: true,
            cb: PickCb::Accounts(draft),
            idx: 0,
            sel,
        });
    }

    /// Which weekly bucket meters the route.
    fn pick_bucket(&self, draft: Box<RouteDraft>) {
        let items = [
            ("auto (by model family)", ""),
            ("unified7d (shared weekly)", "unified7d"),
            ("unified7dFable", "unified7dFable"),
            ("unified7dSonnet", "unified7dSonnet"),
        ];
        let items = items.map(|(label, value)| PickItem { label: label.into(), value: value.into(), paint: None });
        let current = draft.bucket.clone();
        let cb = PickCb::Bucket(draft);
        self.single("Quota bucket", "weekly bucket this route is metered against", &current, items.into(), cb);
    }

    /// The marker colour on the dashboard.
    fn pick_color(&self, draft: Box<RouteDraft>) {
        let mut items = vec![PickItem { label: "default".into(), value: String::new(), paint: None }];
        items.extend(ROUTE_COLORS.iter().map(|c| PickItem {
            label: (*c).into(),
            value: (*c).into(),
            paint: Some(route_color_code(Some(c))),
        }));
        let current = draft.color.clone();
        self.single("Marker color", "highlights this route on the dashboard", &current, items, PickCb::Color(draft));
    }

    pub(crate) fn key_pick(self: &Rc<Self>, k: &str) {
        let chosen = {
            let mut ui = self.ui.borrow_mut();
            let Some(p) = &mut ui.pick else {
                ui.mode = Mode::Routes;
                return;
            };
            let len = p.items.len();
            if k == "up" || k == "k" {
                p.idx = p.idx.saturating_sub(1);
                None
            } else if k == "down" || k == "j" {
                p.idx = (p.idx + 1).min(len.saturating_sub(1));
                None
            } else if p.multi && (k == " " || k == "x") {
                if let Some(v) = p.items.get(p.idx).map(|it| it.value.clone())
                    && !p.sel.remove(&v)
                {
                    p.sel.insert(v);
                }
                None
            } else if k == "enter" {
                let pick = ui.pick.take();
                ui.mode = Mode::Routes;
                pick
            } else {
                if k == "esc" || k == "q" {
                    ui.pick = None;
                    ui.mode = Mode::Routes;
                }
                None
            }
        };
        let Some(p) = chosen else { return };
        let value = p.items.get(p.idx).map(|it| it.value.clone()).unwrap_or_default();
        match p.cb {
            PickCb::Accounts(mut draft) => {
                let chosen: Vec<&str> =
                    p.items.iter().filter(|it| p.sel.contains(&it.value)).map(|it| it.value.as_str()).collect();
                draft.accounts = chosen.join(", ");
                self.pick_bucket(draft);
            }
            PickCb::Bucket(mut draft) => {
                draft.bucket = value;
                self.pick_color(draft);
            }
            PickCb::Color(mut draft) => {
                draft.color = value;
                self.route_save(*draft);
            }
        }
    }

    pub(crate) fn render_pick(&self, ui: &Ui, lines: &mut Vec<String>) {
        let Some(p) = &ui.pick else { return };
        lines.push(String::new());
        lines.push(bold(&format!("  {}", p.title)) + &dim(&format!("  — {}", p.hint)));
        lines.push(String::new());
        if p.items.is_empty() {
            lines.push(gray("    (no accounts loaded — a route with none set serves all)"));
            return;
        }
        for (i, it) in p.items.iter().enumerate() {
            let cur = i == p.idx;
            let cursor = if cur { cyan("▸") } else { " ".into() };
            let mark = if p.multi {
                if p.sel.contains(&it.value) { green("[x]") } else { dim("[ ]") }
            } else if cur {
                cyan("◉")
            } else {
                dim("◯")
            };
            let label = if cur { bold(&it.label) } else { it.label.clone() };
            let label = it.paint.map_or_else(|| label.clone(), |code| fg(code, &label));
            lines.push(format!("   {cursor} {mark} {label}"));
        }
    }

    // Guided add and edit: name, globs, accounts, bucket, colour, save.
    fn route_edit(&self, orig: Option<(usize, Value)>) {
        let route = orig.as_ref().map_or(Value::Null, |(_, r)| r.clone());
        let text = |key: &str| Some(&route[key]).filter(|v| js::truthy(v)).map(js::string_of).unwrap_or_default();
        let draft = RouteDraft {
            name: text("name"),
            globs: if orig.is_some() { joined(&route["match"]) } else { String::new() },
            accounts: joined(&route["accounts"]),
            bucket: text("bucket"),
            color: text("color"),
            orig,
        };
        let name = draft.name.clone();
        self.route_prompt("Route name", &name, InputCb::RouteName(Box::new(draft)));
    }

    pub(crate) fn route_name_given(&self, mut draft: Box<RouteDraft>, name: String) {
        if name.is_empty() {
            self.add_log("Route name required — cancelled");
            self.ui.borrow_mut().mode = Mode::Routes;
            return;
        }
        draft.name = name;
        let globs = draft.globs.clone();
        self.route_prompt("Model glob(s), comma-separated (e.g. *fable*)", &globs, InputCb::RouteMatch(draft));
    }

    pub(crate) fn route_match_given(&self, mut draft: Box<RouteDraft>, globs: String) {
        if globs.is_empty() {
            self.add_log("At least one glob required — cancelled");
            self.ui.borrow_mut().mode = Mode::Routes;
            return;
        }
        draft.globs = globs;
        self.pick_accounts(draft);
    }

    fn set_live_routes(&self) {
        if let Some(am) = self.am.live() {
            am.set_routes(&self.setting("routes"));
        }
    }

    fn route_save(self: &Rc<Self>, draft: RouteDraft) {
        let mut route = Map::new();
        route.insert("name".into(), draft.name.clone().into());
        route.insert("match".into(), split_csv(&draft.globs).into());
        let accounts = split_csv(&draft.accounts);
        if !accounts.is_empty() {
            route.insert("accounts".into(), accounts.into());
        }
        if !draft.bucket.is_empty() {
            route.insert("bucket".into(), draft.bucket.clone().into());
        }
        if !draft.color.is_empty() {
            if is_route_color(&draft.color) {
                route.insert("color".into(), draft.color.to_lowercase().into());
            } else {
                self.add_log(&format!("Unknown color \"{}\" — using default", draft.color));
            }
        }

        let mut routes = list_of(&self.setting("routes")).to_vec();
        // The edited route where it was, unless a reload moved or changed it.
        let at = match &draft.orig {
            Some((i, orig)) if routes.get(*i) == Some(orig) => Some(*i),
            Some((_, orig)) => routes.iter().position(|r| r == orig),
            None => routes.iter().position(|r| r["name"] == draft.name.as_str()),
        };
        let route = Value::Object(route);
        match at.and_then(|i| routes.get_mut(i)) {
            Some(slot) => *slot = route,
            None => routes.push(route),
        }
        let index = at.unwrap_or(routes.len() - 1);
        self.put_setting("routes", Some(json!(routes)));
        self.set_live_routes();
        let tui = self.clone();
        self.run(async move {
            match turn((tui.o.save_config)()).await {
                Ok(()) => tui.add_log(&format!("Route \"{}\" saved", draft.name)),
                Err(err) => tui.add_log(&format!("Failed to save route: {}", err.message)),
            }
            {
                let mut ui = tui.ui.borrow_mut();
                ui.mode = Mode::Routes;
                ui.route_idx = index;
            }
            tui.render(false);
        });
    }

    fn route_delete(self: &Rc<Self>, idx: usize) {
        let mut routes = list_of(&self.setting("routes")).to_vec();
        if idx >= routes.len() {
            return;
        }
        let removed = routes.remove(idx);
        let left = routes.len();
        self.put_setting("routes", Some(json!(routes)));
        self.set_live_routes();
        let tui = self.clone();
        self.run(async move {
            match turn((tui.o.save_config)()).await {
                Ok(()) => tui.add_log(&format!("Route \"{}\" deleted", js::string_of(&removed["name"]))),
                Err(err) => tui.add_log(&format!("Failed to save: {}", err.message)),
            }
            tui.ui.borrow_mut().route_idx = idx.min(left.saturating_sub(1));
            tui.render(false);
        });
    }

    // ── blocked models ─────────────────────────────────

    fn blocked(&self) -> Vec<Value> {
        list_of(&self.setting("blockedModels")).to_vec()
    }

    pub(crate) fn key_blocklist(self: &Rc<Self>, k: &str) {
        let n = self.blocked().len();
        let at = {
            let mut ui = self.ui.borrow_mut();
            if ui.block_idx >= n {
                ui.block_idx = n.saturating_sub(1);
            }
            ui.block_idx
        };
        if (k == "up" || k == "k") && n > 0 {
            self.ui.borrow_mut().block_idx = (at + n - 1) % n;
        } else if (k == "down" || k == "j") && n > 0 {
            self.ui.borrow_mut().block_idx = (at + 1) % n;
        } else if k == "a" {
            let mut ui = self.ui.borrow_mut();
            ui.mode = Mode::Input;
            ui.input_return = Mode::Blocklist;
            ui.input_prompt = "Block model glob (e.g. *fable*)".into();
            ui.input_buf.clear();
            ui.input_cb = Some(InputCb::BlockAdd);
        } else if k == "d" && n > 0 {
            self.blocklist_delete(at);
        } else if k == "esc" || k == "q" {
            let mut ui = self.ui.borrow_mut();
            ui.mode = Mode::Settings;
            ui.set_idx = 0;
        }
    }

    pub(crate) fn do_blocklist_add(self: &Rc<Self>, pattern: String) {
        if pattern.is_empty() {
            return self.add_log("Blocklist add cancelled");
        }
        let mut list = self.blocked();
        if list.iter().any(|p| *p == pattern.as_str()) {
            return self.add_log(&format!("\"{pattern}\" already blocked"));
        }
        list.push(pattern.clone().into());
        self.ui.borrow_mut().block_idx = list.len() - 1;
        self.put_setting("blockedModels", Some(list.into()));
        let tui = self.clone();
        self.run(async move {
            match turn((tui.o.save_config)()).await {
                Ok(()) => tui.add_log(&format!("Blocked model \"{pattern}\"")),
                Err(err) => tui.add_log(&format!("Failed to save: {}", err.message)),
            }
            tui.render(false);
        });
    }

    fn blocklist_delete(self: &Rc<Self>, idx: usize) {
        let mut list = self.blocked();
        if idx >= list.len() || list.get(idx).is_some_and(Value::is_null) {
            return;
        }
        let pattern = js::string_of(&list.remove(idx));
        self.ui.borrow_mut().block_idx = idx.min(list.len().saturating_sub(1));
        self.put_setting("blockedModels", Some(list.into()));
        let tui = self.clone();
        self.run(async move {
            match turn((tui.o.save_config)()).await {
                Ok(()) => tui.add_log(&format!("Unblocked \"{pattern}\"")),
                Err(err) => tui.add_log(&format!("Failed to save: {}", err.message)),
            }
            tui.render(false);
        });
    }

    pub(crate) fn render_blocklist(&self, ui: &Ui, lines: &mut Vec<String>) {
        let list = self.blocked();
        lines.push(String::new());
        lines.push(
            bold("  Blocked models") + &dim("  — requests whose model matches a glob are rejected, not forwarded"),
        );
        lines.push(String::new());
        if list.is_empty() {
            lines.push(gray("    Nothing blocked. Press [a] to add a glob (e.g. *fable*)."));
            return;
        }
        for (i, pattern) in list.iter().enumerate() {
            let sel = i == ui.block_idx;
            let cursor = if sel { cyan("▸") } else { " ".into() };
            let pattern = js::string_of(pattern);
            let shown = if sel { bold(&pattern) } else { pattern };
            lines.push(format!("   {cursor} {} {shown}", red("✗")));
        }
    }

    pub(crate) fn render_routes(&self, ui: &Ui, lines: &mut Vec<String>) {
        let routes = self.setting("routes");
        let routes = list_of(&routes);
        lines.push(String::new());
        lines.push(bold("  Routes") + &dim("  — pin model globs to specific accounts (first match wins)"));
        lines.push(String::new());
        if routes.is_empty() {
            lines.push(gray("    No routes configured. Press [a] to add one."));
        }
        for (i, r) in routes.iter().enumerate() {
            let sel = i == ui.route_idx;
            let cursor = if sel { cyan("▸") } else { " ".into() };
            let globs = joined(&r["match"]);
            let members: Vec<String> = list_of(&r["accounts"]).iter().map(joined).collect();
            let accounts = if members.is_empty() { dim("(all accounts)") } else { members.join(" ") };
            let bucket = if js::truthy(&r["bucket"]) {
                dim(&format!("  [{}]", js::string_of(&r["bucket"])))
            } else {
                String::new()
            };
            let name = if js::truthy(&r["name"]) { js::string_of(&r["name"]) } else { "(unnamed)".into() };
            let name = rpad(&name, 14);
            let name = if sel { bold(&name) } else { name };
            lines.push(format!("   {cursor} {name} {} {} {accounts}{bucket}", cyan(&rpad(&globs, 22)), dim("→")));
        }
        // Routes made up at run time (a family metered apart), shown for context.
        let auto: Vec<Value> = self.am.routes().into_iter().filter(|r| js::truthy(&r["autocreated"])).collect();
        if !auto.is_empty() {
            lines.push(String::new());
            lines.push(dim("  Auto-detected (not saved):"));
            for r in &auto {
                let names: Vec<String> =
                    list_of(&r["accounts"]).iter().map(|a| a["name"].as_str().unwrap_or("").to_string()).collect();
                lines.push(dim(&format!("     {} → {}", joined(&r["match"]), names.join(" "))));
            }
        }
    }
}
