//! `tui-settings`, `tui-repaint`, `tui-paint-nonblocking`, `tui-frame-window`, `tui-header-version`,
//! `activity-effort` and `activity-log-mode`.

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::tui::actions::SxResult;
use crate::tui::columns::mask_key;
use crate::tui::render::viewport;
use crate::tui::text::display_width;
use crate::tui::{Mode, SxControl};

fn one() -> Screen {
    let mut config = base_config();
    config["accounts"] = json!([{"name": "a", "type": "oauth"}]);
    config["blockedModels"] = json!([]);
    screen_with(manager(&[oauth("a")]), config, |_| {})
}

/// An sx.org client that answers at once.
struct Sx {
    mode: RefCell<String>,
    provisioned: bool,
}

impl SxControl for Sx {
    fn mode(&self) -> String {
        self.mode.borrow().clone()
    }

    fn api_key(&self) -> Option<String> {
        None
    }

    fn proxy(&self) -> Option<(String, u16)> {
        self.provisioned.then(|| ("203.0.113.7".to_string(), 8080))
    }

    fn is_provisioned(&self) -> bool {
        self.provisioned
    }

    fn balance(&self) -> futures_util::future::LocalBoxFuture<'static, Option<Value>> {
        Box::pin(async { None })
    }

    fn configure(&self, _: String, _: String) -> futures_util::future::LocalBoxFuture<'static, SxResult> {
        Box::pin(async { SxResult { ok: true, error: None, proxy: None } })
    }

    fn set_mode(&self, mode: String) -> futures_util::future::LocalBoxFuture<'static, SxResult> {
        self.mode.replace(mode);
        Box::pin(async { SxResult { ok: true, error: None, proxy: None } })
    }

    fn disable(&self) {}
}

fn sx(mode: &str, provisioned: bool) -> Rc<Sx> {
    Rc::new(Sx { mode: RefCell::new(mode.into()), provisioned })
}

fn with_sx(client: Rc<Sx>) -> Screen {
    screen_with(manager(&[oauth("a")]), base_config(), |o| o.sx = Some(client))
}

fn settings_at(s: &Screen, idx: usize) -> String {
    let rows = s.am.rows();
    let mut lines = Vec::new();
    let mut ui = s.ui.borrow_mut();
    ui.set_idx = idx;
    s.render_settings(&mut ui, &rows, &mut lines);
    lines.iter().map(|l| plain(l)).collect::<Vec<_>>().join("\n")
}

fn every_row_is_drawn(s: &Screen) {
    let fields = s.settings_fields(&s.am.rows());
    assert!(!fields.is_empty());
    for (i, field) in fields.iter().enumerate() {
        let text = settings_at(s, i);
        assert!(text.contains(field.label), "\"{}\" is reachable but never drawn", field.label);
        assert!(text.contains('▸'), "the cursor vanishes on \"{}\"", field.label);
    }
}

fn field(s: &Screen, id: &str) -> crate::tui::settings::Field {
    s.settings_fields(&s.am.rows()).into_iter().find(|f| f.id == id).unwrap()
}

fn shown(s: &Screen, id: &str) -> String {
    plain(&field(s, id).value)
}

async fn right(s: &Screen, id: &str) {
    s.act(field(s, id).right.unwrap());
    settle().await;
}

// js: tui-settings.test.js:36
#[test]
fn every_navigable_settings_row_is_drawn_with_the_cursor() {
    every_row_is_drawn(&one());
}

// js: tui-settings.test.js:50
#[test]
fn the_sx_rows_are_drawn_once_an_sx_client_exists() {
    let s = with_sx(sx("always", true));
    s.config.borrow_mut()["sx"] = json!({"apiKey": "sx-abcd1234"});
    every_row_is_drawn(&s);
    assert!(s.settings_fields(&s.am.rows()).iter().any(|f| f.id == "sxclear"));
}

// js: tui-settings.test.js:68
#[test]
fn a_short_sx_key_is_not_shown_whole_by_its_mask() {
    assert_eq!(mask_key("sk-ant-api03-abcdefgh"), "sk-a…efgh");
    assert_eq!(mask_key("12345678"), "…5678");
    assert_eq!(mask_key("abcd"), "****");
    let s = with_sx(sx("always", false));
    s.config.borrow_mut()["sx"] = json!({"apiKey": "short-key", "mode": "always"});
    let row = field(&s, "sxkey");
    let value = plain(&row.value);
    assert!(!value.contains("short-key"));
    assert_eq!(value, "…-key");
    s.act(row.enter.unwrap());
    assert!(s.ui.borrow().input_secret);
}

