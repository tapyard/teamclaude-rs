//! A rotated token is on disk before anything uses it.

use std::cell::{Cell, RefCell};
use std::process::Command;

use futures_util::FutureExt;
use tokio::sync::watch;

use super::*;
use crate::account_pairing::{TokenPersistence, apply_refreshed_tokens, pending_rotation, rotation_baseline};
use crate::config::{
    LiveConfig, RetryOptions, RetryingWriter, Settled, Update, Write, WriteOutcome, atomic_config_update, live,
    load_config,
};
use crate::console::{self, Capture};
use crate::env;
use crate::error::Error;
use crate::support::{Gate, TempHome, eventually, within};

fn tokens(access: &str, refresh: &str, expires_at: f64) -> Tokens {
    Tokens {
        access_token: Some(access.into()),
        refresh_token: Some(refresh.into()),
        expires_at: Some(expires_at),
        refresh_token_expires_at: None,
    }
}

fn old_row() -> Value {
    json!({"id": "a-id", "name": "a", "type": "oauth", "accessToken": "at-old", "refreshToken": "rt-old", "expiresAt": 1000})
}

fn grants_new() -> RefreshFn {
    Rc::new(|_, _| Box::pin(async { Ok(tokens("at-new", "rt-new", now_ms() + HOUR)) }))
}

/// One write the test settles by hand.
struct Asked {
    generation: u64,
    account: AccountRef,
    sent: String,
    held_at_call: Option<String>,
    first: watch::Sender<Option<WriteOutcome>>,
    last: watch::Sender<Option<WriteOutcome>>,
}

impl Asked {
    fn settle_first(&self, outcome: WriteOutcome) {
        self.first.send_replace(Some(outcome));
    }
    fn settle_last(&self, outcome: WriteOutcome) {
        if self.first.borrow().is_none() {
            self.settle_first(outcome);
        }
        self.last.send_replace(Some(outcome));
    }
}

fn promise(sender: &watch::Sender<Option<WriteOutcome>>) -> Settled<WriteOutcome> {
    let mut receiver = sender.subscribe();
    async move { receiver.wait_for(Option::is_some).await.unwrap().unwrap() }.boxed_local().shared()
}

type Calls = Rc<RefCell<Vec<Rc<Asked>>>>;

fn script(m: &AccountManager) -> Calls {
    let calls: Calls = Rc::default();
    let log = calls.clone();
    m.token_persister.set(Rc::new(move |account: &AccountRef, _: &Tokens, sent: &str| {
        let asked = Asked {
            generation: log.borrow().len() as u64 + 1,
            account: account.clone(),
            sent: sent.into(),
            held_at_call: account.borrow().refresh_token.clone(),
            first: watch::channel(None).0,
            last: watch::channel(None).0,
        };
        let write = Write { generation: asked.generation, first: promise(&asked.first), last: promise(&asked.last) };
        log.borrow_mut().push(Rc::new(asked));
        write
    }));
    calls
}

async fn call(calls: &Calls, n: usize) -> Rc<Asked> {
    eventually("the save to be asked for", || calls.borrow().len() >= n).await;
    calls.borrow()[n - 1].clone()
}

type Heard = Rc<RefCell<Vec<(Option<String>, Option<bool>)>>>;

fn hear(m: &AccountManager) -> Heard {
    let heard: Heard = Rc::default();
    let sink = heard.clone();
    m.on_token_refresh
        .set(Rc::new(move |_, tokens, saved| sink.borrow_mut().push((tokens.refresh_token.clone(), saved))));
    heard
}

fn one(options: ManagerOptions) -> (Rc<AccountManager>, AccountRef) {
    let refresh_fn = options.refresh_fn.clone().or_else(|| Some(grants_new()));
    let m = manager_with(json!([old_row()]), json!(0.98), ManagerOptions { refresh_fn, ..options });
    let account = m.account(0).unwrap();
    (m, account)
}

fn holds(account: &AccountRef) -> Option<String> {
    account.borrow().refresh_token.clone()
}

fn pending(account: &AccountRef) -> Option<u64> {
    account.borrow().persist_pending.as_ref().map(|p| p.generation)
}

fn said(printed: &Capture, line: &str) -> bool {
    printed.lines().iter().any(|l| l == line)
}

