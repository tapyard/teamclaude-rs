//! The answers when no account serves a request (`src/server.js`, 4081–4305, 4538–4695): who was asked, what keeps each
//! of them out, and what the reader has to do about it.

use bytes::Bytes;
use serde_json::{Value, json};

use super::errors::VerificationHold;
use super::forward::ForwardContext;
use super::retry::Candidate;
use crate::account_manager::{Account, AccountManager, AccountRef, AccountStatus, refresh_held_until};
use crate::account_refusal::is_refused;
use crate::clock::now_ms;
use crate::js::{self, date::iso_string};
use crate::provider::{Provider, can_serve_provider};
use crate::safe_text::safe_line;
use crate::transport::{Headers, Response};

/// The accounts that could take this request but for their present state, disabled and cordoned ones included: those of
/// its provider that its model's route allows. Quota, holds and priorities are what the caller is measuring.
pub fn candidate_accounts(manager: &AccountManager, model: Option<&str>, provider: Provider) -> Vec<AccountRef> {
    let mut accounts = manager.list();
    accounts.retain(|a| a.with(|a| can_serve_provider(a, provider) && manager.route_allows(a, model)));
    accounts
}

/// A wait in seconds as a person would say it, rounded up to the unit shown.
pub fn format_wait(seconds: f64) -> String {
    if seconds < 120.0 {
        return format!("{}s", js::to_string(seconds));
    }
    let minutes = (seconds / 60.0).ceil() as u64;
    let two = |whole: u64, unit: &str, rest: u64, small: &str| {
        if rest > 0 { format!("{whole}{unit} {rest}{small}") } else { format!("{whole}{unit}") }
    };
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        two(minutes / 60, "h", minutes % 60, "m")
    } else {
        // Past a day the minutes are noise and go up into the hour.
        let hours = minutes.div_ceil(60);
        two(hours / 24, "d", hours % 24, "h")
    }
}

/// How many accounts the message names before "and N more": it is read in a client's one-line error.
const EXHAUSTED_MESSAGE_MAX_NAMES: usize = 3;

/// `account "a"`, or `accounts "a", "b" and 2 more`. The names come out of OAuth payloads.
fn named(accounts: &[&AccountRef]) -> String {
    let shown: Vec<String> = accounts
        .iter()
        .take(EXHAUSTED_MESSAGE_MAX_NAMES)
        .map(|a| format!("\"{}\"", safe_line(&a.name(), 64)))
        .collect();
    let more = accounts.len().saturating_sub(EXHAUSTED_MESSAGE_MAX_NAMES);
    let kind = if accounts.len() == 1 { "account" } else { "accounts" };
    let rest = if more > 0 { format!(" and {more} more") } else { String::new() };
    format!("{kind} {}{rest}", shown.join(", "))
}

/// The message of the proxy's own 429. It tells apart what the reader can do: sign in again, resolve what upstream
/// refused the account over, repair the account's proxy, or wait. An account counts as dead by its `error` status alone,
/// which is also what leaves its clocks out of the wait.
pub fn exhausted_message(candidates: &[Candidate], model: Option<&str>, retry_after: f64) -> String {
    let disabled = candidates.iter().filter(|c| c.account.borrow().disabled).count();
    let cordoned = candidates.iter().filter(|c| !c.account.borrow().disabled && c.cordoned).count();
    let eligible: Vec<&AccountRef> =
        candidates.iter().filter(|c| !c.cordoned && !c.account.borrow().disabled).map(|c| &c.account).collect();
    let scope = model.filter(|m| !m.is_empty()).map(|m| format!(" for {m}")).unwrap_or_default();
    let none = format!("No account can serve this request{scope}:");

    // Nobody eligible is no exhaustion: nothing will reset.
    if eligible.is_empty() {
        return if cordoned > 0 {
            let or_disabled = if disabled > 0 { format!(" or disabled ({disabled})") } else { String::new() };
            format!(
                "{none} every account eligible for it is cordoned ({cordoned}){or_disabled}, and a cordoned account takes no new conversations (teamrouter uncordon <account> puts one back)."
            )
        } else if disabled > 0 {
            format!("{none} every account eligible for it is disabled ({disabled}).")
        } else {
            format!(
                "{none} no configured account is eligible for it — check the model's route and which provider its accounts belong to."
            )
        };
    }
    let mut asides = Vec::new();
    if disabled > 0 {
        asides.push(format!("{disabled} more disabled"));
    }
    if cordoned > 0 {
        asides.push(format!("{cordoned} cordoned"));
    }
    let aside = if asides.is_empty() { String::new() } else { format!(" ({})", asides.join(", ")) };
    let when = if retry_after > 0.0 {
        format!(" Quota resets in {}.", format_wait(retry_after))
    } else {
        " Retry shortly.".into()
    };

    let now = now_ms();
    let is_dead = |a: &&AccountRef| a.borrow().status == AccountStatus::Error;
    let (refused, relogin): (Vec<&AccountRef>, Vec<&AccountRef>) =
        eligible.iter().copied().filter(is_dead).partition(|a| is_refused(&a.borrow()));
    let unreachable: Vec<&AccountRef> = eligible
        .iter()
        .copied()
        .filter(|a| !is_dead(a) && a.borrow().routing_failed_until.is_some_and(|until| until > now))
        .collect();
    let waiting = eligible.len() - refused.len() - relogin.len() - unreachable.len();
    let of_waiting = |one: &str, many: String| if waiting == 1 { one.to_string() } else { many };
    if waiting == eligible.len() {
        let pool = of_waiting("1 account", format!("{waiting} accounts"));
        return format!("{none} all {pool}{aside} are at their quota or rate limit.{when}");
    }

    let of = |list: &[&AccountRef], one: &'static str, many: &'static str| if list.len() == 1 { one } else { many };
    let mut blockers = Vec::new();
    if !relogin.is_empty() {
        blockers.push(format!(
            "{} {} re-login (run: teamrouter login)",
            named(&relogin),
            of(&relogin, "needs", "need")
        ));
    }
    if !refused.is_empty() {
        blockers.push(format!(
            "{} {} refused by upstream (see: teamrouter status)",
            named(&refused),
            of(&refused, "was", "were")
        ));
    }
    if !unreachable.is_empty() {
        blockers.push(format!(
            "{} cannot reach {} routing proxy (see: teamrouter routing <name>)",
            named(&unreachable),
            of(&unreachable, "its", "their")
        ));
    }
    let blockers = blockers.join("; ");
    // Nobody waits for a window, so no reset is promised.
    if waiting == 0 {
        return format!("{none} {blockers}, and no other account is eligible for it.{aside}");
    }
    let rest = of_waiting(
        "1 account is at its quota or rate limit",
        format!("{waiting} accounts are at their quota or rate limit"),
    );
    format!("{none} {blockers}; {rest}.{when}{aside}")
}

