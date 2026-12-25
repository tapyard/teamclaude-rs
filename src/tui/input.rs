//! Keys: a read of stdin as keys, and what each does on each screen (`src/tui.js`, 1243–1445, 1706–2001).

use std::rc::Rc;

use serde_json::Value;

use super::columns::{
    ESC_WAIT_MS, PASTE_END, PASTE_IDLE_MS, PASTE_MARKERS, PASTE_OFF, PASTE_ON, PASTE_START, field_text, marker_tail,
};
use super::routes::RouteDraft;
use super::{Mode, SelAction, Tui, turn};
use crate::abort::AbortController;
use crate::js::utf16_len;
use crate::login_flow::LoginPrompt;
use crate::safe_text::{is_control_like, safe_line};

/// What the text prompt's value is for.
#[derive(Clone, Debug)]
pub enum InputCb {
    Threshold,
    Probe,
    UpstreamProxy,
    SxKey,
    /// The proxy of the account at this index.
    AccountRouting(i64),
    AddKey,
    BlockAdd,
    RouteName(Box<RouteDraft>),
    RouteMatch(Box<RouteDraft>),
}

/// The panel of a sign-in that waits.
pub struct LoginPanel {
    pub account: String,
    pub controller: AbortController,
    pub prompt: Option<LoginPrompt>,
    pub buf: String,
    pub error: Option<String>,
    pub notice: Option<&'static str>,
    /// Between the markers of a bracketed paste.
    pub pasting: bool,
    /// The tail of a read that could be the start of a marker.
    pub held: String,
    pub(crate) timer: Option<Box<dyn FnOnce()>>,
    pub(crate) timer_gen: u64,
    pub link_id: String,
    /// Tells this panel from the next one.
    pub serial: u64,
}

impl LoginPanel {
    pub(crate) fn timer_off(&mut self) {
        self.timer_gen += 1;
        if let Some(cancel) = self.timer.take() {
            cancel();
        }
    }
}

impl Tui {
    pub fn on_data(self: &Rc<Self>, data: &str) {
        // The login panel reads its input as a stream.
        let login = {
            let ui = self.ui.borrow();
            (ui.mode == Mode::Login).then(|| ui.login.as_ref().map(|l| l.serial)).flatten()
        };
        match login {
            Some(serial) => self.login_input(serial, data),
            None => self.on_keys(data),
        }
    }

    /// One read of keyboard input, as keys. A read is taken whole: an arrow key's sequence arrives in one read, and
    /// a lone ESC is the Esc key.
    pub(crate) fn on_keys(self: &Rc<Self>, d: &str) {
        let named = match d {
            "\x1b[A" => Some("up"),
            "\x1b[B" => Some("down"),
            "\x1b[C" => Some("right"),
            "\x1b[D" => Some("left"),
            "\x1b" => Some("esc"),
            "\r" | "\n" => Some("enter"),
            "\t" => Some("tab"),
            "\x03" => Some("ctrl-c"),
            "\x7f" | "\x08" => Some("bs"),
            _ => None,
        };
        if let Some(key) = named {
            return self.key(key);
        }
        if utf16_len(d) == 1 && d >= " " {
            return self.key(d);
        }
        // A paste arrives as one chunk. Only a text prompt takes it, and never anything holding an escape: that is a
        // key sequence this parser does not know. Control characters are dropped, the trailing newline among them.
        let mode = self.ui.borrow().mode;
        if matches!(mode, Mode::Input | Mode::Login) && utf16_len(d) > 1 && !d.contains('\x1b') {
            {
                let mut ui = self.ui.borrow_mut();
                if mode == Mode::Input {
                    ui.input_buf.extend(d.chars().filter(|c| !matches!(c, '\0'..='\x1f' | '\x7f')));
                } else if let Some(login) = &mut ui.login {
                    login.buf += &field_text(d);
                    login.error = None;
                }
            }
            self.render(false);
        }
    }

    /// The panel of `serial`, if it is still the open one.
    fn panel<T>(&self, serial: u64, f: impl FnOnce(&mut LoginPanel) -> T) -> Option<T> {
        self.ui.borrow_mut().login.as_mut().filter(|l| l.serial == serial).map(f)
    }

