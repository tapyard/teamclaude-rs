//! `tui-resets`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures_util::future::{FutureExt, LocalBoxFuture};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::*;
use crate::account_manager::{AccountManager, AccountRef};
use crate::claude_resets::{
    ClaimVerdict, ClaudeRedeemerOptions, ClaudeResetRedeemer, RedeemPool, StatusRead, parse_reset_status,
};
use crate::codex_reset_credits::{CodexRedeemerOptions, CreditDetails, ResetCredit, ResetCreditRedeemer};
use crate::codex_usage::CodexUsage;
use crate::error::{Error, Result};
use crate::oauth::{Usage, UsageError};
use crate::provider::Provider;
use crate::reset_actions::{Grant, ManualRedeemResult, ResetDetails, create_reset_actions};
use crate::reset_readings::remember_reset_reading;
use crate::tui::text::display_width;
use crate::tui::{Mode, PanelResets, SelAction};

fn at(iso: &str) -> f64 {
    crate::js::date::parse(iso)
}

fn start() -> f64 {
    at("2026-11-13T12:00:00Z")
}

/// The clock and the zone the file runs in.
fn london() -> (crate::clock::ClockGuard, crate::env::Scope) {
    (crate::clock::freeze(start()), crate::env::scoped(&[("TZ", Some("Europe/London"))]))
}

fn grant(id: &str, kind: &'static str, label: &str, left: f64) -> Grant {
    Grant {
        id: id.into(),
        kind,
        label: Some(label.into()),
        resets_left: left,
        resets_total: Some(2.0),
        clears: vec!["five_hour".into(), "seven_day".into()],
        ends_at: Some(start() + 10.0 * DAY),
        next: true,
        blocked: None,
        warnings: Vec::new(),
    }
}

/// The reading of the sample's `details()`: held grants among spent ones.
fn details() -> ResetDetails {
    let spent = |id, kind, label: &str| Grant { blocked: Some("no resets left".into()), ..grant(id, kind, label, 0.0) };
    ResetDetails {
        provider: "claude",
        error: None,
        ineligible_reason: None,
        at_limit: Some(true),
        exhausted: vec!["seven_day".into(), "seven_day_overage_included".into()],
        cooldown_until: Some(start() + HOUR),
        weekly_resets_at: Some(at("2026-11-14T21:00:00Z")),
        fleet_hold_until: Some(start() + 2.0 * HOUR),
        grants: vec![
            spent("weekly-spent", "weekly", "Spent weekly gift"),
            grant("weekly-1", "weekly", "Full reset", 1.0),
            spent("fable-spent-1", "fable", "Spent Fable gift 1"),
            spent("fable-spent-2", "fable", "Spent Fable gift 2"),
            Grant {
                resets_total: Some(3.0),
                clears: vec!["seven_day_overage_included".into()],
                next: false,
                warnings: vec!["does not clear seven_day".into(), "a reset recently landed".into()],
                ..grant("fable-1", "fable", "Launch gift", 3.0)
            },
            Grant {
                resets_total: Some(1.0),
                clears: vec!["five_hour".into()],
                next: false,
                blocked: Some("reset is paused".into()),
                ..grant("session-1", "session", "Paused gift", 1.0)
            },
        ],
        seen_at: None,
        stale: false,
        retry_at: None,
    }
}

type Read = Rc<dyn Fn(&AccountRef) -> LocalBoxFuture<'static, Result<Option<ResetDetails>>>>;
type Redeem = Rc<dyn Fn(&AccountRef, &str) -> LocalBoxFuture<'static, Result<ManualRedeemResult>>>;

struct Actions {
    read: Read,
    redeem: Redeem,
}

impl PanelResets for Actions {
    fn cached(&self, _: &AccountRef) -> Option<ResetDetails> {
        None
    }

    fn read_window(&self, _: &AccountRef) -> Option<(Option<f64>, f64)> {
        None
    }

    fn read(&self, account: &AccountRef) -> LocalBoxFuture<'static, Result<Option<ResetDetails>>> {
        (self.read)(account)
    }

    fn redeem(&self, account: &AccountRef, grant: &str) -> LocalBoxFuture<'static, Result<ManualRedeemResult>> {
        (self.redeem)(account, grant)
    }
}

fn reading(read: impl Fn() -> Result<ResetDetails> + 'static) -> Read {
    Rc::new(move |_| {
        let result = read().map(Some);
        async move { result }.boxed_local()
    })
}

fn verdict(redeemed: bool, uncertain: bool, message: &str) -> ManualRedeemResult {
    ManualRedeemResult { redeemed, uncertain, message: message.into(), ..ManualRedeemResult::default() }
}

fn spending(spend: impl Fn(&str) -> Result<ManualRedeemResult> + 'static) -> Redeem {
    Rc::new(move |_, grant| {
        let result = spend(grant);
        async move { result }.boxed_local()
    })
}

fn default_read() -> Read {
    reading(|| Ok(details()))
}

fn default_redeem() -> Redeem {
    spending(|_| Ok(verdict(true, false, "Reset spent on \"banked\"")))
}

/// plain, banked (four credits) and an API key.
fn pool() -> Rc<AccountManager> {
    let am = manager(&[oauth("plain"), oauth("banked"), apikey("key")]);
    quota(&am, 1, json!({"resetCredits": {"available": 4, "seenAt": now()}}));
    am
}

struct Panel {
    s: Screen,
    am: Rc<AccountManager>,
}

impl std::ops::Deref for Panel {
    type Target = Screen;
    fn deref(&self) -> &Screen {
        &self.s
    }
}

fn over(am: Rc<AccountManager>, actions: Rc<dyn PanelResets>, reset_now: Option<Rc<dyn Fn() -> f64>>) -> Panel {
    let s = screen_with(am.clone(), base_config(), |o| {
        o.reset_actions = Some(actions);
        if let Some(reset_now) = reset_now {
            o.reset_now = reset_now;
        }
    });
    Panel { s, am }
}

