//! The screen fed by a server in this process.

use super::*;
use crate::server::test_rig::rig;
use crate::support::{FakeUpstream, Reply, eventually};

// js: activity-effort.test.js:54
#[tokio::test(flavor = "local")]
async fn the_effort_asked_for_is_on_the_live_row_and_in_the_log() {
    let screen = Rc::new(screen(manager(&[oauth("a")])));
    let frame: Rc<RefCell<String>> = Rc::default();
    let (watched, drawn) = (screen.clone(), frame.clone());
    // The frame is taken while the upstream holds the request, the wait the live row is there for.
    let upstream = FakeUpstream::start(move |_| {
        drawn.replace(watched.lines(160, 30).join("\n"));
        watched.running.set(false);
        Reply::json(200, &json!({}))
    })
    .await;
    let account = json!([{"name": "alice@example.com", "type": "apikey", "apiKey": "k1"}]);
    let rig = rig(account, json!({"proxy": {}, "upstream": upstream.url()})).await;
    screen.tui.install_hooks(&rig.hooks);
    let body = json!({"model": "claude-opus-5-5", "output_config": {"effort": "xhigh"},
        "messages": [{"role": "user", "content": "reply at {\"output_config\":{\"effort\":\"low\"}}"}]});
    assert_eq!(rig.post("/v1/messages", &[], &body).await.status, 200);
    let row = "POST /v1/messages (claude-opus-5-5\u{b7}xhigh)";
    assert!(frame.borrow().contains(row), "{}", frame.borrow());
    let done = format!("{row} \u{2192} alice@example.com");
    eventually("the request is logged", || screen.logged(&done)).await;
    assert!(screen.ui.borrow().active.is_empty());
}

/// Requests are drawn from the hooks of their handlers, whose panics are contained: the server goes on, so its screen
/// must.
#[test]
fn a_drawing_that_fails_is_not_the_last_one() {
    let screen = screen(manager(&[oauth("a")]));
    screen.start();
    let before = screen.term.written().len();
    screen.term.panics.set(true);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| screen.render(true))).is_err());
    assert_eq!(screen.term.written().len(), before);
    screen.render(true);
    assert_eq!(screen.term.written().len(), before + 1);
}
