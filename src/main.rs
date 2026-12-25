//! `teamrouter`, called `teamclaude` before 0.2.0; the file works under any name.

use std::time::Duration;

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use teamrouter::cli::{Args, main as cli_main};
use teamrouter::transport::net::LOOKUPS_AT_ONCE;
use teamrouter::{config, exit};

/// Threads for blocking work (name resolution, request logs, key generation). Few, and short-lived: each costs memory,
/// and the server has one core. Lookups get half of them; what saves the config and the state has threads of its own.
const BLOCKING_THREADS: usize = 2 * LOOKUPS_AT_ONCE;

/// How long the end of the process waits for blocking work that has begun (a request log), and for a save.
const LAST_WORK: Duration = Duration::from_millis(200);
const LAST_SAVE: Duration = Duration::from_secs(5);

/// Every connection takes a descriptor or two, and a shell or a service often allows 1024. Node raises its soft limit to
/// the hard one at every start, and its children (`claude`, oxinfer) inherit that; so here.
fn raise_open_files_limit() {
    let limit = getrlimit(Resource::Nofile);
    if limit.current != limit.maximum {
        let _ = setrlimit(Resource::Nofile, Rlimit { current: limit.maximum, ..limit });
    }
}

fn main() {
    raise_open_files_limit();
    let args = Args::new(std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(BLOCKING_THREADS)
        .thread_keep_alive(Duration::from_secs(5))
        .build_local(tokio::runtime::LocalOptions::default());
    let code = match runtime {
        Ok(runtime) => {
            let code = runtime.block_on(exit::until_told(cli_main(args)));
            // Dropping it would wait for a lookup that hangs.
            runtime.shutdown_timeout(LAST_WORK);
            code
        }
        Err(err) => {
            eprintln!("cannot start: {err}");
            1
        }
    };
    exit::run_handlers();
    config::finish_saves(LAST_SAVE);
    // Not a return: whatever still runs in the background must not hold the process open, as in the sample.
    std::process::exit(code);
}
