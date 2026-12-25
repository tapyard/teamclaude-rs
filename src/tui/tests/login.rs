//! `tui-login` and `tui-login-panel`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures_util::future::FutureExt;
use serde_json::json;
use tokio::sync::oneshot;

use super::*;
use crate::account_manager::AccountStatus;
use crate::error::{Error, Result};
use crate::login_flow::{LoginPrompt, LoginProvider};
use crate::osc::clipboard_sequence;
use crate::tui::text::display_width;
use crate::tui::{LoginAccount, LoginOutcome, Mode, SelAction};

fn mode(s: &Screen) -> Mode {
    s.ui.borrow().mode
}

fn outcome(name: &str) -> Result<Option<LoginOutcome>> {
    Ok(Some(LoginOutcome { name: name.into(), action: "updated".into() }))
}

/// A login that answers at once, counting its calls.
fn answering(
    calls: Rc<RefCell<Vec<String>>>,
    answer: impl Fn() -> Result<Option<LoginOutcome>> + 'static,
) -> LoginAccount {
    Rc::new(move |account, _| {
        calls.borrow_mut().push(account.name());
        let result = answer();
        async move { result }.boxed_local()
    })
}

/// ok, dead (in error) and an API key.
fn three(login: Option<LoginAccount>, remote: bool) -> Screen {
    let am = manager(&[oauth("ok@example.com"), oauth("dead@example.com"), apikey("key")]);
    am.account(1).unwrap().update(|a| a.status = AccountStatus::Error);
    screen_with(am, base_config(), |o| {
        o.login_account = login;
        o.remote = remote;
    })
}

fn footer(s: &Screen) -> String {
    s.lines(100, 40).pop().unwrap()
}

fn any_login() -> LoginAccount {
    answering(Rc::default(), || Ok(None))
}

// js: tui-login.test.js:34
#[tokio::test(flavor = "local")]
async fn the_footer_offers_the_key_only_where_a_login_can_run() {
    assert!(footer(&three(Some(any_login()), false)).contains("login"));
    assert!(!footer(&three(None, false)).contains("login"));
    assert!(!footer(&three(Some(any_login()), true)).contains("login"));
}

fn selected_name(s: &Screen) -> String {
    let idx = usize::try_from(s.ui.borrow().sel_idx).unwrap();
    s.am.rows()[idx]["name"].as_str().unwrap().to_string()
}

// js: tui-login.test.js:42
#[tokio::test(flavor = "local")]
async fn l_opens_the_picker_on_the_first_account_that_needs_a_sign_in() {
    let s = three(Some(any_login()), false);
    s.key("l");
    assert_eq!(mode(&s), Mode::Select);
    assert_eq!(s.ui.borrow().sel_action, Some(SelAction::Login));
    assert_eq!(selected_name(&s), "dead@example.com");
    assert!(footer(&s).contains("sign in via browser"));
    s.key("esc");
    assert_eq!(mode(&s), Mode::Normal);
}

// js: tui-login.test.js:53
#[tokio::test(flavor = "local")]
async fn l_does_nothing_without_the_callback_or_attached() {
    for s in [three(None, false), three(Some(any_login()), true)] {
        s.key("l");
        assert_eq!(mode(&s), Mode::Normal);
    }
}

// js: tui-login.test.js:62
#[tokio::test(flavor = "local")]
async fn enter_runs_the_login_for_the_picked_account_and_reports_it() {
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    let s = three(Some(answering(seen.clone(), || outcome("dead@example.com"))), false);
    s.keys(&["l", "enter"]);
    assert_eq!(mode(&s), Mode::Login);
    settle().await;
    assert_eq!(*seen.borrow(), ["dead@example.com"]);
    assert!(s.logged("Logged in \"dead@example.com\""));
    assert!(s.ui.borrow().logging_in.is_none());
    assert_eq!(mode(&s), Mode::Normal);
}

// js: tui-login.test.js:75
#[tokio::test(flavor = "local")]
async fn signing_in_as_someone_else_is_said_plainly() {
    let s = three(Some(answering(Rc::default(), || outcome("ok@example.com"))), false);
    s.keys(&["l", "enter"]);
    settle().await;
    assert!(
        s.logged("Signed in as \"ok@example.com\" (updated), not \"dead@example.com\" — that one still needs a login")
    );
    assert!(!s.logged("Logged in \"dead@example.com\""));
}