/// `error.details` beside `exhausted_message`: how a client tells this refusal from an upstream rate limit.
/// `resets_at` is null when the wait has no clock behind it.
pub fn exhausted_details(candidates: &[Candidate], retry_after: f64, reset_at: Option<f64>) -> Value {
    let any = candidates.iter().any(|c| !c.cordoned && !c.account.borrow().disabled);
    json!({
        "error_code": if any { "pool_exhausted" } else { "no_eligible_account" },
        "retry_after_seconds": js::value::number(retry_after),
        "resets_at": reset_at.filter(|_| any).map(iso_string),
    })
}

/// Whether a new sign-in is what brings the account back: it still holds the refresh token its endpoint refused, and
/// not over the account itself.
fn fixed_by_re_login(account: &Account) -> bool {
    account.dead_refresh_token.as_ref().is_some_and(|dead| !dead.is_empty())
        && account.dead_refresh_token == account.refresh_token
        && !is_refused(account)
}

fn re_login_advice(account: &Account) -> String {
    let remedy = account.error_reason.as_ref().map_or("", |reason| reason.remedy.as_str());
    format!("Re-add it with: {}", if remedy.is_empty() { "teamrouter login" } else { remedy })
}

/// One account upstream refused a request on.
#[derive(Clone, Debug)]
pub struct Refusal {
    pub account: AccountRef,
    /// 400, 401 or 403.
    pub status: u16,
    pub verification: Option<VerificationHold>,
}

