//! When an account's refresh token stops working (`src/refresh-token-expiry.js`).
//!
//! A Claude refresh token lives a fixed time from its sign-in, and a rotation does not extend it. The date is the one
//! that was stated, by the token endpoint or by the file an account was imported from. One case is assumed: a Claude
//! sign-in whose answer states no lifetime is given 30 days, as Claude Code does. An account without a date shows none.
//!
//! The date describes one family of refresh tokens. It follows a rotation, is replaced by a new sign-in, and is never
//! carried from one token to an unrelated one.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::Rc;

use serde_json::{Value, json};

use crate::clock::now_ms;
use crate::console::LineFn;
use crate::identity::AccountRecord;
use crate::js::value::number;
use crate::js::{self, date};
use crate::long_lived::LONG_LIVED_WARN_DAYS;
use crate::provider::{AccountLike, Provider};
use crate::safe_text::safe_line;

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// How many days ahead of a known expiry status and the log start to warn.
pub const REFRESH_TOKEN_WARN_DAYS: f64 = 5.0;

/// What a stated date may be and still be believed: further out than any refresh token lives, or long past, is a field
/// that means something else.
const MAX_AHEAD_MS: f64 = 10.0 * 365.0 * DAY_MS;
const MAX_PAST_MS: f64 = DAY_MS;

/// The tokens of an account: what the token endpoint answered, or what another place holds for it. `None` is a field
/// that was not stated.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tokens {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    /// Epoch ms.
    pub expires_at: Option<f64>,
    /// When the refresh token itself lapses, epoch ms.
    pub refresh_token_expires_at: Option<f64>,
}

impl Tokens {
    /// The tokens a config row or imported credentials hold.
    pub fn of(row: &Value) -> Self {
        let text = |key: &str| row[key].as_str().map(str::to_string);
        Self {
            access_token: text("accessToken"),
            refresh_token: text("refreshToken"),
            expires_at: row["expiresAt"].as_f64(),
            refresh_token_expires_at: row["refreshTokenExpiresAt"].as_f64(),
        }
    }

    /// Put these on a config row in place of the ones it has; what they do not state is taken off it.
    pub fn write_to(&self, row: &mut Value) {
        let Some(map) = row.as_object_mut() else { return };
        let fields = [
            ("accessToken", self.access_token.as_ref().map(|t| json!(t))),
            ("refreshToken", self.refresh_token.as_ref().map(|t| json!(t))),
            ("expiresAt", self.expires_at.map(number)),
        ];
        for (key, value) in fields {
            match value {
                Some(value) => map.insert(key.into(), value),
                None => map.shift_remove(key),
            };
        }
        set_refresh_token_expiry(row, self.refresh_token_expires_at);
    }

    /// These as an object, with the fields that are stated.
    pub fn to_value(&self) -> Value {
        let mut value = json!({});
        self.write_to(&mut value);
        value
    }
}

/// `value` when it can be a refresh token's expiry: epoch ms (below 1e11 is seconds, or a count) and not implausibly
/// far out. A date long past is one: a token that has expired keeps the date it expired on.
pub fn known_refresh_token_expiry(value: Option<f64>, now: f64) -> Option<f64> {
    value.filter(|at| *at >= 1e11 && *at <= now + MAX_AHEAD_MS)
}