// js: tui-login.test.js:85
#[tokio::test(flavor = "local")]
async fn a_failed_flow_is_a_log_line_and_the_key_works_again() {
    let calls: Rc<RefCell<Vec<String>>> = Rc::default();
    let failing = answering(calls.clone(), || Err(Error::new("Login timed out after 2 minutes")));
    let s = three(Some(failing), false);
    s.keys(&["l", "enter"]);
    settle().await;
    assert!(s.logged("Login failed for \"dead@example.com\": Login timed out"));
    s.keys(&["l", "enter"]);
    settle().await;
    assert_eq!(calls.borrow().len(), 2);
}

fn prompt(provider: LoginProvider, submit: impl Fn(&str) -> Result<bool> + 'static) -> LoginPrompt {
    LoginPrompt { provider, url: URL.into(), remote: true, listening: false, note: None, submit: Rc::new(submit) }
}

// js: tui-login.test.js:96
#[tokio::test(flavor = "local")]
async fn one_browser_flow_at_a_time() {
    let calls: Rc<Cell<usize>> = Rc::default();
    let release: Rc<RefCell<Option<oneshot::Sender<()>>>> = Rc::default();
    let (count, hold) = (calls.clone(), release.clone());
    let login: LoginAccount = Rc::new(move |_, request| {
        count.set(count.get() + 1);
        (request.on_prompt)(prompt(LoginProvider::Claude, |_| Ok(true)));
        let (sender, released) = oneshot::channel();
        hold.replace(Some(sender));
        async move {
            let _ = released.await;
            outcome("dead@example.com")
        }
        .boxed_local()
    });
    let s = three(Some(login), false);
    s.keys(&["l", "enter"]);
    s.on_data("code#state");
    s.key("enter");
    assert_eq!(mode(&s), Mode::Normal);
    s.keys(&["l", "enter"]);
    assert_eq!(calls.get(), 1);
    assert!(s.logged("Still waiting on the sign-in for \"dead@example.com\""));
    let _ = release.take().unwrap().send(());
    settle().await;
    assert!(s.ui.borrow().logging_in.is_none());
}

// js: tui-login.test.js:122
#[tokio::test(flavor = "local")]
async fn a_long_lived_account_is_not_signed_in_from_here() {
    let calls: Rc<RefCell<Vec<String>>> = Rc::default();
    let am = manager(&[oauth("ok@example.com"), oauth("year")]);
    am.account(1).unwrap().update(|a| {
        a.status = AccountStatus::Error;
        a.long_lived = true;
    });
    let login = answering(calls.clone(), || outcome("year"));
    let s = screen_with(am, base_config(), |o| o.login_account = Some(login));
    s.key("l");
    assert_eq!(selected_name(&s), "year");
    s.key("enter");
    settle().await;
    assert!(calls.borrow().is_empty());
    assert!(s.logged("\"year\" holds a long-lived token"), "{:?}", s.log());
    assert!(s.logged("teamclaude login --long-lived --name \"year\""));
    assert_ne!(mode(&s), Mode::Login);
}

// js: tui-login.test.js:140
#[tokio::test(flavor = "local")]
async fn an_api_key_account_has_nothing_to_sign_in_to() {
    let calls: Rc<RefCell<Vec<String>>> = Rc::default();
    let s = three(Some(answering(calls.clone(), || Ok(None))), false);
    s.key("l");
    s.ui.borrow_mut().sel_idx = 2;
    s.key("enter");
    settle().await;
    assert!(calls.borrow().is_empty());
    assert!(s.logged("not an OAuth account"));
}

// ── tui-login-panel ──

const URL: &str = "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_x&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback&state=s0123456789abcdef0123456789abcdef&code_challenge=c0123456789abcdef0123456789abcdef";

type Submit = Rc<dyn Fn(&str) -> Result<bool>>;

type Settle = oneshot::Sender<Result<Option<LoginOutcome>>>;

/// A flow that hands the panel its prompt at once and settles when told to.
#[derive(Clone, Default)]
struct Flow {
    submits: Rc<RefCell<Vec<String>>>,
    settle: Rc<RefCell<Option<Settle>>>,
    signal: Rc<RefCell<Option<crate::abort::AbortSignal>>>,
}

