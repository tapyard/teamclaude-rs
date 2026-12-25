//! `--activity-log` without the TUI (`src/index.js`, 954–1008): one line per finished request, and the console teed
//! into the same file.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::rc::Rc;

use serde_json::Value;

use crate::clock::now_ms;
use crate::console::{self, Console, LineFn};
use crate::error::Error;
use crate::error_type::status_label;
use crate::js::{self, string, utf16_slice};
use crate::model::model_label;
use crate::safe_text::{safe_line, sanitize_text};
use crate::server::{ActivityInfo, Hooks};
use crate::tui::columns::timestamp;
use crate::usage_label::cache_usage_label;

/// The effort is the client's text and has no fixed set of values.
const EFFORT_MAX: usize = 16;

/// The file, until a write to it fails.
struct Log(RefCell<Option<File>>);

fn report(err: &Error) {
    console::write_stderr(&format!("[TeamRouter] activity log error: {}\n", err.message));
}

impl Log {
    /// 0600, as the request log and the config: it names who made each call.
    fn open(path: &Path) -> Self {
        let opened = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path);
        Self(RefCell::new(opened.map_err(|err| report(&Error::fs("open", path, &err))).ok()))
    }

    /// One entry is one line, whatever is in the message: a newline in it would write a second entry that reads as
    /// genuine, and deployments attribute traffic to people by this file.
    fn write(&self, message: &str) {
        let message = message.strip_prefix("[TeamRouter]").map_or(message, |m| m.trim_start_matches(string::is_space));
        let line = format!("{}  {}\n", timestamp(), sanitize_text(message));
        let written = self.0.borrow_mut().as_mut().map(|file| file.write_all(line.as_bytes()));
        if let Some(Err(err)) = written {
            self.0.replace(None);
            report(&Error::syscall("write", &err));
        }
    }
}

#[derive(Default)]
struct Started {
    at: f64,
    account: Option<String>,
    client: Option<String>,
    pinned: bool,
}

fn given(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

/// The line of a finished request.
fn finished(info: &ActivityInfo, started: Option<&Started>) -> String {
    let duration = started.map_or_else(|| "?".into(), |r| js::to_fixed((now_ms() - r.at) / 1000.0, 1));
    let account = given(&info.account).or(started.and_then(|r| given(&r.account))).unwrap_or("?");
    let effort = given(&info.effort).map(|e| safe_line(e, EFFORT_MAX));
    let label = model_label(info.model.as_deref(), effort.as_deref());
    let model = if label.is_empty() { label } else { format!(" ({label})") };
    let session = given(&info.session_id).map(|id| format!("{} ", utf16_slice(id, 0, 6))).unwrap_or_default();
    let client = given(&info.client).or(started.and_then(|r| given(&r.client)));
    let client = client.map(|c| format!("[{c}] ")).unwrap_or_default();
    let pin = if info.pinned || started.is_some_and(|r| r.pinned) { " [pin]" } else { "" };
    let status = info.status.map_or_else(|| "undefined".into(), |s| s.to_string());
    let outcome = status_label(status, info.error_type.as_deref());
    let cache = cache_usage_label(info.cache_usage.as_ref().unwrap_or(&Value::Null));
    let cache = if cache.is_empty() { cache } else { format!(" {cache}") };
    let text = |s: &Option<String>| s.clone().unwrap_or_else(|| "undefined".into());
    let (method, path) = (text(&info.method), text(&info.path));
    format!("{client}{session}{method} {path}{model} → {account}{pin} ({outcome}, {duration}s){cache}")
}

/// Write the activity log at `path` from the server's hooks and the console.
pub fn install(path: &Path, hooks: &Hooks) {
    let log = Rc::new(Log::open(path));
    let running: Rc<RefCell<HashMap<u64, Started>>> = Rc::default();

    let requests = running.clone();
    hooks.on_request_start.set(Rc::new(move |id, info: &ActivityInfo| {
        let started =
            Started { at: now_ms(), account: info.account.clone(), client: info.client.clone(), pinned: info.pinned };
        requests.borrow_mut().insert(id, started);
    }));
    let requests = running.clone();
    hooks.on_request_routed.set(Rc::new(move |id, info: &ActivityInfo| {
        if let Some(request) = requests.borrow_mut().get_mut(&id) {
            request.account.clone_from(&info.account);
        }
    }));
    let file = log.clone();
    hooks.on_request_end.set(Rc::new(move |id, info: &ActivityInfo| {
        let started = running.borrow_mut().remove(&id);
        file.write(&finished(info, started.as_ref()));
    }));

    let teed = |original: LineFn| -> LineFn {
        let file = log.clone();
        Rc::new(move |line| {
            original(line);
            file.write(line);
        })
    };
    let console = console::current();
    console::replace(Console { log: teed(console.log.clone()), error: teed(console.error.clone()), ..console });
}
