//! Claude's OAuth (`src/oauth.js`): importing credentials, refreshing tokens, profile and usage, signing in.
//!
//! A refresh token is spent the moment the endpoint answers. In Rust a dropped future is a cancelled one, where a
//! JS promise runs on: whoever calls `refresh_access_token` runs it, and the save of what it returns, in a task of its
//! own, so that nobody who only waits for it can take the answer away. The sign-ins here do that themselves.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use url::Url;

use crate::abort::{AbortController, AbortSignal};
use crate::account_manager::{Spend, WindowReading};
use crate::account_refusal::anthropic_link;
use crate::account_routing::RoutingProxy;
use crate::brand::env_number;
use crate::clock::{self, monotonic_ms, now_ms};
use crate::codex_usage::{coalesce, credit_count, credit_count_of};
use crate::config::home_dir;
use crate::console_log;
use crate::crypto::{base64url, random_bytes, sha256};
use crate::error::{Error, Result};
use crate::js::number::to_locale_string;
use crate::js::value::number;
use crate::js::{self, date, truthy, utf16_slice};
use crate::login_flow::{
    CodeRace, LOGIN_TIMEOUT_MS, PasteInput, PastePrompt, RaceOptions, SubmitFn, open_browser, paste_from_terminal,
    platform,
};
use crate::refresh_token_expiry::{
    Tokens, refresh_token_expiry_from_response, sign_in_refresh_token_expiry, states_refresh_token_expiry,
    with_family_expiry,
};
use crate::reset_readings::reset_retry_at;
use crate::safe_text::safe_line;
use crate::transport::fetch::{FetchResponse, Redirect};
use crate::transport::{Headers, Request, Response, Server, parse_url};
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};
use crate::upstream_proxy::has_scheme;

// ── Importing Claude Code's credentials ──────────────────────

const DEFAULT_CREDENTIALS_PATH: &str = "~/.claude/.credentials.json";
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

fn has_token(raw: &Value) -> bool {
    truthy(&raw["claudeAiOauth"]["accessToken"]) || truthy(&raw["accessToken"])
}

/// Runs `security <args>` and gives its output.
pub type SecurityFn = Rc<dyn Fn(Vec<String>) -> LocalBoxFuture<'static, Result<String>>>;

/// Reads the Keychain's credentials.
pub type KeychainFn = Rc<dyn Fn() -> LocalBoxFuture<'static, Result<Value>>>;

async fn run_security(args: Vec<String>) -> Result<String> {
    let output = tokio::process::Command::new("security").args(&args).output().await;
    let output = output.map_err(|err| Error::new(format!("spawn security {}", crate::error::errno_code(&err))))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(Error::new(format!("Command failed: security {}\n{}", args.join(" "), String::from_utf8_lossy(&output.stderr))))
}

/// Claude Code's credentials from the macOS Keychain. The service name is not unique: a stray item can hold no token at
/// all, and a lookup by service returns whichever comes first. So the user's own item is asked for first, and the first
/// one with a token is taken.
pub async fn read_keychain_credentials(exec: &SecurityFn, username: Option<&str>) -> Result<Value> {
    let lookup = |account: &[&str]| -> Vec<String> {
        ["find-generic-password", "-s", KEYCHAIN_SERVICE]
            .iter()
            .chain(account)
            .chain(&["-w"])
            .map(|s| s.to_string())
            .collect()
    };
    let mut lookups = Vec::new();
    if let Some(name) = username {
        lookups.push(lookup(&["-a", name]));
    }
    lookups.push(lookup(&[]));
    let mut blank = None;
    let mut failure = None;
    for args in lookups {
        match exec(args).await.and_then(|out| js::parse(js::trim(&out))) {
            Ok(parsed) if has_token(&parsed) => return Ok(parsed),
            Ok(parsed) => blank = blank.or(Some(parsed)),
            Err(err) => failure = failure.or(Some(err)),
        }
    }
    // What parsed goes back to the caller, who reports missing credentials itself.
    blank.ok_or_else(|| {
        failure.unwrap_or_else(|| Error::new(format!("no \"{KEYCHAIN_SERVICE}\" item found in the Keychain")))
    })
}

/// Where credentials are imported from.
pub struct ImportOptions {
    pub home: PathBuf,
    /// `process.platform`.
    pub platform: &'static str,
    pub read_keychain: KeychainFn,
}

impl Default for ImportOptions {
    fn default() -> Self {
        let username = crate::env::var("USER").filter(|name| !name.is_empty());
        Self {
            home: home_dir(),
            platform: platform(),
            read_keychain: Rc::new(move || {
                let username = username.clone();
                let exec: SecurityFn = Rc::new(|args| Box::pin(run_security(args)));
                Box::pin(async move { read_keychain_credentials(&exec, username.as_deref()).await })
            }),
        }
    }
}

/// The fields an import sets. One the file does not state is absent from what `import_credentials` returns, and must
/// then be taken off a record it is laid over: the sample's spread writes `undefined` there.
pub const IMPORTED_FIELDS: [&str; 6] =
    ["accessToken", "refreshToken", "expiresAt", "refreshTokenExpiresAt", "subscriptionType", "rateLimitTier"];

/// `path` with a leading `~` as the home directory.
pub(crate) fn expand_home(path: &str, home: &std::path::Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", home.display()).into(),
        None => path.into(),
    }
}

/// OAuth credentials from a Claude Code credentials file.
///
/// On macOS Claude Code keeps its live login in the Keychain, and the default file is a snapshot nothing keeps fresh.
/// So for that path the Keychain is asked first, and the file is what is left when it holds no token or cannot be
/// read.
pub async fn import_credentials(path: &str, options: &ImportOptions) -> Result<Value> {
    let resolved = expand_home(path, &options.home);
    let use_keychain = options.platform == "darwin" && resolved == expand_home(DEFAULT_CREDENTIALS_PATH, &options.home);
    let keychain = if use_keychain { Some((options.read_keychain)().await) } else { None };
    let raw = match keychain {
        Some(Ok(payload)) if has_token(&payload) => payload,
        keychain => match (read_credentials_file(&resolved), keychain) {
            (Ok(raw), _) => raw,
            // Neither. A payload without a token still goes back: the caller reports missing credentials itself.
            (Err(err), Some(Ok(blank))) if err.is("ENOENT") && truthy(&blank) => blank,
            (Err(err), Some(looked_up)) if err.is("ENOENT") => {
                let detail =
                    looked_up.err().map_or_else(|| "no item carried a token".to_string(), |err| err.message.clone());
                return Err(Error::new(format!(
                    "{}; macOS Keychain lookup for \"{KEYCHAIN_SERVICE}\" also failed: {detail}",
                    err.message
                )));
            }
            (Err(err), _) => return Err(err),
        },
    };
    let data = if truthy(&raw["claudeAiOauth"]) { &raw["claudeAiOauth"] } else { &raw };
    let mut found = json!({});
    for key in IMPORTED_FIELDS {
        if let Some(value) = data.get(key).filter(|v| key != "refreshTokenExpiresAt" || !v.is_null()) {
            found[key] = value.clone();
        }
    }
    Ok(found)
}

/// The JSON of a credentials file.
pub(crate) fn read_credentials_file(path: &std::path::Path) -> Result<Value> {
    let bytes = std::fs::read(path).map_err(|err| Error::fs("open", path, &err))?;
    js::parse_bytes(&bytes)
}