    fn is_open(&self, serial: u64) -> bool {
        self.ui.borrow().login.as_ref().is_some_and(|l| l.serial == serial)
    }

    /// One read of input while the login panel is open. The panel turns bracketed paste on, so a paste arrives
    /// between markers and all inside them is text. Reads split anywhere, a marker included: a tail that could be a
    /// marker's start is held back until the next read. A new paste replaces what is in the field. An end marker
    /// with no start still ends a paste.
    fn login_input(self: &Rc<Self>, serial: u64, d: &str) {
        let Some((held, pasting)) = self.panel(serial, |login| {
            login.timer_off();
            (login.held.clone(), login.pasting)
        }) else {
            return;
        };
        let mut data = d.to_string();
        if !held.is_empty() {
            let joined = format!("{held}{d}");
            if pasting || PASTE_MARKERS.iter().any(|m| joined.starts_with(m) || m.starts_with(&joined)) {
                data = joined;
                self.panel(serial, |login| login.held.clear());
            } else {
                // What was held was a key of its own (Esc, most likely): it goes first, then this read.
                self.panel(serial, |login| login.held.clear());
                self.on_keys(&held);
                if !self.is_open(serial) {
                    if !d.is_empty() {
                        self.on_data(d);
                    }
                    return;
                }
            }
        }
        let mut rest = data.as_str();
        while !rest.is_empty() {
            if self.panel(serial, |login| login.pasting) == Some(true) {
                let Some((text, after)) = rest.split_once(PASTE_END) else {
                    let keep = marker_tail(rest, &[PASTE_END]);
                    let (text, tail) = rest.split_at(rest.len() - keep);
                    self.panel(serial, |login| {
                        login.buf += &field_text(text);
                        login.held = tail.to_string();
                    });
                    self.login_timer(serial, PASTE_IDLE_MS, |tui, serial| {
                        tui.panel(serial, |login| {
                            login.pasting = false;
                            login.held.clear();
                        });
                    });
                    break;
                };
                self.panel(serial, |login| {
                    login.buf += &field_text(text);
                    login.pasting = false;
                });
                rest = after;
                continue;
            }
            let start = rest.find(PASTE_START);
            let end = rest.find(PASTE_END);
            if let Some(end) = end
                && start.is_none_or(|start| end < start)
            {
                let text = field_text(rest.get(..end).unwrap_or_default());
                self.panel(serial, |login| {
                    login.buf += &text;
                    login.error = None;
                });
                rest = rest.get(end + PASTE_END.len()..).unwrap_or_default();
                continue;
            }
            if let Some(start) = start {
                if start > 0 {
                    self.on_keys(rest.get(..start).unwrap_or_default());
                    if !self.is_open(serial) {
                        self.on_data(rest.get(start..).unwrap_or_default());
                        return;
                    }
                }
                self.panel(serial, |login| {
                    login.buf.clear();
                    login.error = None;
                    login.pasting = true;
                });
                rest = rest.get(start + PASTE_START.len()..).unwrap_or_default();
                continue;
            }
            let keep = marker_tail(rest, &PASTE_MARKERS);
            let (keys, tail) = rest.split_at(rest.len() - keep);
            self.panel(serial, |login| login.held = tail.to_string());
            if !keys.is_empty() {
                self.on_keys(keys);
            }
            if !tail.is_empty() && self.is_open(serial) {
                self.login_timer(serial, ESC_WAIT_MS, |tui, serial| {
                    let key = tui.panel(serial, |login| std::mem::take(&mut login.held));
                    if let Some(key) = key {
                        tui.on_keys(&key);
                    }
                });
            }
            break;
        }
        self.render(false);
    }

