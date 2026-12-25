//! One running account: its fields and how they are read from a config entry (`src/account-manager.js`, 36–950).
//!
//! Everything that turns a raw setting into what the manager works with is here too: a value refused at startup must
//! be refused by a reload in the same way, so both come through these functions.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use futures_util::future::{LocalBoxFuture, Shared};
use indexmap::IndexMap;
use serde_json::Value;

use crate::account_routing::{RoutingProxy, describe_routing, parse_routing_url};
use crate::api_credit::{account_credit, empty_credit_state};
use crate::clock::now_ms;
use crate::config::{Settled, WriteOutcome};
use crate::ends_at::parse_ends_at;
use crate::js::{self, truthy};
use crate::long_lived::is_long_lived;
use crate::model::sanitize_switch_threshold;
use crate::provider::{DEFAULT_PROVIDER, Provider, provider_of};
use crate::refresh_token_expiry::known_refresh_token_expiry;
use crate::safe_text::safe_line;
use crate::upstream_proxy::{ListenAddress, is_self_proxy};
use crate::{console_log, console_warn};

/// Shared reference to an account; the account itself, not its place in the list. Equality is identity.
///
/// Many of the sample's readers write: a hold or a ramp that has lapsed is cleared by whoever looks at it. So a reader
/// takes a view of the account, not a lock on it, and a change made meanwhile succeeds: with a plain `RefCell` that is a
/// panic, on the one request that meets the lapse. The view then shows the state before the change, which the sample
/// never sees; a debug build refuses such a change (`expect_unread`), so that the tests find the place.
///
/// Inside `update` the account cannot be read through another `AccountRef`: change only what the closure is given.
#[derive(Clone, Debug)]
pub struct AccountRef(Rc<AccountCell>);

pub type AccountCell = RefCell<Rc<Account>>;

/// Names an account for what is remembered beside it, without keeping it alive.
pub type WeakAccount = Weak<AccountCell>;

/// An account as it was when it was looked at. Copy out of it what is needed later: while it is held the account should
/// not change.
pub struct AccountView(Rc<Account>);

impl std::ops::Deref for AccountView {
    type Target = Account;

    fn deref(&self) -> &Account {
        &self.0
    }
}

impl std::fmt::Debug for AccountView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl AccountRef {
    pub fn new(account: Account) -> Self {
        Self(Rc::new(RefCell::new(Rc::new(account))))
    }

    /// The account as it is now.
    pub fn borrow(&self) -> AccountView {
        AccountView(self.0.borrow().clone())
    }

    /// Read from the account.
    pub fn with<T>(&self, f: impl FnOnce(&Account) -> T) -> T {
        f(&self.borrow())
    }

    /// Change the account.
    #[track_caller]
    pub fn update<T>(&self, f: impl FnOnce(&mut Account) -> T) -> T {
        self.expect_unread();
        // Copies the account when a view of it is held.
        f(Rc::make_mut(&mut self.0.borrow_mut()))
    }

    /// Said by a method that may change the account, whether or not it does this time: in a debug build a caller that
    /// holds a view of it fails here every time, not only when a window has just lapsed.
    #[track_caller]
    pub(crate) fn expect_unread(&self) {
        if cfg!(debug_assertions) {
            let account = self.0.borrow();
            assert!(
                Rc::strong_count(&account) == 1,
                "account {:?} may change while a view of it is held: copy out what is needed first",
                account.name
            );
        }
    }

    /// A handle that does not keep the account alive, for what is remembered beside it (`reset_readings`).
    pub fn downgrade(&self) -> WeakAccount {
        Rc::downgrade(&self.0)
    }

    /// Its place in the list now; -1 once it was removed.
    pub fn index(&self) -> i64 {
        self.0.borrow().index
    }

    pub fn name(&self) -> String {
        self.0.borrow().name.clone()
    }

    /// Lower serves first.
    pub(super) fn priority(&self) -> f64 {
        self.0.borrow().priority
    }
}

impl PartialEq for AccountRef {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for AccountRef {}

/// A set of accounts in the order they were added (the sample's `new Set()` of accounts): the few a request has
/// tried or was refused by.
#[derive(Clone, Debug, Default)]
pub struct AccountSet(Vec<AccountRef>);

impl AccountSet {
    pub fn insert(&mut self, account: &AccountRef) {
        if !self.contains(account) {
            self.0.push(account.clone());
        }
    }

