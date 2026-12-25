//! The terminal under the screen: `process.stdin` and `process.stdout` as `tui.js` uses them.
//!
//! Node puts a TTY stdout in blocking mode, so a paint returns only when the terminal has drained the pty, and the
//! proxy's event loop is hostage to its own display. Here the writes go through a thread: the loop never waits,
//! and `need_drain` says when the terminal is behind. The descriptor itself is left as it was (the shell shares
//! it). On the way out the screen is restored in "blocking" mode, waiting for what was queued before.

use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::rc::{Rc, Weak};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock, PoisonError};
use std::time::Duration;

use rustix::termios::{
    ControlModes, InputModes, LocalModes, OptionalActions, OutputModes, SpecialCodeIndex, Termios, tcgetattr,
    tcgetwinsize, tcsetattr,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::AbortHandle;

/// Called once a write is done, with the error code of a failed one.
pub type WriteDone = Box<dyn FnOnce(Option<String>)>;
/// `stdout.on('error')`, with the code of the failure.
pub type OnError = Rc<dyn Fn(String)>;
/// What receives the input.
pub type OnInput = Rc<dyn Fn(Input)>;

/// What the input side reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// One read, decoded.
    Data(String),
    Resize,
    /// The read side failed, with its code.
    Error(String),
}

pub trait Terminal {
    /// `(columns, rows)`; 80 by 24 where the terminal does not say.
    fn size(&self) -> (usize, usize);
    /// `stdout.write`. An error is a stream that is gone at once; a later failure reaches `done` or the guard.
    fn write(&self, data: &str, done: Option<WriteDone>) -> std::io::Result<()>;
    /// `stdout.writableNeedDrain`.
    fn need_drain(&self) -> bool;
    /// `stdout.once('drain', f)`; `None` removes the listener.
    fn on_drain(&self, listener: Option<Box<dyn FnOnce()>>);
    /// Whether the exit path waits for its writes.
    fn set_blocking(&self, blocking: bool);
    /// `stdout.on('error', f)`; `None` removes it.
    fn on_error(&self, listener: Option<OnError>);
    /// Start or stop delivering input and resizes.
    fn listen(&self, listener: Option<OnInput>);
    /// `stdin.setRawMode(raw)`.
    fn set_raw(&self, raw: bool) -> std::io::Result<()>;
}

/// The pending bytes past which the terminal counts as behind: Node's high-water mark.
const HIGH_WATER: usize = 16 * 1024;
/// How long the exit path waits for a terminal that does not take its output.
const EXIT_WAIT: Duration = Duration::from_secs(5);

/// What the terminal was before raw mode, for `restore` from a panic.
static SAVED: Mutex<Option<Termios>> = Mutex::new(None);

fn saved() -> std::sync::MutexGuard<'static, Option<Termios>> {
    SAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bracketed paste off, cursor shown, the normal screen back.
const RESTORE: &str = "\x1b[?2004l\x1b[?25h\x1b[?1049l";

/// Put the terminal back if it is in raw mode. For a panic, which leaves no event loop to do it.
pub fn restore() {
    let Ok(mut held) = SAVED.try_lock() else { return };
    let Some(mode) = held.take() else { return };
    let mut out = std::io::stdout();
    let _ = out.write_all(RESTORE.as_bytes()).and_then(|()| out.flush());
    let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &mode);
}

/// Restore the terminal on a panic that ends the process, before the message is printed.
fn install_panic_restore() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !crate::crash_log::is_contained() {
                restore();
            }
            previous(info);
        }));
    });
}

