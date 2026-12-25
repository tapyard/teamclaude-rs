//! Console output from before the TUI exists (`src/early-log.js`).
//!
//! What the server says before the TUI takes the console is held and replayed once it owns it. If the process
//! ends first, the held lines go to stderr, or a start-up error would be lost.
//!
//! Node does that last part on the `exit` event. Here it happens when the capture is dropped, which an early
//! return does; code that calls `std::process::exit` has to call `flush_held` first.

use std::cell::RefCell;
use std::rc::Rc;

use crate::console::{self, Console};

struct Held {
    lines: Vec<String>,
    original: Console,
    stderr: Rc<dyn Fn(&str)>,
}

impl Held {
    fn flush(self) {
        console::replace(self.original);
        for line in &self.lines {
            (self.stderr)(&format!("{line}\n"));
        }
    }
}

type Slot = Rc<RefCell<Option<Held>>>;

thread_local! {
    /// The capture in force, for `flush_held`.
    static ACTIVE: RefCell<Option<Slot>> = const { RefCell::new(None) };
}

/// A console being held.
pub struct EarlyConsole {
    slot: Slot,
}

impl EarlyConsole {
    /// Restore the console and hand over the held lines, oldest first, for the caller to replay.
    pub fn release(&self) -> Vec<String> {
        let Some(held) = self.slot.borrow_mut().take() else { return Vec::new() };
        console::replace(held.original);
        held.lines
    }

    /// The process is ending without a release: restore the console and write the lines to stderr.
    pub fn flush_on_exit(&self) {
        let held = self.slot.borrow_mut().take();
        if let Some(held) = held {
            held.flush();
        }
    }
}

impl Drop for EarlyConsole {
    fn drop(&mut self) {
        self.flush_on_exit();
    }
}

/// `flush_on_exit` of this thread's capture, for a path that leaves the process without unwinding.
pub fn flush_held() {
    let slot = ACTIVE.with_borrow(Clone::clone);
    let held = slot.and_then(|s| s.try_borrow_mut().ok().and_then(|mut s| s.take()));
    if let Some(held) = held {
        held.flush();
    }
}

/// Hold the console of this thread; `stderr` receives the lines if the process ends first.
pub fn capture_early_console_to(stderr: Rc<dyn Fn(&str)>) -> EarlyConsole {
    let slot: Slot = Rc::default();
    let sink = Rc::downgrade(&slot);
    let original = console::replace(Console::all(Rc::new(move |line| {
        if let Some(slot) = sink.upgrade()
            && let Some(held) = slot.borrow_mut().as_mut()
        {
            held.lines.push(line.to_string());
        }
    })));
    *slot.borrow_mut() = Some(Held { lines: Vec::new(), original, stderr });
    ACTIVE.set(Some(slot.clone()));
    EarlyConsole { slot }
}

pub fn capture_early_console() -> EarlyConsole {
    capture_early_console_to(Rc::new(console::write_stderr))
}

#[cfg(test)]
mod tests;
