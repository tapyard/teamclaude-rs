//! Session titles for the activity log (`src/session-titles.js`).
//!
//! Claude Code stores a session's name under `~/.claude/projects/<slug>/`: a `/rename` writes
//! `<session-id>/custom-title.json` and appends a `custom-title` record to the transcript, and it generates
//! `ai-title` records itself. Lookups are cached and run off the render path: `get` answers from the cache and
//! schedules the read.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::config::home_dir;
use crate::js;
use crate::safe_text::sanitize_text;
use crate::session_tracker::SESSION_KNOWN_TTL_MS;

/// A rename must reach the TUI without a restart, and a re-read is cheap.
const DEFAULT_TTL_MS: f64 = 30_000.0;
/// An entry no visible row refreshed for this long is dropped.
const DEFAULT_MAX_AGE_MS: f64 = SESSION_KNOWN_TTL_MS;
/// The last title record sits within 46 KB of the end of a transcript.
const DEFAULT_TAIL_BYTES: f64 = 64.0 * 1024.0;
/// Columns the activity log gives the label.
const DEFAULT_WIDTH: f64 = 18.0;
/// The log falls back to this much of the session id, so a label is never narrower.
const SHORT_ID_LEN: f64 = 6.0;

#[derive(Clone, Debug, PartialEq)]
pub struct CachedTitle {
    pub title: Option<String>,
    pub at: f64,
}

type PendingRead = Shared<LocalBoxFuture<'static, Option<String>>>;

#[derive(Default)]
struct State {
    enabled: bool,
    width: usize,
    /// `None` when the config names something that is no path.
    projects_dir: Option<PathBuf>,
    ttl_ms: f64,
    tail_bytes: f64,
    max_age_ms: f64,
    swept_at: f64,
    cache: IndexMap<String, CachedTitle>,
    inflight: HashMap<String, PendingRead>,
}

/// Clones share the cache.
#[derive(Clone)]
pub struct SessionTitles(Rc<RefCell<State>>);

impl SessionTitles {
    /// From the `sessionTitles` config block (`Value::Null` when there is none).
    pub fn new(cfg: &Value) -> Self {
        let number = |name: &str, fallback: f64| cfg.get(name).map_or(fallback, js::number_of);
        let state = State {
            ttl_ms: number("ttlMs", DEFAULT_TTL_MS),
            tail_bytes: number("tailBytes", DEFAULT_TAIL_BYTES),
            max_age_ms: number("maxAgeMs", DEFAULT_MAX_AGE_MS),
            ..State::default()
        };
        let titles = Self(Rc::new(RefCell::new(state)));
        titles.configure(cfg);
        titles
    }

    /// Apply a config change in place; an absent key returns to its default. Off unless asked for: this reads the
    /// transcripts of every session the proxy sees.
    pub fn configure(&self, cfg: &Value) {
        let mut s = self.0.borrow_mut();
        s.enabled = cfg["enabled"] == true;
        let width = cfg.get("width").map_or(DEFAULT_WIDTH, |w| js::number_of(w).trunc());
        let width = if width == 0.0 || width.is_nan() { DEFAULT_WIDTH } else { width };
        s.width = width.max(SHORT_ID_LEN) as usize;
        let dir = match cfg.get("projectsDir") {
            None => Some(home_dir().join(".claude").join("projects")),
            Some(dir) => dir.as_str().map(PathBuf::from),
        };
        // Titles cached from one directory say nothing about another.
        if dir != s.projects_dir {
            s.cache.clear();
        }
        s.projects_dir = dir;
    }

    pub fn enabled(&self) -> bool {
        self.0.borrow().enabled
    }

    pub fn width(&self) -> usize {
        self.0.borrow().width
    }

    pub fn projects_dir(&self) -> Option<PathBuf> {
        self.0.borrow().projects_dir.clone()
    }

    /// The settings in force, for status.
    pub fn settings(&self) -> Value {
        let s = self.0.borrow();
        json!({
            "enabled": s.enabled,
            "width": s.width,
            "projectsDir": s.projects_dir.as_ref().map(|d| d.to_string_lossy()),
        })
    }

    /// The cached title. Never touches the disk itself: a miss or a stale entry schedules the read, and the caller
    /// gets the previous answer until it lands.
    pub fn get(&self, session_id: &str, now: f64) -> Option<String> {
        if !self.enabled() || !is_session_id(session_id) {
            return None;
        }
        self.evict(now);
        let hit = self.0.borrow().cache.get(session_id).cloned();
        let ttl = self.0.borrow().ttl_ms;
        if hit.as_ref().is_none_or(|hit| now - hit.at >= ttl) {
            drop(self.schedule(session_id, now));
        }
        hit.and_then(|hit| hit.title)
    }

    /// Read the title now.
    pub async fn resolve(&self, session_id: &str, now: f64) -> Option<String> {
        if !self.enabled() || !is_session_id(session_id) {
            return None;
        }
        self.schedule(session_id, now).await
    }

    /// Number of reads in flight.
    pub fn pending(&self) -> usize {
        self.0.borrow().inflight.len()
    }

