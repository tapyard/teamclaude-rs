//! Account pins (`src/server.js`, 2045–2205): a request bound to one account, or to a list of them in order.

use std::collections::VecDeque;

use crate::account_manager::{AccountManager, AccountRef, AccountSet, CapQuery};
use crate::clock::now_ms;
use crate::js;
use crate::provider::provider_of;
use crate::safe_text::safe_line;
use crate::{console_error, console_log};

fn normal(text: &str) -> String {
    js::trim(text).to_lowercase()
}

/// The place of the account a pin names: `accountUuid/orgUuid`, `accountUuid`, `orgUuid`, the display name, or that
/// name without its organization; the first form that matches. Never a place in the list: a removal would silently
/// turn it into another account.
pub fn resolve_account_pin(manager: &AccountManager, token: &str) -> Option<i64> {
    let wanted = normal(token);
    if wanted.is_empty() {
        return None;
    }
    type Form = fn(&crate::account_manager::Account) -> Option<String>;
    let forms: [Form; 5] = [
        |a| match (a.account_uuid.as_deref(), a.org_uuid.as_deref()) {
            (Some(account), Some(org)) if !account.is_empty() && !org.is_empty() => {
                Some(format!("{}/{}", normal(account), normal(org)))
            }
            _ => None,
        },
        |a| a.account_uuid.as_deref().map(normal),
        |a| a.org_uuid.as_deref().map(normal),
        |a| Some(normal(&a.name)),
        |a| a.name.split(" (").next().map(normal),
    ];
    let accounts = manager.accounts.borrow();
    let find = |form: Form| accounts.iter().position(|a| a.with(form).as_ref() == Some(&wanted));
    forms.into_iter().find_map(find).map(|at| at as i64)
}

/// The accounts a pin names in order, `a,b,c`; `None` when any name matches none. The whole text is tried as one name
/// first, since an organization's name may hold a comma. A repeated name counts once.
pub fn resolve_pin_list(manager: &AccountManager, token: &str) -> Option<Vec<i64>> {
    if let Some(whole) = resolve_account_pin(manager, token) {
        return Some(vec![whole]);
    }
    if !token.contains(',') {
        return None;
    }
    let mut indices = Vec::new();
    for name in token.split(',') {
        let index = resolve_account_pin(manager, name)?;
        if !indices.contains(&index) {
            indices.push(index);
        }
    }
    Some(indices)
}

/// How a pin that names no account is answered: at once by the listener, or later when its account was removed while
/// the request waited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnknownPin {
    pub label: String,
    pub message: String,
}

/// The pin of a request. It holds the accounts themselves: a removal renumbers the list while the request waits.
#[derive(Clone, Debug)]
pub struct Pin {
    /// The account the request goes to now.
    pub account: AccountRef,
    /// Those named after it.
    chain: VecDeque<AccountRef>,
    /// All of them, when the pin names several.
    list: Option<Vec<AccountRef>>,
    /// The subscription of the list has been chosen for this request.
    chosen: bool,
    pub unknown: UnknownPin,
}

impl Pin {
    /// `None` when `indices` is empty or names nobody.
    pub fn new(manager: &AccountManager, indices: &[i64], unknown: UnknownPin) -> Option<Self> {
        let mut accounts: VecDeque<AccountRef> = indices.iter().filter_map(|i| manager.account(*i)).collect();
        let list = (accounts.len() > 1).then(|| accounts.iter().cloned().collect());
        Some(Self { account: accounts.pop_front()?, chain: accounts, list, chosen: false, unknown })
    }

    /// Whether the pinned account has left the pool, so that the pin names none.
    pub fn is_gone(&self) -> bool {
        self.account.index() < 0
    }

    /// The accounts of a list headed by a subscription, which is walked for quota.
    fn subscriptions(&self) -> Option<&[AccountRef]> {
        self.list.as_deref().filter(|list| list.first().is_some_and(|a| a.borrow().kind != "apikey"))
    }

    pub fn is_subscription_list(&self) -> bool {
        self.subscriptions().is_some()
    }

    /// Before each selection of a request pinned to a list of subscriptions: the first one that serves under its
    /// threshold, else the first past the threshold only, since a pin may spend to the cap, else the first not tried.
    /// Then it stays: a retry on the same account is no reason to choose again. Never an account outside the list, and
    /// never an API key in it.
    pub fn pick_subscription(
        &mut self,
        manager: &AccountManager,
        tried: &AccountSet,
        model: Option<&str>,
        advisor_model: Option<&str>,
    ) {
        let Some(list) = self.subscriptions() else { return };
        let from = self.account.clone();
        if self.chosen && from.index() >= 0 && !tried.contains(&from) {
            return;
        }
        let head = list.first().map(|a| a.with(provider_of));
        let open: Vec<AccountRef> = list
            .iter()
            .filter(|a| {
                a.index() >= 0 && a.with(|a| a.kind != "apikey" && Some(provider_of(a)) == head) && !tried.contains(a)
            })
            .cloned()
            .collect();
        self.chosen = true;
        let Some(next) = manager.pin_list_choice(&open, model, advisor_model).or_else(|| open.first().cloned()) else {
            return;
        };
        if next == from {
            return;
        }
        if tried.contains(&from) {
            console_log!(
                "[TeamRouter] Pinned account \"{}\" cannot serve; this request moves to \"{}\", the next account its pin names",
                safe_line(&from.name(), 64),
                safe_line(&next.name(), 64)
            );
        }
        self.account = next;
    }

    /// Before each selection: move a request pinned to a list of API keys off one that upstream's billing has refused,
    /// to the next key of the list with the same provider, no billing hold of its own and room under its cap. The ones
    /// passed over are dropped for this request.
    pub fn advance_past_billing(
        &mut self,
        manager: &AccountManager,
        tried: &AccountSet,
        model: Option<&str>,
        advisor_model: Option<&str>,
    ) {
        let now = now_ms();
        let from = self.account.clone();
        if self.chain.is_empty() || !manager.is_billing_rejected(from.index(), now) || from.borrow().kind != "apikey" {
            return;
        }
        let provider = from.with(provider_of);
        while let Some(next) = self.chain.pop_front() {
            let barred = next.index() < 0
                || next.with(|a| a.kind != "apikey" || provider_of(a) != provider)
                || manager.is_billing_rejected(next.index(), now)
                || manager
                    .cap_bars(&next, model, advisor_model, CapQuery { pinned: true, ..CapQuery::default() })
                    .is_some();
            if barred {
                continue;
            }
            // Once per refusal: a request that only passes a cooling account by is not worth a line.
            if tried.contains(&from) {
                console_error!(
                    "[TeamRouter] Pinned account \"{}\" refused for billing; this request moves to \"{}\", the next account its pin names",
                    safe_line(&from.name(), 64),
                    safe_line(&next.name(), 64)
                );
            }
            self.account = next;
            return;
        }
    }
}