fn saved(s: &Screen, key: &str) -> Vec<Value> {
    s.saved.borrow().iter().map(|c| c[key].clone()).collect()
}

// js: tui-settings.test.js:87
#[tokio::test(flavor = "local")]
async fn the_bar_percentage_toggles_on_from_a_config_without_the_key() {
    let s = one();
    assert_eq!(shown(&s, "quotaBarPercent"), "off");
    right(&s, "quotaBarPercent").await;
    assert_eq!(s.config.borrow()["quotaBarPercent"], true);
    assert_eq!(shown(&s, "quotaBarPercent"), "on");
    right(&s, "quotaBarPercent").await;
    assert_eq!(s.config.borrow()["quotaBarPercent"], false);
    assert_eq!(saved(&s, "quotaBarPercent"), [true, false]);
}

// js: tui-settings.test.js:105
#[tokio::test(flavor = "local")]
async fn the_lone_bar_stretch_toggles_off_from_a_config_without_the_key() {
    let s = one();
    assert_eq!(shown(&s, "quotaBarStretch"), "on");
    right(&s, "quotaBarStretch").await;
    assert_eq!(s.config.borrow()["quotaBarStretch"], false);
    assert_eq!(shown(&s, "quotaBarStretch"), "off");
    right(&s, "quotaBarStretch").await;
    assert_eq!(s.config.borrow()["quotaBarStretch"], true);
    assert_eq!(saved(&s, "quotaBarStretch"), [false, true]);
}

// js: tui-settings.test.js:121
#[tokio::test(flavor = "local")]
async fn probe_disabled_toggles_on_from_a_config_without_the_key() {
    let s = one();
    assert_eq!(shown(&s, "probeDisabledAccounts"), "off");
    right(&s, "probeDisabledAccounts").await;
    assert_eq!(s.config.borrow()["probeDisabledAccounts"], true);
    s.act(field(&s, "probeDisabledAccounts").left.unwrap());
    settle().await;
    assert_eq!(s.config.borrow()["probeDisabledAccounts"], false);
    assert_eq!(saved(&s, "probeDisabledAccounts"), [true, false]);
}

// js: tui-settings.test.js:140
#[tokio::test(flavor = "local")]
async fn a_toggle_whose_save_fails_is_put_back() {
    let s = one();
    s.config.borrow_mut()["eventLogging"] = "hide".into();
    s.save_error.replace(Some("EACCES: read-only".into()));
    right(&s, "eventlog").await;
    assert_eq!(s.config.borrow()["eventLogging"], "hide");
    assert_eq!(shown(&s, "eventlog"), "hide");
    assert!(s.logged("Failed to save: EACCES: read-only — event logging left unchanged"));
    right(&s, "clientMode").await;
    assert!(s.config.borrow().get("defaultClientMode").is_none());
    s.save_error.replace(None);
    right(&s, "eventlog").await;
    assert_eq!(s.config.borrow()["eventLogging"], "block");
}

// js: tui-settings.test.js:167
#[test]
fn a_short_terminal_scrolls_the_settings_screen() {
    let body: Vec<String> = (0..30).map(|i| format!("row {i}")).collect();
    let mut scroll = 0;
    assert_eq!(viewport(&mut scroll, body[..5].to_vec(), 2, 10), body[..5]);
    let out = viewport(&mut scroll, body.clone(), 0, 10);
    assert_eq!((out.len(), out[0].as_str()), (10, "row 0"));
    assert!(plain(&out[9]).contains("↓ 20 more"));
    let out = viewport(&mut scroll, body.clone(), 15, 10);
    assert_eq!(out.len(), 10);
    assert!(plain(&out[0]).contains("↑ ") && plain(&out[9]).contains("↓ "));
    assert!(out.iter().any(|l| l == "row 15"));
    assert!(out[0] != "row 15" && out[9] != "row 15");
    let out = viewport(&mut scroll, body.clone(), 29, 10);
    assert_eq!(out[9], "row 29");
    assert!(plain(&out[0]).contains("↑ 20 more"));
    let top = scroll;
    viewport(&mut scroll, body, 28, 10);
    assert_eq!(scroll, top);
}

