//! Signing in from a terminal that may not be on the machine with the browser (`src/login-flow.js`).
//!
//! Both sign-ins end with the browser sent back to a loopback listener with a code, which works only where the browser
//! runs on the listener's machine. Over SSH it does not, so a login can also be finished by pasting what the browser
//! was left with, and the two ways race.

use std::cell::{Cell, RefCell};
use std::io;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::process::Stdio;
use std::rc::Rc;
use std::task::{Context, Poll, ready};

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::net::unix::pipe;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::abort::AbortSignal;
use crate::brand::env_var_in;
use crate::clock::{self, Timer};
use crate::console::LineFn;
use crate::error::{Error, Result};
use crate::js;
use crate::safe_text::sanitize_text;
use crate::transport::parse_url;
use crate::{console, console_error, env};

/// How long a CLI login waits for the browser or a paste.
pub const LOGIN_TIMEOUT_MS: f64 = 120_000.0;

/// The same for the TUI's login panel, whose usual case is the slow one: a link opened on another device and a code
/// carried back by hand.
pub const PANEL_LOGIN_TIMEOUT_MS: f64 = 5.0 * 60_000.0;

/// A pasted answer: `true` when it settled the login, `false` when there was nothing to use, an error with a message
/// for the person when the paste cannot be used.
pub type SubmitFn = Rc<dyn Fn(&str) -> Result<bool>>;

/// Which subscription a sign-in is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginProvider {
    Claude,
    Codex,
}

/// What a started sign-in needs from whoever shows it to a person: the TUI's login panel.
#[derive(Clone)]
pub struct LoginPrompt {
    pub provider: LoginProvider,
    /// The link to show and copy; it works from any device.
    pub url: String,
    /// The terminal looks remote, so no browser was opened here.
    pub remote: bool,
    /// A loopback listener waits for the browser to come back by itself.
    pub listening: bool,
    /// Why that listener is not running, when it matters.
    pub note: Option<String>,
    pub submit: SubmitFn,
}

/// `process.platform` of the program.
pub fn platform() -> &'static str {
    if cfg!(target_os = "macos") { "darwin" } else { "linux" }
}

/// Whether this terminal looks like it is not where the user's browser is.
pub fn is_remote_session() -> bool {
    is_remote_session_in(&env::var, platform())
}

/// `is_remote_session` over another environment: an SSH session, or a Linux box without a display server.
/// `TEAMCLAUDE_REMOTE` settles it (`1` or `0`) where the environment is an older one, as inside tmux. Nothing rests on
/// the answer alone: it decides whether a browser is worth opening, and a paste is taken either way.
pub fn is_remote_session_in(get: &dyn Fn(&str) -> Option<String>, platform: &str) -> bool {
    match env_var_in("REMOTE", get).as_deref() {
        Some("1") => return true,
        Some("0") => return false,
        _ => {}
    }
    let set = |name: &str| get(name).is_some_and(|v| !v.is_empty());
    set("SSH_CONNECTION") || set("SSH_TTY") || (platform == "linux" && !set("DISPLAY") && !set("WAYLAND_DISPLAY"))
}

/// Open `url` in the default browser without waiting for it. Every caller also shows the URL, so a failure costs one
/// line. The opener is detached and has no terminal: one that falls back to a text browser cannot take it.
pub fn open_browser(url: &str) {
    let opener = if platform() == "darwin" { "open" } else { "xdg-open" };
    let report = move |why: &str| {
        console_error!("Could not open a browser ({opener}): {why}. Open the link by hand instead.");
    };
    // The callback.net link is that server's text. Written out again by the parser it holds nothing but a URL.
    let href = match parse_url(url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url.to_string(),
        Ok(url) => return report(&format!("refusing a {}: link", url.scheme())),
        Err(err) => return report(&err.message),
    };
    let child = tokio::process::Command::new(opener)
        .arg(href)
        .env_clear()
        .envs(env::all())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    match child {
        Err(err) => report(&format!("spawn {opener} {}", crate::error::errno_code(&err))),
        Ok(mut child) => {
            tokio::task::spawn_local(async move {
                if let Ok(status) = child.wait().await
                    && let Some(code) = status.code().filter(|code| *code != 0)
                {
                    report(&format!("exit code {code}"));
                }
            });
        }
    }
}

// ── The race ─────────────────────────────────────────────────

/// How a paste is read: `None` when nothing was pasted, an error when it cannot be used.
pub type ParseFn<T> = Box<dyn Fn(&str) -> Result<Option<T>>>;

/// The two ways a code comes back.
pub struct RaceOptions<T> {
    /// The browser's redirect; `None` when nothing is listening.
    pub listener: Option<LocalBoxFuture<'static, Result<T>>>,
    pub parse: ParseFn<T>,
    pub signal: Option<AbortSignal>,
    /// 0 waits for ever.
    pub timeout_ms: f64,
    /// Runs once, when the race is over: it closes the listener.
    pub on_settle: Box<dyn FnOnce()>,
}