/// A finite number from a number or a numeric string.
fn number_in(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if !js::trim(s).is_empty() => Some(js::parse_number(s)),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

/// The refresh-token expiry a token endpoint's answer states, epoch ms, `None` when it states none that can be
/// believed: `refresh_token_expires_in` (seconds from now) or `refresh_token_expires_at` (epoch seconds or ms, or an
/// ISO date), the sooner of the two. `states_refresh_token_expiry` tells a missing date from an incredible one.
pub fn refresh_token_expiry_from_response(data: &Value, now: f64) -> Option<f64> {
    let in_seconds = number_in(&data["refresh_token_expires_in"]).filter(|s| *s > 0.0).map(|s| now + s * 1000.0);
    let at = &data["refresh_token_expires_at"];
    let at = match number_in(at) {
        // Epoch seconds stay below 1e11 until the year 5138, epoch ms have been above it since 1973.
        Some(n) => (n > 0.0).then_some(if n < 1e11 { n * 1000.0 } else { n }),
        None => at.as_str().map(date::parse).filter(|ms| ms.is_finite()),
    };
    [in_seconds, at]
        .into_iter()
        .flatten()
        .filter(|ms| *ms > now - MAX_PAST_MS && *ms <= now + MAX_AHEAD_MS)
        .reduce(f64::min)
        .map(js::round)
}

/// Whether an answer states a refresh-token lifetime at all, believable or not. A sign-in whose answer states one that
/// is not believed gets no date: the provider did say something, and it was not 30 days.
pub fn states_refresh_token_expiry(data: &Value) -> bool {
    !data["refresh_token_expires_in"].is_null() || !data["refresh_token_expires_at"].is_null()
}

/// How long the refresh token of a Claude sign-in is taken to live when its answer stated no lifetime.
pub const ASSUMED_SIGN_IN_LIFETIME_MS: f64 = 30.0 * DAY_MS;

/// The tokens of a Claude sign-in whose answer stated no lifetime, dated 30 days from now. Without a refresh token
/// there is nothing to lapse. A date that turns out wrong corrects itself: a refresh that succeeds after it drops it.
pub fn sign_in_refresh_token_expiry(mut tokens: Tokens, now: f64) -> Tokens {
    if tokens.refresh_token.as_ref().is_some_and(|t| !t.is_empty()) {
        let stated = known_refresh_token_expiry(tokens.refresh_token_expires_at, now);
        tokens.refresh_token_expires_at = stated.or(Some(now + ASSUMED_SIGN_IN_LIFETIME_MS));
    }
    tokens
}

/// The earlier of two expiries, either of which may be unknown.
pub fn earlier_refresh_token_expiry(a: Option<f64>, b: Option<f64>, now: f64) -> Option<f64> {
    [a, b].into_iter().filter_map(|at| known_refresh_token_expiry(at, now)).reduce(f64::min)
}

/// Put an expiry on a record, or take the key off it when there is none.
pub fn set_refresh_token_expiry(record: &mut Value, value: Option<f64>) {
    let Some(map) = record.as_object_mut() else { return };
    match known_refresh_token_expiry(value, now_ms()) {
        Some(known) => map.insert("refreshTokenExpiresAt".into(), number(known)),
        None => map.shift_remove("refreshTokenExpiresAt"),
    };
}

/// The tokens a refresh returned, with the date of the family they belong to: the earlier of the one `held` before and
/// the one stated, since a rotation never pushes the date out. A held date that has passed was wrong, as the refresh
/// that just succeeded proves, and is dropped.
pub fn with_family_expiry(held: Option<f64>, mut tokens: Tokens, now: f64) -> Tokens {
    let kept = known_refresh_token_expiry(held, now).filter(|at| *at > now);
    tokens.refresh_token_expires_at = earlier_refresh_token_expiry(kept, tokens.refresh_token_expires_at, now);
    tokens
}

/// The expiry an account holds once `next` is installed over `held`, when `next` did not come from a refresh of `held`
/// made here: another refresh token brings its own date or none, the same one keeps the earlier.
pub fn expiry_after_replacement(held: &Tokens, next: &Tokens) -> Option<f64> {
    let now = now_ms();
    let given = next.refresh_token.as_ref().filter(|t| !t.is_empty());
    if given.is_some() && next.refresh_token != held.refresh_token {
        return known_refresh_token_expiry(next.refresh_token_expires_at, now);
    }
    earlier_refresh_token_expiry(held.refresh_token_expires_at, next.refresh_token_expires_at, now)
}

/// The command that signs an account in again. A plain login would turn a long-lived account into a refreshing one.
pub fn login_command_for(account: &(impl AccountRecord + ?Sized)) -> &'static str {
    if account.provider() == Provider::Codex {
        "teamclaude login --codex"
    } else if account.is_long_lived() {
        "teamclaude login --long-lived"
    } else {
        "teamclaude login"
    }
}

/// The local calendar day, `YYYY-MM-DD`.
pub fn local_date(ms: f64) -> String {
    date::local_fields(ms).map_or_else(|| "NaN-NaN-NaN".into(), |d| format!("{}-{:02}-{:02}", d.year, d.month, d.day))
}

/// How a known expiry reads.
#[derive(Clone, Debug, PartialEq)]
pub struct RefreshTokenExpiryView {
    pub expires_at: f64,
    pub expired: bool,
    pub warn: bool,
    /// Reads after "its refresh token": `expires in 6 days`, `expired`.
    pub phrase: String,
    /// The whole status cell, date included.
    pub text: String,
}

