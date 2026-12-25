//! Signing in to callback.net (`src/callback-auth.js`), whose store carries accounts between installs.
//!
//! An OAuth2 code flow with PKCE whose redirect is `showcode:`: callback.net shows the code on a page of its own and
//! the user pastes it here, so the browser can be on any machine. The token is this install's own and has nothing to
//! do with the pooled accounts: it is kept in a file of its own beside the config.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use serde_json::{Value, json};
use url::Url;
use url::form_urlencoded::Serializer;

use crate::abort::AbortSignal;
use crate::brand::env_var_in;
use crate::clock::now_ms;
use crate::config::{get_config_path, write_json_atomic};
use crate::crypto::{base64url, random_bytes, sha256};
use crate::env;
use crate::error::{Error, Result};
use crate::js::json::quote;
use crate::js::value::number;
use crate::js::{self, truthy};
use crate::oauth::url_with;
use crate::safe_text::safe_line;
use crate::transport::fetch::{FetchOptions, FetchResponse, Redirect, fetch};
use crate::transport::{Headers, parse_url};

/// The application this program signs in as, public by design. `TEAMROUTER_CALLBACK_CLIENT_ID` names another.
pub const CALLBACK_CLIENT_ID: &str = "oaap-l33xry-xwk5-cvjc-b63o-roumhmtu";

const DEFAULT_BASE: &str = "https://www.callback.net";
const REST_PREFIX: &str = "/_special/rest/";
/// Who the user is, and the per-user credential store.
pub const SCOPE: &str = "profile user_credentials";
/// callback.net shows the code and sends it nowhere.
pub const SHOWCODE_REDIRECT: &str = "showcode:";

/// A phisher can start a sign-in, have someone approve it, and ask for the code: with that and the verifier the
/// victim's store is theirs. Only the user can prevent it, so this is said before the URL and at every start of a
/// server that is signed in.
pub const CALLBACK_PHISHING_WARNING: [&str; 5] = [
    "Beware of phishing: only start a callback.net sign-in yourself, from this app",
    "(`teamrouter callback login`), and paste the code callback.net shows only into",
    "that same teamrouter prompt on your own machine. Never give that code to anyone,",
    "and never approve a callback.net link someone sent you: whoever holds the code",
    "gets every account token synced there.",
];

const REQUEST_TIMEOUT_MS: f64 = 45_000.0;
/// An answer is a few hundred bytes.
const MAX_REPLY_BYTES: usize = 1 << 20;
/// An access token this close to its end is renewed before the call: not every endpoint says that a token has lapsed.
const RENEW_AHEAD_MS: f64 = 120_000.0;

/// What a call is made with beside its own parameters.
#[derive(Clone, Debug, Default)]
pub struct CallOptions {
    /// The API's origin; `callback_base` when `None`.
    pub base: Option<String>,
    /// 45 s when `None`.
    pub timeout_ms: Option<f64>,
    /// Resolve with the whole answer (`data` and `paging`), not with `data` alone.
    pub envelope: bool,
}

impl CallOptions {
    fn base(&self) -> Result<String> {
        self.base.clone().map_or_else(callback_base, Ok)
    }

    fn signal(&self) -> AbortSignal {
        AbortSignal::timeout(self.timeout_ms.unwrap_or(REQUEST_TIMEOUT_MS))
    }
}

// What an API error carries (`CallbackApiError`), in `Error::extra`.
const TOKEN: &str = "token";
const CODE: &str = "code";
const TOKEN_EXPIRED: &str = "tokenExpired";
const LOGIN_REQUIRED: &str = "loginRequired";

/// `err.token`: the API's name for the error, such as `error_access_denied`.
pub fn api_error_token(err: &Error) -> Option<&str> {
    err.extra.get(TOKEN).and_then(Value::as_str)
}

/// `err.code`: the API's code, else the HTTP status. `None` for an error that is not the API's.
pub fn api_error_code(err: &Error) -> Option<f64> {
    err.extra.get(CODE).and_then(Value::as_f64)
}

/// `err.loginRequired`: there is no session, or no longer.
pub fn login_required(err: &Error) -> bool {
    err.extra.get(LOGIN_REQUIRED) == Some(&Value::Bool(true))
}

fn token_expired(err: &Error) -> bool {
    err.extra.get(TOKEN_EXPIRED) == Some(&Value::Bool(true))
}