fn panel(read: Read, redeem: Redeem) -> Panel {
    over(pool(), Rc::new(Actions { read, redeem }), None)
}

fn plain_panel() -> Panel {
    panel(default_read(), default_redeem())
}

fn open(p: &Screen) {
    p.keys(&["r", "enter"]);
}

async fn opened(p: &Screen) {
    open(p);
    settle().await;
}

/// The frame's lines with their colours.
fn frame(p: &Screen, columns: usize, rows: usize) -> Vec<String> {
    let buf = p.frame(columns, rows);
    let body = buf.strip_prefix("\x1b[H").unwrap();
    let body = body.strip_suffix("\x1b[?25l").or_else(|| body.strip_suffix("\x1b[?25h")).unwrap();
    body.split("\r\n").map(str::to_string).collect()
}

fn text(p: &Screen) -> String {
    frame(p, 120, 28).iter().map(|l| plain(l)).collect::<Vec<_>>().join("\n")
}

fn footer(p: &Screen) -> String {
    plain(frame(p, 120, 28).last().unwrap())
}

fn panel_lines(p: &Screen, width: usize) -> Vec<String> {
    let ui = p.ui.borrow();
    p.resets_lines(ui.resets_panel.as_ref(), width)
}

fn panel_text(p: &Screen, width: usize) -> String {
    panel_lines(p, width).iter().map(|l| plain(l)).collect::<Vec<_>>().join("\n")
}

fn state<T>(p: &Screen, f: impl FnOnce(&crate::tui::resets::ResetsPanel) -> T) -> T {
    f(p.ui.borrow().resets_panel.as_ref().expect("no panel"))
}

fn grant_ids(p: &Screen) -> Vec<String> {
    state(p, |panel| panel.details.as_ref().unwrap().grants.iter().map(|g| g.id.clone()).collect())
}

fn found(text: &str, pattern: &str) -> bool {
    regex_lite::Regex::new(pattern).unwrap().is_match(text)
}

fn mode(p: &Screen) -> Mode {
    p.ui.borrow().mode
}

// js: tui-resets.test.js:94
#[tokio::test(flavor = "local")]
async fn r_selects_the_first_holding_account_and_enter_reads_it() {
    let _env = london();
    let seen: Rc<RefCell<Vec<i64>>> = Rc::default();
    let record = seen.clone();
    let read: Read = Rc::new(move |account| {
        record.borrow_mut().push(account.index());
        async { Ok(Some(details())) }.boxed_local()
    });
    let p = panel(read, default_redeem());
    quota(&p.am, 0, json!({"resetCredits": {"available": 1, "seenAt": now()}}));
    p.am.account(1).unwrap().update(|a| a.display_order = Some(0.0));
    p.am.account(0).unwrap().update(|a| a.display_order = Some(1.0));
    p.key("r");
    assert_eq!(mode(&p), Mode::Select);
    {
        let ui = p.ui.borrow();
        assert_eq!((ui.sel_action, ui.sel_return, ui.sel_idx), (Some(SelAction::Resets), Mode::Normal, 1));
    }
    assert!(found(&footer(&p), "Enter.*resets"));
    p.key("enter");
    assert_eq!(mode(&p), Mode::Resets);
    assert!(state(&p, |panel| panel.loading));
    assert_eq!(*seen.borrow(), [1]);
    settle().await;
    assert!(!state(&p, |panel| panel.loading));
    assert_eq!(grant_ids(&p)[0], "weekly-1");
}

// js: tui-resets.test.js:115
#[tokio::test(flavor = "local")]
async fn with_no_held_resets_the_picker_starts_at_the_first_displayed_account() {
    let _env = london();
    let p = plain_panel();
    p.am.account(1).unwrap().update(|a| {
        a.quota.reset_credits = None;
        a.display_order = Some(0.0);
    });
    p.am.account(0).unwrap().update(|a| a.display_order = Some(1.0));
    for key in ["esc", "q"] {
        p.key("r");
        assert_eq!(p.ui.borrow().sel_idx, 1);
        p.key(key);
        assert_eq!(mode(&p), Mode::Normal);
    }
}

// js: tui-resets.test.js:128
#[tokio::test(flavor = "local")]
async fn unsupported_accounts_stay_in_the_picker_with_a_reason_and_codex_opens() {
    let _env = london();
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    let record = seen.clone();
    let read: Read = Rc::new(move |account| {
        record.borrow_mut().push(account.name());
        async { Ok(Some(ResetDetails { provider: "codex", ..details() })) }.boxed_local()
    });
    let p = panel(read, default_redeem());
    p.key("r");
    p.ui.borrow_mut().sel_idx = 2;
    p.key("enter");
    assert_eq!(mode(&p), Mode::Select);
    assert!(p.log()[0].contains("not an OAuth Claude or Codex account"));
    p.am.account(0).unwrap().update(|a| a.upstream = Some("https://backend.invalid".into()));
    p.ui.borrow_mut().sel_idx = 0;
    p.key("enter");
    assert_eq!(mode(&p), Mode::Select);
    assert!(seen.borrow().is_empty());
    p.am.account(1).unwrap().update(|a| a.provider = Provider::Codex);
    p.ui.borrow_mut().sel_idx = 1;
    p.key("enter");
    settle().await;
    assert_eq!(*seen.borrow(), ["banked"]);
    assert!(text(&p).contains("Codex"));
}

