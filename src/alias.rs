//! The shell alias `claude` → `teamrouter run` (`src/alias.js`).
//!
//! It only affects interactive shells: one line per rc file, no binary shadowing, trivially reversible.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::brand::{LEGACY_NAME, NAME};
use crate::cli::Args;
use crate::deploy::process::{basename, dirname, join};
use crate::error::{Error, Result};
use crate::{config, console_log, env};

const MARKER: &str = "# teamrouter alias";
/// The marker up to 0.1.0, and the sample's.
const LEGACY_MARKER: &str = "# teamclaude alias";

/// Replace `path` with `content` through a sibling file, so that a crash or a full disk cannot leave a truncated
/// rc file. The mode is carried over, and a link is followed: an rc file kept in a dotfiles directory stays there.
fn write_file_atomic(path: &str, content: &[u8]) -> Result<()> {
    let target = std::fs::canonicalize(path).map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned());
    let mode = std::fs::metadata(&target).ok().map(|m| m.permissions().mode() & 0o777);
    let temporary = join(
        &dirname(&target),
        &format!(
            ".{}.{}.{}.tmp",
            basename(&target),
            std::process::id(),
            crate::crypto::hex(&crate::crypto::random_bytes(4))
        ),
    );
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(&temporary)
        .and_then(|mut file| file.write_all(content))
        .and_then(|()| match mode {
            Some(mode) => std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode)),
            None => Ok(()),
        })
        .and_then(|()| std::fs::rename(&temporary, &target))
        .map_err(|err| Error::fs("open", &temporary, &err));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// The name of the login shell, e.g. `zsh`. Defaults to bash.
pub fn detect_shell() -> String {
    env::var("SHELL")
        .and_then(|shell| shell.rsplit('/').next().map(str::to_string))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "bash".into())
}

/// What a shell starts for a bare command: the first file on PATH that can be run.
fn command_on_path(command: &str) -> Option<PathBuf> {
    let path = env::var("PATH").unwrap_or_default();
    let mut places = path.split(':').filter(|dir| !dir.is_empty()).map(|dir| Path::new(dir).join(command));
    places.find(|file| file.is_file() && rustix::fs::access(file, rustix::fs::Access::EXEC_OK).is_ok())
}

/// Whether a command found on PATH starts `program` and not another one of that name: an older version, or the Node program.
fn starts(command: &Path, program: &str) -> bool {
    let (Ok(found), Ok(program)) = (std::fs::canonicalize(command), std::fs::canonicalize(program)) else {
        return false;
    };
    let inode = |path: &Path| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    // Nix puts a script in front of a program, and a deployment has a launcher for its current release.
    let wrapped = || {
        let name = found.file_name().map(|name| format!(".{}-wrapped", name.to_string_lossy()));
        found.parent() == program.parent() && program.file_name().map(|n| n.to_string_lossy().into_owned()) == name
    };
    found == program
        || inode(&found) == inode(&program)
        || wrapped()
        || crate::service::starts_release(&command.to_string_lossy(), &program.to_string_lossy())
}

