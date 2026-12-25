use super::*;
use crate::{console_error, console_log, console_warn};

type Written = Rc<RefCell<Vec<String>>>;
type Stderr = Rc<dyn Fn(&str)>;

fn sink() -> (Stderr, Written) {
    let written = Written::default();
    let keep = written.clone();
    (Rc::new(move |s| keep.borrow_mut().push(s.to_string())), written)
}

// js: early-log.test.js:16
#[test]
fn output_is_held_in_order_and_the_console_is_restored_on_release() {
    let screen = console::capture();
    let original = console::current();
    let (stderr, written) = sink();
    let early = capture_early_console_to(stderr);
    console_log!("[TeamRouter] Starting on account \"a\"");
    console_error!("[TeamRouter] Refreshing token {}", "for \"a\"");
    console_warn!("careful");
    assert!(screen.lines().is_empty(), "nothing reaches the screen while held");
    assert_eq!(
        early.release(),
        ["[TeamRouter] Starting on account \"a\"", "[TeamRouter] Refreshing token for \"a\"", "careful"]
    );
    let restored = console::current();
    assert!(Rc::ptr_eq(&restored.log, &original.log));
    assert!(Rc::ptr_eq(&restored.error, &original.error));
    assert!(Rc::ptr_eq(&restored.warn, &original.warn));
    assert!(early.release().is_empty(), "a second release hands over nothing");
    drop(early);
    assert!(written.borrow().is_empty(), "the exit flush is disarmed");
}

// js: early-log.test.js:35
#[test]
fn a_process_that_ends_before_the_tui_gets_its_held_lines_on_stderr() {
    let _screen = console::capture();
    let (stderr, written) = sink();
    let early = capture_early_console_to(stderr);
    console_error!("[TeamRouter] Port 3456 is already in use");
    flush_held();
    assert_eq!(*written.borrow(), ["[TeamRouter] Port 3456 is already in use\n"]);
    early.flush_on_exit();
    drop(early);
    assert_eq!(written.borrow().len(), 1, "flushed once");
}

#[test]
fn dropping_an_unreleased_capture_flushes_it() {
    let _screen = console::capture();
    let (stderr, written) = sink();
    {
        let _early = capture_early_console_to(stderr);
        console_log!("x");
    }
    assert_eq!(*written.borrow(), ["x\n"]);
}