// ── Endpoints ────────────────────────────────────────────────

pub const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
/// `cedar_ember=1` asks for the banked resets as well; every other field comes back unchanged.
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1";
pub const OAUTH_USAGE_BETA: &str = "oauth-2025-04-20";
/// The banked resets are shown to Claude Code only, from 2.1.280 on. If upstream raises that floor, only their reading
/// goes quiet.
pub const USAGE_USER_AGENT: &str = "claude-cli/2.1.288 (external, cli)";
const DEFAULT_TOKEN_ENDPOINT: &str = "https://platform.claude.com/v1/oauth/token";
const DEFAULT_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// The longest wait a Retry-After is taken at. It is upstream's number and holds the account's refreshes past a new
/// sign-in: unbounded, one header stopped them for millennia.
const RETRY_AFTER_MAX_MS: f64 = 60.0 * 60_000.0;

/// A Retry-After header in ms: seconds or an HTTP date, at most an hour. `None` when it is absent or neither.
pub fn parse_retry_after_ms(value: Option<&str>, now: f64) -> Option<f64> {
    let text = js::trim(value?);
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return Some((js::parse_number(text) * 1000.0).min(RETRY_AFTER_MAX_MS));
    }
    let at = if text.is_empty() { f64::NAN } else { date::parse(text) };
    at.is_finite().then(|| (at - now).clamp(0.0, RETRY_AFTER_MAX_MS))
}

const DEFAULT_APPEAL_URL: &str = "https://claude.ai/restricted";

/// An OAuth error as the token endpoint states it.
struct OauthError {
    code: String,
    description: Value,
    uri: Value,
    message: Value,
}

/// The error in a token endpoint's answer, in either shape: flat as RFC 6749 has it, or nested as an Anthropic API
/// error, the code then in `error.type` and the OAuth fields inside the object or beside it.
fn oauth_error_of(text: &str) -> Option<OauthError> {
    let body = js::parse(text).ok()?;
    let e = &body["error"];
    if let Some(code) = e.as_str() {
        return Some(OauthError {
            code: code.into(),
            description: body["error_description"].clone(),
            uri: body["error_uri"].clone(),
            message: Value::Null,
        });
    }
    let either = |key: &str| if e[key].is_null() { body[key].clone() } else { e[key].clone() };
    Some(OauthError {
        code: e["type"].as_str()?.into(),
        description: either("error_description"),
        uri: either("error_uri"),
        message: e["message"].clone(),
    })
}

/// The appeal link of a refusal for an account on hold: upstream's own when it is an Anthropic one, else the default.
fn hold_appeal_url(text: &str) -> Option<String> {
    let oauth = oauth_error_of(text)?;
    if !matches!(oauth.code.as_str(), "invalid_grant" | "access_denied") || oauth.description != "account_on_hold" {
        return None;
    }
    Some(oauth.uri.as_str().and_then(anthropic_link).unwrap_or_else(|| DEFAULT_APPEAL_URL.into()))
}

/// The token endpoint's own reason for a refusal, as `invalid_grant: Refresh token expired`; `None` when the body is
/// no OAuth error. It goes to status, so only the code and the description, each bounded.
pub fn oauth_error_summary(text: &str) -> Option<String> {
    let oauth = oauth_error_of(text)?;
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    if !(1..=40).contains(&oauth.code.len()) || !oauth.code.chars().all(plain) {
        return None;
    }
    let said = oauth.description.as_str().or(oauth.message.as_str()).map(|s| safe_line(s, 100)).unwrap_or_default();
    Some(if said.is_empty() { oauth.code } else { format!("{}: {said}", oauth.code) })
}

/// Whether a failed refresh says that the refresh token itself is dead: it is not sent again, and the account needs a
/// new sign-in, or an appeal.
///
/// The status alone does not say so. A firewall or a proxy in front of the endpoint can answer a 403 with a page of
/// its own, and a token wrongly taken for dead stays unused. So `refresh_access_token` reads the body and sets
/// `grantRefused`; only an explicit `false` spares the token. An error without it, the Codex one, goes by its status.
pub fn is_refresh_rejection(err: &Error) -> bool {
    matches!(err.status, Some(400 | 401 | 403)) && err.extra.get("grantRefused") != Some(&Value::Bool(false))
}

/// What a refresh is given beside the token.
#[derive(Clone, Debug, Default)]
pub struct RefreshOptions {
    /// The provider's own when `None`.
    pub endpoint: Option<String>,
    /// The account's own proxy; else the fleet's path.
    pub routing: Option<RoutingProxy>,
    /// What is left of a lock held for this renewal; bounds the whole call.
    pub budget_ms: Option<f64>,
    /// How long the whole call may take, 90 s when `None`. The Codex refresh does not read it.
    pub grant_timeout_ms: Option<f64>,
}

pub(crate) const REFRESH_TIMEOUT_MS: f64 = 30_000.0;

/// `TEAMROUTER_REFRESH_TIMEOUT_MS`.
pub(crate) fn refresh_timeout_ms() -> f64 {
    let set = env_number("REFRESH_TIMEOUT_MS");
    if set.is_nan() || set == 0.0 { REFRESH_TIMEOUT_MS } else { set }
}

const MAX_RETRIES: i32 = 2;
const RETRY_BASE_MS: f64 = 500.0;

/// Refresh an access token.
///
/// A grant that went out may have rotated the token although no answer came, and sending the token again is then a
/// reuse, which ends the account's sign-in. So a sent attempt is never cut short and repeated. Only what proves that
/// nothing was sent is retried (no connection was made), and a 5xx, with growing pauses. The whole call, attempts and
/// pauses, shares one budget, so that a hung endpoint cannot block the account for ever. A redirect is a failure and
/// not followed.
pub async fn refresh_access_token(refresh_token: &str, options: RefreshOptions) -> Result<Tokens> {
    let RefreshOptions { endpoint, routing, budget_ms, grant_timeout_ms } = options;
    let endpoint = endpoint.unwrap_or_else(|| DEFAULT_TOKEN_ENDPOINT.into());
    let total = grant_timeout_ms.unwrap_or_else(|| refresh_timeout_ms() * f64::from(MAX_RETRIES + 1));
    let deadline = monotonic_ms() + budget_ms.map_or(total, |budget| total.min(budget));
    let out_of_time = || Error::new("Token refresh ran out of time");
    let body = json!({"grant_type": "refresh_token", "refresh_token": refresh_token, "client_id": DEFAULT_CLIENT_ID});
    let mut attempt = 0;
    loop {
        if attempt > 0 {
            let pause = RETRY_BASE_MS * f64::from(1 << (attempt - 1));
            // A pause that uses up what is left ends the call now, not after it.
            if deadline - monotonic_ms() <= pause {
                return Err(out_of_time());
            }
            clock::sleep(pause).await;
        }
        let left = deadline - monotonic_ms();
        if left <= 0.0 {
            return Err(out_of_time());
        }
        let request = UpstreamOptions {
            method: "POST".into(),
            headers: Headers::from([
                ("content-type", "application/json"),
                ("accept", "application/json, text/plain, */*"),
                ("user-agent", "axios/1.13.6"),
            ]),
            body: Some(js::stringify(&body).into()),
            signal: Some(AbortSignal::timeout(left.floor().max(1.0))),
            redirect: Some(Redirect::Manual),
            routing: routing.clone(),
            ..UpstreamOptions::default()
        };
        let answered = proxy_fetch(&endpoint, request).await;
        let retry = attempt < MAX_RETRIES
            && match &answered {
                Ok(res) => res.status >= 500,
                Err(err) => grant_never_sent(err),
            };
        if retry {
            attempt += 1;
            continue;
        }
        let res = answered?;
        if !res.ok() {
            return Err(refresh_refused(res).await);
        }
        return token_pair_from_response(&res.json().await?, Some(refresh_token), now_ms());
    }
}

