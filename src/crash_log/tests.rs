use std::path::Path;
use std::process::{Command, Output};

use std::rc::Rc;

use futures_util::FutureExt;

use super::*;
use crate::config::get_crash_log_path;
use crate::env;
use crate::support::TempDir;

/// Set for a child process: which way to crash, and where to log it.
const MODE: &str = "TC_CRASH_MODE";
const PATH_VAR: &str = "TC_CRASH_PATH";

/// Run in a child process only; the handlers end the process.
#[test]
fn crash_child() {
    let (Some(mode), Some(path)) = (std::env::var(MODE).ok(), std::env::var_os(PATH_VAR)) else { return };
    install_crash_handlers(PathBuf::from(path));
    match mode.as_str() {
        "task" => {
            let runtime = tokio::runtime::Builder::new_current_thread().build_local(Default::default()).unwrap();
            runtime.block_on(async {
                let _ = tokio::task::spawn_local(async { panic!("nope") }).await;
            });
        }
        "contained" => {
            let runtime = tokio::runtime::Builder::new_current_thread().build_local(Default::default()).unwrap();
            let said: Rc<RefCell<Vec<String>>> = Rc::default();
            let sink = said.clone();
            console::replace(console::Console::all(Rc::new(move |line| sink.borrow_mut().push(line.to_string()))));
            runtime.block_on(async {
                for n in 0..25 {
                    let said = said.clone();
                    // What the console draws on is in use at that moment.
                    let handler = async move {
                        let _drawing = said.borrow_mut();
                        panic!("handler {n}")
                    };
                    // Every other one is stopped short of the task, as the listener does to answer a 502.
                    let task = tokio::task::spawn_local(contained(async move {
                        match AssertUnwindSafe(handler).catch_unwind().await {
                            Err(panic) if n % 2 == 1 => resume_unwind(panic),
                            Ok(()) | Err(_) => {}
                        }
                    }));
                    assert_eq!(task.await.is_err(), n % 2 == 1);
                }
            });
            for line in said.borrow().iter() {
                println!("said: {line}");
            }
        }
        "blocking" => {
            let runtime = tokio::runtime::Builder::new_current_thread().build_local(Default::default()).unwrap();
            let ended = std::env::var_os(PATH_VAR).map(|path| PathBuf::from(path).with_extension("ended"));
            exit::on_exit(move || std::fs::write(ended.unwrap(), "yes").unwrap());
            let code = runtime.block_on(exit::until_told(async {
                let _ = tokio::task::spawn_blocking(|| panic!("aside")).await;
                std::future::pending().await
            }));
            std::process::exit(code);
        }
        message => panic!("{}", message.to_string()),
    }
}

fn crash_in(dir: &Path, mode: &str) -> (Output, String) {
    let path = dir.join("crash.log");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_log::tests::crash_child", "--nocapture", "--test-threads=1"])
        .env_clear()
        .env(MODE, mode)
        .env(PATH_VAR, &path)
        .output()
        .unwrap();
    (output, std::fs::read_to_string(path).unwrap_or_default())
}

// js: crash-log.test.js:31
#[test]
fn a_panic_is_recorded_before_the_process_dies() {
    let dir = TempDir::new();
    let (output, logged) = crash_in(dir.path(), "boom");
    assert_eq!(output.status.code(), Some(1));
    assert!(logged.contains("uncaughtException"), "{logged}");
    assert!(logged.contains("Error: boom"));
    assert!(logged.contains("at "), "where it happened, not just the message");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Error: boom"));
}

// js: crash-log.test.js:47
#[test]
fn a_panic_in_a_spawned_task_is_recorded_too() {
    let dir = TempDir::new();
    let (output, logged) = crash_in(dir.path(), "task");
    assert_eq!(output.status.code(), Some(1));
    assert!(logged.contains("unhandledRejection"), "{logged}");
    assert!(logged.contains("Error: nope"));
}

// js: crash-log.test.js:61
#[test]
fn crashes_append_rather_than_overwrite() {
    let dir = TempDir::new();
    crash_in(dir.path(), "first");
    let (_, logged) = crash_in(dir.path(), "second");
    assert!(logged.contains("Error: first") && logged.contains("Error: second"), "{logged}");
}

// js: crash-log.test.js:73
#[test]
fn the_crash_log_sits_next_to_the_config() {
    let _env = env::scoped(&[("TEAMCLAUDE_CONFIG", Some("/tmp/somewhere/teamclaude.json"))]);
    assert_eq!(get_crash_log_path(), PathBuf::from("/tmp/somewhere/teamclaude-crash.log"));
}

#[test]
fn contained_panics_are_counted_and_the_process_lives() {
    let dir = TempDir::new();
    let (output, logged) = crash_in(dir.path(), "contained");
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        logged.contains("panic in a request handler ===\nError: handler 0\n    at src/crash_log/tests.rs:"),
        "{logged}"
    );
    assert!(logged.contains("crash_child"), "a frame with its name: {logged}");
    assert!(
        logged.contains("panic in a request handler, 10 times by now ===\n    at src/crash_log/tests.rs:"),
        "{logged}"
    );
    assert_eq!(logged.matches("===\n").count(), 2, "{logged}");
    assert_eq!(logged.matches("Error: ").count(), 1, "one stack for the place: {logged}");

    // By the console, whoever has replaced it, and not on the raw stderr under a TUI.
    assert!(!String::from_utf8_lossy(&output.stderr).contains("handler 0"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let said: Vec<&str> = stdout.lines().filter_map(|l| l.split_once("said: ").map(|(_, line)| line)).collect();
    assert_eq!(said.len(), 2, "{stdout}");
    assert!(
        said[0].contains("handler 0; the stack is in ") && said[1].ends_with("has come 10 times by now"),
        "{said:?}"
    );
}

#[test]
fn a_panic_beside_the_runtime_leaves_the_exit_handlers_their_turn() {
    let dir = TempDir::new();
    let (output, logged) = crash_in(dir.path(), "blocking");
    assert_eq!(output.status.code(), Some(1));
    assert!(logged.contains("Error: aside"), "{logged}");
    assert_eq!(dir.read("crash.ended"), "yes");
}