// js: tui-resets.test.js:149
#[tokio::test(flavor = "local")]
async fn the_panel_shows_held_grants_within_the_frame_width() {
    let _env = london();
    let p = plain_panel();
    opened(&p).await;
    let rows = frame(&p, 120, 28);
    let text = rows.iter().map(|l| plain(l)).collect::<Vec<_>>().join("\n");
    for pattern in [
        "Resets — banked.*Claude",
        r"at a limit: week \+ Fable week · week resets Sat 14 Nov 21:00",
        "upstream cooldown until 13:00",
        "fleet hold until 14:00",
        r"Weekly reset +1 left  clears 5h \+ week  expires 23 Nov  \(next\)",
        "Fable reset +3 left  clears Fable week  expires 23 Nov",
        "Session reset +1 left  clears 5h  expires 23 Nov · reset is paused",
        "↑↓ move.*Enter spend.*r re-read.*Esc close",
    ] {
        assert!(found(&text, pattern), "{pattern}\n{text}");
    }
    let label = rows.iter().find(|r| plain(r).contains("Full reset")).unwrap();
    assert!(label.contains("\x1b[2mFull reset"), "{label:?}");
    assert!(!found(&text, "Spent weekly gift|Spent Fable gift|no resets left"));
    assert!(!found(&text, "Launch gift|does not clear seven_day|a reset recently landed"));
    assert!(!found(&text, r"\d{4}-\d{2}-\d{2}T"));
    for kind in ["Weekly reset", "Fable reset", "Session reset"] {
        assert!(rows.iter().any(|r| r.contains(&format!("\x1b[1m{kind}\x1b[0m"))), "{kind} is bold");
    }
    for width in [40, 60, 80, 120] {
        for row in frame(&p, width, 28) {
            assert_eq!(display_width(&row), width);
        }
        for row in panel_lines(&p, width) {
            assert!(display_width(&row) < width, "{width}: {row:?}");
        }
    }
}

// js: tui-resets.test.js:176
#[tokio::test(flavor = "local")]
async fn details_show_only_for_the_selected_grant() {
    let _env = london();
    let read = reading(|| {
        let mut read = ResetDetails {
            at_limit: Some(false),
            exhausted: Vec::new(),
            cooldown_until: None,
            fleet_hold_until: None,
            ..details()
        };
        read.grants[1].label = Some("One full limit reset (November 2026)".into());
        read.grants[1].clears = vec!["seven_day".into(), "seven_day_overage_included".into()];
        read.grants[1].warnings = vec!["no weekly limit is exhausted".into()];
        Ok(read)
    });
    let p = panel(read, default_redeem());
    opened(&p).await;
    let lines: Vec<String> = panel_lines(&p, 120).iter().map(|l| plain(l)).collect();
    assert_eq!(
        lines,
        [
            "",
            " Resets — banked · Claude",
            "",
            "   not at a limit · week resets Sat 14 Nov 21:00",
            "",
            " ▸ Weekly reset   1 left  clears week + Fable week  expires 23 Nov  (next)",
            "   One full limit reset (November 2026)",
            "   no weekly limit is exhausted",
            "   Fable reset    3 left  clears Fable week  expires 23 Nov",
            "   Session reset  1 left  clears 5h  expires 23 Nov · reset is paused",
        ]
    );
    let yellow = |needle: &str| {
        panel_lines(&p, 120).into_iter().find(|r| plain(r).contains(needle)).unwrap().contains("\x1b[33m")
    };
    assert!(yellow("no weekly limit is exhausted"));
    p.key("down");
    let selected = panel_text(&p, 120);
    assert!(selected.contains("▸ Fable reset"));
    assert!(found(&selected, r"Launch gift\n.*does not clear seven_day · a reset recently landed"));
    assert!(!found(&selected, "One full limit reset|no weekly limit is exhausted"));
    assert!(yellow("does not clear"));
}

fn recording() -> (Redeem, Rc<RefCell<Vec<String>>>) {
    let calls: Rc<RefCell<Vec<String>>> = Rc::default();
    let record = calls.clone();
    let redeem = spending(move |id| {
        record.borrow_mut().push(id.into());
        Ok(verdict(false, false, "test spend"))
    });
    (redeem, calls)
}

// js: tui-resets.test.js:205
#[tokio::test(flavor = "local")]
async fn enter_after_down_spends_the_second_held_id() {
    let _env = london();
    let (redeem, calls) = recording();
    let p = panel(default_read(), redeem);
    opened(&p).await;
    assert_eq!(grant_ids(&p), ["weekly-1", "fable-1", "session-1"]);
    p.key("down");
    assert!(panel_text(&p, 120).contains("▸ Fable reset"));
    p.key("enter");
    assert!(footer(&p).contains("Spend 1 fable reset"));
    p.key("y");
    settle().await;
    assert_eq!(*calls.borrow(), ["fable-1"]);
}

// js: tui-resets.test.js:223
#[tokio::test(flavor = "local")]
async fn a_blocked_grant_cannot_reach_confirmation() {
    let _env = london();
    let (redeem, calls) = recording();
    let p = panel(default_read(), redeem);
    opened(&p).await;
    p.keys(&["down", "j"]);
    assert_eq!(state(&p, |panel| panel.idx), 2);
    let row = panel_lines(&p, 120).into_iter().find(|r| plain(r).contains("▸ Session reset")).unwrap();
    assert!(row.contains("\x1b[2m\x1b[1mSession reset"), "{row:?}");
    assert!(found(&row, "\x1b\\[2m[^\x1b]+ · reset is paused"), "{row:?}");
    p.key("enter");
    assert!(!state(&p, |panel| panel.confirming));
    p.key("y");
    assert!(calls.borrow().is_empty());
    p.keys(&["up", "k"]);
    assert_eq!(state(&p, |panel| panel.idx), 0);
}

// js: tui-resets.test.js:243
#[tokio::test(flavor = "local")]
async fn expiry_dates_use_the_local_year_and_count_down_within_a_day() {
    let _env = london();
    let now: Rc<Cell<f64>> = Rc::new(Cell::new(start()));
    let read = reading(|| {
        let mut read = details();
        read.grants[4].ends_at = Some(start() + 5.0 * HOUR);
        read.grants[5].ends_at = Some(at("2027-03-08T12:00:00Z"));
        Ok(read)
    });
    let time = now.clone();
    let actions = Rc::new(Actions { read, redeem: default_redeem() });
    let p = over(pool(), actions, Some(Rc::new(move || time.get())));
    opened(&p).await;
    let shown = text(&p);
    assert!(found(&shown, r"Weekly reset[^\n]*expires 23 Nov  \(next\)"));
    assert!(found(&shown, r"Fable reset[^\n]*expires in 5h"), "{shown}");
    assert!(found(&shown, r"Session reset[^\n]*expires 8 Mar 2027"));
    assert!(!found(&shown, r"expires 23 Nov 2026|\d{4}-\d{2}-\d{2}T"));
    now.set(now.get() + HOUR);
    assert!(found(&panel_text(&p, 120), r"Fable reset[^\n]*expires in 4h"));
}

