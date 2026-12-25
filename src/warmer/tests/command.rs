//! Finding and running `claude`.

use super::*;

fn resolve(path_env: &str, home: &str, platform: &str, there: Option<&str>) -> String {
    let exists = |path: &str| Some(path) == there;
    resolve_claude_command(&ClaudeLookup { path_env, home, platform, exists: &exists })
}

// js: warmer.test.js:187
// js: warmer.test.js:196
// js: warmer.test.js:205
// js: warmer.test.js:214
#[test]
fn the_command_is_the_bare_name_or_the_native_install() {
    assert_eq!(resolve("/usr/bin:/bin", "/Users/x", "darwin", Some("/usr/bin/claude")), "claude");
    let native = "/Users/x/.local/bin/claude";
    assert_eq!(resolve("/usr/bin:/bin", "/Users/x", "darwin", Some(native)), native);
    assert_eq!(resolve("/usr/bin", "/Users/x", "linux", None), "claude");
    let native = r"C:\Users\x\.local\bin\claude.exe";
    assert_eq!(resolve(r"C:\Windows\System32", r"C:\Users\x", "win32", Some(native)), native);
}

// js: warmer.test.js:224
#[test]
fn only_a_bare_name_on_windows_needs_a_shell() {
    for (command, platform, shell) in [
        ("claude", "win32", true),
        (r"C:\Users\x\.local\bin\claude.exe", "win32", false),
        ("/Users/x/.local/bin/claude", "darwin", false),
        ("claude", "darwin", false),
    ] {
        assert_eq!(claude_spawn_shell(command, platform), shell, "{command}");
    }
}

fn spec(command: &str, script: &str, timeout_ms: f64, signal: AbortSignal) -> SpawnSpec {
    let args = if script.is_empty() { vec![] } else { vec!["-c".into(), script.into()] };
    SpawnSpec { command: command.into(), args, env: vec![("WARM".into(), "7".into())], timeout_ms, signal }
}

#[tokio::test(flavor = "local")]
async fn a_child_runs_with_the_given_environment_and_its_end_is_told() {
    let signal = AbortSignal::default;
    assert_eq!(spawn_claude(spec("/bin/sh", "exit $WARM", 30_000.0, signal())).await, Ok(7));
    let missing = spawn_claude(spec("/nonexistent/claude", "", 30_000.0, signal())).await.unwrap_err();
    assert_eq!(missing.message, "spawn /nonexistent/claude ENOENT");
    let killed = spawn_claude(spec("/bin/sh", "kill -TERM $$", 30_000.0, signal())).await.unwrap_err();
    assert_eq!(killed.message, "claude terminated by SIGTERM");
    let late = spawn_claude(spec("/bin/sh", "while :; do :; done", 1.0, signal())).await.unwrap_err();
    assert_eq!(late.message, "warm-up timed out after 1ms");
    let aborted = spawn_claude(spec("/bin/sh", "exit 0", 1.0, AbortSignal::already_aborted())).await.unwrap_err();
    assert_eq!(aborted.message, "warm-up aborted");
}

#[tokio::test(flavor = "local")]
async fn an_abort_kills_the_child() {
    let dir = TempDir::new();
    let started = dir.join("started");
    let abort = AbortController::new();
    let script = format!("echo > '{}'; while :; do :; done", started.display());
    let run = start(spawn_claude(spec("/bin/sh", &script, 60_000.0, abort.signal())));
    crate::support::eventually("the child runs", || started.exists()).await;
    abort.abort();
    assert_eq!(run.await.unwrap_err().message, "claude terminated by SIGKILL");
}
