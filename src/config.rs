//! The config file and the files beside it (`src/config.js`).
//!
//! The config stays loose JSON: fields this program does not know survive a rewrite.
//!
//! Every writer of the config (the server, a CLI command, a client outside this package, the Node version during a
//! rollback) does its own read-modify-write, and the edit a race loses is as likely as not a freshly rotated refresh
//! token. The lock below is what they agree on. It is advisory and made of files, so that no code is shared:
//!
//! - *path*: `<config>.lock`. *Acquire*: write `{"pid":<pid>,"at":<ms epoch>,"token":<hex>}` to a private file and `link` it
//!   to the lock's name, which fails with EEXIST while it is held; so the file never exists without its whole record,
//!   whose exact text is the holder's identity. Without hard links: an exclusive create, then the write.
//! - *Live*: the pid answers signal 0, or EPERM. A live holder is never broken, however old. *Stale*: the pid is gone.
//!   Only a lock whose pid cannot be judged (none, garbled) goes by age: `at`, else the mtime, over 10 s.
//! - *Break*: under a second file, `<lock>.steal`, published the same way: read again, remove only the text judged stale.
//!   A guard is itself abandoned by the same rule.
//! - *Busy*: poll every 25 ms; a new holder restarts the wait. After 20 s of one holder
//!   (`TEAMROUTER_CONFIG_LOCK_WAIT_MS`), or when the lock cannot be created at all, write without it, with one warning: a
//!   writer must never hang, and its callers rely on a save that does not refuse.
//! - *Release*: unlink, only if it still holds this writer's own text.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared, join_all};
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedMutexGuard, oneshot};

use crate::account_id::{account_ids_complete, ensure_account_ids};
use crate::brand::{LEGACY_NAME, NAME, env_number, env_var};
use crate::clock::{self, now_ms};
use crate::console::LineFn;
use crate::crypto::{base64url, hex, random_bytes};
use crate::error::{Error, Result, errno_code};
use crate::upstream_proxy::{resolve_upstream_proxy, set_upstream_proxy};
use crate::{console_error, console_log, console_warn, env, js};

/// The config the running server lives by: one object, read anew at each use, changed in place by a reload and by
/// the TUI. It derefs to the `RefCell`: take what you need out of a borrow, never hold one across an `await`.
pub type LiveConfig = Rc<Live>;

/// A config with what this process remembers about it and never writes down.
#[derive(Debug, Default)]
pub struct Live {
    value: RefCell<Value>,
    /// Ids of the entries the operator removed or added here whose save has not landed; see `account_pairing.rs`.
    pub(crate) removed: RefCell<HashSet<String>>,
    pub(crate) added: RefCell<HashSet<String>>,
}

impl Deref for Live {
    type Target = RefCell<Value>;
    fn deref(&self) -> &RefCell<Value> {
        &self.value
    }
}

pub fn live(config: Value) -> LiveConfig {
    Rc::new(Live { value: RefCell::new(config), ..Live::default() })
}