/// The error of an answer that is not a 200.
async fn refresh_refused(res: FetchResponse) -> Error {
    let status = res.status;
    let retry_after = res.header("retry-after").map(str::to_string);
    let text = match res.text().await {
        Ok(text) => text,
        Err(err) => return err,
    };
    // The status tells a refusal from a transient failure for the caller; see `is_refresh_rejection`.
    let mut err = Error::new(format!("Token refresh failed ({status}): {text}")).with_status(status);
    if status == 429
        && let Some(ms) = parse_retry_after_ms(retry_after.as_deref(), now_ms())
    {
        err.extra.insert("retryAfterMs".into(), number(ms));
    }
    // A hold is not a dead token, and yet the token is of no use: a new sign-in does not lift it.
    let appeal = hold_appeal_url(&text);
    let refused = appeal.is_some() || oauth_error_of(&text).is_some_and(|oauth| oauth.code == "invalid_grant");
    if let Some(url) = appeal {
        err.extra.insert("appealUrl".into(), url.into());
    }
    if let Some(summary) = oauth_error_summary(&text) {
        err.extra.insert("oauthError".into(), summary.into());
    }
    err.extra.insert("grantRefused".into(), refused.into());
    err
}

/// Whether a failure proves that the request never left: no connection was made. A timeout, a reset or anything else
/// once connected proves nothing.
fn grant_never_sent(err: &Error) -> bool {
    const CODES: [&str; 6] =
        ["ECONNREFUSED", "UND_ERR_CONNECT_TIMEOUT", "ENOTFOUND", "EAI_AGAIN", "EHOSTUNREACH", "ENETUNREACH"];
    [err.code(), err.cause.as_ref().and_then(|cause| cause.code())].into_iter().flatten().any(|c| CODES.contains(&c))
}

/// The tokens in a token endpoint's answer, checked: a 200 without an access token is an error, not a `Bearer
/// undefined` waiting to happen; a missing refresh token leaves `previous` in place; an expiry that is no number is an
/// hour from now, which only makes the next refresh early.
pub fn token_pair_from_response(data: &Value, previous: Option<&str>, now: f64) -> Result<Tokens> {
    let text = |key: &str| data[key].as_str().filter(|s| !s.is_empty());
    let Some(access_token) = text("access_token") else {
        return Err(Error::new("Token response carried no access_token"));
    };
    let lifetime = number_at(data, "expires_in");
    let expires_at = normalize_expires_at(&data["expires_at"]).unwrap_or_else(|| {
        if lifetime.is_finite() && lifetime > 0.0 { now + lifetime * 1000.0 } else { now + 3_600_000.0 }
    });
    Ok(Tokens {
        access_token: Some(access_token.into()),
        refresh_token: text("refresh_token").or(previous).map(str::to_string),
        expires_at: Some(expires_at),
        refresh_token_expires_at: refresh_token_expiry_from_response(data, now),
    })
}

/// `Number(value[key])`: NaN when there is no such key.
fn number_at(value: &Value, key: &str) -> f64 {
    value.get(key).map_or(f64::NAN, js::number_of)
}

fn in_ms(at: f64) -> Option<f64> {
    if !at.is_finite() || at <= 0.0 {
        return None;
    }
    // Endpoints answer in seconds, credential files are in ms.
    Some(if at < 1e12 { at * 1000.0 } else { at })
}

/// An `expires_at` in ms; `None` when it is absent or not a positive finite number, and so cannot be compared with the
/// clock.
pub fn normalize_expires_at(value: &Value) -> Option<f64> {
    if truthy(value) { in_ms(js::number_of(value)) } else { None }
}

/// When a token expires, as it is stated.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Expiry {
    /// Not stated: absent, 0 or empty. The token is used until upstream says otherwise.
    Unknown,
    /// Stated and unusable; counts as reached, since a refresh puts one in its place that can be compared.
    Unusable,
    At(f64),
}

impl From<&Value> for Expiry {
    fn from(value: &Value) -> Self {
        // `"0"` is no missing expiry, it is one that makes no sense.
        if truthy(value) { in_ms(js::number_of(value)).map_or(Self::Unusable, Self::At) } else { Self::Unknown }
    }
}

impl From<f64> for Expiry {
    fn from(at: f64) -> Self {
        if at == 0.0 { Self::Unknown } else { in_ms(at).map_or(Self::Unusable, Self::At) }
    }
}

impl From<Option<f64>> for Expiry {
    fn from(at: Option<f64>) -> Self {
        at.map_or(Self::Unknown, Self::from)
    }
}

/// How far ahead of its expiry a token is refreshed.
pub const EXPIRING_SOON_MS: f64 = 5.0 * 60_000.0;

/// Whether a token expires within five minutes.
pub fn is_token_expiring_soon(expires_at: impl Into<Expiry>) -> bool {
    expires_within(expires_at.into(), EXPIRING_SOON_MS)
}

/// Whether a token has expired: one that only soon will is good to use while it is refreshed in the background.
pub fn is_token_expired(expires_at: impl Into<Expiry>) -> bool {
    expires_within(expires_at.into(), 0.0)
}

fn expires_within(expires_at: Expiry, ms: f64) -> bool {
    match expires_at {
        Expiry::Unknown => false,
        Expiry::Unusable => true,
        Expiry::At(at) => now_ms() + ms >= at,
    }
}

// ── Profile ──────────────────────────────────────────────────

/// The profile fields that are stored and shown.
pub fn normalize_profile(data: &Value) -> Value {
    let (account, organization) = (&data["account"], &data["organization"]);
    let mut profile = json!({});
    for (key, value) in [
        ("accountUuid", account.get("uuid")),
        ("email", account.get("email")),
        ("name", account.get("display_name")),
        ("orgUuid", organization.get("uuid")),
        ("orgName", organization.get("name")),
        ("organizationType", organization.get("organization_type")),
        ("rateLimitTier", organization.get("rate_limit_tier")),
        ("seatTier", organization.get("seat_tier")),
        ("hasClaudeMax", account.get("has_claude_max")),
        ("hasClaudePro", account.get("has_claude_pro")),
    ] {
        if let Some(value) = value {
            profile[key] = value.clone();
        }
    }
    profile
}

/// What a control-plane answer that is not a 200 says, as `HTTP 401: invalid bearer token`.
async fn http_error(res: FetchResponse) -> String {
    let status = res.status;
    let detail = match res.json().await {
        Ok(body) if truthy(&body["error"]["message"]) => js::string_of(&body["error"]["message"]),
        Ok(body) => utf16_slice(&js::stringify(&body), 0, 200),
        Err(_) => String::new(),
    };
    if detail.is_empty() { format!("HTTP {status}") } else { format!("HTTP {status}: {detail}") }
}