    /// Arm the panel's one timer. Only the newest arming may fire, and only while its panel is still open.
    fn login_timer(self: &Rc<Self>, serial: u64, ms: f64, fire: impl FnOnce(&Rc<Self>, u64) + 'static) {
        let Some(generation) = self.panel(serial, |login| {
            login.timer_gen += 1;
            login.timer_gen
        }) else {
            return;
        };
        let tui = Rc::downgrade(self);
        let cancel = (self.o.set_timeout)(
            ms,
            Box::new(move || {
                let Some(tui) = tui.upgrade() else { return };
                let current = tui.panel(serial, |login| {
                    let current = login.timer_gen == generation;
                    if current {
                        login.timer = None;
                    }
                    current
                });
                if current != Some(true) {
                    return;
                }
                fire(&tui, serial);
                tui.render(false);
            }),
        );
        self.panel(serial, |login| login.timer = Some(cancel));
    }

    pub(crate) fn key(self: &Rc<Self>, k: &str) {
        if k == "ctrl-c" {
            self.stop();
            (self.o.on_quit)();
            return;
        }
        let mode = self.ui.borrow().mode;
        match mode {
            Mode::Normal => self.key_normal(k),
            Mode::Select => self.key_select(k),
            Mode::Add => self.key_add(k),
            Mode::Input => self.key_input(k),
            Mode::Settings => self.key_settings(k),
            Mode::Routes => self.key_routes(k),
            Mode::Pick => self.key_pick(k),
            Mode::Blocklist => self.key_blocklist(k),
            Mode::Login => self.key_login(k),
            Mode::Resets => self.key_resets(k),
        }
        self.render(false);
    }

    fn select_mode(&self, action: SelAction, idx: i64, back: Mode) {
        let mut ui = self.ui.borrow_mut();
        ui.mode = Mode::Select;
        ui.sel_action = Some(action);
        ui.sel_idx = idx;
        ui.sel_return = back;
    }

    fn key_normal(self: &Rc<Self>, k: &str) {
        let any = !self.am.is_empty();
        if k == "q" {
            self.stop();
            (self.o.on_quit)();
        } else if k == "s" && any {
            // The current index is -1 when nothing is marked (an attached server named an account that has gone).
            self.select_mode(SelAction::Switch, self.am.current_index().max(0), Mode::Normal);
            self.ui.borrow_mut().sel_route = None;
        } else if k == "R" {
            self.do_sync();
        } else if self.o.remote {
            // The keys below change local state or call out to the provider; the server owns both.
        } else if k == "d" && any {
            self.select_mode(SelAction::Toggle, self.am.current_index(), Mode::Normal);
        } else if k == "p" && any {
            self.do_probe();
        } else if k == "l" && self.o.login_account.is_some() && any {
            // The cursor starts on the first account that needs a login.
            let rows = self.am.rows();
            let order = self.display_order(&rows);
            let broken = order.iter().find(|i| rows.get(**i).is_some_and(|a| a["status"] == "error"));
            let start = broken.or_else(|| order.first()).map_or(0, |i| *i as i64);
            self.select_mode(SelAction::Login, start, Mode::Normal);
        } else if k == "r" && self.o.reset_actions.is_some() && any {
            let rows = self.am.rows();
            let order = self.display_order(&rows);
            let now = crate::clock::now_ms();
            let banked = order.iter().find(|i| {
                rows.get(**i).is_some_and(|a| crate::status_renderer::held_reset_credits(&a["quota"], now) > 0.0)
            });
            let start = banked.or_else(|| order.first()).map_or(0, |i| *i as i64);
            self.select_mode(SelAction::Resets, start, Mode::Normal);
        } else if k == "g" {
            {
                let mut ui = self.ui.borrow_mut();
                ui.mode = Mode::Settings;
                ui.set_idx = 0;
            }
            self.load_sx_balance();
        }
    }

