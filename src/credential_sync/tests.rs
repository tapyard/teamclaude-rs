//! The store here is in memory and speaks the live API's shapes; the account manager is the real one with the provider's
//! refresh stubbed. The store and the sync run on a clock of their own (`T0`), token expiry on the real one, by which
//! `T0` is long past.

use std::rc::Rc;

use super::*;
use crate::account_manager::{AccountManager, AccountStatus, ManagerOptions};
use crate::support::Gate;

mod errors;
mod pending;
mod refresh;
mod removal;
mod sessions;

const H: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * H;
const T0: f64 = 1_700_000_000_000.0;

/// `base` with `extra` over it; a `null` takes the field away.
fn with(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        if value.is_null() {
            base.as_object_mut().unwrap().shift_remove(key);
        } else {
            base[key] = value.clone();
        }
    }
    base
}

fn login(name: &str, extra: Value) -> Value {
    let base = json!({"name": name, "type": "oauth", "accessToken": format!("at-{name}-1"), "refreshToken": format!("rt-{name}-1"), "expiresAt": T0 + 8.0 * H});
    with(base, extra)
}

fn claude_with(name: &str, extra: Value) -> Value {
    let identity = json!({"accountUuid": format!("uuid-{name}"), "orgUuid": format!("org-{name}"), "orgName": format!("Org {name}")});
    with(with(login(name, json!({})), identity), extra)
}

fn claude(name: &str) -> Value {
    claude_with(name, json!({}))
}

fn codex_with(name: &str, extra: Value) -> Value {
    let identity = json!({"provider": "codex", "accountId": format!("acct-{name}"), "userId": format!("user-{name}")});
    with(with(login(name, json!({})), identity), extra)
}

fn key_of(entry: &Value) -> String {
    sync_key_for(entry).expect("an entry the sync carries")
}

fn tokens(access: &str, refresh: &str, expires_at: f64) -> Tokens {
    Tokens {
        access_token: Some(access.into()),
        refresh_token: Some(refresh.into()),
        expires_at: Some(expires_at),
        refresh_token_expires_at: None,
    }
}

/// `at-<what>`, `rt-<what>` and an expiry, as fields of an entry.
fn pair(what: &str, expires_at: f64) -> Value {
    json!({"accessToken": format!("at-{what}"), "refreshToken": format!("rt-{what}"), "expiresAt": expires_at})
}

/// The row an install named `by` writes for an entry, with the entry's own tokens.
fn blob_by(entry: &Value, by: &str) -> Value {
    encode_blob(entry, &Tokens::of(entry), T0, by)
}

fn office_blob(entry: &Value) -> Value {
    blob_by(entry, "office")
}

fn same(a: &Value, b: &Value) {
    assert!(js::value::deep_equal(a, b), "{a:#}\n!=\n{b:#}");
}

// ── The store ────────────────────────────────────────────────

struct StoredRow {
    id: String,
    key: String,
    data: String,
    updated: f64,
    locked: Option<f64>,
}

#[derive(Default)]
struct Store {
    rows: RefCell<Vec<StoredRow>>,
    calls: RefCell<Vec<ApiCall>>,
    seq: Cell<u32>,
    clock: Cell<f64>,
}

fn api_error(token: Option<&str>, message: &str) -> Error {
    let mut err = Error::new(message);
    if let Some(token) = token {
        err.extra.insert("token".into(), json!(token));
    }
    err
}

fn locked_error() -> Error {
    api_error(Some("error_credential_locked"), "Credential is locked")
}

impl Store {
    fn new() -> Rc<Self> {
        let store = Self::default();
        store.clock.set(T0);
        Rc::new(store)
    }

    fn now(&self) -> f64 {
        self.clock.get()
    }

    fn tick(&self, ms: f64) {
        self.clock.set(self.now() + ms);
    }

    fn view(&self, row: &StoredRow) -> Value {
        let stamp = |at: f64| json!({"unixms": js::to_string(at), "unix": (at / 1000.0).floor()});
        json!({"User_Credential__": row.id, "Key": row.key, "Data": row.data, "Updated": stamp(row.updated), "Locked": row.locked.map(stamp)})
    }

    fn put(&self, key: &str, contents: &Value) -> String {
        self.seq.set(self.seq.get() + 1);
        let id = format!("uscrd-{}", self.seq.get());
        let row = StoredRow {
            id: id.clone(),
            key: key.into(),
            data: js::stringify(contents),
            updated: self.now(),
            locked: None,
        };
        self.rows.borrow_mut().push(row);
        id
    }

    /// Change the row under `key`; every test names one that is there.
    fn row<T>(&self, key: &str, f: impl FnOnce(&mut StoredRow) -> T) -> T {
        f(self.rows.borrow_mut().iter_mut().find(|r| r.key == key).expect("the store holds this key"))
    }