/// `os.homedir()`.
pub fn home_dir() -> PathBuf {
    env::var("HOME").filter(|h| !h.is_empty()).map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

pub fn get_config_path() -> PathBuf {
    if let Some(path) = env_var("CONFIG").filter(|p| !p.is_empty()) {
        return path.into();
    }
    // An existing file is used where it is and never moved: the files beside it are named after it, and the Node version finds
    // either. A link of the old name that leads nowhere now (a disk that is not mounted) still says where the config is.
    let (renamed, legacy) = default_config_paths();
    let old = || is_there(&legacy) || (!is_there(&renamed) && has_files_beside(&legacy) && !has_files_beside(&renamed));
    if !renamed.exists() && old() { legacy } else { renamed }
}

/// Where the config is when no variable says so, under the new name and under the old one.
fn default_config_paths() -> (PathBuf, PathBuf) {
    let dir =
        env::var("XDG_CONFIG_HOME").filter(|d| !d.is_empty()).map_or_else(|| home_dir().join(".config"), PathBuf::from);
    (dir.join(format!("{NAME}.json")), dir.join(format!("{LEGACY_NAME}.json")))
}

/// A link that leads nowhere counts.
fn is_there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Whether an installation left its files beside `config`, which is gone itself: deleted to start afresh, or away for the moment.
/// A config of another name would part with them. The certificates say nothing: they are called the same for either name.
fn has_files_beside(config: &Path) -> bool {
    let stem = config.with_extension("").to_string_lossy().into_owned();
    ["state.json", "usage.db", "quota-series.json", "callback.json"]
        .iter()
        .any(|kind| is_there(Path::new(&format!("{stem}.{kind}"))))
        || ["crash.log", "local-ai"].iter().any(|kind| is_there(Path::new(&format!("{stem}-{kind}"))))
}

/// Say it once when there is a config of either name: one is read, and what is changed in the other does nothing.
fn warn_of_two_configs() {
    thread_local! {
        static WARNED: Cell<bool> = const { Cell::new(false) };
    }
    if env_var("CONFIG").is_some_and(|p| !p.is_empty()) || WARNED.get() {
        return;
    }
    let (renamed, legacy) = default_config_paths();
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    // One of them may be a link to the other.
    if let (Some(used), Some(other)) = (real(&renamed), real(&legacy))
        && used != other
    {
        WARNED.set(true);
        console_warn!(
            "[TeamRouter] There are two configs. {} is used, {} is not read: move away the one you do not need, or name one in TEAMROUTER_CONFIG",
            renamed.display(),
            legacy.display()
        );
    }
}

/// A file named after the config, so that two configs in one directory do not share it.
fn sibling(json_suffix: &str, other_suffix: &str) -> PathBuf {
    let path = get_config_path().to_string_lossy().into_owned();
    match path.strip_suffix(".json") {
        Some(stem) => format!("{stem}{json_suffix}").into(),
        None => format!("{path}{other_suffix}").into(),
    }
}

/// What is learned at run time and worth keeping over a restart, apart from the hand-edited config.
pub fn get_state_path() -> PathBuf {
    sibling(".state.json", ".state")
}

/// The quota series behind the fleet forecast; the one piece of state that grows with time.
pub fn get_quota_series_path() -> PathBuf {
    sibling(".quota-series.json", ".quota-series")
}

/// The usage history.
pub fn get_usage_db_path() -> PathBuf {
    sibling(".usage.db", ".usage.db")
}

/// Where a fatal error is recorded before the process ends.
pub fn get_crash_log_path() -> PathBuf {
    sibling("-crash.log", "-crash.log")
}

pub fn create_default_config() -> Value {
    json!({
        "proxy": {
            "port": 3456,
            "apiKey": format!("tc-{}", base64url(random_bytes(24))),
        },
        "upstream": "https://api.anthropic.com",
        "switchThreshold": 0.98,
        "holdSeconds": 0,
        "distributeSessions": false,
        "persistSessionAffinity": false,
        "sessionTitles": { "enabled": false, "width": 18 },
        "quotaBarPercent": false,
        "quotaBarStretch": true,
        "probeDisabledAccounts": false,
        "accountSort": "arranged",
        "eventLogging": "hide",
        "defaultClientMode": "mitm",
        // Written out, so that a fresh config states the one setting that spends something for good.
        "autoRedeemResets": false,
        "blockedModels": [],
        "stripOverageHeaders": false,
        "synthesizeQuotaHeaders": false,
        "poolQuotaHeaders": false,
        "accounts": [],
    })
}

/// The runtime state, `None` when there is none yet.
pub fn load_state() -> Result<Option<Value>> {
    read_json(&get_state_path())
}

pub async fn save_state(state: &Value) -> Result<()> {
    write_json_atomic(&get_state_path(), state, 2).await
}

fn read_json(path: &Path) -> Result<Option<Value>> {
    match std::fs::read(path) {
        Ok(bytes) => js::parse_bytes(&bytes).map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::fs("open", path, &err)),
    }
}

/// The config file, `None` when there is none.
pub fn load_config() -> Result<Option<Value>> {
    load_config_with(true)
}

/// `load_config`; without `apply_proxy` the outgoing proxy is left alone, for a command that only talks to the
/// local server.
pub fn load_config_with(apply_proxy: bool) -> Result<Option<Value>> {
    if apply_proxy {
        warn_of_two_configs();
    }
    read_json(&get_config_path())?.map(|config| config_from_file(config, apply_proxy)).transpose()
}

/// What every reader may rely on: `accounts` is a list, and each entry has an id of its own.
fn config_from_file(mut config: Value, apply_proxy: bool) -> Result<Value> {
    if !config.is_object() {
        return Err(Error::type_error(format!("{} does not hold a JSON object", get_config_path().display())));
    }
    if !config["accounts"].is_array() {
        config["accounts"] = json!([]);
    }
    ensure_account_ids(&mut config["accounts"]);
    if apply_proxy {
        apply_upstream_proxy(&config)?;
    }
    Ok(config)
}

/// Publish the config's outgoing proxy to the process. Here, where every command loads its config, so that no
/// path to the network misses it. A bad value ends the program: going direct on a host without a route would turn
/// one clear error into a pile of timeouts.
fn apply_upstream_proxy(config: &Value) -> Result<()> {
    let resolved = resolve_upstream_proxy(config).map_err(|err| {
        let mut fatal = Error::exit(1);
        fatal.message = format!("Bad proxy setting in {}: {}", get_config_path().display(), err.message);
        console_error!("[TeamRouter] {}", fatal.message);
        fatal
    })?;
    set_upstream_proxy(resolved);
    Ok(())
}

/// The same for a server that is up already: a bad value leaves the proxy in force. The sample ends here, in the middle
/// of whatever it serves.
pub fn reload_upstream_proxy(config: &Value) {
    if let Err(err) = resolve_upstream_proxy(config).map(set_upstream_proxy) {
        console_error!(
            "[TeamRouter] Bad proxy setting in {}, keeping the current one: {}",
            get_config_path().display(),
            err.message
        );
    }
}

/// The config, created with defaults on the first run.
pub async fn load_or_create_config() -> Result<Value> {
    if let Some(config) = load_config()? {
        return Ok(config);
    }
    let mut config = create_default_config();
    save_config(&mut config).await?;
    console_log!("Created config at {}", get_config_path().display());
    // The first run needs it too, or HTTPS_PROXY could point this program at itself unnoticed.
    apply_upstream_proxy(&config)?;
    Ok(config)
}

