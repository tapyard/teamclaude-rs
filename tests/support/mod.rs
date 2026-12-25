//! Test support, compiled into the unit tests of the library (as `crate::support`) and into every test binary
//! under `tests/` (as `mod support`). It names the library `teamrouter` in both.
//!
//! - `upstream`: a scriptable HTTP server over a raw socket, not built on the code under test;
//! - `raw`: a raw client connection, and one-line requests;
//! - `proxies`: CONNECT, SOCKS5 and SOCKS4 proxies that record what they were asked;
//! - `published`: crates.io and the GitHub release, for the updater;
//! - `temp`: a temporary directory, and a HOME made of one;
//! - `spawn`: the real program as a child process on a port of its own.
#![allow(dead_code, unused_imports, reason = "every test binary uses its own part of this")]
#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a failure here is a failed test")]

pub mod proxies;
pub mod published;
pub mod raw;
pub mod spawn;
pub mod temp;
pub mod upstream;

pub use proxies::{ConnectProxy, Socks4Proxy, Socks5Proxy};
pub use raw::{RawClient, RawResponse, get, post, send};
pub use spawn::{ServerProcess, SpawnOptions, spawn_server};
pub use temp::{TempDir, TempHome, runnable};
pub use upstream::{FakeUpstream, Received, Reply};

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;

use tokio::sync::Notify;

/// What the Node program says in the words of this one: its lines and texts have the name up to 0.1.0. For recordings of it.
pub fn renamed(text: &str) -> String {
    text.replace("TeamClaude", "TeamRouter").replace("teamclaude ", "teamrouter ")
}

/// A point a stub waits at until the test says to go on (`test-helpers/gate.js`). The order of events is then the
/// test's to state, where a sleep only makes it likely.
#[derive(Clone, Default)]
pub struct Gate(Rc<(Cell<bool>, Notify)>);

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&self) {
        self.0.0.set(true);
        self.0.1.notify_waiters();
    }

    pub fn is_open(&self) -> bool {
        self.0.0.get()
    }

    pub async fn opened(&self) {
        loop {
            let notified = self.0.1.notified();
            if self.is_open() {
                return;
            }
            notified.await;
        }
    }
}

/// Wait until `condition` holds. For a state that has no event to await; the bound is only there so that a
/// failure is reported as one.
pub async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    for _ in 0..3000 {
        if condition() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("never happened: {what}");
}

/// Fail a test that hangs instead of blocking the run; generous, since the machine may be busy.
pub async fn within<F: Future>(what: &str, future: F) -> F::Output {
    match tokio::time::timeout(std::time::Duration::from_secs(30), future).await {
        Ok(output) => output,
        Err(_) => panic!("timed out: {what}"),
    }
}

/// Let `ms` go by on tokio's clock at once.
///
/// For a stretch with nothing on the network. A paused clock jumps to the next timer whenever the runtime is idle,
/// and waiting for a socket is idle: `start_paused` in a test with real sockets makes its deadlines fire at random.
pub async fn pass_time(ms: f64) {
    tokio::time::pause();
    teamrouter::clock::sleep(ms).await;
    tokio::time::resume();
}

/// A port nothing listens on, below the range the kernel hands out for port 0: one of that range could be given to the
/// stub of another test a moment later, which would then answer for this one's dead upstream, or keep a server from
/// coming back on its own port. Each process walks the range from a place of its own.
pub async fn closed_port() -> u16 {
    use std::sync::atomic::{AtomicU32, Ordering};
    const FIRST: u32 = 10_000;
    const COUNT: u32 = 22_000;
    static TAKEN: AtomicU32 = AtomicU32::new(0);
    loop {
        let step = TAKEN.fetch_add(1, Ordering::Relaxed);
        let port = (FIRST + (std::process::id().wrapping_mul(7919) + step) % COUNT) as u16;
        if tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_ok() {
            return port;
        }
    }
}
