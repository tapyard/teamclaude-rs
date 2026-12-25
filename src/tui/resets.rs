//! The panel of an account's banked resets (`src/tui.js`, 875–898, 2134–2247, 3107–3165).

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;

use super::columns::{reset_expiry, reset_kind_label, reset_limit_label, reset_local_time, wrap_words};
use super::text::{bold, cyan, dim, green, red, truncate, yellow};
use super::{Mode, Tui, turn};
use crate::account_manager::AccountRef;
use crate::error::Result;
use crate::js;
use crate::provider::{Provider, provider_of};
use crate::reset_actions::{ManualRedeemResult, ResetActions, ResetDetails};
use crate::reset_readings::RESET_OPEN_TTL_MS;
use crate::safe_text::{safe_line, sanitize_text};

/// What the panel asks of the reset actions.
pub trait PanelResets {
    /// The last reading, if one is held.
    fn cached(&self, account: &AccountRef) -> Option<ResetDetails>;
    /// `(read_at, until)`: when it was last read, and until when it is not to be read again.
    fn read_window(&self, account: &AccountRef) -> Option<(Option<f64>, f64)>;
    fn read(&self, account: &AccountRef) -> LocalBoxFuture<'static, Result<Option<ResetDetails>>>;
    fn redeem(&self, account: &AccountRef, grant: &str) -> LocalBoxFuture<'static, Result<ManualRedeemResult>>;
}

impl PanelResets for Rc<ResetActions> {
    fn cached(&self, account: &AccountRef) -> Option<ResetDetails> {
        ResetActions::cached(self, account)
    }

    fn read_window(&self, account: &AccountRef) -> Option<(Option<f64>, f64)> {
        let window = ResetActions::read_window(self, account);
        Some((window.read_at, window.until))
    }

    fn read(&self, account: &AccountRef) -> LocalBoxFuture<'static, Result<Option<ResetDetails>>> {
        let pending = ResetActions::read(self, account);
        Box::pin(async move { Ok(Some(pending.await)) })
    }

    fn redeem(&self, account: &AccountRef, grant: &str) -> LocalBoxFuture<'static, Result<ManualRedeemResult>> {
        let pending = ResetActions::redeem(self, account, grant, false);
        Box::pin(async move { Ok(pending.await) })
    }
}

pub struct ResetsPanel {
    pub account: AccountRef,
    pub loading: bool,
    pub details: Option<ResetDetails>,
    /// A read failure or a declined spend.
    pub error: Option<String>,
    /// The claim verdict, apart from the errors of reading quota.
    pub notice: Option<String>,
    /// The cursor among the held grants.
    pub idx: usize,
    pub confirming: bool,
    pub busy: bool,
    pub seq: u64,
    /// Tells this panel from the next one.
    pub serial: u64,
}

/// How a read is asked for.
#[derive(Clone, Copy, Default)]
struct ReadOptions {
    open: bool,
    after_spend: bool,
    cached_only: bool,
}

fn kind_label(kind: &str) -> &str {
    reset_kind_label(kind).unwrap_or(kind)
}

fn limit_label(limit: &str) -> &str {
    reset_limit_label(limit).unwrap_or(limit)
}

impl Tui {
    fn panel_of<T>(&self, serial: u64, f: impl FnOnce(&mut super::resets::ResetsPanel) -> T) -> Option<T> {
        self.ui.borrow_mut().resets_panel.as_mut().filter(|p| p.serial == serial).map(f)
    }

    pub(crate) fn open_resets(self: &Rc<Self>, idx: i64) {
        if self.o.remote || self.o.reset_actions.is_none() {
            return;
        }
        let Some(account) = self.am.live().and_then(|am| am.account(idx)) else {
            return self.add_log("That account is no longer listed");
        };
        let (kind, provider, upstream) = account.with(|a| (a.kind.clone(), provider_of(a), a.upstream.clone()));
        if kind != "oauth" || (provider != Provider::Codex && upstream.is_some_and(|u| !u.is_empty())) {
            let name = safe_line(&account.name(), 64);
            return self.add_log(&format!("\"{name}\" is not an OAuth Claude or Codex account"));
        }
        let serial = {
            let mut ui = self.ui.borrow_mut();
            ui.resets_seq += 1;
            let serial = ui.resets_seq;
            ui.resets_panel = Some(ResetsPanel {
                account,
                loading: true,
                details: None,
                error: None,
                notice: None,
                idx: 0,
                confirming: false,
                busy: false,
                seq: 0,
                serial,
            });
            ui.mode = Mode::Resets;
            serial
        };
        let tui = self.clone();
        self.run(async move { tui.read_resets(serial, ReadOptions { open: true, ..ReadOptions::default() }).await });
    }

