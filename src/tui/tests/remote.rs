//! The cases of `tui-remote` that need the screen; the rest are in `tui_remote/tests.rs`.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::support::{FakeUpstream, Reply, within};
use crate::tui::Mode;
use crate::tui::attach::{Attach, create_attach_session};
use crate::tui_remote::RemoteControl;

fn status_fixture(over: Value) -> Value {
    let reset = now() + HOUR;
    let row = |name: &str, kind: &str, quota: Value| {
        json!({"name": name, "type": kind, "orgName": null, "priority": 0, "disabled": false, "status": "active",
            "sessions": 1, "quota": quota, "usage": {"totalRequests": 5}, "rateLimitedUntil": null,
            "pausedUntil": null})
    };
    let shared = json!({"unified5h": 0.4, "unified5hReset": reset, "unified7d": 0.2, "unified7dReset": reset});
    let mut fable = shared.clone();
    fable["unified7dFable"] = 0.1.into();
    fable["unified7dFableReset"] = reset.into();
    let mut status = json!({
        "server": {"uptimeSeconds": 42, "port": 3456},
        "currentAccount": "bravo",
        "switchThreshold": 0.98,
        "sessions": {"active": 2, "known": 3, "distribute": true, "perAccount": {"0": 1, "1": 1}},
        "routes": [{"name": "fable", "match": ["*fable*"], "bucket": null, "color": null, "autocreated": true,
            "pinned": null, "target": "alpha",
            "accounts": [{"name": "alpha", "eligible": true}, {"name": "bravo", "eligible": true}]}],
        "accounts": [row("alpha", "oauth", fable), row("bravo", "apikey", shared)],
    });
    for (key, value) in over.as_object().into_iter().flatten() {
        status[key] = value.clone();
    }
    status
}

/// What the stand-in control plane was asked, as `METHOD /path` with the body.
type Seen = Rc<RefCell<Vec<(String, String)>>>;

struct Attached {
    attach: Attach,
    term: Rc<FakeTerminal>,
    seen: Seen,
    quits: Rc<std::cell::Cell<usize>>,
    _server: FakeUpstream,
}

impl std::ops::Deref for Attached {
    type Target = Attach;
    fn deref(&self) -> &Attach {
        &self.attach
    }
}

