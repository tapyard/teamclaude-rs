//! Distribution modes (`src/account-manager.js`, 3249–3480 and 3782–3900: `_pickLeastLoaded`, `_pickAdaptive`,
//! `adaptiveStats`): where a new session goes. The score itself is in `adaptive_distribution.rs`.

use indexmap::IndexSet;
use serde_json::{Value, json};

use super::select::Ask;
use super::{Account, AccountManager, AccountRef, DistributionMode, top_priority};
use crate::adaptive_distribution::{AdaptiveOptions, Candidate, Scoring, score_candidate};
use crate::clock::now_ms;
use crate::js::value::number;
use crate::model::model_family;
use crate::provider::{Provider, provider_of};
use crate::quota_summary::quota_tier;

/// How long a status read reuses the last rows of `adaptive_stats`: it is a full pass over the pool, and the TUI asks
/// once a second.
const ADAPTIVE_STATS_CACHE_MS: f64 = 1000.0;

/// What a pick is for. Whether a pinned session moves at all is always decided on the burndown score, so that the
/// scoring of placements never changes which sessions lose their cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    Placement,
    Decision,
}

/// The quota window whose utilization adaptive scoring goes by.
struct AdaptiveWindow {
    bucket: String,
    utilization: Option<f64>,
}

impl AccountManager {
    /// The load adaptive scoring sees on an account: its active sessions and the requests in flight on it. One
    /// definition for the score and for what the concurrency learner is taught, so that the cap it learns and the load
    /// compared with it are in one unit.
    pub(super) fn adaptive_load(&self, account: &Account, now: f64) -> f64 {
        self.session_tracker.borrow().active_count_for(account.index, now) as f64 + f64::from(account.in_flight)
    }

    /// Where a new session goes, by the configured mode.
    pub(super) fn pick_least_loaded(&self, ask: Ask<'_>, purpose: Purpose) -> Option<AccountRef> {
        match self.distribution_mode.get() {
            DistributionMode::Load => self.pick_least_loaded_even(ask, true, None),
            DistributionMode::Adaptive => {
                // Ahead of the band, which could otherwise narrow to the account being avoided.
                let held = match purpose {
                    Purpose::Placement => self.without_five_hour_soft(ask),
                    Purpose::Decision => ask.exclude.cloned(),
                };
                let ask = ask.excluding(held.as_ref());
                // A whole tier inside its reserve scores 0, which is no reason to refuse a request.
                self.pick_adaptive(ask, purpose).or_else(|| self.pick_least_loaded_even(ask, false, None))
            }
            DistributionMode::Off | DistributionMode::Even => self.pick_least_loaded_even(ask, false, None),
        }
    }

    /// A family's request spends both its own window and the shared week, so the tighter one supplies the utilization and
    /// the burn reserve as one unit. A learned scoped window goes by the key the burn learner is fed under.
    fn adaptive_window(&self, account: &Account, model: Option<&str>) -> AdaptiveWindow {
        let requested = self.weekly_bucket_for(model);
        let q = &account.quota;
        let own = (requested.clone(), q.utilization(&requested), q.reset_of(&requested));
        let other = if requested == "unified7d" {
            self.scoped_weekly(account, model)
                .map(|w| (format!("scoped:{}", model_family(model)), w.utilization, w.reset_at))
        } else {
            Some(("unified7d".into(), q.unified_7d, q.unified_7d_reset))
        };
        let mut tightest: Option<(String, f64, f64)> = None;
        for (bucket, used, reset) in [Some(own), other].into_iter().flatten() {
            let Some(used) = used.filter(|used| used.is_finite()) else { continue };
            let reset = reset.unwrap_or(f64::INFINITY);
            if tightest.as_ref().is_none_or(|(_, most, soonest)| used > *most || (used == *most && reset < *soonest)) {
                tightest = Some((bucket, used, reset));
            }
        }
        match tightest {
            Some((bucket, used, _)) => AdaptiveWindow { bucket, utilization: Some(used) },
            None => AdaptiveWindow { bucket: requested, utilization: None },
        }
    }