    fn key_select(self: &Rc<Self>, k: &str) {
        let (action, at) = {
            let ui = self.ui.borrow();
            (ui.sel_action, ui.sel_idx)
        };
        // Step through the rows as drawn; `sel_idx` itself stays a manager index. Reordering walks the rows that can
        // be moved only.
        let rows = self.am.rows();
        let order =
            if action == Some(SelAction::Reorder) { self.arrangeable(&rows) } else { self.display_order(&rows) };
        let pos = order.iter().position(|i| *i as i64 == at).map_or(-1, |p| p as i64);
        let step = |to: i64| usize::try_from(to).ok().and_then(|to| order.get(to)).map_or(at, |i| *i as i64);
        let switching = action == Some(SelAction::Switch) && !self.o.remote;
        let reorder = action == Some(SelAction::Reorder);
        if k == "up" || k == "k" {
            self.ui.borrow_mut().sel_idx = step((pos - 1).max(0));
        } else if k == "down" || k == "j" {
            self.ui.borrow_mut().sel_idx = step((order.len() as i64 - 1).min(pos + 1));
        } else if (k == "tab" || k == "right") && switching {
            // Which route the pick applies to. Pins are runtime state of the server's rotation, so attach mode,
            // which can only ask for the default account, leaves these keys alone.
            self.cycle_sel_route(1);
        } else if k == "left" && switching {
            self.cycle_sel_route(-1);
        } else if (k == "left" || k == "h") && reorder {
            self.do_move_account(-1);
        } else if (k == "right" || k == "l") && reorder {
            self.do_move_account(1);
        } else if k == "enter" {
            match action {
                Some(SelAction::Switch) => {
                    self.do_switch_selection();
                    return;
                }
                Some(SelAction::Toggle) => self.do_toggle_disabled(at),
                // A row with nothing to read keeps the picker open.
                Some(SelAction::Resets) => {
                    self.open_resets(at);
                    return;
                }
                Some(SelAction::Login) => self.do_login(at),
                // Every move is applied already, so Enter only means done.
                Some(SelAction::Reorder) => {}
                Some(SelAction::Routing) => self.prompt_account_routing(at),
                Some(SelAction::Remove) | None => self.do_remove(at),
            }
            let mut ui = self.ui.borrow_mut();
            if ui.mode == Mode::Select {
                ui.mode = ui.sel_return;
            }
        } else if k == "esc" || k == "q" {
            let mut ui = self.ui.borrow_mut();
            ui.mode = ui.sel_return;
        }
        // Leaving the reorder screen writes a move still waiting on its timer.
        if self.ui.borrow().mode != Mode::Select {
            self.flush_order_save();
        }
    }

    /// Step the pin target through `[default, ...routes]`, wrapping. A route that vanished leaves the default.
    fn cycle_sel_route(&self, dir: i64) {
        let routes = self.am.routes();
        let mut ui = self.ui.borrow_mut();
        let at = ui
            .sel_route
            .as_ref()
            .and_then(|sel| routes.iter().position(|r| r["name"] == sel["name"]))
            .map_or(0, |i| i + 1);
        let len = routes.len() as i64 + 1;
        let next = (at as i64 + dir + len) % len;
        ui.sel_route = usize::try_from(next - 1).ok().and_then(|i| routes.get(i).cloned());
    }

    /// Enter in switch mode: without a route the global default account, with one a pin of that route. A refused pin
    /// stays in select mode.
    fn do_switch_selection(self: &Rc<Self>) {
        let (at, route) = {
            let ui = self.ui.borrow();
            (ui.sel_idx, ui.sel_route.clone())
        };
        let normal = || self.ui.borrow_mut().mode = Mode::Normal;
        let rows = self.am.rows();
        let Some(account) = usize::try_from(at).ok().and_then(|i| rows.get(i)) else {
            normal();
            self.add_log("That account is no longer listed");
            return;
        };
        let name = account["name"].as_str().unwrap_or("").to_string();
        // Attach mode: the rotation lives in another process, so this is a request.
        if self.o.apply_switch.is_some() {
            normal();
            self.do_switch_remote(name);
            return;
        }
        let Some(am) = self.am.live() else { return };
        let Some(route) = route else {
            am.set_current_account(at);
            self.add_log(&format!("Switched to \"{name}\""));
            normal();
            return;
        };
        let route = route["name"].as_str().unwrap_or("").to_string();
        if am.get_route_pin(&route).is_some_and(|pinned| pinned.index() == at) {
            am.clear_route_pin(&route);
            self.add_log(&format!("Unpinned route \"{route}\""));
            normal();
            return;
        }
        match am.set_route_pin(&route, at) {
            Ok(()) => {
                self.add_log(&format!("Pinned \"{name}\" for route \"{route}\""));
                normal();
            }
            Err(reason) => self.add_log(&format!("Can't pin: {reason}")),
        }
    }

