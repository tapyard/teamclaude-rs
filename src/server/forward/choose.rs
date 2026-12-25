//! The account of an attempt, and what follows when there is none: the renewals that failed, the refusals that make
//! waiting useless, a reset spent for a dry pool, the reserve, the holds, and in the end the 429 with its real wait.

use super::{Chosen, Forward, ForwardContext, Plan, Step};
use crate::account_manager::{AccountRef, AccountSet, AvailabilityQuery};
use crate::clock::{self, now_ms};
use crate::console_log;
use crate::provider::{DEFAULT_PROVIDER, Provider, can_serve_provider, provider_of};
use crate::safe_text::safe_line;
use crate::server::errors::OAUTH_ENTITLEMENT_ERROR_CODE;
use crate::server::refusals::{
    answer, candidate_accounts, error_body, exhausted_details, exhausted_message, names_of, refusal_message, respond,
};
use crate::server::retry::{Candidate, retry_wait};

/// A wait this short is absorbed, once per request, instead of being handed to the client.
const INLINE_RETRY_AFTER_MAX_SECONDS: f64 = 15.0;
/// How long a held connection sleeps at the most before it looks again: an account can come back by another way.
const HOLD_POLL_MS: f64 = 60_000.0;

/// What a spent reset clears, by `unavailable_reason`, and so all that is worth one. Every other reason outlives it.
fn reset_clears(provider: Provider, reason: Option<&str>) -> bool {
    match reason {
        Some("quota" | "throttled") => true,
        // Upstream's own verdict, which is about exactly the windows a Claude reset clears.
        Some("upstream-rejected") => provider == DEFAULT_PROVIDER,
        _ => false,
    }
}

