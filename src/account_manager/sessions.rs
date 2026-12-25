//! Selection for a session (`src/account-manager.js`, 3060–3245, 3489–3780, 3903–4040): stickiness, placement, move
//! advice, `conversationHost`.
//!
//! `session_id` is a pin key throughout: a client's session narrowed to one conversation (`conversation.rs`), since one
//! session fans out over many.

use serde_json::{Value, json};

use super::adaptive::Purpose;
use super::select::Ask;
use super::{AccountManager, AccountRef, DistributionMode, top_priority, widened};
use crate::adaptive_distribution::Scoring;
use crate::band_decision::Pressure;
use crate::clock::now_ms;
use crate::compact_before_switch::SwitchWindow;
use crate::console_log;
use crate::identity::same_org;
use crate::js::to_fixed;
use crate::provider::{DEFAULT_PROVIDER, Provider, can_serve_provider, provider_of};
use crate::safe_text::safe_line;
use crate::session_advice::{AdviceDecision, AdviceSnapshot, Via, decide_advice, normalize_session_advice};
use crate::session_pins::MAX_SESSION_PINS;
use crate::session_tracker::SessionMetadata;

/// Why requests pinned to an account fail instead of being served: a manual pin never fails over, so the advice calls
/// such a pin unavailable ahead of everything else.
const PIN_NOT_SERVED: [&str; 5] = ["throttled", "exhausted", "error", "upstream-rejected", "credits-required"];

/// The account a client session is shown on.
#[derive(Clone, Debug, PartialEq)]
pub struct ShownAccount {
    /// `None` when a manual pin names an account that is gone.
    pub index: Option<i64>,
    pub name: Option<String>,
    pub via: Via,
}

/// The conversation with the largest context: what a move of the session would cost to read again.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionCost {
    pub model: Option<String>,
    pub bucket: String,
    /// `None` when no response is on record.
    pub context: Option<f64>,
}

/// Which account a client session is on (`sessionAccount`).
#[derive(Clone, Debug, PartialEq)]
pub struct SessionAccount {
    pub shown: Option<ShownAccount>,
    pub cost: Option<SessionCost>,
    /// The account its requests were routed to, under a manual pin too.
    pub served: Option<i64>,
}

/// Whether a session should move, and where (`sessionAdvice`).
#[derive(Clone, Debug, PartialEq)]
pub struct SessionAdvice {
    pub account: Option<String>,
    pub via: Option<Via>,
    pub context: Option<f64>,
    pub enabled: bool,
    pub ask: bool,
    pub decision: AdviceDecision,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Affinity => "affinity",
        }
    }
}

impl SessionAdvice {
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "account": self.account,
            "via": self.via.map(Via::as_str),
            "context": self.context.map_or(Value::Null, crate::js::value::number),
            "advice": {"enabled": self.enabled, "ask": self.ask},
        });
        if let (Some(out), Value::Object(decision)) = (out.as_object_mut(), self.decision.to_json()) {
            out.extend(decision);
        }
        out
    }
}

/// Where a conversation moves to spend quota that is about to expire.
struct Reclaim {
    account: AccountRef,
    ms_left: f64,
}

impl AccountManager {
    // ── Affinity ─────────────────────────────────────────────

    /// The accounts a conversation is on: the pin of the request's own bucket first, then those of its other families.
    /// One conversation stays on one account; otherwise the first request of a second family would be placed anew, away
    /// from the conversation's own load.
    pub(super) fn affinity_of(&self, session_id: &str, model: Option<&str>) -> Vec<AccountRef> {
        let now = now_ms();
        let bucket = self.weekly_bucket_for(model);
        let mut tracker = self.session_tracker.borrow_mut();
        let own = tracker.pinned_account(session_id, &bucket, now);
        let mut indices: Vec<i64> = own.into_iter().collect();
        for index in tracker.pinned_accounts(session_id, now) {
            if !indices.contains(&index) {
                indices.push(index);
            }
        }
        drop(tracker);
        indices.into_iter().filter_map(|index| self.account(index)).collect()
    }