// js: tui-settings.test.js:199
#[test]
fn the_settings_screen_keeps_its_footer_on_a_short_terminal() {
    let s = one();
    s.ui.borrow_mut().mode = Mode::Settings;
    let last = s.settings_fields(&s.am.rows()).len() - 1;
    s.ui.borrow_mut().set_idx = last;
    let lines = s.lines(100, 24);
    assert_eq!(lines.len(), 24);
    let footer = lines[23].to_lowercase();
    assert!(["esc", "back", "quit"].iter().any(|w| footer.contains(w)), "{footer}");
    assert!(lines.iter().any(|l| l.contains("↑ ") && l.contains(" more")));
    assert!(lines.iter().any(|l| l.contains('▸')));
}

// ── tui-repaint ──

// js: tui-repaint.test.js:31
#[tokio::test(flavor = "local")]
async fn the_tick_is_slow_while_idle_and_fast_only_while_animating() {
    let s = one();
    let idle = s.tick_delay();
    s.on_request_start(1, &request("POST", "/v1/messages"));
    let busy = s.tick_delay();
    assert!(busy < idle);
    assert!(idle >= 5000.0);
    s.on_request_end(1, &request("POST", "/v1/messages"));
    assert_eq!(s.tick_delay(), idle);
}

// js: tui-repaint.test.js:60
#[test]
fn the_spinner_advances_only_when_on_screen() {
    let s = one();
    s.start();
    let frame = s.ui.borrow().frame;
    s.timers.fire();
    assert_eq!(s.ui.borrow().frame, frame);
    s.on_request_start(1, &request("POST", "/v1/messages"));
    s.timers.fire();
    assert_ne!(s.ui.borrow().frame, frame);
    s.stop();
}

// js: tui-repaint.test.js:75
#[test]
fn an_identical_frame_is_not_written_twice() {
    let _clock = frozen();
    let s = one();
    s.running.set(true);
    for _ in 0..3 {
        s.paint("SAME".into(), false);
    }
    assert_eq!(s.term.written(), ["SAME"]);
    s.paint("DIFFERENT".into(), false);
    assert_eq!(s.term.written().len(), 2);
    s.paint("DIFFERENT".into(), true);
    assert_eq!(s.term.written().len(), 3);
}

// js: tui-repaint.test.js:102
#[test]
fn an_unchanged_frame_is_still_repainted_eventually() {
    let clock = frozen();
    let s = one();
    s.running.set(true);
    s.paint("SAME".into(), false);
    s.paint("SAME".into(), false);
    assert_eq!(s.term.written().len(), 1);
    clock.advance(120_000.0);
    s.paint("SAME".into(), false);
    assert_eq!(s.term.written().len(), 2);
}

// js: tui-repaint.test.js:126
#[test]
fn a_request_arriving_while_idle_re_arms_the_tick_at_once() {
    let s = one();
    s.start();
    assert_eq!(s.timers.pending(), [5000.0]);
    s.on_request_start(1, &request("POST", "/v1/messages"));
    assert_eq!(s.timers.pending(), [500.0]);
    let armed = s.timers.total();
    s.on_request_start(2, &request("POST", "/v1/messages"));
    assert_eq!(s.timers.total(), armed, "already animating: not armed again");
    s.stop();
}

// ── tui-paint-nonblocking ──

// js: tui-paint-nonblocking.test.js:71
#[test]
fn a_frame_is_dropped_while_the_terminal_is_behind_and_painted_on_drain() {
    let s = one();
    s.running.set(true);
    // Every frame differs: each log line changes what is drawn.
    let add = |n: usize| {
        s.log.borrow_mut().push_front(crate::tui::LogEntry { t: String::new(), msg: format!("frame-{n}") });
    };
    add(1);
    s.render(true);
    assert_eq!(s.term.written().len(), 1);
    s.term.behind.set(true);
    add(2);
    s.render(true);
    add(3);
    s.render(true);
    assert_eq!(s.term.written().len(), 1);
    assert!(s.term.drain.borrow().is_some());
    add(4);
    s.term.drained();
    assert_eq!(s.term.written().len(), 2);
    assert!(s.term.last().contains("frame-4"));
    assert!(s.term.drain.borrow().is_none());
}

