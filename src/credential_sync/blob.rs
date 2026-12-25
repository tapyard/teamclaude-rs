//! What a row of the store holds: its key, the account and its tokens, or the mark that says neither.

use serde_json::{Value, json};

use crate::account_manager::{Account, AccountStatus, make_account};
use crate::identity::{AccountRecord, same_identity};
use crate::js::value::number;
use crate::js::{self, date};
use crate::provider::{Provider, provider_of};
use crate::refresh_token_expiry::{Tokens, set_refresh_token_expiry};
use crate::safe_text::safe_line;

/// Rows this program owns start with this; anything else in the store is left alone.
pub const KEY_PREFIX: &str = "teamrouter.";
const BLOB_VERSION: f64 = 1.0;

/// The identity fields that travel with a token, in the order they are copied.
const IDENTITY_FIELDS: [&str; 10] = [
    "accountUuid",
    "orgUuid",
    "orgName",
    "accountId",
    "userId",
    "organizationType",
    "rateLimitTier",
    "seatTier",
    "hasClaudeMax",
    "hasClaudePro",
];

// ── Keys ─────────────────────────────────────────────────────

/// A key segment: the characters the store is happy with, and never a slash.
fn segment(text: &str) -> String {
    let mut out = String::new();
    let mut replaced = false;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
            out.push(c);
            replaced = false;
        } else if !replaced {
            out.push('_');
            replaced = true;
        }
    }
    out.truncate(48);
    if out.is_empty() { "none".into() } else { out }
}

/// An OAuth login to a provider we refresh ourselves, identified well enough to be matched on another install.
fn is_identified(a: &(impl AccountRecord + ?Sized)) -> bool {
    a.kind() == "oauth"
        && a.upstream().is_none()
        && match a.provider() {
            Provider::Codex => a.account_id().is_some(),
            Provider::Anthropic => a.account_uuid().is_some(),
        }
}

/// The key by identity, never by the config id: every install of one person names one account alike.
fn key_of_identity(a: &(impl AccountRecord + ?Sized)) -> Option<String> {
    let key = match a.provider() {
        Provider::Codex => format!("{KEY_PREFIX}codex.{}", segment(a.account_id().unwrap_or(""))),
        Provider::Anthropic => format!(
            "{KEY_PREFIX}anthropic.{}.{}",
            segment(a.account_uuid().unwrap_or("")),
            segment(a.org_uuid().or(a.org_name()).unwrap_or("org"))
        ),
    };
    is_identified(a).then_some(key)
}

/// Whether the sync carries an account. A long-lived token is this install's own: never stored for the others, and never
/// replaced by a refreshing login stored by one of them.
pub fn is_syncable(a: &(impl AccountRecord + ?Sized)) -> bool {
    !a.is_long_lived() && is_identified(a)
}

/// The store key of an account, `None` when the sync does not carry it.
pub fn sync_key_for(a: &(impl AccountRecord + ?Sized)) -> Option<String> {
    key_of_identity(a).filter(|_| !a.is_long_lived())
}

/// The key a removal is recorded under: a long-lived account, which the sync does not carry, has the one its identity
/// would have. `None` without an identity.
pub(super) fn removal_key_for(a: &(impl AccountRecord + ?Sized)) -> Option<String> {
    key_of_identity(a)
}

// ── Contents ─────────────────────────────────────────────────

/// A running account as the record a row is written from.
pub(super) fn described(a: &Account) -> Value {
    json!({
        "name": a.name,
        "type": a.kind,
        "provider": a.provider.as_str(),
        "upstream": a.upstream,
        "longLived": a.long_lived,
        "accountUuid": a.account_uuid,
        "orgUuid": a.org_uuid,
        "orgName": a.org_name,
        "accountId": a.account_id,
        "userId": a.user_id,
        "organizationType": a.organization_type,
        "rateLimitTier": a.rate_limit_tier,
        "seatTier": a.seat_tier,
        "hasClaudeMax": a.has_claude_max,
        "hasClaudePro": a.has_claude_pro,
    })
}

/// A config entry as an account that is in no pool: identity and tokens, without the settings and their warnings.
pub(super) fn account_of(entry: &Value) -> Account {
    const READ: [&str; 10] = [
        "name",
        "type",
        "provider",
        "upstream",
        "longLived",
        "importFrom",
        "accessToken",
        "refreshToken",
        "expiresAt",
        "refreshTokenExpiresAt",
    ];
    let mut plain = json!({});
    for key in READ.into_iter().chain(IDENTITY_FIELDS) {
        copy(entry, &mut plain, key);
    }
    make_account(&plain, -1, None)
}

