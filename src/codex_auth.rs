//! Codex (OpenAI) credentials (`src/codex-auth.js`).
//!
//! The Codex CLI keeps its ChatGPT login in `~/.codex/auth.json`: a token pair and the id of the account the token is
//! scoped to, which OpenAI wants in a header. A refresh is an ordinary OAuth grant with the CLI's own client id, and
//! spends the refresh token: see the note on dropped futures in `oauth.rs`.

use std::rc::Rc;

use futures_util::future::{LocalBoxFuture, Shared};
use serde_json::{Value, json};

use crate::abort::{AbortController, AbortSignal};
use crate::account_routing::RoutingProxy;
use crate::clock::now_ms;
use crate::config::home_dir;
use crate::console_log;
use crate::error::{Error, Result};
use crate::js::string::base64_decode_lenient;
use crate::js::{self, truthy};
use crate::login_flow::{
    CodeRace, LOGIN_TIMEOUT_MS, PasteInput, PastePrompt, RaceOptions, SubmitFn, open_browser, paste_from_terminal,
};
use crate::oauth::{
    CodeSettle, Credentials, LoginSecrets, RefreshOptions, answer_bad_request, answer_not_found, answer_page,
    callback_url, detached, expand_home, has_state, origin_and_path, provider_error, query_param,
    read_credentials_file, refresh_timeout_ms, token_pair_from_response, url_with,
};
use crate::refresh_token_expiry::Tokens;
use crate::safe_text::{safe_line, sanitize_text};
use crate::transport::{Headers, Request, Response, Server, parse_url};
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};
use crate::upstream_proxy::has_scheme;

pub const DEFAULT_CODEX_CREDENTIALS_PATH: &str = "~/.codex/auth.json";