    /// Ask the running server to switch. A failure is reported as one.
    fn do_switch_remote(self: &Rc<Self>, asked: String) {
        let Some(apply) = self.o.apply_switch.clone() else { return };
        let tui = self.clone();
        self.run(async move {
            match turn(apply(asked.clone())).await {
                Ok(res) => {
                    // The server echoes what it settled on. `eligible: false`: the account cannot serve now, and the
                    // server knows why; its text comes over the wire into a fixed-width frame.
                    let account = &res["account"];
                    let name = if crate::js::truthy(account) {
                        Some(safe_line(&crate::js::string_of(account), 64)).filter(|s| !s.is_empty()).unwrap_or(asked)
                    } else {
                        asked
                    };
                    if res["eligible"] == Value::Bool(false) {
                        let reason = res["reason"].as_str().map_or_else(String::new, |r| {
                            let spaced: String = r.chars().map(|c| if is_control_like(c) { ' ' } else { c }).collect();
                            crate::js::utf16_slice(crate::js::trim(&spaced), 0, 60)
                        });
                        let why = if reason.is_empty() {
                            "it cannot serve requests right now".to_string()
                        } else {
                            format!("it is {reason}")
                        };
                        tui.add_log(&format!("Switched to \"{name}\" — {why}"));
                    } else {
                        tui.add_log(&format!("Switched to \"{name}\""));
                    }
                }
                Err(err) => tui.add_log(&format!("Switch failed: {}", err.message)),
            }
            tui.render(false);
        });
    }

    /// The add chooser is opened from the settings screen, so every way out returns there.
    fn key_add(self: &Rc<Self>, k: &str) {
        if k == "i" {
            self.do_import();
            self.ui.borrow_mut().mode = Mode::Settings;
        } else if k == "k" {
            let mut ui = self.ui.borrow_mut();
            ui.mode = Mode::Input;
            ui.input_return = Mode::Settings;
            ui.input_prompt = "API key".into();
            ui.input_buf.clear();
            ui.input_secret = true;
            ui.input_cb = Some(InputCb::AddKey);
        } else if k == "esc" || k == "q" {
            self.ui.borrow_mut().mode = Mode::Settings;
        }
    }

    fn key_input(self: &Rc<Self>, k: &str) {
        if k == "enter" || k == "esc" {
            let (cb, value) = {
                let mut ui = self.ui.borrow_mut();
                ui.mode = ui.input_return;
                ui.input_secret = false;
                (ui.input_cb.take(), std::mem::take(&mut ui.input_buf))
            };
            if k == "enter"
                && let Some(cb) = cb
            {
                self.input_done(cb, value);
            }
        } else if k == "bs" {
            self.ui.borrow_mut().input_buf.pop();
        } else if utf16_len(k) == 1 {
            self.ui.borrow_mut().input_buf.push_str(k);
        }
    }

    fn input_done(self: &Rc<Self>, cb: InputCb, value: String) {
        let trimmed = crate::js::trim(&value).to_string();
        // The settings prompts drop an empty entry; the route and blocklist ones pass it on.
        match cb {
            InputCb::AddKey if !value.is_empty() => self.do_add_key(value),
            InputCb::Threshold if !value.is_empty() => self.do_set_threshold(&trimmed),
            InputCb::Probe if !value.is_empty() => self.do_set_probe(&trimmed),
            InputCb::UpstreamProxy if !value.is_empty() => self.do_set_upstream_proxy(&trimmed),
            InputCb::SxKey if !value.is_empty() => self.do_set_sx_key(trimmed),
            InputCb::AccountRouting(idx) if !value.is_empty() => self.do_set_account_routing(idx, trimmed),
            InputCb::BlockAdd => self.do_blocklist_add(trimmed),
            InputCb::RouteName(draft) => self.route_name_given(draft, trimmed),
            InputCb::RouteMatch(draft) => self.route_match_given(draft, trimmed),
            _ => {}
        }
    }

