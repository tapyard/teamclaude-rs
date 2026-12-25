//! The settings screen (`src/tui.js`, 1443–1705, 1732–1800, 3874–3990).
//!
//! The cursor walks `settings_fields`; `render_settings` draws the rows. Both build the same list, so what the
//! cursor can reach is what is drawn.

use std::rc::Rc;

use serde_json::Value;

use super::columns::{account_sort_label, mask_key};
use super::input::InputCb;
use super::text::{RESET, REV, bold, cyan, dim, gray, green, red, rpad, strip, yellow};
use super::{Mode, SelAction, Tui, Ui};
use crate::js;
use crate::status_renderer::format_percent;
use crate::upstream_proxy::{describe_proxy, describe_self_proxy, get_upstream_proxy};

/// What a settings row does on a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    NudgeThreshold(i64),
    PromptThreshold,
    ToggleAutoRedeem,
    NudgeProbe(i64),
    PromptProbe,
    ToggleProbeDisabled,
    ToggleBarPercent,
    ToggleBarStretch,
    CycleEventLogging(i64),
    ToggleClientMode,
    ToggleSessionTitles,
    OpenRoutes,
    OpenBlocklist,
    OpenAdd,
    PickRemove,
    PickReorder,
    CycleSort(i64),
    PromptUpstreamProxy,
    PickRouting,
    CycleSxMode(i64),
    PromptSxKey,
    ClearSxKey,
}

/// A navigable row of the settings screen.
#[derive(Clone, Debug)]
pub struct Field {
    pub id: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    /// What the row shows now.
    pub value: String,
    pub left: Option<Act>,
    pub right: Option<Act>,
    pub enter: Option<Act>,
}

fn field(id: &'static str, label: &'static str, hint: &'static str, value: String) -> Field {
    Field { id, label, hint, value, left: None, right: None, enter: None }
}

fn toggle(id: &'static str, label: &'static str, value: String, act: Act) -> Field {
    Field { left: Some(act), right: Some(act), enter: Some(act), ..field(id, label, "←→ toggle", value) }
}

fn on_off(on: bool) -> String {
    if on { green("on") } else { gray("off") }
}

fn count_of(n: usize, noun: &str) -> String {
    if n == 0 { gray("none") } else { green(&format!("{n} {noun}{}", if n == 1 { "" } else { "s" })) }
}