/// Why each refused account failed, for the client; by its own record, since names are not unique. An account whose
/// token could not be renewed says that and why, which a sign-in mostly does not touch.
pub fn refusal_message(refusals: &[Refusal]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for Refusal { account, status, verification } in refusals {
        let a = account.borrow();
        let name = &a.name;
        let part = if let Some(hold) = verification {
            let link = hold.url.as_ref().map(|url| format!(" — complete it at {url}")).unwrap_or_default();
            format!(
                "upstream requires identity verification for account \"{name}\", whose credential itself is valid, so re-adding it will not help{link}"
            )
        } else if let Some(reason) = a.error_reason.as_ref().filter(|_| is_refused(&a)) {
            format!("upstream refused account \"{name}\": {}", reason.detail)
        } else if let Some(failure) = &a.last_refresh_failure {
            let advice = if fixed_by_re_login(&a) { format!(". {}", re_login_advice(&a)) } else { String::new() };
            format!("the token of \"{name}\" could not be renewed: {}{advice}", failure.reason)
        } else {
            format!(
                "upstream refused the credential for account \"{name}\" ({status}). Check the account, then re-add it with: teamrouter login"
            )
        };
        // Two accounts of one name with the same story are told once.
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    let text = parts.join("; ");
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Names for a message, each once.
pub fn names_of<'a>(accounts: impl IntoIterator<Item = &'a AccountRef>) -> Vec<String> {
    let mut names = Vec::new();
    for account in accounts {
        let name = account.name();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// An answer upstream gave, kept to be relayed when no other account serves the request.
#[derive(Clone, Debug)]
pub struct UpstreamAnswer {
    pub status: u16,
    pub headers: Headers,
    pub body: Bytes,
}

impl ForwardContext {
    /// The pinned account was removed while the request waited: the answer of a pin that names no account.
    pub fn respond_pin_gone(&mut self, res: &Response) {
        let Some(pin) = &self.pin else { return };
        self.outcome.status = Some(404);
        self.outcome.account = Some(format!("(unknown pin: \"{}\")", pin.unknown.label));
        if res.client_gone() {
            self.outcome.abandoned = true;
        } else if !res.headers_sent() {
            self.outcome.delivered = true;
            res.send_json(404, &error_body("not_found_error", &pin.unknown.message));
        }
    }

    /// Every account the request reached held an expired token that could not be renewed. 503 until a renewal may be
    /// tried again; never a 401 or 403, since the client's own credential is fine.
    pub fn respond_unrenewed(&mut self, res: &Response) {
        let names = names_of(self.unrenewed.iter());
        let quoted: Vec<String> = names.iter().map(|n| format!("\"{}\"", safe_line(n, 64))).collect();
        let reasons: Vec<String> = self
            .unrenewed
            .iter()
            .filter_map(|a| a.with(|a| a.last_refresh_failure.as_ref().map(|f| f.reason.clone())))
            .collect();
        let advice = self.unrenewed.iter().find_map(|a| a.with(|a| fixed_by_re_login(a).then(|| re_login_advice(a))));
        let now = now_ms();
        let held = self.unrenewed.iter().map(|a| a.with(refresh_held_until) - now).fold(0.0, f64::max);
        let retry_after = if held > 0.0 { (held / 1000.0).ceil() } else { 30.0 };
        self.outcome.status = Some(503);
        self.outcome.account = Some(format!("({} not renewed)", names.join(", ")));
        if res.headers_sent() {
            return;
        }
        let because = if reasons.is_empty() { String::new() } else { format!(" ({})", reasons.join("; ")) };
        let message = format!(
            "No account served this request: the token of {} has expired and could not be renewed{because}.{}",
            quoted.join(", "),
            advice.map_or(" Retry shortly.".into(), |advice| format!(" {advice}"))
        );
        respond(res, 503, Some(retry_after), &error_body("overloaded_error", &message));
    }

    /// No account's ChatGPT plan serves the model. A 400, as upstream gave it: anything else would have the client
    /// retry. Its own body when this request drew one, else one built for this request's model.
    pub fn respond_model_unsupported(&mut self, res: &Response, denied: &[AccountRef]) {
        self.outcome.status = Some(400);
        self.outcome.delivered = true;
        let names: Vec<String> = denied.iter().map(AccountRef::name).collect();
        self.outcome.account = Some(format!("({} model unsupported)", names.join(", ")));
        if res.headers_sent() || res.client_gone() {
            return;
        }
        if let Some((body, content_type)) = &self.model_unsupported {
            let content_type = content_type.as_deref().filter(|t| !t.is_empty()).unwrap_or("application/json");
            res.write_head(400, [("content-type", content_type)]);
            return res.end_with(body.clone());
        }
        let message = format!(
            "The '{}' model is not supported when using Codex with a ChatGPT account.",
            safe_line(self.model.as_deref().unwrap_or(""), 64)
        );
        res.send_json(400, &json!({"error": {"type": "invalid_request_error", "message": message}}));
    }

    /// Relay a credits refusal to the client whose request drew it.
    pub fn respond_credits_required(&mut self, res: &Response, answer: UpstreamAnswer) {
        self.outcome.status = Some(answer.status);
        self.outcome.delivered = true;
        if !res.headers_sent() && !res.client_gone() {
            res.write_head(answer.status, answer.headers);
            res.end_with(answer.body);
        }
    }
}

/// A whole JSON answer, with a `retry-after` in seconds.
pub fn respond(res: &Response, status: u16, retry_after: Option<f64>, body: &Value) {
    let mut headers = Headers::from([("content-type", "application/json")]);
    if let Some(seconds) = retry_after {
        headers.set("retry-after", js::to_string(seconds));
    }
    res.write_head(status, headers);
    res.end_with(js::stringify(body));
}

/// An error in Anthropic's shape.
pub fn error_body(kind: &str, message: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": message}})
}

/// Answer with an error of the proxy's own, unless something was sent already or nobody is left to read it.
pub fn answer(res: &Response, status: u16, retry_after: Option<f64>, kind: &str, message: &str) {
    if !res.headers_sent() && !res.client_gone() {
        respond(res, status, retry_after, &error_body(kind, message));
    }
}

#[cfg(test)]
mod tests;
