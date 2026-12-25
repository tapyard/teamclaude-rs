//! Which account a record is (`src/identity.js`).
//!
//! A Claude account is a person (the account UUID) in an organization: one email can hold a corporate and a personal
//! plan, each with its own token and quota, so an identity without the organization would write one over the other. A
//! ChatGPT account has ids of its own and no Anthropic UUID; two providers are never one account.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use crate::account_manager::{Account, AccountStatus};
use crate::js::{self, truthy};
use crate::long_lived::is_long_lived;
use crate::provider::{AccountLike, Provider};

/// What is read of an account to tell it from others and to say when its sign-in lapses: a running account, or a
/// row of the config, of the credential store or of a status answer. An empty string is no value.
pub trait AccountRecord: AccountLike {
    fn id(&self) -> Option<&str>;
    fn name(&self) -> Option<&str>;
    fn user_id(&self) -> Option<&str>;
    fn account_uuid(&self) -> Option<&str>;
    fn org_uuid(&self) -> Option<&str>;
    fn org_name(&self) -> Option<&str>;
    fn disabled(&self) -> bool;
    /// `status === 'error'`.
    fn in_error(&self) -> bool;
    /// `isLongLived(account)`.
    fn is_long_lived(&self) -> bool;
    fn expires_at(&self) -> Option<f64>;
    fn refresh_token_expires_at(&self) -> Option<f64>;
}

fn text<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record[key].as_str().filter(|s| !s.is_empty())
}

impl AccountRecord for Value {
    fn id(&self) -> Option<&str> {
        text(self, "id")
    }
    fn name(&self) -> Option<&str> {
        self["name"].as_str()
    }
    fn user_id(&self) -> Option<&str> {
        text(self, "userId")
    }
    fn account_uuid(&self) -> Option<&str> {
        text(self, "accountUuid")
    }
    fn org_uuid(&self) -> Option<&str> {
        text(self, "orgUuid")
    }
    fn org_name(&self) -> Option<&str> {
        text(self, "orgName")
    }
    fn disabled(&self) -> bool {
        truthy(&self["disabled"])
    }
    fn in_error(&self) -> bool {
        self["status"] == "error"
    }
    fn is_long_lived(&self) -> bool {
        is_long_lived(self)
    }
    fn expires_at(&self) -> Option<f64> {
        self["expiresAt"].as_f64()
    }
    fn refresh_token_expires_at(&self) -> Option<f64> {
        self["refreshTokenExpiresAt"].as_f64()
    }
}

impl AccountRecord for Account {
    fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
    fn name(&self) -> Option<&str> {
        Some(&self.name)
    }
    fn user_id(&self) -> Option<&str> {
        self.user_id.as_deref()
    }
    fn account_uuid(&self) -> Option<&str> {
        self.account_uuid.as_deref()
    }
    fn org_uuid(&self) -> Option<&str> {
        self.org_uuid.as_deref()
    }
    fn org_name(&self) -> Option<&str> {
        self.org_name.as_deref()
    }
    fn disabled(&self) -> bool {
        self.disabled
    }
    fn in_error(&self) -> bool {
        self.status == AccountStatus::Error
    }
    fn is_long_lived(&self) -> bool {
        self.long_lived
    }
    fn expires_at(&self) -> Option<f64> {
        self.expires_at
    }
    fn refresh_token_expires_at(&self) -> Option<f64> {
        self.refresh_token_expires_at
    }
}

/// The organization of a record: its UUID, else its name.
pub fn org_key(account: &(impl AccountRecord + ?Sized)) -> Option<&str> {
    account.org_uuid().or(account.org_name())
}

/// Whether two records name one organization; `None` when they carry no field in common. Which of the two fields a
/// record has depends on what the profile returned at the time, so a UUID against a name is no evidence either way.
pub fn same_org(a: &(impl AccountRecord + ?Sized), b: &(impl AccountRecord + ?Sized)) -> Option<bool> {
    if let (Some(a), Some(b)) = (a.org_uuid(), b.org_uuid()) {
        return Some(a == b);
    }
    match (a.org_name(), b.org_name()) {
        (Some(a), Some(b)) => Some(a == b),
        _ => None,
    }
}