// js: tui-paint-nonblocking.test.js:96
#[test]
fn stdout_is_flipped_non_blocking_at_start_and_back_before_the_exit_sequence() {
    let s = one();
    s.start();
    assert_eq!(*s.term.blocking.borrow(), [false]);
    assert_eq!(*s.term.raw.borrow(), [true]);
    s.stop();
    assert_eq!(*s.term.blocking.borrow(), [false, true]);
    assert_eq!(*s.term.raw.borrow(), [true, false]);
    let last = s.term.last();
    assert!(last.contains("?25h") && last.ends_with("?1049l"), "{last:?}");
}

/// What was printed through the console in force before `start`.
fn before_start() -> crate::console::Capture {
    crate::console::capture()
}

// js: tui-paint-nonblocking.test.js:177
#[test]
fn a_stdout_error_is_recorded_once_and_stops_the_painting() {
    let errors = before_start();
    let s = one();
    s.start();
    assert!(s.term.error.borrow().is_some());
    assert!(!s.stdout_dead.get());
    s.term.fail("EPIPE");
    assert!(s.stdout_dead.get());
    assert_eq!(errors.lines().len(), 1);
    assert!(errors.text().contains("terminal lost (stdout: EPIPE)"));
    let writes = s.term.written().len();
    s.render(true);
    s.paint("the terminal is gone".into(), true);
    assert_eq!(s.term.written().len(), writes);
    s.term.fail("EPIPE");
    assert_eq!(errors.lines().len(), 1);
    assert!(!s.logged("terminal lost"));
}

// js: tui-paint-nonblocking.test.js:203
#[test]
fn the_server_keeps_running_headless_when_its_terminal_dies() {
    let _errors = before_start();
    let s = one();
    s.start();
    s.term.fail("EPIPE");
    assert_eq!(s.quits.get(), 0);
    assert!(s.is_running());
    s.stop();
}

// js: tui-paint-nonblocking.test.js:214
#[test]
fn an_attach_client_quits_when_its_terminal_dies() {
    let _errors = before_start();
    let s = screen_with(manager(&[oauth("a")]), base_config(), |o| o.remote = true);
    s.start();
    let writes = s.term.written().len();
    s.term.fail("EPIPE");
    assert_eq!(s.quits.get(), 1);
    assert!(!s.is_running());
    assert!(s.term.input.borrow().is_none());
    assert_eq!(s.term.written().len(), writes, "no exit sequence to a dead terminal");
    s.term.fail("EPIPE");
    assert_eq!(s.quits.get(), 1);
}

// js: tui-paint-nonblocking.test.js:232
#[test]
fn a_stdin_error_marks_the_terminal_dead() {
    let errors = before_start();
    let s = one();
    s.start();
    s.term.send(crate::tui::Input::Error("EIO".into()));
    assert!(s.stdout_dead.get());
    assert_eq!(errors.lines().len(), 1);
    assert!(errors.text().contains("stdin: EIO"));
    let writes = s.term.written().len();
    s.render(true);
    assert_eq!(s.term.written().len(), writes);
    s.stop();
}

// js: tui-paint-nonblocking.test.js:247
#[test]
fn stop_removes_the_listeners_once_its_last_write_has_completed() {
    let s = one();
    s.start();
    s.stop();
    assert!(s.term.input.borrow().is_none());
    assert!(s.term.error.borrow().is_none());
}

// js: tui-paint-nonblocking.test.js:259
#[test]
fn starting_again_does_not_stack_a_second_stdout_guard() {
    let s = one();
    s.start();
    s.term.write_error.replace(Some("EPIPE".into()));
    s.stop();
    assert!(s.term.error.borrow().is_some(), "a failed exit write keeps the guard");
    s.term.write_error.replace(None);
    s.start();
    assert!(s.term.error.borrow().is_some());
    assert!(!s.stdout_dead.get());
    s.stop();
}

// js: tui-paint-nonblocking.test.js:273
#[test]
fn a_dead_terminal_cannot_throw_out_of_stop() {
    let s = one();
    s.start();
    s.term.broken.set(true);
    s.stop();
    assert!(s.term.error.borrow().is_some());
}