impl Tui {
    /// Rows are conditional, so they are always indexed through the returned list.
    pub fn settings_fields(&self, rows: &[Value]) -> Vec<Field> {
        let mut fields = Vec::new();

        // A per-bucket table cannot be edited by one control, and a number written over it would discard it.
        fields.push(match self.per_bucket_thresholds() {
            Some(table) => field("threshold", "Switch threshold", "per-bucket — edit config", green(&table)),
            None => {
                let value = green(&format_percent(self.effective_threshold()));
                Field {
                    left: Some(Act::NudgeThreshold(-1)),
                    right: Some(Act::NudgeThreshold(1)),
                    enter: Some(Act::PromptThreshold),
                    ..field("threshold", "Switch threshold", "←→ ±1%", value)
                }
            }
        });

        // Here as well as in the config file, because the one thing needed of it is to turn it off at once.
        let redeem = on_off(self.setting("autoRedeemResets") == Value::Bool(true));
        fields.push(toggle("autoRedeemResets", "Auto-redeem", redeem, Act::ToggleAutoRedeem));

        let probe = self.setting("quotaProbeSeconds");
        let seconds = if js::truthy(&probe) { js::number_of(&probe) } else { 0.0 };
        let shown = if seconds > 0.0 { green(&format!("{}s", js::string_of(&probe))) } else { gray("off (passive)") };
        fields.push(Field {
            left: Some(Act::NudgeProbe(-30)),
            right: Some(Act::NudgeProbe(30)),
            enter: Some(Act::PromptProbe),
            ..field("probe", "Quota probe", "←→ ±30s", shown)
        });

        let disabled = on_off(self.setting("probeDisabledAccounts") == Value::Bool(true));
        fields.push(toggle("probeDisabledAccounts", "Probe disabled", disabled, Act::ToggleProbeDisabled));
        let percent = on_off(self.setting("quotaBarPercent") == Value::Bool(true));
        fields.push(toggle("quotaBarPercent", "Bar percentage", percent, Act::ToggleBarPercent));
        let stretch = on_off(self.setting("quotaBarStretch") != Value::Bool(false));
        fields.push(toggle("quotaBarStretch", "Stretch lone bar", stretch, Act::ToggleBarStretch));

        let logging = self.setting("eventLogging");
        let logging = match logging.as_str() {
            Some("show") => green("show"),
            Some("block") => red("block"),
            _ => gray("hide"),
        };
        fields.push(Field {
            left: Some(Act::CycleEventLogging(-1)),
            right: Some(Act::CycleEventLogging(1)),
            enter: Some(Act::CycleEventLogging(1)),
            ..field("eventlog", "Event logging", "←→ cycle", logging)
        });

        let client = if self.setting("defaultClientMode") == "base-url" { yellow("base-url") } else { green("mitm") };
        fields.push(toggle("clientMode", "Client mode", client, Act::ToggleClientMode));

        if let Some(titles) = &self.o.session_titles {
            let enabled = on_off(titles.enabled());
            fields.push(toggle("sessionTitles", "Session titles", enabled, Act::ToggleSessionTitles));
        }

        let routes = self.setting("routes").as_array().map_or(0, Vec::len);
        fields.push(Field {
            enter: Some(Act::OpenRoutes),
            ..field("routes", "Manage routing", "Enter to open", count_of(routes, "route"))
        });
        let blocked = self.setting("blockedModels").as_array().map_or(0, Vec::len);
        let blocked = if blocked == 0 { gray("none") } else { red(&format!("{blocked} blocked")) };
        fields.push(Field {
            enter: Some(Act::OpenBlocklist),
            ..field("blocklist", "Blocked models", "Enter to edit", blocked)
        });
        fields.push(Field {
            enter: Some(Act::OpenAdd),
            ..field("addAccount", "Add account", "Enter to open", count_of(rows.len(), "account"))
        });
        if !rows.is_empty() {
            fields.push(Field {
                enter: Some(Act::PickRemove),
                ..field("removeAccount", "Remove account", "Enter to pick", dim("—"))
            });
        }
        // Below two arrangeable rows no key would do anything.
        if self.arrangeable(rows).len() > 1 {
            fields.push(Field {
                enter: Some(Act::PickReorder),
                ..field("orderAccounts", "Reorder accounts", "Enter to arrange", dim("—"))
            });
        }
        if rows.len() > 1 {
            let sort = self.account_sort();
            let label = account_sort_label(sort).unwrap_or(sort);
            let value = if sort == "arranged" { gray(label) } else { green(label) };
            fields.push(Field {
                left: Some(Act::CycleSort(-1)),
                right: Some(Act::CycleSort(1)),
                enter: Some(Act::CycleSort(1)),
                ..field("accountSort", "Sort accounts", "←→ cycle", value)
            });
        }

        let resolved = get_upstream_proxy();
        let proxy = match &resolved.proxy {
            // A dropped self-proxy reads as direct too: say that a value that was set is not in force.
            None if resolved.source == "self" => {
                dim("(direct) ") + &gray(&describe_self_proxy(&resolved).unwrap_or_default())
            }
            None => dim("(direct)"),
            Some(proxy) => {
                let via = resolved.source.strip_prefix("env:").map_or_else(String::new, |v| gray(&format!(" ({v})")));
                green(&describe_proxy(Some(proxy))) + &via
            }
        };
        fields.push(Field {
            enter: Some(Act::PromptUpstreamProxy),
            ..field("upstreamProxy", "Upstream proxy", "Enter to set", proxy)
        });

        // One account's own proxy. Named "proxy", not "routing": the routes screen is per model.
        if !rows.is_empty() {
            let routed = rows.iter().filter(|a| js::truthy(&a["routing"])).count();
            let value = if routed > 0 { green(&format!("{routed} of {} routed", rows.len())) } else { dim("(none)") };
            fields.push(Field {
                enter: Some(Act::PickRouting),
                ..field("accountProxy", "Account proxy", "Enter to pick", value)
            });
        }

        if let Some(sx) = &self.o.sx {
            let mode = match sx.mode().as_str() {
                "always" => green("always"),
                "429" => cyan("on 429 only"),
                _ => gray("off"),
            };
            fields.push(Field {
                left: Some(Act::CycleSxMode(-1)),
                right: Some(Act::CycleSxMode(1)),
                enter: Some(Act::CycleSxMode(1)),
                ..field("sxmode", "sx.org mode", "←→ cycle", mode)
            });
            let key = self.sx_key();
            let value = key.as_deref().map_or_else(|| dim("(not set)"), mask_key);
            fields.push(Field {
                enter: Some(Act::PromptSxKey),
                ..field("sxkey", "sx.org API key", "Enter to set", value)
            });
            if key.is_some() {
                fields.push(Field {
                    enter: Some(Act::ClearSxKey),
                    ..field("sxclear", "Clear sx.org key", "Enter to clear", dim("—"))
                });
            }
        }
        fields
    }