/// A control plane answering `route`, else 404, and an attach session on it.
async fn session_with(route: impl Fn(&str) -> Option<Reply> + 'static) -> Attached {
    let seen: Seen = Rc::default();
    let record = seen.clone();
    let server = FakeUpstream::start(move |req| {
        let asked = format!("{} {}", req.method, req.path);
        record.borrow_mut().push((asked.clone(), String::from_utf8_lossy(&req.body).into_owned()));
        route(&asked)
            .unwrap_or_else(|| Reply::full(404, &[("content-type", "application/json")], r#"{"error":"not found"}"#))
    })
    .await;
    let control = Rc::new(RemoteControl::new(server.port, Some("secret".into())));
    let quits: Rc<std::cell::Cell<usize>> = Rc::default();
    let quit = quits.clone();
    let term = FakeTerminal::new(100, 40);
    let terminal = term.clone();
    let attach = create_attach_session(
        control,
        crate::config::live(json!({"proxy": {"port": server.port}})),
        Rc::new(move || quit.set(quit.get() + 1)),
        None,
        |o| o.terminal = Some(terminal),
    );
    Attached { attach, term, seen, quits, _server: server }
}

/// The usual control plane, with `switch` answering a switch.
fn plane(switch: Option<Value>) -> impl Fn(&str) -> Option<Reply> {
    let status = status_fixture(Value::Null);
    move |asked| match asked {
        "GET /teamclaude/status" => Some(Reply::json(200, &status)),
        "POST /teamclaude/reload" => Some(Reply::json(200, &json!({"ok": true, "added": 0}))),
        "POST /teamclaude/switch" => switch.as_ref().map(|body| Reply::json(200, body)),
        _ => None,
    }
}

async fn standard() -> Attached {
    session_with(plane(Some(json!({"ok": true})))).await
}

impl Attached {
    fn apply(&self, status: &Value) {
        self.am.borrow_mut().apply_status(status);
    }

    fn render_to_string(&self) -> String {
        self.tui.running.set(true);
        self.tui.render(true);
        plain(&self.term.last())
    }

    fn log(&self) -> Vec<String> {
        self.tui.log.borrow().iter().map(|e| e.msg.clone()).collect()
    }

    fn mode(&self) -> Mode {
        self.tui.ui.borrow().mode
    }

    fn keys(&self, keys: &[&str]) {
        for key in keys {
            self.tui.key(key);
        }
    }

    /// Wait for the first activity line.
    async fn logged(&self) -> String {
        within("the screen", async {
            while self.tui.log.borrow().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await;
        self.log()[0].clone()
    }

    fn switched_to(&self) -> Value {
        crate::js::parse(&self.seen.borrow().last().unwrap().1).unwrap()
    }
}

// js: tui-remote.test.js:277
#[tokio::test(flavor = "local")]
async fn a_payload_missing_the_formatted_fields_reads_as_unknown() {
    let s = standard().await;
    s.apply(&json!({"accounts": [{"status": "active"}, {}]}));
    let shown: Vec<(Value, Value)> =
        s.am.borrow().accounts.iter().map(|a| (a["name"].clone(), a["type"].clone())).collect();
    assert_eq!(shown, [(json!("(unnamed)"), json!("?")), (json!("(unnamed)"), json!("?"))]);
    assert!(s.render_to_string().contains("(unnamed)"));
}

// js: tui-remote.test.js:297
#[tokio::test(flavor = "local")]
async fn an_empty_but_genuine_fleet_is_reported_without_dead_keys() {
    let body = json!({"accounts": [], "switchThreshold": 0.98});
    let s = session_with(move |_| Some(Reply::json(200, &body))).await;
    s.session.poll().await;
    assert!(s.am.borrow().connected);
    let out = s.render_to_string();
    assert!(out.contains("server reports no accounts") && !out.contains("[g]"), "{out}");
}

// js: tui-remote.test.js:407
#[tokio::test(flavor = "local")]
async fn a_half_specified_route_does_not_take_the_screen_down() {
    let s = standard().await;
    let routes = json!([
        {"name": "bulk", "match": ["*opus*"], "color": "green", "autocreated": false, "pinned": "alpha",
            "target": "alpha", "accounts": [{"name": "alpha", "eligible": true}]},
        {"name": "broken"},
    ]);
    s.apply(&status_fixture(json!({"routes": routes})));
    {
        let am = s.am.borrow();
        assert_eq!(am.routes[0]["accounts"], json!([{"name": "alpha", "eligible": true}]));
        assert_eq!(am.routes[1]["accounts"], json!([]));
        assert_eq!(am.routes[1]["match"], json!([]));
        assert_eq!(am.preview_route_index("claude-opus-4"), Some(0));
    }
    let out = s.render_to_string();
    assert!(out.contains("alpha") && out.contains("bravo"));
}

// js: tui-remote.test.js:452
#[tokio::test(flavor = "local")]
async fn keys_that_would_need_write_endpoints_are_inert() {
    let s = standard().await;
    s.apply(&status_fixture(Value::Null));
    s.keys(&["g", "d", "p", "a", "r"]);
    settle().await;
    assert_eq!(s.mode(), Mode::Normal);
    assert!(s.log().is_empty());
    assert!(s.seen.borrow().is_empty());
}

// js: tui-remote.test.js:462
#[tokio::test(flavor = "local")]
async fn r_reloads_the_running_server_and_reports_it() {
    let s = standard().await;
    s.keys(&["R"]);
    let line = s.logged().await;
    assert_eq!(s.seen.borrow().iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["POST /teamclaude/reload"]);
    assert_eq!(s.log().len(), 1);
    assert!(line.contains("reload"), "{line}");
}

// js: tui-remote.test.js:471
#[tokio::test(flavor = "local")]
async fn r_reports_a_failed_reload() {
    let s = session_with(|_| None).await;
    s.keys(&["R"]);
    assert!(s.logged().await.contains("failed"));
}

// js: tui-remote.test.js:480
#[tokio::test(flavor = "local")]
async fn s_switches_the_running_server_to_the_selected_account() {
    let s = standard().await;
    s.apply(&status_fixture(Value::Null));
    s.keys(&["s"]);
    assert_eq!(s.mode(), Mode::Select);
    s.keys(&["up", "enter"]);
    let line = s.logged().await;
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.switched_to(), json!({"account": "alpha"}));
    assert!(line.contains("alpha"));
}

/// Press `s`, Enter against a server answering the switch with `reply`, and give the line it logs.
async fn switch_line(reply: Option<Value>) -> (Attached, String) {
    let s = session_with(plane(reply)).await;
    s.apply(&status_fixture(Value::Null));
    s.keys(&["s", "enter"]);
    let line = s.logged().await;
    (s, line)
}

// js: tui-remote.test.js:498
#[tokio::test(flavor = "local")]
async fn switching_to_an_account_that_cannot_serve_says_so() {
    let (_, line) = switch_line(Some(json!({"ok": true, "account": "alpha", "eligible": false}))).await;
    assert!(line.contains("cannot serve requests"), "{line}");
}

// js: tui-remote.test.js:512
#[tokio::test(flavor = "local")]
async fn the_servers_reason_for_ineligibility_is_shown() {
    let reply = json!({"ok": true, "account": "alpha", "eligible": false,
        "reason": "outranked by higher-priority account \"bravo\""});
    let (_, line) = switch_line(Some(reply)).await;
    assert!(line.contains("it is outranked by higher-priority account \"bravo\""), "{line}");
}

// js: tui-remote.test.js:530
#[tokio::test(flavor = "local")]
async fn a_reason_with_control_characters_cannot_corrupt_the_frame() {
    let reason = format!("disabled\x1b[2J\r\n{}", "x".repeat(200));
    let reply = json!({"ok": true, "account": "alpha", "eligible": false, "reason": reason});
    let (_, line) = switch_line(Some(reply)).await;
    assert!(!line.contains(['\x1b', '\r', '\n']), "{line:?}");
    assert!(crate::js::utf16_len(&line) < 120, "{line}");
    assert!(line.contains("disabled"));
}

// js: tui-remote.test.js:552
#[tokio::test(flavor = "local")]
async fn a_switch_reports_the_name_the_server_settled_on() {
    let (_, line) = switch_line(Some(json!({"ok": true, "account": "bravo (Acme)"}))).await;
    assert!(line.contains("Switched to \"bravo (Acme)\""), "{line}");
}

// js: tui-remote.test.js:567
#[tokio::test(flavor = "local")]
async fn a_rejected_switch_is_reported() {
    let (s, line) = switch_line(None).await;
    assert_eq!(s.mode(), Mode::Normal);
    assert!(line.contains("Switch failed"), "{line}");
}

// js: tui-remote.test.js:579
#[tokio::test(flavor = "local")]
async fn a_row_that_vanished_between_polls_reports_that_nothing_happened() {
    let s = standard().await;
    s.apply(&status_fixture(Value::Null));
    s.keys(&["s", "down"]);
    let first = status_fixture(Value::Null)["accounts"][0].clone();
    s.apply(&status_fixture(json!({"accounts": [first]})));
    s.keys(&["enter"]);
    let line = s.logged().await;
    assert_eq!(s.mode(), Mode::Normal);
    assert!(line.contains("no longer listed"), "{line}");
    assert!(s.seen.borrow().is_empty());
}

// js: tui-remote.test.js:593
#[tokio::test(flavor = "local")]
async fn route_pinning_is_not_offered_in_attach_mode() {
    let s = standard().await;
    s.apply(&status_fixture(Value::Null));
    s.keys(&["s", "right", "tab"]);
    assert!(s.tui.ui.borrow().sel_route.is_none());
}

// js: tui-remote.test.js:602
#[tokio::test(flavor = "local")]
async fn switching_with_nothing_marked_current_starts_at_the_first_account() {
    let s = standard().await;
    s.apply(&status_fixture(json!({"currentAccount": "gone"})));
    s.keys(&["s", "enter"]);
    s.logged().await;
    assert_eq!(s.switched_to(), json!({"account": "alpha"}));
}

// js: tui-remote.test.js:611
#[tokio::test(flavor = "local")]
async fn q_leaves_attach_mode_without_touching_the_server() {
    let s = standard().await;
    s.keys(&["q"]);
    assert_eq!(s.quits.get(), 1);
    assert!(s.seen.borrow().is_empty());
}

// js: tui-remote.test.js:629
#[tokio::test(flavor = "local")]
async fn the_screen_draws_accounts_from_a_status_payload_alone() {
    let s = standard().await;
    s.apply(&status_fixture(Value::Null));
    let out = s.render_to_string();
    for part in ["alpha", "bravo", "oauth", "▲", "switch"] {
        assert!(out.contains(part), "{part}\n{out}");
    }
    assert!(!out.contains("settings"));
}

// js: tui-remote.test.js:642
#[tokio::test(flavor = "local")]
async fn a_stale_screen_says_so() {
    let s = standard().await;
    s.apply(&status_fixture(Value::Null));
    s.am.borrow_mut().mark_disconnected(&crate::error::Error::new("ECONNREFUSED"));
    let out = s.render_to_string();
    assert!(out.contains('▼') && !out.contains('▲'), "{out}");
}

// js: tui-remote.test.js:652
#[tokio::test(flavor = "local")]
async fn attach_mode_presents_no_activity_stream() {
    let s = standard().await;
    s.apply(&status_fixture(Value::Null));
    assert!(!s.render_to_string().contains("Activity"));
}

const CLIP: &str = "\x1b]52;c;aGVsbG8=\x07";

fn hostile_status() -> Value {
    status_fixture(json!({
        "currentAccount": format!("alpha{CLIP}"),
        "routes": [{"name": 5, "match": [format!("*fable*{CLIP}"), 7], "bucket": "\x1b[2Jbkt", "color": ["red"],
            "pinned": format!("alpha{CLIP}"), "target": {"x": 1},
            "accounts": [{"name": 9, "eligible": "yes"}, {"name": "bravo\x1b[2J", "eligible": true}]}],
        "accounts": [
            {"name": 5, "type": {"evil": true}, "status": format!("active{CLIP}\r\nforged"), "orgName": "org\x1b[2J",
                "quota": {}},
            {"name": format!("alpha{CLIP}"), "type": "oauth\u{9b}2J", "status": "active",
                "unavailable": format!("disabled{CLIP}"), "quota": {}},
            {"name": "x".repeat(500), "type": "oauth", "status": "active", "quota": {}},
        ],
    }))
}

fn no_controls(value: &Value) {
    let text = value.as_str().unwrap_or("");
    assert!(!text.contains(['\x1b', '\x07', '\u{9b}', '\r', '\n']), "{text:?}");
}

// js: tui-remote.test.js:680
#[tokio::test(flavor = "local")]
async fn a_hostile_status_payload_is_coerced_and_stripped() {
    let s = standard().await;
    s.apply(&hostile_status());
    {
        let am = s.am.borrow();
        let of = |i: usize, key: &str| am.accounts[i][key].as_str().unwrap().to_string();
        assert_eq!(of(0, "name"), "5");
        assert!(of(1, "name").starts_with("alpha"));
        assert_eq!(of(2, "name"), "x".repeat(64));
        assert_eq!(of(0, "type"), "?");
        assert!(of(0, "status").starts_with("active "));
        assert!(of(1, "type").starts_with("oauth"));
        assert_eq!(am.current_index, 1);
        assert_eq!(am.routes[0]["name"], "5");
        assert_eq!(am.routes[0]["match"][1], "7");
        assert_eq!(am.routes[0]["accounts"][0]["name"], "9");
        assert!(am.routes[0]["accounts"].as_array().unwrap().iter().all(|a| a["eligible"] == true));
        for a in &am.accounts {
            for key in ["name", "type", "status", "orgName", "unavailable"] {
                no_controls(&a[key]);
            }
        }
        for r in &am.routes {
            for key in ["name", "bucket", "color", "pinned", "target"] {
                no_controls(&r[key]);
            }
            r["match"].as_array().unwrap().iter().for_each(no_controls);
            r["accounts"].as_array().unwrap().iter().for_each(|a| no_controls(&a["name"]));
        }
    }
    s.tui.running.set(true);
    s.tui.render(true);
    assert!(super::screens::foreign_escapes(&s.term.last()).is_empty(), "{:?}", s.term.last());
}

// js: tui-remote.test.js:715
#[tokio::test(flavor = "local")]
async fn a_poll_delivering_a_hostile_payload_keeps_polling() {
    let body = hostile_status();
    let s = session_with(move |_| Some(Reply::json(200, &body))).await;
    s.session.poll().await;
    assert!(s.am.borrow().connected);
    assert!(s.log().is_empty());
}

// js: tui-remote.test.js:724
#[tokio::test(flavor = "local")]
async fn the_name_a_switch_reply_echoes_is_stripped() {
    let (_, line) = switch_line(Some(json!({"ok": true, "account": format!("alpha{CLIP}\x1b[2J")}))).await;
    assert!(!line.contains(['\x1b', '\x07']) && line.contains("Switched to \"alpha"), "{line:?}");
}

// The signal and quit paths of the whole `attach` command share these pieces.
#[tokio::test(flavor = "local")]
async fn starting_polls_at_once_and_quitting_stops_the_poll() {
    let s = standard().await;
    s.start();
    within("the screen", async {
        while !s.am.borrow().connected {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await;
    s.keys(&["q"]);
    assert!(!s.tui.is_running());
    assert_eq!(s.quits.get(), 1);
    assert_eq!(s.term.raw.borrow().last(), Some(&false));
}