fn with_login_required(mut err: Error) -> Error {
    err.extra.insert(LOGIN_REQUIRED.into(), true.into());
    err
}

/// The origin of the API. An override must be https, or plain http to this machine: the access token goes to whatever
/// it names. One that is set and not acceptable is an error, and never replaced by the default: whoever set it meant
/// another store, and falling back would turn a typo into a leak.
pub fn callback_base() -> Result<String> {
    callback_base_in(&env::var)
}

/// `callback_base` over another environment.
pub fn callback_base_in(get: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    let Some(raw) = env_var_in("CALLBACK_API_BASE", get).filter(|raw| !raw.is_empty()) else {
        return Ok(DEFAULT_BASE.into());
    };
    let url = parse_url(&raw).ok().filter(|url| {
        let host = url.host_str().unwrap_or("");
        let loopback = matches!(host, "localhost" | "[::1]")
            || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
        url.scheme() == "https" || (url.scheme() == "http" && loopback)
    });
    url.map(|url| url.origin().ascii_serialization()).ok_or_else(|| {
        Error::new(format!(
            "refusing to call the credential store: CALLBACK_API_BASE={} must be https:// (plain http:// is allowed for loopback only). Fix or unset it; it is not replaced by {DEFAULT_BASE}, which would receive this install's token",
            quote(&raw)
        ))
    })
}

/// The client id in effect.
pub fn callback_client_id() -> String {
    callback_client_id_in(&env::var)
}

/// `callback_client_id` over another environment.
pub fn callback_client_id_in(get: &dyn Fn(&str) -> Option<String>) -> String {
    let set = env_var_in("CALLBACK_CLIENT_ID", get).filter(|id| !id.is_empty());
    js::trim(set.as_deref().unwrap_or(CALLBACK_CLIENT_ID)).to_string()
}

// ── The stored token ─────────────────────────────────────────

/// Where the token is kept: beside the config.
pub fn get_callback_auth_path() -> PathBuf {
    let config = get_config_path().to_string_lossy().into_owned();
    match config.strip_suffix(".json") {
        Some(stem) => format!("{stem}.callback.json").into(),
        None => format!("{config}.callback").into(),
    }
}

/// The stored token, `None` when this install is not signed in. A damaged file reads as not signed in: signing in
/// again is the repair either way.
///
/// A token is the endpoint's own object (`access_token`, `refresh_token`, `expires_in`, …) with `client_id`, the app
/// it was issued to, `obtained_at`, and `signed_in_at`, which a renewal keeps.
pub fn load_callback_token() -> Result<Option<Value>> {
    let path = get_callback_auth_path();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::fs("open", &path, &err)),
    };
    let token = js::parse_bytes(&bytes).unwrap_or(Value::Null);
    Ok(Some(token).filter(|token| !text(token, "access_token").is_empty()))
}

/// Which sign-in a token belongs to, to tell one session from the next, whoever it signs in as: empty for a token from
/// before sign-ins were dated, `None` for no token.
pub fn callback_session_of(token: Option<&Value>) -> Option<String> {
    token.map(|token| match &token["signed_in_at"] {
        Value::Null => String::new(),
        at => js::string_of(at),
    })
}

pub async fn save_callback_token(token: &Value) -> Result<()> {
    write_json_atomic(&get_callback_auth_path(), token, 2).await
}

/// Forget the stored token; there need not be one.
pub fn clear_callback_token() -> Result<()> {
    let path = get_callback_auth_path();
    match std::fs::remove_file(&path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(Error::fs("unlink", &path, &err)),
        _ => Ok(()),
    }
}

fn text<'a>(token: &'a Value, key: &str) -> &'a str {
    token[key].as_str().unwrap_or("")
}

// ── Calls ────────────────────────────────────────────────────

async fn read_json(res: FetchResponse) -> Result<Value> {
    let too_large = || Error::new("callback.net reply too large");
    let status = res.status;
    if res.header("content-length").is_some_and(|n| js::parse_number(n) > MAX_REPLY_BYTES as f64) {
        return Err(too_large());
    }
    let mut body = res.body;
    let mut read = Vec::new();
    while let Some(chunk) = body.next().await {
        read.extend_from_slice(&chunk?);
        if read.len() > MAX_REPLY_BYTES {
            return Err(too_large());
        }
    }
    js::parse_bytes(&read)
        .map_err(|_| Error::new(format!("callback.net answered HTTP {status} with something that is not JSON")))
}