    /// The account a known conversation stays on, or moves to when its week has rolled over or quota elsewhere is about
    /// to expire. `None` when it has none that can serve: it is then placed. The pin itself follows when the request is
    /// routed (`record_session`).
    pub(super) fn select_for_session(&self, session_id: &str, ask: Ask<'_>) -> Option<AccountRef> {
        let provider = self.selecting_provider.get().unwrap_or(DEFAULT_PROVIDER);
        for pinned in self.affinity_of(session_id, ask.model) {
            // Past its threshold, but the preference may spend on it.
            let fallback = self.preferred_fallback_tier(&pinned, ask, provider);
            if (fallback.is_none() && !self.is_available(&pinned, ask.model, ask.advisor)) || ask.excludes(&pinned) {
                continue;
            }
            // Its week is the freshest now: staying would burn it while quota that expires sooner goes unspent. Not asked
            // of a pin the preference serves, which would be moved onto API capacity for good.
            if fallback.is_none() && self.watches_rollover() && self.pin_rolled_over(session_id, &pinned, ask.model) {
                return Some(self.leave_rolled(&pinned, ask));
            }
            if self.outranked(&pinned, ask) {
                continue;
            }
            if let Some(tier) = fallback {
                // Only the episode: returning a pin moves no cursor, and no traffic arrives to be paced.
                let pick =
                    super::fallback::FallbackPick { account: pinned.clone(), paid: tier == super::FallbackTier::Paid };
                self.note_fallback(&self.cursor_key(ask.model, None, provider), &pick, ask, false, true);
                return Some(pinned);
            }
            // Asked last, of a pin that every other rule would keep.
            let Some(Reclaim { account, ms_left }) = self.reclaim_destination(&pinned, ask) else {
                return Some(pinned);
            };
            self.begin_ramp(&account);
            let to = safe_line(&account.name(), 64);
            console_log!(
                "[TeamRouter] Session pin on \"{}\" released — reclaim: the weekly quota of \"{to}\" expires in {}h (expiryRouting.reclaimHours); re-routing to \"{to}\"",
                safe_line(&pinned.name(), 64),
                to_fixed(ms_left / 3_600_000.0, 1)
            );
            return Some(account);
        }
        None
    }

    /// Where a conversation goes whose account has rolled over: whether it moves is decided on the burndown score; under
    /// adaptive "pressure" only the destination is then open, among the other accounts.
    fn leave_rolled(&self, pinned: &AccountRef, ask: Ask<'_>) -> AccountRef {
        let Some(next) = self.pick_least_loaded(ask, Purpose::Decision).filter(|next| next != pinned) else {
            self.note_held_rollover(pinned, ask);
            return pinned.clone();
        };
        let by_pressure =
            self.distribution_mode.get() == DistributionMode::Adaptive && self.scoring.get() == Scoring::Pressure;
        let placed = by_pressure.then(|| {
            let others = widened(ask.exclude, [pinned.index()]);
            self.pick_least_loaded(ask.excluding(Some(&others)), Purpose::Placement)
        });
        let next = placed.flatten().unwrap_or(next);
        // Every session of that account moves at once.
        self.begin_ramp(&next);
        console_log!(
            "[TeamRouter] Session pin on \"{}\" released — its weekly window rolled over; re-routing to \"{}\"",
            pinned.name(),
            next.name()
        );
        next
    }