    pub fn contains(&self, account: &AccountRef) -> bool {
        self.0.contains(account)
    }

    pub fn retain(&mut self, keep: impl FnMut(&AccountRef) -> bool) {
        self.0.retain(keep);
    }

    pub fn iter(&self) -> impl Iterator<Item = &AccountRef> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Their places in the list now, for the manager's methods; -1 for each that was removed (`indicesOf`).
    pub fn indices(&self) -> std::collections::HashSet<i64> {
        self.0.iter().map(AccountRef::index).collect()
    }
}

/// `account.status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccountStatus {
    #[default]
    Active,
    Throttled,
    Exhausted,
    Error,
}

impl AccountStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Throttled => "throttled",
            Self::Exhausted => "exhausted",
            Self::Error => "error",
        }
    }
}

/// Why an account went to `error` (`errorReason`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ErrorReason {
    pub code: String,
    pub detail: String,
    pub since: f64,
    /// The command that brings it back.
    pub remedy: String,
    pub link: Option<String>,
}

/// The plan an account used to have (`subscriptionLost`).
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptionLost {
    pub plan: String,
    pub since: f64,
}

/// An organization's OAuth policy denial (`entitlementDenial`).
#[derive(Clone, Debug, PartialEq)]
pub struct EntitlementDenial {
    pub detail: Option<String>,
    pub since: f64,
    pub count: u32,
}

/// A model a Codex account's plan refused.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelDenial {
    pub model: String,
    pub until: Option<f64>,
    pub detail: Option<String>,
    pub since: f64,
    pub count: u32,
    pub epoch: u64,
}

/// A model family the plan wants usage credits for.
#[derive(Clone, Debug, PartialEq)]
pub struct FamilyRefusal {
    pub family: String,
    pub model: Option<String>,
    /// `not-in-plan` or `allowance-spent`.
    pub reason: String,
    pub detail: Option<String>,
    pub since: f64,
    pub count: u32,
    pub until: Option<f64>,
    pub armed_at: f64,
    pub epoch: u64,
}

/// Which hold a billing refusal armed (`billingHold`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BillingHold {
    /// Until the credit cycle renews.
    Credit,
    Cooldown,
}

/// Why the last token refresh failed.
#[derive(Clone, Debug, PartialEq)]
pub struct RefreshFailure {
    pub at: f64,
    pub reason: String,
    pub status: Option<u16>,
}

/// The save of a rotated token that was published before it reached the disk.
#[derive(Clone)]
pub struct PersistPending {
    pub generation: u64,
    /// Resolves with the outcome of the write in the end; never `Pending`.
    pub settled: Settled<WriteOutcome>,
}

/// A weekly bucket scoped to a model family (`quota.scopedWeekly`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowReading {
    pub utilization: Option<f64>,
    pub reset_at: Option<f64>,
}

/// A model-scoped weekly bucket of a Codex account.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexModelBucket {
    pub name: String,
    pub utilization: Option<f64>,
    pub reset_at: Option<f64>,
    pub seen_at: f64,
}

/// Paid overage (`quota.spend`), in minor units of its own currency.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spend {
    pub enabled: bool,
    pub used_minor: Option<f64>,
    pub limit_minor: Option<f64>,
    pub currency: Option<String>,
    pub exponent: f64,
    pub user_disabled: bool,
    pub disabled_reason: Option<String>,
}

/// A third-party backend's own reading (`quota.backend`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BackendQuota {
    pub label: String,
    pub text: String,
    pub utilization: Option<f64>,
    pub at: f64,
    pub five_hour: Option<WindowReading>,
    pub weekly: Option<WindowReading>,
    pub monthly: Option<WindowReading>,
}

/// Codex reset credits or banked Claude resets (`quota.resetCredits`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResetCredits {
    pub available: f64,
    pub applicable: Option<f64>,
    pub seen_at: f64,
    pub expires_at: Option<f64>,
    pub fable: Option<f64>,
    pub fable_expires_at: Option<f64>,
}

