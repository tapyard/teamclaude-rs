//! `teamclaude attach`: the screen over `tui_remote` (`createAttachSession` of `src/tui-remote.js`).

use std::cell::RefCell;
use std::rc::Rc;

use tokio::signal::unix::{SignalKind, signal};

use super::{Pool, Tui, TuiOptions};
use crate::config::LiveConfig;
use crate::error::Error;
use crate::session_titles::SessionTitles;
use crate::tui_remote::{AttachSession, AttachView, RemoteAccountManager, RemoteControl};

impl AttachView for Tui {
    fn add_log(&self, message: &str) {
        Tui::add_log(self, message);
    }

    fn render(&self) {
        Tui::render(self, false);
    }
}

/// The pieces of an attach session.
pub struct Attach {
    pub tui: Rc<Tui>,
    pub am: Rc<RefCell<RemoteAccountManager>>,
    pub session: Rc<AttachSession>,
}

impl Attach {
    pub fn start(&self) {
        self.tui.start();
        self.session.start();
    }

    pub fn stop(&self) {
        self.session.stop();
    }
}

/// The options of an attached screen: nothing that writes config is reachable, a reload and a switch are requests.
pub fn attach_options(
    control: &Rc<RemoteControl>,
    am: &Rc<RefCell<RemoteAccountManager>>,
    config: LiveConfig,
    on_quit: Rc<dyn Fn()>,
) -> TuiOptions {
    // Titles come from this machine's sessions; against another host the ids stay short ids.
    let titles = SessionTitles::new(&config.borrow()["sessionTitles"]);
    let reload = control.clone();
    let switch = control.clone();
    TuiOptions {
        remote: true,
        session_titles: Some(titles),
        apply_switch: Some(Rc::new(move |name| {
            let control = switch.clone();
            Box::pin(async move { control.switch_account(&name).await })
        })),
        ..TuiOptions::new(
            Pool::Remote(am.clone()),
            config,
            Rc::new(|| Box::pin(async { Err(Error::new("attach mode cannot write config")) })),
            Rc::new(move || {
                let control = reload.clone();
                Box::pin(async move { control.reload().await })
            }),
            on_quit,
        )
    }
}

/// Wire a screen to a remote server: polling, the control actions and quit. `options` may still be changed by
/// `adjust` (a test gives its own terminal).
pub fn create_attach_session(
    control: Rc<RemoteControl>,
    config: LiveConfig,
    on_quit: Rc<dyn Fn()>,
    poll_ms: Option<f64>,
    adjust: impl FnOnce(&mut TuiOptions),
) -> Attach {
    let am = Rc::new(RefCell::new(RemoteAccountManager::new()));
    let session: Rc<RefCell<Option<std::rc::Weak<AttachSession>>>> = Rc::default();
    let quitting = session.clone();
    let quit = Rc::new(move || {
        if let Some(session) = quitting.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
            session.stop();
        }
        on_quit();
    });
    let mut options = attach_options(&control, &am, config, quit);
    adjust(&mut options);
    let tui = Tui::new(options);
    let polling = AttachSession::new(control, am.clone(), tui.clone(), poll_ms);
    session.replace(Some(Rc::downgrade(&polling)));
    Attach { tui, am, session: polling }
}

/// The `attach` command from the first status on: draw until the operator quits, or a signal asks to stop.
pub async fn run_attach(control: Rc<RemoteControl>, config: LiveConfig, first: &serde_json::Value) {
    let quit = Rc::new(tokio::sync::Notify::new());
    let notify = quit.clone();
    let attach = create_attach_session(control, config, Rc::new(move || notify.notify_one()), None, |_| {});
    // The status just fetched is the first frame, or the screen would open disconnected and empty.
    attach.am.borrow_mut().apply_status(first);
    attach.start();
    let listen = |kind| signal(kind).ok();
    let (mut term, mut hup, mut int) =
        (listen(SignalKind::terminate()), listen(SignalKind::hangup()), listen(SignalKind::interrupt()));
    let stopped = async |signal: &mut Option<tokio::signal::unix::Signal>| match signal {
        Some(signal) => _ = signal.recv().await,
        None => std::future::pending().await,
    };
    tokio::select! {
        () = quit.notified() => {}
        () = stopped(&mut term) => {}
        () = stopped(&mut hup) => {}
        () = stopped(&mut int) => {}
    }
    attach.stop();
    if attach.tui.is_running() {
        attach.tui.stop();
    }
}