// ── Writing a file whole ─────────────────────────────────────

/// Write a JSON document so that the file is at every instant the old one or the new one, whole.
///
/// A temporary sibling, mode 0600 from its creation, is synced and renamed over the target: the config holds every
/// account's tokens, and a crash in the middle of a plain write would leave none of them. A symlink is followed
/// first, since a rename would replace it. `indent` is 2 for files people read, 0 for the quota series.
///
/// Once started, the write goes through even if the future is dropped.
pub async fn write_json_atomic(path: &Path, value: &Value, indent: usize) -> Result<()> {
    write_json_holding(path, value, indent, None).await
}

/// `write_json_atomic`, keeping `lock` until the write is over: a caller that goes away in the middle must not
/// release the lock under a write that is still running.
async fn write_json_holding(path: &Path, value: &Value, indent: usize, lock: Option<ConfigLock>) -> Result<()> {
    let text = format!("{}\n", js::stringify_indent(value, indent));
    let path = path.to_path_buf();
    let sync_directory = directory_sync();
    // Syncing can take long on a slow disk, and the loop serves requests meanwhile.
    let (written, _lock) = on_own_thread(move || (replace_file(&path, text.as_bytes(), sync_directory), lock)).await?;
    if let Some(unsynced) = written? {
        warn_unsynced(&unsynced);
    }
    Ok(())
}

/// The saves being written.
static WRITING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// One of them.
struct Writing;

impl Writing {
    fn begin() -> Self {
        *WRITING.0.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Self
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        *WRITING.0.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        WRITING.1.notify_all();
    }
}

/// Run a save on a thread of its own. Not one of the runtime's pool: whatever else may block there (names that nobody
/// answers for, request logs on a dead mount) would hold up a rotated token, whose predecessor is retired already.
/// Saves of one file wait for each other, so these threads are few.
async fn on_own_thread<T: Send + 'static>(save: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let (done, result) = oneshot::channel();
    let writing = Writing::begin();
    let run = move || {
        // To nobody, when the caller is gone: what comes with the result is let go here then.
        let _ = done.send(save());
        drop(writing);
    };
    std::thread::Builder::new().name("save".into()).spawn(run).map_err(|err| Error::syscall("clone", &err))?;
    result.await.map_err(|_| Error::new("the save ended halfway"))
}

/// Wait for the saves that have begun, at most `cap`: the process is about to end.
pub fn finish_saves(cap: Duration) {
    let begun = WRITING.0.lock().unwrap_or_else(PoisonError::into_inner);
    drop(WRITING.1.wait_timeout_while(begun, cap, |n| *n > 0));
}

/// A directory whose entry could not be synced after the rename landed, and why.
struct Unsynced {
    dir: PathBuf,
    code: &'static str,
}

fn replace_file(path: &Path, content: &[u8], sync_directory: SyncDirectory) -> Result<Option<Unsynced>> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf();
    std::fs::create_dir_all(&dir).map_err(|e| Error::fs("mkdir", &dir, &e))?;
    let tmp = PathBuf::from(format!("{}.tmp-{}-{}", path.display(), std::process::id(), hex(&random_bytes(4))));
    let written = (|| {
        let open = |e| Error::fs("open", &tmp, &e);
        let mut file =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).map_err(open)?;
        file.write_all(content).map_err(|e| Error::syscall("write", &e))?;
        file.sync_all().map_err(|e| Error::syscall("fsync", &e))?;
        // The mode given to open is masked by the umask.
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        std::fs::rename(&tmp, &path).map_err(|e| {
            let mut err = Error::fs("rename", &tmp, &e);
            err.message.push_str(&format!(" -> '{}'", path.display()));
            err
        })
    })();
    if let Err(err) = written {
        // Never leave half a copy of the credentials behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // The rename survives a power loss only once the directory is synced; without that the old file can come back,
    // and with it a refresh token upstream has retired. It has landed either way, so this never fails the write.
    let synced = File::open(&dir).and_then(|d| sync_directory(&d));
    // A filesystem that refuses to sync a directory is taken at its word.
    let code = synced.err().map(|err| errno_code(&err)).filter(|code| !matches!(*code, "EISDIR" | "EINVAL" | "EPERM"));
    Ok(code.map(|code| Unsynced { dir, code }))
}

type SyncDirectory = fn(&File) -> io::Result<()>;

fn directory_sync() -> SyncDirectory {
    #[cfg(test)]
    if let Some(replaced) = tests::DIRECTORY_SYNC.get() {
        return replaced;
    }
    File::sync_all
}

fn warn_unsynced(unsynced: &Unsynced) {
    thread_local! {
        /// Directories this was said about; once per process is enough.
        static WARNED: RefCell<HashSet<PathBuf>> = RefCell::default();
    }
    if WARNED.with_borrow_mut(|warned| warned.insert(unsynced.dir.clone())) {
        console_error!(
            "[TeamRouter] Could not sync the directory {} after writing in it ({}); the write landed, but may not survive a power loss",
            unsynced.dir.display(),
            unsynced.code
        );
    }
}