/// What is known of an account's quota (`emptyQuota` and `CodexLearnedQuota`). Utilizations are 0 to 1, times
/// epoch ms. `None` is "not known", never zero.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Quota {
    // API-key rate limits.
    pub tokens_limit: Option<f64>,
    pub tokens_remaining: Option<f64>,
    pub requests_limit: Option<f64>,
    pub requests_remaining: Option<f64>,
    /// RFC 3339, as the header states it.
    pub resets_at: Option<String>,
    // Subscription windows.
    pub unified_5h: Option<f64>,
    pub unified_7d: Option<f64>,
    pub unified_7d_sonnet: Option<f64>,
    pub unified_7d_fable: Option<f64>,
    pub unified_5h_reset: Option<f64>,
    pub unified_7d_reset: Option<f64>,
    pub unified_7d_sonnet_reset: Option<f64>,
    pub unified_7d_fable_reset: Option<f64>,
    // When each was last stated by upstream.
    pub unified_5h_seen_at: Option<f64>,
    pub unified_7d_seen_at: Option<f64>,
    pub unified_7d_sonnet_seen_at: Option<f64>,
    pub unified_7d_fable_seen_at: Option<f64>,
    /// `allowed`, `allowed_warning` or `rejected`.
    pub unified_status: Option<String>,
    pub unified_status_seen_at: Option<f64>,
    /// `Some(false)`: the plan has no such window.
    pub weekly_window_stated: Option<bool>,
    pub session_window_stated: Option<bool>,
    pub scoped_weekly: IndexMap<String, WindowReading>,
    pub spend: Option<Spend>,
    pub backend: Option<BackendQuota>,
    pub reset_credits: Option<ResetCredits>,
    /// Until when a Claude reset attempt holds the whole Claude pool.
    pub claude_reset_hold_until: Option<f64>,
    // Codex.
    pub plan_type: Option<String>,
    pub codex_model_buckets: IndexMap<String, CodexModelBucket>,
    /// Upstream has answered, so an empty table above says that it named none. For display only.
    pub codex_model_buckets_read: bool,
    /// Model → the limit it was last metered on.
    pub codex_model_limits: IndexMap<String, String>,
}

/// One of the four subscription windows of a quota, to change.
pub struct WindowMut<'a> {
    pub utilization: &'a mut Option<f64>,
    pub reset_at: &'a mut Option<f64>,
    pub seen_at: &'a mut Option<f64>,
}

impl WindowMut<'_> {
    /// Forget the reading: the value, its reset and when it was seen.
    pub fn clear(self) {
        *self.utilization = None;
        *self.reset_at = None;
        *self.seen_at = None;
    }
}

impl Quota {
    /// `quota[bucket]` of a subscription window; a bucket a route made up has no reading.
    pub fn utilization(&self, bucket: &str) -> Option<f64> {
        match bucket {
            "unified5h" => self.unified_5h,
            "unified7d" => self.unified_7d,
            "unified7dSonnet" => self.unified_7d_sonnet,
            "unified7dFable" => self.unified_7d_fable,
            _ => None,
        }
    }

    /// `` quota[`${bucket}Reset`] ``.
    pub fn reset_of(&self, bucket: &str) -> Option<f64> {
        match bucket {
            "unified5h" => self.unified_5h_reset,
            "unified7d" => self.unified_7d_reset,
            "unified7dSonnet" => self.unified_7d_sonnet_reset,
            "unified7dFable" => self.unified_7d_fable_reset,
            _ => None,
        }
    }

    /// `` quota[`${bucket}SeenAt`] ``.
    pub fn seen_at(&self, bucket: &str) -> Option<f64> {
        match bucket {
            "unified5h" => self.unified_5h_seen_at,
            "unified7d" => self.unified_7d_seen_at,
            "unified7dSonnet" => self.unified_7d_sonnet_seen_at,
            "unified7dFable" => self.unified_7d_fable_seen_at,
            _ => None,
        }
    }

    pub fn window_mut(&mut self, bucket: &str) -> Option<WindowMut<'_>> {
        let (utilization, reset_at, seen_at) = match bucket {
            "unified5h" => (&mut self.unified_5h, &mut self.unified_5h_reset, &mut self.unified_5h_seen_at),
            "unified7d" => (&mut self.unified_7d, &mut self.unified_7d_reset, &mut self.unified_7d_seen_at),
            "unified7dSonnet" => {
                (&mut self.unified_7d_sonnet, &mut self.unified_7d_sonnet_reset, &mut self.unified_7d_sonnet_seen_at)
            }
            "unified7dFable" => {
                (&mut self.unified_7d_fable, &mut self.unified_7d_fable_reset, &mut self.unified_7d_fable_seen_at)
            }
            _ => return None,
        };
        Some(WindowMut { utilization, reset_at, seen_at })
    }

    /// Forget upstream's verdict.
    pub(super) fn clear_status(&mut self) {
        self.unified_status = None;
        self.unified_status_seen_at = None;
    }
}

