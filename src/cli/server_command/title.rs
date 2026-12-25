//! The active account in the terminal's title (`src/index.js`, 4319–4359).

use std::cell::Cell;
use std::io::IsTerminal;
use std::rc::Rc;

use crate::account_manager::AccountManager;
use crate::brand::env_var;
use crate::clock::{self, Timer};
use crate::terminal_title::{TITLE_STACK_POP, TITLE_STACK_PUSH, format_terminal_title, title_sequence};

const POLL_MS: f64 = 2_000.0;

/// Keeps the title until stopped.
#[derive(Clone)]
pub struct TerminalTitle(Option<Rc<Title>>);

struct Title {
    write: Box<dyn Fn(&str)>,
    timer: Timer,
    stopped: Cell<bool>,
}

fn title_of(manager: &AccountManager) -> String {
    let accounts = manager.list();
    let index = usize::try_from(manager.current_index.get()).unwrap_or(0).min(accounts.len().saturating_sub(1));
    format_terminal_title(index, accounts.len(), accounts.get(index).map(|a| a.name()).as_deref())
}

/// Show the active account and follow it. Only on a terminal, never into a pipe or a journal; `TEAMCLAUDE_NO_TITLE`
/// turns it off. `write` reaches the terminal, in order with whatever else is written there.
pub fn start_terminal_title_updater(
    manager: &Rc<AccountManager>,
    write: impl Fn(&str) + Clone + 'static,
) -> TerminalTitle {
    if !std::io::stdout().is_terminal() || env_var("NO_TITLE").is_some_and(|v| !v.is_empty()) {
        return TerminalTitle(None);
    }
    let mut last = title_of(manager);
    // The title the shell had is kept by the terminal until `stop`.
    write(&format!("{TITLE_STACK_PUSH}{}", title_sequence(&last)));
    let (manager, out) = (manager.clone(), write.clone());
    let timer = clock::set_interval(POLL_MS, move || {
        let title = title_of(&manager);
        if title != last {
            out(&title_sequence(&title));
            last = title;
        }
    });
    let title = TerminalTitle(Some(Rc::new(Title { write: Box::new(write), timer, stopped: Cell::new(false) })));
    let backstop = title.clone();
    crate::exit::on_exit(move || backstop.stop());
    title
}

impl TerminalTitle {
    /// Give the terminal its own title back.
    pub fn stop(&self) {
        let Some(title) = &self.0 else { return };
        if !title.stopped.replace(true) {
            title.timer.clear();
            (title.write)(TITLE_STACK_POP);
        }
    }
}