/// `err.message || String(err)`.
fn text_of(err: &Error) -> String {
    if err.message.is_empty() { err.name.to_string() } else { err.message.clone() }
}

fn bearer(access_token: &str) -> String {
    format!("Bearer {access_token}")
}

/// The profile behind an access token: its fields, or `{ error, status }`, where `status` is `null` when the endpoint
/// was not reached. The status only reports; what it means for the token is `identity::is_token_rejection`'s.
pub async fn fetch_profile(access_token: &str, routing: Option<&RoutingProxy>) -> Value {
    let mut headers = Headers::new();
    headers.set("authorization", bearer(access_token));
    let options = UpstreamOptions { headers, routing: routing.cloned(), ..UpstreamOptions::default() };
    let read = async {
        let res = proxy_fetch(PROFILE_URL, options).await?;
        if res.ok() {
            return Ok(normalize_profile(&res.json().await?));
        }
        let status = res.status;
        Ok::<_, Error>(json!({"error": http_error(res).await, "status": status}))
    };
    read.await.unwrap_or_else(|err| json!({"error": text_of(&err), "status": null}))
}

/// Renews credentials; the caller may put it behind the callback.net lock.
pub type RenewFn = Rc<dyn Fn(Value) -> LocalBoxFuture<'static, Result<Tokens>>>;

/// Credentials and the profile they lead to.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfiledCredentials {
    /// To be saved in place of the ones given: renewed, when that was needed.
    pub creds: Value,
    pub profile: Value,
}

/// The profile behind a set of credentials, renewing a stale access token first.
///
/// What Claude Code left on disk is often past its hour while the refresh token beside it is good, so a 401 on the
/// access token says nothing about the account. `profile.status` is then upstream's verdict on the whole set: 401 when
/// it is dead, with no refresh token to renew it or one that was refused; the token endpoint's status or `null` when
/// the renewal failed for a reason that says nothing (a 401 of that kind is given as `null`, since a 401 is read as a
/// verdict). A 403 is neither renewed nor a refusal: a new token would meet the same answer.
///
/// `renew` is a plain refresh when `None`. A renewal spends the refresh token: see the module's note on dropped
/// futures.
pub async fn profile_for_credentials(
    creds: &Value,
    routing: Option<&RoutingProxy>,
    renew: Option<RenewFn>,
) -> ProfiledCredentials {
    let access_token = creds["accessToken"].as_str().unwrap_or("undefined");
    let given = |profile| ProfiledCredentials { creds: creds.clone(), profile };
    let is_401 = |profile: &Value| profile["status"].as_f64() == Some(401.0);
    let mut profile = None;
    if !is_token_expired(&creds["expiresAt"]) {
        let first = fetch_profile(access_token, routing).await;
        if !is_401(&first) {
            return given(first);
        }
        profile = Some(first);
    }
    let renewed = if truthy(&creds["refreshToken"]) {
        Some(match renew {
            Some(renew) => renew(creds.clone()).await,
            None => {
                let options = RefreshOptions { routing: routing.cloned(), ..RefreshOptions::default() };
                refresh_access_token(&js::string_of(&creds["refreshToken"]), options)
                    .await
                    .map(|tokens| with_family_expiry(creds["refreshTokenExpiresAt"].as_f64(), tokens, now_ms()))
            }
        })
    } else {
        None
    };
    let why = match renewed {
        Some(Ok(tokens)) => {
            let mut fresh = creds.clone();
            // A renewal without a date brings none: it may be a token another install stored, of another family.
            tokens.write_to(&mut fresh);
            let profile = fetch_profile(tokens.access_token.as_deref().unwrap_or("undefined"), routing).await;
            return ProfiledCredentials { creds: fresh, profile };
        }
        Some(Err(err)) => Some(err),
        None => None,
    };
    // Not renewed. Upstream has the last word on the access token, so one the clock wrote off is presented once after
    // all: a wrong clock must not refuse a token upstream accepts.
    let mut profile = match profile {
        Some(profile) => profile,
        None => fetch_profile(access_token, routing).await,
    };
    if !is_401(&profile) {
        return given(profile);
    }
    let error = js::string_of(&profile["error"]);
    given(match why {
        None => {
            profile["error"] = json!(format!("{error}; no refresh token to renew it with"));
            profile
        }
        Some(err) if is_refresh_rejection(&err) => {
            profile["error"] = json!(format!("{error}; token refresh rejected: {}", err.message));
            profile
        }
        Some(err) => json!({
            "error": format!("{error}; token refresh failed: {}", err.message),
            "status": err.status.filter(|status| *status != 401),
        }),
    })
}

// ── Usage ────────────────────────────────────────────────────

/// The weekly limit of one model out of the payload's `limits`, as a bucket for `normalize_usage_bucket`.
pub fn find_scoped_weekly_limit(data: &Value, is_model: impl Fn(&str) -> bool) -> Option<Value> {
    let entry = data["limits"].as_array()?.iter().find(|l| {
        l["group"] == "weekly"
            && l["scope"]["model"]["display_name"].as_str().is_some_and(|name| !name.is_empty() && is_model(name))
    })?;
    Some(json!({"utilization": entry["percent"], "resets_at": entry["resets_at"]}))
}

/// Every weekly limit scoped to a model family, by the name upstream uses, in lower case. The set is upstream's and
/// changes: reading the names out of the answer meters a new family by its own limit, where a fixed list would let it
/// overshoot.
pub fn scoped_weekly_limits(data: &Value) -> IndexMap<String, WindowReading> {
    let mut found = IndexMap::new();
    for l in data["limits"].as_array().into_iter().flatten().filter(|l| l["group"] == "weekly") {
        let name = js::trim(l["scope"]["model"]["display_name"].as_str().unwrap_or(""));
        let bucket = json!({"utilization": l["percent"], "resets_at": l["resets_at"]});
        if let Some(reading) = normalize_usage_bucket(&bucket).filter(|_| !name.is_empty()) {
            found.insert(name.to_lowercase(), reading);
        }
    }
    found
}

/// `parseFloat` of a value that is no number.
fn loose_number(value: Option<&Value>) -> Option<f64> {
    let parsed = match value? {
        Value::Number(n) => n.as_f64()?,
        other => js::parse_float(&js::string_of(other)),
    };
    parsed.is_finite().then_some(parsed)
}

/// The paid overage in a usage payload, `None` when it says nothing about spending.
///
/// An account with it enabled does not stop at its limit, it bills on. `extra_usage.is_enabled` is the authority: an
/// organization can have it while the account cannot draw on it. The amounts come from `spend`, which states its own
/// currency and exponent.
pub fn normalize_spend(data: &Value) -> Option<Spend> {
    let (extra, spend) = (&data["extra_usage"], &data["spend"]);
    if !js::is_object(extra) && !js::is_object(spend) {
        return None;
    }
    let money = |m: &Value| if js::is_object(m) { loose_number(m.get("amount_minor")) } else { None };
    let (used, limit) = (&spend["used"], &spend["limit"]);
    let currency = [&used["currency"], &limit["currency"], &extra["currency"]].into_iter().find(|c| truthy(c));
    let exponent = [&used["exponent"], &limit["exponent"], &extra["decimal_places"]].into_iter().find(|e| !e.is_null());
    Some(Spend {
        enabled: extra["is_enabled"] == Value::Bool(true),
        used_minor: money(used),
        limit_minor: money(limit),
        currency: currency.map(js::string_of),
        exponent: exponent.and_then(Value::as_f64).unwrap_or(2.0),
        // The member switched it off, which they can undo; otherwise upstream does not allow it.
        user_disabled: extra["user_disabled"] == Value::Bool(true),
        disabled_reason: extra["disabled_reason"].as_str().map(str::to_string),
    })
}