// js: tui-resets.test.js:260
#[tokio::test(flavor = "local")]
async fn local_dates_include_the_day_only_when_needed() {
    let _clock = crate::clock::freeze(start());
    let _zone = crate::env::scoped(&[("TZ", Some("America/New_York"))]);
    let now = at("2026-07-01T23:00:00Z");
    let read = reading(|| {
        let mut read = ResetDetails {
            cooldown_until: Some(at("2026-07-02T01:45:00Z")),
            fleet_hold_until: Some(at("2026-07-02T14:45:00Z")),
            weekly_resets_at: Some(at("2026-07-03T01:00:00Z")),
            ..details()
        };
        read.grants[1].ends_at = Some(at("2026-07-12T01:00:00Z"));
        Ok(read)
    });
    let actions = Rc::new(Actions { read, redeem: default_redeem() });
    let p = over(pool(), actions, Some(Rc::new(move || now)));
    opened(&p).await;
    let shown = text(&p);
    for pattern in [
        "week resets Thu 2 Jul 21:00",
        "upstream cooldown until 21:45",
        "fleet hold until Thu 2 Jul 10:45",
        r"Weekly reset[^\n]*expires 11 Jul",
    ] {
        assert!(found(&shown, pattern), "{pattern}\n{shown}");
    }
    assert!(!found(&shown, r"\d{4}-\d{2}-\d{2}T"));
}

// js: tui-resets.test.js:281
#[tokio::test(flavor = "local")]
async fn a_spent_only_read_is_empty_and_cannot_spend() {
    let _env = london();
    let read = reading(|| {
        let mut read = details();
        read.grants.retain(|g| g.resets_left < 1.0);
        Ok(read)
    });
    let (redeem, calls) = recording();
    let p = panel(read, redeem);
    opened(&p).await;
    assert!(text(&p).contains("no banked resets"));
    assert!(grant_ids(&p).is_empty());
    p.keys(&["down", "enter", "y"]);
    assert_eq!(state(&p, |panel| (panel.idx, panel.confirming)), (0, false));
    assert!(calls.borrow().is_empty());
}

// js: tui-resets.test.js:298
#[tokio::test(flavor = "local")]
async fn re_reading_clamps_the_cursor_to_the_remaining_grants() {
    let _env = london();
    let fewer: Rc<Cell<bool>> = Rc::default();
    let shrink = fewer.clone();
    let read = reading(move || {
        let mut read = details();
        if shrink.get() {
            read.grants[4].resets_left = 0.0;
            read.grants[5].resets_left = 0.0;
        }
        Ok(read)
    });
    let p = panel(read, default_redeem());
    opened(&p).await;
    p.keys(&["down", "down"]);
    assert_eq!(state(&p, |panel| panel.idx), 2);
    fewer.set(true);
    p.key("r");
    settle().await;
    assert_eq!(state(&p, |panel| panel.idx), 0);
    assert!(panel_text(&p, 120).contains("▸ Weekly reset"));
    p.key("enter");
    assert!(footer(&p).contains("Spend 1 weekly reset"));
}

// js: tui-resets.test.js:317
#[tokio::test(flavor = "local")]
async fn labels_and_warnings_stay_on_single_truncated_lines() {
    let _env = london();
    let read = reading(|| {
        let mut read = details();
        read.grants[1].label = Some("Long upstream title ".repeat(15));
        read.grants[1].warnings = vec!["First warning ".repeat(15), "Second warning".into()];
        Ok(read)
    });
    let p = panel(read, default_redeem());
    opened(&p).await;
    for width in [40, 60, 80] {
        let lines = panel_lines(&p, width);
        let count = |needle: &str| lines.iter().filter(|l| plain(l).contains(needle)).count();
        assert_eq!(count("Long upstream title"), 1);
        assert_eq!(count("First warning"), 1);
        assert!(lines.iter().all(|l| display_width(l) < width));
    }
}

/// A spend that answers when the test says so.
type Deferred = Rc<RefCell<Vec<oneshot::Sender<Result<ManualRedeemResult>>>>>;

/// `(account, grant)` of every spend asked.
type Spends = Rc<RefCell<Vec<(String, String)>>>;

fn deferred_spend() -> (Redeem, Deferred, Spends) {
    let pending: Deferred = Rc::default();
    let calls: Spends = Rc::default();
    let (waiting, record) = (pending.clone(), calls.clone());
    let redeem: Redeem = Rc::new(move |account, grant| {
        record.borrow_mut().push((account.name(), grant.into()));
        let (sender, answer) = oneshot::channel();
        waiting.borrow_mut().push(sender);
        async move { answer.await.unwrap() }.boxed_local()
    });
    (redeem, pending, calls)
}

fn counting_read(reads: Rc<Cell<usize>>) -> Read {
    reading(move || {
        reads.set(reads.get() + 1);
        Ok(details())
    })
}

fn settle_spend(pending: &Deferred, result: ManualRedeemResult) {
    let sender = pending.borrow_mut().pop().unwrap();
    let _ = sender.send(Ok(result));
}