// ── The lock ─────────────────────────────────────────────────

const LOCK_STALE_MS: f64 = 10_000.0;
const LOCK_POLL_MS: f64 = 25.0;

/// How long one holder is waited on; never the whole queue, since N writers of one file take N turns.
fn lock_wait_ms() -> f64 {
    let set = env_number("CONFIG_LOCK_WAIT_MS");
    if set > 0.0 { set } else { LOCK_STALE_MS * 2.0 }
}

/// A new lock or guard body; its text is the writer's identity.
fn lock_record() -> String {
    let record = json!({"pid": std::process::id(), "at": now_ms(), "token": hex(&random_bytes(8))});
    js::stringify(&record)
}

/// Publish `text` at `path` exclusively and whole; EEXIST when the name is taken. See the module's documentation.
pub fn publish_lock_file(path: &Path, text: &str) -> Result<()> {
    let temp = PathBuf::from(format!("{}.{}-{}.tmp", path.display(), std::process::id(), hex(&random_bytes(6))));
    // Only a file this call created is this call's to remove.
    write_whole(&temp, text)?;
    let linked = match link(&temp, path) {
        Ok(()) => Ok(()),
        // A filesystem without hard links.
        Err(err) if matches!(errno_code(&err), "EPERM" | "ENOTSUP" | "ENOSYS" | "EXDEV") => write_whole(path, text),
        Err(err) => Err(Error::fs("link", &temp, &err)),
    };
    let _ = std::fs::remove_file(&temp);
    linked
}

/// Create `path` exclusively and write `text`; a failed write leaves no file behind.
fn write_whole(path: &Path, text: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| Error::fs("open", path, &err))?;
    write_record(&mut file, text).map_err(|err| {
        let _ = std::fs::remove_file(path);
        Error::syscall("write", &err)
    })
}

fn link(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(answer) = tests::link_hook(from, to) {
        return answer;
    }
    std::fs::hard_link(from, to)
}

fn write_record(file: &mut File, text: &str) -> io::Result<()> {
    #[cfg(test)]
    tests::write_hook()?;
    io::Write::write_all(file, text.as_bytes())
}

/// What `process.kill(pid, 0)` says of a process on this host.
enum Liveness {
    Alive,
    Gone,
    Unknown,
}

fn liveness(pid: f64) -> Liveness {
    let pid = pid as i32;
    #[cfg(test)]
    tests::probe_hook(pid);
    match rustix::process::Pid::from_raw(pid).map(rustix::process::test_kill_process) {
        Some(Ok(()) | Err(rustix::io::Errno::PERM)) => Liveness::Alive,
        Some(Err(rustix::io::Errno::SRCH)) => Liveness::Gone,
        _ => Liveness::Unknown,
    }
}

/// A lock or guard file as it was read.
struct Judged {
    /// `None` when it exists and cannot be read; that is never judged stale.
    text: Option<String>,
    stale: bool,
    /// The recorded pid, when it could be judged.
    pid: Option<f64>,
}

/// `None` when the file is gone.
fn judge_lock_file(path: &Path) -> Option<Judged> {
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        // A dangling symlink answers ENOENT too and is not a released lock: taken for one, the acquirer would run
        // straight back into the collision without ever waiting.
        Err(err) if err.kind() == io::ErrorKind::NotFound && !entry_exists(path) => return None,
        // A directory reads as garbled: its age decides.
        Err(err) if errno_code(&err) == "EISDIR" => String::new(),
        Err(_) => return Some(Judged { text: None, stale: false, pid: None }),
    };
    let record = js::parse(&text).unwrap_or(Value::Null);
    let pid = record["pid"].as_f64().filter(|pid| js::is_integer(*pid) && *pid > 0.0 && *pid <= f64::from(i32::MAX));
    if let Some(pid) = pid {
        match liveness(pid) {
            Liveness::Alive => return Some(Judged { text: Some(text), stale: false, pid: Some(pid) }),
            Liveness::Gone => return Some(Judged { text: Some(text), stale: true, pid: Some(pid) }),
            Liveness::Unknown => {}
        }
    }
    let at = match record["at"].as_f64() {
        Some(at) => at,
        None => modified_ms(path)?,
    };
    Some(Judged { text: Some(text), stale: now_ms() - at > LOCK_STALE_MS, pid: None })
}

fn modified_ms(path: &Path) -> Option<f64> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => after.as_secs_f64() * 1000.0,
        Err(before) => -before.duration().as_secs_f64() * 1000.0,
    })
}

/// Whether there is a directory entry, a symlink itself included.
fn entry_exists(path: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    Removed,
    Gone,
    Changed,
    Failed,
}

/// Remove `path` only while it holds `text`. A read and an unlink: it narrows the race and cannot close it.
fn remove_if_same(path: &Path, text: &str) -> Removal {
    let now = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Removal::Gone,
        Err(err) if errno_code(&err) == "EISDIR" => String::new(),
        Err(_) => return Removal::Failed,
    };
    if now != text {
        return Removal::Changed;
    }
    match std::fs::remove_file(path) {
        Ok(()) => Removal::Removed,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Removal::Gone,
        Err(_) => Removal::Failed,
    }
}