/// A spend record as text: `$12.34 of $10,000.00`. An exponent that is no currency's minor unit reads `unknown`; the
/// record keeps it, so that the money cap sees it too.
pub fn format_money(spend: Option<&Spend>) -> String {
    let unknown = || "unknown".to_string();
    let Some(spend) = spend else { return unknown() };
    if !js::is_integer(spend.exponent) || !(0.0..=6.0).contains(&spend.exponent) {
        return unknown();
    }
    let digits = spend.exponent as usize;
    let currency = spend.currency.as_deref().unwrap_or("");
    let symbol = match currency {
        "USD" => "$",
        "EUR" => "\u{20ac}",
        "GBP" => "\u{a3}",
        "JPY" => "\u{a5}",
        _ => "",
    };
    let unit = |minor: f64| {
        let text = to_locale_string(minor / 10f64.powi(digits as i32), digits, digits);
        // The code instead of a symbol nobody has for it.
        if !symbol.is_empty() {
            format!("{symbol}{text}")
        } else if currency.is_empty() {
            text
        } else {
            format!("{text} {currency}")
        }
    };
    match (spend.used_minor.map(unit), spend.limit_minor.map(unit)) {
        (None, None) => unknown(),
        (None, Some(limit)) => format!("cap {limit}"),
        (Some(used), None) => used,
        (Some(used), Some(limit)) => format!("{used} of {limit}"),
    }
}

/// One bucket of the usage payload as a fraction and a time in ms. The endpoint states percentages: 1 is 1 %.
pub fn normalize_usage_bucket(bucket: &Value) -> Option<WindowReading> {
    if !js::is_object(bucket) {
        return None;
    }
    let percent = loose_number(coalesce(bucket, &["used_percentage", "utilization", "usedPercentage"]));
    let in_ms = |at: f64| if at < 1e12 { at * 1000.0 } else { at };
    let reset_at = match coalesce(bucket, &["resets_at", "resetsAt", "reset_at", "resetAt"]) {
        Some(Value::Number(n)) => n.as_f64().map(in_ms),
        Some(Value::String(s)) => {
            let n = js::parse_number(s);
            if n.is_finite() && !js::trim(s).is_empty() {
                Some(in_ms(n))
            } else {
                Some(date::parse(s)).filter(|at| at.is_finite())
            }
        }
        _ => None,
    };
    Some(WindowReading { utilization: percent.map(|p| p / 100.0), reset_at })
}

/// What a usage read says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub five_hour: Option<WindowReading>,
    pub seven_day: Option<WindowReading>,
    pub seven_day_sonnet: Option<WindowReading>,
    pub seven_day_fable: Option<WindowReading>,
    /// Every weekly limit scoped to a family, these two included.
    pub scoped_weekly: IndexMap<String, WindowReading>,
    pub spend: Option<Spend>,
    /// The payload listed the account's scoped limits, so that a family it does not name has none. Without the list a
    /// missing family is our own ignorance.
    pub scoped_weekly_listed: bool,
    /// That list names a five-hour limit. Only its presence counts: `five_hour` is the reading, and a plan without the
    /// window has neither.
    pub session_listed: bool,
    pub reset_credits: Option<BankedResets>,
}

/// Why a usage read failed.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageError {
    pub error: String,
    /// `None` when the endpoint was not reached.
    pub status: Option<u16>,
    pub retry_at: Option<f64>,
}

/// Read an account's usage. This costs no message quota, which is what makes it safe to poll. `on_payload` sees the raw
/// payload: it carries handles that spend a reset, and those never enter the result.
pub async fn fetch_usage(
    access_token: &str,
    routing: Option<&RoutingProxy>,
    on_payload: Option<&dyn Fn(&Value)>,
) -> Result<Usage, UsageError> {
    let mut headers = Headers::from([
        ("anthropic-beta", OAUTH_USAGE_BETA),
        ("accept", "application/json"),
        ("user-agent", USAGE_USER_AGENT),
    ]);
    headers.set("authorization", bearer(access_token));
    let options = UpstreamOptions { headers, routing: routing.cloned(), ..UpstreamOptions::default() };
    let failed = |err: Error| UsageError { error: text_of(&err), status: None, retry_at: None };
    let res = proxy_fetch(USAGE_URL, options).await.map_err(failed)?;
    if !res.ok() {
        let status = Some(res.status);
        let retry_at = reset_retry_at(&res.headers, now_ms());
        return Err(UsageError { error: http_error(res).await, status, retry_at });
    }
    let data = res.json().await.map_err(failed)?;
    if let Some(on_payload) = on_payload {
        on_payload(&data);
    }
    Ok(normalize_usage_payload(&data, now_ms()))
}

/// The usage payload as the readings the quota model keeps. `now` is what the expiry of banked resets is judged
/// against.
pub fn normalize_usage_payload(data: &Value, now: f64) -> Usage {
    // The old `seven_day_<model>` keys are null on current plans, so a family is read from the list too.
    let scoped_weekly = scoped_weekly_limits(data);
    let limits = data["limits"].as_array();
    Usage {
        five_hour: normalize_usage_bucket(&data["five_hour"]),
        seven_day: normalize_usage_bucket(&data["seven_day"]),
        seven_day_sonnet: normalize_usage_bucket(&data["seven_day_sonnet"]).or(scoped_weekly.get("sonnet").copied()),
        seven_day_fable: scoped_weekly.get("fable").copied(),
        scoped_weekly,
        spend: normalize_spend(data),
        scoped_weekly_listed: limits.is_some(),
        session_listed: limits.is_some_and(|limits| limits.iter().any(|l| l["kind"] == "session")),
        reset_credits: banked_resets(&data["cedar_ember"], now),
    }
}

/// The banked usage-limit resets of a Claude account.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BankedResets {
    /// Every reset a live grant still holds.
    pub available: f64,
    /// Those that can be spent this instant.
    pub applicable: f64,
    /// The soonest end among the general ones.
    pub expires_at: Option<f64>,
    /// The part of `available` that gives back only what Fable used.
    pub fable: f64,
    /// The soonest end among those. The two kinds lapse months apart, so one date for both would misdate one.
    pub fable_expires_at: Option<f64>,
}