/// Cache tokens by weekly bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BucketUsage {
    pub cache_read_tokens: f64,
    pub cache_creation_tokens: f64,
}

/// Tokens and requests served since the start.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountUsage {
    pub total_input_tokens: f64,
    pub total_output_tokens: f64,
    pub total_cache_read_tokens: f64,
    pub total_cache_creation_tokens: f64,
    pub by_bucket: IndexMap<String, BucketUsage>,
    pub total_requests: u64,
    /// Epoch ms; the sample keeps the ISO string.
    pub last_used: Option<f64>,
    /// Which models it served and when each was last seen, the latest first; `recentModels`, absent while empty.
    pub recent_models: IndexMap<String, f64>,
}

/// The refresh in flight, for callers to join.
pub type RefreshInFlight = Shared<LocalBoxFuture<'static, ()>>;

/// A running account. Names follow the sample's in snake_case; `type` is `kind`.
#[derive(Clone, Default)]
pub struct Account {
    /// Its place in the list; -1 once removed. A task that outlives a removal must not act on its old place.
    pub index: i64,
    /// The id of the config entry it was built from; pairs the two lists.
    pub id: Option<String>,
    pub name: String,
    /// `type`: `oauth` or `apikey`.
    pub kind: String,
    pub provider: Provider,
    /// Codex's id of the ChatGPT account, sent as a header.
    pub account_id: Option<String>,
    pub user_id: Option<String>,
    /// Anthropic's, patched into request bodies.
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub org_name: Option<String>,
    pub organization_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub seat_tier: Option<String>,
    pub has_claude_max: Option<bool>,
    pub has_claude_pro: Option<bool>,
    pub subscription_lost: Option<SubscriptionLost>,
    /// Lower serves first.
    pub priority: f64,
    /// Where the TUI lists it; nothing else reads it.
    pub display_order: Option<f64>,
    pub disabled: bool,
    /// Takes no new conversation, keeps those it has.
    pub cordoned: bool,
    /// When the operator knows it stops being usable, epoch ms; for ranking only.
    pub ends_at: Option<f64>,
    /// A cap: a number, or a table by bucket. `Null` when absent.
    pub max_usage: Value,
    pub max_spend: Option<f64>,
    /// Overrides the fleet's: a number, or a table by bucket. `Null` when absent.
    pub switch_threshold: Value,
    pub allow_extra_usage: bool,
    pub prefer_extra_usage: bool,
    pub routing: Option<RoutingProxy>,
    /// `accounts[].credit`, validated (`accountCredit`), and what was learned about it. `Null` when absent.
    pub credit_config: Value,
    pub credit_state: Value,
    /// `false`: never spend a reset credit of this one.
    pub auto_redeem_reset: bool,
    /// Held back until the rest of the pool is dry.
    pub after_resets: bool,
    pub local_ai: bool,
    pub upstream: Option<String>,
    /// Client model → the model sent. `Null` when absent.
    pub model_map: Value,
    pub strip_request_fields: Value,
    pub message_threads: bool,
    pub thread_refusal_reported: bool,
    pub models: Value,
    pub long_lived: bool,
    /// The access token or the API key.
    pub credential: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<f64>,
    pub refresh_token_expires_at: Option<f64>,

    // What was observed since.
    pub status: AccountStatus,
    pub error_reason: Option<ErrorReason>,
    /// No quota is known yet; the first answer triggers a new selection.
    pub probing: bool,
    pub requalify: bool,
    /// A session window that gated this account has just run out.
    pub session_reset_pending: bool,
    pub quota: Quota,
    pub usage: AccountUsage,
    pub rate_limited_until: Option<f64>,
    pub throttled_at: Option<f64>,
    pub entitlement_denied_until: Option<f64>,
    pub entitlement_denial: Option<EntitlementDenial>,
    pub entitlement_epoch: u64,
    /// By model exactly as sent; the order is recency.
    pub model_denials: IndexMap<String, ModelDenial>,
    pub model_denial_epoch: u64,
    pub family_refusals: IndexMap<String, FamilyRefusal>,
    pub family_refusal_epoch: u64,
    pub routing_failed_until: Option<f64>,
    pub credential_rejected_until: Option<f64>,
    pub credential_rejections: u32,
    pub billing_rejected_until: Option<f64>,
    pub billing_hold: Option<BillingHold>,
    pub billing_rejections: u32,
    /// Requests sent whose head has not arrived.
    pub in_flight: u32,
    pub activity_seq: u64,
    pub activity_open: u32,
    pub activity_ended_at: f64,
    pub ramp_started_at: Option<f64>,
    pub paused_until: Option<f64>,