// js: tui-resets.test.js:333
#[tokio::test(flavor = "local")]
async fn confirmation_shows_warnings_and_y_spends_only_once() {
    let _env = london();
    let reads: Rc<Cell<usize>> = Rc::default();
    let (redeem, pending, calls) = deferred_spend();
    let message = "Manually redeemed a claude reset on \"banked\" (success)";
    let p = panel(counting_read(reads.clone()), redeem);
    opened(&p).await;
    p.keys(&["j", "enter"]);
    assert!(state(&p, |panel| panel.confirming));
    let raw = frame(&p, 120, 28).pop().unwrap();
    assert!(found(
        &plain(&raw),
        r#"Spend 1 fable reset on "banked"\? y/N.*does not clear seven_day.*a reset recently landed"#
    ));
    assert!(raw.contains("\x1b[1m") && raw.contains("\x1b[33m"));
    p.keys(&["y", "enter", "y", "Y"]);
    assert!(state(&p, |panel| panel.busy));
    assert!(footer(&p).contains("spending"));
    assert_eq!(*calls.borrow(), [("banked".to_string(), "fable-1".to_string())]);
    settle_spend(&pending, verdict(true, false, message));
    settle().await;
    assert_eq!(p.log(), [message]);
    assert_eq!(reads.get(), 1, "a claude spend is shown off the post-claim cache");
    assert!(!state(&p, |panel| panel.busy));
    assert!(panel_text(&p, 160).contains(message));
}

// js: tui-resets.test.js:366
#[tokio::test(flavor = "local")]
async fn any_key_but_y_cancels_confirmation() {
    let _env = london();
    let (redeem, calls) = recording();
    let p = panel(default_read(), redeem);
    opened(&p).await;
    for key in ["n", "enter", "j", "r", "esc", "q", "x"] {
        p.key("enter");
        assert!(state(&p, |panel| panel.confirming), "{key}");
        p.key(key);
        assert!(!state(&p, |panel| panel.confirming), "{key}");
        assert_eq!(mode(&p), Mode::Resets);
    }
    assert!(calls.borrow().is_empty());
}

// js: tui-resets.test.js:381
#[tokio::test(flavor = "local")]
async fn a_refusal_stays_visible_and_an_uncertain_result_re_reads() {
    let _env = london();
    for uncertain in [false, true] {
        let reads: Rc<Cell<usize>> = Rc::default();
        let message = if uncertain {
            "Manual reset on \"banked\": verdict unread"
        } else {
            "Manual reset on \"banked\": upstream declined"
        };
        let p = panel(counting_read(reads.clone()), spending(move |_| Ok(verdict(false, uncertain, message))));
        opened(&p).await;
        p.keys(&["enter", "Y"]);
        settle().await;
        assert_eq!(mode(&p), Mode::Resets);
        assert_eq!(p.log(), [message]);
        assert_eq!(reads.get(), if uncertain { 2 } else { 1 });
        if !uncertain {
            assert!(text(&p).contains("upstream declined"));
        }
    }
}

// js: tui-resets.test.js:398
#[tokio::test(flavor = "local")]
async fn a_failed_spend_is_logged_and_leaves_the_panel_usable() {
    let _env = london();
    let p = panel(default_read(), spending(|_| Err(Error::new("network down"))));
    opened(&p).await;
    p.keys(&["enter", "y"]);
    settle().await;
    assert!(!state(&p, |panel| panel.busy));
    assert!(found(&p.log()[0], "(?i)failed.*banked.*network down"));
    assert!(text(&p).contains("network down"));
    p.key("enter");
    assert!(state(&p, |panel| panel.confirming));
}

type PendingReads = Rc<RefCell<Vec<Option<oneshot::Sender<Result<ResetDetails>>>>>>;

fn deferred_read() -> (Read, PendingReads) {
    let pending: PendingReads = Rc::default();
    let waiting = pending.clone();
    let read: Read = Rc::new(move |_| {
        let (sender, answer) = oneshot::channel();
        waiting.borrow_mut().push(Some(sender));
        async move { answer.await.unwrap().map(Some) }.boxed_local()
    });
    (read, pending)
}

fn answer(pending: &PendingReads, at: usize, result: Result<ResetDetails>) {
    let sender = pending.borrow_mut()[at].take().unwrap();
    let _ = sender.send(result);
}

// js: tui-resets.test.js:412
#[tokio::test(flavor = "local")]
async fn re_read_and_close_invalidate_old_reads() {
    let _env = london();
    let (read, pending) = deferred_read();
    let p = panel(read, default_redeem());
    open(&p);
    let first = state(&p, |panel| panel.serial);
    p.keys(&["r", "r"]);
    assert_eq!(pending.borrow().len(), 1);
    answer(&pending, 0, Ok(ResetDetails { at_limit: Some(false), ..details() }));
    settle().await;
    assert_eq!(state(&p, |panel| panel.details.as_ref().unwrap().at_limit), Some(false));
    assert!(text(&p).contains("not at a limit"));
    p.key("r");
    assert_eq!(pending.borrow().len(), 2);
    p.key("esc");
    assert_eq!(mode(&p), Mode::Normal);
    assert!(p.ui.borrow().resets_panel.is_none());
    open(&p);
    answer(&pending, 2, Ok(ResetDetails { grants: Vec::new(), ..details() }));
    settle().await;
    answer(&pending, 1, Err(Error::new("late failure")));
    settle().await;
    assert_ne!(state(&p, |panel| panel.serial), first);
    assert!(state(&p, |panel| panel.error.is_none()));
    assert!(text(&p).contains("no banked resets"));
    p.key("q");
    assert_eq!(mode(&p), Mode::Normal);
}

// js: tui-resets.test.js:446
#[tokio::test(flavor = "local")]
async fn closing_during_a_spend_does_not_reopen_the_panel() {
    let _env = london();
    let reads: Rc<Cell<usize>> = Rc::default();
    let (redeem, pending, _) = deferred_spend();
    let p = panel(counting_read(reads.clone()), redeem);
    opened(&p).await;
    p.keys(&["enter", "y", "esc"]);
    settle_spend(&pending, verdict(true, false, "Reset spent on \"banked\""));
    settle().await;
    assert_eq!(mode(&p), Mode::Normal);
    assert!(p.ui.borrow().resets_panel.is_none());
    assert_eq!(reads.get(), 1);
    assert_eq!(p.log(), ["Reset spent on \"banked\""]);
}