// js: token-persist-before-publish.test.js:73
// js: token-persist-before-publish.test.js:97
#[tokio::test(flavor = "local")]
async fn a_committed_save_publishes_the_pair() {
    for (outcome, line) in [
        (WriteOutcome::Committed, "[TeamClaude] Token persisted for \"a\""),
        (WriteOutcome::CommittedUnlocked, "[TeamClaude] Token persisted for \"a\" (written without the config lock)"),
    ] {
        let printed = console::capture();
        let (m, account) = one(ManagerOptions::default());
        let (calls, heard) = (script(&m), hear(&m));
        let done = m.ensure_token_fresh(0, false);
        let asked = call(&calls, 1).await;
        assert_eq!((asked.held_at_call.as_deref(), asked.sent.as_str()), (Some("rt-old"), "rt-old"));
        assert_eq!((&asked.account, account.borrow().credential.as_str()), (&account, "at-old"));
        asked.settle_last(outcome);
        done.await;
        assert_eq!((account.borrow().credential.as_str(), holds(&account).as_deref()), ("at-new", Some("rt-new")));
        assert_eq!(
            (pending(&account), heard.borrow().as_slice()),
            (None, [(Some("rt-new".into()), Some(true))].as_slice())
        );
        assert!(said(&printed, "[TeamClaude] Token refreshed for account \"a\"") && said(&printed, line));
    }
}

// js: token-persist-before-publish.test.js:111
#[tokio::test(flavor = "local")]
async fn a_failed_first_attempt_publishes_with_the_save_pending() {
    let printed = console::capture();
    let (m, account) = one(ManagerOptions::default());
    let (calls, heard) = (script(&m), hear(&m));
    let done = m.ensure_token_fresh(0, false);
    let asked = call(&calls, 1).await;
    asked.settle_first(WriteOutcome::Pending);
    done.await;
    assert_eq!((holds(&account).as_deref(), pending(&account)), (Some("rt-new"), Some(1)));
    {
        // A save that failed is no failure of the grant.
        let a = account.borrow();
        assert_eq!((&a.dead_refresh_token, &a.last_refresh_failure, a.status), (&None, &None, AccountStatus::Active));
    }
    asked.settle_last(WriteOutcome::Committed);
    eventually("the marker to clear", || pending(&account).is_none()).await;
    assert_eq!(heard.borrow()[0].1, Some(false));
    assert!(said(&printed, "[TeamClaude] Token refreshed for account \"a\" (persistence pending)"));
    assert!(said(&printed, "[TeamClaude] Token persisted for \"a\""));
}

// js: token-persist-before-publish.test.js:139
#[tokio::test(flavor = "local")]
async fn a_slow_first_attempt_publishes_with_the_save_pending() {
    let (m, account) = one(ManagerOptions { token_publish_wait_ms: Some(0.0), ..Default::default() });
    let calls = script(&m);
    m.ensure_token_fresh(0, false).await;
    assert_eq!(calls.borrow().len(), 1);
    assert_eq!((holds(&account).as_deref(), pending(&account)), (Some("rt-new"), Some(1)));
}

// js: token-persist-before-publish.test.js:150
#[tokio::test(flavor = "local")]
async fn a_superseded_save_publishes_nothing() {
    let printed = console::capture();
    let (m, account) = one(ManagerOptions::default());
    let (calls, heard) = (script(&m), hear(&m));
    let superseded: Rc<RefCell<Vec<AccountRef>>> = Rc::default();
    let sink = superseded.clone();
    m.on_token_superseded.set(Rc::new(move |account| sink.borrow_mut().push(account.clone())));
    let done = m.ensure_token_fresh(0, false);
    call(&calls, 1).await.settle_last(WriteOutcome::Superseded);
    done.await;
    assert_eq!((holds(&account).as_deref(), heard.borrow().len()), (Some("rt-old"), 0));
    assert_eq!(*superseded.borrow(), [account]);
    assert!(said(
        &printed,
        "[TeamClaude] Discarding refresh result for \"a\" — the config holds a different credential"
    ));
}