/// Break the stale lock whose text was `judged`. `true` when it is gone and the acquire may be tried at once;
/// otherwise the caller polls, as for a busy lock.
fn break_stale_lock(lock_path: &Path, judged: &str) -> bool {
    let guard_path = PathBuf::from(format!("{}.steal", lock_path.display()));
    let guard_text = lock_record();
    if let Err(err) = publish_lock_file(&guard_path, &guard_text) {
        // Another breaker holds it for microseconds; one that died with it left its record.
        if err.is("EEXIST")
            && let Some(Judged { text: Some(text), stale: true, .. }) = judge_lock_file(&guard_path)
        {
            remove_if_same(&guard_path, &text);
        }
        return false;
    }
    // Judged again under the guard: the lock may have been replaced since.
    let gone = match judge_lock_file(lock_path) {
        None => true,
        Some(lock) if lock.text.as_deref() != Some(judged) || !lock.stale => false,
        Some(_) => matches!(remove_if_same(lock_path, judged), Removal::Removed | Removal::Gone),
    };
    remove_if_same(&guard_path, &guard_text);
    gone
}

/// Take the lock file: this writer's lock text, or `None` when it gave up (one line said why).
async fn acquire_lock_file(lock_path: &Path) -> Option<String> {
    let wait_ms = lock_wait_ms();
    // The holder being waited on, once there is one.
    let mut held_by: Option<Option<String>> = None;
    let mut held_since = now_ms();
    loop {
        let text = lock_record();
        match publish_lock_file(lock_path, &text) {
            Ok(()) => return Some(text),
            Err(err) if !err.is("EEXIST") => {
                console_error!(
                    "[TeamRouter] Cannot create {} ({}); writing the config without it",
                    lock_path.display(),
                    err.code().unwrap_or(&err.message)
                );
                return None;
            }
            Err(_) => {}
        }
        // Released between the attempt and the read.
        let Some(lock) = judge_lock_file(lock_path) else { continue };
        if lock.stale && lock.text.as_deref().is_some_and(|text| break_stale_lock(lock_path, text)) {
            continue;
        }
        let waited = now_ms() - held_since;
        if held_by.as_ref() != Some(&lock.text) {
            held_by = Some(lock.text);
            held_since = now_ms();
        } else if waited > wait_ms {
            // The one way left to lose an update to the lock.
            let owner = match lock.pid {
                Some(pid) => {
                    format!("pid {pid}, recorded in it; check what that process is before deleting the file by hand")
                }
                None => "no owner pid recorded in it".into(),
            };
            console_error!(
                "[TeamRouter] {} is still held by another process after {waited}ms; writing the config without it ({owner})",
                lock_path.display()
            );
            return None;
        }
        clock::sleep(LOCK_POLL_MS).await;
    }
}

/// The right to write the config, given up when dropped.
struct ConfigLock {
    /// `None` when this writer gave up on the file and writes without it.
    file: Option<(PathBuf, String)>,
    /// This process's own turn, held as long as the file.
    _turn: OwnedMutexGuard<()>,
}

impl ConfigLock {
    fn locked(&self) -> bool {
        self.file.is_some()
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        if let Some((path, text)) = &self.file
            && remove_if_same(path, text) == Removal::Changed
        {
            console_error!(
                "[TeamRouter] {} was replaced while this process held it; left the newer lock in place",
                path.display()
            );
        }
    }
}

thread_local! {
    /// Writers of this process take turns before they meet the file: they would otherwise wait out their own live
    /// lock. The queue is first come, first served.
    static TURNS: RefCell<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> = RefCell::default();
}

async fn lock_config(config_path: &Path) -> Result<ConfigLock> {
    let lock_path = PathBuf::from(format!("{}.lock", config_path.display()));
    let turns = TURNS.with_borrow_mut(|turns| turns.entry(lock_path.clone()).or_default().clone());
    let turn = turns.lock_owned().await;
    let dir = lock_path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|err| Error::fs("mkdir", dir, &err))?;
    let text = acquire_lock_file(&lock_path).await;
    Ok(ConfigLock { file: text.map(|text| (lock_path, text)), _turn: turn })
}

// ── Updating the config ──────────────────────────────────────

/// What an updater wants done with the config it was given.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Update {
    #[default]
    Write,
    /// `SKIP_WRITE`: nothing to change, the file stays as it is.
    Skip,
}

/// An updater that only changes the config returns `Ok(())`.
impl From<()> for Update {
    fn from((): ()) -> Self {
        Self::Write
    }
}

/// What an updater is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockInfo {
    /// Whether the write goes out under the lock; `false` after giving up on a stuck holder.
    pub locked: bool,
}

fn give_ids(config: &mut Value) {
    if let Some(accounts) = config.get_mut("accounts") {
        ensure_account_ids(accounts);
    }
}

/// Write the whole config. Every row leaves with an id; see `atomic_config_update`.
pub async fn save_config(config: &mut Value) -> Result<()> {
    let path = get_config_path();
    give_ids(config);
    let lock = lock_config(&path).await?;
    write_json_holding(&path, config, 2, Some(lock)).await
}