    /// The best score of the best priority tier. The candidates are those of every other pick, so expiry routing says
    /// which windows are urgent and the score which of those to spend. `None` when all score 0.
    pub(super) fn pick_adaptive(&self, ask: Ask<'_>, purpose: Purpose) -> Option<AccountRef> {
        let now = now_ms();
        let by_pressure = self.scoring.get() == Scoring::Pressure && purpose == Purpose::Placement;
        let scoring = if by_pressure { Scoring::Pressure } else { Scoring::Burndown };
        let options = AdaptiveOptions { scoring, ..self.burn_rate_learner.borrow().opts };

        let mut tier = self.banded_candidates(ask);
        let top = top_priority(&tier);
        tier.retain(|a| a.priority() == top);
        // An account that is known to be nearly spent waits behind those that are not.
        let spent = self.below_band_floor(&tier, ask.model, now);
        if spent.contains(&0) {
            let mut spent = spent.iter();
            tier.retain(|_| spent.next() == Some(&0));
        }
        if tier.len() <= 1 {
            return tier.pop();
        }

        let bucket = self.weekly_bucket_for(ask.model);
        // With one plan unknown the comparison stays in fractions, instead of mixing units.
        let weights: Vec<Option<f64>> = tier.iter().map(|a| quota_tier(&a.borrow()).weight).collect();
        let weighed = weights.iter().all(|weight| weight.is_some_and(|w| w > 0.0));
        let mut candidates: Vec<Candidate> = tier
            .iter()
            .zip(weights)
            .map(|(account, weight)| {
                let pressure = by_pressure.then(|| self.placement_pressure(account, ask.model, now));
                let a = account.borrow();
                let window = self.adaptive_window(&a, ask.model);
                Candidate {
                    utilization: window.utilization,
                    threshold: self.threshold_for(&bucket, Some(&a)),
                    capacity: weight.filter(|_| weighed),
                    reserve: self.burn_rate_learner.borrow().reserve(a.index, &window.bucket),
                    load: self.adaptive_load(&a, now),
                    conc_cap: self.concurrency_learner.borrow().cap(a.index),
                    max_remaining: 0.0,
                    pressure,
                    five_hour_factor: (by_pressure && self.pressure_five_hour.get())
                        .then(|| self.five_hour_factor(&a, now)),
                }
            })
            .collect();
        let max_remaining = candidates.iter().map(remaining).fold(f64::NEG_INFINITY, f64::max);

        let mut best: Option<(&AccountRef, f64, f64)> = None;
        for (account, candidate) in tier.iter().zip(&mut candidates) {
            candidate.max_remaining = max_remaining;
            let score = score_candidate(candidate, &options).score;
            // The soonest reset breaks a tie, as in the rest of selection: an idle pool scores alike.
            let weekly = self.governing_weekly_reset(&account.borrow(), ask.model);
            let reset = self.deadline(account, weekly, now).filter(|at| *at != 0.0).unwrap_or(f64::NEG_INFINITY);
            if best.is_none_or(|(_, top, soonest)| score > top || (score == top && reset < soonest)) {
                best = Some((account, score, reset));
            }
        }
        best.filter(|(_, score, _)| *score > 0.0).map(|(account, ..)| account.clone())
    }

    /// The account with the least on it: by priority, nearly spent ones last, with `by_requests` (the load mode) the
    /// requests of the last minutes, active sessions, requests in flight, expiry pressure, soonest reset. Sessions are not
    /// alike, one sends a hundred requests while another sends five, which is what the load mode is for.
    ///
    /// `candidates` stands in for the accounts that can serve, for the extra-usage pool.
    pub(super) fn pick_least_loaded_even(
        &self,
        ask: Ask<'_>,
        by_requests: bool,
        candidates: Option<Vec<AccountRef>>,
    ) -> Option<AccountRef> {
        let now = now_ms();
        let candidates = candidates.unwrap_or_else(|| self.banded_candidates(ask));
        let pressures = self.ranked_pressures(&candidates, ask.model, now);
        let spent = self.below_band_floor(&candidates, ask.model, now);
        let mut best: Option<(&AccountRef, [f64; 7])> = None;
        for ((account, pressure), spent) in candidates.iter().zip(pressures).zip(spent) {
            let index = account.index();
            let requests =
                if by_requests { self.session_tracker.borrow_mut().recent_requests_for(index, now) } else { 0 };
            let rank = [
                account.priority(),
                f64::from(spent),
                requests as f64,
                self.session_tracker.borrow().active_count_for(index, now) as f64,
                f64::from(account.borrow().in_flight),
                pressure,
                self.ranked_reset(account, ask.model, now),
            ];
            if best.as_ref().is_none_or(|(_, least)| rank < *least) {
                best = Some((account, rank));
            }
        }
        best.map(|(account, _)| account.clone())
    }

    /// What adaptive distribution goes by, per account, as an array of rows; empty in every other mode. It is the one
    /// mode whose decision cannot be read off the list of accounts. The weight explains the score; the pick takes the
    /// highest score, and `next` marks it.
    ///
    /// Subscriptions compete within their own provider, so without `provider` each account is reported in the draw of its
    /// own; with one, the whole pool in that draw alone.
    pub fn adaptive_stats(&self, model: Option<&str>, provider: Option<Provider>) -> Value {
        if self.distribution_mode.get() != DistributionMode::Adaptive {
            return json!([]);
        }
        let accounts = self.list();
        if let Some(provider) = provider {
            return Value::Array(self.adaptive_stats_for(model, provider, &accounts));
        }
        let providers: IndexSet<Provider> = accounts.iter().map(|a| a.with(provider_of)).collect();
        let mut rows = Vec::new();
        for provider in providers {
            let own: Vec<_> = accounts.iter().filter(|a| a.with(provider_of) == provider).cloned().collect();
            rows.extend(self.adaptive_stats_for(model, provider, &own));
        }
        Value::Array(rows)
    }