// js: token-persist-before-publish.test.js:171
#[tokio::test(flavor = "local")]
async fn tokens_replaced_during_the_save_stay() {
    let printed = console::capture();
    let (m, account) = one(ManagerOptions::default());
    let (calls, heard) = (script(&m), hear(&m));
    let done = m.ensure_token_fresh(0, false);
    let asked = call(&calls, 1).await;
    m.update_account_tokens(0, &tokens("at-signin", "rt-signin", now_ms() + HOUR));
    asked.settle_last(WriteOutcome::Committed);
    done.await;
    assert_eq!(holds(&account).as_deref(), Some("rt-signin"));
    assert_eq!(*heard.borrow(), [(Some("rt-signin".into()), None)]);
    assert!(said(&printed, "[TeamClaude] Discarding refresh result for \"a\" — replaced while it was being saved"));
}

// js: token-persist-before-publish.test.js:191
#[tokio::test(flavor = "local")]
async fn an_account_removed_during_the_save_gets_nothing() {
    let entries = json!([api_key("z", json!({})), old_row()]);
    let m = manager_with(entries, json!(0.98), ManagerOptions { refresh_fn: Some(grants_new()), ..Default::default() });
    let (calls, heard) = (script(&m), hear(&m));
    let account = m.account(1).unwrap();
    let done = m.ensure_token_fresh(1, false);
    let asked = call(&calls, 1).await;
    m.remove_account(0);
    m.remove_account(0);
    asked.settle_last(WriteOutcome::Committed);
    done.await;
    assert_eq!((holds(&account).as_deref(), heard.borrow().len()), (Some("rt-old"), 0));
}

// js: token-persist-before-publish.test.js:213
#[tokio::test(flavor = "local")]
async fn a_pending_save_holds_back_a_routine_renewal_only() {
    let grants = Rc::new(Cell::new(0));
    let count = grants.clone();
    let refresh: RefreshFn = Rc::new(move |_, _| {
        count.set(count.get() + 1);
        let n = count.get();
        // A minute left: expiring soon, not expired.
        Box::pin(async move { Ok(tokens("at", &format!("rt-{n}"), now_ms() + 60_000.0)) })
    });
    let options =
        ManagerOptions { refresh_fn: Some(refresh), forced_refresh_floor_ms: Some(0.0), ..Default::default() };
    let (m, account) = one(options);
    let calls = script(&m);
    let done = m.ensure_token_fresh(0, false);
    call(&calls, 1).await.settle_first(WriteOutcome::Pending);
    done.await;
    m.ensure_token_fresh(0, false).await;
    assert_eq!(grants.get(), 1);
    let forced = m.ensure_token_fresh(0, true);
    let second = call(&calls, 2).await;
    assert_eq!(grants.get(), 2);
    second.settle_first(WriteOutcome::Pending);
    forced.await;
    assert_eq!(pending(&account), Some(2));
    // Only its own generation clears the marker.
    calls.borrow()[0].settle_last(WriteOutcome::Coalesced);
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert_eq!(pending(&account), Some(2));
    second.settle_last(WriteOutcome::Committed);
    eventually("the marker to clear", || pending(&account).is_none()).await;
}

fn config_of(accounts: Value) -> Value {
    json!({"proxy": {"port": 1, "apiKey": "k"}, "upstreamProxy": false, "accounts": accounts})
}

type RotationWriter = RetryingWriter<AccountRef, crate::account_pairing::PendingRotation>;