/// Change the config: read it from disk, let `updater` edit it, write it, all under the lock. Resolves with the
/// config as it now is. An error from the updater leaves the file alone.
///
/// A row the updater added is written with an id, minted here and not by every reader: the running server pairs
/// its token writes with rows by id, and an id minted on a read matches no row on disk.
///
/// The outgoing proxy is left alone, good or bad: it is for a start and a reload to take up, and a slip in that one
/// setting must not keep a running server from saving a rotated token.
///
/// The updater must not wait for anything that itself saves the config.
pub async fn atomic_config_update<F, U>(updater: F) -> Result<Value>
where
    F: FnOnce(&mut Value, LockInfo) -> Result<U>,
    U: Into<Update>,
{
    let path = get_config_path();
    let lock = lock_config(&path).await?;
    let mut config = match load_config_with(false)? {
        Some(config) => config,
        None => create_default_config(),
    };
    if updater(&mut config, LockInfo { locked: lock.locked() })?.into() == Update::Skip {
        return Ok(config);
    }
    give_ids(&mut config);
    write_json_holding(&path, &config, 2, Some(lock)).await?;
    Ok(config)
}

/// `load_config`, with any id it had to mint written back before the config is handed out; `None` without a file.
/// For a reader that builds running accounts from what it loads. A file that has every id is not rewritten.
pub async fn load_config_persisting_ids(apply_proxy: bool) -> Result<Option<Value>> {
    let path = get_config_path();
    let lock = lock_config(&path).await?;
    let Some(raw) = read_json(&path)? else { return Ok(None) };
    let complete = account_ids_complete(&raw["accounts"]);
    let config = config_from_file(raw, apply_proxy)?;
    if !complete {
        write_json_holding(&path, &config, 2, Some(lock)).await?;
    }
    Ok(Some(config))
}

/// `load_config_persisting_ids` for a reader that usually has nothing to write: only a file that lacks an id takes
/// the lock, so that a read does not wait out another writer.
pub async fn load_config_ensuring_ids() -> Result<Option<Value>> {
    warn_of_two_configs();
    match read_json(&get_config_path())? {
        None => Ok(None),
        Some(raw) if account_ids_complete(&raw["accounts"]) => config_from_file(raw, true).map(Some),
        Some(_) => load_config_persisting_ids(true).await,
    }
}

// ── Writers that run beside everything else ──────────────────

/// Start `future` as JS starts an async function: it runs to its first wait now, and by itself from there on.
fn run_detached(future: impl Future<Output = ()> + 'static) {
    let mut future: LocalBoxFuture<'static, ()> = Box::pin(future);
    // Whatever it waits for hears of the task when the task polls it again.
    if future.as_mut().poll(&mut Context::from_waker(Waker::noop())) == Poll::Pending {
        tokio::task::spawn_local(future);
    }
}

/// A promise with its `resolve`.
struct Deferred<T>(Rc<(RefCell<Option<T>>, Notify)>);

/// The promise: any number may wait for it, before or after it is settled.
pub type Settled<T> = Shared<LocalBoxFuture<'static, T>>;

impl<T> Clone for Deferred<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Clone + 'static> Deferred<T> {
    fn new() -> Self {
        Self(Rc::new((RefCell::new(None), Notify::new())))
    }

    /// Only the first call counts.
    fn resolve(&self, value: T) {
        let mut slot = self.0.0.borrow_mut();
        if slot.is_none() {
            *slot = Some(value);
            drop(slot);
            self.0.1.notify_waiters();
        }
    }

    fn promise(&self) -> Settled<T> {
        let this = self.clone();
        async move {
            loop {
                let settled = this.0.1.notified();
                if let Some(value) = this.0.0.borrow().clone() {
                    return value;
                }
                settled.await;
            }
        }
        .boxed_local()
        .shared()
    }
}

pub type SaveFn = Rc<dyn Fn(Value) -> LocalBoxFuture<'static, Result<()>>>;

/// Saves a state that changes all the time: one write at a time and at most one waiting, whose state is read when
/// it starts. A caller waits for the write that contains its request.
pub struct StatePersister {
    read_state: Box<dyn Fn() -> Value>,
    save: SaveFn,
    on_error: Box<dyn Fn(Error)>,
    active: Cell<bool>,
    pending: RefCell<Option<Deferred<()>>>,
}

impl StatePersister {
    /// Saves to the state file.
    pub fn new(read_state: impl Fn() -> Value + 'static, on_error: impl Fn(Error) + 'static) -> Rc<Self> {
        Self::with_save(read_state, Rc::new(|state| Box::pin(async move { save_state(&state).await })), on_error)
    }

    pub fn with_save(
        read_state: impl Fn() -> Value + 'static,
        save: SaveFn,
        on_error: impl Fn(Error) + 'static,
    ) -> Rc<Self> {
        Rc::new(Self {
            read_state: Box::new(read_state),
            save,
            on_error: Box::new(on_error),
            active: Cell::new(false),
            pending: RefCell::new(None),
        })
    }