// js: tui-paint-nonblocking.test.js:283
#[test]
fn a_stalled_terminal_that_never_drains_does_not_strand_the_next_paint() {
    let _errors = before_start();
    let s = one();
    s.start();
    s.term.behind.set(true);
    s.paint("parked".into(), true);
    s.term.fail("EPIPE");
    let before = s.term.written().len();
    s.term.behind.set(false);
    s.paint("later".into(), true);
    assert_eq!(s.term.written().len(), before);
    s.stop();
}

// js: tui-paint-nonblocking.test.js:302
#[test]
fn a_write_that_fails_after_stop_is_still_absorbed() {
    let errors = before_start();
    let s = one();
    s.start();
    s.term.write_error.replace(Some("EPIPE".into()));
    s.stop();
    assert!(s.term.error.borrow().is_some());
    s.term.fail("EPIPE");
    assert!(s.stdout_dead.get());
    assert_eq!(errors.lines().len(), 1);
}

#[test]
fn stop_gives_the_console_back() {
    let printed = before_start();
    let s = one();
    s.start();
    crate::console_log!("[TeamClaude] while up");
    s.stop();
    crate::console_warn!("after");
    assert_eq!(printed.lines(), ["after"]);
    assert_eq!(s.log(), ["while up"]);
}

// ── tui-frame-window ──

fn two_keys() -> Screen {
    let entries = [apikey("alice@example.com"), apikey("bob@example.com")];
    let mut config = base_config();
    config["accounts"] = json!(entries);
    config["blockedModels"] = json!([]);
    screen_with(manager(&entries), config, |o| o.sx = Some(sx("off", false)))
}

// js: tui-frame-window.test.js:48
#[test]
fn the_settings_screen_keeps_its_footer_on_a_terminal_shorter_than_the_list() {
    let s = two_keys();
    s.ui.borrow_mut().mode = Mode::Settings;
    let fields = s.settings_fields(&s.am.rows());
    for height in [24, 30, 40] {
        for (i, field) in fields.iter().enumerate() {
            s.ui.borrow_mut().set_idx = i;
            let rows = s.lines(100, height);
            assert_eq!(rows.len(), height);
            assert!(rows[0].contains("TeamClaude"));
            let footer = &rows[height - 1];
            assert!(footer.contains("navigate") && footer.contains("Esc back"), "H={height} {}", field.label);
            assert!(
                rows.iter().any(|r| r.contains('▸') && r.contains(field.label)),
                "H={height}: the cursor row \"{}\" scrolled out",
                field.label
            );
        }
    }
}

// js: tui-frame-window.test.js:65
#[test]
fn an_open_prompt_is_visible_at_the_bottom_of_a_short_terminal() {
    let s = two_keys();
    s.ui.borrow_mut().mode = Mode::Settings;
    let at = s.settings_fields(&s.am.rows()).iter().position(|f| f.id == "accountProxy").unwrap();
    s.ui.borrow_mut().set_idx = at;
    s.keys(&["enter", "enter"]);
    s.on_data("socks5h://alice@proxy.example.com:1080");
    let rows = s.lines(100, 24);
    assert!(
        rows[23].starts_with(" Proxy for alice@example.com (URL): socks5h://alice@proxy.example.com:1080█"),
        "{}",
        rows[23]
    );
}

// js: tui-frame-window.test.js:76
#[test]
fn a_body_that_fits_is_drawn_as_before() {
    let s = two_keys();
    s.ui.borrow_mut().mode = Mode::Settings;
    let tall = s.lines(100, 80);
    assert_eq!(tall[2].trim(), "");
    assert!(tall.iter().any(|r| r.contains("Rotation")) && tall.iter().any(|r| r.contains("sx.org proxy")));
    assert!(tall[79].contains("navigate") && tall[79].contains("Esc back"));
}

// ── tui-header-version ──

/// An empty pool with `sessions` sessions, or none.
fn header_screen(sessions: bool, label: &str, update: bool) -> Screen {
    let am = manager(&[]);
    if sessions {
        for id in ["s1", "s2", "s3"] {
            am.begin_session(Some(id), None);
        }
    }
    let label = label.to_string();
    screen_with(am, base_config(), |o| {
        o.version_label = label;
        o.update_available = update;
    })
}

fn header(s: &Screen, width: usize) -> String {
    s.lines(width, 30).remove(0)
}