/// Writes queued to the writer thread and not yet done.
#[derive(Default)]
struct Queue {
    bytes: usize,
    count: usize,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

struct Writer {
    jobs: mpsc::Sender<String>,
    queue: Shared,
}

/// The write result of each job, in order.
fn spawn_writer(results: UnboundedSender<Option<String>>) -> Writer {
    let (jobs, work) = mpsc::channel::<String>();
    let queue: Shared = Arc::default();
    let shared = queue.clone();
    std::thread::spawn(move || {
        for data in work {
            let mut out = std::io::stdout().lock();
            let result = out.write_all(data.as_bytes()).and_then(|()| out.flush());
            drop(out);
            let (lock, drained) = &*shared;
            let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
            queue.bytes = queue.bytes.saturating_sub(data.len());
            queue.count = queue.count.saturating_sub(1);
            drop(queue);
            drained.notify_all();
            let _ = results.send(result.err().map(|e| code_of(&e)));
        }
    });
    Writer { jobs, queue }
}

fn code_of(err: &std::io::Error) -> String {
    crate::error::errno_code(err).to_string()
}

/// Where the one stdin reader delivers; a read cannot be called off, so the thread outlives a `stop`.
static STDIN: OnceLock<Mutex<Option<UnboundedSender<Input>>>> = OnceLock::new();

fn stdin_sink() -> &'static Mutex<Option<UnboundedSender<Input>>> {
    STDIN.get_or_init(|| {
        std::thread::spawn(read_stdin);
        Mutex::new(None)
    })
}

fn deliver(input: Input) {
    let sink = stdin_sink().lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(sink) = sink {
        let _ = sink.send(input);
    }
}

fn read_stdin() {
    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 4096];
    let mut held = Vec::new();
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                held.extend_from_slice(buf.get(..n).unwrap_or_default());
                let text = decode(&mut held);
                if !text.is_empty() {
                    deliver(Input::Data(text));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                deliver(Input::Error(code_of(&err)));
                break;
            }
        }
    }
}

/// `setEncoding('utf8')`: take what is whole out of `held`, leaving a character a read cut in two.
pub(crate) fn decode(held: &mut Vec<u8>) -> String {
    let mut out = String::new();
    loop {
        match std::str::from_utf8(held) {
            Ok(text) => {
                out.push_str(text);
                held.clear();
                return out;
            }
            Err(err) => {
                let valid = err.valid_up_to();
                out.push_str(std::str::from_utf8(held.get(..valid).unwrap_or_default()).unwrap_or_default());
                match err.error_len() {
                    Some(bad) => {
                        out.push('\u{FFFD}');
                        held.drain(..valid + bad);
                    }
                    None => {
                        held.drain(..valid);
                        return out;
                    }
                }
            }
        }
    }
}

/// The process's own terminal. Needs the program's local runtime.
pub struct StdTerminal {
    this: Weak<StdTerminal>,
    writer: RefCell<Option<Writer>>,
    /// The `done` of each queued write.
    pending: RefCell<std::collections::VecDeque<Option<WriteDone>>>,
    drain: RefCell<Option<Box<dyn FnOnce()>>>,
    error: RefCell<Option<OnError>>,
    blocking: Cell<bool>,
    tasks: RefCell<Vec<AbortHandle>>,
}

impl StdTerminal {
    pub fn new() -> Rc<Self> {
        Rc::new_cyclic(|this| Self {
            this: this.clone(),
            writer: RefCell::new(None),
            pending: RefCell::default(),
            drain: RefCell::new(None),
            error: RefCell::new(None),
            blocking: Cell::new(true),
            tasks: RefCell::default(),
        })
    }

    fn settle(&self, failure: Option<String>) {
        let done = self.pending.borrow_mut().pop_front().flatten();
        if let Some(done) = done {
            done(failure.clone());
        }
        if let Some(code) = failure {
            let guard = self.error.borrow().clone();
            if let Some(guard) = guard {
                guard(code);
            }
            return;
        }
        if self.queued() == 0 {
            let listener = self.drain.borrow_mut().take();
            if let Some(listener) = listener {
                listener();
            }
        }
    }

    fn queued(&self) -> usize {
        self.writer.borrow().as_ref().map_or(0, |w| w.queue.0.lock().unwrap_or_else(PoisonError::into_inner).bytes)
    }

    fn pump(&self, mut results: UnboundedReceiver<Option<String>>) {
        let this = self.this.clone();
        tokio::task::spawn_local(async move {
            while let Some(result) = results.recv().await {
                let Some(this) = this.upgrade() else { break };
                this.settle(result);
            }
        });
    }
}