    // The sample's underscored fields.
    pub last_refresh_at: Option<f64>,
    pub dead_refresh_token: Option<String>,
    pub refresh_held_until: Option<f64>,
    /// The one token the hold is for; `None` for every token.
    pub refresh_held_token: Option<String>,
    pub minted: bool,
    pub last_refresh_failure: Option<RefreshFailure>,
    pub refresh_in_flight: Option<RefreshInFlight>,
    pub persist_pending: Option<PersistPending>,
}

impl std::fmt::Debug for Account {
    /// Name and state; never a credential.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Account({:?} #{} {} {})", self.name, self.index, self.kind, self.status.as_str())
    }
}

fn text(entry: &Value, key: &str) -> Option<String> {
    entry[key].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn or_null(value: &Value) -> Value {
    if truthy(value) { value.clone() } else { Value::Null }
}

/// An entry's name in a line of the log.
fn shown_name(entry: &Value) -> String {
    safe_line(entry["name"].as_str().unwrap_or(""), 64)
}

/// Build a running account from a config entry; for the constructor and for accounts added later alike.
/// `listener` is this server's own address, to refuse a routing that leads back to it.
pub fn make_account(entry: &Value, index: i64, listener: Option<&ListenAddress>) -> Account {
    let long_lived = is_long_lived(entry);
    let extra_usage = account_allows_extra_usage(entry);
    // Said here and not on every reload. These name money the operator meant to spend, so doing nothing about them
    // must not be silent.
    let ignored = |key: &str| entry[key] == Value::Bool(true) && !extra_usage;
    let name = shown_name(entry);
    if ignored("allowExtraUsage") {
        console_warn!(
            "[TeamClaude] Account \"{name}\": allowExtraUsage is ignored — only an Anthropic OAuth account can serve on extra usage"
        );
    }
    if ignored("preferExtraUsage") {
        console_warn!(
            "[TeamClaude] Account \"{name}\": preferExtraUsage is ignored: set allowExtraUsage: true on an Anthropic OAuth account"
        );
    }
    Account {
        index,
        id: text(entry, "id"),
        name: js::string_of(&entry["name"]),
        kind: js::string_of(&entry["type"]),
        provider: provider_of(entry),
        account_id: text(entry, "accountId"),
        user_id: text(entry, "userId"),
        account_uuid: text(entry, "accountUuid"),
        org_uuid: text(entry, "orgUuid"),
        org_name: text(entry, "orgName"),
        organization_type: text(entry, "organizationType"),
        rate_limit_tier: text(entry, "rateLimitTier"),
        seat_tier: text(entry, "seatTier"),
        has_claude_max: entry["hasClaudeMax"].as_bool(),
        has_claude_pro: entry["hasClaudePro"].as_bool(),
        priority: account_priority(entry),
        display_order: entry["displayOrder"].as_f64(),
        disabled: truthy(&entry["disabled"]),
        cordoned: truthy(&entry["cordoned"]),
        ends_at: account_ends_at(entry),
        max_usage: entry["maxUsage"].clone(),
        max_spend: entry["maxSpend"].as_f64(),
        switch_threshold: account_switch_threshold(entry),
        allow_extra_usage: extra_usage,
        prefer_extra_usage: extra_usage && entry["preferExtraUsage"] == Value::Bool(true),
        routing: account_routing(entry, listener),
        credit_config: account_credit(entry),
        credit_state: empty_credit_state(),
        auto_redeem_reset: entry["autoRedeemReset"] != Value::Bool(false),
        after_resets: entry["afterResets"] == Value::Bool(true),
        local_ai: entry["localAI"] == Value::Bool(true),
        upstream: text(entry, "upstream"),
        model_map: or_null(&entry["modelMap"]),
        strip_request_fields: or_null(&entry["stripRequestFields"]),
        message_threads: entry["messageThreads"] == Value::Bool(true),
        models: or_null(&entry["models"]),
        long_lived,
        credential: text(entry, "accessToken").or_else(|| text(entry, "apiKey")).unwrap_or_default(),
        refresh_token: if long_lived { None } else { text(entry, "refreshToken") },
        // One that is no time stays a NaN, which counts as reached: a refresh puts a usable one in its place.
        expires_at: Some(&entry["expiresAt"]).filter(|at| truthy(at)).map(js::number_of),
        refresh_token_expires_at: if long_lived {
            None
        } else {
            known_refresh_token_expiry(entry["refreshTokenExpiresAt"].as_f64(), now_ms())
        },
        probing: true,
        ..Account::default()
    }
}

/// `accounts[].routing`, parsed. A value that cannot be used, or one that is this server itself, is dropped with
/// one line, and the account goes by the fleet's path.
pub fn account_routing(entry: &Value, listener: Option<&ListenAddress>) -> Option<RoutingProxy> {
    let name = || shown_name(entry);
    match parse_routing_url(entry["routing"].as_str().unwrap_or("")) {
        Ok(Some(routing)) if is_self_proxy(&routing.host, routing.port, listener) => {
            console_log!(
                "[TeamClaude] Account \"{}\": ignoring routing — that address is this server ({}), and a request sent through it would loop back here",
                name(),
                describe_routing(&routing)
            );
            None
        }
        Ok(routing) => routing,
        Err(err) => {
            let why = safe_line(&err.message, 200);
            console_log!("[TeamClaude] Account \"{}\": ignoring routing — {why}", name());
            None
        }
    }
}

/// The threshold an account gates on: the entry's value without anything outside (0, 1], with one line for the
/// operator about what was dropped. Without the line a `98` typed for 98% would hold the account in rotation up to
/// upstream's wall, with every display showing it as configured. `Null` when there is no override.
pub fn account_switch_threshold(entry: &Value) -> Value {
    let (value, rejected) = sanitize_switch_threshold(&entry["switchThreshold"]);
    if !rejected.is_empty() {
        console_log!(
            "[TeamClaude] Account \"{}\": ignoring {} — a switch threshold must be a number above 0 and at most 1 (0.98 means 98%)",
            shown_name(entry),
            safe_line(&rejected.join(", "), 160)
        );
    }
    value
}

/// Whether an entry opts its account into extra usage: a literal `true`, on an account that has such a thing. Extra
/// usage belongs to Anthropic's subscriptions; an API key, a third-party backend or a Codex login could only be run
/// into the 429 the flag was set to avoid.
pub fn account_allows_extra_usage(entry: &Value) -> bool {
    entry["allowExtraUsage"] == Value::Bool(true)
        && entry["type"] == "oauth"
        && !truthy(&entry["upstream"])
        && provider_of(entry) == DEFAULT_PROVIDER
}

/// `accounts[].endsAt`, epoch ms. The entry keeps what the operator wrote; a value that is not a time is dropped with
/// one line, and the account ranked on its weekly reset alone.
pub fn account_ends_at(entry: &Value) -> Option<f64> {
    let written = &entry["endsAt"];
    if written.is_null() {
        return None;
    }
    let ends_at = parse_ends_at(written);
    if ends_at.is_none() {
        console_log!(
            "[TeamClaude] Account \"{}\": ignoring endsAt {} — an end time is epoch milliseconds or an ISO 8601 date such as 2026-12-01 or 2026-12-01T09:00:00Z",
            shown_name(entry),
            safe_line(&js::stringify(written), 80)
        );
    }
    ends_at
}

/// Until when a renewal of the refresh token the account holds now is held, epoch ms: 0 when no hold is about that
/// token, a past time once the hold has lapsed, so a caller compares it with the clock. The hold of a 429 covers
/// every token, that of a kept 400/401/403 only the one it was sent with.
pub fn refresh_held_until(account: &Account) -> f64 {
    let Some(until) = account.refresh_held_until else { return 0.0 };
    if account.refresh_held_token.is_some() && account.refresh_held_token != account.refresh_token {
        return 0.0;
    }
    until
}

/// The Claude plan the account's profile showed.
pub(super) fn plan_of(account: &Account) -> Option<&'static str> {
    if account.has_claude_max == Some(true) {
        Some("Max")
    } else if account.has_claude_pro == Some(true) {
        Some("Pro")
    } else {
        None
    }
}