/// The banked resets in the `cedar_ember` block; `None` when it says nothing usable. An ineligible block is `None` and
/// not zero: its reason is about the caller, not the account. An eligible one without a live grant is a real zero. The
/// grants' ids spend a reset, and are never read here.
pub fn banked_resets(block: &Value, now: f64) -> Option<BankedResets> {
    if block["eligible"] != Value::Bool(true) {
        return None;
    }
    let mut found = BankedResets::default();
    let sooner = |held: &mut Option<f64>, at: f64| *held = Some(held.map_or(at, |held| held.min(at)));
    for grant in block["grants"].as_array()?.iter().filter(|g| js::is_object(g)) {
        let Some(left) = credit_count(grant.get("resets_left")).filter(|left| *left > 0.0) else { continue };
        let ends = grant["ends_at"].as_str().map(date::parse).filter(|at| at.is_finite());
        if ends.is_some_and(|ends| ends <= now) {
            continue;
        }
        found.available += left;
        if grant["usable_now"] == Value::Bool(true) && grant["paused"] != Value::Bool(true) {
            found.applicable += left;
        }
        let fable = is_fable_reset(&grant["clears"]);
        if fable {
            found.fable += left;
        }
        if let Some(ends) = ends {
            sooner(if fable { &mut found.fable_expires_at } else { &mut found.expires_at }, ends);
        }
    }
    // Bounded again after summing, for the width of the rows that show it.
    for count in [&mut found.available, &mut found.applicable, &mut found.fable] {
        *count = credit_count_of(*count).unwrap_or(0.0);
    }
    Some(found)
}

/// Whether what a grant clears makes it a Fable reset: the Fable weekly, and not the shared one. The five-hour window
/// does not decide it: it is cleared on one plan and not on another.
pub fn is_fable_reset(clears: &Value) -> bool {
    let has = |window: &str| clears.as_array().is_some_and(|all| all.iter().any(|w| w == window));
    has("seven_day_overage_included") && !has("seven_day")
}

// ── Signing in ───────────────────────────────────────────────

const OAUTH_AUTHORIZE: &str = "https://claude.ai/oauth/authorize";
const OAUTH_SCOPES: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const MANUAL_LOGIN_REDIRECT_URI: &str = "https://console.anthropic.com/oauth/code/callback";
/// What `claude setup-token` asks for: a year, on this scope alone.
const LONG_LIVED_SCOPES: &str = "user:inference";
const LONG_LIVED_EXPIRES_IN: f64 = 365.0 * 24.0 * 3600.0;

/// The account a code exchange says its token was issued to, for a token that cannot read its own profile. Empty
/// unless both the account and its organization are named: a person alone would match whichever of their organizations
/// came first.
fn token_response_identity(data: &Value) -> Value {
    let text = |value: &Value| value.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let (account, organization) = (&data["account"], &data["organization"]);
    let mut identity = json!({});
    if let (Some(account_uuid), Some(org_uuid)) = (text(&account["uuid"]), text(&organization["uuid"])) {
        identity["accountUuid"] = account_uuid.into();
        identity["orgUuid"] = org_uuid.into();
        if let Some(name) = text(&organization["name"]) {
            identity["orgName"] = name.into();
        }
    }
    identity
}

/// What is needed to trade a code for tokens.
#[derive(Clone, Debug)]
pub struct CodeExchange {
    pub code: String,
    pub state: String,
    pub code_verifier: String,
    /// The redirect the code was issued for.
    pub redirect_uri: String,
    pub token_endpoint: Option<String>,
    /// The proxy of the account about to be added.
    pub routing: Option<RoutingProxy>,
    /// Asks for this lifetime, in seconds, and fails unless what is granted is within a day of it.
    pub expires_in: Option<f64>,
}

/// Trades a code for credentials; replaced in tests.
pub type ExchangeFn = Rc<dyn Fn(CodeExchange) -> LocalBoxFuture<'static, Result<Value>>>;

/// Trade an authorization code for tokens; the account the answer names is under `issuedTo`.
async fn exchange_code_for_tokens(exchange: CodeExchange) -> Result<Value> {
    let requested_at = now_ms();
    let mut body = json!({
        "code": exchange.code,
        "state": exchange.state,
        "grant_type": "authorization_code",
        "client_id": DEFAULT_CLIENT_ID,
        "redirect_uri": exchange.redirect_uri,
        "code_verifier": exchange.code_verifier,
    });
    if let Some(seconds) = exchange.expires_in {
        body["expires_in"] = number(seconds);
    }
    let options = UpstreamOptions {
        method: "POST".into(),
        headers: Headers::from([("content-type", "application/json")]),
        body: Some(js::stringify(&body).into()),
        routing: exchange.routing,
        ..UpstreamOptions::default()
    };
    let res = proxy_fetch(exchange.token_endpoint.as_deref().unwrap_or(DEFAULT_TOKEN_ENDPOINT), options).await?;
    if !res.ok() {
        let status = res.status;
        return Err(Error::new(format!("Token exchange failed ({status}): {}", res.text().await?)));
    }
    let data = res.json().await?;
    let tokens = token_pair_from_response(&data, None, now_ms())?;
    let expires_at = tokens.expires_at.unwrap_or(f64::NAN);
    // A day absorbs rounding and a skewed clock.
    if let Some(wanted) = exchange.expires_in.filter(|s| expires_at < requested_at + (s - 86_400.0) * 1000.0) {
        let usable = normalize_expires_at(&data["expires_at"]).is_some() || number_at(&data, "expires_in") > 0.0;
        let granted = if usable {
            format!("a token for {}s", js::round((expires_at - requested_at) / 1000.0))
        } else {
            "no usable expiry".into()
        };
        return Err(Error::new(format!("Token exchange granted {granted}, short of the {wanted}s requested")));
    }
    // A sign-in dates its refresh token even when the answer does not.
    let dated =
        if states_refresh_token_expiry(&data) { tokens } else { sign_in_refresh_token_expiry(tokens, now_ms()) };
    let mut creds = dated.to_value();
    creds["issuedTo"] = token_response_identity(&data);
    Ok(creds)
}

/// The first value of a query parameter, `None` when it is absent or empty.
pub(crate) fn query_param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned()).filter(|v| !v.is_empty())
}

/// `url.origin + url.pathname`.
pub(crate) fn origin_and_path(url: &Url) -> String {
    format!("{}{}", url.origin().ascii_serialization(), url.path())
}

/// A paste read as an address: anything with a scheme, or a loopback address without one, since some browsers hide it.
fn pasted_url(text: &str) -> Option<Url> {
    let text = js::trim(text);
    if has_scheme(text) {
        return parse_url(text).ok();
    }
    let authority = text.split_once('/')?.0;
    let (host, port) = authority.split_once(':')?;
    let loopback = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1";
    let port = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    if loopback && port { parse_url(&format!("http://{text}")).ok() } else { None }
}

/// A code and the state it came with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthCode {
    pub code: String,
    pub state: String,
}

/// The code in what a person pasted, `None` for an empty paste: a whole callback address, `code#state` as the code
/// page shows it, or a bare code.
///
/// The two forms that carry a state must carry this login's: another one is refused here, with a reason a person can
/// act on, and not by the token endpoint once the panel has closed. An address with an `error` reports it only after
/// that check. A bare code is taken with the expected state unchecked; PKCE still binds the exchange to this process.
pub fn parse_auth_code(input: &str, expected_state: &str) -> Result<Option<AuthCode>> {
    let text = js::trim(input);
    if text.is_empty() {
        return Ok(None);
    }
    let checked = |state: &str| {
        if expected_state.is_empty() || state == expected_state {
            return Ok(());
        }
        Err(Error::new(
            "OAuth state mismatch: that code is from a different sign-in attempt. Open this link again and paste the new code",
        ))
    };
    if let Some(url) = pasted_url(text) {
        let (code, error) = (query_param(&url, "code"), query_param(&url, "error"));
        if code.is_none() && error.is_none() {
            return Err(Error::new(
                "That address carries no code. Paste the code the page shows after you sign in, or the whole address it was sent to",
            ));
        }
        let Some(state) = query_param(&url, "state") else {
            return Err(Error::new("That address has no state. Paste the whole address, not only the code"));
        };
        checked(&state)?;
        if let Some(error) = error {
            return Err(Error::new(format!("The sign-in was refused: {}", provider_error(&url, &error))));
        }
        return Ok(code.map(|code| AuthCode { code, state }));
    }
    if let Some((code, state)) = text.split_once('#') {
        let (code, state) = (js::trim(code), js::trim(state));
        if code.is_empty() || state.is_empty() {
            return Err(Error::new(
                "That is not the whole code. Paste all of what the page shows, the part after the # included",
            ));
        }
        checked(state)?;
        return Ok(Some(AuthCode { code: code.into(), state: state.into() }));
    }
    Ok(Some(AuthCode { code: text.into(), state: expected_state.into() }))
}