// js: tui-header-version.test.js:56
#[test]
fn the_header_is_exactly_the_terminal_width() {
    let _clock = frozen();
    for width in [40, 44, 50, 60, 80, 100, 120, 200] {
        for sessions in [false, true] {
            for update in [false, true] {
                for label in ["", "v1.2.3", "1.1.20-pr378"] {
                    let line = header(&header_screen(sessions, label, update), width);
                    let place = format!("W={width} sess={sessions} upd={update} label={label}");
                    assert_eq!(display_width(&line), width, "{place}: {line:?}");
                    assert!(line.ends_with("Port 1 ▲ "), "{place}: {line:?}");
                }
            }
        }
    }
}

// js: tui-header-version.test.js:71
#[test]
fn the_label_is_centred_and_does_not_move_when_sessions_appear() {
    let _clock = frozen();
    let at = |sessions| header(&header_screen(sessions, "v1.2.3", false), 100).find("v1.2.3").unwrap();
    assert!(header(&header_screen(true, "v1.2.3", false), 100).contains("sess"));
    assert_eq!(at(false), (100 - "v1.2.3".len()) / 2);
    assert_eq!(at(true), at(false));
}

fn triangles(line: &str) -> usize {
    line.matches('▲').count()
}

// js: tui-header-version.test.js:77
#[test]
fn the_update_marker_is_a_second_triangle() {
    let on = header(&header_screen(false, "v1.2.3", true), 100);
    assert!(on.contains("v1.2.3 ▲"));
    assert_eq!(triangles(&on), 2);
    let off = header(&header_screen(false, "v1.2.3", false), 100);
    assert!(off.contains("v1.2.3") && !off.contains("v1.2.3 ▲"));
    assert_eq!(triangles(&off), 1);
}

// js: tui-header-version.test.js:87
#[test]
fn a_header_too_narrow_for_the_label_drops_it_whole() {
    let _clock = frozen();
    let narrow = header(&header_screen(true, "1.1.20-pr378", true), 40);
    assert!(!narrow.contains("1.1.20"));
    assert_eq!(triangles(&narrow), 1);
    assert_eq!(narrow, header(&header_screen(true, "", false), 40));
}

// js: tui-header-version.test.js:94
#[test]
fn no_label_is_the_header_without_one() {
    assert_eq!(header(&header_screen(false, "", false), 80), header(&screen(manager(&[])), 80));
}

fn attached(server: Value, label: &str) -> Screen {
    let mut status = json!({
        "currentAccount": "a@example.com", "switchThreshold": 0.98, "routes": [],
        "sessions": {"active": 0, "known": 0, "perAccount": {}},
        "accounts": [{"name": "a@example.com", "type": "oauth", "status": "active", "usage": {}, "quota": {}}],
    });
    if !server.is_null() {
        status["server"] = server;
    }
    let label = label.to_string();
    screen_with(remote(&status), base_config(), |o| {
        o.remote = true;
        o.version_label = label;
    })
}

// js: tui-header-version.test.js:111
#[test]
fn the_attached_screen_names_the_server_build() {
    let server = json!({"version": "1.0.0", "versionLabel": "v9.9.9", "updateAvailable": true});
    let line = header(&attached(server, "ignored-local"), 100);
    assert!(line.contains("v9.9.9 ▲"));
    assert!(!line.contains("ignored-local"));
}

// js: tui-header-version.test.js:120
#[test]
fn a_server_that_only_sends_version_still_gets_a_label() {
    let line = header(&attached(json!({"version": "1.0.0"}), ""), 100);
    assert!(line.contains("1.0.0"));
    assert_eq!(triangles(&line), 1);
}

// js: tui-header-version.test.js:126
#[test]
fn a_server_that_sends_no_version_block_leaves_the_header() {
    let line = header(&attached(Value::Null, ""), 100);
    assert_eq!(display_width(&line), 100);
    assert_eq!(triangles(&line), 1);
}

/// What is left of a frame once colour and the cursor sequences are gone.
pub fn foreign_escapes(frame: &str) -> Vec<char> {
    let rest = plain(frame).replace("\x1b[H", "").replace("\x1b[?25h", "").replace("\x1b[?25l", "");
    rest.chars().filter(|c| matches!(c, '\x1b' | '\x07' | '\u{9b}')).collect()
}