const TOKEN_ENDPOINT: &str = "https://auth.openai.com/oauth/token";
const AUTHORIZE_ENDPOINT: &str = "https://auth.openai.com/oauth/authorize";
/// Adding `api` is refused: what this client is given is a ChatGPT credential.
const SCOPES: &str = "openid profile email offline_access";
/// OpenAI has one fixed redirect registered for this client, so the listener cannot take any other port.
const CALLBACK_PORT: u16 = 1455;
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
/// The Codex CLI's client: the one the user already consented to.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// The claims of a JWT, unverified; they only label an account. `Null` when it is not one.
fn decode_jwt_claims(token: &Value) -> Value {
    let parts: Vec<&str> = token.as_str().unwrap_or("").split('.').collect();
    match parts[..] {
        [_, claims, _] => js::parse_bytes(&base64_decode_lenient(claims)).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

/// The fields an import sets. As with `oauth::IMPORTED_FIELDS`, one that is absent from the credentials is to be taken
/// off a record they are laid over.
pub const IMPORTED_FIELDS: [&str; 6] = ["accessToken", "refreshToken", "accountId", "email", "planType", "userId"];

/// Which ChatGPT account a token answer or file is for; `stored` is the account id kept beside the token.
fn add_identity(creds: &mut Value, id_token: &Value, stored: &Value) {
    let claims = decode_jwt_claims(id_token);
    let auth = &claims["https://api.openai.com/auth"];
    let or = |a: &'_ Value, b: &'_ Value| if truthy(a) { a.clone() } else { b.clone() };
    for (key, value) in [
        // The claim is what the server itself issued.
        ("accountId", or(&auth["chatgpt_account_id"], stored)),
        ("email", claims["email"].clone()),
        ("planType", auth["chatgpt_plan_type"].clone()),
        ("userId", or(&auth["chatgpt_user_id"], &auth["user_id"])),
    ] {
        if !value.is_null() {
            creds[key] = value;
        }
    }
}

/// Read a Codex login from its file: the credentials, and `email` and `planType` when the id token has them, which
/// only name the account.
pub fn import_codex_credentials(path: &str, home: Option<&std::path::Path>) -> Result<Value> {
    let home = home.map_or_else(home_dir, std::path::Path::to_path_buf);
    let raw = read_credentials_file(&expand_home(path, &home))?;
    let tokens = &raw["tokens"];
    let mut creds = json!({});
    for (key, source) in [("accessToken", "access_token"), ("refreshToken", "refresh_token")] {
        if let Some(value) = tokens.get(source) {
            creds[key] = value.clone();
        }
    }
    add_identity(&mut creds, &tokens["id_token"], &tokens["account_id"]);
    Ok(creds)
}

fn post(body: &Value, routing: Option<RoutingProxy>, signal: Option<AbortSignal>) -> UpstreamOptions {
    UpstreamOptions {
        method: "POST".into(),
        headers: Headers::from([("content-type", "application/json"), ("accept", "application/json")]),
        body: Some(js::stringify(body).into()),
        signal,
        routing,
        ..UpstreamOptions::default()
    }
}

/// Exchange a Codex refresh token for a new access token; the old refresh token is kept when no new one is issued. The
/// error of a refusal has the status and no `grantRefused`: the body is not read, so the status alone decides
/// (`oauth::is_refresh_rejection`).
pub async fn refresh_codex_token(refresh_token: &str, options: RefreshOptions) -> Result<Tokens> {
    let timeout_ms = options.budget_ms.unwrap_or(f64::INFINITY).min(refresh_timeout_ms());
    if timeout_ms.is_nan() || timeout_ms <= 0.0 {
        return Err(Error::new("Codex token refresh ran out of time"));
    }
    let body = json!({"grant_type": "refresh_token", "refresh_token": refresh_token, "client_id": CLIENT_ID});
    let endpoint = options.endpoint.as_deref().unwrap_or(TOKEN_ENDPOINT);
    let request = post(&body, options.routing, Some(AbortSignal::timeout(timeout_ms)));
    let res = proxy_fetch(endpoint, request).await?;
    if !res.ok() {
        let status = res.status;
        let text = res.text().await?;
        return Err(Error::new(format!("Codex token refresh failed ({status}): {text}")).with_status(status));
    }
    token_pair_from_response(&res.json().await?, Some(refresh_token), now_ms())
}

// ── Signing in ───────────────────────────────────────────────

/// The authorization URL of a login. The client is public, so the exchange is bound to a PKCE verifier. The last three
/// parameters are the Codex CLI's own; the first of them puts the account id into the id token.
pub fn build_codex_auth_url(state: &str, code_challenge: &str) -> String {
    url_with(
        AUTHORIZE_ENDPOINT,
        &[
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT_URI),
            ("scope", SCOPES),
            ("code_challenge", code_challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "codex_cli_rs"),
        ],
    )
}

/// What is needed to trade a code for tokens.
#[derive(Clone, Debug)]
pub struct CodexExchange {
    pub code: String,
    pub code_verifier: String,
    /// The proxy of the account about to be added.
    pub routing: Option<RoutingProxy>,
}

/// Trades a code for credentials; replaced in tests.
pub type CodexExchangeFn = Rc<dyn Fn(CodexExchange) -> LocalBoxFuture<'static, Result<Value>>>;

/// Trade an authorization code for tokens.
pub async fn exchange_codex_code(exchange: CodexExchange) -> Result<Value> {
    let body = json!({
        "grant_type": "authorization_code",
        "code": exchange.code,
        "client_id": CLIENT_ID,
        "redirect_uri": REDIRECT_URI,
        "code_verifier": exchange.code_verifier,
    });
    let res = proxy_fetch(TOKEN_ENDPOINT, post(&body, exchange.routing, None)).await?;
    if !res.ok() {
        let status = res.status;
        return Err(Error::new(format!("Codex token exchange failed ({status}): {}", res.text().await?)));
    }
    credentials_from_token_response(&res.json().await?)
}

/// A token answer in the shape `import_codex_credentials` returns.
pub fn credentials_from_token_response(data: &Value) -> Result<Value> {
    let mut creds = token_pair_from_response(data, None, now_ms())?.to_value();
    add_identity(&mut creds, &data["id_token"], &Value::Null);
    Ok(creds)
}

/// The request handler of the login callback. As with the Claude one, a request without this login's state is refused
/// first and settles nothing.
pub(crate) fn answer_codex_callback(req: &Request, res: &Response, state: &str, settle: &CodeSettle) {
    let Some(url) = callback_url(req) else { return answer_bad_request(res) };
    if url.path() != "/auth/callback" {
        return answer_not_found(res);
    }
    if !has_state(&url, state, res) {
        return;
    }
    let failure = match (query_param(&url, "error"), query_param(&url, "code")) {
        (None, Some(code)) => {
            answer_page(res, 200, "Signed in", "You can close this tab and return to the terminal.");
            return settle.settle(Ok(code));
        }
        (None, None) => "OAuth callback carried no code".to_string(),
        (Some(error), _) => {
            let description = query_param(&url, "error_description").unwrap_or_default();
            let text = format!("OAuth error: {} {}", safe_line(&error, 80), safe_line(&description, 200));
            js::trim(&text).to_string()
        }
    };
    answer_page(res, 200, "Authentication failed", "You can close this tab.");
    settle.settle(Err(Error::new(failure)));
}

/// The code in the address a browser was left on, `None` for an empty paste.
///
/// OpenAI redirects this client only to this machine's port 1455, so a browser elsewhere lands on a page that does not
/// load, with the code and the state in its address bar. The state must be there and be this login's, and is checked
/// before an `error` is reported, or any address could put words in the provider's mouth.
pub fn parse_codex_callback(input: &str, expected_state: &str) -> Result<Option<String>> {
    let text = js::trim(input);
    if text.is_empty() {
        return Ok(None);
    }
    let url = parse_url(&if has_scheme(text) { text.to_string() } else { format!("http://{text}") }).ok();
    // The TUI puts it on the clipboard, so it is the likeliest wrong paste.
    if url.as_ref().is_some_and(|url| origin_and_path(url) == AUTHORIZE_ENDPOINT) {
        return Err(Error::new(
            "That is the sign-in link itself. Open it in a browser, sign in, and paste the address the browser ends up on",
        ));
    }
    let param = |name| url.as_ref().and_then(|url| query_param(url, name));
    let (code, error) = (param("code"), param("error"));
    let Some(url) = url.as_ref().filter(|_| code.is_some() || error.is_some()) else {
        return Err(Error::new(format!(
            "That is not the sign-in address. Paste the whole address the browser was sent to; it starts {REDIRECT_URI}?code="
        )));
    };
    match param("state") {
        None => {
            return Err(Error::new(
                "That address has no state. Paste the whole address from the browser, not only the code",
            ));
        }
        Some(state) if state != expected_state => {
            return Err(Error::new(
                "That address is from a different sign-in attempt (the state does not match). Open this link again and paste the new address",
            ));
        }
        Some(_) => {}
    }
    match error {
        Some(error) => Err(Error::new(format!("OpenAI refused the sign-in: {}", provider_error(url, &error)))),
        None => Ok(code),
    }
}

/// The callback listener, or why there is none.
pub struct CodexListener {
    pub server: Option<Server>,
    pub code: Option<LocalBoxFuture<'static, Result<String>>>,
    pub error: Option<Error>,
}

/// Listen for the browser on loopback. A port that cannot be had does not end the login: the pasted address completes
/// it the same way. `ssh -L 1455:localhost:1455` arrives here as a local connection.
pub async fn listen_for_callback(port: u16, expected_state: &str) -> CodexListener {
    let (settle, code) = CodeSettle::new();
    let state = expected_state.to_string();
    let server = Server::from_fn(move |req, res| {
        answer_codex_callback(&req, &res, &state, &settle);
        std::future::ready(())
    });
    match server.listen(port, "127.0.0.1").await {
        Ok(_) => CodexListener { server: Some(server), code: Some(code), error: None },
        Err(err) => {
            let error = if err.is("EADDRINUSE") {
                Error::new(format!("Port {port} is in use (a running `codex login` holds it)"))
            } else {
                err
            };
            CodexListener { server: None, code: None, error: Some(error) }
        }
    }
}

/// How a Codex sign-in is started.
pub struct CodexLoginOptions {
    pub routing: Option<RoutingProxy>,
    /// Cancels the wait and closes the listener.
    pub signal: Option<AbortSignal>,
    /// 0 waits for ever.
    pub timeout_ms: f64,
    /// Where to listen; another port is for tests, as the redirect always names 1455.
    pub port: u16,
    pub exchange: Option<CodexExchangeFn>,
}

impl Default for CodexLoginOptions {
    fn default() -> Self {
        Self { routing: None, signal: None, timeout_ms: LOGIN_TIMEOUT_MS, port: CALLBACK_PORT, exchange: None }
    }
}

/// A started sign-in.
pub struct CodexLogin {
    pub url: String,
    pub listening: bool,
    pub listen_error: Option<Error>,
    pub submit: SubmitFn,
    pub settled: Shared<LocalBoxFuture<'static, ()>>,
    pub credentials: Credentials,
}

/// Start a Codex sign-in and hand back what finishing it needs. The listener is always tried, and `submit` takes the
/// address the browser was left on; the first of the two is exchanged. Opening a browser is the caller's decision.
pub async fn start_codex_login(options: CodexLoginOptions) -> CodexLogin {
    let CodexLoginOptions { routing, signal, timeout_ms, port, exchange } = options;
    let secrets = LoginSecrets::new();
    let url = build_codex_auth_url(&secrets.state, &secrets.challenge);
    let CodexListener { server, code, error } = listen_for_callback(port, &secrets.state).await;
    let listening = server.is_some();
    let state = secrets.state;
    let race = CodeRace::new(RaceOptions {
        listener: code,
        parse: Box::new(move |text| parse_codex_callback(text, &state)),
        signal,
        timeout_ms,
        on_settle: Box::new(move || {
            if let Some(server) = server {
                server.close();
            }
        }),
    });
    let (submit, settled) = race.handles();
    let exchange = exchange.unwrap_or_else(|| Rc::new(|args| Box::pin(exchange_codex_code(args))));
    let credentials = detached(async move {
        let code = race.result().await?;
        exchange(CodexExchange { code, code_verifier: secrets.verifier, routing }).await
    });
    CodexLogin { url, listening, listen_error: error, submit, settled, credentials }
}

/// `teamclaude login --codex`. The browser is opened unless `no_browser` says not to. On a terminal the address the
/// browser lands on can be pasted as well, which also keeps the login going when port 1455 is taken; without one a
/// taken port ends it, since nothing else could complete it.
pub async fn login_codex(no_browser: bool, routing: Option<RoutingProxy>, input: PasteInput) -> Result<Value> {
    let controller = AbortController::new();
    let options = CodexLoginOptions { routing, signal: Some(controller.signal()), ..CodexLoginOptions::default() };
    let flow = start_codex_login(options).await;
    if let Some(err) = &flow.listen_error {
        let why = sanitize_text(&err.message);
        if !input.is_tty {
            controller.abort();
            return Err(Error::new(format!(
                "{why}. OpenAI only accepts {REDIRECT_URI} for this client, so close whatever holds the port and retry."
            )));
        }
        console_log!("{why}, so the browser cannot hand the sign-in back here. Paste the address instead, as below.");
    }
    if no_browser {
        console_log!("Open this URL to sign in (on any device):\n{}", flow.url);
    } else {
        console_log!("Opening browser for OpenAI sign-in...");
        open_browser(&flow.url);
        console_log!("If it did not open, visit:\n{}", flow.url);
    }
    if input.is_tty {
        console_log!(
            "\nIn a browser on another machine, the sign-in ends on a {REDIRECT_URI} page that does not load."
        );
        console_log!("Copy that page's address from the address bar and paste it here.");
        let prompt = if flow.listening {
            "Paste the address here (or wait for the browser): "
        } else {
            "Paste the address here: "
        };
        paste_from_terminal(PastePrompt {
            submit: flow.submit,
            settled: flow.settled,
            prompt: prompt.into(),
            on_end: Box::new(move || controller.abort()),
            input,
            output: None,
        });
    }
    flow.credentials.await
}

#[cfg(test)]
mod tests;