struct RaceState<T> {
    parse: ParseFn<T>,
    signal: Option<AbortSignal>,
    on_settle: RefCell<Option<Box<dyn FnOnce()>>>,
    outcome: RefCell<Option<Result<T>>>,
    settled: Notify,
    timer: RefCell<Option<Timer>>,
    waiting: RefCell<Vec<AbortHandle>>,
}

impl<T> RaceState<T> {
    fn done(&self) -> bool {
        self.outcome.borrow().is_some()
    }

    fn finish(&self, outcome: Result<T>) {
        if self.done() {
            return;
        }
        self.outcome.replace(Some(outcome));
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.clear();
        }
        let on_settle = self.on_settle.borrow_mut().take();
        if let Some(on_settle) = on_settle {
            on_settle();
        }
        self.settled.notify_waiters();
        // Last: this may run inside one of them.
        self.waiting.borrow_mut().drain(..).for_each(|task| task.abort());
    }
}

/// The race between the loopback listener and a paste. The first usable value wins. A paste that cannot be used is an
/// error of `submit` and leaves the race running, so that it costs a retry and not the sign-in.
pub struct CodeRace<T>(Rc<RaceState<T>>);

impl<T> Clone for CodeRace<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Clone + 'static> CodeRace<T> {
    pub fn new(options: RaceOptions<T>) -> Self {
        let state = Rc::new(RaceState {
            parse: options.parse,
            signal: options.signal.clone(),
            on_settle: RefCell::new(Some(options.on_settle)),
            outcome: RefCell::new(None),
            settled: Notify::new(),
            timer: RefCell::new(None),
            waiting: RefCell::default(),
        });
        let race = Self(state);
        if race.cancelled() {
            return race;
        }
        let ms = options.timeout_ms;
        if ms > 0.0 && ms.is_finite() {
            let state = race.0.clone();
            let timer = clock::set_timeout(ms, move || {
                state.finish(Err(Error::new(format!("Login timed out after {}", format_minutes(ms)))));
            });
            race.0.timer.replace(Some(timer));
        }
        let mut waiting = Vec::new();
        if let Some(listener) = options.listener {
            let state = race.0.clone();
            waiting.push(tokio::task::spawn_local(async move { state.finish(listener.await) }).abort_handle());
        }
        if let Some(signal) = options.signal {
            let race = race.clone();
            let cancel = async move {
                signal.wait().await;
                race.cancelled();
            };
            waiting.push(tokio::task::spawn_local(cancel).abort_handle());
        }
        race.0.waiting.replace(waiting);
        race
    }

    /// End the race when its signal has been aborted. Asked here too, and not only by the task that waits for the
    /// signal, so that nothing is taken after an abort.
    fn cancelled(&self) -> bool {
        let reason = self.0.signal.as_ref().and_then(AbortSignal::reason);
        let aborted = reason.is_some();
        if let Some(reason) = reason {
            self.0.finish(Err(cancel_reason(reason)));
        }
        aborted
    }

    /// Hand in a paste.
    pub fn submit(&self, text: &str) -> Result<bool> {
        if self.0.done() || self.cancelled() {
            return Ok(false);
        }
        let Some(value) = (self.0.parse)(text)? else { return Ok(false) };
        self.0.finish(Ok(value));
        Ok(true)
    }

    /// The code, or why there is none.
    pub async fn result(&self) -> Result<T> {
        loop {
            let settled = self.0.settled.notified();
            if let Some(outcome) = self.0.outcome.borrow().clone() {
                return outcome;
            }
            settled.await;
        }
    }

    /// `submit` and `settled` for whoever takes the paste.
    pub fn handles(&self) -> (SubmitFn, Shared<LocalBoxFuture<'static, ()>>) {
        let (submit, settled) = (self.clone(), self.clone());
        (Rc::new(move |text| submit.submit(text)), async move { drop(settled.result().await) }.boxed_local().shared())
    }
}

/// An explicit reason is the message; a bare `abort()` is a cancel, and keeps the name by which a caller tells the
/// operator's own Esc from a failure.
fn cancel_reason(reason: Error) -> Error {
    if reason.name == "AbortError" { Error::new("Login cancelled").with_name("AbortError") } else { reason }
}

fn format_minutes(ms: f64) -> String {
    let minutes = ms / 60_000.0;
    if minutes < 1.0 {
        return format!("{} seconds", js::round(ms / 1000.0));
    }
    let count = if js::is_integer(minutes) { js::to_string(minutes) } else { js::to_fixed(minutes, 1) };
    format!("{count} minute{}", if minutes == 1.0 { "" } else { "s" })
}