    fn has(&self, key: &str) -> bool {
        self.rows.borrow().iter().any(|r| r.key == key)
    }

    fn blob(&self, key: &str) -> Value {
        js::parse(&self.row(key, |r| r.data.clone())).unwrap()
    }

    fn write(&self, key: &str, contents: &Value) {
        self.row(key, |r| r.data = js::stringify(contents));
    }

    fn tombstoned(&self, key: &str) -> bool {
        self.row(key, |r| tombstone_of(&json!(r.data)).is_some())
    }

    /// Another install takes the lock now.
    fn take_lock(&self, key: &str) {
        let now = self.now();
        self.row(key, |r| r.locked = Some(now));
    }

    fn release(&self, key: &str) {
        self.row(key, |r| r.locked = None);
    }

    fn is_locked(&self, key: &str) -> bool {
        self.row(key, |r| r.locked.is_some())
    }

    fn call(&self, call: ApiCall) -> Result<Value> {
        self.calls.borrow_mut().push(call.clone());
        let not_found = || api_error(Some("error_not_found"), "Not Found");
        let path = call.path.strip_prefix("User/Credential").ok_or_else(not_found)?;
        if path.is_empty() && call.method == "GET" {
            let per = call.params["results_per_page"].as_f64().unwrap_or(20.0) as usize;
            let page = call.params["page_no"].as_f64().unwrap_or(1.0) as usize;
            let all: Vec<Value> = self.rows.borrow().iter().map(|r| self.view(r)).collect();
            let data: Vec<Value> = all.iter().skip((page - 1) * per).take(per).cloned().collect();
            let paging = json!({"page_no": page, "count": all.len(), "page_max": all.len().div_ceil(per).max(1), "results_per_page": per});
            assert!(call.envelope, "a list is asked for with its paging");
            return Ok(json!({"result": "success", "data": data, "paging": paging}));
        }
        if path.is_empty() {
            let key = call.params["Key"].as_str().unwrap();
            if self.has(key) {
                return Err(api_error(
                    Some("error_key_exists"),
                    "A credential with this key already exists on field Key",
                ));
            }
            self.put(key, &js::parse(call.params["Data"].as_str().unwrap()).unwrap());
            return Ok(self.row(key, |r| self.view(r)));
        }
        let (id, function) = path[1..].split_once(':').unwrap_or((&path[1..], ""));
        let mut rows = self.rows.borrow_mut();
        let at = rows.iter().position(|r| r.id == id).ok_or_else(not_found)?;
        let (now, row) = (self.now(), &mut rows[at]);
        match (call.method, function) {
            // The taker's timeout decides whether a held lock has lapsed, as measured on the live API.
            ("POST", "lock") => {
                let timeout = call.params["timeout"].as_f64().unwrap_or(30.0) * 1000.0;
                if row.locked.is_some_and(|at| now - at < timeout) {
                    return Err(locked_error());
                }
                row.locked = Some(now);
            }
            // Anyone's, held or not.
            ("POST", "unlock") => row.locked = None,
            ("GET", "") => {}
            ("PATCH", "") => {
                row.data = call.params["Data"].as_str().unwrap().into();
                row.updated = now;
            }
            ("DELETE", "") => {
                rows.remove(at);
                return Ok(json!(true));
            }
            other => panic!("no such call: {other:?}"),
        }
        Ok(self.view(&rows[at]))
    }

    /// The API over this store. The call takes effect as it is made; its answer comes a turn of the loop later.
    fn api(self: &Rc<Self>) -> ApiFn {
        let store = self.clone();
        Rc::new(move |call| later(store.call(call)))
    }

    /// The calls since `from`, as `METHOD path`, with row ids left out.
    fn paths_since(&self, from: usize) -> Vec<String> {
        let calls = self.calls.borrow();
        let short = |c: &ApiCall| {
            let path = match c.path.strip_prefix("User/Credential/") {
                Some(rest) => format!("ID{}", rest.find(':').map_or("", |at| &rest[at..])),
                None => c.path.clone(),
            };
            format!("{} {path}", c.method)
        };
        calls[from..].iter().map(short).collect()
    }

    fn call_count(&self) -> usize {
        self.calls.borrow().len()
    }

    fn count(&self, what: &str) -> usize {
        self.paths_since(0).iter().filter(|path| *path == what).count()
    }

    /// Creates and writes of rows.
    fn writes(&self) -> usize {
        self.count("PATCH ID") + self.count("POST User/Credential")
    }
}

/// An answer that is ready and arrives a turn later, like a promise that is awaited.
fn later<T: 'static>(value: T) -> LocalBoxFuture<'static, T> {
    Box::pin(async move {
        tokio::task::yield_now().await;
        value
    })
}