// js: tui-resets.test.js:463
#[tokio::test(flavor = "local")]
async fn read_errors_and_empty_grants_are_visible_without_a_spend() {
    let _env = london();
    let reads: [Read; 3] = [
        reading(|| Ok(ResetDetails { error: Some("upstream unavailable".into()), grants: Vec::new(), ..details() })),
        reading(|| Err(Error::new("upstream unavailable"))),
        reading(|| {
            Ok(ResetDetails { ineligible_reason: Some("plan excluded".into()), grants: Vec::new(), ..details() })
        }),
    ];
    for read in reads {
        let p = panel(read, default_redeem());
        opened(&p).await;
        assert!(found(&text(&p), "upstream unavailable|ineligible: plan excluded"));
        p.key("enter");
        assert!(!state(&p, |panel| panel.confirming));
    }
}

// js: tui-resets.test.js:478
#[tokio::test(flavor = "local")]
async fn a_read_resolved_after_close_updates_nothing() {
    let _env = london();
    let (read, pending) = deferred_read();
    let p = panel(read, default_redeem());
    open(&p);
    p.key("esc");
    answer(&pending, 0, Ok(details()));
    settle().await;
    assert_eq!(mode(&p), Mode::Normal);
    assert!(p.ui.borrow().resets_panel.is_none());
}

// js: tui-resets.test.js:491
#[tokio::test(flavor = "local")]
async fn a_narrow_confirmation_keeps_y_n_with_a_long_wide_name() {
    let _env = london();
    let p = plain_panel();
    p.am.account(1).unwrap().update(|a| a.name = "銀行".repeat(30));
    opened(&p).await;
    p.key("enter");
    let raw = frame(&p, 40, 28).pop().unwrap();
    assert!(found(&plain(&raw), r#"Spend 1 weekly reset on ".*"\? y/N"#), "{raw:?}");
    assert!(found(&raw, "\x1b\\[33m\x1b\\[1m[^\x1b]+y/N"), "{raw:?}");
    assert_eq!(display_width(&raw), 40);
}

// js: tui-resets.test.js:503
#[tokio::test(flavor = "local")]
async fn a_codex_credit_with_no_total_or_expiry_is_selectable_on_a_short_screen() {
    let _env = london();
    let read = reading(|| {
        let credit = Grant {
            resets_total: None,
            clears: Vec::new(),
            ends_at: None,
            next: false,
            ..grant("codex-1", "codex", "Plan credit", 1.0)
        };
        Ok(ResetDetails {
            provider: "codex",
            at_limit: Some(false),
            exhausted: Vec::new(),
            cooldown_until: None,
            fleet_hold_until: None,
            weekly_resets_at: None,
            grants: vec![credit],
            ..details()
        })
    });
    let p = panel(read, default_redeem());
    opened(&p).await;
    let full = text(&p);
    assert!(found(&full, "Codex reset credit +1 left  clears -"), "{full}");
    assert!(found(&full, r"\n +Plan credit"));
    assert!(frame(&p, 120, 28).iter().any(|r| r.contains("\x1b[1mCodex reset credit\x1b[0m")));
    p.key("enter");
    let rows: Vec<String> = frame(&p, 80, 8).iter().map(|l| plain(l)).collect();
    assert!(rows.iter().any(|r| r.contains("▸ Codex reset credit")), "{rows:#?}");
    assert!(rows.last().unwrap().contains("Spend 1 codex reset credit on \"banked\"? y/N"));
}

// js: tui-resets.test.js:524
#[tokio::test(flavor = "local")]
async fn r_and_its_hint_are_there_only_locally_with_actions_and_accounts() {
    let _env = london();
    let actions = || Rc::new(Actions { read: default_read(), redeem: default_redeem() });
    let local = screen_with(pool(), base_config(), |o| {
        o.reset_actions = Some(actions());
        o.login_account = Some(Rc::new(|_, _| async { Ok(None) }.boxed_local()));
    });
    assert!(footer(&local).contains(" resets "));
    assert!(found(&plain(frame(&local, 80, 28).last().unwrap()), " resets .*quit"));
    let none = screen(pool());
    let attached = screen_with(pool(), base_config(), |o| {
        o.reset_actions = Some(actions());
        o.remote = true;
    });
    let empty = screen_with(manager(&[]), base_config(), |o| o.reset_actions = Some(actions()));
    for s in [none, attached, empty] {
        s.key("r");
        assert_eq!(mode(&s), Mode::Normal);
        assert!(!footer(&s).contains(" resets "));
    }
}

// ── the real actions and cache ──

/// The sample's stand-in for the manager.
struct One {
    account: AccountRef,
    cleared: Rc<RefCell<Vec<&'static str>>>,
}

impl RedeemPool for One {
    fn accounts(&self) -> Vec<AccountRef> {
        vec![self.account.clone()]
    }

    fn ensure_token_fresh(self: Rc<Self>, _: i64) -> LocalBoxFuture<'static, Result<()>> {
        async { Ok(()) }.boxed_local()
    }

    fn unavailable_reason(&self, _: &AccountRef, _: Option<&str>) -> Option<&'static str> {
        None
    }

    fn weekly_bucket_for(&self, _: Option<&str>) -> String {
        "unified7d".into()
    }

    fn threshold_for(&self, _: &str, _: &AccountRef) -> f64 {
        1.0
    }

    fn weekly_parked_buckets(&self, _: &AccountRef, _: Option<&str>) -> Result<Option<Vec<String>>> {
        Ok(None)
    }

    fn apply_usage_data(&self, _: i64, _: &Usage) -> Result<()> {
        Ok(())
    }

    fn apply_codex_usage_data(&self, _: i64, _: &CodexUsage) -> Result<()> {
        Ok(())
    }

    fn clear_rate_limited(&self, _: i64) {
        self.cleared.borrow_mut().push("hold");
    }

    fn clear_upstream_rejected(&self, _: i64) {
        self.cleared.borrow_mut().push("rejected");
    }
}