    pub(crate) fn close_resets(&self) {
        let mut ui = self.ui.borrow_mut();
        ui.resets_panel = None;
        if ui.mode == Mode::Resets {
            ui.mode = Mode::Normal;
        }
    }

    async fn read_resets(self: Rc<Self>, serial: u64, o: ReadOptions) {
        let Some(actions) = self.o.reset_actions.clone() else { return };
        let started = self.panel_of(serial, |panel| {
            if panel.busy {
                return None;
            }
            panel.seq += 1;
            panel.loading = true;
            panel.confirming = false;
            panel.error = None;
            if !o.after_spend {
                panel.notice = None;
            }
            Some((panel.seq, panel.account.clone(), panel.details.clone()))
        });
        let Some(Some((seq, account, previous))) = started else { return };
        let cached = actions.cached(&account);
        let now = (self.o.reset_now)();
        let window = actions.read_window(&account);
        let fresh_enough =
            o.open && cached.as_ref().and_then(|c| c.seen_at).is_some_and(|at| now - at <= RESET_OPEN_TTL_MS);
        let reuse = !o.after_spend && (fresh_enough || window.is_some_and(|(_, until)| now < until));
        // After a claim the redeemer has read quota already: no other usage request, least of all after a 429.
        let read = if o.cached_only {
            Ok(cached.or(previous))
        } else if reuse && cached.is_some() {
            Ok(cached)
        } else {
            turn(actions.read(&account)).await
        };
        match read {
            Ok(None) => {}
            Ok(Some(mut details)) => {
                let throttled = match window {
                    Some((Some(read_at), until)) if reuse && !o.open => Some(format!(
                        "read {}s ago — wait {}s",
                        js::to_string(((now - read_at) / 1000.0).floor().max(0.0)),
                        js::to_string(((until - now) / 1000.0).ceil())
                    )),
                    _ => None,
                };
                self.panel_of(serial, |panel| {
                    if panel.seq != seq {
                        return;
                    }
                    if throttled.is_some() {
                        panel.error = throttled;
                    }
                    // One list for rendering, movement, confirmation and spending.
                    details.grants.retain(|grant| grant.resets_left >= 1.0);
                    panel.idx = panel.idx.min(details.grants.len().saturating_sub(1));
                    panel.details = Some(details);
                });
            }
            Err(err) => {
                self.panel_of(serial, |panel| {
                    if panel.seq != seq {
                        return;
                    }
                    panel.details = None;
                    panel.error = Some(format!("Reset read failed: {}", safe_line(&err.message, 240)));
                });
            }
        }
        let current = self.panel_of(serial, |panel| {
            let current = panel.seq == seq;
            if current {
                panel.loading = false;
            }
            current
        });
        if current == Some(true) {
            self.render(false);
        }
    }

    pub(crate) fn key_resets(self: &Rc<Self>, k: &str) {
        let state = self.ui.borrow().resets_panel.as_ref().map(|p| (p.serial, p.confirming, p.busy, p.loading));
        let Some((serial, confirming, busy, loading)) = state else { return };
        if confirming {
            if k == "y" || k == "Y" {
                self.spend_reset(serial);
            } else {
                self.panel_of(serial, |p| p.confirming = false);
            }
            return;
        }
        if k == "esc" || k == "q" {
            self.close_resets();
            return;
        }
        // A claim cannot be cancelled: its grant stays put until it settles. And one read at a time, since the read
        // floor only arms once a read has landed.
        if busy || loading {
            return;
        }
        if k == "r" {
            let tui = self.clone();
            self.run(async move { tui.read_resets(serial, ReadOptions::default()).await });
            return;
        }
        self.panel_of(serial, |panel| {
            let grants = panel.details.as_ref().map_or(&[][..], |d| d.grants.as_slice());
            if k == "up" || k == "k" {
                panel.idx = panel.idx.saturating_sub(1);
            } else if k == "down" || k == "j" {
                panel.idx = (panel.idx + 1).min(grants.len().saturating_sub(1));
            } else if k == "enter" && grants.get(panel.idx).is_some_and(|g| blocked(&g.blocked).is_none()) {
                panel.confirming = true;
            }
        });
    }