    /// Ask for a save; it is under way when this returns. The result may be awaited or left.
    pub fn persist(self: &Rc<Self>) -> Settled<()> {
        if self.active.get() {
            return self.pending.borrow_mut().get_or_insert_with(Deferred::new).promise();
        }
        self.active.set(true);
        let batch = Deferred::new();
        let promise = batch.promise();
        let this = self.clone();
        run_detached(async move {
            let mut batch = batch;
            loop {
                if let Err(err) = (this.save)((this.read_state)()).await {
                    (this.on_error)(err);
                }
                batch.resolve(());
                let next = this.pending.borrow_mut().take();
                match next {
                    Some(next) => batch = next,
                    None => break,
                }
            }
            this.active.set(false);
        });
        promise
    }
}

/// How a write of `RetryingWriter` went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Written and synced.
    Committed,
    /// The same, around a lock holder that was stuck past its budget.
    CommittedUnlocked,
    /// There was nothing to write: another credential is on disk, or the key was dropped.
    Superseded,
    /// A newer value for the key replaced this one before it was written.
    Coalesced,
    /// Only as the outcome of a first attempt: it failed, and the value is kept and retried.
    Pending,
}

impl WriteOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::CommittedUnlocked => "committed-unlocked",
            Self::Superseded => "superseded",
            Self::Coalesced => "coalesced",
            Self::Pending => "pending",
        }
    }
}

type Persist<K, V> = Box<dyn Fn(K, V) -> LocalBoxFuture<'static, Result<WriteOutcome>>>;

/// The options of `RetryingWriter`.
pub struct RetryOptions<K> {
    /// The pauses between attempts; the last one repeats.
    pub delays_ms: Vec<f64>,
    pub sleep: Rc<dyn Fn(f64) -> LocalBoxFuture<'static, ()>>,
    pub log: LineFn,
    /// What the log calls a key.
    pub describe: Rc<dyn Fn(&K) -> String>,
    /// Whether a key is still wanted; one that is not is dropped as superseded.
    pub keep: Rc<dyn Fn(&K) -> bool>,
}

impl<K> RetryOptions<K> {
    pub fn new(describe: impl Fn(&K) -> String + 'static) -> Self {
        Self {
            delays_ms: vec![1_000.0, 2_000.0, 5_000.0, 10_000.0, 30_000.0],
            sleep: Rc::new(|ms| Box::pin(clock::sleep(ms))),
            log: Rc::new(|line| crate::console::error(line)),
            describe: Rc::new(describe),
            keep: Rc::new(|_| true),
        }
    }
}

/// One value on its way to the disk.
struct Generation<V> {
    number: u64,
    value: V,
    first: Deferred<WriteOutcome>,
    last: Deferred<WriteOutcome>,
}

impl<V> Generation<V> {
    /// The first attempt's outcome was settled before, unless this is it.
    fn settle(&self, outcome: WriteOutcome) {
        self.first.resolve(outcome);
        self.last.resolve(outcome);
    }
}

struct Entry<K, V> {
    key: K,
    current: RefCell<Rc<Generation<V>>>,
    in_flight: RefCell<Option<Rc<Generation<V>>>>,
    /// Ends the pause between two attempts.
    wake: RefCell<Option<oneshot::Sender<()>>>,
    /// Settles with the next attempt.
    attempted: RefCell<Deferred<()>>,
}

impl<K, V> Entry<K, V> {
    fn wake(&self) {
        if let Some(wake) = self.wake.borrow_mut().take() {
            let _ = wake.send(());
        }
    }

    fn tell_attempted(&self) {
        self.attempted.replace(Deferred::new()).resolve(());
    }
}

/// What `write_and_report` hands back.
pub struct Write {
    pub generation: u64,
    /// The outcome of the first attempt, `Pending` when that failed.
    pub first: Settled<WriteOutcome>,
    /// The outcome in the end; never `Pending`.
    pub last: Settled<WriteOutcome>,
}

/// Writes values that must reach the config sooner or later: above all a rotated refresh token, whose predecessor
/// upstream has already retired. One loop per key writes that key's latest value and retries a failed write with
/// growing pauses, with one line when it starts to fail and one when it lands. A value replaced before it was written
/// never is.
pub struct RetryingWriter<K, V> {
    persist: Persist<K, V>,
    options: RetryOptions<K>,
    /// In the order the keys came.
    entries: RefCell<Vec<Rc<Entry<K, V>>>>,
    generations: Cell<u64>,
    idle: Notify,
}

impl<K: Clone + PartialEq + 'static, V: Clone + 'static> RetryingWriter<K, V> {
    /// `persist` writes one value; its error is a failed write and is retried.
    pub fn new(
        persist: impl Fn(K, V) -> LocalBoxFuture<'static, Result<WriteOutcome>> + 'static,
        options: RetryOptions<K>,
    ) -> Rc<Self> {
        Rc::new(Self {
            persist: Box::new(persist),
            options,
            entries: RefCell::default(),
            generations: Cell::new(0),
            idle: Notify::new(),
        })
    }

    fn entry(&self, key: &K) -> Option<Rc<Entry<K, V>>> {
        self.entries.borrow().iter().find(|e| e.key == *key).cloned()
    }

    fn settled(&self, entry: &Rc<Entry<K, V>>) {
        self.entries.borrow_mut().retain(|e| !Rc::ptr_eq(e, entry));
        if self.entries.borrow().is_empty() {
            self.idle.notify_waiters();
        }
    }

