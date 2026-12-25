//! The per-request log files of `logDir` (`src/server.js`, 3754–3985): what they record, how they are written and when
//! they are deleted.
//!
//! A log takes the bytes as the request and the answer flow and never holds a body: what waits for the disk is bounded
//! by whoever relays the body waiting too (`BodyLog::drained`).

use std::cell::{Cell, RefCell};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::spawn_blocking;

use crate::clock::now_ms;
use crate::console_error;
use crate::error::{Error, Result};
use crate::js::{self, date};
use crate::request_log::{BodyWriter, truncation_note};
use crate::transport::{Headers, Parts};

/// How much of each request is recorded (`logLevel`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogLevel {
    Off,
    /// No bodies: a kilobyte per request instead of a megabyte.
    Headers,
    #[default]
    Body,
}

pub fn resolve_log_level(config: &Value) -> LogLevel {
    match config["logLevel"].as_str() {
        Some("off") => LogLevel::Off,
        Some("headers") => LogLevel::Headers,
        _ => LogLevel::Body,
    }
}

/// A size or a time from the config: a number, or one in quotes, which is a common slip; 0 switches the bound off. A
/// blank text is unset, not 0, and so is anything else.
pub(super) fn bound(raw: &Value, default: f64) -> f64 {
    let set = match raw {
        Value::String(s) if !js::trim(s).is_empty() => js::parse_number(s),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if set == 0.0 || (set.is_finite() && set > 0.0) { set } else { default }
}

const DEFAULT_LOG_MAX_BODY_BYTES: f64 = 262_144.0;
const DEFAULT_LOG_RETENTION_HOURS: f64 = 72.0;

/// How much of a body is recorded, 0 for all of it.
pub fn resolve_log_max_body_bytes(config: &Value) -> f64 {
    bound(&config["logMaxBodyBytes"], DEFAULT_LOG_MAX_BODY_BYTES)
}

/// How long a log is kept, 0 for ever.
pub fn resolve_log_retention_hours(config: &Value) -> f64 {
    bound(&config["logRetentionHours"], DEFAULT_LOG_RETENTION_HOURS)
}

/// When the log named `name` was started, epoch ms; `None` for a file that is not a log. Deletion goes by the name, so
/// that nothing else in a directory the operator named can match.
fn log_started_at(name: &str) -> Option<f64> {
    let (stamp, rest) = (name.get(..19)?, name.get(19..)?);
    let sequence = rest.strip_prefix('_')?.strip_suffix(".log")?;
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let shaped = stamp.as_bytes().iter().enumerate().all(|(i, b)| match i {
        8 => *b == b'_',
        15 => *b == b'.',
        _ => b.is_ascii_digit(),
    });
    if !shaped || sequence.len() < 5 || !digits(sequence) {
        return None;
    }
    let field = |from: usize, to: usize| stamp.get(from..to).and_then(|s| s.parse::<i64>().ok());
    Some(date::local(
        field(0, 4)?,
        field(4, 6)?,
        field(6, 8)?,
        field(9, 11)?,
        field(11, 13)?,
        field(13, 15)?,
        field(16, 19)?,
    ))
}

/// Delete the logs older than `retention_hours`; how many were. Both the name and the file's time have to agree: the
/// name is in local time, which jumps when the machine changes its zone, and a file still written to is fresh.
pub async fn sweep_request_logs(log_dir: &Path, retention_hours: f64) -> usize {
    if retention_hours.is_nan() || retention_hours <= 0.0 {
        return 0;
    }
    let cutoff = now_ms() - retention_hours * 3_600_000.0;
    let dir = log_dir.to_path_buf();
    let list = move || -> Vec<(PathBuf, String)> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let files = entries.filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()));
        files.filter_map(|entry| Some((entry.path(), entry.file_name().into_string().ok()?))).collect()
    };
    let mut expired = spawn_blocking(list).await.unwrap_or_default();
    // Here, not on the other thread: the time zone is this one's to read.
    expired.retain(|(_, name)| log_started_at(name).is_some_and(|started| started < cutoff));
    let remove = move || {
        let old = |path: &Path| {
            let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
            let ms = modified.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0);
            Some(ms < cutoff)
        };
        expired.iter().filter(|(path, _)| old(path) == Some(true) && std::fs::remove_file(path).is_ok()).count()
    };
    spawn_blocking(remove).await.unwrap_or(0)
}