/// `if (from[key] != null) to[key] = from[key]`.
fn copy(from: &Value, to: &mut Value, key: &str) {
    if !from[key].is_null() {
        to[key] = from[key].clone();
    }
}

/// Version, provider, name and identity: what every row starts with.
fn identity_blob(account: &Value) -> Value {
    let mut blob = json!({"v": number(BLOB_VERSION), "provider": provider_of(account).as_str()});
    copy(account, &mut blob, "name");
    for field in IDENTITY_FIELDS {
        copy(account, &mut blob, field);
    }
    blob
}

/// The row of an account, a config entry or what `described` made, with the tokens it should carry.
///
/// The date the refresh token lapses is taken from `tokens`, never from the account: it describes that token.
pub fn encode_blob(account: &Value, tokens: &Tokens, now: f64, by: &str) -> Value {
    let mut blob = identity_blob(account);
    if let Some(token) = &tokens.access_token {
        blob["accessToken"] = json!(token);
    }
    if let Some(token) = &tokens.refresh_token {
        blob["refreshToken"] = json!(token);
    }
    blob["expiresAt"] = tokens.expires_at.map_or(Value::Null, number);
    set_refresh_token_expiry(&mut blob, tokens.refresh_token_expires_at);
    blob["updatedAt"] = number(now);
    blob["by"] = json!(by);
    blob
}

/// A row made only to be locked: the identity, and no token. It reads as no blob, so nothing adopts it, adds an account
/// from it or counts it as in need of a sign-in; the renewal under its lock writes the first token.
pub fn placeholder_blob(account: &Value, now: f64, by: &str) -> Value {
    let mut blob = identity_blob(account);
    blob["pending"] = json!(true);
    blob["updatedAt"] = number(now);
    blob["by"] = json!(by);
    blob
}

/// The account a write over an existing row is encoded from: what the row says is kept wherever the account says
/// nothing, and where they differ the one that carries the identity decides. An account without one was matched by its
/// refresh token alone; written as it stands, it would strip the row of the identity the others match it by, and rename
/// it. An account of another identity takes nothing from the row.
pub(super) fn over_row(blob: Option<&Value>, account: &Value) -> Value {
    let Some(blob) = blob else { return account.clone() };
    let known = is_syncable(account);
    if known && !same_identity(blob, account) {
        return account.clone();
    }
    let (first, then) = if known { (account, blob) } else { (blob, account) };
    let mut merged = account.clone();
    merged["name"] = first["name"].clone();
    for field in IDENTITY_FIELDS {
        let stated = if first[field].is_null() { &then[field] } else { &first[field] };
        merged[field] = stated.clone();
    }
    merged
}

/// The contents of a row, `None` when they are not tokens this version understands. Nothing is repaired or guessed.
pub fn decode_blob(text: &Value) -> Option<Value> {
    let mut blob = js::parse(text.as_str()?).ok()?;
    let text_in = |key: &str| blob[key].as_str();
    let ours = blob["v"].as_f64() == Some(BLOB_VERSION)
        && text_in("accessToken").is_some_and(|t| !t.is_empty())
        // An empty one says "needs a sign-in".
        && text_in("refreshToken").is_some()
        && blob["expiresAt"].as_f64().is_some_and(f64::is_finite)
        && text_in("name").is_some();
    if !ours {
        return None;
    }
    let lapses = blob["refreshTokenExpiresAt"].as_f64();
    set_refresh_token_expiry(&mut blob, lapses);
    Some(blob)
}

/// The time of the removal when the contents are a tombstone (`{"_deleted": <time>}`), else `None`.
pub fn tombstone_of(text: &Value) -> Option<f64> {
    let mark = js::parse(text.as_str()?).ok()?;
    let at = match &mark["_deleted"] {
        Value::Null => return None,
        Value::Number(n) => n.as_f64()?,
        written => date::parse(&js::string_of(written)),
    };
    at.is_finite().then_some(at)
}

/// The contents that say "removed", as of `now`.
pub fn tombstone(now: f64) -> Value {
    json!({"_deleted": date::iso_string(now)})
}

