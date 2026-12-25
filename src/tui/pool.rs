//! The two managers the screen draws: the live `AccountManager` and the status snapshot of an attached server.
//!
//! The renderer reads an account as a row, a JSON object with the field names of the sample's account. A row of the
//! live pool is built here from the running account; a row of the remote one is what the server sent. Everything
//! that changes an account goes through `live()`, which an attached screen does not have.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Map, Value, json};

use crate::account_manager::{Account, AccountManager, AccountRef};
use crate::account_routing::describe_routing;
use crate::clock::now_ms;
use crate::js::value::number;
use crate::provider::Provider;
use crate::tui_remote::RemoteAccountManager;

#[derive(Clone)]
pub enum Pool {
    Live(Rc<AccountManager>),
    Remote(Rc<RefCell<RemoteAccountManager>>),
}

impl From<Rc<AccountManager>> for Pool {
    fn from(am: Rc<AccountManager>) -> Self {
        Self::Live(am)
    }
}

impl From<Rc<RefCell<RemoteAccountManager>>> for Pool {
    fn from(am: Rc<RefCell<RemoteAccountManager>>) -> Self {
        Self::Remote(am)
    }
}

impl Pool {
    pub fn live(&self) -> Option<&Rc<AccountManager>> {
        match self {
            Self::Live(am) => Some(am),
            Self::Remote(_) => None,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Live(am) => am.accounts.borrow().len(),
            Self::Remote(am) => am.borrow().accounts.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The accounts, in manager order, as the key handlers read them: nothing is asked of the manager that could
    /// print or clear anything.
    pub fn rows(&self) -> Vec<Value> {
        match self {
            Self::Live(am) => am.list().iter().map(account_row).collect(),
            Self::Remote(am) => am.borrow().accounts.clone(),
        }
    }

    /// The rows of a frame: with why each account is out of rotation and whether it serves on extra usage.
    /// Asked in the order the rows are drawn (`order`), since an expiry cleared on the way is logged.
    pub fn drawn_rows(&self, mut rows: Vec<Value>, order: &[usize]) -> Vec<Value> {
        if let Self::Live(am) = self {
            let accounts = am.list();
            for i in order {
                if let (Some(row), Some(account)) = (rows.get_mut(*i), accounts.get(*i)) {
                    *row = drawn_row(am, account);
                }
            }
        }
        rows
    }

    pub fn refresh_expired_quotas(&self) {
        if let Self::Live(am) = self {
            am.refresh_expired_quotas(None, None, None);
        }
    }

    pub fn current_index(&self) -> i64 {
        match self {
            Self::Live(am) => am.current_index.get(),
            Self::Remote(am) => am.borrow().current_index,
        }
    }

    pub fn current_index_for(&self, provider: Provider) -> Option<usize> {
        match self {
            Self::Live(am) => am.current_index_for(provider).and_then(|i| usize::try_from(i).ok()),
            Self::Remote(am) => am.borrow().current_index_for(provider),
        }
    }

    pub fn session_stats(&self) -> Value {
        match self {
            Self::Live(am) => am.session_stats(),
            Self::Remote(am) => am.borrow().session_stats(),
        }
    }

    pub fn distribute_sessions(&self) -> bool {
        match self {
            Self::Live(am) => am.distribute_sessions(),
            Self::Remote(am) => am.borrow().distribute_sessions,
        }
    }

    pub fn distribution_mode(&self) -> String {
        match self {
            Self::Live(am) => am.distribution_mode.get().as_str().to_string(),
            Self::Remote(am) => am.borrow().distribution_mode.as_str().unwrap_or("").to_string(),
        }
    }

    /// False for a stale snapshot.
    pub fn connected(&self) -> bool {
        match self {
            Self::Live(_) => true,
            Self::Remote(am) => am.borrow().connected,
        }
    }

    /// The server's own version label and update mark; a local manager has neither.
    pub fn version(&self) -> Option<(String, bool)> {
        match self {
            Self::Live(_) => None,
            Self::Remote(am) => {
                let am = am.borrow();
                Some((am.version_label.clone(), am.update_available))
            }
        }
    }

    pub fn routes(&self) -> Vec<Value> {
        match self {
            Self::Live(am) => am.get_routes(),
            Self::Remote(am) => am.borrow().routes.clone(),
        }
    }

    pub fn preview_route_index(&self, model: &str) -> Option<usize> {
        match self {
            Self::Live(am) => {
                am.preview_route_index(Some(model), Provider::Anthropic).and_then(|i| usize::try_from(i).ok())
            }
            Self::Remote(am) => am.borrow().preview_route_index(model),
        }
    }

    /// The switch threshold of a bucket, for one account (`row`) or for the fleet.
    pub fn threshold_for(&self, bucket: &str, row: Option<&Value>) -> f64 {
        match self {
            Self::Live(am) => {
                let account = row.and_then(|r| r["index"].as_i64()).and_then(|i| am.account(i));
                match account {
                    Some(account) => account.with(|a| am.threshold_for(bucket, Some(a))),
                    None => am.threshold_for(bucket, None),
                }
            }
            Self::Remote(am) => am.borrow().threshold_for(bucket, row),
        }
    }

    pub fn effective_threshold(&self) -> f64 {
        match self {
            Self::Live(am) => am.effective_threshold(),
            Self::Remote(am) => am.borrow().effective_threshold(),
        }
    }

    /// `switchThreshold` as set: a number or a table by bucket.
    pub fn switch_threshold(&self) -> Value {
        match self {
            Self::Live(am) => am.switch_threshold.borrow().clone(),
            Self::Remote(am) => am.borrow().switch_threshold.clone(),
        }
    }

    /// The account's prepaid-credit view: built by the manager in-process, read off the payload attached.
    pub fn credit(&self, row: &Value) -> Value {
        match self {
            Self::Live(am) => row["index"]
                .as_i64()
                .and_then(|i| am.account(i))
                .and_then(|a| am.credit_status(&a, now_ms()))
                .unwrap_or(Value::Null),
            Self::Remote(_) => row["credit"].clone(),
        }
    }
}

fn text(value: &Option<String>) -> Value {
    value.as_ref().map_or(Value::Null, |s| Value::String(s.clone()))
}

fn num(value: Option<f64>) -> Value {
    value.map_or(Value::Null, number)
}

fn drawn_row(am: &Rc<AccountManager>, account: &AccountRef) -> Value {
    // Asked first and outside a borrow: both clear what has run out.
    let on_extra_usage = am.on_extra_usage(account.index());
    let unavailable = am.unavailable_reason(account, None, None);
    let mut row = account_row(account);
    row["onExtraUsage"] = json!(on_extra_usage);
    row["unavailable"] = json!(unavailable);
    row
}

/// The fields the screen reads of a running account. The credential itself stays where it is: only whether there
/// is one is asked.
fn account_row(account: &AccountRef) -> Value {
    let a = account.borrow();
    let mut row = Map::new();
    let mut put = |key: &str, value: Value| _ = row.insert(key.into(), value);
    put("index", json!(a.index));
    put("id", text(&a.id));
    put("name", json!(a.name));
    put("type", json!(a.kind));
    put("provider", json!(a.provider.as_str()));
    put("accountId", text(&a.account_id));
    put("orgName", text(&a.org_name));
    put("upstream", text(&a.upstream));
    put("localAI", json!(a.local_ai));
    put("credential", json!(!a.credential.is_empty()));
    put("longLived", json!(a.long_lived));
    put("expiresAt", num(a.expires_at));
    put("refreshTokenExpiresAt", num(a.refresh_token_expires_at));
    put("lastRefreshAt", num(a.last_refresh_at));
    put("priority", number(a.priority));
    put("displayOrder", num(a.display_order));
    put("disabled", json!(a.disabled));
    put("cordoned", json!(a.cordoned));
    put("endsAt", num(a.ends_at));
    put("maxUsage", a.max_usage.clone());
    put("maxSpend", num(a.max_spend));
    put("switchThreshold", a.switch_threshold.clone());
    put("allowExtraUsage", json!(a.allow_extra_usage));
    put("preferExtraUsage", json!(a.prefer_extra_usage));
    put("routing", a.routing.as_ref().map_or(Value::Null, |r| json!(describe_routing(r))));
    put("status", json!(a.status.as_str()));
    put("errorReason", a.error_reason.as_ref().map_or(Value::Null, |r| r.to_json()));
    live_holds(&a, &mut put);
    put("quota", Value::Object(crate::account_manager::quota_view(&a.quota)));
    Value::Object(row)
}

fn live_holds(a: &Account, put: &mut impl FnMut(&str, Value)) {
    put("entitlementDeniedUntil", num(a.entitlement_denied_until));
    let denial = a.entitlement_denial.as_ref();
    put("entitlementDenial", denial.map_or(Value::Null, |d| json!({"count": d.count})));
    put("billingRejectedUntil", num(a.billing_rejected_until));
    let refusals = a.family_refusals.values().map(|r| json!({"family": r.family, "until": num(r.until)}));
    put("familyRefusals", refusals.collect());
}