    /// Save `next(pending)`, where `pending` is the value still waiting for this key: a newer generation can carry the
    /// older one's state. The write is under way when this returns.
    pub fn write_and_report(self: &Rc<Self>, key: K, next: impl FnOnce(Option<&V>) -> V) -> Write {
        let entry = self.entry(&key);
        let replaced = entry.as_ref().map(|e| e.current.borrow().clone());
        let value = next(replaced.as_ref().map(|g| &g.value));
        self.generations.set(self.generations.get() + 1);
        let generation = Rc::new(Generation {
            number: self.generations.get(),
            value,
            first: Deferred::new(),
            last: Deferred::new(),
        });
        let write =
            Write { generation: generation.number, first: generation.first.promise(), last: generation.last.promise() };
        match (entry, replaced) {
            (Some(entry), Some(old)) => {
                entry.current.replace(generation);
                let writing = entry.in_flight.borrow().as_ref().is_some_and(|g| Rc::ptr_eq(g, &old));
                if !writing {
                    old.settle(WriteOutcome::Coalesced);
                }
                // A new value goes out now, not at the end of the old one's pause.
                entry.wake();
            }
            _ => {
                let entry = Rc::new(Entry {
                    key,
                    current: RefCell::new(generation),
                    in_flight: RefCell::new(None),
                    wake: RefCell::new(None),
                    attempted: RefCell::new(Deferred::new()),
                });
                self.entries.borrow_mut().push(entry.clone());
                run_detached(self.clone().run(entry));
            }
        }
        write
    }

    /// `write_and_report` for a caller that waits for the final outcome only.
    pub fn write(self: &Rc<Self>, key: K, next: impl FnOnce(Option<&V>) -> V) -> Settled<WriteOutcome> {
        self.write_and_report(key, next).last
    }

    async fn run(self: Rc<Self>, entry: Rc<Entry<K, V>>) {
        let describe = || (self.options.describe)(&entry.key);
        let mut failures = 0_usize;
        loop {
            let generation = entry.current.borrow().clone();
            if !(self.options.keep)(&entry.key) {
                self.settled(&entry);
                generation.settle(WriteOutcome::Superseded);
                (self.options.log)(&format!("[TeamRouter] Dropped the unsaved {}: no longer configured", describe()));
                entry.tell_attempted();
                return;
            }
            entry.in_flight.replace(Some(generation.clone()));
            let written = (self.persist)(entry.key.clone(), generation.value.clone()).await;
            entry.in_flight.replace(None);
            match written {
                Err(err) => {
                    if failures == 0 {
                        (self.options.log)(&format!(
                            "[TeamRouter] Could not save {} yet ({}); kept in memory, retrying",
                            describe(),
                            err.message
                        ));
                    }
                    failures += 1;
                    generation.first.resolve(WriteOutcome::Pending);
                    // Replaced while it was being written: the newer one carries it.
                    if !Rc::ptr_eq(&entry.current.borrow(), &generation) {
                        generation.settle(WriteOutcome::Coalesced);
                    }
                    let (wake, woken) = oneshot::channel();
                    entry.wake.replace(Some(wake));
                    entry.tell_attempted();
                    let delays = &self.options.delays_ms;
                    let delay = delays.get(failures - 1).or(delays.last()).copied().unwrap_or(0.0);
                    tokio::select! {
                        () = (self.options.sleep)(delay) => {}
                        _ = woken => {}
                    }
                    entry.wake.replace(None);
                }
                Ok(outcome) => {
                    generation.settle(outcome);
                    if failures > 0 && outcome != WriteOutcome::Superseded {
                        let attempts = if failures == 1 { "attempt" } else { "attempts" };
                        (self.options.log)(&format!(
                            "[TeamRouter] Saved {} after {failures} failed {attempts}",
                            describe()
                        ));
                    }
                    failures = 0;
                    let done = Rc::ptr_eq(&entry.current.borrow(), &generation);
                    // Without a wait in between, so that a write from here on starts a loop of its own.
                    if done {
                        self.settled(&entry);
                    }
                    entry.tell_attempted();
                    if done {
                        return;
                    }
                }
            }
        }
    }

    /// The keys with a write pending, oldest first.
    pub fn pending_keys(&self) -> Vec<K> {
        self.entries.borrow().iter().map(|e| e.key.clone()).collect()
    }

    /// Resolves once no key has a write pending.
    pub async fn idle(&self) {
        loop {
            let idle = self.idle.notified();
            if self.entries.borrow().is_empty() {
                return;
            }
            idle.await;
        }
    }

    /// Give every pending key one attempt now, whatever its pause, for at most `cap_ms`; the keys still pending.
    pub async fn flush(&self, cap_ms: f64) -> Vec<K> {
        let entries = self.entries.borrow().clone();
        let attempts: Vec<_> = entries
            .iter()
            .map(|entry| {
                let attempted = entry.attempted.borrow().promise();
                entry.wake();
                attempted
            })
            .collect();
        clock::with_timeout(cap_ms, join_all(attempts)).await;
        self.pending_keys()
    }
}

#[cfg(test)]
mod tests;