/// Codex: both name a ChatGPT account, and it is the same; members of one workspace share it and differ in user id.
fn same_codex(a: &(impl AccountRecord + ?Sized), b: &(impl AccountRecord + ?Sized)) -> Option<bool> {
    let same = a.account_id()? == b.account_id()?;
    Some(
        same && match (a.user_id(), b.user_id()) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        },
    )
}

/// Whether two records are the same account in the same organization.
///
/// By the ChatGPT ids when both have them, by the account UUID when both have one, else by name. An organization
/// that cannot be compared counts as the same, so that a login fills it in on an entry that never stored one instead
/// of adding a second.
pub fn same_identity(a: &(impl AccountRecord + ?Sized), b: &(impl AccountRecord + ?Sized)) -> bool {
    if a.provider() != b.provider() {
        return false;
    }
    if let Some(same) = same_codex(a, b) {
        return same;
    }
    if let (Some(person), Some(other)) = (a.account_uuid(), b.account_uuid()) {
        return person == other && same_org(a, b) != Some(false);
    }
    a.name() == b.name()
}

/// Whether two records are definitely not one account; anything unknown on either side means "cannot tell".
pub fn distinct_accounts(a: &(impl AccountRecord + ?Sized), b: &(impl AccountRecord + ?Sized)) -> bool {
    if a.provider() != b.provider() {
        return true;
    }
    if let Some(same) = same_codex(a, b) {
        return !same;
    }
    match (a.account_uuid(), b.account_uuid()) {
        (Some(person), Some(other)) => person != other || same_org(a, b) == Some(false),
        _ => false,
    }
}

/// The entry an incoming login updates, `None` to add a new one.
///
/// Evidence before guesses: the UUID with an organization both name, the UUID alone, then the identity rule, which can
/// fall back to the name, and at last the bare name where nothing contradicts it. A name taken for an identity too
/// early overwrites the other organization's entry, and the account is gone at the next start. From the third step on
/// only an entry of the same type counts: a login must not turn an API-key entry of its name into an OAuth one.
pub fn find_upsert_target(accounts: &[Value], incoming: &Value) -> Option<usize> {
    if let Some(uuid) = incoming.account_uuid() {
        let exact = accounts.iter().position(|a| a.account_uuid() == Some(uuid) && same_org(a, incoming) == Some(true));
        let by_uuid = || accounts.iter().position(|a| a.account_uuid().is_some() && same_identity(a, incoming));
        if let Some(found) = exact.or_else(by_uuid) {
            return Some(found);
        }
    }
    let same_type = |a: &Value| !a.is_null() && a.get("type") == incoming.get("type");
    accounts.iter().position(|a| same_type(a) && same_identity(a, incoming)).or_else(|| {
        accounts.iter().position(|a| same_type(a) && a.name() == incoming.name() && !distinct_accounts(a, incoming))
    })
}

/// Whether a sign-in meant to renew the entry at `index` may be saved onto it: it would land there anyway, or no entry
/// matches it and this one cannot be told apart from it.
pub fn sign_in_matches_entry(accounts: &[Value], index: usize, incoming: &Value) -> bool {
    let Some(entry) = accounts.get(index).filter(|e| !e.is_null()) else { return false };
    if entry.get("type") != incoming.get("type") || entry.provider() != incoming.provider() {
        return false;
    }
    match find_upsert_target(accounts, incoming) {
        Some(found) => found == index,
        None => !distinct_accounts(entry, incoming),
    }
}

/// The API-key entry named `name`. A Claude login is refused under such a name: a second entry of it could not be told
/// from the first by the commands and routes that go by name.
pub fn api_key_named<'a>(accounts: &'a [Value], name: &str) -> Option<&'a Value> {
    accounts.iter().find(|a| a["type"] == "apikey" && a.name() == Some(name))
}

/// `incoming` over the entry it updates. The name stays, since the operator chose it, and so does the id, by which a
/// running server finds the row to save the account's tokens to. `longLived` describes the incoming token, never the
/// entry; a long-lived login also drops `importFrom`, whose file would be read over the saved token at every load.
pub fn update_account_entry(prev: &Value, incoming: &Value) -> Value {
    let mut merged = prev.as_object().cloned().unwrap_or_default();
    for (key, value) in incoming.as_object().into_iter().flatten() {
        merged.insert(key.clone(), value.clone());
    }
    for key in ["name", "id"] {
        match prev.get(key) {
            Some(value) => merged.insert(key.into(), value.clone()),
            None => merged.shift_remove(key),
        };
    }
    merged.shift_remove(if incoming["longLived"] == Value::Bool(true) { "importFrom" } else { "longLived" });
    Value::Object(merged)
}