#[derive(Clone)]
struct Prompted {
    provider: LoginProvider,
    remote: bool,
    listening: bool,
    note: Option<String>,
    submit: Option<Submit>,
}

impl Default for Prompted {
    fn default() -> Self {
        Self { provider: LoginProvider::Codex, remote: true, listening: true, note: None, submit: None }
    }
}

impl Flow {
    fn login(&self, prompted: Prompted) -> LoginAccount {
        let flow = self.clone();
        Rc::new(move |_, request| {
            flow.signal.replace(Some(request.signal.clone()));
            let submits = flow.submits.clone();
            let submit = prompted.submit.clone().unwrap_or_else(|| {
                Rc::new(move |text: &str| {
                    submits.borrow_mut().push(text.into());
                    Ok(true)
                })
            });
            (request.on_prompt)(LoginPrompt {
                provider: prompted.provider,
                url: URL.into(),
                remote: prompted.remote,
                listening: prompted.listening,
                note: prompted.note.clone(),
                submit,
            });
            let (sender, settled) = oneshot::channel();
            flow.settle.replace(Some(sender));
            let signal = request.signal;
            async move {
                tokio::select! {
                    biased;
                    _ = signal.wait() => {
                        let mut err = Error::new("Login cancelled");
                        err.name = "AbortError".into();
                        Err(err)
                    }
                    Ok(result) = settled => result,
                }
            }
            .boxed_local()
        })
    }

    fn end(&self, result: Result<Option<LoginOutcome>>) {
        let _ = self.settle.take().unwrap().send(result);
    }

    fn aborted(&self) -> bool {
        self.signal.borrow().as_ref().unwrap().aborted()
    }

    fn submits(&self) -> Vec<String> {
        self.submits.borrow().clone()
    }
}

/// The one account `l` can sign in.
fn dead(login: LoginAccount, tmux: bool) -> Screen {
    let am = manager(&[oauth("dead@example.com")]);
    am.account(0).unwrap().update(|a| a.status = AccountStatus::Error);
    screen_with(am, base_config(), |o| {
        o.login_account = Some(login);
        o.tmux = tmux;
    })
}

fn flow_screen(prompted: Prompted) -> (Screen, Flow) {
    let flow = Flow::default();
    (dead(flow.login(prompted), false), flow)
}

fn open(s: &Screen) {
    s.keys(&["l", "enter"]);
}

fn opened() -> (Screen, Flow) {
    let (s, flow) = flow_screen(Prompted::default());
    open(&s);
    (s, flow)
}

fn buf(s: &Screen) -> String {
    s.ui.borrow().login.as_ref().unwrap().buf.clone()
}

fn pasting(s: &Screen) -> bool {
    s.ui.borrow().login.as_ref().unwrap().pasting
}

/// What was written beside the frames while `act` ran.
fn controls(s: &Screen, act: impl FnOnce()) -> Vec<String> {
    let before = s.term.written().len();
    act();
    s.term.written().split_off(before).into_iter().filter(|w| !w.starts_with("\x1b[H")).collect()
}

fn osc8() -> regex_lite::Regex {
    regex_lite::Regex::new(r"\x1b\]8;([^;\x1b]*);([^\x1b]+)\x1b\\(.*?)\x1b\]8;;\x1b\\").unwrap()
}

fn without_links(text: &str) -> String {
    osc8().replace_all(text, "$3").into_owned()
}

fn shown(s: &Screen) -> String {
    plain(&without_links(&s.frame(100, 30)))
}

// js: tui-login-panel.test.js:89
#[tokio::test(flavor = "local")]
async fn the_full_url_is_drawn_from_the_left_edge_one_link_across_its_pieces() {
    let (s, _flow) = flow_screen(Prompted::default());
    s.running.set(true);
    open(&s);
    assert_eq!(mode(&s), Mode::Login);
    let painted = s.frame(80, 30);
    assert!(plain(&without_links(&painted)).contains("Open the OpenAI sign-in page:"));
    let pattern = osc8();
    let links: Vec<_> = pattern.captures_iter(&painted).collect();
    assert!(links.len() > 1);
    let id = links[0].get(1).unwrap().as_str();
    assert!(id.starts_with("id=") && links.iter().all(|l| l.get(1).unwrap().as_str() == id));
    assert!(links.iter().all(|l| l.get(2).unwrap().as_str() == URL));
    let spelled: String = links.iter().map(|l| plain(l.get(3).unwrap().as_str())).collect();
    assert_eq!(spelled, URL);
    let body = painted.strip_prefix("\x1b[H").unwrap().strip_suffix("\x1b[?25l").unwrap();
    let rows: Vec<String> = body.split("\r\n").map(|r| plain(&without_links(r))).collect();
    let first = rows.iter().position(|r| r.starts_with(&URL[..20])).unwrap();
    assert!(first > 0);
    let n = URL.len().div_ceil(80);
    assert_eq!(rows[first..first + n].concat().trim_end(), URL);
    for row in body.split("\r\n") {
        assert_eq!(display_width(&without_links(row)), 80);
    }
}