/// Let everything that needs no more than turns of the loop happen.
async fn turns() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

async fn until(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..1000 {
        if condition() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("never happened: {what}");
}

// ── An install over a store ──────────────────────────────────

/// A function a test may replace while the sync that calls it runs.
struct Slot<F: ?Sized>(Rc<RefCell<Rc<F>>>);

impl<F: ?Sized> Clone for Slot<F> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<F: ?Sized> Slot<F> {
    fn new(f: Rc<F>) -> Self {
        Self(Rc::new(RefCell::new(f)))
    }
    fn set(&self, f: Rc<F>) {
        self.0.replace(f);
    }
    fn get(&self) -> Rc<F> {
        self.0.borrow().clone()
    }
}

type Shared<T> = Rc<RefCell<T>>;
type Asked<T> = dyn Fn() -> LocalBoxFuture<'static, Result<T>>;
type Provider = dyn Fn(String) -> LocalBoxFuture<'static, Result<Tokens>>;
type Sleep = dyn Fn(f64) -> LocalBoxFuture<'static, ()>;

struct Install {
    am: Rc<AccountManager>,
    sync: Rc<CredentialSync>,
    store: Rc<Store>,
    /// The refresh tokens sent to the provider; with what was left of the lease, and whether a row was locked then.
    refreshed: Shared<Vec<String>>,
    sent: Shared<Vec<(Option<f64>, bool)>>,
    persisted: Shared<Vec<(String, Tokens)>>,
    admitted: Shared<Vec<Value>>,
    evicted: Shared<Vec<String>>,
    logs: Shared<Vec<String>>,
    sleeps: Shared<Vec<f64>>,
    removals: Shared<Vec<Promise<Result<bool>>>>,
    recoveries: Shared<Vec<Promise<bool>>>,
    /// The callback.net session, `None` when signed out.
    session: Shared<Option<String>>,
    api: Slot<dyn Fn(ApiCall) -> LocalBoxFuture<'static, Result<Value>>>,
    sleep: Slot<Sleep>,
    provider: Slot<Provider>,
    is_signed_in: Slot<Asked<bool>>,
    read_session: Slot<Asked<Option<String>>>,
    said: Slot<dyn Fn(&str)>,
}

struct Setup {
    store: Rc<Store>,
    signed_in: bool,
    /// The accounts' tokens were renewed here, so that the sync may store them; otherwise they are fresh from the config.
    minted: bool,
    /// Whether it is signed in, and as whom, comes from the callback.net token file.
    from_file: bool,
    by: &'static str,
}

impl Default for Setup {
    fn default() -> Self {
        Self { store: Store::new(), signed_in: true, minted: true, from_file: false, by: "this-box" }
    }
}

fn renewed(rt: &str, now: f64) -> Tokens {
    tokens(&format!("{rt}-renewed-at"), &format!("{rt}-renewed-rt"), now + 8.0 * H)
}

fn install(entries: Value) -> Install {
    install_with(entries, Setup::default())
}

fn install_on(store: &Rc<Store>, entries: Value) -> Install {
    install_with(entries, Setup { store: store.clone(), ..Setup::default() })
}

/// One whose tokens were not renewed here.
fn unminted_on(store: &Rc<Store>, entries: Value) -> Install {
    install_with(entries, Setup { store: store.clone(), minted: false, ..Setup::default() })
}

fn install_with(entries: Value, setup: Setup) -> Install {
    let Setup { store, signed_in, minted, from_file, by } = setup;
    let (refreshed, sent): (Shared<Vec<String>>, Shared<Vec<_>>) = Default::default();
    let clock = store.clone();
    let provider: Slot<Provider> = Slot::new(Rc::new(move |rt| later(Ok(renewed(&rt, clock.now())))));
    let refresh_fn: crate::account_manager::RefreshFn = {
        let (refreshed, sent, provider, store) = (refreshed.clone(), sent.clone(), provider.clone(), store.clone());
        Rc::new(move |rt, options| {
            refreshed.borrow_mut().push(rt.clone());
            sent.borrow_mut().push((options.budget_ms, store.rows.borrow().iter().any(|r| r.locked.is_some())));
            provider.get()(rt)
        })
    };
    let options = ManagerOptions {
        refresh_fn: Some(refresh_fn.clone()),
        codex_refresh_fn: Some(refresh_fn),
        ..ManagerOptions::default()
    };
    let am = AccountManager::new(entries.as_array().unwrap(), json!(0.98), options);
    let session = Rc::new(RefCell::new(signed_in.then(|| "session-1".to_string())));
    let (sleeps, logs): (Shared<Vec<f64>>, Shared<Vec<String>>) = Default::default();
    let api = Slot::new(store.api());
    let sleep: Slot<Sleep> = {
        let (sleeps, store) = (sleeps.clone(), store.clone());
        Slot::new(Rc::new(move |ms| {
            sleeps.borrow_mut().push(ms);
            store.tick(ms);
            later(())
        }))
    };
    let is_signed_in: Slot<Asked<bool>> = {
        let session = session.clone();
        Slot::new(Rc::new(move || later(Ok(session.borrow().is_some()))))
    };
    let read_session: Slot<Asked<Option<String>>> = {
        let session = session.clone();
        Slot::new(Rc::new(move || later(Ok(session.borrow().clone()))))
    };
    let said: Slot<dyn Fn(&str)> = {
        let logs = logs.clone();
        Slot::new(Rc::new(move |line: &str| logs.borrow_mut().push(line.into())))
    };
    let (admitted, evicted): (Shared<Vec<Value>>, Shared<Vec<String>>) = Default::default();
    let add_account = {
        let (admitted, am) = (admitted.clone(), am.clone());
        Rc::new(move |entry: Value| {
            admitted.borrow_mut().push(entry.clone());
            Some(am.add_account(&entry))
        })
    };
    let mut options = SyncOptions::new(am.clone(), add_account);
    options.evict_account = {
        let (evicted, am) = (evicted.clone(), am.clone());
        Rc::new(move |account| {
            evicted.borrow_mut().push(account.name());
            am.remove_account(account.index());
        })
    };
    let clock = store.clone();
    options.now = Rc::new(move || clock.now());
    options.by = by.into();
    let slots = (api.clone(), sleep.clone(), said.clone());
    options.api = Rc::new(move |call| slots.0.get()(call));
    options.sleep = Rc::new(move |ms| slots.1.get()(ms));
    options.log = Rc::new(move |line| slots.2.get()(line));
    if !from_file {
        let slots = (is_signed_in.clone(), read_session.clone());
        options.is_signed_in = Rc::new(move || slots.0.get()());
        options.session = Rc::new(move || slots.1.get()());
    }
    let sync = CredentialSync::new(options);

    // As the server wires it.
    let coordinator = sync.clone();
    am.set_refresh_coordinator(Rc::new(move |account, refresh, force| {
        Box::pin(coordinator.coordinate_refresh(account, refresh, force))
    }));
    let persisted: Shared<Vec<(String, Tokens)>> = Rc::default();
    let (listener, saved, accounts) = (sync.clone(), persisted.clone(), Rc::downgrade(&am));
    am.on_token_refresh.set(Rc::new(move |index, tokens, _| {
        let name = accounts.upgrade().and_then(|am| am.account(index)).unwrap().name();
        saved.borrow_mut().push((name, tokens.clone()));
        listener.on_local_tokens(index, tokens);
    }));
    let removals: Shared<Vec<Promise<Result<bool>>>> = Rc::default();
    let (listener, started) = (sync.clone(), removals.clone());
    am.on_account_removed.set(Rc::new(move |account| {
        let removal = listener.on_account_removed(account);
        started.borrow_mut().push(removal);
    }));
    let recoveries: Shared<Vec<Promise<bool>>> = Rc::default();
    let (listener, started) = (sync.clone(), recoveries.clone());
    am.on_account_error.set(Rc::new(move |account| {
        let recovery = listener.on_account_error(account);
        started.borrow_mut().push(recovery);
    }));
    for account in am.list() {
        account.update(|a| a.minted = minted);
    }
    Install {
        am,
        sync,
        store,
        refreshed,
        sent,
        persisted,
        admitted,
        evicted,
        logs,
        sleeps,
        removals,
        recoveries,
        session,
        api,
        sleep,
        provider,
        is_signed_in,
        read_session,
        said,
    }
}

impl Install {
    async fn pass(&self) -> SyncResult {
        self.sync.sync("manual").await.unwrap()
    }

    async fn refresh(&self, force: bool) {
        self.am.ensure_token_fresh(0, force).await;
    }

    fn account(&self, index: i64) -> AccountRef {
        self.am.account(index).unwrap()
    }

    fn names(&self) -> Vec<String> {
        self.am.list().iter().map(AccountRef::name).collect()
    }

    fn credential(&self, index: i64) -> String {
        self.account(index).borrow().credential.clone()
    }

    fn refresh_token(&self, index: i64) -> String {
        self.account(index).borrow().refresh_token.clone().unwrap()
    }

    fn status(&self, index: i64) -> AccountStatus {
        self.account(index).borrow().status
    }

    fn refreshed(&self) -> Vec<String> {
        self.refreshed.borrow().clone()
    }

    /// Every removal started so far, to its end.
    async fn settled(&self) -> Vec<bool> {
        let started = self.removals.borrow().clone();
        let mut written = Vec::new();
        for removal in started {
            written.push(removal.await.unwrap());
        }
        written
    }

    fn pending(&self) -> usize {
        self.sync.pending_removals.borrow().len()
    }

    fn sign_out(&self) {
        self.session.replace(None);
    }

    fn sign_in(&self) {
        self.sign_in_as("session-1");
    }

    fn sign_in_as(&self, session: &str) {
        self.session.replace(Some(session.into()));
    }

    fn logged(&self, text: &str) -> usize {
        self.logs.borrow().iter().filter(|line| line.contains(text)).count()
    }

    /// Fails unless a line of the log holds `text`.
    fn said(&self, text: &str) {
        assert!(self.logged(text) > 0, "not said: {text}\n{}", self.logs.borrow().join("\n"));
    }

    /// The store is out of reach while the returned cell says so.
    fn outage(&self) -> Rc<Cell<bool>> {
        let down = Rc::new(Cell::new(true));
        let (is_down, store) = (down.clone(), self.store.clone());
        self.api.set(Rc::new(move |call| {
            later(if is_down.get() { Err(Error::new("fetch failed")) } else { store.call(call) })
        }));
        down
    }

    /// Run `f` with every pause, after the store's clock has moved by it.
    fn on_sleep(&self, f: impl Fn(f64) + 'static) {
        let (sleeps, store) = (self.sleeps.clone(), self.store.clone());
        self.sleep.set(Rc::new(move |ms| {
            sleeps.borrow_mut().push(ms);
            store.tick(ms);
            f(ms);
            later(())
        }));
    }

    /// Hold every pause that begins from here on until the gate opens. The cell says that one has begun.
    fn hold_sleep(&self, gate: &Gate) -> Rc<Cell<bool>> {
        let waiting = Rc::new(Cell::new(false));
        let (begun, sleeps, store, gate) = (waiting.clone(), self.sleeps.clone(), self.store.clone(), gate.clone());
        self.sleep.set(Rc::new(move |ms| {
            begun.set(true);
            sleeps.borrow_mut().push(ms);
            let (store, gate) = (store.clone(), gate.clone());
            Box::pin(async move {
                gate.opened().await;
                store.tick(ms);
            })
        }));
        waiting
    }

    fn provide(&self, f: impl Fn(&str) -> Result<Tokens> + 'static) {
        self.provider.set(Rc::new(move |rt| later(f(&rt))));
    }

    /// The API with `f` in front, which answers in place of the store when it returns something.
    fn intercept(&self, f: impl Fn(&ApiCall) -> Option<Result<Value>> + 'static) {
        let store = self.store.clone();
        self.api.set(Rc::new(move |call| later(f(&call).unwrap_or_else(|| store.call(call)))));
    }
}

/// A sync as a CLI command builds one: no accounts of its own.
fn cli_on(store: &Rc<Store>, by: &str) -> (Rc<CredentialSync>, Shared<Vec<String>>, Shared<Vec<f64>>) {
    let (options, logs, sleeps) = cli_options(store, by);
    (CredentialSync::new(options), logs, sleeps)
}

fn cli_options(store: &Rc<Store>, by: &str) -> (SyncOptions, Shared<Vec<String>>, Shared<Vec<f64>>) {
    let (logs, sleeps): (Shared<Vec<String>>, Shared<Vec<f64>>) = Default::default();
    let mut options = SyncOptions::without_accounts();
    options.api = store.api();
    options.is_signed_in = Rc::new(|| later(Ok(true)));
    options.session = Rc::new(|| later(Ok(Some("session-1".into()))));
    options.by = by.into();
    let clock = store.clone();
    options.now = Rc::new(move || clock.now());
    let lines = logs.clone();
    options.log = Rc::new(move |line| lines.borrow_mut().push(line.into()));
    let (slept, clock) = (sleeps.clone(), store.clone());
    options.sleep = Rc::new(move |ms| {
        slept.borrow_mut().push(ms);
        clock.tick(ms);
        later(())
    });
    (options, logs, sleeps)
}

const NOTHING: SyncResult = SyncResult {
    signed_in: true,
    adopted: 0,
    pushed: 0,
    created: 0,
    added: 0,
    evicted: 0,
    expired: 0,
    emptied: 0,
    rows: 0,
};

// ── Keys and rows ────────────────────────────────────────────

// js: credential-sync.test.js:132
// js: long-lived-account.test.js:199
#[test]
fn only_oauth_logins_we_refresh_have_a_key_and_it_is_their_identity() {
    assert_eq!(key_of(&claude("a")), "teamrouter.anthropic.uuid-a.org-a");
    assert_eq!(key_of(&claude_with("a", json!({"orgUuid": null}))), "teamrouter.anthropic.uuid-a.Org_a");
    assert_eq!(key_of(&codex_with("c", json!({}))), "teamrouter.codex.acct-c");
    assert_eq!(key_of(&claude_with("a", json!({"id": "id-1"}))), key_of(&claude_with("a", json!({"id": "id-2"}))));
    for not in [
        json!({"name": "k", "type": "apikey", "apiKey": "k"}),
        claude_with("b", json!({"upstream": "https://gateway.example"})),
        claude_with("n", json!({"accountUuid": null})),
        codex_with("c", json!({"accountId": null})),
        Value::Null,
    ] {
        assert_eq!((is_syncable(&not), sync_key_for(&not)), (false, None), "{not}");
    }
    let odd = key_of(&claude_with("a", json!({"orgUuid": null, "orgName": "Acme / R&D team"})));
    assert!(!odd.contains(['/', ' ', '&']), "{odd}");

    let marked = claude_with("a", json!({"longLived": true}));
    assert!(!is_syncable(&marked));
    assert!(is_syncable(&with(marked, json!({"importFrom": "~/.claude/.credentials.json"}))));
}

// js: credential-sync.test.js:152
// js: refresh-token-expiry.test.js:293
#[test]
fn a_row_carries_identity_and_tokens_and_reads_back() {
    let a = claude_with("a", json!({"priority": 5, "disabled": true, "routing": "socks5://x", "displayOrder": 2}));
    let blob = encode_blob(&a, &Tokens::of(&a), T0, "home");
    let identity = json!({"accountUuid": "uuid-a", "orgUuid": "org-a", "orgName": "Org a"});
    let held = json!({"accessToken": "at-a-1", "refreshToken": "rt-a-1", "expiresAt": T0 + 8.0 * H});
    let head = json!({"v": 1, "provider": "anthropic", "name": "a"});
    let expected = with(with(with(head, identity.clone()), held.clone()), json!({"updatedAt": T0, "by": "home"}));
    assert_eq!(js::stringify(&blob), js::stringify(&expected));
    let text = |blob: &Value| json!(js::stringify(blob));
    same(&decode_blob(&text(&blob)).unwrap(), &blob);
    same(&entry_from_blob(&blob), &with(with(json!({"name": "a", "type": "oauth"}), identity), held));
    let codex = codex_with("c", json!({}));
    assert_eq!(entry_from_blob(&office_blob(&codex))["provider"], "codex");
    let over = |extra: Value| text(&with(blob.clone(), extra));
    for bad in [
        json!(""),
        json!("nope"),
        json!("{}"),
        over(json!({"v": 2})),
        over(json!({"accessToken": ""})),
        over(json!({"expiresAt": "soon"})),
        json!(7),
        Value::Null,
    ] {
        assert_eq!(decode_blob(&bad), None, "{bad}");
    }

    // The other thing a row can hold: the time of a removal.
    let stone = tombstone(T0);
    assert_eq!(stone, json!({"_deleted": date::iso_string(T0)}));
    assert_eq!(tombstone_of(&text(&stone)), Some(T0));
    assert_eq!(tombstone_of(&text(&json!({"_deleted": T0}))), Some(T0));
    assert_eq!(decode_blob(&text(&stone)), None);
    for not in [text(&blob), json!("{}"), json!("{\"_deleted\":\"whenever\"}"), json!("nope"), Value::Null] {
        assert_eq!(tombstone_of(&not), None, "{not}");
    }

    // The date travels with the token it describes, not with the account, and only as a date.
    let account = claude_with("a", json!({"refreshTokenExpiresAt": T0 + 99.0 * DAY}));
    let lapses = |blob: &Value| blob.get("refreshTokenExpiresAt").and_then(Value::as_f64);
    let mut token = tokens("at", "rt", T0 + 8.0 * H);
    assert_eq!(lapses(&encode_blob(&account, &token, T0, "box")), None);
    token.refresh_token_expires_at = Some(T0 + 6.0 * DAY);
    let dated = encode_blob(&account, &token, T0, "box");
    assert_eq!(lapses(&dated), Some(T0 + 6.0 * DAY));
    assert_eq!(lapses(&decode_blob(&text(&dated)).unwrap()), Some(T0 + 6.0 * DAY));
    assert_eq!(lapses(&entry_from_blob(&dated)), Some(T0 + 6.0 * DAY));
    let junk = decode_blob(&text(&with(dated, json!({"refreshTokenExpiresAt": "soon"})))).unwrap();
    assert_eq!(junk.get("refreshTokenExpiresAt"), None);
}

// ── A pass ───────────────────────────────────────────────────

// js: credential-sync.test.js:175
#[tokio::test(flavor = "local")]
async fn signed_out_nothing_happens() {
    let i = install_with(json!([claude("a")]), Setup { signed_in: false, ..Setup::default() });
    assert_eq!(i.pass().await, SyncResult::default());
    i.refresh(true).await;
    assert_eq!((i.store.call_count(), i.credential(0).as_str()), (0, "rt-a-1-renewed-at"));
}

// js: credential-sync.test.js:185
#[tokio::test(flavor = "local")]
async fn the_first_pass_stores_every_syncable_account_and_only_those() {
    let gateway = claude_with("g", json!({"upstream": "https://gw.example"}));
    let key = json!({"name": "k", "type": "apikey", "apiKey": "k"});
    let i = install(json!([claude("a"), codex_with("c", json!({})), key, gateway]));
    assert_eq!(i.sync.sync("start").await.unwrap(), SyncResult { created: 2, ..NOTHING });
    let keys: Vec<String> = i.store.rows.borrow().iter().map(|r| r.key.clone()).collect();
    assert_eq!(keys, ["teamrouter.anthropic.uuid-a.org-a", "teamrouter.codex.acct-c"]);
    let blob = i.store.blob(&key_of(&claude("a")));
    assert_eq!((&blob["accessToken"], &blob["by"]), (&json!("at-a-1"), &json!("this-box")));
    assert_eq!(i.pass().await, SyncResult { rows: 2, ..NOTHING });
}

// js: credential-sync.test.js:197
#[tokio::test(flavor = "local")]
async fn a_row_without_an_account_becomes_one_without_another_installs_settings() {
    let store = Store::new();
    let held = pair("b-7", T0 + 6.0 * H);
    let other = claude_with("b", with(held.clone(), json!({"priority": 9, "disabled": true})));
    store.put(&key_of(&other), &office_blob(&other));
    store.put("someone-elses-key", &json!({"whatever": true}));
    let i = install_on(&store, json!([claude("a")]));
    assert_eq!(i.sync.sync("start").await.unwrap(), SyncResult { created: 1, added: 1, rows: 1, ..NOTHING });
    same(&json!(*i.admitted.borrow()), &json!([claude_with("b", held)]));
    let b = i.account(1);
    assert_eq!((b.name().as_str(), b.borrow().priority, b.borrow().disabled), ("b", 0.0, false));
    i.said("\"b\" added from callback.net (signed in on office)");
}

// js: credential-sync.test.js:212
#[tokio::test(flavor = "local")]
async fn a_long_lived_account_takes_no_refreshing_login() {
    let store = Store::new();
    store.put(&key_of(&claude("a")), &office_blob(&claude_with("a", pair("a-9", T0 + 20.0 * H))));
    let a = claude_with("a", json!({"refreshToken": null, "longLived": true, "expiresAt": T0 + H}));
    let i = install_on(&store, json!([a]));
    let done = i.sync.sync("start").await.unwrap();
    assert_eq!((done.adopted, done.added, i.admitted.borrow().len(), i.names().len()), (0, 0, 0, 1));
    let state = || i.account(0).with(|a| (a.credential.clone(), a.refresh_token.clone(), a.long_lived));
    assert_eq!(state(), ("at-a-1".into(), None, true));
    // Nor after a 401.
    i.account(0).update(|a| a.status = AccountStatus::Error);
    assert!(!i.sync.on_account_error(&i.account(0)).await);
    assert_eq!((state().0.as_str(), i.status(0)), ("at-a-1", AccountStatus::Error));
}

// js: credential-sync.test.js:237
#[tokio::test(flavor = "local")]
async fn an_adopted_token_brings_its_rows_date() {
    let store = Store::new();
    let fresher = claude_with("a", with(pair("a-9", T0 + 20.0 * H), json!({"refreshTokenExpiresAt": T0 + 29.0 * DAY})));
    store.put(&key_of(&fresher), &office_blob(&fresher));
    let i = install_on(&store, json!([claude_with("a", json!({"refreshTokenExpiresAt": T0 + 2.0 * DAY}))]));
    assert_eq!(i.sync.sync("start").await.unwrap().adopted, 1);
    assert_eq!(i.refresh_token(0), "rt-a-9");
    assert_eq!(i.account(0).borrow().refresh_token_expires_at, Some(T0 + 29.0 * DAY));
}

// js: credential-sync.test.js:342
#[tokio::test(flavor = "local")]
async fn the_newer_token_wins_each_way() {
    let store = Store::new();
    let (a, b) = (claude("a"), claude("b"));
    store.put(&key_of(&a), &office_blob(&claude_with("a", pair("a-9", T0 + 20.0 * H))));
    store.put(&key_of(&b), &office_blob(&claude_with("b", pair("b-0", T0 + H))));
    let i = install_on(&store, json!([a, b]));
    let done = i.sync.sync("start").await.unwrap();
    assert_eq!(done, SyncResult { adopted: 1, pushed: 1, rows: 2, ..NOTHING });
    let taken = tokens("at-a-9", "rt-a-9", T0 + 20.0 * H);
    assert_eq!(i.account(0).with(tokens_held), taken);
    turns().await;
    // Taking it is saved like any change of tokens, and does not come round as a write.
    assert_eq!(*i.persisted.borrow(), [("a".to_string(), taken)]);
    assert_eq!(store.count("PATCH ID"), 1);
    let blob = store.blob(&key_of(&b));
    assert_eq!((&blob["accessToken"], &blob["by"]), (&json!("at-b-1"), &json!("this-box")));
}

// js: credential-sync.test.js:364
#[tokio::test(flavor = "local")]
async fn a_change_of_tokens_is_stored_once_it_is_renewed_here_and_not_echoed() {
    let i = install(json!([claude("a")]));
    i.pass().await;
    let key = key_of(&claude("a"));
    let before = i.store.writes();
    i.am.update_account_tokens(0, &tokens("at-a-2", "rt-a-2", T0 + 9.0 * H));
    turns().await;
    i.pass().await;
    assert_eq!((i.store.writes(), &i.store.blob(&key)["accessToken"]), (before, &json!("at-a-1")));
    i.refresh(true).await;
    turns().await;
    assert_eq!((i.store.writes(), &i.store.blob(&key)["accessToken"]), (before + 1, &json!("rt-a-2-renewed-at")));
    let expires_at = i.account(0).borrow().expires_at.unwrap();
    i.am.update_account_tokens(0, &tokens("rt-a-2-renewed-at", "rt-a-2-renewed-rt", expires_at));
    turns().await;
    i.pass().await;
    assert_eq!(i.store.writes(), before + 1);
}

// js: credential-sync.test.js:386
#[tokio::test(flavor = "local")]
async fn an_unreadable_row_of_ours_is_rewritten_and_a_failing_store_changes_nothing() {
    let store = Store::new();
    let key = key_of(&claude("a"));
    store.put(&key, &json!({"v": 99, "garbage": true}));
    let i = install_on(&store, json!([claude("a")]));
    assert_eq!(i.pass().await, SyncResult { pushed: 1, rows: 1, ..NOTHING });
    assert_eq!(store.blob(&key)["accessToken"], "at-a-1");

    let broken = install(json!([claude("b")]));
    broken.outage();
    assert_eq!(broken.sync.sync("start").await.unwrap_err().message, "fetch failed");
    assert_eq!(broken.sync.summary()["lastError"], "fetch failed");
    assert_eq!(broken.credential(0), "at-b-1");
}

// js: credential-sync.test.js:1663
#[tokio::test(flavor = "local")]
async fn the_store_is_read_in_pages() {
    let store = Store::new();
    for n in 0..230 {
        let entry = claude(&format!("u{n}"));
        store.put(&key_of(&entry), &blob_by(&entry, "x"));
    }
    let i = install_on(&store, json!([]));
    assert_eq!((i.pass().await.rows, i.admitted.borrow().len()), (230, 230));
    assert_eq!(store.count("GET User/Credential"), 3);
}

// js: credential-sync.test.js:2677
#[tokio::test(flavor = "local")]
async fn the_daily_pass_is_scheduled_and_stopped() {
    let i = install(json!([claude("a")]));
    assert_eq!(i.sync.start().await.unwrap().created, 1);
    assert!(i.sync.timer.borrow().is_some());
    i.sync.stop();
    assert!(i.sync.timer.borrow().is_none());
    let expected = json!({"lastSyncAt": T0, "lastError": null, "rows": 1, "tombstones": 0, "signInNeeded": 0});
    same(&i.sync.summary(), &expected);
}

#[tokio::test(flavor = "local")]
async fn passes_that_overlap_are_one() {
    let i = install(json!([claude("a")]));
    let (first, second) = (i.sync.sync("start"), i.sync.sync("reload"));
    assert_eq!(
        (first.await.unwrap(), second.await.unwrap()),
        (SyncResult { created: 1, ..NOTHING }, SyncResult { created: 1, ..NOTHING })
    );
    assert_eq!(i.store.count("GET User/Credential"), 1);
    assert_eq!(i.pass().await.rows, 1);
}

// js: sync-removed-in-flight.test.js:96
#[tokio::test(flavor = "local")]
async fn a_token_for_an_account_removed_meanwhile_reaches_nobody() {
    let i = install(json!([login("a", json!({})), login("b", json!({})), login("c", json!({}))]));
    let b = i.account(1);
    i.am.remove_account(1);
    i.sync.adopt(
        &b,
        &json!({"by": "other-host", "accessToken": "at-b2", "refreshToken": "rt-b2", "expiresAt": now_ms() + H}),
        "newer",
    );
    assert_eq!((i.names()[1].as_str(), i.refresh_token(1).as_str()), ("c", "rt-c-1"));
}