/// A provider's error in a pasted address as one plain line, `denied (why)`: it is printed on a terminal.
pub(crate) fn provider_error(url: &Url, error: &str) -> String {
    let description = safe_line(&query_param(url, "error_description").unwrap_or_default(), 200);
    let error = safe_line(error, 80);
    if description.is_empty() { error } else { format!("{error} ({description})") }
}

/// A PKCE verifier with its S256 challenge, and a state.
pub(crate) struct LoginSecrets {
    pub verifier: String,
    pub challenge: String,
    pub state: String,
}

impl LoginSecrets {
    pub fn new() -> Self {
        let verifier = base64url(random_bytes(32));
        Self { challenge: base64url(sha256(&verifier)), verifier, state: base64url(random_bytes(32)) }
    }
}

/// `address` with query parameters.
pub(crate) fn url_with(address: &str, params: &[(&str, &str)]) -> String {
    match parse_url(address) {
        Ok(mut url) => {
            url.query_pairs_mut().extend_pairs(params);
            url.into()
        }
        Err(_) => address.into(),
    }
}

fn build_auth_url(redirect_uri: &str, secrets: &LoginSecrets, scope: &str) -> String {
    url_with(
        OAUTH_AUTHORIZE,
        &[
            ("code", "true"),
            ("client_id", DEFAULT_CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri),
            ("scope", scope),
            ("code_challenge", &secrets.challenge),
            ("code_challenge_method", "S256"),
            ("state", &secrets.state),
        ],
    )
}

/// Whether a paste is the address a browser reached on this login's own listener.
fn is_loopback_address(text: &str, port: u16) -> bool {
    pasted_url(text).is_some_and(|url| {
        url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1")) && url.port() == Some(port)
    })
}

/// How a Claude sign-in is started.
pub struct OAuthLoginOptions {
    /// Also listen on loopback and give the URL for a browser on this machine, when the caller is about to open one.
    pub loopback: bool,
    pub routing: Option<RoutingProxy>,
    /// Cancels the wait and closes the listener.
    pub signal: Option<AbortSignal>,
    /// 0 waits for ever.
    pub timeout_ms: f64,
    pub exchange: Option<ExchangeFn>,
    /// The request of `claude setup-token`: a token for a year. It is returned marked `longLived`, with the account
    /// the answer names, and without the refresh token: a refresh would replace the year's token with a short one.
    pub long_lived: bool,
    pub token_endpoint: Option<String>,
}

impl Default for OAuthLoginOptions {
    fn default() -> Self {
        Self {
            loopback: true,
            routing: None,
            signal: None,
            timeout_ms: LOGIN_TIMEOUT_MS,
            exchange: None,
            long_lived: false,
            token_endpoint: None,
        }
    }
}

/// The credentials a sign-in ends with. The exchange runs by itself: waiting for this, or ceasing to, does not touch
/// it.
pub type Credentials = Shared<LocalBoxFuture<'static, Result<Value>>>;

/// A started sign-in.
pub struct OAuthLogin {
    /// The code page's URL, for a person: it works from any device.
    pub url: String,
    /// The URL for a browser on this machine, which finishes with nothing to copy.
    pub browser_url: Option<String>,
    pub submit: SubmitFn,
    pub settled: Shared<LocalBoxFuture<'static, ()>>,
    pub tokens: Credentials,
}

/// Run a sign-in's second half in a task of its own, for whoever waits for it.
pub(crate) fn detached(work: impl Future<Output = Result<Value>> + 'static) -> Credentials {
    let task = tokio::task::spawn_local(work);
    async move { task.await.unwrap_or_else(|err| Err(Error::new(err.to_string()))) }.boxed_local().shared()
}

/// Start a Claude sign-in and hand back what finishing it needs.
///
/// The exchange must name the redirect the code was issued for, and no single one serves both a browser on this
/// machine (the loopback listener) and one anywhere (the console's code page). So there are two URLs with one
/// challenge and one state, and each answer is exchanged under the redirect it came from. The first answer wins.
/// Opening a browser is the caller's decision.
pub async fn start_oauth_login(options: OAuthLoginOptions) -> Result<OAuthLogin> {
    let OAuthLoginOptions { loopback, routing, signal, timeout_ms, exchange, long_lived, token_endpoint } = options;
    let scope = if long_lived { LONG_LIVED_SCOPES } else { OAUTH_SCOPES };
    let secrets = LoginSecrets::new();
    let state = secrets.state.clone();
    let url = build_auth_url(MANUAL_LOGIN_REDIRECT_URI, &secrets, scope);
    let callback = if loopback { Some(start_callback_server(&state).await?) } else { None };
    let own = callback.as_ref().map(|c| (c.port, format!("http://localhost:{}/callback", c.port)));
    let browser_url = own.as_ref().map(|(_, redirect)| build_auth_url(redirect, &secrets, scope));

    type Answer = (AuthCode, String);
    let parse = {
        let (own, state) = (own.clone(), state.clone());
        move |text: &str| -> Result<Option<Answer>> {
            // It carries `code=true`, which would be sent as the code.
            if pasted_url(text).is_some_and(|url| origin_and_path(&url) == OAUTH_AUTHORIZE) {
                return Err(Error::new(
                    "That is the sign-in link itself. Open it in a browser, sign in, and paste the code the page shows",
                ));
            }
            let Some(parsed) = parse_auth_code(text, &state)? else { return Ok(None) };
            let redirect = match &own {
                Some((port, redirect)) if is_loopback_address(text, *port) => redirect.as_str(),
                _ => MANUAL_LOGIN_REDIRECT_URI,
            };
            Ok(Some((parsed, redirect.to_string())))
        }
    };
    let (listener, server) = match (callback, own) {
        (Some(CallbackServer { code, server, .. }), Some((_, redirect))) => {
            let answered = async move { Ok((AuthCode { code: code.await?, state }, redirect)) };
            (Some(answered.boxed_local()), Some(server))
        }
        _ => (None, None),
    };
    let race = CodeRace::new(RaceOptions {
        listener,
        parse: Box::new(parse),
        signal,
        timeout_ms,
        on_settle: Box::new(move || {
            if let Some(server) = server {
                server.close();
            }
        }),
    });
    let (submit, settled) = race.handles();
    let exchange = exchange.unwrap_or_else(|| Rc::new(|args| Box::pin(exchange_code_for_tokens(args))));
    let tokens = detached(async move {
        let (answer, redirect_uri) = race.result().await?;
        console_log!("Exchanging authorization code for tokens...");
        let creds = exchange(CodeExchange {
            code: answer.code,
            state: answer.state,
            code_verifier: secrets.verifier,
            redirect_uri,
            token_endpoint,
            routing,
            expires_in: long_lived.then_some(LONG_LIVED_EXPIRES_IN),
        })
        .await?;
        if !long_lived {
            return Ok(creds);
        }
        let mut kept = json!({"accessToken": creds["accessToken"], "expiresAt": creds["expiresAt"]});
        for (key, value) in creds["issuedTo"].as_object().into_iter().flatten() {
            kept[key] = value.clone();
        }
        kept["longLived"] = json!(true);
        Ok(kept)
    });
    Ok(OAuthLogin { url, browser_url, submit, settled, tokens })
}