fn log_timestamp() -> String {
    let Some(f) = date::local_fields(now_ms()) else { return "0".into() };
    let two = |n: u32| date::pad(n, 2);
    format!(
        "{}{}{}_{}{}{}.{}",
        f.year,
        two(f.month),
        two(f.day),
        two(f.hour),
        two(f.minute),
        two(f.second),
        date::pad(f.ms, 3)
    )
}

/// Bytes a log may have waiting for the disk before a relay waits with it.
const HIGH_WATER_MARK: usize = 16 * 1024;

/// What a log still has to write, shared with the task that writes it.
#[derive(Default)]
struct Queue {
    pending: RefCell<Vec<u8>>,
    /// Handed to the disk and not yet written.
    writing: Cell<usize>,
    ended: Cell<bool>,
    /// Closed, or given up on.
    done: Cell<bool>,
    changed: Notify,
}

impl Queue {
    fn write(&self, bytes: &[u8]) {
        if !self.ended.get() && !self.done.get() && !bytes.is_empty() {
            self.pending.borrow_mut().extend_from_slice(bytes);
            self.changed.notify_waiters();
        }
    }

    fn waiting(&self) -> usize {
        self.pending.borrow().len() + self.writing.get()
    }

    async fn drained(&self) {
        if self.waiting() < HIGH_WATER_MARK {
            return;
        }
        loop {
            let changed = self.changed.notified();
            if self.done.get() || self.waiting() == 0 {
                return;
            }
            changed.await;
        }
    }

    /// Write until the log is ended. The file is written as the answer comes: one that stalls leaves on the disk what it brought.
    async fn run(&self, path: PathBuf) -> Result<()> {
        let failed = |err: std::io::Error, syscall: &str| Error::fs(syscall, &path, &err);
        let open = {
            // 0600: the file holds whole prompts and answers.
            let path = path.clone();
            move || OpenOptions::new().append(true).create(true).mode(0o600).open(path)
        };
        let mut file: File =
            spawn_blocking(open).await.map_err(|e| Error::new(e.to_string()))?.map_err(|e| failed(e, "open"))?;
        loop {
            let changed = self.changed.notified();
            let bytes = std::mem::take(&mut *self.pending.borrow_mut());
            if bytes.is_empty() {
                if self.ended.get() {
                    return Ok(());
                }
                changed.await;
                continue;
            }
            self.writing.set(bytes.len());
            let write = move || file.write_all(&bytes).map(|()| file);
            let written = spawn_blocking(write).await.map_err(|e| Error::new(e.to_string()))?;
            self.writing.set(0);
            file = written.map_err(|e| failed(e, "write"))?;
            self.changed.notify_waiters();
        }
    }
}

thread_local! {
    /// One sequence for the process: two listeners may open logs in the same millisecond.
    static LOG_FILE_SEQ: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Logs not yet on the disk whole.
    static UNWRITTEN: Cell<usize> = const { Cell::new(0) };
}

/// The log of one attempt. Logging never fails the request it describes: a file that cannot be written is said once and
/// given up. Dropped, it is closed.
pub struct RequestLog {
    queue: Rc<Queue>,
    level: LogLevel,
    max_body_bytes: f64,
}