    pub(crate) fn spend_reset(self: &Rc<Self>, serial: u64) {
        let Some(actions) = self.o.reset_actions.clone() else { return };
        // The confirmation is consumed at once: a repeated `y` cannot make a second irreversible call.
        let taken = self.panel_of(serial, |panel| {
            let grant = panel.details.as_ref().and_then(|d| d.grants.get(panel.idx))?;
            if !panel.confirming || panel.loading || panel.busy || blocked(&grant.blocked).is_some() {
                return None;
            }
            let id = grant.id.clone();
            panel.confirming = false;
            panel.busy = true;
            panel.error = None;
            panel.notice = None;
            Some((panel.account.clone(), id))
        });
        let Some(Some((account, grant))) = taken else { return };
        let redeem = actions.redeem(&account, &grant);
        let tui = self.clone();
        self.run(async move {
            match turn(redeem).await {
                Ok(result) => {
                    tui.add_log(&result.message);
                    let provider = tui.panel_of(serial, |panel| {
                        panel.busy = false;
                        if result.redeemed {
                            let left =
                                result.resets_left.flatten().map_or_else(String::new, |n| format!(" · {n} left"));
                            let cleared =
                                result.cleared.as_ref().filter(|c| !c.is_empty()).map_or_else(String::new, |c| {
                                    let labels: Vec<&str> = c.iter().map(|l| limit_label(l)).collect();
                                    format!(" · cleared {}", labels.join(" + "))
                                });
                            panel.notice = Some(format!("{}{left}{cleared}", result.message));
                        }
                        panel.details.as_ref().map(|d| d.provider)
                    });
                    if let Some(provider) = provider {
                        if result.redeemed || result.uncertain {
                            let cached_only = result.redeemed && provider == Some("claude");
                            let again = ReadOptions { after_spend: true, cached_only, ..ReadOptions::default() };
                            tui.clone().read_resets(serial, again).await;
                        } else {
                            tui.panel_of(serial, |panel| panel.error = Some(result.message.clone()));
                        }
                    }
                }
                Err(err) => {
                    let message = format!(
                        "Manual reset failed on \"{}\": {}",
                        safe_line(&account.name(), 64),
                        safe_line(&err.message, 240)
                    );
                    tui.add_log(&message);
                    tui.panel_of(serial, |panel| panel.error = Some(message));
                }
            }
            if tui.panel_of(serial, |panel| panel.busy = false).is_some() {
                tui.render(false);
            }
        });
    }

