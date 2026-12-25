//! Routes, cursors and pins (`src/account-manager.js`, 4043–4065, 4990–5100 and 6001–6195).
//!
//! Each route keeps a cursor of its own. With one for all, traffic that alternates between two routes would read as a
//! rotation at every step, and hold both accounts at the floor of the ramp.

use serde_json::{Value, json};

use super::select::Ask;
use super::{Account, AccountManager, AccountRef};
use crate::js::{string_of, truthy};
use crate::model::{model_glob_matches, weekly_bucket_for_model};
use crate::provider::{DEFAULT_PROVIDER, Provider};

/// The routes made up for the families that some account meters on their own: name, glob and a model of the family.
const FAMILY_ROUTES: [(&str, &str, &str); 2] =
    [("fable", "*fable*", "claude-fable-5"), ("sonnet", "*sonnet*", "claude-sonnet-4-6")];

/// One route: model globs that go to these accounts only.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub name: String,
    pub r#match: Vec<String>,
    /// By name or index; empty for any account.
    pub accounts: Vec<String>,
    /// The quota bucket its models spend, in place of the family's.
    pub bucket: Option<String>,
    /// For display only.
    pub color: Option<String>,
}

impl Route {
    fn read(entry: &Value, place: usize) -> Option<Self> {
        let text = |key: &str| Some(&entry[key]).filter(|v| truthy(v)).map(string_of);
        let glob = |v: &Value| v.as_str().filter(|g| !g.is_empty()).map(str::to_string);
        let globs: Vec<String> = match &entry["match"] {
            Value::Array(globs) => globs.iter().filter_map(glob).collect(),
            one => glob(one).into_iter().collect(),
        };
        (!globs.is_empty()).then(|| Self {
            name: text("name").unwrap_or_else(|| format!("route-{}", place + 1)),
            r#match: globs,
            accounts: entry["accounts"].as_array().into_iter().flatten().map(string_of).collect(),
            bucket: text("bucket"),
            color: text("color"),
        })
    }

    /// A model id that stands for the route, to ask what it does right now.
    fn sample(&self) -> String {
        let bare = self.r#match.first().map(|glob| glob.replace('*', "")).unwrap_or_default();
        if bare.is_empty() { "model".into() } else { bare }
    }

    pub(super) fn lists(&self, account: &Account) -> bool {
        let index = account.index.to_string();
        self.accounts.iter().any(|a| *a == account.name || *a == index)
    }
}

/// Whether a declared `models` entry names `model`; the declared one may carry a context suffix such as `[1m]`.
fn model_matches(declared: &str, model: &str) -> bool {
    let bare = || {
        let (name, size) = declared.strip_suffix("m]")?.rsplit_once('[')?;
        (!size.is_empty() && size.bytes().all(|b| b.is_ascii_digit())).then_some(name)
    };
    declared == model || bare() == Some(model)
}

/// Whether the account's `modelMap` maps `model`.
fn maps_model(account: &Account, model: &str) -> bool {
    account.model_map.get(model).is_some_and(Value::is_string)
}

impl AccountManager {
    /// Take the configured routing table, at construction and on every reload.
    pub fn set_routes(&self, routes: &Value) {
        let routes: Vec<Route> =
            routes.as_array().into_iter().flatten().enumerate().filter_map(|(i, r)| Route::read(r, i)).collect();
        // The pins of routes that are gone; the family routes are made up at run time and always there.
        self.route_pins
            .borrow_mut()
            .retain(|name, _| name == "fable" || name == "sonnet" || routes.iter().any(|r| r.name == *name));
        // A renamed route would strand its cursor under a key nothing asks for.
        self.route_cursors.borrow_mut().clear();
        self.routes.replace(routes);
    }