// ── Fleet settings ───────────────────────────────────────────

/// The `expiryRouting` block as the router applies it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExpiryRouting {
    pub enabled: bool,
    pub tolerance: f64,
    pub preempt: bool,
    /// The reclaim window; 0 is off.
    pub reclaim_hours: f64,
    pub reclaim_across_organizations: bool,
}

/// `accounts[].priority`: a number, also written as text; anything else is the default. The sample keeps other text as it
/// is, and no comparison then ever picks the account.
pub fn account_priority(entry: &Value) -> f64 {
    let priority = match &entry["priority"] {
        Value::String(text) => js::parse_number(text),
        value => value.as_f64().unwrap_or(0.0),
    };
    if priority.is_finite() { priority } else { 0.0 }
}

/// Only a literal `true` turns the feature on: it changes which accounts are considered at all, and a hand-edited
/// `"false"` must read as off. An explicit tolerance of 0 means something, the strictest band, and clamps to 1.
pub fn resolve_expiry_routing(cfg: &Value) -> ExpiryRouting {
    ExpiryRouting {
        enabled: cfg["enabled"] == Value::Bool(true),
        tolerance: cfg["tolerance"].as_f64().filter(|t| t.is_finite()).map_or(1.5, |t| t.max(1.0)),
        preempt: cfg["preempt"].as_bool().unwrap_or(true),
        reclaim_hours: cfg["reclaimHours"].as_f64().filter(|h| h.is_finite() && *h > 0.0).unwrap_or(0.0),
        reclaim_across_organizations: cfg["reclaimAcrossOrganizations"] == Value::Bool(true),
    }
}