// js: tui-login-panel.test.js:116
#[tokio::test(flavor = "local")]
async fn the_link_goes_to_the_clipboard_on_opening_and_again_on_c() {
    let (s, _flow) = flow_screen(Prompted::default());
    s.running.set(true);
    let written = controls(&s, || open(&s));
    assert!(written.contains(&clipboard_sequence(URL, false)));
    assert!(written.contains(&"\x1b[?2004h".to_string()));
    let again = controls(&s, || s.key("c"));
    assert_eq!(again, [clipboard_sequence(URL, false)]);
    assert!(shown(&s).contains("Sent again"));
}

// js: tui-login-panel.test.js:129
#[tokio::test(flavor = "local")]
async fn inside_tmux_the_clipboard_write_is_wrapped_as_well() {
    let flow = Flow::default();
    let s = dead(flow.login(Prompted::default()), true);
    s.running.set(true);
    let written = controls(&s, || open(&s));
    assert!(written.contains(&clipboard_sequence(URL, true)));
    assert!(written.iter().any(|w| w.contains("\x1bPtmux;")));
}

// js: tui-login-panel.test.js:138
#[tokio::test(flavor = "local")]
async fn c_is_text_once_the_field_has_something() {
    let (s, _flow) = opened();
    s.keys(&["x", "c", "u"]);
    assert_eq!(buf(&s), "xcu");
    s.key("bs");
    assert_eq!(buf(&s), "xc");
}

// js: tui-login-panel.test.js:150
#[tokio::test(flavor = "local")]
async fn a_bracketed_paste_is_text_however_it_is_chunked() {
    let (s, _flow) = opened();
    s.key("z");
    s.on_data("\x1b[200~http://localhost:1455/auth/");
    s.on_data("c");
    s.on_data("allback?code=abc&state=s\r\n\x1b[201~");
    assert_eq!(buf(&s), "http://localhost:1455/auth/callback?code=abc&state=s");
    assert!(!pasting(&s));
    s.on_data("\x1b[200~second\x1b[201~");
    assert_eq!(buf(&s), "second");
}

// js: tui-login-panel.test.js:166
#[tokio::test(flavor = "local")]
async fn a_pasted_chunk_and_typing_both_fill_the_field() {
    let (s, _flow) = opened();
    s.on_data("abc#st\n");
    s.key("x");
    assert_eq!(buf(&s), "abc#stx");
}

// js: tui-login-panel.test.js:175
#[tokio::test(flavor = "local")]
async fn no_control_character_reaches_the_field() {
    let (s, _flow) = opened();
    s.on_data("\x1b[200~ab\u{9b}2Jc\u{200b}d\x07\x1b[201~");
    s.on_data("e\u{9b}f");
    s.on_data("\u{9b}");
    assert_eq!(buf(&s), "ab2Jcdef");
}

// js: tui-login-panel.test.js:186
#[tokio::test(flavor = "local")]
async fn enter_submits_and_a_refused_paste_keeps_the_panel() {
    let submits: Rc<RefCell<Vec<String>>> = Rc::default();
    let record = submits.clone();
    let submit: Submit = Rc::new(move |text| {
        record.borrow_mut().push(text.into());
        if text == "bad" {
            return Err(Error::new("That address is from a different sign-in attempt"));
        }
        Ok(true)
    });
    let (s, flow) = flow_screen(Prompted { submit: Some(submit), ..Prompted::default() });
    open(&s);
    s.key("enter");
    assert!(submits.borrow().is_empty());
    s.on_data("bad");
    s.key("enter");
    assert_eq!(mode(&s), Mode::Login);
    assert_eq!(buf(&s), "");
    let error = s.ui.borrow().login.as_ref().unwrap().error.clone().unwrap();
    assert!(error.contains("different sign-in attempt"));
    s.on_data("http://localhost:1455/auth/callback?code=abc&state=s");
    s.key("enter");
    assert_eq!(mode(&s), Mode::Normal);
    assert_eq!(*submits.borrow(), ["bad", "http://localhost:1455/auth/callback?code=abc&state=s"]);
    flow.end(outcome("dead@example.com"));
    settle().await;
    assert!(s.log().contains(&"Logged in \"dead@example.com\"".to_string()));
}

