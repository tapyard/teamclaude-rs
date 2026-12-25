//! Write a fatal error to a file before the process dies (`src/crash-log.js`).
//!
//! The server runs under a full-screen TUI that repaints over a panic message, so what explains a sudden exit
//! has to outlive the process. The sample's two events are panics here: in a spawned task it is logged as
//! `unhandledRejection`, anywhere else as `uncaughtException`, and both end the process. A panic inside a future
//! wrapped in `contained` (a request handler) is logged and left to tear down its own task only. Such a panic can come
//! with every request, for weeks: its stack is written once per place, and from then on it is counted.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, PanicHookInfo, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::safe_text::safe_line;
use crate::{clock, console, console_error, early_log, exit, js};

thread_local! {
    static CONTAINED: Cell<bool> = const { Cell::new(false) };
    /// How often a contained panic came from each place.
    static SEEN: RefCell<HashMap<String, u64>> = RefCell::default();
    /// What the hook has to say of a contained panic. It runs while whatever panicked still holds its borrows, the
    /// TUI's own among them, so this is said once the panic has unwound.
    static UNSAID: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// A future whose panics do not end the process.
pub struct Contained<F>(Pin<Box<F>>);

pub fn contained<F: Future>(future: F) -> Contained<F> {
    Contained(Box::pin(future))
}

/// Whether the running code is inside `contained`: a panic there ends one task, not the program.
pub fn is_contained() -> bool {
    CONTAINED.get()
}

/// Restores the flag when the poll ends, by return or by unwinding.
struct Restore(bool);

impl Drop for Restore {
    fn drop(&mut self) {
        CONTAINED.set(self.0);
    }
}

impl<F: Future> Future for Contained<F> {
    type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let _restore = Restore(CONTAINED.replace(true));
        let polled = catch_unwind(AssertUnwindSafe(|| self.0.as_mut().poll(cx)));
        // Also when the panic went no further than the handler, which answers for it.
        for line in UNSAID.take() {
            console_error!("{line}");
        }
        polled.unwrap_or_else(|panic| resume_unwind(panic))
    }
}

fn message_of<'a>(info: &'a PanicHookInfo<'_>) -> &'a str {
    let payload = info.payload();
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("panic")
}

/// `err.stack`: the message, where it happened, and the frames. A release keeps the names of its functions for this.
fn stack(info: &PanicHookInfo<'_>) -> String {
    let location = info.location().map_or_else(String::new, |l| format!("\n    at {l}"));
    format!("Error: {}{location}\n{}", message_of(info), std::backtrace::Backtrace::force_capture())
}

/// A panic that ends one task: the stack at the first from its place, then a line at the 10th, the 100th and so on.
fn note_contained(path: &Path, info: &PanicHookInfo<'_>) {
    let place = info.location().map_or_else(|| "an unknown place".to_string(), ToString::to_string);
    let times = SEEN.with(|seen| {
        // A panic does not come from inside this, but a second one here would abort.
        let Ok(mut seen) = seen.try_borrow_mut() else { return 1 };
        let times = seen.entry(place.clone()).or_default();
        *times += 1;
        *times
    });
    let now = js::date::iso_string(clock::now_ms());
    let line = if times == 1 {
        let entry = format!("\n=== {now} panic in a request handler ===\n{}\n", stack(info));
        let kept = if append(path, &entry) { format!("the stack is in {}", path.display()) } else { entry };
        format!("[TeamRouter] A request handler failed at {place}: {}; {kept}", safe_line(message_of(info), 300))
    } else if 10_u64.checked_pow(times.ilog10()) == Some(times) {
        append(path, &format!("\n=== {now} panic in a request handler, {times} times by now ===\n    at {place}\n"));
        format!("[TeamRouter] The failure of request handlers at {place} has come {times} times by now")
    } else {
        return;
    };
    UNSAID.with(|unsaid| _ = unsaid.try_borrow_mut().map(|mut unsaid| unsaid.push(line)));
}

/// Where a fatal error goes besides the file, and how the process ends.
pub struct CrashOptions {
    pub exit: fn(i32),
    pub log: fn(&str),
}

impl Default for CrashOptions {
    fn default() -> Self {
        Self { exit: exit::after_crash, log: console::write_stderr }
    }
}

/// Append one entry; whether it is there. 0600: a stack can carry request context. A write failure must not mask the
/// crash itself.
fn append(path: &Path, entry: &str) -> bool {
    let file = OpenOptions::new().append(true).create(true).mode(0o600).open(path);
    file.and_then(|mut f| f.write_all(entry.as_bytes())).is_ok()
}

/// An error nobody handled, of which the caller ends the process: into the file and to stderr.
pub fn report(path: &Path, kind: &str, stack: &str) {
    let entry = format!("\n=== {} {kind} ===\n{stack}\n", js::date::iso_string(clock::now_ms()));
    append(path, &entry);
    console::write_stderr(&entry);
}

/// Install the panic hook for the whole process.
pub fn install_crash_handlers_with(path: PathBuf, options: CrashOptions) {
    std::panic::set_hook(Box::new(move |info| {
        if CONTAINED.get() {
            return note_contained(&path, info);
        }
        let kind = if tokio::task::try_id().is_some() { "unhandledRejection" } else { "uncaughtException" };
        let now = js::date::iso_string(clock::now_ms());
        let entry = format!("\n=== {now} {kind} ===\n{}\n", stack(info));
        append(&path, &entry);
        (options.log)(&entry);
        early_log::flush_held();
        (options.exit)(1);
    }));
}

pub fn install_crash_handlers(path: impl Into<PathBuf>) {
    install_crash_handlers_with(path.into(), CrashOptions::default());
}

#[cfg(test)]
mod tests;