    /// Settle every scheduled read.
    pub async fn idle(&self) {
        loop {
            let reads: Vec<PendingRead> = self.0.borrow().inflight.values().cloned().collect();
            if reads.is_empty() {
                return;
            }
            futures_util::future::join_all(reads).await;
        }
    }

    /// What is cached for a session.
    pub fn cached(&self, session_id: &str) -> Option<CachedTitle> {
        self.0.borrow().cache.get(session_id).cloned()
    }

    /// The number of cached sessions.
    pub fn cached_len(&self) -> usize {
        self.0.borrow().cache.len()
    }

    /// Put an entry in the cache (tests of the sweep).
    #[cfg(test)]
    fn insert_cached(&self, session_id: &str, entry: CachedTitle) {
        self.0.borrow_mut().cache.insert(session_id.into(), entry);
    }

    /// Drop entries no row has refreshed within the window; at most once per TTL, so a frame does not pay for it.
    fn evict(&self, now: f64) {
        let mut s = self.0.borrow_mut();
        if now - s.swept_at < s.ttl_ms {
            return;
        }
        s.swept_at = now;
        let max_age = s.max_age_ms;
        s.cache.retain(|_, entry| now - entry.at < max_age);
    }

    fn schedule(&self, session_id: &str, now: f64) -> PendingRead {
        if let Some(read) = self.0.borrow().inflight.get(session_id) {
            return read.clone();
        }
        let (dir, tail) = {
            let s = self.0.borrow();
            (s.projects_dir.clone(), s.tail_bytes)
        };
        let id = session_id.to_string();
        let state = self.0.clone();
        // A missing title is cached like a found one, or every frame would rescan for a session with no name.
        let read: PendingRead = async move {
            let key = id.clone();
            let looked = tokio::task::spawn_blocking(move || dir.map(|dir| read_title(&dir, &key, tail)));
            let title = looked.await.ok().flatten().and_then(Result::ok).flatten();
            let mut s = state.borrow_mut();
            s.cache.insert(id.clone(), CachedTitle { title: title.clone(), at: now });
            s.inflight.remove(&id);
            title
        }
        .boxed_local()
        .shared();
        self.0.borrow_mut().inflight.insert(session_id.to_string(), read.clone());
        drop(tokio::task::spawn_local(read.clone()));
        read
    }
}

/// The project directory is keyed by the session's cwd, which the proxy does not know, so each is tried in turn.
fn read_title(projects_dir: &Path, session_id: &str, tail_bytes: f64) -> io::Result<Option<String>> {
    let Ok(entries) = std::fs::read_dir(projects_dir) else { return Ok(None) };
    let mut projects: Vec<PathBuf> =
        entries.filter_map(Result::ok).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    projects.sort();
    for project in projects {
        if let Some(renamed) = from_sidecar(&project.join(session_id).join("custom-title.json")) {
            return Ok(Some(renamed));
        }
        if let Some(recorded) = from_transcript(&project.join(format!("{session_id}.jsonl")), tail_bytes)? {
            return Ok(Some(recorded));
        }
    }
    Ok(None)
}

fn from_sidecar(path: &Path) -> Option<String> {
    let record = js::parse_bytes(&std::fs::read(path).ok()?).ok()?;
    clean_title(&record["customTitle"])
}

fn from_transcript(path: &Path, tail_bytes: f64) -> io::Result<Option<String>> {
    let Ok(mut file) = std::fs::File::open(path) else { return Ok(None) };
    let size = file.metadata()?.len();
    let tail = tail_bytes.max(0.0) as u64;
    let start = size.saturating_sub(tail);
    let mut buffer = Vec::new();
    file.seek(SeekFrom::Start(start))?;
    file.take(size.min(tail)).read_to_end(&mut buffer)?;
    let text = String::from_utf8_lossy(&buffer);
    let mut lines: Vec<&str> = text.split('\n').collect();
    // A window that does not start at byte 0 opens mid-line.
    if start > 0 {
        lines.remove(0);
    }
    Ok(last_title(&lines))
}

/// A typed name wins wherever it sits; otherwise the most recent generated one.
fn last_title(lines: &[&str]) -> Option<String> {
    let mut generated = None;
    for line in lines.iter().rev() {
        // Most lines are large messages; reject them before paying for the parse.
        if !line.starts_with('{') || !line.contains("-title\"") {
            continue;
        }
        let Ok(record) = js::parse(line) else { continue };
        if record["type"] == "custom-title"
            && let Some(typed) = clean_title(&record["customTitle"])
        {
            return Some(typed);
        }
        if record["type"] == "ai-title" && generated.is_none() {
            generated = clean_title(&record["aiTitle"]);
        }
    }
    generated
}

/// The session id is client input, and a path is built from it: only a UUID ever reaches the filesystem.
fn is_session_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// A title goes into a terminal escape and a log file, so a control character in it is an injection.
fn clean_title(value: &Value) -> Option<String> {
    Some(sanitize_text(value.as_str()?)).filter(|t| !t.is_empty())
}

#[cfg(test)]
#[path = "session_titles_tests.rs"]
mod tests;