    /// Read from the first route that matches `model`.
    pub(super) fn with_route<T>(&self, model: Option<&str>, read: impl FnOnce(&Route) -> T) -> Option<T> {
        let model = model.filter(|m| !m.is_empty())?;
        let routes = self.routes.borrow();
        routes.iter().find(|r| r.r#match.iter().any(|g| model_glob_matches(g, model))).map(read)
    }

    /// The weekly bucket that governs `model`: its route's, else its family's.
    pub fn weekly_bucket_for(&self, model: Option<&str>) -> String {
        let routed = self.with_route(model, |route| route.bucket.clone()).flatten();
        routed.unwrap_or_else(|| weekly_bucket_for_model(model).into())
    }

    /// Whether the account may serve `model`: a route that lists accounts is exclusive to them; else the accounts'
    /// own `models` decide.
    pub fn route_allows(&self, account: &Account, model: Option<&str>) -> bool {
        if account.local_ai && !self.local_ai_claims(account, model) {
            return false;
        }
        match self.with_route(model, |route| (!route.accounts.is_empty()).then(|| route.lists(account))).flatten() {
            Some(listed) => listed,
            None => self.account_owns_model(account, model),
        }
    }

    /// Whether a request asks for a local-AI account by its model: a route lists it, or without such a route its
    /// `modelMap` maps the model. Nothing else reaches the local instance.
    pub(super) fn local_ai_claims(&self, account: &Account, model: Option<&str>) -> bool {
        let Some(model) = model.filter(|m| !m.is_empty()) else { return false };
        self.with_route(Some(model), |route| (!route.accounts.is_empty()).then(|| route.lists(account)))
            .flatten()
            .unwrap_or_else(|| maps_model(account, model))
    }

    /// Whether no account claims the model for itself, or this one does. A local-AI account claims what it maps.
    fn account_owns_model(&self, account: &Account, model: Option<&str>) -> bool {
        let Some(model) = model.filter(|m| !m.is_empty()) else { return true };
        let claims = |a: &Account| {
            a.models.as_array().is_some_and(|m| m.iter().filter_map(Value::as_str).any(|d| model_matches(d, model)))
                || (a.local_ai && maps_model(a, model))
        };
        claims(account) || !self.accounts.borrow().iter().any(|a| claims(&a.borrow()))
    }

    // ── Cursors ──────────────────────────────────────────────

    /// Where a provider's next request starts from, as status names it; `None` when nothing can serve it. Moves nothing.
    ///
    /// The provider that owns the shared slot walks from the slot, so that is its answer; another one from its own
    /// cursor, and before it has seen traffic from the account it would pick.
    pub fn current_index_for(&self, provider: Provider) -> Option<i64> {
        let excluded = self.exclude_other_providers(None, provider);
        let allowed = |index: &i64| {
            self.account(*index).is_some() && !excluded.as_ref().is_some_and(|foreign| foreign.contains(index))
        };
        let shared = Some(self.current_index.get()).filter(allowed);
        if let Some(shared) = shared.filter(|index| self.provider_at(*index) == provider) {
            return Some(shared);
        }
        let own = self.provider_cursors.borrow().get(&provider).copied();
        own.filter(allowed)
            .or(shared)
            .or_else(|| self.pick_best_available(Ask::default().excluding(excluded.as_ref())).map(|a| a.index()))
    }

    /// The key of a request's cursor: its route's name, else the weekly bucket of its model, so that families keep apart
    /// without routes too. An advisor request is keyed by both families it needs, and every provider but the default
    /// one has a name space of its own: buckets and model names do not differ between providers.
    pub(super) fn cursor_key(&self, model: Option<&str>, advisor: Option<&str>, provider: Provider) -> String {
        let route = |model: Option<&str>| self.with_route(model, |r| r.name.clone());
        let own = route(model).unwrap_or_else(|| model.map_or_else(String::new, |_| self.weekly_bucket_for(model)));
        let base = match advisor.map(|_| route(advisor).unwrap_or_else(|| self.weekly_bucket_for(advisor))) {
            Some(second) if second != own => format!("{own}+{second}"),
            _ => own,
        };
        if provider == DEFAULT_PROVIDER { base } else { format!("{provider}\0{base}") }
    }

    /// Whether the current account serves in general but not this request: a family's window or cap, a route, the
    /// advisor's family. Then the request is diverted and the pool stays where it is. The request's exclusions do not
    /// decide it: a family is usually learned to be spent by a refusal, after which the account is excluded.
    pub(super) fn current_barred_only_for(&self, model: Option<&str>, advisor: Option<&str>) -> bool {
        model.is_some()
            && self
                .account(self.current_index.get())
                .is_some_and(|c| self.is_available(&c, None, None) && !self.is_available(&c, model, advisor))
    }

    /// Where this request's family was last diverted to, if that account can still serve it. Asked only while the
    /// current account is barred for it, so that a family comes back as soon as it can be served there.
    pub(super) fn diverted_for(&self, ask: Ask<'_>) -> Option<AccountRef> {
        ask.model?;
        let provider = self.selecting_provider.get().unwrap_or(DEFAULT_PROVIDER);
        let index = self.route_cursors.borrow().get(&self.cursor_key(ask.model, ask.advisor, provider)).copied()?;
        let account = self.account(index).filter(|a| index != self.current_index.get() && !ask.excludes(a))?;
        if !self.is_available(&account, ask.model, ask.advisor) || self.preempted_by(&account, ask, None).is_some() {
            return None;
        }
        Some(account)
    }

    /// Where this route was served from before the running selection, to tell a rotation from ordinary routing. Before it
    /// has a cursor the shared one stands in, if the route could have used that account.
    pub(super) fn previous_cursor(&self, ask: Ask<'_>) -> Option<i64> {
        let provider = self.selecting_provider.get().unwrap_or(DEFAULT_PROVIDER);
        let recorded = self.route_cursors.borrow().get(&self.cursor_key(ask.model, ask.advisor, provider)).copied();
        recorded.or_else(|| {
            let current = self.account(self.current_index.get())?;
            self.route_allows(&current.borrow(), ask.model).then(|| current.index())
        })
    }

    // ── Pins ─────────────────────────────────────────────────

    /// Pin a route to an account until a restart: a preference, so one that is near its quota or held may be named.
    /// `Err` says why the route cannot use it.
    pub fn set_route_pin(&self, name: &str, index: i64) -> Result<(), String> {
        let account = self.account(index).ok_or("no such account")?;
        let configured = self.routes.borrow().iter().find(|r| r.name == name).map(Route::sample);
        let family = || FAMILY_ROUTES.iter().find(|(family, ..)| *family == name).map(|(.., model)| (*model).into());
        if let Some(sample) = configured.or_else(family)
            && !self.route_allows(&account.borrow(), Some(&sample))
        {
            return Err(format!("route \"{name}\" does not allow \"{}\"", account.name()));
        }
        self.route_pins.borrow_mut().insert(name.into(), index);
        Ok(())
    }

    pub fn clear_route_pin(&self, name: &str) {
        self.route_pins.borrow_mut().shift_remove(name);
    }

    pub fn get_route_pin(&self, name: &str) -> Option<AccountRef> {
        let index = self.route_pins.borrow().get(name).copied()?;
        self.account(index)
    }

    /// The pinned account that governs `model`, else the one that governs the advisor's: the request itself is the bulk
    /// of the spend.
    pub(super) fn pinned_account_for_model(&self, model: Option<&str>, advisor: Option<&str>) -> Option<AccountRef> {
        self.pinned_for(model).or_else(|| self.pinned_for(advisor))
    }

    fn pinned_for(&self, model: Option<&str>) -> Option<AccountRef> {
        let model = model.filter(|_| !self.route_pins.borrow().is_empty())?;
        if let Some(name) = self.with_route(Some(model), |r| r.name.clone()) {
            return self.get_route_pin(&name);
        }
        // The first family whose pin is set decides, even when its account has gone.
        let pinned = |(name, glob, _): &&(&str, &str, &str)| {
            self.route_pins.borrow().contains_key(*name) && model_glob_matches(glob, model)
        };
        FAMILY_ROUTES.iter().find(pinned).and_then(|(name, ..)| self.get_route_pin(name))
    }

    // ── For display ──────────────────────────────────────────

    /// The routing table: every configured route, and one made up for each family that some account meters on its own
    /// and no configured route covers. Each lists the accounts it can use and whether they can serve now, and `target`,
    /// the one it would pick.
    pub fn get_routes(&self) -> Vec<Value> {
        let accounts = self.list();
        let meters = |bucket: &str| accounts.iter().any(|a| a.borrow().quota.utilization(bucket).is_some());
        let configured = self.routes.borrow().clone();
        let mut out: Vec<Value> =
            configured.iter().map(|route| self.route_view(route, &route.sample(), false)).collect();
        for (name, glob, sample) in FAMILY_ROUTES {
            if meters(weekly_bucket_for_model(Some(sample))) && self.with_route(Some(sample), |_| ()).is_none() {
                let route = Route {
                    name: name.into(),
                    r#match: vec![glob.into()],
                    accounts: Vec::new(),
                    bucket: None,
                    color: None,
                };
                out.push(self.route_view(&route, sample, true));
            }
        }
        out
    }

    fn route_view(&self, route: &Route, sample: &str, autocreated: bool) -> Value {
        let pinned = self.get_route_pin(&route.name).map(|a| a.name());
        json!({
            "name": route.name,
            "match": route.r#match,
            "bucket": route.bucket,
            "color": route.color,
            "autocreated": autocreated,
            "provider": DEFAULT_PROVIDER.as_str(),
            "pinned": pinned,
            "accounts": self.route_accounts_view(route),
            "target": self.route_target(Some(sample), DEFAULT_PROVIDER),
        })
    }

    fn route_accounts_view(&self, route: &Route) -> Vec<Value> {
        let sample = route.sample();
        let excluded = self.exclude_other_providers(None, DEFAULT_PROVIDER);
        let within = Ask::default().excluding(excluded.as_ref());
        let mut accounts = self.list();
        accounts.retain(|a| (route.accounts.is_empty() || route.lists(&a.borrow())) && !within.excludes(a));
        accounts
            .iter()
            .map(|a| json!({"name": a.name(), "eligible": self.is_available(a, Some(&sample), None)}))
            .collect()
    }

    /// The name of the account a request for `model` would go to now.
    pub(super) fn route_target(&self, model: Option<&str>, provider: Provider) -> Option<String> {
        self.preview_route_index(model, provider).and_then(|index| self.account(index)).map(|a| a.name())
    }

    /// The account a request for `model` would be served by now, as `get_active_account` decides it but without moving
    /// anything and without the probe. A session's pin comes ahead of the walk this mirrors.
    pub fn preview_route_index(&self, model: Option<&str>, provider: Provider) -> Option<i64> {
        let model = model.filter(|m| !m.is_empty());
        let excluded = self.exclude_other_providers(None, provider);
        let ask = Ask::of(model).excluding(excluded.as_ref());
        let serves = |a: &AccountRef| !ask.excludes(a) && self.is_available(a, model, None);
        if let Some(pinned) = self.pinned_account_for_model(model, None).filter(serves) {
            return Some(pinned.index());
        }
        if let Some(manual) = self.manual_selection(ask, provider).filter(|manual| manual.fallback) {
            return Some(manual.pick.account.index());
        }
        if let Some(pool) = self.preferred_extra_usage(ask, provider) {
            return self.pick_fallback(ask.excluding(Some(&pool)), provider, true).map(|pick| pick.account.index());
        }
        let current = self.current_index_for(provider);
        if let Some(current) = current.and_then(|index| self.account(index))
            && self.is_available(&current, model, None)
        {
            let better = self.preempted_by(&current, ask, Some(provider)).is_some();
            if !better && !(self.watches_rollover() && self.current_rolled_over(&current, model)) {
                return Some(current.index());
            }
        }
        // The account a diverted family will land on, not the one a fresh walk would pick.
        if current == Some(self.current_index.get())
            && self.current_barred_only_for(model, None)
            && let Some(diverted) = self.diverted_for(Ask::of(model)).filter(|a| !ask.excludes(a))
        {
            return Some(diverted.index());
        }
        self.pick_best_available(ask).map(|a| a.index())
    }
}
