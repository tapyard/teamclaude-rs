//! The shell alias `claude` → `teamclaude run` (`src/alias.js`).
//!
//! It only affects interactive shells: one line per rc file, no binary shadowing, trivially reversible.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use crate::cli::Args;
use crate::deploy::process::{basename, dirname, join};
use crate::error::{Error, Result};
use crate::{config, console_log, env};

const MARKER: &str = "# teamclaude alias";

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

/// Whether a bare command resolves on the current PATH.
fn command_on_path(command: &str) -> bool {
    env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .any(|dir| !dir.is_empty() && Path::new(&join(dir, command)).exists())
}

/// How the alias invokes teamclaude: the bare command when it is on PATH, else the quoted path of `program`.
pub fn teamclaude_ref_for(program: Option<&str>) -> String {
    if command_on_path("teamclaude") {
        return "teamclaude".into();
    }
    let Some(program) = program.filter(|p| !p.is_empty()) else { return "teamclaude".into() };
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

pub fn teamclaude_ref() -> String {
    let program = std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned());
    teamclaude_ref_for(program.as_deref())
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
            join(&base, "fish/conf.d/teamclaude.fish")
        }
        _ => join(&home, ".bashrc"),
    }
}

pub fn print_alias(shell: &str) {
    let line = alias_line(shell, &teamclaude_ref());
    console_log!("# Route plain `claude` through the proxy (errors if the proxy is down;");
    console_log!("# append --auto-fallback before `--` to launch claude directly instead).");
    console_log!("# Add this to your shell config:");
    console_log!("");
    console_log!("  {line}");
    console_log!("");
    console_log!("# Or install it automatically: teamclaude alias --install");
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
    let line = alias_line(shell, &teamclaude_ref());
    let parent = dirname(rc_path);
    std::fs::create_dir_all(&parent).map_err(|err| Error::fs("mkdir", &parent, &err))?;
    let mut content = read_rc(rc_path)?.unwrap_or_default();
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

/// Every marked block — the marker and the single line after it — replaced by a line break; `None` when there is
/// none. Matching by marker finds a block whose embedded path differs from what would be written now.
fn without_blocks(content: &[u8]) -> Option<Vec<u8>> {
    let marker = format!("{MARKER}\n").into_bytes();
    let mut out = Vec::with_capacity(content.len());
    let mut found = false;
    let mut rest = content;
    while let Some(at) = rest.windows(marker.len()).position(|w| w == marker) {
        found = true;
        let before = rest.get(..at).unwrap_or_default();
        out.extend_from_slice(before.strip_suffix(b"\n").unwrap_or(before));
        out.push(b'\n');
        let after = rest.get(at + marker.len()..).unwrap_or_default();
        let skip = after.iter().position(|b| *b == b'\n').map_or(after.len(), |end| end + 1);
        rest = after.get(skip..).unwrap_or_default();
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

pub fn uninstall_alias(rc_path: &str) -> Result<()> {
    let Some(content) = read_rc(rc_path)? else {
        console_log!("Nothing to remove ({rc_path} does not exist)");
        return Ok(());
    };
    let Some(cleaned) = without_blocks(&content).map(|c| collapse_blank_lines(&c)) else {
        console_log!("Alias not found in {rc_path}");
        return Ok(());
    };
    // The dedicated fish file is removed once it is empty.
    if rc_path.ends_with("teamclaude.fish") && cleaned.iter().all(u8::is_ascii_whitespace) {
        std::fs::remove_file(rc_path).map_err(|err| Error::fs("unlink", rc_path, &err))?;
        console_log!("Removed {rc_path}");
        return Ok(());
    }
    write_file_atomic(rc_path, &cleaned)?;
    console_log!("Removed alias from {rc_path}");
    Ok(())
}

/// `teamclaude alias [--install|--uninstall] [--shell <name>]`.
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