// ── The terminal ─────────────────────────────────────────────

/// What a prompt reads its lines from.
pub struct PasteInput {
    pub reader: Box<dyn AsyncRead + Unpin>,
    /// Whether a person sits at it.
    pub is_tty: bool,
}

impl PasteInput {
    /// The program's own stdin.
    pub fn stdin() -> Self {
        let stdin = rustix::stdio::stdin();
        Self { reader: Box::new(Stdin::new()), is_tty: rustix::termios::isatty(stdin) }
    }
}

/// Stdin, read only when there is something to read. A blocking read in a thread, as `tokio::io::stdin` has it, cannot
/// be taken back: after the browser has won it would swallow the line meant for the next prompt.
struct Stdin {
    /// `None` when there is no stdin at all, which reads as its end.
    fd: Option<OwnedFd>,
    /// Only tells when `fd` has something, and never reads: the type is for pipes, its readiness is that of any
    /// descriptor.
    watched: Option<pipe::Receiver>,
}

impl Stdin {
    fn new() -> Self {
        Self { fd: rustix::io::dup(rustix::stdio::stdin()).ok(), watched: None }
    }
}

impl AsyncRead for Stdin {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let Some(fd) = &this.fd else { return Poll::Ready(Ok(())) };
        if this.watched.is_none() {
            // A plain file cannot be watched, and is always ready.
            this.watched = rustix::io::dup(fd).ok().and_then(|copy| pipe::Receiver::from_owned_fd_unchecked(copy).ok());
        }
        if let Some(watched) = &this.watched {
            ready!(watched.poll_read_ready(cx))?;
        }
        // The descriptor blocks, so nothing tells whether more is waiting. A new watch asks from the beginning, where
        // this one would only hear of what arrives later.
        this.watched = None;
        let read = rustix::io::read(fd, buf.initialize_unfilled())?;
        buf.advance(read);
        Poll::Ready(Ok(()))
    }
}

/// Lines of an input: without their ends, a last one without an end included.
pub struct Lines {
    reader: Box<dyn AsyncRead + Unpin>,
    buffered: Vec<u8>,
    ended: bool,
}

impl Lines {
    pub fn new(reader: Box<dyn AsyncRead + Unpin>) -> Self {
        Self { reader, buffered: Vec::new(), ended: false }
    }

    /// The next line, `None` at the end of the input. What was read of a line is kept when the future is dropped.
    pub async fn next(&mut self) -> Option<String> {
        loop {
            if let Some(end) = self.buffered.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffered.drain(..=end).collect();
                return Some(text_of(&line));
            }
            if self.ended {
                let rest = std::mem::take(&mut self.buffered);
                return (!rest.is_empty()).then(|| text_of(&rest));
            }
            if !matches!(self.reader.read_buf(&mut self.buffered).await, Ok(n) if n > 0) {
                self.ended = true;
            }
        }
    }
}

fn text_of(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    text.strip_suffix('\r').unwrap_or(text).to_string()
}

/// How a terminal prompt works.
pub struct PastePrompt {
    pub submit: SubmitFn,
    /// The race is over: the prompt closes.
    pub settled: Shared<LocalBoxFuture<'static, ()>>,
    pub prompt: String,
    /// Ctrl-C, or the end of the input. The caller cancels: nobody can paste any more.
    pub on_end: Box<dyn FnOnce()>,
    pub input: PasteInput,
    /// Where the prompt goes; stderr when `None`.
    pub output: Option<LineFn>,
}

/// Ask for a paste until one is taken or the race ends another way. A paste that cannot be used is reported and asked
/// for again. Runs by itself.
pub fn paste_from_terminal(options: PastePrompt) {
    let PastePrompt { submit, settled, prompt, on_end, input, output } = options;
    let output = output.unwrap_or_else(|| Rc::new(console::write_stderr));
    let interactive = input.is_tty;
    tokio::task::spawn_local(async move {
        let taken = Cell::new(false);
        let asking = async {
            let mut lines = Lines::new(input.reader);
            loop {
                output(&prompt);
                let Some(line) = lines.next().await else { return };
                match submit(&line) {
                    Ok(true) => return taken.set(true),
                    Ok(false) => {}
                    // The reason can quote what the provider put in the redirect.
                    Err(err) => output(&format!("{}\n", sanitize_text(&err.message))),
                }
            }
        };
        let interrupted = async {
            if !interactive || tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            () = settled => taken.set(true),
            () = asking => {}
            () = interrupted => output("\n"),
        }
        if !taken.get() {
            on_end();
        }
        // From the first `ctrl_c` on the signal no longer ends the process by itself, and the prompt is over.
        if interactive && tokio::signal::ctrl_c().await.is_ok() {
            std::process::exit(130);
        }
    });
}

#[cfg(test)]
mod tests;