// js: tui-header-version.test.js:132
#[test]
fn a_version_label_off_the_wire_cannot_put_an_escape_in_the_frame() {
    let s = attached(json!({"versionLabel": "v1\x1b[2J\x1b]52;c;aGk=\x07evil"}), "");
    let frame = s.frame(100, 30);
    assert!(foreign_escapes(&frame).is_empty(), "{frame:?}");
    assert!(plain(&frame).contains("v1"));
}

// ── activity-effort ──

fn ended(effort: Option<&str>) -> ActivityInfo {
    ActivityInfo {
        account: Some("a".into()),
        status: Some(200),
        model: Some("claude-opus-5-5".into()),
        effort: effort.map(str::to_string),
        ..request("POST", "/v1/messages")
    }
}

fn model(effort: Option<&str>) -> ActivityInfo {
    ActivityInfo {
        model: Some("claude-opus-5-5".into()),
        effort: effort.map(str::to_string),
        ..ActivityInfo::default()
    }
}

// js: activity-effort.test.js:97
#[tokio::test(flavor = "local")]
async fn a_request_that_sets_no_effort_shows_the_model_alone() {
    let s = one();
    s.on_request_start(1, &request("POST", "/v1/messages"));
    s.on_request_model(1, &model(None));
    assert!(s.lines(160, 30).iter().any(|l| l.contains("POST /v1/messages (claude-opus-5-5) ")));
    s.on_request_end(1, &ended(None));
    assert!(s.log()[0].contains("(claude-opus-5-5) → a"));
}

// js: activity-effort.test.js:108
#[tokio::test(flavor = "local")]
async fn the_effort_suffix_is_grey_on_both_rows() {
    let grey = "\x1b[38;5;244m·xhigh\x1b[0m";
    let s = one();
    s.on_request_start(1, &request("POST", "/v1/messages"));
    s.on_request_model(1, &model(Some("xhigh")));
    assert!(s.frame(160, 30).contains(&format!("claude-opus-5-5\x1b[0m{grey}\x1b[2m)")));
    s.on_request_end(1, &ended(Some("xhigh")));
    assert!(s.log.borrow()[0].msg.contains(&format!("(claude-opus-5-5{grey})")));
}

// js: activity-effort.test.js:118
#[tokio::test(flavor = "local")]
async fn a_hostile_effort_is_drawn_without_its_escapes_and_cut() {
    let effort = format!("x\x1b]52;c;aGVsbG8=\x07high\r\n{}", "z".repeat(200));
    let s = one();
    s.on_request_start(1, &request("POST", "/v1/messages"));
    s.on_request_model(1, &model(Some(&effort)));
    let kept = s.ui.borrow().active[&1].info.effort.clone().unwrap();
    assert!(!kept.contains(['\x1b', '\x07', '\r', '\n']) && kept.len() <= 16, "{kept:?}");
    s.on_request_end(1, &ended(Some(&effort)));
    let line = s.log()[0].clone();
    assert!(!line.contains(['\x1b', '\x07', '\r', '\n']) && !line.contains(&"z".repeat(17)), "{line:?}");
}

// ── activity-log-mode ──

fn mode_of(path: &std::path::Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn logging(path: &std::path::Path) -> Screen {
    let path = path.to_path_buf();
    screen_with(manager(&[oauth("a")]), base_config(), |o| o.activity_log_path = Some(path))
}

// js: activity-log-mode.test.js:25
// js: activity-log-mode.test.js:42
#[test]
fn the_tui_opens_its_activity_log_0600() {
    let dir = crate::support::TempDir::new();
    let path = dir.path().join("tui-activity.log");
    let s = logging(&path);
    s.open_activity_log();
    assert_eq!(mode_of(&path), 0o600);
    s.add_log("[TeamClaude] one\x1b[2J\nline");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with("  oneline\n") || text.ends_with("  one line\n"), "{text:?}");
    assert!(!text.contains('\x1b'));
}

// js: activity-log-mode.test.js:71
#[test]
fn an_existing_log_file_is_not_re_chmoded() {
    let dir = crate::support::TempDir::new();
    let path = dir.path().join("existing.log");
    std::fs::write(&path, "old\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let s = logging(&path);
    s.open_activity_log();
    s.add_log("new");
    assert_eq!(mode_of(&path), 0o644);
    assert!(std::fs::read_to_string(&path).unwrap().starts_with("old\n"));
}
