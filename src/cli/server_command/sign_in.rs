//! `l` in the TUI: sign the chosen account's provider in from inside the running server (`src/index.js`, 908–941).

use std::rc::Rc;

use super::super::login::{Saving, Upserted, upsert_codex_account, upsert_oauth_account};
use super::Parts;
use crate::account_manager::AccountRef;
use crate::codex_auth::{CodexLoginOptions, start_codex_login};
use crate::error::Result;
use crate::login_flow::{LoginPrompt, LoginProvider, PANEL_LOGIN_TIMEOUT_MS, is_remote_session, open_browser};
use crate::oauth::{OAuthLoginOptions, start_oauth_login};
use crate::provider::{Provider, provider_of};
use crate::tui::{LoginOutcome, LoginRequest};

impl Parts {
    /// The save of the command line: the account the *browser* signed in as gets the tokens, whichever row was picked.
    /// A refusal is an error and a line in the activity pane, never the end of the proxy, and the reload is in this
    /// process. The panel shows the link and takes the paste.
    pub async fn sign_in(self: &Rc<Self>, account: &AccountRef, request: LoginRequest) -> Result<Option<LoginOutcome>> {
        let LoginRequest { signal, on_prompt } = request;
        let remote = is_remote_session();
        let prompt = |provider, url: &str, listening, note, submit| {
            on_prompt(LoginPrompt { provider, url: url.into(), remote, listening, note, submit });
        };
        let Upserted { name, action } = if account.with(provider_of) == Provider::Codex {
            // It listens on 1455 on a remote session too: `ssh -L 1455:localhost:1455` reaches it from the laptop.
            let options = CodexLoginOptions {
                signal: Some(signal.clone()),
                timeout_ms: PANEL_LOGIN_TIMEOUT_MS,
                ..CodexLoginOptions::default()
            };
            let flow = start_codex_login(options).await;
            if !remote && !signal.aborted() {
                open_browser(&flow.url);
            }
            let note = flow.listen_error.map(|err| err.message.clone());
            prompt(LoginProvider::Codex, &flow.url, flow.listening, note, flow.submit);
            upsert_codex_account(None, &flow.credentials.await?, None, false).await?
        } else {
            // Without a browser on this machine nobody could come back to a listener on loopback.
            let options = OAuthLoginOptions {
                loopback: !remote,
                signal: Some(signal.clone()),
                timeout_ms: PANEL_LOGIN_TIMEOUT_MS,
                ..OAuthLoginOptions::default()
            };
            let flow = start_oauth_login(options).await?;
            if let Some(url) = flow.browser_url.as_deref().filter(|_| !signal.aborted()) {
                open_browser(url);
            }
            prompt(LoginProvider::Claude, &flow.url, flow.browser_url.is_some(), None, flow.submit);
            let saving = Saving { fatal: false, notify: false };
            upsert_oauth_account(None, flow.tokens.await?, "login", None, false, saving).await?
        };
        self.reload().await?;
        Ok(Some(LoginOutcome { name, action: action.into() }))
    }
}
