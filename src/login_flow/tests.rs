use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

use super::*;
use crate::abort::AbortController;
use crate::support::{TempDir, eventually, pass_time, within};

fn remote(vars: &[(&str, &str)], platform: &str) -> bool {
    let get = |name: &str| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_string());
    is_remote_session_in(&get, platform)
}

// js: login-flow.test.js:11
// js: login-flow.test.js:16
// js: login-flow.test.js:22
// js: login-flow.test.js:31
#[test]
fn a_session_is_remote_by_ssh_or_by_having_no_display() {
    const SSH: (&str, &str) = ("SSH_CONNECTION", "10.0.0.2 51000 10.0.0.1 22");
    for (vars, platform, expected) in [
        (vec![SSH], "darwin", true),
        (vec![("SSH_TTY", "/dev/pts/3"), ("DISPLAY", ":0")], "linux", true),
        (vec![], "linux", true),
        (vec![("DISPLAY", ":0")], "linux", false),
        (vec![("WAYLAND_DISPLAY", "wayland-0")], "linux", false),
        (vec![("TEAMCLAUDE_REMOTE", "1")], "darwin", true),
        (vec![("TEAMROUTER_REMOTE", "0"), SSH], "linux", false),
        // Anything else leaves it to the environment.
        (vec![("TEAMCLAUDE_REMOTE", ""), ("SSH_TTY", "/dev/pts/3")], "darwin", true),
        (vec![("TEAMCLAUDE_REMOTE", "yes")], "darwin", false),
        (vec![], "darwin", false),
        (vec![], "win32", false),
    ] {
        assert_eq!(remote(&vars, platform), expected, "{vars:?} {platform}");
    }
}

// ── The race ─────────────────────────────────────────────────