struct Cached {
    p: Panel,
    clock: Rc<Cell<f64>>,
    failing: Rc<Cell<bool>>,
    reads: Rc<Cell<usize>>,
    provider: Provider,
    payload: Value,
}

fn failure(at: f64) -> UsageError {
    UsageError { error: "HTTP 429".into(), status: Some(429), retry_at: Some(at + 90_000.0) }
}

fn org_account(name: &str, codex: bool) -> Rc<AccountManager> {
    let mut entry = oauth(name);
    entry["orgUuid"] = "org".into();
    if codex {
        entry["provider"] = "codex".into();
        entry["accountId"] = "acct".into();
    }
    manager(&[entry])
}

fn cached_panel(codex: bool) -> Cached {
    let am = org_account("cached", codex);
    let account = am.account(0).unwrap();
    let clock = Rc::new(Cell::new(start()));
    let failing: Rc<Cell<bool>> = Rc::default();
    let reads: Rc<Cell<usize>> = Rc::default();
    let block = json!({"eligible": true, "at_limit": true, "exhausted": ["seven_day"], "grants": [
        {"id": "cached-grant", "label": "Cached grant", "resets_left": 1, "usable_now": true,
            "clears": ["seven_day"]}]});
    let credit = ResetCredit {
        id: "cached-grant".into(),
        status: Some("available".into()),
        supported_by_plan: true,
        expires_at: None,
        title: Some("Cached grant".into()),
    };
    let payload = if codex {
        json!({"credits": [credit.to_json()]})
    } else {
        json!({"reset": parse_reset_status(&block).unwrap().to_json()})
    };
    let time = clock.clone();
    let now: Rc<dyn Fn() -> f64> = Rc::new(move || time.get());
    let pool = Rc::new(One { account: account.clone(), cleared: Rc::default() });
    let (fail, count, time) = (failing.clone(), reads.clone(), clock.clone());
    let claude = ClaudeResetRedeemer::new(
        pool.clone(),
        ClaudeRedeemerOptions {
            status_fn: Some(Rc::new(move |_, _| {
                count.set(count.get() + 1);
                let result = if fail.get() {
                    Err(failure(time.get()))
                } else {
                    Ok(StatusRead { reset: parse_reset_status(&block), usage: None })
                };
                async move { result }.boxed_local()
            })),
            now: Some(now.clone()),
            ..ClaudeRedeemerOptions::default()
        },
    );
    let (fail, count, time) = (failing.clone(), reads.clone(), clock.clone());
    let codex_redeemer = ResetCreditRedeemer::new(
        pool.clone(),
        CodexRedeemerOptions {
            details_fn: Some(Rc::new(move |_, _| {
                count.set(count.get() + 1);
                let result = if fail.get() {
                    Err(failure(time.get()))
                } else {
                    Ok(CreditDetails { credits: vec![credit.clone()], available_count: 1.0 })
                };
                async move { result }.boxed_local()
            })),
            now: Some(now.clone()),
            ..CodexRedeemerOptions::default()
        },
    );
    let actions = create_reset_actions(pool, claude, codex_redeemer, Some(now.clone()));
    let p = over(am, Rc::new(actions), Some(now));
    let provider = if codex { Provider::Codex } else { Provider::Anthropic };
    Cached { p, clock, failing, reads, provider, payload }
}

impl Cached {
    fn account(&self) -> AccountRef {
        self.p.am.account(0).unwrap()
    }

    fn seed(&self, seen_at: f64) {
        remember_reset_reading(&self.account(), self.provider, &self.payload, seen_at);
    }

    async fn open(&self) {
        self.p.open_resets(0);
        settle().await;
    }

    async fn press(&self, key: &str) {
        self.p.key(key);
        settle().await;
    }

    fn advance(&self, ms: f64) {
        self.clock.set(self.clock.get() + ms);
    }

    fn text(&self) -> String {
        panel_text(&self.p, 160)
    }
}

// js: tui-resets.test.js:564
#[tokio::test(flavor = "local")]
async fn both_providers_open_from_a_cache_up_to_five_minutes_old() {
    let _env = london();
    for codex in [false, true] {
        for age in [60_000.0, 300_000.0, 300_001.0] {
            let h = cached_panel(codex);
            h.seed(start() - age);
            h.open().await;
            assert_eq!(h.reads.get(), usize::from(age > 300_000.0), "{codex} {age}");
            assert!(h.text().contains("Cached grant") && h.text().contains("as of"), "{}", h.text());
            if age == 60_000.0 {
                assert!(h.text().contains("as of 1m ago"));
            }
        }
    }
}

// js: tui-resets.test.js:579
#[tokio::test(flavor = "local")]
async fn r_uses_the_two_minute_floor_then_reads() {
    let _env = london();
    for codex in [false, true] {
        let h = cached_panel(codex);
        h.seed(start() - 40_000.0);
        h.open().await;
        h.press("r").await;
        assert_eq!(h.reads.get(), 0);
        assert!(h.text().contains("read 40s ago — wait 80s"), "{}", h.text());
        h.advance(80_000.0);
        h.press("r").await;
        assert_eq!(h.reads.get(), 1);
        assert!(!h.text().contains("wait"));
    }
}

// js: tui-resets.test.js:597
#[tokio::test(flavor = "local")]
async fn a_429_keeps_cached_grants_and_r_cannot_hammer() {
    let _env = london();
    for codex in [false, true] {
        let h = cached_panel(codex);
        h.seed(start() - 240_000.0);
        h.failing.set(true);
        h.open().await;
        h.press("r").await;
        assert_eq!(h.reads.get(), 1, "{codex}");
        let shown = h.text();
        assert!(shown.contains("stale · as of 4m ago · HTTP 429"), "{shown}");
        assert!(shown.contains("retry in 90s") && shown.contains("Cached grant"), "{shown}");
        h.press("r").await;
        assert_eq!(h.reads.get(), 1);
        assert!(h.text().contains("read 0s ago — wait 120s"), "{}", h.text());
        h.p.close_resets();
        h.open().await;
        assert_eq!(h.reads.get(), 1);
    }
}