    /// The reclaim window (`expiryRouting.reclaimHours`): the account whose weekly quota is about to expire and that
    /// takes a conversation off `pinned`, which is outside the top pressure band.
    ///
    /// It has a measured pressure in the band, the same priority, a deadline within the window and sooner than
    /// `pinned`'s own (so two accounts cannot pass a conversation back and forth), and is known to be of the same
    /// organization unless `reclaimAcrossOrganizations`: elsewhere the move costs the prompt cache.
    fn reclaim_destination(&self, pinned: &AccountRef, ask: Ask<'_>) -> Option<Reclaim> {
        let routing = self.expiry_routing.get();
        if !routing.enabled || routing.reclaim_hours <= 0.0 {
            return None;
        }
        let mut movable = self.banded_candidates(ask);
        if movable.contains(pinned) {
            return None;
        }
        let now = now_ms();
        let time = |at: Option<f64>| at.filter(|at| *at != 0.0 && !at.is_nan());
        let own_deadline = time(self.ranking_reset(pinned, ask.model, now)).filter(|at| *at > now);
        let soft = self.without_five_hour_soft(ask);
        movable.retain(|a| {
            if a.priority() != pinned.priority() || soft.as_ref().is_some_and(|soft| soft.contains(&a.index())) {
                return false;
            }
            if !matches!(self.pressure_variant(a, ask.model, now), Pressure::Known { .. }) {
                return false;
            }
            let Some(deadline) = time(self.ranking_reset(a, ask.model, now)).filter(|at| *at > now) else {
                return false;
            };
            if deadline - now > routing.reclaim_hours * 3_600_000.0 || own_deadline.is_some_and(|own| own <= deadline) {
                return false;
            }
            routing.reclaim_across_organizations || same_org(&*a.borrow(), &*pinned.borrow()) == Some(true)
        });
        if movable.is_empty() {
            return None;
        }
        // Of several, the one a new conversation would be placed on.
        let account = if movable.len() == 1 {
            movable.pop()?
        } else {
            let mut others = self.list();
            others.retain(|a| !movable.contains(a));
            let others = widened(ask.exclude, others.iter().map(AccountRef::index));
            self.pick_least_loaded(ask.excluding(Some(&others)), Purpose::Placement)
                .filter(|account| movable.contains(account))?
        };
        let ms_left = self.ranking_reset(&account, ask.model, now)? - now;
        Some(Reclaim { account, ms_left })
    }

    // ── What is known of sessions ────────────────────────────

    /// A session's request goes to the account: pin the session there for the weekly bucket this request spends. In every
    /// mode, so that a mode switched on later starts from what is known. The executor's bucket only: whether the
    /// advisor was served is not known here.
    pub fn record_session(&self, session_id: Option<&str>, index: i64, model: Option<&str>) {
        let Some(session_id) = session_id.filter(|id| !id.is_empty()) else { return };
        let model = model.filter(|m| !m.is_empty());
        let bucket = self.weekly_bucket_for(model);
        let now = now_ms();
        {
            let mut tracker = self.session_tracker.borrow_mut();
            let record = tracker.touch(session_id, index, bucket.as_str(), now);
            if let (Some(record), Some(model)) = (record, model) {
                record.model = Some(model.into());
            }
            tracker.note_routed(index, now);
        }
        // Being sent somewhere is not arriving there, so the reading is the next request's to take, except the first,
        // which discards nothing.
        if !self.watches_rollover() {
            return;
        }
        let obs = self.session_tracker.borrow_mut().refs_for(session_id, &bucket, true, now);
        if let (Some(obs), Some(account)) = (obs, self.account(index)) {
            self.first_sight_on(&obs, &account);
        }
    }

    /// Mark a session's request as in flight; paired with `end_session` around all of it, retries included.
    pub fn begin_session(&self, session_id: Option<&str>, metadata: Option<&SessionMetadata<'_>>) {
        self.session_tracker.borrow_mut().begin_request(session_id, now_ms(), metadata);
    }

    /// `usable`: whether the client got an answer it can act on; `None` when it left.
    pub fn end_session(&self, session_id: Option<&str>, usable: Option<bool>) {
        // Before the end: an open request keeps the record from being swept.
        self.record_outcome(session_id, usable);
        self.session_tracker.borrow_mut().end_request(session_id, now_ms());
    }

    /// The outcome of a request that was answered before `begin_session`.
    pub fn record_outcome(&self, session_id: Option<&str>, usable: Option<bool>) {
        if let Some(usable) = usable {
            self.session_tracker.borrow_mut().record_outcome(session_id, usable, now_ms());
        }
    }