/// The error an answer describes. The message is the server's, so it is cleaned before it can reach a terminal.
fn api_error(body: &Value, status: u16) -> Error {
    let said = [&body["error"], &body["message"]].into_iter().find(|said| truthy(said)).map(js::string_of);
    let mut err =
        Error::new(safe_line(&said.unwrap_or_else(|| format!("callback.net API error (HTTP {status})")), 200));
    let token = &body["token"];
    // How the platform reports a lapsed access token, and the only way it does.
    let expired = token == "invalid_request_token" && body["extra"] == "token_expired";
    // A private endpoint answers without a session with a redirect to the login page, or with one of these.
    let login = body["result"] == "redirect"
        || token == "error_login_required"
        || token == "error_authentication_required"
        || (token == "invalid_request_token" && !expired);
    if token.is_string() {
        err.extra.insert(TOKEN.into(), token.clone());
    }
    err.extra.insert(CODE.into(), number(body["code"].as_f64().unwrap_or(f64::from(status))));
    err.extra.insert(TOKEN_EXPIRED.into(), expired.into());
    err.extra.insert(LOGIN_REQUIRED.into(), login.into());
    err
}

fn endpoint(base: &str, path: &str) -> Result<Url> {
    parse_url(base)?.join(&format!("{REST_PREFIX}{path}")).map_err(|err| Error::type_error(err.to_string()))
}

/// One call to the platform's API: the `data` of its answer, or the error it reports.
pub async fn callback_api(
    method: &str,
    path: &str,
    params: Option<&Value>,
    access_token: Option<&str>,
    options: &CallOptions,
) -> Result<Value> {
    let mut url = endpoint(&options.base()?, path)?;
    let mut headers = Headers::from([("sec-rest-http", "false"), ("accept", "application/json")]);
    if let Some(token) = access_token.filter(|token| !token.is_empty()) {
        headers.set("authorization", format!("Bearer {token}"));
    }
    let empty = json!({});
    let params = params.filter(|p| truthy(p)).unwrap_or(&empty);
    let body = if matches!(method, "GET" | "HEAD") {
        // The platform reads a GET's parameters from `_` as JSON; paging has query fields of its own.
        let mut rest = params.as_object().cloned().unwrap_or_default();
        for key in ["results_per_page", "page_no"] {
            if let Some(value) = rest.shift_remove(key).filter(|v| !v.is_null()) {
                url.query_pairs_mut().append_pair(key, &js::string_of(&value));
            }
        }
        if !rest.is_empty() {
            url.query_pairs_mut().append_pair("_", &js::stringify(&Value::Object(rest)));
        }
        None
    } else {
        headers.set("content-type", "application/json");
        Some(js::stringify(params).into())
    };
    let request = FetchOptions {
        method: method.into(),
        headers,
        body,
        signal: Some(options.signal()),
        redirect: Redirect::Error,
    };
    let res = fetch(url.as_str(), request).await?;
    let (ok, status) = (res.ok(), res.status);
    let mut body = read_json(res).await?;
    if body["result"] == "success" {
        return Ok(if options.envelope { body } else { body["data"].take() });
    }
    // The OpenID endpoints answer with the bare document; an error always has a `result`.
    if ok && js::is_object(&body) && body.get("result").is_none() {
        return Ok(body);
    }
    Err(api_error(&body, status))
}

/// `OAuth2:token`, a form post answered with a bare token document.
async fn token_request(form: &[(&str, &str)], options: &CallOptions) -> Result<Value> {
    let url = endpoint(&options.base()?, "OAuth2:token")?;
    let request = FetchOptions {
        method: "POST".into(),
        headers: Headers::from([("content-type", "application/x-www-form-urlencoded"), ("accept", "application/json")]),
        body: Some(Serializer::new(String::new()).extend_pairs(form).finish().into()),
        signal: Some(options.signal()),
        redirect: Redirect::Error,
    };
    let res = fetch(url.as_str(), request).await?;
    let (ok, status) = (res.ok(), res.status);
    let mut body = read_json(res).await?;
    if !ok || body["result"] == "error" || body["result"] == "redirect" {
        return Err(api_error(&body, status));
    }
    // Or the usual envelope around it.
    let token = if body["result"] == "success" && truthy(&body["data"]) { body["data"].take() } else { body };
    if text(&token, "access_token").is_empty() {
        return Err(Error::new("callback.net answered the token request without an access token"));
    }
    Ok(token)
}

