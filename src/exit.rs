//! `process.on('exit', …)`: what has to happen on this side of every way out of the program.
//!
//! The end of `main`, a second signal and a crash all leave without unwinding, so nothing may rest on `Drop` there.
//! Handlers belong to the thread that registered them, the program's one runtime thread. A crash of another thread is
//! therefore handed to that one to end.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::thread::ThreadId;
use std::time::Duration;

use tokio::sync::Notify;

type Handler = Box<dyn FnOnce()>;

thread_local! {
    static HANDLERS: RefCell<Vec<Handler>> = const { RefCell::new(Vec::new()) };
}

/// The thread that runs `until_told`.
static OWNER: OnceLock<ThreadId> = OnceLock::new();
/// Another thread crashed.
static CRASHED: Notify = Notify::const_new();
/// How long the owner has to end the process before the crashed thread does. It may be what hangs.
const HANDOVER: Duration = Duration::from_secs(2);

/// Run `handler` when the process ends. It must not wait for anything.
pub fn on_exit(handler: impl FnOnce() + 'static) {
    HANDLERS.with_borrow_mut(|all| all.push(Box::new(handler)));
}

/// Run what was registered, once.
pub fn run_handlers() {
    // A crash can come from anywhere, a handler being registered included.
    let handlers = HANDLERS.with(|all| all.try_borrow_mut().map(|mut all| std::mem::take(&mut *all)));
    for handler in handlers.into_iter().flatten() {
        handler();
    }
}

/// Run the program on this thread, which from now on is the one that ends the process: its exit code, 1 when another
/// thread crashed first.
pub async fn until_told(program: impl Future<Output = i32>) -> i32 {
    let _ = OWNER.set(std::thread::current().id());
    tokio::select! {
        biased;
        () = CRASHED.notified() => {
            run_handlers();
            1
        }
        code = program => code,
    }
}

/// End the process after a crash, with the handlers run by the thread they belong to.
pub fn after_crash(code: i32) {
    if OWNER.get().is_some_and(|owner| *owner != std::thread::current().id()) {
        CRASHED.notify_one();
        std::thread::sleep(HANDOVER);
    }
    run_handlers();
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    #[test]
    fn handlers_run_once_in_order() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        for i in 0..2 {
            let seen = seen.clone();
            on_exit(move || seen.borrow_mut().push(i));
        }
        run_handlers();
        run_handlers();
        assert_eq!(*seen.borrow(), [0, 1]);
    }
}