/// How an expiry reads at `now`, `None` when it is not known. `noun` is what lapses.
pub fn refresh_token_expiry_view(
    expires_at: Option<f64>,
    now: f64,
    noun: &str,
    warn_days: f64,
) -> Option<RefreshTokenExpiryView> {
    let at = known_refresh_token_expiry(expires_at, now_ms())?;
    let left = at - now;
    let expired = left <= 0.0;
    let days = (left / DAY_MS).floor();
    let phrase = if expired {
        "expired".to_string()
    } else if days < 1.0 {
        "expires in less than a day".into()
    } else {
        format!("expires in {days} day{}", if days == 1.0 { "" } else { "s" })
    };
    Some(RefreshTokenExpiryView {
        expires_at: at,
        expired,
        warn: left <= warn_days * DAY_MS,
        text: format!("{noun} {phrase} ({})", local_date(at)),
        phrase,
    })
}

fn expiring_token_noun(account: &(impl AccountRecord + ?Sized)) -> &'static str {
    if account.is_long_lived() { "long-lived token" } else { "refresh token" }
}

/// The view of an account for status and the TUI; `None` without a known date, and for an account in `error`, whose own
/// line says what to run. A long-lived account has no refresh token: what lapses is the token itself, a year after its
/// login, and the warning comes earlier, so that the yearly login is planned.
pub fn account_refresh_token_expiry(
    account: &(impl AccountRecord + ?Sized),
    now: f64,
) -> Option<RefreshTokenExpiryView> {
    if account.in_error() {
        return None;
    }
    let (expires_at, warn_days) = if account.is_long_lived() {
        (account.expires_at(), LONG_LIVED_WARN_DAYS)
    } else {
        (account.refresh_token_expires_at(), REFRESH_TOKEN_WARN_DAYS)
    };
    refresh_token_expiry_view(expires_at, now, expiring_token_noun(account), warn_days)
}

/// The line under an account's TUI row once the date is close or past, with the command that renews the sign-in.
pub fn refresh_token_expiry_warning(account: &(impl AccountRecord + ?Sized), now: f64) -> Option<String> {
    let view = account_refresh_token_expiry(account, now).filter(|view| view.warn)?;
    Some(format!("{} \u{2014} run: {}", view.text, login_command_for(account)))
}

/// The server's warning ahead of time: one line per account per day while its date is close. An account that is
/// disabled, or in `error`, is left out. The memory is this process's, so a restart says it again.
pub struct RefreshTokenExpiryWarner {
    log: LineFn,
    /// When each account was last warned about, by entry id, else by name.
    warned_at: RefCell<HashMap<String, f64>>,
}

impl Default for RefreshTokenExpiryWarner {
    fn default() -> Self {
        Self::new(Rc::new(|line| crate::console::error(line)))
    }
}

impl RefreshTokenExpiryWarner {
    pub fn new(log: LineFn) -> Self {
        Self { log, warned_at: RefCell::default() }
    }

    /// Log what is due and return those lines. `accounts` are borrows of all the manager's accounts, taken one at a
    /// time.
    pub fn check<A>(&self, accounts: impl IntoIterator<Item = A>) -> Vec<String>
    where
        A: Deref<Target: AccountRecord>,
    {
        let now = now_ms();
        let mut lines = Vec::new();
        let mut warned = self.warned_at.take();
        // An account that is gone takes its entry with it.
        let mut kept = HashMap::new();
        for account in accounts {
            let account = &*account;
            let key = account.id().or(account.name()).unwrap_or("").to_string();
            let mut last = warned.remove(&key).or(kept.get(&key).copied());
            let due = account.kind() == "oauth" && !account.disabled() && last.is_none_or(|at| now - at >= DAY_MS);
            if let Some(view) = account_refresh_token_expiry(account, now).filter(|view| due && view.warn) {
                last = Some(now);
                lines.push(format!(
                    "[TeamClaude] Account \"{}\": its {} {} \u{2014} run: {}",
                    safe_line(account.name().unwrap_or(""), 64),
                    expiring_token_noun(account),
                    view.phrase,
                    login_command_for(account)
                ));
            }
            if let Some(at) = last {
                kept.insert(key, at);
            }
        }
        self.warned_at.replace(kept);
        for line in &lines {
            (self.log)(line);
        }
        lines
    }
}

#[cfg(test)]
mod tests;