type Code = (String, &'static str);

fn code(text: &str, via: &'static str) -> Code {
    (text.into(), via)
}

fn parse_code(text: &str) -> Result<Option<Code>> {
    match text.trim() {
        "" => Ok(None),
        "bad" => Err(Error::new("not a code")),
        text => Ok(Some(code(text, "paste"))),
    }
}

/// A race whose listener the test settles, and how often it was closed.
struct Fixture {
    race: CodeRace<Code>,
    listener: oneshot::Sender<Result<Code>>,
    closed: Rc<Cell<u32>>,
}

fn fixture(listening: bool, signal: Option<AbortSignal>, timeout_ms: f64) -> Fixture {
    let (listener, answer) = oneshot::channel();
    let closed = Rc::new(Cell::new(0));
    let count = closed.clone();
    let waiting: LocalBoxFuture<'static, Result<Code>> =
        Box::pin(async { answer.await.unwrap_or(Err(Error::new("no listener"))) });
    let race = CodeRace::new(RaceOptions {
        listener: listening.then_some(waiting),
        parse: Box::new(parse_code),
        signal,
        timeout_ms,
        on_settle: Box::new(move || count.set(count.get() + 1)),
    });
    Fixture { race, listener, closed }
}

async fn result(race: &CodeRace<Code>) -> Result<Code> {
    within("the race", race.result()).await
}

// js: login-flow.test.js:50
#[tokio::test(flavor = "local")]
async fn a_paste_wins_and_closes_the_listener_once() {
    let f = fixture(true, None, 0.0);
    assert!(f.race.submit("abc").unwrap());
    assert_eq!(result(&f.race).await.unwrap(), code("abc", "paste"));
    assert_eq!(f.closed.get(), 1);
    let _ = f.listener.send(Ok(code("late", "listener")));
    within("the race", f.race.handles().1).await;
    assert!(!f.race.submit("again").unwrap());
    assert_eq!(result(&f.race).await.unwrap(), code("abc", "paste"));
    assert_eq!(f.closed.get(), 1);
}

// js: login-flow.test.js:64
// js: login-flow.test.js:109
#[tokio::test(flavor = "local")]
async fn the_listener_decides_when_it_is_first() {
    let f = fixture(true, None, 0.0);
    f.listener.send(Ok(code("abc", "listener"))).unwrap();
    assert_eq!(result(&f.race).await.unwrap(), code("abc", "listener"));
    assert!(!f.race.submit("xyz").unwrap());
    assert_eq!(f.closed.get(), 1);

    let f = fixture(true, None, 0.0);
    f.listener.send(Err(Error::new("OAuth error: access_denied"))).unwrap();
    assert_eq!(result(&f.race).await.unwrap_err().message, "OAuth error: access_denied");
}

// js: login-flow.test.js:74
#[tokio::test(flavor = "local")]
async fn an_unusable_paste_leaves_the_race_running() {
    let f = fixture(false, None, 0.0);
    assert_eq!(f.race.submit("bad").unwrap_err().message, "not a code");
    assert!(!f.race.submit("   ").unwrap());
    assert!(f.race.submit("good").unwrap());
    assert_eq!(result(&f.race).await.unwrap(), code("good", "paste"));
}

// js: login-flow.test.js:82
// js: login-flow.test.js:93
// js: login-flow.test.js:100
#[tokio::test(flavor = "local")]
async fn an_abort_ends_the_race() {
    let controller = AbortController::new();
    let f = fixture(true, Some(controller.signal()), 0.0);
    controller.abort();
    assert!(!f.race.submit("abc").unwrap(), "nothing is taken after the abort");
    let err = result(&f.race).await.unwrap_err();
    assert_eq!((err.name.as_ref(), err.message.as_str()), ("AbortError", "Login cancelled"));
    assert_eq!(f.closed.get(), 1);

    let controller = AbortController::new();
    let f = fixture(false, Some(controller.signal()), 0.0);
    controller.abort_with(Error::new("No authorization code provided"));
    assert_eq!(result(&f.race).await.unwrap_err().message, "No authorization code provided");

    let f = fixture(false, Some(AbortSignal::already_aborted()), 0.0);
    assert_eq!(f.closed.get(), 1);
    assert_eq!(result(&f.race).await.unwrap_err().name, "AbortError");
}

#[tokio::test(flavor = "local")]
async fn the_race_times_out_with_its_own_length() {
    for (ms, text) in
        [(LOGIN_TIMEOUT_MS, "2 minutes"), (60_000.0, "1 minute"), (90_000.0, "1.5 minutes"), (29_500.0, "30 seconds")]
    {
        let f = fixture(true, None, ms);
        pass_time(ms - 10.0).await;
        assert_eq!(f.closed.get(), 0);
        pass_time(20.0).await;
        assert_eq!(result(&f.race).await.unwrap_err().message, format!("Login timed out after {text}"));
        assert_eq!(f.closed.get(), 1);
    }
}

// ── The prompt ───────────────────────────────────────────────

struct Prompt {
    input: tokio::io::DuplexStream,
    said: Rc<RefCell<String>>,
    ended: Rc<Cell<u32>>,
}

fn prompt(race: &CodeRace<Code>, text: &str, on_end: impl FnOnce() + 'static) -> Prompt {
    let (input, reader) = tokio::io::duplex(1024);
    let said = Rc::new(RefCell::new(String::new()));
    let ended = Rc::new(Cell::new(0));
    let (sink, count) = (said.clone(), ended.clone());
    let (submit, settled) = race.handles();
    paste_from_terminal(PastePrompt {
        submit,
        settled,
        prompt: text.into(),
        on_end: Box::new(move || {
            count.set(count.get() + 1);
            on_end();
        }),
        input: PasteInput { reader: Box::new(reader), is_tty: false },
        output: Some(Rc::new(move |text| sink.borrow_mut().push_str(text))),
    });
    Prompt { input, said, ended }
}

// js: login-flow.test.js:116
#[tokio::test(flavor = "local")]
async fn a_refused_paste_is_reported_and_asked_for_again() {
    let f = fixture(false, None, 0.0);
    let mut p = prompt(&f.race, "code: ", || {});
    p.input.write_all(b"bad\n\r\ngood\n").await.unwrap();
    assert_eq!(result(&f.race).await.unwrap(), code("good", "paste"));
    assert_eq!(*p.said.borrow(), "code: not a code\ncode: code: ");
    drop(p.input);
    tokio::task::yield_now().await;
    assert_eq!(p.ended.get(), 0, "a taken paste is not the end of the input");
}

// js: login-flow.test.js:133
#[tokio::test(flavor = "local")]
async fn the_end_of_the_input_is_handed_to_the_caller() {
    let controller = AbortController::new();
    let f = fixture(false, Some(controller.signal()), 0.0);
    let p = prompt(&f.race, "", move || controller.abort());
    drop(p.input);
    assert_eq!(result(&f.race).await.unwrap_err().name, "AbortError");
    // A last line without an end is still an answer.
    let f = fixture(false, None, 0.0);
    let mut p = prompt(&f.race, "", || {});
    p.input.write_all(b"good").await.unwrap();
    drop(p.input);
    assert_eq!(result(&f.race).await.unwrap(), code("good", "paste"));
}

// js: login-flow.test.js:142
#[tokio::test(flavor = "local")]
async fn the_prompt_closes_when_the_browser_wins() {
    let f = fixture(true, None, 0.0);
    let mut p = prompt(&f.race, "", || {});
    f.listener.send(Ok(code("abc", "listener"))).unwrap();
    assert_eq!(result(&f.race).await.unwrap(), code("abc", "listener"));
    // The prompt gives up its input, so a line typed now reaches nobody.
    within("the prompt to close", async { while p.input.write_all(b"late\n").await.is_ok() {} }).await;
    assert_eq!(p.ended.get(), 0);
    assert_eq!(result(&f.race).await.unwrap(), code("abc", "listener"));
}

// ── The browser ──────────────────────────────────────────────

/// A PATH holding only an `xdg-open` made by the test.
fn opener(dir: &TempDir, script: &str) -> env::Scope {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.write("bin/xdg-open", format!("#!/bin/sh\n{script}\n"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::support::runnable(&path);
    env::scoped(&[("PATH", Some(&dir.join("bin").to_string_lossy()))])
}

#[tokio::test(flavor = "local")]
async fn the_browser_gets_the_url_as_one_word_and_a_failure_costs_a_line() {
    let dir = TempDir::new();
    let opened = dir.join("opened");
    let printed = crate::console::capture();
    let path = opener(&dir, &format!("echo \"$#:$1\" > '{0}.part'; /bin/mv '{0}.part' '{0}'", opened.display()));
    open_browser("https://x.example/a b?c=\"d\"&e=$(f)");
    eventually("the opener to run", || opened.exists()).await;
    assert_eq!(dir.read("opened"), "1:https://x.example/a%20b?c=%22d%22&e=$(f)\n");
    drop(path);

    open_browser("file:///etc/passwd");
    let path = opener(&dir, "exit 3");
    open_browser("https://x.example/");
    eventually("the opener to fail", || printed.lines().len() == 2).await;
    drop(path);
    let _path = env::scoped(&[("PATH", Some("/nonexistent"))]);
    open_browser("https://x.example/");
    let line = |why: &str| format!("Could not open a browser (xdg-open): {why}. Open the link by hand instead.");
    assert_eq!(printed.lines(), [line("refusing a file: link"), line("exit code 3"), line("spawn xdg-open ENOENT")]);
}