// js: tui-resets.test.js:621
#[tokio::test(flavor = "local")]
async fn a_429_without_a_cache_shows_the_error() {
    let _env = london();
    for codex in [false, true] {
        let h = cached_panel(codex);
        h.failing.set(true);
        h.open().await;
        let shown = h.text();
        assert!(shown.contains("HTTP 429") && shown.contains("retry in 90s"), "{shown}");
        assert!(!found(&shown, "limit state unknown|Cached grant|stale|as of"), "{shown}");
        h.press("r").await;
        assert_eq!(h.reads.get(), 1);
        assert!(h.text().contains("wait 120s"));
    }
}

// js: tui-resets.test.js:637
#[tokio::test(flavor = "local")]
async fn a_long_retry_delay_prevents_an_early_reread() {
    let _env = london();
    let h = cached_panel(false);
    h.seed(start() - 360_000.0);
    let limited = json!({"error": "HTTP 429", "status": 429, "retryAt": start() + 180_000.0});
    remember_reset_reading(&h.account(), Provider::Anthropic, &limited, start());
    h.advance(120_000.0);
    h.open().await;
    h.press("r").await;
    assert_eq!(h.reads.get(), 0);
    assert!(h.text().contains("wait 60s"), "{}", h.text());
}

fn status_with(left: u32) -> Value {
    let exhausted: &[&str] = if left > 0 { &["seven_day_overage_included"] } else { &[] };
    json!({"eligible": true, "at_limit": left > 0, "exhausted": exhausted, "grants": [
        {"id": "fable", "resets_left": left, "usable_now": true, "clears": ["seven_day_overage_included"]}]})
}

// js: tui-resets.test.js:650
#[tokio::test(flavor = "local")]
async fn a_claim_shows_the_post_claim_cache_and_keeps_its_verdict() {
    let _env = london();
    for fail_reapply in [false, true] {
        let clock = Rc::new(Cell::new(start()));
        let (reads, claims): (Rc<Cell<usize>>, Rc<Cell<usize>>) = (Rc::default(), Rc::default());
        let cleared: Rc<RefCell<Vec<&'static str>>> = Rc::default();
        let am = org_account("banked", false);
        let account = am.account(0).unwrap();
        let time = clock.clone();
        let now: Rc<dyn Fn() -> f64> = Rc::new(move || time.get());
        let pool = Rc::new(One { account: account.clone(), cleared: cleared.clone() });
        let (count, claimed, time, seen) = (reads.clone(), claims.clone(), clock.clone(), cleared.clone());
        let claim_count = claims.clone();
        let claude = ClaudeResetRedeemer::new(
            pool.clone(),
            ClaudeRedeemerOptions {
                now: Some(now.clone()),
                log: Some(Rc::new(|_| {})),
                status_fn: Some(Rc::new(move |_, _| {
                    count.set(count.get() + 1);
                    let spent = claimed.get() > 0;
                    if spent {
                        assert_eq!(*seen.borrow(), ["hold", "rejected"]);
                    }
                    let result = if spent && fail_reapply {
                        Err(failure(time.get()))
                    } else {
                        let left = u32::from(!spent);
                        Ok(StatusRead { reset: parse_reset_status(&status_with(left)), usage: None })
                    };
                    async move { result }.boxed_local()
                })),
                claim_fn: Some(Rc::new(move |_, grant, _, _| {
                    claim_count.set(claim_count.get() + 1);
                    assert_eq!(grant, "fable");
                    let verdict = ClaimVerdict {
                        result: Some("reset".into()),
                        resets_left: Some(0),
                        cleared: vec!["seven_day_overage_included".into()],
                        ..ClaimVerdict::default()
                    };
                    async move { Ok(verdict) }.boxed_local()
                })),
                ..ClaudeRedeemerOptions::default()
            },
        );
        let codex = ResetCreditRedeemer::new(pool.clone(), CodexRedeemerOptions::default());
        let actions = create_reset_actions(pool, claude, codex, Some(now.clone()));
        let seed = json!({"reset": parse_reset_status(&status_with(1)).unwrap().to_json()});
        remember_reset_reading(&account, Provider::Anthropic, &seed, start() - 180_000.0);
        let p = over(am, Rc::new(actions), Some(now));
        p.open_resets(0);
        settle().await;
        p.keys(&["enter", "y"]);
        settle().await;
        assert_eq!(claims.get(), 1);
        assert_eq!(reads.get(), 2, "only the validation and the post-claim read");
        assert_eq!(state(&p, |panel| panel.error.clone()), None);
        assert_eq!(state(&p, |panel| panel.details.as_ref().unwrap().stale), fail_reapply);
        assert_eq!(grant_ids(&p).len(), usize::from(fail_reapply));
        let shown = panel_text(&p, 160);
        assert!(found(&shown, r"Manually redeemed.*\(reset\).*0 left.*cleared Fable week"), "{shown}");
        assert!(found(&panel_lines(&p, 160).join("\n"), "\x1b\\[32m.*Manually redeemed"));
        p.key("r");
        settle().await;
        assert_eq!(reads.get(), 2);
        assert!(panel_text(&p, 160).contains("wait 120s"));
        clock.set(clock.get() + 120_000.0);
        p.key("r");
        settle().await;
        assert_eq!(reads.get(), 3);
    }
}

// js: tui-resets.test.js:706
#[tokio::test(flavor = "local")]
async fn a_codex_spend_still_refreshes_its_rows() {
    let _env = london();
    let reads: Rc<Cell<usize>> = Rc::default();
    let count = reads.clone();
    let read = reading(move || {
        count.set(count.get() + 1);
        let mut read = ResetDetails { provider: "codex", ..details() };
        if count.get() > 1 {
            read.grants.clear();
        }
        Ok(read)
    });
    let p = panel(read, default_redeem());
    opened(&p).await;
    p.keys(&["enter", "y"]);
    settle().await;
    assert_eq!(reads.get(), 2);
    assert!(grant_ids(&p).is_empty());
}