/// Where a Codex login is saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginTarget {
    /// `None` for a new row.
    pub index: Option<usize>,
    pub name: String,
}

/// The row of a Codex login and its name. An existing row keeps its name, which routes and pins refer to. A new one
/// that the operator did not name (`user_named`) is called by its email while no Codex row holds that, then
/// `email (plan)`, then `email (2)`: one person's personal plan and workspace sign in with one email, and rows of one
/// name cannot be told apart by any command.
pub fn codex_login_target(
    accounts: &[Value],
    incoming: &Value,
    user_named: bool,
    plan_type: Option<&str>,
) -> LoginTarget {
    let index = find_upsert_target(accounts, incoming);
    let name = match index {
        Some(i) => js::string_of(&accounts[i]["name"]),
        None => js::string_of(&incoming["name"]),
    };
    let taken: HashSet<&str> =
        accounts.iter().filter(|a| a.provider() == Provider::Codex).filter_map(AccountRecord::name).collect();
    if index.is_some() || user_named || !taken.contains(name.as_str()) {
        return LoginTarget { index, name };
    }
    // The plan is a claim in a token, and the name is typed back on the command line.
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let plan = plan_type.filter(|plan| (1..=32).contains(&plan.len()) && plan.chars().all(plain));
    let candidates = plan
        .map(str::to_string)
        .into_iter()
        .chain((2_u64..).map(|n| n.to_string()))
        .map(|tag| format!("{name} ({tag})"));
    let free = candidates.into_iter().find(|candidate| !taken.contains(candidate.as_str()));
    LoginTarget { index, name: free.unwrap_or(name) }
}

/// The email in a display name: without an " (org)" at the end.
pub fn email_of(account: &(impl AccountRecord + ?Sized)) -> &str {
    let name = account.name().unwrap_or("");
    // ` \(.*\)$` from the first place where it matches; `.` does not cross a line.
    match name.strip_suffix(')') {
        Some(inner) => {
            let last_line = inner.rsplit(['\n', '\r', '\u{2028}', '\u{2029}']).next().unwrap_or(inner);
            match last_line.split_once(" (") {
                Some((_, in_parentheses)) => &inner[..inner.len() - in_parentheses.len() - " (".len()],
                None => name,
            }
        }
        None => name,
    }
}

/// The accounts a name or email means: an exact name wins, otherwise the email. `org` narrows by the organization's
/// name or the start of its UUID.
pub fn match_accounts<'a>(accounts: &'a [Value], query: &str, org: Option<&str>) -> Vec<&'a Value> {
    let mut matches: Vec<&Value> = accounts.iter().filter(|a| a.name() == Some(query)).collect();
    if matches.is_empty() {
        matches = accounts.iter().filter(|a| email_of(*a) == query).collect();
    }
    if let Some(org) = org.filter(|o| !o.is_empty()) {
        matches.retain(|a| a.org_name() == Some(org) || a.org_uuid().is_some_and(|uuid| uuid.starts_with(org)));
    }
    matches
}

/// Whether a failed profile read proves the token dead: only a 401 does. A 5xx or a network error says nothing, and
/// neither does a 403, which upstream gives to a valid token from a region it does not serve.
pub fn is_token_rejection(profile: &Value) -> bool {
    profile["status"].as_f64() == Some(401.0)
}

/// Whether an OAuth account may be saved: with a name given by the caller, or a profile that says which one it is.
/// Never with a token upstream has refused, named or not: every request on it would fail.
pub fn can_upsert_oauth_account(profile: &Value, user_named: bool) -> bool {
    if is_token_rejection(profile) {
        return false;
    }
    user_named || (!truthy(&profile["error"]) && (truthy(&profile["accountUuid"]) || truthy(&profile["email"])))
}

/// The identity fields a profile states, none for a failed one: a field left out does not erase what is stored.
pub fn oauth_identity_fields(profile: &Value) -> Map<String, Value> {
    let known = |key: &&str| !truthy(&profile["error"]) && truthy(&profile[*key]);
    ["accountUuid", "orgUuid", "orgName"]
        .into_iter()
        .filter(known)
        .map(|key| (key.to_string(), json!(profile[key])))
        .collect()
}

#[cfg(test)]
mod tests;