/// `distributeSessions` as a mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DistributionMode {
    /// One account at a time, moved by quota.
    #[default]
    Off,
    /// New sessions by the number of active ones.
    Even,
    /// `adaptive_distribution.rs`.
    Adaptive,
    /// New sessions by the requests each account served lately, then as `Even`.
    Load,
}

impl DistributionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Even => "even",
            Self::Adaptive => "adaptive",
            Self::Load => "load",
        }
    }
}

thread_local! {
    /// Values already complained about; one line each, not one per reload.
    static WARNED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Whether this value of this setting is new to the operator.
fn first_warning(setting: &str, value: &str) -> bool {
    let key = format!("{setting}\0{value}");
    WARNED.with_borrow_mut(|warned| {
        let new = !warned.contains(&key);
        if new {
            warned.push(key);
        }
        new
    })
}

/// The setting began as a boolean and stays one for the two modes it already named. An unknown word distributes
/// evenly, since it is plainly a request to distribute, and is said once.
pub fn distribution_mode(setting: &Value) -> DistributionMode {
    let Value::String(text) = setting else {
        return if truthy(setting) { DistributionMode::Even } else { DistributionMode::Off };
    };
    let value = js::trim(text).to_lowercase();
    match value.as_str() {
        "adaptive" => return DistributionMode::Adaptive,
        "load" => return DistributionMode::Load,
        "off" | "false" | "no" | "0" => return DistributionMode::Off,
        "on" | "true" | "yes" | "1" | "even" => {}
        _ if first_warning("distributeSessions", &value) => console_warn!(
            "[TeamClaude] distributeSessions: unrecognised value {}, distributing evenly (valid: true, false, \"adaptive\", \"load\")",
            js::stringify(setting)
        ),
        _ => {}
    }
    DistributionMode::Even
}

/// Whether the model of an advisor call filters the accounts of a request, or merely describes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AdvisorEligibility {
    #[default]
    Strict,
    Prefer,
}

impl AdvisorEligibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Prefer => "prefer",
        }
    }
}

/// `prefer` lets an account that is not routed for the advisor's family serve it, so it is entered only by name;
/// anything else is `strict`, and said once.
pub fn advisor_eligibility_mode(setting: &Value) -> AdvisorEligibility {
    if setting.is_null() {
        return AdvisorEligibility::Strict;
    }
    match setting.as_str().map(|s| js::trim(s).to_lowercase()).as_deref() {
        Some("strict") => return AdvisorEligibility::Strict,
        Some("prefer") => return AdvisorEligibility::Prefer,
        _ => {}
    }
    let shown = safe_line(&js::stringify(setting), 64);
    if first_warning("advisorEligibility", &shown) {
        console_warn!(
            "[TeamClaude] advisorEligibility: unrecognised value {shown}, using \"strict\" (valid: \"strict\", \"prefer\")"
        );
    }
    AdvisorEligibility::Strict
}