    pub(crate) fn resets_lines(&self, panel: Option<&ResetsPanel>, width: usize) -> Vec<String> {
        let Some(panel) = panel else { return Vec::new() };
        let details = panel.details.as_ref();
        let provider = details.map(|d| d.provider).filter(|p| !p.is_empty());
        let codex = provider.map_or_else(|| panel.account.with(provider_of) == Provider::Codex, |p| p == "codex");
        let brand = if codex { "Codex" } else { "Claude" };
        let now = (self.o.reset_now)();
        let age = details.and_then(|d| d.seen_at).map_or_else(String::new, |seen| {
            let seconds = ((now - seen) / 1000.0).floor().max(0.0);
            let age = if seconds < 60.0 {
                format!("{}s", js::to_string(seconds))
            } else {
                format!("{}m", js::to_string((seconds / 60.0).floor()))
            };
            format!(" · as of {age} ago")
        });
        let stale = details.is_some_and(|d| d.stale);
        let failure = details
            .filter(|d| d.stale)
            .and_then(|d| d.error.as_ref())
            .filter(|e| !e.is_empty())
            .map_or_else(String::new, |e| format!(" · {e}"));
        let title = format!(
            " {}{}",
            bold(&format!("Resets — {}", safe_line(&panel.account.name(), 64))),
            dim(&format!(" · {brand}{}{age}{failure}", if stale { " · stale" } else { "" }))
        );
        let mut lines = vec![String::new(), truncate(&title, width.saturating_sub(1)), String::new()];
        let prose = |lines: &mut Vec<String>, text: &str, paint: fn(&str) -> String| {
            for line in wrap_words(&sanitize_text(text), width.saturating_sub(4)) {
                lines.push(format!("   {}", paint(&line)));
            }
        };
        let plain: fn(&str) -> String = str::to_string;
        if panel.loading {
            prose(&mut lines, "Reading reset details...", dim);
            return lines;
        }
        let given = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
        if let Some(notice) = given(&panel.notice) {
            prose(&mut lines, &notice, green);
            lines.push(String::new());
        }
        if let Some(details) = details {
            let retry = details.retry_at.filter(|at| *at > now);
            let retry = retry.map(|at| format!("retry in {}s", js::to_string(((at - now) / 1000.0).ceil())));
            if let Some(error) = given(&details.error)
                && details.seen_at.is_none()
            {
                prose(&mut lines, &error, red);
                if let Some(retry) = &retry {
                    prose(&mut lines, retry, yellow);
                }
                if let Some(error) = given(&panel.error) {
                    prose(&mut lines, &error, yellow);
                }
                return lines;
            }
            if let Some(retry) = &retry {
                prose(&mut lines, retry, yellow);
            }
            let limit = match details.at_limit {
                Some(true) => {
                    let limits: Vec<&str> = details.exhausted.iter().map(|l| limit_label(l)).collect();
                    format!("at a limit: {}", limits.join(" + "))
                }
                Some(false) => "not at a limit".into(),
                None => "limit state unknown".into(),
            };
            let week = details
                .weekly_resets_at
                .map_or_else(String::new, |at| format!(" · week resets {}", reset_local_time(at, now, true)));
            prose(&mut lines, &format!("{limit}{week}"), plain);
            if let Some(until) = details.cooldown_until.filter(|until| *until > now) {
                let line = format!("upstream cooldown until {}", reset_local_time(until, now, false));
                prose(&mut lines, &line, yellow);
            }
            if let Some(until) = details.fleet_hold_until {
                let line = format!("fleet hold until {}", reset_local_time(until, now, false));
                prose(&mut lines, &line, yellow);
            }
            if let Some(reason) = given(&details.ineligible_reason) {
                prose(&mut lines, &format!("ineligible: {reason}"), red);
            }
            if let Some(error) = given(&details.error)
                && !details.stale
            {
                prose(&mut lines, &error, red);
            }
            lines.push(String::new());
            let kind_width = details.grants.iter().map(|g| js::utf16_len(kind_label(g.kind))).max().unwrap_or(0);
            let room = width.saturating_sub(4);
            for (idx, grant) in details.grants.iter().enumerate() {
                let selected = idx == panel.idx;
                let kind = kind_label(grant.kind);
                let clears: Vec<String> = grant.clears.iter().map(|l| sanitize_text(limit_label(l))).collect();
                let clears = clears.join(" + ");
                let clears = if clears.is_empty() { "-".into() } else { clears };
                let expiry = grant.ends_at.map_or_else(String::new, |at| format!("  {}", reset_expiry(at, now)));
                let next = if grant.next { "  (next)" } else { "" };
                let block = blocked(&grant.blocked);
                let tail = block.map_or_else(String::new, |b| format!(" · {}", sanitize_text(b)));
                let rest = format!(
                    "{}  {} left  clears {clears}{expiry}{next}{tail}",
                    " ".repeat(kind_width.saturating_sub(js::utf16_len(kind))),
                    js::to_string(grant.resets_left)
                );
                let text = if block.is_some() { dim(&bold(kind)) + &dim(&rest) } else { bold(kind) + &rest };
                let cursor = if selected { cyan("▸") } else { " ".into() };
                lines.push(truncate(&format!(" {cursor} {text}"), width.saturating_sub(1)));
                if selected {
                    if let Some(label) = given(&grant.label) {
                        lines.push(format!("   {}", dim(&truncate(&sanitize_text(&label), room))));
                    }
                    if !grant.warnings.is_empty() {
                        let warnings = sanitize_text(&grant.warnings.join(" · "));
                        lines.push(format!("   {}", yellow(&truncate(&warnings, room))));
                    }
                }
            }
            if details.grants.is_empty() && given(&details.error).is_none() {
                prose(&mut lines, "no banked resets", dim);
            }
        }
        if let Some(error) = given(&panel.error) {
            prose(&mut lines, &error, yellow);
        }
        lines
    }
}

/// A hard block, when there is one.
fn blocked(reason: &Option<String>) -> Option<&str> {
    reason.as_deref().filter(|r| !r.is_empty())
}
