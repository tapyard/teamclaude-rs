//! `console.log`, `console.error` and `console.warn`.
//!
//! The sample replaces these functions at run time: the TUI sends them to its activity pane, headless mode
//! tees them into `--activity-log`, start-up output is held until the TUI exists. So the three are values here,
//! looked up at each call: `replace` puts new ones in place and returns the old.
//!
//! Lines are written unbuffered and a failed write (a closed pipe, EPIPE) is ignored, as in Node.

use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;

pub type LineFn = Rc<dyn Fn(&str)>;

/// The three functions in force on this thread.
#[derive(Clone)]
pub struct Console {
    pub log: LineFn,
    pub error: LineFn,
    pub warn: LineFn,
}

impl Console {
    /// The real stdout and stderr.
    pub fn standard() -> Self {
        Self {
            log: Rc::new(|line| write_stdout(&format!("{line}\n"))),
            error: Rc::new(|line| write_stderr(&format!("{line}\n"))),
            warn: Rc::new(|line| write_stderr(&format!("{line}\n"))),
        }
    }

    /// All three into one function.
    pub fn all(f: LineFn) -> Self {
        Self { log: f.clone(), error: f.clone(), warn: f }
    }
}

thread_local! {
    static CURRENT: RefCell<Console> = RefCell::new(Console::standard());
}

/// The console in force, to put back later or to write through.
pub fn current() -> Console {
    CURRENT.with_borrow(Clone::clone)
}

/// Install `console` and return the previous one.
pub fn replace(console: Console) -> Console {
    CURRENT.replace(console)
}

pub fn log(line: impl AsRef<str>) {
    let f = CURRENT.with_borrow(|c| c.log.clone());
    f(line.as_ref());
}

pub fn error(line: impl AsRef<str>) {
    let f = CURRENT.with_borrow(|c| c.error.clone());
    f(line.as_ref());
}

pub fn warn(line: impl AsRef<str>) {
    let f = CURRENT.with_borrow(|c| c.warn.clone());
    f(line.as_ref());
}

/// `process.stdout.write(text)`.
pub fn write_stdout(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// `process.stderr.write(text)`.
pub fn write_stderr(text: &str) {
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

/// Collects what is printed on this thread until dropped.
pub fn capture() -> Capture {
    let lines = Rc::new(RefCell::new(Vec::new()));
    let sink = lines.clone();
    let previous = replace(Console::all(Rc::new(move |line| sink.borrow_mut().push(line.to_string()))));
    Capture { lines, previous: Some(previous) }
}

pub struct Capture {
    lines: Rc<RefCell<Vec<String>>>,
    previous: Option<Console>,
}

impl Capture {
    pub fn lines(&self) -> Vec<String> {
        self.lines.borrow().clone()
    }

    pub fn text(&self) -> String {
        self.lines.borrow().join("\n")
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            replace(previous);
        }
    }
}

/// `console.log` with a format string.
#[macro_export]
macro_rules! console_log {
    ($($arg:tt)*) => { $crate::console::log(format!($($arg)*)) };
}

/// `console.error` with a format string.
#[macro_export]
macro_rules! console_error {
    ($($arg:tt)*) => { $crate::console::error(format!($($arg)*)) };
}

/// `console.warn` with a format string.
#[macro_export]
macro_rules! console_warn {
    ($($arg:tt)*) => { $crate::console::warn(format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_function_is_used_by_later_calls_and_can_call_the_old_one() {
        let captured = capture();
        let original = current();
        let teed = Rc::new(RefCell::new(Vec::new()));
        let sink = teed.clone();
        let inner = original.log.clone();
        // Only `log` is replaced, the way the headless activity log tees it.
        let previous = replace(Console {
            log: Rc::new(move |line| {
                inner(line);
                sink.borrow_mut().push(line.to_string());
            }),
            ..original
        });
        console_log!("a {}", 1);
        console_error!("b");
        replace(previous);
        console_warn!("c");
        assert_eq!(captured.lines(), ["a 1", "b", "c"]);
        assert_eq!(*teed.borrow(), ["a 1"]);
    }

    #[test]
    fn a_sink_may_print_itself() {
        let captured = capture();
        let previous = current();
        replace(Console { error: Rc::new(|line| log(format!("re: {line}"))), ..previous });
        error("x");
        assert_eq!(captured.lines(), ["re: x"]);
    }
}