/// A manager whose rotations go through the real config writer; the first `fail` attempts do not reach the disk.
fn writing_manager(accounts: &[Value], fail: usize) -> (Rc<AccountManager>, Rc<RotationWriter>) {
    let row = accounts[0].clone();
    let failures = Cell::new(fail);
    let mut options = RetryOptions::new(|account: &AccountRef| account.name());
    options.log = Rc::new(|_| {});
    options.sleep = Rc::new(|_| Box::pin(std::future::pending()));
    let writer = RetryingWriter::new(
        move |account: AccountRef, pending: crate::account_pairing::PendingRotation| {
            if failures.get() > 0 {
                failures.set(failures.get() - 1);
                return std::future::ready(Err(Error::new("EIO"))).boxed_local();
            }
            async move {
                let mut outcome = WriteOutcome::Superseded;
                atomic_config_update(|disk, info| {
                    let id = account.borrow().id.clone();
                    let rows = disk["accounts"].as_array_mut().unwrap();
                    let row = rows.iter_mut().find(|r| r["id"].as_str() == id.as_deref()).unwrap();
                    if !apply_refreshed_tokens(row, &pending) {
                        return Ok(Update::Skip);
                    }
                    outcome = if info.locked { WriteOutcome::Committed } else { WriteOutcome::CommittedUnlocked };
                    Ok(Update::Write)
                })
                .await?;
                Ok(outcome)
            }
            .boxed_local()
        },
        options,
    );
    // A slow disk must not turn a committed save into a pending one.
    let options =
        ManagerOptions { refresh_fn: Some(grants_new()), token_publish_wait_ms: Some(600_000.0), ..Default::default() };
    let m = AccountManager::new(accounts, json!(0.98), options);
    let saves = writer.clone();
    m.token_persister.set(Rc::new(move |account: &AccountRef, tokens: &Tokens, sent: &str| {
        let baseline = rotation_baseline(Some(&row), Some(sent));
        saves.write_and_report(account.clone(), |pending| pending_rotation(pending, &baseline, tokens.clone()))
    }));
    (m, writer)
}

// js: token-persist-before-publish.test.js:279
#[tokio::test(flavor = "local")]
async fn a_restart_from_the_committed_file_drops_a_stale_rejection() {
    let home = TempHome::new();
    home.write_config(&config_of(json!([old_row()])));
    let before = manager(json!([old_row()]));
    before.account(0).unwrap().update(|a| {
        a.status = AccountStatus::Error;
        a.error_reason = Some(ErrorReason { code: "refresh_rejected".into(), ..Default::default() });
    });
    let state = before.export_quota_state();
    assert!(state[0]["rejected"].is_object());

    let (m, writer) = writing_manager(&[old_row()], 0);
    m.ensure_token_fresh(0, false).await;
    within("the save to settle", writer.idle()).await;

    let restarted = || {
        let config = load_config().unwrap().unwrap();
        let m = manager(config["accounts"].clone());
        m.restore_quota_state(&state);
        m.account(0).unwrap()
    };
    let after = restarted();
    assert_eq!((holds(&after).as_deref(), after.borrow().status), (Some("rt-new"), AccountStatus::Active));
    home.write_config(&config_of(json!([old_row()])));
    assert_eq!(restarted().borrow().status, AccountStatus::Error);
}

/// Tells the re-run test binary that it is the process to be killed, and whether its first write fails.
const CHILD: &str = "TC_TEST_KILLED_AFTER_PUBLISH";

// js: token-persist-before-publish.test.js:367
#[tokio::test(flavor = "local")]
async fn a_kill_after_token_persisted_loses_nothing() {
    use std::io::{BufRead, BufReader};
    let role = std::env::var(CHILD).ok();
    if let Some(role) = role {
        let (path, fail) = role.split_once('|').unwrap();
        let _config = env::scoped(&[("TEAMCLAUDE_CONFIG", Some(path))]);
        let accounts = load_config().unwrap().unwrap()["accounts"].as_array().unwrap().clone();
        let (m, _writer) = writing_manager(&accounts, usize::from(fail == "1"));
        m.ensure_token_fresh(0, false).await;
        println!("\nREADY {}", holds(&m.account(0).unwrap()).unwrap());
        return std::future::pending().await;
    }
    for fail_first in [false, true] {
        let home = TempHome::new();
        let path = home.write_config(&config_of(json!([old_row()])));
        let name = "account_manager::tests::persist_before_publish::a_kill_after_token_persisted_loses_nothing";
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, format!("{}|{}", path.display(), u8::from(fail_first)))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut said = String::new();
        // Ends with the pipe too, if the child dies first.
        for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
            said.push_str(&line);
            said.push('\n');
            if line.starts_with("READY") {
                break;
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(said.contains("READY rt-new"), "{said}");
        assert_eq!(said.contains("Token refreshed for account \"a\" (persistence pending)"), fail_first, "{said}");
        assert_eq!(said.contains("Token persisted for \"a\""), !fail_first, "{said}");
        let on_disk = home.read_config();
        assert_eq!(on_disk["accounts"][0]["refreshToken"], if fail_first { "rt-old" } else { "rt-new" });
    }
}