// js: tui-login-panel.test.js:215
#[tokio::test(flavor = "local")]
async fn esc_cancels_the_flow_and_says_so_in_one_line() {
    let (s, flow) = flow_screen(Prompted::default());
    s.running.set(true);
    open(&s);
    let written = controls(&s, || s.key("esc"));
    assert!(flow.aborted());
    assert_eq!(mode(&s), Mode::Normal);
    assert!(s.ui.borrow().login.is_none());
    assert!(written.contains(&"\x1b[?2004l".to_string()));
    settle().await;
    let lines: Vec<String> = s.log().into_iter().filter(|m| m.contains("cancel") || m.contains("fail")).collect();
    assert_eq!(lines, ["Sign-in cancelled for \"dead@example.com\""]);
    assert!(s.ui.borrow().logging_in.is_none());
}

// js: tui-login-panel.test.js:232
#[tokio::test(flavor = "local")]
async fn a_flow_that_fails_while_the_panel_is_open_closes_it() {
    let (s, flow) = opened();
    flow.end(Err(Error::new("Login timed out after 5 minutes")));
    settle().await;
    assert_eq!(mode(&s), Mode::Normal);
    let expected = "Login failed for \"dead@example.com\": Login timed out after 5 minutes".to_string();
    assert!(s.log().contains(&expected), "{:?}", s.log());
}

// js: tui-login-panel.test.js:242
#[tokio::test(flavor = "local")]
async fn a_prompt_that_arrives_after_esc_is_ignored() {
    type Late = Rc<RefCell<Option<Rc<dyn Fn(LoginPrompt)>>>>;
    let late: Late = Rc::default();
    let keep = late.clone();
    let login: LoginAccount = Rc::new(move |_, request| {
        keep.replace(Some(request.on_prompt));
        std::future::pending().boxed_local()
    });
    let s = dead(login, false);
    s.running.set(true);
    open(&s);
    assert!(s.ui.borrow().login.as_ref().unwrap().prompt.is_none());
    s.key("esc");
    let on_prompt = late.borrow().clone().unwrap();
    let written = controls(&s, || on_prompt(prompt(LoginProvider::Claude, |_| Ok(true))));
    assert!(written.is_empty(), "{written:?}");
    assert_eq!(mode(&s), Mode::Normal);
}

// js: tui-login-panel.test.js:254
#[tokio::test(flavor = "local")]
async fn the_hint_says_what_the_session_can_do() {
    let panel = |prompted: Prompted| {
        let (s, flow) = flow_screen(prompted);
        open(&s);
        let text = shown(&s);
        drop(flow);
        text
    };
    let remote_codex = panel(Prompted::default());
    assert!(remote_codex.contains("clipboard") && remote_codex.contains("ssh -L 1455:localhost:1455"));

    let note = "Port 1455 is in use (a running `codex login` holds it)";
    let busy = panel(Prompted { listening: false, note: Some(note.into()), ..Prompted::default() });
    assert!(busy.contains("Port 1455 is in use"), "{busy}");
    assert!(!busy.contains("ssh -L"));

    let local = panel(Prompted { provider: LoginProvider::Claude, remote: false, ..Prompted::default() });
    for part in ["browser was opened on this machine", "Not at this machine", "paste the code"] {
        assert!(local.contains(part), "{part}\n{local}");
    }
    assert!(!local.contains("ssh -L"));
}

// js: tui-login-panel.test.js:278
#[tokio::test(flavor = "local")]
async fn quitting_cancels_a_waiting_login_and_turns_bracketed_paste_off() {
    let (s, flow) = flow_screen(Prompted::default());
    s.running.set(true);
    open(&s);
    let written = controls(&s, || s.stop());
    assert!(flow.aborted());
    assert!(written.iter().any(|w| w.starts_with("\x1b[?2004l")));
}