    /// `config.sx?.apiKey`, when truthy.
    fn sx_key(&self) -> Option<String> {
        Some(self.setting("sx")["apiKey"].clone()).filter(js::truthy).map(|k| js::string_of(&k))
    }

    fn effective_threshold(&self) -> f64 {
        self.am.effective_threshold()
    }

    /// A one-line rendering of a per-bucket threshold table; `None` when the threshold is a number.
    fn per_bucket_thresholds(&self) -> Option<String> {
        let mut table = self.am.switch_threshold();
        if table.is_null() {
            table = self.setting("switchThreshold");
        }
        let entries: Vec<(String, &Value)> = match &table {
            Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v)).collect(),
            Value::Array(items) => items.iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect(),
            _ => return None,
        };
        let line = entries
            .iter()
            .filter_map(|(k, v)| Some(format!("{k}:{}%", js::to_string(js::round(v.as_f64()? * 100.0)))))
            .collect::<Vec<_>>()
            .join(" ");
        Some(line).filter(|l| !l.is_empty())
    }

    pub(crate) fn act(self: &Rc<Self>, act: Act) {
        match act {
            Act::NudgeThreshold(delta) => self.nudge_threshold(delta as f64),
            Act::PromptThreshold => {
                self.prompt_input("Switch threshold % (1-100, tenths allowed)", InputCb::Threshold, false);
            }
            Act::ToggleAutoRedeem => self.toggle_auto_redeem_resets(),
            Act::NudgeProbe(delta) => self.nudge_probe(delta as f64),
            Act::PromptProbe => self.prompt_input("Quota probe seconds (0=off, min 30)", InputCb::Probe, false),
            Act::ToggleProbeDisabled => self.toggle_probe_disabled_accounts(),
            Act::ToggleBarPercent => self.toggle_quota_bar_percent(),
            Act::ToggleBarStretch => self.toggle_quota_bar_stretch(),
            Act::CycleEventLogging(dir) => self.cycle_event_logging(dir),
            Act::ToggleClientMode => self.toggle_client_mode(),
            Act::ToggleSessionTitles => self.toggle_session_titles(),
            Act::OpenRoutes => {
                let mut ui = self.ui.borrow_mut();
                ui.mode = Mode::Routes;
                ui.route_idx = 0;
            }
            Act::OpenBlocklist => {
                let mut ui = self.ui.borrow_mut();
                ui.mode = Mode::Blocklist;
                ui.block_idx = 0;
            }
            Act::OpenAdd => self.ui.borrow_mut().mode = Mode::Add,
            Act::PickRemove => {
                let rows = self.am.rows();
                let first = self.display_order(&rows).first().map_or(0, |i| *i as i64);
                self.pick_account(SelAction::Remove, first);
            }
            Act::PickReorder => {
                let rows = self.am.rows();
                let first = self.arrangeable(&rows).first().map_or(0, |i| *i as i64);
                self.pick_account(SelAction::Reorder, first);
            }
            Act::CycleSort(dir) => self.cycle_account_sort(dir),
            Act::PromptUpstreamProxy => {
                self.prompt_input("Upstream proxy (host:port, or blank for direct)", InputCb::UpstreamProxy, false);
            }
            Act::PickRouting => {
                let rows = self.am.rows();
                let first = self.display_order(&rows).first().map_or(0, |i| *i as i64);
                self.pick_account(SelAction::Routing, first);
            }
            Act::CycleSxMode(dir) => self.cycle_sx_mode(dir),
            Act::PromptSxKey => self.prompt_input("sx.org API key", InputCb::SxKey, true),
            Act::ClearSxKey => self.do_clear_sx_key(),
        }
    }

    fn pick_account(&self, action: SelAction, idx: i64) {
        let mut ui = self.ui.borrow_mut();
        ui.mode = Mode::Select;
        ui.sel_action = Some(action);
        ui.sel_idx = idx;
        ui.sel_return = Mode::Settings;
    }

    pub(crate) fn key_settings(self: &Rc<Self>, k: &str) {
        let fields = self.settings_fields(&self.am.rows());
        let n = fields.len();
        let at = {
            let mut ui = self.ui.borrow_mut();
            if n > 0 && ui.set_idx >= n {
                ui.set_idx = n - 1;
            }
            ui.set_idx
        };
        let current = fields.get(at);
        let act = if k == "up" || k == "k" {
            self.ui.borrow_mut().set_idx = (at + n - 1) % n.max(1);
            None
        } else if k == "down" || k == "j" {
            self.ui.borrow_mut().set_idx = (at + 1) % n.max(1);
            None
        } else if k == "left" {
            current.and_then(|f| f.left)
        } else if k == "right" {
            current.and_then(|f| f.right)
        } else if k == "enter" {
            current.and_then(|f| f.enter)
        } else {
            if k == "esc" || k == "q" {
                self.ui.borrow_mut().mode = Mode::Normal;
            }
            None
        };
        if let Some(act) = act {
            self.act(act);
        }
    }

    /// Open the text prompt, returning to the settings screen. `secret` masks the echo: the footer is on screen for
    /// as long as a key is being typed.
    pub(crate) fn prompt_input(&self, prompt: &str, cb: InputCb, secret: bool) {
        let mut ui = self.ui.borrow_mut();
        ui.mode = Mode::Input;
        ui.input_return = Mode::Settings;
        ui.input_prompt = prompt.into();
        ui.input_buf.clear();
        ui.input_secret = secret;
        ui.input_cb = Some(cb);
    }

    fn nudge_threshold(self: &Rc<Self>, delta: f64) {
        // From the exact percent, so a threshold set to a tenth keeps its fraction.
        let cur = self.effective_threshold() * 100.0;
        let next = (cur + delta).clamp(1.0, 100.0);
        if next != cur {
            self.do_set_threshold(&js::to_string(next));
        }
    }

    fn nudge_probe(self: &Rc<Self>, delta: f64) {
        let probe = self.setting("quotaProbeSeconds");
        let cur = if js::truthy(&probe) { js::number_of(&probe) } else { 0.0 };
        let next = (cur + delta).max(0.0);
        if next != cur {
            self.do_set_probe(&js::to_string(next));
        }
    }

    /// Draws the settings screen into `lines`; returns the index of the cursor row, or -1.
    pub(crate) fn render_settings(&self, ui: &mut Ui, rows: &[Value], lines: &mut Vec<String>) -> i64 {
        let fields = self.settings_fields(rows);
        if ui.set_idx >= fields.len() {
            ui.set_idx = fields.len().saturating_sub(1);
        }
        let selected = fields.get(ui.set_idx).map(|f| f.id);
        let mut sel_line = -1;
        let by_id = |id: &str| fields.iter().find(|f| f.id == id);
        let pad = |label: &str| js::string::pad_end(label, 16, ' ');

        // A navigable row with a highlight bar on the cursor row.
        let row = |lines: &mut Vec<String>, sel_line: &mut i64, id: &str| {
            let field = by_id(id);
            let label = pad(field.map_or("", |f| f.label));
            let value = field.map_or("", |f| f.value.as_str());
            let line = match field {
                Some(field) if Some(field.id) == selected => {
                    *sel_line = lines.len() as i64;
                    let hint = format!("   {}", dim(field.hint));
                    let inner = rpad(&format!(" {label}  {} ", strip(value)), 34);
                    format!("  {}{REV}{inner}{RESET}{hint}", cyan("▸"))
                }
                _ => format!("    {}  {value}", dim(&label)),
            };
            lines.push(line);
        };
        let info = |label: &str, value: &str| format!("    {}  {value}", dim(&pad(label)));
        let title = |name: &str, about: &str| bold(&format!("  {name}")) + &dim(&format!("  — {about}"));

        lines.push(String::new());
        lines.push(title("Rotation", "switch accounts when quota crosses the threshold"));
        row(lines, &mut sel_line, "threshold");
        row(lines, &mut sel_line, "autoRedeemResets");
        lines.push(dim("  Spend a free Codex rate-limit reset credit when the whole pool"));
        lines.push(dim("  is dry. Irreversible and scarce — off unless you say otherwise."));
        lines.push(String::new());
        lines.push(title("Quota probe", "refresh idle accounts from the usage endpoint"));
        row(lines, &mut sel_line, "probe");
        row(lines, &mut sel_line, "probeDisabledAccounts");
        lines.push(dim("  Also refresh accounts you disabled. Refreshes their tokens too."));
        lines.push(String::new());
        lines.push(title("Quota bars", "what the bar on each account row carries"));
        row(lines, &mut sel_line, "quotaBarPercent");
        row(lines, &mut sel_line, "quotaBarStretch");
        lines.push(dim("  A row with one window (no 5-hour limit) widens its bar across both columns."));
        lines.push(String::new());
        lines.push(title("Activity log", "what to do with Claude Code's telemetry"));
        row(lines, &mut sel_line, "eventlog");
        if by_id("sessionTitles").is_some() {
            row(lines, &mut sel_line, "sessionTitles");
        }
        lines.push(String::new());
        lines.push(title("Launch", "how `teamclaude run` and `env` reach the proxy when no flag says"));
        row(lines, &mut sel_line, "clientMode");
        lines.push(String::new());
        lines.push(title("Routing", "pin model families to specific accounts, or block them outright"));
        row(lines, &mut sel_line, "routes");
        row(lines, &mut sel_line, "blocklist");
        lines.push(String::new());
        lines.push(title("Accounts", "add (import / API key), remove, or set the order they list in"));
        row(lines, &mut sel_line, "addAccount");
        for id in ["removeAccount", "orderAccounts"] {
            if by_id(id).is_some() {
                row(lines, &mut sel_line, id);
            }
        }
        if by_id("accountSort").is_some() {
            row(lines, &mut sel_line, "accountSort");
            lines.push(dim("  A reset sort lists the account whose window ends soonest first;"));
            lines.push(dim("  S7/F7 read the weekly window on an account without one. The"));
            lines.push(dim("  arranged order breaks ties."));
        }
        lines.push(String::new());
        // Before the sx.org block, which returns early without sx: a host behind a corporate proxy needs this one.
        lines.push(title("Network", "how this machine reaches Anthropic"));
        row(lines, &mut sel_line, "upstreamProxy");
        let account_proxy = by_id("accountProxy").is_some();
        if account_proxy {
            row(lines, &mut sel_line, "accountProxy");
        }
        lines.push(dim("  Set when the machine has no direct route out (HTTPS_PROXY is"));
        lines.push(dim("  picked up automatically). Applies to requests, login and refresh."));
        if account_proxy {
            lines.push(dim("  An account proxy carries ONE account instead, all of its traffic:"));
            lines.push(dim("  socks5h://user:pass@host:1080 (also socks5, socks4a, socks4, http)."));
        }
        lines.push(String::new());
        lines.push(title("sx.org proxy", "route upstream via a residential IP (429 workaround)"));
        lines.push(String::new());
        let Some(sx) = &self.o.sx else {
            lines.push(yellow("  Unavailable in this build."));
            return sel_line;
        };
        let key = self.sx_key();
        let proxy = if sx.mode() == "off" {
            gray("—")
        } else if sx.is_provisioned() {
            let (host, port) = sx.proxy().unwrap_or_default();
            green(&format!("{host}:{port}"))
        } else if key.is_some() {
            yellow("not provisioned")
        } else {
            gray("no key")
        };
        let balance = ui.sx_balance.as_ref().filter(|b| js::truthy(b));
        row(lines, &mut sel_line, "sxmode");
        row(lines, &mut sel_line, "sxkey");
        lines.push(info("Proxy", &proxy));
        let balance = balance.map_or_else(
            || dim("…"),
            |b| green(&format!("${}", js::to_fixed(b.get("balance").map_or(f64::NAN, js::number_of), 4))),
        );
        lines.push(info("Balance", &balance));
        if by_id("sxclear").is_some() {
            row(lines, &mut sel_line, "sxclear");
        }
        lines.push(String::new());
        lines.push(dim("  always    tunnel ALL upstream traffic through sx.org"));
        lines.push(dim("  on 429    only retry through sx.org after a 429 (fresh IP)"));
        lines.push(dim("  off       never use sx.org (API key is kept)"));
        lines.push(String::new());
        lines.push(dim("  TLS stays end-to-end; residential traffic is metered by sx.org."));
        if key.is_none() {
            lines.push(String::new());
            lines.push(dim("  No sx.org account yet? Signing up via https://sx.org/c/ufVrLW"));
            lines.push(dim("  costs nothing extra and supports TeamClaude development."));
        }
        sel_line
    }
}