    /// The same where only the client session is known: every live conversation of it takes the outcome.
    pub fn record_outcome_for_session(&self, session_id: Option<&str>, usable: Option<bool>) {
        if let Some(usable) = usable {
            self.session_tracker.borrow_mut().record_outcome_for_session(session_id, usable, now_ms());
        }
    }

    /// A threaded request under `pin_key` was answered with `message_id`, after `previous_id` when it continued one.
    pub fn record_thread_message(&self, pin_key: Option<&str>, message_id: &str, previous_id: Option<&str>) {
        self.session_tracker.borrow_mut().record_thread_message(pin_key, message_id, previous_id, now_ms());
    }

    /// The conversation of a client session that produced a message: its pin key and its digest.
    pub fn thread_owner(&self, session_id: Option<&str>, message_id: Option<&str>) -> Option<(String, Option<String>)> {
        self.session_tracker.borrow_mut().thread_owner(session_id, message_id, now_ms())
    }

    /// The session counts, with the mode and how many sessions are draining.
    pub fn session_stats(&self) -> Value {
        let mut stats = self.session_tracker.borrow_mut().stats(now_ms(), false);
        stats["mode"] = json!(self.distribution_mode.get().as_str());
        stats["draining"] = json!(self.draining_count());
        stats
    }

    // ── Advice ───────────────────────────────────────────────

    /// Which account a client session is on, from its conversations of its last active window. The one with the largest
    /// context is what a move costs; the account shown is the manual pin, else that of the newest conversation in the
    /// same bucket.
    pub fn session_account(&self, session_id: Option<&str>, now: f64) -> Option<SessionAccount> {
        let session_id = session_id.filter(|id| !id.is_empty());
        let (rows, active_ttl) = {
            let tracker = self.session_tracker.borrow();
            (tracker.conversations_of(session_id, now), tracker.active_ttl_ms)
        };
        let last = rows.iter().map(|r| r.row.last_seen).fold(f64::NEG_INFINITY, f64::max);
        let recent: Vec<_> = rows
            .into_iter()
            .filter(|r| last - r.row.last_seen <= active_ttl)
            .map(|r| {
                let bucket = match (&r.model, &r.pin_bucket) {
                    (None, Some(bucket)) => bucket.clone(),
                    (model, _) => self.weekly_bucket_for(model.as_deref()),
                };
                let context = r.row.tokens.get(&bucket).map(|t| t.context);
                (r, bucket, context)
            })
            .collect();
        // The first of equals, as every choice here.
        let largest = recent.iter().reduce(|a, b| if b.2.unwrap_or(-1.0) > a.2.unwrap_or(-1.0) { b } else { a });
        let cost = largest.map(|(row, bucket, context)| SessionCost {
            model: row.model.clone(),
            bucket: bucket.clone(),
            context: *context,
        });
        let served = cost.as_ref().and_then(|cost| {
            let same_bucket = recent.iter().filter(|(_, bucket, _)| *bucket == cost.bucket);
            let (newest, ..) = same_bucket.reduce(|a, b| {
                let (x, y) = (a.0.row.last_seen, b.0.row.last_seen);
                if y > x || (y == x && b.2.unwrap_or(-1.0) > a.2.unwrap_or(-1.0)) { b } else { a }
            })?;
            newest.row.pins.get(&cost.bucket).copied().or_else(|| {
                self.session_tracker.borrow_mut().pinned_accounts(newest.row.id.as_str(), now).first().copied()
            })
        });
        let manual = self.session_pins.borrow().peek(session_id, now);
        let shown = match (manual, served) {
            (Some(name), _) => {
                let index = self.list().iter().position(|a| a.borrow().name == name).map(|i| i as i64);
                Some(ShownAccount { index, name: Some(name), via: Via::Manual })
            }
            (None, Some(served)) => Some(ShownAccount {
                index: Some(served),
                name: self.account(served).map(|a| a.name()),
                via: Via::Affinity,
            }),
            (None, None) => None,
        };
        (shown.is_some() || cost.is_some()).then_some(SessionAccount { shown, cost, served })
    }