const PASTE: &str = "\x1b[200~abc#state\x1b[201~";

// js: tui-login-panel.test.js:308
#[tokio::test(flavor = "local")]
async fn a_paste_split_at_any_byte_then_enter_submits_the_whole_paste() {
    let input = format!("{PASTE}\r");
    for i in 1..input.len() {
        let (s, flow) = opened();
        s.on_data(&input[..i]);
        s.on_data(&input[i..]);
        s.timers.fire();
        assert_eq!(flow.submits(), ["abc#state"], "split at {i}");
        assert_eq!(mode(&s), Mode::Normal, "split at {i}");
        assert!(!flow.aborted(), "split at {i}: a held ESC is not the Esc key");
    }
}

// js: tui-login-panel.test.js:325
#[tokio::test(flavor = "local")]
async fn a_paste_delivered_one_byte_per_read_still_submits_whole() {
    let (s, flow) = opened();
    for c in format!("{PASTE}\r").chars() {
        s.on_data(&c.to_string());
    }
    assert_eq!(flow.submits(), ["abc#state"]);
    assert!(!flow.aborted());
}

// js: tui-login-panel.test.js:335
#[tokio::test(flavor = "local")]
async fn esc_after_the_closing_marker_cancels_split_or_not() {
    for i in 0..PASTE.len() {
        let (s, flow) = opened();
        if i > 0 {
            s.on_data(&PASTE[..i]);
        }
        s.on_data(&PASTE[i..]);
        s.on_data("\x1b");
        assert_eq!(buf(&s), "abc#state", "split at {i}");
        assert!(!flow.aborted());
        s.timers.fire();
        assert!(flow.aborted(), "split at {i}");
        assert_eq!(mode(&s), Mode::Normal);
    }
}

// js: tui-login-panel.test.js:352
#[tokio::test(flavor = "local")]
async fn a_held_esc_followed_by_anything_but_a_marker_is_the_esc_key() {
    let (s, flow) = opened();
    s.on_data("\x1b");
    s.on_data("x");
    assert!(flow.aborted());
    assert_eq!(mode(&s), Mode::Normal);
}

// js: tui-login-panel.test.js:363
#[tokio::test(flavor = "local")]
async fn a_paste_never_closed_gives_the_keyboard_back() {
    let (s, flow) = opened();
    s.on_data("\x1b[200~abc#state");
    s.on_data("\r");
    assert!(flow.submits().is_empty());
    assert!(s.timers.pending().iter().any(|ms| *ms >= 1000.0));
    s.timers.fire();
    assert!(!pasting(&s));
    s.on_data("\r");
    assert_eq!(flow.submits(), ["abc#state"]);
}

// js: tui-login-panel.test.js:378
#[tokio::test(flavor = "local")]
async fn a_closing_marker_with_no_opening_one_keeps_what_came_before() {
    let (s, _flow) = opened();
    s.on_data("abc#state\x1b[201~");
    assert_eq!(buf(&s), "abc#state");
    assert!(!pasting(&s));
}

#[test]
fn a_read_is_decoded_across_a_split_character() {
    let mut held = vec![0xd0];
    assert_eq!(crate::tui::terminal::decode(&mut held), "");
    held.extend([0xb6, b'x', 0xff, 0xe2, 0x96]);
    assert_eq!(crate::tui::terminal::decode(&mut held), "жx\u{FFFD}");
    held.push(0xb8);
    assert_eq!(crate::tui::terminal::decode(&mut held), "▸");
    assert_eq!(json!(held.len()), 0);
}

#[test]
fn tmux_is_told_by_the_environment() {
    for (value, wrapped) in [(Some("/tmp/tmux-1000/default,1,0"), true), (Some(""), false), (None, false)] {
        let _env = crate::env::scoped(&[("TMUX", value)]);
        let options = crate::tui::TuiOptions::new(
            crate::account_manager::AccountManager::new(
                &[],
                serde_json::json!(0.98),
                crate::account_manager::ManagerOptions::default(),
            ),
            crate::config::live(serde_json::json!({})),
            std::rc::Rc::new(|| Box::pin(async { Ok(()) })),
            std::rc::Rc::new(|| Box::pin(async { Ok(serde_json::json!(0)) })),
            std::rc::Rc::new(|| {}),
        );
        assert_eq!(options.tmux, wrapped, "{value:?}");
    }
}