    /// The rows for a status read. Only time ends their use: a change within the second shows at the next poll.
    pub(super) fn adaptive_stats_cached(&self, now: f64) -> Value {
        if self.distribution_mode.get() != DistributionMode::Adaptive {
            return json!([]);
        }
        if let Some((at, rows)) = &*self.adaptive_stats_cache.borrow()
            && now >= *at
            && now - at < ADAPTIVE_STATS_CACHE_MS
        {
            return rows.clone();
        }
        let rows = self.adaptive_stats(None, None);
        self.adaptive_stats_cache.replace(Some((now, rows.clone())));
        rows
    }

    /// The draw of one provider: the rows of `reported`, scored against the accounts its requests may choose from.
    pub(super) fn adaptive_stats_for(
        &self,
        model: Option<&str>,
        provider: Provider,
        reported: &[AccountRef],
    ) -> Vec<Value> {
        let now = now_ms();
        let model = model.filter(|m| !m.is_empty());
        let bucket = self.weekly_bucket_for(model);
        let by_pressure = self.scoring.get() == Scoring::Pressure;

        let excluded = self.exclude_other_providers(None, provider);
        let ask = Ask::of(model).excluding(excluded.as_ref());
        let placeable = self.without_five_hour_soft(ask);
        let mut tier = self.banded_candidates(ask.excluding(placeable.as_ref()));
        let top = top_priority(&tier);
        tier.retain(|a| a.priority() == top);
        let weighed = tier.iter().all(|a| quota_tier(&a.borrow()).weight.is_some_and(|w| w > 0.0));

        let rows: Vec<(Candidate, Option<f64>, String)> = reported
            .iter()
            .map(|account| {
                let pressure = by_pressure.then(|| self.placement_pressure(account, model, now));
                let a = account.borrow();
                let window = self.adaptive_window(&a, model);
                let weight = quota_tier(&a).weight;
                let candidate = Candidate {
                    utilization: window.utilization,
                    threshold: self.threshold_for(&bucket, Some(&a)),
                    capacity: weight.filter(|_| weighed),
                    reserve: self.burn_rate_learner.borrow().reserve(a.index, &window.bucket),
                    load: self.adaptive_load(&a, now),
                    conc_cap: self.concurrency_learner.borrow().cap(a.index),
                    max_remaining: 0.0,
                    pressure,
                    five_hour_factor: (by_pressure && self.pressure_five_hour.get())
                        .then(|| self.five_hour_factor(&a, now)),
                };
                (candidate, weight, window.bucket)
            })
            .collect();
        let competes = |account: &AccountRef| tier.contains(account);
        let competing = reported.iter().zip(&rows).filter(|(a, _)| competes(a));
        let max_remaining = competing.map(|(_, (c, ..))| remaining(c)).fold(0.0, f64::max);
        let options = self.burn_rate_learner.borrow().opts;
        let scores: Vec<f64> = reported
            .iter()
            .zip(&rows)
            .map(|(a, (c, ..))| {
                if !competes(a) {
                    return 0.0;
                }
                score_candidate(&Candidate { max_remaining, ..*c }, &options).score
            })
            .collect();
        let total: f64 = scores.iter().fold(0.0, |sum, score| sum + score);
        let next = self.pick_least_loaded(ask, Purpose::Placement);

        let num = |x: Option<f64>| x.map_or(Value::Null, number);
        let mut out = Vec::new();
        for ((account, (c, weight, window)), score) in reported.iter().zip(rows).zip(scores) {
            let a = account.borrow();
            let competing = competes(account);
            let Value::Object(mut row) = json!({
                "index": a.index,
                "name": a.name,
                "provider": a.provider.as_str(),
                "bucket": bucket,
                // The window that supplied the score: the shared week may bind a family's request.
                "window": window,
                "planType": a.quota.plan_type,
                "competing": competing,
                "sessions": self.session_tracker.borrow().active_count_for(a.index, now),
                "inFlight": a.in_flight,
                "utilization": num(c.utilization),
                "headroom": number((c.threshold - c.utilization.unwrap_or(0.0)).max(0.0)),
                "threshold": number(c.threshold),
                "planWeight": num(weight),
                "reserve": number(c.reserve),
                "concCap": number(c.conc_cap),
            }) else {
                continue;
            };
            let mut put = |key: &str, value: Value| _ = row.insert(key.into(), value);
            if let Some(pressure) = c.pressure {
                put("scoring", json!("pressure"));
                put("placementPressure", number(pressure));
            }
            if let Some(factor) = c.five_hour_factor {
                put("fiveHourFactor", number(factor));
            }
            put("score", number(score));
            put("weight", if total > 0.0 { number(score / total) } else { Value::Null });
            put("next", json!(competing && next.as_ref() == Some(account)));
            out.push(Value::Object(row));
        }
        out
    }
}

/// Distance to the account's own switch threshold, which is where it leaves rotation, in units of its plan.
fn remaining(c: &Candidate) -> f64 {
    let head = (c.threshold - c.utilization.unwrap_or(0.0)).max(0.0);
    c.capacity.map_or(head, |capacity| capacity * head)
}