/// How the alias invokes this program: the bare command when that starts it, under the new name or, for a copy that was updated in
/// its place or is a deployment's, under the old one; else the quoted path of `program`.
pub fn program_ref_for(program: Option<&str>) -> String {
    let Some(program) = program.filter(|p| !p.is_empty()) else { return NAME.into() };
    let bare = |name: &&str| command_on_path(name).is_some_and(|command| starts(&command, program));
    if let Some(name) = [NAME, LEGACY_NAME].into_iter().find(bare) {
        return name.into();
    }
    let absolute =
        std::fs::canonicalize(program).map_or_else(|_| program.to_string(), |p| p.to_string_lossy().into_owned());
    // The shell reads the double quotes each time the alias runs: escape what is special inside them in both bash
    // and fish. A `'` is handled by `alias_line`, which wraps this.
    let mut quoted = String::from("\"");
    for c in absolute.chars() {
        if matches!(c, '\\' | '"' | '$') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

pub fn program_ref() -> String {
    let program = std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned());
    program_ref_for(program.as_deref())
}

/// The alias definition for a shell family. The body is single-quoted; a `'` in the embedded path is spliced the
/// POSIX way, which fish accepts too.
pub fn alias_line(shell: &str, reference: &str) -> String {
    let body = format!("{reference} run --").replace('\'', "'\"'\"'");
    if shell == "fish" { format!("alias claude '{body}'") } else { format!("alias claude='{body}'") }
}

/// The rc file an alias for this shell should live in.
pub fn rc_path_for_shell(shell: &str) -> String {
    let home = config::home_dir().to_string_lossy().into_owned();
    match shell {
        "zsh" => join(&home, ".zshrc"),
        "sh" => join(&home, ".profile"),
        "fish" => {
            let base = env::var("XDG_CONFIG_HOME").filter(|d| !d.is_empty()).unwrap_or_else(|| join(&home, ".config"));
            join(&base, &format!("fish/conf.d/{NAME}.fish"))
        }
        _ => join(&home, ".bashrc"),
    }
}

/// The file of our own that the old name had: only fish has one.
fn legacy_rc_path(rc_path: &str) -> Option<String> {
    rc_path.strip_suffix(&format!("/{NAME}.fish")).map(|dir| join(dir, &format!("{LEGACY_NAME}.fish")))
}

pub fn print_alias(shell: &str) {
    let line = alias_line(shell, &program_ref());
    console_log!("# Route plain `claude` through the proxy (errors if the proxy is down;");
    console_log!("# append --auto-fallback before `--` to launch claude directly instead).");
    console_log!("# Add this to your shell config:");
    console_log!("");
    console_log!("  {line}");
    console_log!("");
    console_log!("# Or install it automatically: teamrouter alias --install");
    console_log!("#   → writes to {} (override with --shell <bash|zsh|fish|sh>)", rc_path_for_shell(shell));
}

/// The bytes of an rc file, `None` when there is none. An rc file need not be UTF-8 and is written back as it was.
fn read_rc(rc_path: &str) -> Result<Option<Vec<u8>>> {
    match std::fs::read(rc_path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::fs("open", rc_path, &err)),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn install_alias(shell: &str, rc_path: &str) -> Result<()> {
    let line = alias_line(shell, &program_ref());
    let parent = dirname(rc_path);
    std::fs::create_dir_all(&parent).map_err(|err| Error::fs("mkdir", &parent, &err))?;
    if let Some(legacy) = legacy_rc_path(rc_path) {
        remove_blocks(&legacy)?;
    }
    let mut content = read_rc(rc_path)?.unwrap_or_default();
    // A block of the old name is taken over where it stands.
    if let Some(replaced) = replace_first_block(&content, LEGACY_MARKER, format!("{MARKER}\n{line}\n").as_bytes()) {
        let replaced = without_blocks(&replaced, LEGACY_MARKER).unwrap_or(replaced);
        write_file_atomic(rc_path, &replaced)?;
        console_log!("Replaced the alias in {rc_path}");
        console_log!("Reload your shell (or open a new terminal) to use it.");
        return Ok(());
    }
    if contains(&content, line.as_bytes()) {
        console_log!("Alias already present in {rc_path}");
        return Ok(());
    }
    if !content.is_empty() && !content.ends_with(b"\n") {
        content.push(b'\n');
    }
    content.extend_from_slice(format!("{MARKER}\n{line}\n").as_bytes());
    write_file_atomic(rc_path, &content)?;
    console_log!("Installed alias in {rc_path}");
    console_log!("Reload your shell (or open a new terminal) to use it.");
    Ok(())
}

/// Where the first marked block — the marker and the single line after it — begins and ends. Matching by marker finds a block
/// whose embedded path differs from what would be written now.
fn block(content: &[u8], marker: &str) -> Option<std::ops::Range<usize>> {
    let marker = format!("{marker}\n").into_bytes();
    let at = content.windows(marker.len()).position(|w| w == marker)?;
    let after = content.get(at + marker.len()..).unwrap_or_default();
    let line = after.iter().position(|b| *b == b'\n').map_or(after.len(), |end| end + 1);
    Some(at..at + marker.len() + line)
}

fn replace_first_block(content: &[u8], marker: &str, with: &[u8]) -> Option<Vec<u8>> {
    let at = block(content, marker)?;
    let (before, after) = (content.get(..at.start)?, content.get(at.end..)?);
    Some([before, with, after].concat())
}

/// Every marked block replaced by a line break; `None` when there is none.
fn without_blocks(content: &[u8], marker: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(content.len());
    let mut found = false;
    let mut rest = content;
    while let Some(at) = block(rest, marker) {
        found = true;
        let before = rest.get(..at.start).unwrap_or_default();
        out.extend_from_slice(before.strip_suffix(b"\n").unwrap_or(before));
        out.push(b'\n');
        rest = rest.get(at.end..).unwrap_or_default();
    }
    out.extend_from_slice(rest);
    found.then_some(out)
}

/// Three or more line breaks become two.
fn collapse_blank_lines(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len());
    let mut run = 0;
    for &byte in content {
        run = if byte == b'\n' { run + 1 } else { 0 };
        if run <= 2 {
            out.push(byte);
        }
    }
    out
}

/// Remove the alias, one of the old name included.
pub fn uninstall_alias(rc_path: &str) -> Result<()> {
    let from_legacy = legacy_rc_path(rc_path).map_or(Ok(false), |legacy| remove_blocks(&legacy))?;
    if !remove_blocks(rc_path)? && !from_legacy {
        if Path::new(rc_path).exists() {
            console_log!("Alias not found in {rc_path}");
        } else {
            console_log!("Nothing to remove ({rc_path} does not exist)");
        }
    }
    Ok(())
}

/// Whether there was something to remove.
fn remove_blocks(rc_path: &str) -> Result<bool> {
    let Some(content) = read_rc(rc_path)? else { return Ok(false) };
    let renamed = without_blocks(&content, MARKER);
    let legacy = without_blocks(renamed.as_deref().unwrap_or(&content), LEGACY_MARKER);
    let Some(cleaned) = legacy.or(renamed).map(|c| collapse_blank_lines(&c)) else { return Ok(false) };
    // The dedicated fish file is removed once it is empty.
    let dedicated = [NAME, LEGACY_NAME].iter().any(|name| basename(rc_path) == format!("{name}.fish"));
    if dedicated && cleaned.iter().all(u8::is_ascii_whitespace) {
        std::fs::remove_file(rc_path).map_err(|err| Error::fs("unlink", rc_path, &err))?;
        console_log!("Removed {rc_path}");
        return Ok(true);
    }
    write_file_atomic(rc_path, &cleaned)?;
    console_log!("Removed alias from {rc_path}");
    Ok(true)
}

/// `teamrouter alias [--install|--uninstall] [--shell <name>]`.
pub fn alias_command(args: &Args) -> Result<i32> {
    let shell = args.value_of("--shell").map_or_else(detect_shell, str::to_string);
    if args.has("--uninstall") {
        uninstall_alias(&rc_path_for_shell(&shell))?;
    } else if args.has("--install") {
        install_alias(&shell, &rc_path_for_shell(&shell))?;
    } else {
        print_alias(&shell);
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