    /// The `sessionAdvice` block, on every reload.
    pub fn set_session_advice(&self, cfg: &Value) {
        self.session_advice_config.set(normalize_session_advice(cfg));
    }

    /// Hold a session's move advice for a while, after a move or a decline. Whether it held: not while the feature is off.
    pub fn note_advice_cooldown(&self, session_id: &str, now: f64) -> bool {
        let config = self.session_advice_config.get();
        if !config.enabled {
            return false;
        }
        let mut cooldowns = self.advice_cooldowns.borrow_mut();
        cooldowns.retain(|_, until| *until > now);
        cooldowns.shift_remove(session_id);
        while cooldowns.len() >= MAX_SESSION_PINS {
            cooldowns.shift_remove_index(0);
        }
        cooldowns.insert(session_id.into(), now + config.cooldown_minutes * 60_000.0);
        true
    }

    /// Whether a client session should move, and where. It looks at every conversation: for the control plane, never the
    /// path of a request.
    pub fn session_advice(&self, session_id: Option<&str>, now: f64) -> SessionAdvice {
        let config = self.session_advice_config.get();
        let found = self.session_account(session_id, now);
        let shown = found.as_ref().and_then(|f| f.shown.clone());
        let cost = found.as_ref().and_then(|f| f.cost.as_ref());
        let model = cost.and_then(|c| c.model.as_deref());
        let context = cost.and_then(|c| c.context);
        let cooldown = session_id.and_then(|id| self.advice_cooldowns.borrow().get(id).copied());
        let account = shown.as_ref().and_then(|s| s.name.clone());
        let via = shown.as_ref().map(|s| s.via);
        let mut snapshot = AdviceSnapshot {
            now,
            enabled: config.enabled,
            max_context_tokens: config.max_context_tokens,
            expiry_on: self.expiry_routing.get().enabled,
            account: account.clone(),
            via,
            context,
            cooldown_until: cooldown,
            ..AdviceSnapshot::default()
        };
        // The pool is read only when the answer can depend on it: the reads clear what has expired, as a status read does.
        if let Some(shown) = shown.filter(|_| config.enabled) {
            let current = shown.index.and_then(|index| self.account(index));
            // The provider of the traffic: that of the account its requests went to, for a manual pin the one before it.
            let served = found.as_ref().and_then(|f| f.served).and_then(|index| self.account(index));
            let provider = served.as_ref().or(current.as_ref()).map_or(DEFAULT_PROVIDER, |a| a.with(provider_of));
            if let Some(current) = &current {
                (snapshot.current_available, snapshot.router_moves) = match shown.via {
                    Via::Manual => (self.pin_is_served(current, model, provider), false),
                    Via::Affinity => self.affinity_outlook(current, model, provider),
                };
            }
            let foreign = self.exclude_other_providers(None, provider);
            let ask = Ask::of(model).excluding(foreign.as_ref());
            let banded = self.banded_candidates(ask);
            let top = top_priority(&banded);
            snapshot.in_band = current.as_ref().is_some_and(|c| banded.contains(c) && c.priority() == top);
            // Without a model on record a destination is named only where the model could not change it.
            let model_free = cost.is_none_or(|c| c.bucket == self.weekly_bucket_for(None))
                && self.routes.borrow().is_empty()
                && !self.list().iter().any(|a| a.borrow().models.as_array().is_some_and(|m| !m.is_empty()));
            if model.is_some() || model_free {
                let others = widened(foreign.as_ref(), current.iter().map(AccountRef::index));
                snapshot.destination =
                    self.pick_least_loaded(ask.excluding(Some(&others)), Purpose::Placement).map(|a| a.name());
            }
        }
        SessionAdvice {
            account,
            via,
            context,
            enabled: config.enabled,
            ask: config.ask,
            decision: decide_advice(&snapshot),
        }
    }