impl Terminal for StdTerminal {
    fn size(&self) -> (usize, usize) {
        let size = tcgetwinsize(std::io::stdout()).ok();
        let or = |n: Option<u16>, fallback: usize| n.filter(|n| *n > 0).map_or(fallback, usize::from);
        (or(size.map(|s| s.ws_col), 80), or(size.map(|s| s.ws_row), 24))
    }

    fn write(&self, data: &str, done: Option<WriteDone>) -> std::io::Result<()> {
        if self.writer.borrow().is_none() {
            let (sender, results) = unbounded_channel();
            self.writer.replace(Some(spawn_writer(sender)));
            self.pump(results);
        }
        let writer = self.writer.borrow();
        let Some(writer) = writer.as_ref() else { return Ok(()) };
        {
            let mut queue = writer.queue.0.lock().unwrap_or_else(PoisonError::into_inner);
            queue.bytes += data.len();
            queue.count += 1;
        }
        writer.jobs.send(data.to_string()).map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
        if !self.blocking.get() {
            self.pending.borrow_mut().push_back(done);
            return Ok(());
        }
        // The exit path: the caller is about to leave, so wait for this and everything before it.
        let (lock, drained) = &*writer.queue;
        let queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let (queue, timeout) =
            drained.wait_timeout_while(queue, EXIT_WAIT, |q| q.count > 0).unwrap_or_else(PoisonError::into_inner);
        drop(queue);
        self.pending.borrow_mut().push_back(None);
        if let Some(done) = done {
            done(timeout.timed_out().then(|| "ETIMEDOUT".to_string()));
        }
        Ok(())
    }

    fn need_drain(&self) -> bool {
        self.queued() >= HIGH_WATER
    }

    fn on_drain(&self, listener: Option<Box<dyn FnOnce()>>) {
        self.drain.replace(listener);
    }

    fn set_blocking(&self, blocking: bool) {
        self.blocking.set(blocking);
    }

    fn on_error(&self, listener: Option<OnError>) {
        self.error.replace(listener);
    }

    fn listen(&self, listener: Option<OnInput>) {
        for task in self.tasks.take() {
            task.abort();
        }
        let sink = listener.map(|listener| {
            let (sender, mut inputs) = unbounded_channel();
            let deliver = listener.clone();
            let data = tokio::task::spawn_local(async move {
                while let Some(input) = inputs.recv().await {
                    deliver(input);
                }
            });
            let resize = tokio::task::spawn_local(async move {
                let kind = tokio::signal::unix::SignalKind::window_change();
                let Ok(mut changes) = tokio::signal::unix::signal(kind) else { return };
                while changes.recv().await.is_some() {
                    listener(Input::Resize);
                }
            });
            self.tasks.borrow_mut().extend([data.abort_handle(), resize.abort_handle()]);
            sender
        });
        let started = sink.is_some();
        if started || STDIN.get().is_some() {
            *stdin_sink().lock().unwrap_or_else(PoisonError::into_inner) = sink;
        }
    }

    fn set_raw(&self, raw: bool) -> std::io::Result<()> {
        let stdin = std::io::stdin();
        if !raw {
            if let Some(mode) = saved().take() {
                tcsetattr(&stdin, OptionalActions::Drain, &mode)?;
            }
            return Ok(());
        }
        let mode = tcgetattr(&stdin)?;
        let mut held = saved();
        let original = held.get_or_insert_with(|| mode.clone()).clone();
        drop(held);
        install_panic_restore();
        tcsetattr(&stdin, OptionalActions::Drain, &raw_mode(original))?;
        Ok(())
    }
}

/// libuv's raw mode: output processing stays on.
fn raw_mode(mut mode: Termios) -> Termios {
    mode.input_modes -=
        InputModes::BRKINT | InputModes::ICRNL | InputModes::INPCK | InputModes::ISTRIP | InputModes::IXON;
    mode.output_modes |= OutputModes::ONLCR;
    mode.control_modes |= ControlModes::CS8;
    mode.local_modes -= LocalModes::ECHO | LocalModes::ICANON | LocalModes::IEXTEN | LocalModes::ISIG;
    mode.special_codes[SpecialCodeIndex::VMIN] = 1;
    mode.special_codes[SpecialCodeIndex::VTIME] = 0;
    mode
}