// ── Signing in ───────────────────────────────────────────────

/// A PKCE pair (RFC 7636, S256).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

pub fn pkce_pair() -> PkcePair {
    let verifier = base64url(random_bytes(32));
    PkcePair { challenge: pkce_challenge(&verifier), verifier }
}

/// The S256 challenge of a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    base64url(sha256(verifier))
}

/// The URL the user opens to approve a sign-in. Made here, so that it is on the API's own origin.
pub fn approval_url(base: &str, client_id: &str, code_challenge: &str) -> String {
    let page = parse_url(base).ok().and_then(|url| url.join("/_rest/OAuth2:auth").ok());
    url_with(
        page.as_ref().map_or(base, Url::as_str),
        &[
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", SHOWCODE_REDIRECT),
            ("scope", SCOPE),
            ("code_challenge", code_challenge),
            ("code_challenge_method", "S256"),
        ],
    )
}

/// `{ ...under, ...over }`.
fn spread(under: &Value, over: Value) -> Value {
    let mut merged = under.as_object().cloned().unwrap_or_default();
    if let Value::Object(over) = over {
        merged.extend(over);
    }
    Value::Object(merged)
}

/// Sign in: the approval URL goes to `on_url`, `read_code` gives the code callback.net showed, and the code buys a
/// token, which is not saved yet. `client_id` is the one in effect when `None`.
pub async fn login_callback<Fut>(
    client_id: Option<&str>,
    options: &CallOptions,
    on_url: impl FnOnce(&str),
    read_code: impl FnOnce() -> Fut,
) -> Result<Value>
where
    Fut: Future<Output = Result<String>>,
{
    let client_id = client_id.map_or_else(callback_client_id, str::to_string);
    let base = options.base()?;
    if client_id.is_empty() {
        return Err(Error::new("no callback.net client id is configured (set TEAMROUTER_CALLBACK_CLIENT_ID)"));
    }
    let PkcePair { verifier, challenge } = pkce_pair();
    on_url(&approval_url(&base, &client_id, &challenge));
    let pasted = read_code().await?;
    let code = js::trim(&pasted);
    if code.is_empty() {
        return Err(Error::new("no authorization code was entered"));
    }
    let form = [
        ("client_id", client_id.as_str()),
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", SHOWCODE_REDIRECT),
        ("code_verifier", &verifier),
    ];
    let token = token_request(&form, &CallOptions { base: Some(base), ..options.clone() }).await?;
    let at = number(now_ms());
    Ok(spread(&token, json!({"client_id": client_id, "obtained_at": at, "signed_in_at": at})))
}

/// Trade the refresh token for a new access token; what the answer does not restate is kept.
pub async fn refresh_callback_token(token: &Value, options: &CallOptions) -> Result<Value> {
    let refresh_token = text(token, "refresh_token");
    if refresh_token.is_empty() {
        return Err(Error::new("the callback.net session has expired and cannot be renewed; sign in again"));
    }
    let stored = text(token, "client_id");
    let client_id = if stored.is_empty() { callback_client_id() } else { stored.to_string() };
    if client_id.is_empty() {
        return Err(Error::new("the stored callback.net token names no client id; sign in again"));
    }
    let form = [("grant_type", "refresh_token"), ("client_id", client_id.as_str()), ("refresh_token", refresh_token)];
    let fresh = token_request(&form, options).await?;
    Ok(spread(&spread(token, fresh), json!({"client_id": client_id, "obtained_at": number(now_ms())})))
}

/// Whether the access token is within `margin_ms` of the end of the lifetime it was issued with. One that states none
/// never is: only the server can say that it has lapsed.
pub fn callback_token_lapsed(token: &Value, at: f64, margin_ms: f64) -> bool {
    let stated = |key: &str| token.get(key).map_or(f64::NAN, js::number_of);
    let (lifetime, issued) = (stated("expires_in"), stated("obtained_at"));
    lifetime.is_finite() && lifetime > 0.0 && issued.is_finite() && at >= issued + lifetime * 1000.0 - margin_ms
}

type Renewal = Shared<LocalBoxFuture<'static, Result<Value>>>;

thread_local! {
    /// The renewal in flight for a refresh token: calls that find it lapsed together share one and do not each spend
    /// it.
    static RENEWING: RefCell<HashMap<String, Renewal>> = RefCell::default();
}