/// The server's own persistence over a config file, with retries that wait for the test.
struct Server {
    m: Rc<AccountManager>,
    config: LiveConfig,
    persistence: Rc<TokenPersistence>,
    reloads: Rc<Cell<u32>>,
    errors: Rc<RefCell<Vec<String>>>,
    /// The pause the writer is in.
    pause: Rc<RefCell<Option<Gate>>>,
}

impl Server {
    fn new(row: Value, publish_wait_ms: f64) -> Self {
        let config = live(config_of(json!([row])));
        let options = ManagerOptions {
            refresh_fn: Some(grants_new()),
            token_publish_wait_ms: Some(publish_wait_ms),
            ..Default::default()
        };
        let m = manager_with(json!([row]), json!(0.98), options);
        let reloads: Rc<Cell<u32>> = Rc::default();
        let errors: Rc<RefCell<Vec<String>>> = Rc::default();
        let pause: Rc<RefCell<Option<Gate>>> = Rc::default();
        let (count, sink, parked) = (reloads.clone(), errors.clone(), pause.clone());
        let persistence = TokenPersistence::new(
            m.clone(),
            config.clone(),
            Rc::new(move || {
                count.set(count.get() + 1);
                Box::pin(async { Ok(()) })
            }),
            Some(Rc::new(move |line| sink.borrow_mut().push(line.to_string()))),
            |options| {
                options.log = Rc::new(|_| {});
                options.sleep = Rc::new(move |_| {
                    let gate = Gate::new();
                    parked.replace(Some(gate.clone()));
                    Box::pin(async move { gate.opened().await })
                });
            },
        );
        let (save, tell, install) = (persistence.clone(), persistence.clone(), persistence.clone());
        m.token_persister
            .set(Rc::new(move |account: &AccountRef, tokens: &Tokens, sent: &str| save.persist(account, tokens, sent)));
        m.on_token_superseded.set(Rc::new(move |account| tell.superseded(account)));
        m.on_token_refresh.set(Rc::new(move |index, tokens, saved| {
            if saved.is_none() {
                install.installed(index, tokens);
            }
        }));
        Self { m, config, persistence, reloads, errors, pause }
    }

    fn account(&self) -> AccountRef {
        self.m.account(0).unwrap()
    }

    /// The next pause of the writer.
    async fn parked(&self) -> Gate {
        eventually("the writer to park a retry", || self.pause.borrow().is_some()).await;
        self.pause.borrow_mut().take().unwrap()
    }

    /// Nothing is pending, the write that an adopted credential starts included.
    async fn settled(&self) {
        eventually("the writer to settle", || {
            self.persistence.writer.pending_keys().is_empty() && pending(&self.account()).is_none()
        })
        .await;
    }
}

fn signed_in() -> Value {
    let mut row = old_row();
    row["accessToken"] = json!("at-signin");
    row["refreshToken"] = json!("rt-signin");
    row["expiresAt"] = json!(now_ms() + 60_000.0);
    row
}

// js: token-persist-before-publish.test.js:498
#[tokio::test(flavor = "local")]
async fn installed_tokens_replace_the_old_ones_on_disk() {
    let home = TempHome::new();
    home.write_config(&config_of(json!([old_row()])));
    let s = Server::new(old_row(), 600_000.0);
    s.m.update_account_tokens(0, &tokens("at-S", "rt-S", now_ms() + HOUR));
    s.settled().await;
    let row = &home.read_config()["accounts"][0];
    assert_eq!((&row["refreshToken"], &row["accessToken"]), (&json!("rt-S"), &json!("at-S")));
    assert_eq!(s.config.borrow()["accounts"][0]["refreshToken"], "rt-S");
}

// js: token-persist-before-publish.test.js:521
#[tokio::test(flavor = "local")]
async fn a_superseded_save_takes_the_credential_on_disk() {
    let home = TempHome::new();
    home.write_config(&config_of(json!([signed_in()])));
    let s = Server::new(old_row(), 600_000.0);
    s.m.ensure_token_fresh(0, false).await;
    s.settled().await;
    let account = s.account();
    assert_eq!((holds(&account).as_deref(), account.borrow().credential.as_str()), (Some("rt-signin"), "at-signin"));
    assert_eq!(s.reloads.get(), 0);
}