/// Open a log in `log_dir`, which exists.
pub fn open_request_log(log_dir: &Path, level: LogLevel, max_body_bytes: f64) -> RequestLog {
    let seq = LOG_FILE_SEQ.get() + 1;
    LOG_FILE_SEQ.set(seq);
    let name = format!("{}_{seq:05}.log", log_timestamp());
    let queue = Rc::new(Queue::default());
    let (writer, path) = (queue.clone(), log_dir.join(&name));
    #[cfg(test)]
    UNWRITTEN.set(UNWRITTEN.get() + 1);
    tokio::task::spawn_local(async move {
        if let Err(err) = writer.run(path).await {
            console_error!("[TeamClaude] Request log {name} abandoned: {}", err.message);
        }
        writer.done.set(true);
        writer.changed.notify_waiters();
        #[cfg(test)]
        UNWRITTEN.set(UNWRITTEN.get() - 1);
    });
    RequestLog { queue, level, max_body_bytes }
}

impl RequestLog {
    /// Text of ours. Header values are latin1 text and go out as the bytes they came as; a character beyond that is an
    /// account's name and goes out as UTF-8.
    pub fn write(&self, text: &str) {
        let mut bytes = Vec::with_capacity(text.len());
        for c in text.chars() {
            match u8::try_from(c) {
                Ok(byte) => bytes.push(byte),
                Err(_) => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        self.queue.write(&bytes);
    }

    fn writer(&self, label: &str, content_type: Option<&str>, max_bytes: f64) -> BodyWriter<Sink> {
        let queue = self.queue.clone();
        BodyWriter::new(Box::new(move |bytes| queue.write(bytes)), label, content_type, max_bytes as u64)
    }

    /// A whole body under a heading: past the limit, its first and its last half of it. The end is where the newest
    /// message is.
    pub fn body(&self, label: &str, body: impl Into<Parts>, content_type: Option<&str>) {
        if self.level != LogLevel::Body {
            return;
        }
        let body = body.into();
        if body.is_empty() {
            return self.write(&format!("\n\n=== {label} ===\n(empty)"));
        }
        let half = ((self.max_body_bytes / 2.0).floor() as usize).max(1);
        let mut writer = self.writer(label, content_type, 0.0);
        if self.max_body_bytes > 0.0 && body.len() > 2 * half {
            body.slice(0..half).iter().for_each(|part| writer.chunk(part));
            writer.end();
            self.write(&format!("\n{}\n", truncation_note((body.len() - 2 * half) as u64)));
            // As it is: the formatter's depth does not carry over the gap.
            body.slice(body.len() - half..body.len()).iter().for_each(|part| self.queue.write(part));
        } else {
            body.iter().for_each(|part| writer.chunk(part));
            writer.end();
        }
    }

    /// For a body that is relayed chunk by chunk; `None` when no bodies are recorded.
    pub fn body_writer(&self, label: &str, content_type: Option<&str>) -> Option<BodyLog> {
        (self.level == LogLevel::Body).then(|| BodyLog {
            writer: self.writer(label, content_type, self.max_body_bytes),
            queue: self.queue.clone(),
        })
    }
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        self.queue.write(b"\n");
        self.queue.ended.set(true);
        self.queue.changed.notify_waiters();
    }
}

type Sink = Box<dyn FnMut(&[u8])>;

/// One body of a log, written as it streams. Dropped, it says how much was left out.
pub struct BodyLog {
    writer: BodyWriter<Sink>,
    queue: Rc<Queue>,
}

impl BodyLog {
    pub fn chunk(&mut self, bytes: &[u8]) {
        self.writer.chunk(bytes);
    }

    /// Wait until the disk has caught up, when it is behind.
    pub async fn drained(&self) {
        self.queue.drained().await;
    }
}

impl Drop for BodyLog {
    fn drop(&mut self) {
        // Also when the stream failed: a body cut by the limit must not read as one that stopped.
        self.writer.end();
    }
}

/// Headers as lines of a log.
pub fn format_headers(headers: &Headers) -> String {
    headers.iter().map(|(name, value)| format!("  {name}: {value}")).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests;