    /// Whether the requests of a manual pin are served. The pin's own gate and what upstream refuses stop them; anything
    /// else that keeps new work off the account does not.
    fn pin_is_served(&self, current: &AccountRef, model: Option<&str>, provider: Provider) -> bool {
        let reason = self.unavailable_reason(current, model, None);
        self.pin_bars(current, model, None, provider).is_none()
            && !reason.is_some_and(|reason| PIN_NOT_SERVED.contains(&reason))
    }

    /// Whether the account serves its sessions, and whether the router moves this one by itself on its next request:
    /// the order of `pick_active_account`.
    fn affinity_outlook(&self, current: &AccountRef, model: Option<&str>, provider: Provider) -> (bool, bool) {
        let unavailable = self.unavailable_reason(current, model, None);
        // A cordoned account keeps the conversations on it.
        let cordoned = unavailable == Some("cordoned");
        if unavailable.is_some() && !cordoned {
            return (false, false);
        }
        let own = current.with(provider_of);
        let route_pin = self.pinned_account_for_model(model, None);
        let affinity = self.distribute_sessions() && route_pin.is_none();
        if let Some(pin) = route_pin.as_ref().filter(|pin| self.is_available(pin, model, None)) {
            return (true, pin != current);
        }
        if cordoned && route_pin.is_some_and(|pin| !pin.borrow().cordoned) {
            // The ordinary walk never picks a cordoned account.
            return (true, true);
        }
        let others = self.exclude_other_providers(None, own);
        let within = Ask::of(model).excluding(others.as_ref());
        let outranked = if cordoned || affinity {
            self.outranked(current, within)
        } else {
            self.preempted_by(current, within, Some(own)).is_some()
        };
        let mut moves =
            outranked || (!cordoned && affinity && self.reclaim_destination(current, Ask::of(model)).is_some());
        // Without affinity nothing ties the session to the account that served it last: its next request goes where the
        // pool rests.
        if !moves && !cordoned && !affinity {
            let next = self.preview_route_index(model, provider);
            moves = next.is_some_and(|next| next != current.index());
        }
        (true, moves)
    }

    // ── Compact before a switch ──────────────────────────────

    /// The account that holds this conversation, when a request for `model` would be served by it right now. Writes
    /// nothing, except that expired readings are cleared as by any poll. One kept on a cordoned account gets `None`.
    pub fn conversation_host(
        &self,
        session_id: Option<&str>,
        model: Option<&str>,
        advisor_model: Option<&str>,
        provider: Provider,
    ) -> Option<AccountRef> {
        let session_id = session_id.filter(|id| !id.is_empty())?;
        let model = model.filter(|m| !m.is_empty());
        let advisor = advisor_model.filter(|m| !m.is_empty());
        let bucket = self.weekly_bucket_for(model);
        let index = self.session_tracker.borrow_mut().pinned_account(session_id, &bucket, now_ms())?;
        let account = self.account(index)?;
        if !can_serve_provider(&*account.borrow(), provider) || !self.is_available(&account, model, advisor) {
            return None;
        }
        // Read off the set: asking `is_draining_session` would prune it.
        let draining = self.draining_sessions.borrow().as_ref().is_some_and(|ids| ids.contains(session_id));
        let stays =
            if (self.distribute_sessions() || draining) && self.pinned_account_for_model(model, advisor).is_none() {
                !self.outranked(&account, Ask { exclude: None, model, advisor })
            } else {
                self.preview_route_index(model, provider) == Some(index)
            };
        stays.then_some(account)
    }

    /// The two decisions that gate a subscription's request for `model`, each as its reading and the threshold it is held
    /// to: the 5-hour window and the week that governs the model.
    pub fn switch_windows(&self, account: &AccountRef, model: Option<&str>) -> Vec<SwitchWindow> {
        let a = account.borrow();
        let weekly = self.weekly_bucket_for(model);
        let window = |bucket: String, utilization| SwitchWindow {
            threshold: self.threshold_for(&bucket, Some(&a)),
            bucket,
            utilization,
        };
        vec![window("unified5h".into(), a.quota.unified_5h), window(weekly, self.governing_weekly(&a, model))]
    }
}
