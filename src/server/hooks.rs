//! What the application plugs into the server: the `hooks` object of `createProxyServer`.
//!
//! A `Hook` is a slot for a callback, empty until set, and may be set after the server was built: the prober, for
//! one, comes later than the server that calls it. A route asks for a hook when it runs and answers 501 without
//! one, as the sample does.

use std::cell::RefCell;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::Value;

use crate::account_manager::AccountRef;
use crate::error::Result;
use crate::local_ai::LocalAI;
use crate::reset_actions::ResetActions;

/// A slot for a callback.
pub struct Hook<F: ?Sized>(RefCell<Option<Rc<F>>>);

impl<F: ?Sized> Default for Hook<F> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<F: ?Sized> Hook<F> {
    pub fn set(&self, callback: Rc<F>) {
        self.0.replace(Some(callback));
    }

    /// The callback, to call outside any borrow: `if let Some(f) = hooks.reload.get() { f().await }`.
    pub fn get(&self) -> Option<Rc<F>> {
        self.0.borrow().clone()
    }

    pub fn is_set(&self) -> bool {
        self.0.borrow().is_some()
    }
}

/// How many accounts a reload picked up and dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reloaded {
    pub added: usize,
    pub removed: usize,
}

/// One request as the activity hooks see it. Text in here may come from the client: whoever shows it cleans it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityInfo {
    pub caller_request_id: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    /// The account's name, or a remark in parentheses.
    pub account: Option<String>,
    pub status: Option<u16>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session_id: Option<String>,
    pub pinned: bool,
    /// The client key's name.
    pub client: Option<String>,
    pub attempts: u32,
    /// The usage block the answer ended with.
    pub cache_usage: Option<Value>,
    pub error_type: Option<String>,
}

type Activity = dyn Fn(u64, &ActivityInfo);

/// What a redeemer says to a request that found the pool dry: whether selecting again is worth it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RedeemOutcome {
    pub redeemed: bool,
    /// Nothing was spent, because a fresh reading shows an account that can serve.
    pub available: bool,
}

/// A config edit behind a control route: the account as named by the caller, the new value, the whole request body
/// (`org`, `place`…). Resolves to the fields the route adds to its answer. A refusal is a `ConfigOpError`.
type AccountEdit = dyn Fn(String, Value, Value) -> LocalBoxFuture<'static, Result<Value>>;
type Redeem = dyn Fn(Vec<AccountRef>, Option<String>) -> LocalBoxFuture<'static, Result<RedeemOutcome>>;

/// The callbacks. Request ids are unique in the process.
#[derive(Default)]
pub struct Hooks {
    pub on_request_start: Hook<Activity>,
    /// Up to twice: with the model as soon as it is seen, then with the effort.
    pub on_request_model: Hook<Activity>,
    pub on_request_routed: Hook<Activity>,
    /// Exactly once for every start.
    pub on_request_end: Hook<Activity>,
    /// Bring the accounts and settings level with the config file.
    pub reload: Hook<dyn Fn() -> LocalBoxFuture<'static, Result<Reloaded>>>,
    /// What the application adds to `/teamclaude/status`: an object, merged in front.
    pub get_status_extra: Hook<dyn Fn() -> Value>,
    /// The same for `/teamclaude/quota` and the MCP tool behind it.
    pub get_quota_extra: Hook<dyn Fn() -> Value>,
    /// Write the running accounts to the config file.
    pub persist_accounts: Hook<dyn Fn() -> LocalBoxFuture<'static, Result<()>>>,
    pub set_account_priority: Hook<AccountEdit>,
    pub set_account_disabled: Hook<AccountEdit>,
    pub set_account_cordoned: Hook<AccountEdit>,
    /// The value is `null`.
    pub remove_account: Hook<AccountEdit>,
    pub probe_quota: Hook<dyn Fn() -> LocalBoxFuture<'static, Result<()>>>,
    /// Spend a reset for a dry pool: the accounts one would return to service, and the request's model.
    pub redeem_codex_reset_for_pool: Hook<Redeem>,
    pub redeem_claude_reset_for_pool: Hook<Redeem>,
    /// `autoRedeem` of an account's status row, `null` when there is nothing to say.
    pub describe_auto_redeem: Hook<dyn Fn(&AccountRef) -> Value>,
    /// Not callbacks: the objects themselves, set the same way.
    pub reset_actions: RefCell<Option<Rc<ResetActions>>>,
    pub local_ai: RefCell<Option<Rc<LocalAI>>>,
}