impl Forward<'_> {
    /// Choose the account of the next attempt. `Err`: there is none, and what to do about it was decided.
    pub(super) async fn choose(&self, ctx: &mut ForwardContext, plan: Plan) -> Result<Chosen, Step> {
        let manager = self.manager;
        let (hop, recheck) = match (ctx.recheck_to.take(), ctx.hop_to.take()) {
            (Some(account), _) => (Some(account), true),
            (None, hop) => (hop, false),
        };
        // Taken before the walk, which can move what is observed. A pin and a hop bypass selection, so they are no
        // evidence about where the pool rests.
        let resting = (!ctx.is_pinned() && hop.is_none())
            .then(|| manager.observed_generation(ctx.pin_key(), ctx.model()))
            .flatten();
        let hopped = hop.is_some();
        let hop = hop.and_then(|account| self.still_there(ctx, account, recheck));

        if let Some(mut pin) = ctx.pin.take() {
            pin.pick_subscription(manager, &ctx.tried, ctx.model(), ctx.advisor_model());
            let gone = pin.is_gone();
            if !gone {
                pin.advance_past_billing(manager, &ctx.tried, ctx.model(), ctx.advisor_model());
            }
            ctx.pin = Some(pin);
            if gone {
                ctx.respond_pin_gone(self.res);
                return Err(Step::Done);
            }
        }
        let pinned = ctx.pin.as_ref().map(|pin| pin.account.clone()).filter(|a| !ctx.tried.contains(a));
        // A cap and the providers' partition stand above a pin, which bypasses the selection that asks for them. The
        // destination of a hop was picked under both.
        let bar = pinned.as_ref().and_then(|account| {
            if hop.is_none() {
                manager.pin_bars(account, ctx.model(), ctx.advisor_model(), ctx.provider)
            } else {
                (!account.with(|a| can_serve_provider(a, ctx.provider))).then(|| "provider".into())
            }
        });
        let account = if hopped {
            hop
        } else if ctx.credits_rechecked {
            // The pool's answer now, even if an account came back meanwhile: this request has had its one more attempt.
            None
        } else if ctx.is_pinned() {
            pinned.clone().filter(|_| bar.is_none())
        } else {
            let selection = manager.select(&ctx.selection());
            if let Some(account) = &selection.rolled_off {
                ctx.rolled_off.insert(account);
            }
            selection.account
        };
        if let Some(pinned) = pinned.filter(|_| bar.as_deref() == Some("provider"))
            && !self.res.headers_sent()
            && !self.res.client_gone()
        {
            ctx.outcome.status = Some(400);
            ctx.outcome.delivered = true;
            let message = format!(
                "Pinned account \"{}\" is a {} subscription and cannot serve a {} request.",
                pinned.name(),
                pinned.with(provider_of),
                ctx.provider
            );
            respond(self.res, 400, None, &error_body("invalid_request_error", &message));
            return Err(Step::Done);
        }
        match account {
            Some(account) => Ok(Chosen { account, recheck, resting }),
            None => Err(self.no_account(ctx, plan).await),
        }
    }

    /// The destination of a hop, picked again under the same rules when it was removed meanwhile. Not selected: that
    /// would move the pool's cursor off the account the detour goes around.
    fn still_there(&self, ctx: &ForwardContext, account: AccountRef, recheck: bool) -> Option<AccountRef> {
        if account.index() >= 0 {
            return Some(account);
        }
        if recheck {
            return None;
        }
        let again = ctx.alternate(self.manager, None);
        let removed = safe_line(&account.name(), 64);
        match &again {
            Some(next) => console_log!(
                "[TeamRouter] \"{removed}\" was removed before the hop reached it — failing over once to \"{}\" instead",
                safe_line(&next.name(), 64)
            ),
            None => console_log!(
                "[TeamRouter] \"{removed}\" was removed before the hop reached it — no other account can take it now"
            ),
        }
        again
    }

    /// Whether the account can be asked again although it refused the family: nothing else keeps this request off it.
    pub(super) fn can_recheck_family(&self, ctx: &ForwardContext, account: &AccountRef) -> bool {
        let manager = self.manager;
        if !account.with(|a| can_serve_provider(a, ctx.provider)) || manager.is_paused(account.index(), now_ms()) {
            return false;
        }
        let query = AvailabilityQuery { recheck_family: true, ..AvailabilityQuery::default() };
        match manager.unavailable_reason_for(account, ctx.model(), ctx.advisor_model(), query) {
            None => true,
            Some("cordoned") => manager.cordon_keeps(ctx.pin_key(), ctx.model()).contains(&account.index()),
            Some(_) => false,
        }
    }

    async fn no_account(&self, ctx: &mut ForwardContext, plan: Plan) -> Step {
        let (manager, res) = (self.manager, self.res);
        let mut reachable = match &ctx.pin {
            Some(pin) => Some(pin.account.clone()).filter(|a| a.index() >= 0).into_iter().collect(),
            None => candidate_accounts(manager, ctx.model(), ctx.provider),
        };
        reachable.retain(|a| a.with(|a| !a.disabled && !a.cordoned));
        // "Every account" below: those a new request could be placed on, and the cordoned one this conversation is kept
        // on. Disabled accounts and those of another provider or route have no say.
        let mut counted = AccountSet::default();
        reachable.iter().for_each(|a| counted.insert(a));
        let kept = match ctx.pin_key() {
            Some(_) => manager.cordon_keeps(ctx.pin_key(), ctx.model()),
            None => Default::default(),
        };
        for account in kept.iter().filter_map(|i| manager.account(*i)) {
            let serves = account
                .with(|a| !a.disabled && can_serve_provider(a, ctx.provider) && manager.route_allows(a, ctx.model()));
            if serves {
                counted.insert(&account);
            }
        }

        if !ctx.credits_rechecked {
            if !ctx.unrenewed.is_empty()
                && ctx.tried.iter().all(|a| ctx.unrenewed.contains(a))
                && (ctx.is_pinned() || (!counted.is_empty() && counted.iter().all(|a| ctx.tried.contains(a))))
            {
                ctx.respond_unrenewed(res);
                return Step::Done;
            }
            if let Some(step) = self.recheck_family(ctx, plan, &counted) {
                return step;
            }
            let all = |reason: &str| {
                let is = |a: &AccountRef| manager.unavailable_reason(a, ctx.model(), None) == Some(reason);
                !reachable.is_empty() && reachable.iter().all(is)
            };
            if all("billing") {
                ctx.outcome.status = Some(402);
                ctx.outcome.account = Some("(billing unavailable)".into());
                let message = "Upstream billing refused every eligible account. Check billing or purchase credits; TeamRouter retries after the billing cooldown.";
                answer(res, 402, None, "billing_error", message);
                return Step::Done;
            }
            // No wait changes a plan, so the answer is upstream's own.
            if all("model-unsupported") {
                ctx.respond_model_unsupported(res, &reachable);
                return Step::Done;
            }
            if self.all_refused(ctx, &counted) {
                return Step::Done;
            }
        }
        // A pin concerns one account: no wait of the pool's applies to it.
        if ctx.is_pinned() {
            ctx.outcome.status = Some(429);
            ctx.outcome.account = Some("(pinned account unavailable)".into());
            if !res.headers_sent() {
                let message = "Pinned account is unavailable (rate-limited, errored, or already tried). Retry shortly.";
                respond(res, 429, Some(5.0), &error_body("rate_limit_error", message));
            }
            return Step::Done;
        }
        self.exhausted(ctx, plan).await
    }

    /// When every account sits out the request's family for want of usage credits: relay the refusal this request drew,
    /// or ask the account again whose refusal is the oldest. A hold behind another failure counts, but that failure is
    /// not bypassed.
    fn recheck_family(&self, ctx: &mut ForwardContext, plan: Plan, counted: &AccountSet) -> Option<Step> {
        let now = now_ms();
        let mut oldest = f64::INFINITY;
        let mut recheck = None;
        for account in counted.iter() {
            let armed_at = [ctx.model(), ctx.advisor_model()]
                .into_iter()
                .filter_map(|model| self.manager.family_refusal(account, model))
                .filter(|refusal| refusal.until.is_some_and(|until| until > now))
                .map(|refusal| refusal.armed_at)
                .fold(f64::INFINITY, f64::min);
            if armed_at == f64::INFINITY && !ctx.credits_refused.contains(account) {
                return None;
            }
            // The reserve is not asked ahead of its turn, which comes after the redeemer's.
            if armed_at >= oldest
                || ctx.tried.contains(account)
                || ctx.rolled_off.contains(account)
                || (account.borrow().after_resets && !ctx.reserve_open)
                || !self.can_recheck_family(ctx, account)
            {
                continue;
            }
            oldest = armed_at;
            recheck = Some(account.clone());
        }
        if let Some(refusal) = ctx.credits_refusal.clone() {
            ctx.respond_credits_required(self.res, refusal);
            return Some(Step::Done);
        }
        let account = recheck.filter(|_| !ctx.is_pinned())?;
        ctx.credits_rechecked = true;
        ctx.recheck_to = Some(account);
        Some(plan.free())
    }

    /// Answer when upstream refused every account that could serve: waiting does not help then. While others are merely
    /// out of quota it does, and the hold goes on. Not a 403, which would make the client drop its own login.
    fn all_refused(&self, ctx: &mut ForwardContext, counted: &AccountSet) -> bool {
        let refused = |account: &AccountRef| ctx.refusals.iter().any(|r| r.account == *account);
        let all = !ctx.refusals.is_empty()
            && match &ctx.pin {
                Some(pin) => refused(&pin.account),
                None => !counted.is_empty() && counted.iter().all(refused),
            };
        if !all {
            return false;
        }
        let names = names_of(ctx.refusals.iter().map(|r| &r.account));
        let quoted = names.iter().map(|n| format!("\"{n}\"")).collect::<Vec<_>>().join(", ");
        let entitlement = ctx.refusals.iter().all(|r| ctx.entitlement_denied.contains(&r.account));
        let message = if entitlement && ctx.is_pinned() {
            format!(
                "No account served this request. The pinned account {quoted} returned OAuth entitlement denial ({OAUTH_ENTITLEMENT_ERROR_CODE}). An explicit pin targets that account exactly; choose a different eligible account or change its organization's OAuth policy."
            )
        } else if entitlement {
            format!(
                "No account served this request. Every account this request could use returned OAuth entitlement denial ({OAUTH_ENTITLEMENT_ERROR_CODE}): {quoted}. TeamRouter temporarily removed them from automatic rotation; retry after the cooldown or pin a different eligible account."
            )
        } else {
            refusal_message(&ctx.refusals)
        };
        ctx.outcome.status = Some(502);
        ctx.outcome.account = Some(format!("({} refused)", names.join(", ")));
        if !self.res.headers_sent() {
            respond(self.res, 502, None, &error_body("proxy_error", &message));
        }
        true
    }

    /// The pool is dry for this request.
    async fn exhausted(&self, ctx: &mut ForwardContext, plan: Plan) -> Step {
        let (manager, res) = (self.manager, self.res);
        ctx.outcome.status = Some(429);
        ctx.outcome.account = Some("(none available)".into());
        if !ctx.credits_rechecked {
            if self.redeem_reset(ctx).await {
                // Nothing was sent, so the budget is whole: select again among the accounts just returned to service.
                return if res.client_gone() { ctx.client_left() } else { plan.free() };
            }
            // The reserve, after the redeemer and before any wait.
            let held_back = |a: &AccountRef| a.with(|a| a.after_resets && !a.disabled) && !ctx.tried.contains(a);
            if !ctx.reserve_open && manager.list().iter().any(held_back) {
                ctx.reserve_open = true;
                return if res.client_gone() { ctx.client_left() } else { plan.free() };
            }
        }

        // The accounts the message counts and those the wait is read from are the same.
        let kept = match ctx.pin_key() {
            Some(_) => manager.cordon_keeps(ctx.pin_key(), ctx.model()),
            None => Default::default(),
        };
        let candidates: Vec<Candidate> = candidate_accounts(manager, ctx.model(), ctx.provider)
            .into_iter()
            .map(|account| {
                let cordoned = account.borrow().cordoned && !kept.contains(&account.index());
                Candidate { account, cordoned }
            })
            .collect();
        let wait = retry_wait(manager, &candidates, ctx.model(), ctx.advisor_model());
        let retry_after = wait.seconds;

        // `holdSeconds`: keep the connection and look again until an account is back or the budget is spent.
        if !ctx.credits_rechecked && ctx.hold_budget_ms > 0.0 {
            let wait_ms = (retry_after * 1000.0).min(ctx.hold_budget_ms).min(HOLD_POLL_MS);
            ctx.hold_budget_ms -= wait_ms;
            console_log!(
                "[TeamRouter] All accounts exhausted — holding connection, retry in {}s ({}s budget left)",
                (wait_ms / 1000.0).ceil(),
                (ctx.hold_budget_ms / 1000.0).ceil()
            );
            self.wait_for_retry(ctx, wait_ms).await;
            if res.client_gone() {
                return ctx.client_left();
            }
            ctx.forget_recoverable_failures();
            return plan.anew();
        }
        if !ctx.credits_rechecked && !ctx.waited_for_exhausted && retry_after <= INLINE_RETRY_AFTER_MAX_SECONDS {
            ctx.waited_for_exhausted = true;
            console_log!("[TeamRouter] All accounts exhausted — waiting {retry_after}s before retry");
            self.wait_for_retry(ctx, retry_after * 1000.0).await;
            if res.client_gone() {
                return ctx.client_left();
            }
            ctx.forget_recoverable_failures();
            return plan.free();
        }
        let mut body = error_body("rate_limit_error", &exhausted_message(&candidates, ctx.model(), retry_after));
        body["error"]["details"] = exhausted_details(&candidates, retry_after, wait.reset_at);
        respond(res, 429, Some(retry_after), &body);
        Step::Done
    }

    /// Offer the dry pool to the redeemer of its provider's resets, once per request whatever it decides. `true` when
    /// selecting again is worth it. This is the place for it: a spent pool sends nothing, so no 429 ever comes back.
    ///
    /// Only accounts a reset would return to service for this request are offered.
    async fn redeem_reset(&self, ctx: &mut ForwardContext) -> bool {
        let manager = self.manager;
        let hooks = &self.server.hooks;
        let provider = ctx.provider;
        let redeem = match provider {
            Provider::Codex => hooks.redeem_codex_reset_for_pool.get(),
            Provider::Anthropic => hooks.redeem_claude_reset_for_pool.get(),
        };
        let Some(redeem) = redeem.filter(|_| !ctx.reset_redeem_tried) else { return false };
        let mut resettable = manager.list();
        resettable.retain(|account| {
            let eligible = account.with(|a| {
                provider_of(a) == provider
                    // A third-party backend has no Anthropic reset to spend.
                    && !(provider == DEFAULT_PROVIDER && a.upstream.is_some())
                    // The reset would buy work a cordoned account takes none of.
                    && !a.cordoned
                    // `unavailable_reason` names the quota before the route.
                    && manager.route_allows(a, ctx.model())
            });
            eligible
                && !ctx.tried.contains(account)
                && reset_clears(provider, manager.unavailable_reason(account, ctx.model(), ctx.advisor_model()))
        });
        if resettable.is_empty() {
            return false;
        }
        ctx.reset_redeem_tried = true;
        // A failed redemption leaves the refusal as it was.
        redeem(resettable, ctx.model.clone()).await.is_ok_and(|outcome| outcome.redeemed || outcome.available)
    }

    /// A wait that ends when the client leaves.
    pub(super) async fn wait_for_retry(&self, ctx: &ForwardContext, ms: f64) {
        tokio::select! {
            () = clock::sleep(ms) => {}
            _ = ctx.signal.wait() => {}
        }
    }
}