/// The config entry a row describes, for an install that does not have the account.
pub fn entry_from_blob(blob: &Value) -> Value {
    let mut entry = json!({"name": safe_line(blob["name"].as_str().unwrap_or(""), 128), "type": "oauth"});
    if js::truthy(&blob["provider"]) && blob["provider"] != "anthropic" {
        entry["provider"] = blob["provider"].clone();
    }
    for field in IDENTITY_FIELDS {
        copy(blob, &mut entry, field);
    }
    for field in ["accessToken", "refreshToken", "expiresAt"] {
        entry[field] = blob[field].clone();
    }
    copy(blob, &mut entry, "refreshTokenExpiresAt");
    entry
}

/// Whether a row is the "needs a sign-in" mark: emptied by an install whose copy of that token upstream rejected.
pub fn needs_sign_in(blob: Option<&Value>) -> bool {
    blob.is_some_and(|b| b["refreshToken"] == "")
}

// ── A row against an account ─────────────────────────────────

/// `Number(account.expiresAt) || 0`.
pub(super) fn expiry_of(account: &Account) -> f64 {
    account.expires_at.filter(|at| !at.is_nan()).unwrap_or(0.0)
}

pub(super) fn blob_expiry(blob: &Value) -> f64 {
    blob["expiresAt"].as_f64().unwrap_or(0.0)
}

/// The blob, unless it holds nothing to take: no tokens, the mark, or the very tokens the account has.
fn other_tokens<'a>(blob: Option<&'a Value>, account: &Account) -> Option<&'a Value> {
    blob.filter(|b| !needs_sign_in(Some(b)) && !same_tokens(b, &TokenPair::of(account)))
}

/// Whether a row carries a token that supersedes the account's: the later expiry, which a renewal always pushes on.
pub(super) fn supersedes(blob: Option<&Value>, account: &Account) -> bool {
    other_tokens(blob, account).is_some_and(|b| blob_expiry(b) > expiry_of(account))
}

/// Whether a row read under the lock, or while another install holds it, carries tokens to take instead of renewing our
/// own. The lock orders renewals, so other tokens were written by another install since we last took ours, and ours are
/// the stale copy, whatever the expiries say (another clock can stamp a renewal with an earlier one).
///
/// Except where taking the row back would revive a refresh token this install has used up: the pair its last renewal
/// started from (`renewed_from`), whoever wrote it; and a row this install itself wrote with an older token.
pub(super) fn held_elsewhere(
    blob: Option<&Value>,
    account: &Account,
    by: &str,
    renewed_from: Option<&TokenPair>,
) -> bool {
    other_tokens(blob, account).is_some_and(|b| {
        !renewed_from.is_some_and(|pair| same_tokens(b, pair))
            && !(b["by"] == by && blob_expiry(b) < expiry_of(account))
    })
}

/// Whether upstream rejected the token the account holds: it is in error, or still carries the refresh token that was
/// turned down, which a re-import of the same one does not lift.
pub fn is_in_error(account: &Account) -> bool {
    account.status == AccountStatus::Error || holds_dead_token(account)
}

fn holds_dead_token(account: &Account) -> bool {
    let dead = account.dead_refresh_token.as_ref().filter(|t| !t.is_empty());
    dead.is_some() && dead == account.refresh_token.as_ref()
}

/// Whether a row holds exactly the refresh token that was rejected here, still the account's own.
pub(super) fn holds_rejected_token(blob: Option<&Value>, account: &Account) -> bool {
    holds_dead_token(account) && blob.is_some_and(|b| b["refreshToken"].as_str() == account.refresh_token.as_deref())
}

/// Whether a row can bring an account in error back: other tokens than its own, and not the rejected one. The expiry
/// does not count, since the account's own token is dead either way.
pub(super) fn revives(blob: Option<&Value>, account: &Account) -> bool {
    let dead = account.dead_refresh_token.as_deref().filter(|t| !t.is_empty());
    other_tokens(blob, account).is_some_and(|b| dead.is_none() || b["refreshToken"].as_str() != dead)
}

/// The tokens a renewal started from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TokenPair {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

/// Whether a blob holds the tokens a pair names.
fn same_tokens(blob: &Value, pair: &TokenPair) -> bool {
    blob["accessToken"] == pair.access_token.as_str() && blob["refreshToken"].as_str() == pair.refresh_token.as_deref()
}

impl TokenPair {
    pub fn of(account: &Account) -> Self {
        Self { access_token: account.credential.clone(), refresh_token: account.refresh_token.clone() }
    }
}