// js: token-persist-before-publish.test.js:538
#[tokio::test(flavor = "local")]
async fn without_a_row_the_save_is_retried_until_the_account_leaves() {
    let home = TempHome::new();
    let mut other = old_row();
    other["id"] = json!("other-id");
    other["name"] = json!("other");
    home.write_config(&config_of(json!([other])));
    let s = Server::new(old_row(), 600_000.0);
    s.m.ensure_token_fresh(0, false).await;
    let account = s.account();
    assert!(holds(&account).as_deref() == Some("rt-new") && pending(&account).is_some());
    s.parked().await.open();
    let next = s.parked().await;
    assert_eq!(s.persistence.writer.pending_keys(), std::slice::from_ref(&account));
    let errors = s.errors.borrow().clone();
    let no_row = "ERROR: the refreshed token of \"a\" cannot be saved: no row";
    assert_eq!(errors.iter().filter(|l| l.contains(no_row)).count(), 1, "{errors:?}");
    s.m.remove_account(0);
    next.open();
    within("the writer to settle", s.persistence.writer.idle()).await;
    eventually("the marker to clear", || pending(&account).is_none()).await;
}

/// Hold the config lock as another live process would.
fn hold_lock(home: &TempHome) -> std::path::PathBuf {
    let lock = home.dir.path().join("config.json.lock");
    std::fs::write(&lock, json!({"pid": std::process::id(), "at": now_ms()}).to_string()).unwrap();
    lock
}

// js: token-persist-before-publish.test.js:632
// js: token-persist-before-publish.test.js:687
#[tokio::test(flavor = "local")]
async fn a_late_save_that_finds_a_sign_in_hands_it_over_unless_the_account_moved_on() {
    for moved_on in [false, true] {
        let printed = console::capture();
        let home = TempHome::new();
        home.write_config(&config_of(json!([signed_in()])));
        let s = Server::new(old_row(), 0.0);
        let lock = hold_lock(&home);
        s.m.ensure_token_fresh(0, false).await;
        let account = s.account();
        assert_eq!(holds(&account).as_deref(), Some("rt-new"), "published past the wait");
        assert!(pending(&account).is_some());
        if moved_on {
            s.m.update_account_tokens(0, &tokens("at-store", "rt-store", now_ms() + HOUR));
        }
        std::fs::remove_file(lock).unwrap();
        s.settled().await;
        if moved_on {
            assert_eq!(holds(&account).as_deref(), Some("rt-store"));
            assert!(printed.text().contains(
                "A late save for \"a\" found a different credential in the config; the account has moved on since"
            ));
        } else {
            assert_eq!(
                (holds(&account).as_deref(), account.borrow().credential.as_str()),
                (Some("rt-signin"), "at-signin")
            );
            assert!(printed.text().contains("Discarding refresh result for \"a\" — the config holds a different credential (found after it was published)"));
            assert_eq!(home.read_config()["accounts"][0]["refreshToken"], "rt-signin");
        }
        assert_eq!(s.reloads.get(), 0);
    }
}

// js: token-persist-before-publish.test.js:658
#[tokio::test(flavor = "local")]
async fn a_retried_save_that_finds_a_sign_in_hands_it_over() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempHome::new();
    let path = home.write_config(&config_of(json!([old_row()])));
    let dir = path.parent().unwrap().to_path_buf();
    let mode = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    let s = Server::new(old_row(), 600_000.0);
    mode(0o500);
    if std::fs::write(dir.join("probe"), "").is_ok() {
        // Root writes anywhere; the sample skips the case then.
        return;
    }
    s.m.ensure_token_fresh(0, false).await;
    mode(0o700);
    let account = s.account();
    assert!(holds(&account).as_deref() == Some("rt-new") && pending(&account).is_some());
    home.write_config(&config_of(json!([signed_in()])));
    s.parked().await.open();
    s.settled().await;
    assert_eq!((holds(&account).as_deref(), account.borrow().credential.as_str()), (Some("rt-signin"), "at-signin"));
    assert_eq!(home.read_config()["accounts"][0]["refreshToken"], "rt-signin");
}