/// Renew the stored token and save what comes back. It runs in a task of its own, to the end of the save: a caller
/// that goes away takes neither the answer nor the file with it.
async fn renew_callback_token(token: &Value, options: &CallOptions) -> Result<Value> {
    let key = text(token, "refresh_token").to_string();
    let pending = RENEWING.with_borrow(|renewing| renewing.get(&key).cloned());
    if let Some(pending) = pending {
        return pending.await;
    }
    let (token, options, done) = (token.clone(), options.clone(), key.clone());
    let task = tokio::task::spawn_local(async move {
        let renewed = async {
            let fresh = refresh_callback_token(&token, &options).await.map_err(|err| {
                // A refresh the server refused is the end of the session. One that never reached it is not.
                let refused = api_error_code(&err).is_some_and(|code| (400.0..500.0).contains(&code));
                if refused { with_login_required(err) } else { err }
            })?;
            save_callback_token(&fresh).await?;
            Ok(fresh)
        };
        let renewed = renewed.await;
        RENEWING.with_borrow_mut(|renewing| renewing.remove(&done));
        renewed
    });
    let renewal: Renewal =
        async move { task.await.unwrap_or_else(|err| Err(Error::new(err.to_string()))) }.boxed_local().shared();
    RENEWING.with_borrow_mut(|renewing| renewing.insert(key, renewal.clone()));
    renewal.await
}

/// A call as the signed-in user. A token near its end is renewed first; one the call finds expired (said so, or
/// refused past its lifetime) is renewed then, and the call repeated; at most one renewal per call. A session that
/// cannot be renewed is an error with `login_required`.
pub async fn callback_call(method: &str, path: &str, params: Option<&Value>, options: &CallOptions) -> Result<Value> {
    let mut token =
        load_callback_token()?.ok_or_else(|| with_login_required(Error::new("not signed in to callback.net")))?;
    let mut renewed = false;
    if !text(&token, "refresh_token").is_empty() && callback_token_lapsed(&token, now_ms(), RENEW_AHEAD_MS) {
        match renew_callback_token(&token, options).await {
            Ok(fresh) => {
                token = fresh;
                renewed = true;
            }
            Err(err) if login_required(&err) => return Err(err),
            // Not reached. The token has a little life left, so the call goes out with it.
            Err(_) => {}
        }
    }
    let call = |token: &Value| {
        let access_token = text(token, "access_token").to_string();
        async move { callback_api(method, path, params, Some(&access_token), options).await }
    };
    let err = match call(&token).await {
        Ok(answer) => return Ok(answer),
        Err(err) => err,
    };
    let refused = matches!(api_error_code(&err), Some(401.0 | 403.0));
    if renewed || !(token_expired(&err) || (refused && callback_token_lapsed(&token, now_ms(), 0.0))) {
        return Err(err);
    }
    call(&renew_callback_token(&token, options).await?).await
}

/// The signed-in user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallbackUser {
    pub id: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
}

/// Who is signed in, from the OpenID endpoint the `profile` scope opens.
pub async fn callback_whoami(options: &CallOptions) -> Result<CallbackUser> {
    let me = callback_call("GET", "OAuth2:me", None, options).await?;
    let field = |key: &str| Some(text(&me, key)).filter(|v| !v.is_empty()).map(|v| safe_line(v, 120));
    Ok(CallbackUser { id: field("sub"), email: field("email"), name: field("name") })
}

/// What a sign-out did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignedOut {
    pub was_signed_in: bool,
    pub revoked: bool,
}

/// Sign out: revoke the token upstream, as far as that can be done, and forget it here in any case.
pub async fn logout_callback(options: &CallOptions) -> Result<SignedOut> {
    let Some(token) = load_callback_token()? else {
        clear_callback_token()?;
        return Ok(SignedOut { was_signed_in: false, revoked: false });
    };
    let access_token = text(&token, "access_token");
    // Revoking the refresh token ends the whole grant; the access token alone would leave a way to another.
    let refresh_token = text(&token, "refresh_token");
    let revoke = json!({"token": if refresh_token.is_empty() { access_token } else { refresh_token }});
    let revoked = callback_api("POST", "OAuth2:revoke", Some(&revoke), Some(access_token), options).await.is_ok();
    clear_callback_token()?;
    Ok(SignedOut { was_signed_in: true, revoked })
}

#[cfg(test)]
mod tests;
