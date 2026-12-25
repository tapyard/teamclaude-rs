//! Which sessions the Stop hook has spoken to (`src/advice-notice-state.js`).
//!
//! One small JSON file per session in a private directory under the temporary one, so that a notice fires once per
//! transition and not on every turn. The files are left to the system's temporary cleanup.

use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::claude_code_surface::{NoticeState, stop_hook_output};
use crate::error::{Error, Result};
use crate::{env, js};

/// `join(os.tmpdir(), 'teamclaude-advice')`.
pub fn notice_dir() -> PathBuf {
    let tmp = ["TMPDIR", "TMP", "TEMP"].into_iter().find_map(|name| env::var(name).filter(|v| !v.is_empty()));
    Path::new(tmp.as_deref().unwrap_or("/tmp")).join("teamclaude-advice")
}

/// A session id the server takes (`SESSION_ID_SHAPE`).
pub(crate) fn is_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// One Stop-hook turn for one session: read its state, decide, write the new state, and return what to print. With
/// the feature off, or an id that is no plain session id, nothing is read or written.
pub fn stop_hook_turn(dir: &Path, session_id: &str, advice: &Value) -> Result<Option<Value>> {
    if !js::truthy(&advice["advice"]["enabled"]) || !is_session_id(session_id) {
        return Ok(None);
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|err| Error::fs("mkdir", dir, &err))?;
    // A directory someone else made in a shared /tmp could hold planted symlinks.
    let found = std::fs::symlink_metadata(dir).map_err(|err| Error::fs("lstat", dir, &err))?;
    if !found.is_dir() || found.mode() & 0o077 != 0 || found.uid() != rustix::process::getuid().as_raw() {
        return Ok(None);
    }
    // The suffix keeps an id such as `..` a plain file name inside `dir`.
    let file = dir.join(format!("{session_id}.json"));
    let state = std::fs::read(&file)
        .ok()
        .and_then(|bytes| js::parse_bytes(&bytes).ok())
        .and_then(|raw| NoticeState::from_json(&raw));
    let (output, next) = stop_hook_output(advice, state.as_ref());
    // Nothing on record and nothing to record: no file, so a session never advised leaves none behind.
    if next != state.unwrap_or_default() {
        write_private(&file, &js::stringify(&next.to_json())).map_err(|err| {
            let call = if err.kind() == ErrorKind::PermissionDenied { "open" } else { "write" };
            Error::fs(call, &file, &err)
        })?;
    }
    Ok(output)
}

fn write_private(file: &Path, content: &str) -> std::io::Result<()> {
    let mut out = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file)?;
    out.write_all(content.as_bytes())
}