/// `teamrouter login` on the machine with the browser: open it and wait for the redirect. On a terminal the code page
/// is printed as the way out, and its code can be pasted meanwhile; without one there is nowhere to paste, and the URL
/// printed is the browser's own.
pub async fn login_oauth(routing: Option<RoutingProxy>, input: PasteInput) -> Result<Value> {
    let controller = AbortController::new();
    let options = OAuthLoginOptions { routing, signal: Some(controller.signal()), ..OAuthLoginOptions::default() };
    let flow = start_oauth_login(options).await?;
    let browser_url = flow.browser_url.as_ref().unwrap_or(&flow.url);
    console_log!("Opening browser for authentication...");
    open_browser(browser_url);
    if !input.is_tty {
        console_log!("If it doesn't open, visit:\n  {browser_url}\n");
        return flow.tokens.await;
    }
    console_log!("If it doesn't open, visit this on any device and paste the code it shows:\n  {}\n", flow.url);
    paste_from_terminal(PastePrompt {
        submit: flow.submit,
        settled: flow.settled,
        prompt: "Paste the code here (or wait for the browser): ".into(),
        on_end: Box::new(move || controller.abort()),
        input,
        output: None,
    });
    flow.tokens.await
}

/// `teamrouter login --token`, and `teamrouter login` on a remote session: a sign-in without a browser or a listener
/// here. The person opens the URL on any device and pastes the code the page shows. There is no timeout: nothing is
/// held open.
pub async fn login_oauth_with_pasted_code(
    routing: Option<RoutingProxy>,
    input: PasteInput,
    long_lived: bool,
    token_endpoint: Option<String>,
) -> Result<Value> {
    let controller = AbortController::new();
    let flow = start_oauth_login(OAuthLoginOptions {
        loopback: false,
        routing,
        signal: Some(controller.signal()),
        timeout_ms: 0.0,
        exchange: None,
        long_lived,
        token_endpoint,
    })
    .await?;
    console_log!("Authorization URL:");
    console_log!("  {}\n", flow.url);
    console_log!("Steps:");
    console_log!("  1. Open the URL above in a browser (on any device)");
    console_log!("  2. Log in to your Claude account");
    console_log!("  3. Copy the authorization code shown on the success page");
    console_log!("  4. Paste it below\n");
    paste_from_terminal(PastePrompt {
        submit: flow.submit,
        settled: flow.settled,
        prompt: "Paste authorization code (or full callback URL): ".into(),
        on_end: Box::new(move || controller.abort_with(Error::new("No authorization code provided"))),
        input,
        output: None,
    });
    flow.tokens.await
}

/// The way from a callback's request handler to whoever waits for its code; the first answer counts.
#[derive(Clone)]
pub(crate) struct CodeSettle(Rc<RefCell<Option<oneshot::Sender<Result<String>>>>>);

impl CodeSettle {
    pub fn new() -> (Self, LocalBoxFuture<'static, Result<String>>) {
        let (tx, rx) = oneshot::channel();
        let code = async move { rx.await.unwrap_or_else(|_| Err(Error::new("The callback listener is closed"))) };
        (Self(Rc::new(RefCell::new(Some(tx)))), Box::pin(code))
    }

    pub fn settle(&self, outcome: Result<String>) {
        if let Some(waiting) = self.0.borrow_mut().take() {
            let _ = waiting.send(outcome);
        }
    }
}

/// `new URL(req.url, 'http://localhost')`.
pub(crate) fn callback_url(req: &Request) -> Option<Url> {
    parse_url("http://localhost")
        .and_then(|base| {
            base.join(if req.url.is_empty() { "/" } else { &req.url }).map_err(|err| Error::new(err.to_string()))
        })
        .ok()
}

/// A small page for the browser.
pub(crate) fn answer_page(res: &Response, status: u16, title: &str, text: &str) {
    res.write_head(status, [("content-type", "text/html")]);
    res.end_with(format!("<html><body><h2>{title}</h2><p>{text}</p></body></html>"));
}

/// Refuse a callback without this login's state; `false` when it was refused. The state comes first, and a mismatch
/// settles nothing: the port is open while the user is in the browser, and a stray request must not end the login.
pub(crate) fn has_state(url: &Url, expected: &str, res: &Response) -> bool {
    let given = query_param(url, "state");
    if given.as_deref() == Some(expected) {
        return true;
    }
    answer_page(res, 400, "Invalid request", "State mismatch. You can close this tab.");
    false
}

fn answer_text(res: &Response, status: u16, text: &str) {
    res.write_head(status, Headers::new());
    res.end_with(text.to_string());
}

pub(crate) fn answer_bad_request(res: &Response) {
    answer_text(res, 400, "Bad request");
}

pub(crate) fn answer_not_found(res: &Response) {
    answer_text(res, 404, "Not found");
}

/// The loopback listener a browser is sent back to.
pub struct CallbackServer {
    pub port: u16,
    pub code: LocalBoxFuture<'static, Result<String>>,
    pub server: Server,
}

/// Listen for the browser on a free loopback port. How long to wait is the caller's business.
pub async fn start_callback_server(expected_state: &str) -> Result<CallbackServer> {
    let (settle, code) = CodeSettle::new();
    let state = expected_state.to_string();
    let server = Server::from_fn(move |req, res| {
        answer_callback(&req, &res, &state, &settle);
        std::future::ready(())
    });
    let address = server.listen(0, "127.0.0.1").await?;
    Ok(CallbackServer { port: address.port(), code, server })
}

fn answer_callback(req: &Request, res: &Response, state: &str, settle: &CodeSettle) {
    let Some(url) = callback_url(req) else { return answer_bad_request(res) };
    if url.path() != "/callback" {
        return answer_not_found(res);
    }
    if !has_state(&url, state, res) {
        return;
    }
    if let Some(error) = query_param(&url, "error") {
        answer_page(res, 200, "Authentication failed", "You can close this tab.");
        let description = query_param(&url, "error_description").unwrap_or_default();
        settle.settle(Err(Error::new(format!(
            "OAuth error: {} - {}",
            safe_line(&error, 80),
            safe_line(&description, 200)
        ))));
        return;
    }
    let Some(code) = query_param(&url, "code") else { return answer_not_found(res) };
    res.write_head(302, [("location", "https://platform.claude.com/oauth/code/success?app=claude-code")]);
    res.end();
    settle.settle(Ok(code));
}

#[cfg(test)]
mod login_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod usage_tests;