    /// The login panel. Esc cancels, Enter submits. `c` copies the link again only while the field is empty.
    fn key_login(self: &Rc<Self>, k: &str) {
        let Some(serial) = self.ui.borrow().login.as_ref().map(|l| l.serial) else {
            self.ui.borrow_mut().mode = Mode::Normal;
            return;
        };
        if k == "esc" {
            self.panel(serial, |login| login.controller.abort());
            self.close_login();
        } else if k == "enter" {
            self.submit_login(serial);
        } else if k == "bs" {
            self.panel(serial, |login| {
                login.buf.pop();
                login.error = None;
            });
        } else if k == "c" && self.panel(serial, |login| login.buf.is_empty()) == Some(true) {
            if self.copy_login_url() {
                self.panel(serial, |login| login.notice = Some("Sent again."));
            }
        } else if utf16_len(k) == 1 && !field_text(k).is_empty() {
            self.panel(serial, |login| {
                login.buf.push_str(k);
                login.error = None;
            });
        }
    }

    /// A paste the flow takes closes the panel; one it refuses stays open with the reason and an empty field.
    fn submit_login(&self, serial: u64) {
        let Some((Some(prompt), value)) = self.panel(serial, |l| (l.prompt.clone(), l.buf.clone())) else { return };
        if crate::js::trim(&value).is_empty() {
            return;
        }
        match (prompt.submit)(&value) {
            // `false` means the browser got there first: nothing more to wait for either.
            Ok(_) => self.close_login(),
            Err(err) => {
                self.panel(serial, |login| {
                    login.error = Some(safe_line(&err.message, 300));
                    login.buf.clear();
                });
            }
        }
    }

    /// Open the panel before the flow is even listening, so that Esc can cancel from the first moment.
    pub(crate) fn open_login(&self, account: &str, controller: AbortController) -> u64 {
        let serial = {
            let mut ui = self.ui.borrow_mut();
            ui.login_seq += 1;
            let serial = ui.login_seq;
            ui.login = Some(LoginPanel {
                account: account.to_string(),
                controller,
                prompt: None,
                buf: String::new(),
                error: None,
                notice: None,
                pasting: false,
                held: String::new(),
                timer: None,
                timer_gen: 0,
                link_id: format!("teamclaude-login-{serial}"),
                serial,
            });
            ui.mode = Mode::Login;
            serial
        };
        self.write_terminal(PASTE_ON);
        serial
    }

    /// The flow is listening: show its link and copy it, unless the panel was closed meanwhile.
    pub(crate) fn login_prompted(&self, serial: u64, prompt: LoginPrompt) {
        if self.panel(serial, |login| login.prompt = Some(prompt)).is_none() {
            return;
        }
        self.copy_login_url();
        self.render(false);
    }

    pub(crate) fn close_login(&self) {
        let login = {
            let mut ui = self.ui.borrow_mut();
            let login = ui.login.take();
            if login.is_some() && ui.mode == Mode::Login {
                ui.mode = Mode::Normal;
            }
            login
        };
        let Some(mut login) = login else { return };
        login.timer_off();
        self.write_terminal(PASTE_OFF);
    }

    /// Put the panel's link on the clipboard (OSC 52). True when it was sent.
    pub(crate) fn copy_login_url(&self) -> bool {
        let url = self.ui.borrow().login.as_ref().and_then(|l| l.prompt.as_ref().map(|p| p.url.clone()));
        let Some(url) = url else { return false };
        self.write_terminal(&crate::osc::clipboard_sequence(&url, self.o.tmux))
    }

    /// A control sequence for the terminal itself. Nothing once the terminal is gone; not dropped while it is
    /// behind, as a frame is: the next frame does not repeat it.
    fn write_terminal(&self, seq: &str) -> bool {
        self.running.get() && !self.stdout_dead.get() && self.term.write(seq, None).is_ok()
    }
}
