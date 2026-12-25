//! What an upstream answer means: a spent quota rotates, a rate limit pauses the account and is absorbed or hops once,
//! a refusal is about the account or about the request, a 5xx and a failure inside a stream hop once. Whatever is left
//! is relayed.

use serde_json::Value;

use super::{Attempt, Forward, ForwardContext, Step, relayable_headers};
use crate::account_manager::{AccountRef, EntitlementRefusal};
use crate::account_refusal::{CreditsRefusal, account_refusal, credits_required_refusal};
use crate::billing_error::is_billing_error;
use crate::brand::{env_number, env_var};
use crate::classification_path::classification_path;
use crate::clock::now_ms;
use crate::codex_quota::{codex_spent_windows, is_account_wide_codex_window};
use crate::error::Result;
use crate::error_type::upstream_error_type;
use crate::js::{self, date::iso_string};
use crate::model::{family_label, model_family};
use crate::provider::{DEFAULT_PROVIDER, Provider, provider_of};
use crate::safe_text::{SAFE_LINE_MAX, safe_line};
use crate::server::errors::{
    ERROR_BODY_INSPECTION_LIMIT, Held, buffered_response_limit_label, codex_unsupported_model, hold_body_within,
    is_json_content_type, is_oauth_entitlement_denied, is_oauth_scope_401, is_oauth_scope_insufficient,
    oauth_verification_hold, read_error_body, resolve_buffered_response_limit, upstream_error_message,
};
use crate::server::listener::is_completion_path;
use crate::server::quota_headers::{backend_quota_headers, pool_quota_headers};
use crate::server::refusals::{Refusal, UpstreamAnswer, answer, format_wait};
use crate::server::relay::{ClientRetry, relay_on_client_credential};
use crate::server::stream::{
    UsageSink, extract_usage_from_body, is_provider_failure, peek_stream_failure, resolve_body_idle_timeout,
    resolve_held_answer_idle_timeout, resolve_stream_peek_bounds, stream_response,
};
use crate::transport::fetch::FetchResponse;
use crate::transport::{ByteStream, Headers};
use crate::{console_error, console_log};

/// How long a rate limit's `retry-after` is waited out here, on the same account, before the client gets the 429.
fn rate_limit_absorb_max_seconds() -> f64 {
    let set = env_number("RATE_LIMIT_ABSORB_MAX_SECONDS");
    if set.is_nan() || set == 0.0 { 60.0 } else { set }
}

/// The wait before a 429 without any rate-limit header is asked again. They come in bursts under a second apart and
/// follow the request from account to account, and a client left with one backs off for minutes.
const DEFAULT_HEADERLESS_429_RETRY_DELAY_MS: f64 = 2000.0;

/// `TEAMROUTER_HEADERLESS_429_RETRY_DELAY_MS`: 0 switches the retry off; what is no number does not.
fn resolve_headerless_429_retry_delay_ms() -> f64 {
    let raw = env_var("HEADERLESS_429_RETRY_DELAY_MS").unwrap_or_default();
    let set = js::parse_number(&raw);
    if js::trim(&raw).is_empty() || set.is_nan() || set < 0.0 { DEFAULT_HEADERLESS_429_RETRY_DELAY_MS } else { set }
}

/// Whether a status tells the client something about its own request. A 401 does not: it is about the credential the
/// proxy put in, and a session that gets nothing else is starving.
fn is_answer(status: u16) -> bool {
    status < 500 && status != 429 && status != 401
}

fn is_rejected(limits: &Headers, window: &str) -> bool {
    limits.get(&format!("anthropic-ratelimit-unified-{window}-status")) == Some("rejected")
}

/// `(upstream: …)` for a line of the log.
fn upstream_said(body: Option<&[u8]>) -> String {
    body.and_then(upstream_error_message).map(|said| format!(" (upstream: {said})")).unwrap_or_default()
}

/// The head of an answer, and what it says of quota.
struct Head {
    status: u16,
    headers: Headers,
    /// `anthropic-ratelimit-*` and `x-codex-*`.
    limits: Headers,
    /// The 429 says that a retry is useless and no window is spent: it is about the request.
    non_retryable: bool,
}

impl Head {
    fn content_type(&self) -> Option<&str> {
        self.headers.get("content-type")
    }
}

impl Forward<'_> {
    /// Act on an answer. `load` is what the account was running at. An error is a failed connection.
    pub(super) async fn answered(
        &self,
        ctx: &mut ForwardContext,
        attempt: &mut Attempt<'_>,
        upstream: FetchResponse,
        load: f64,
    ) -> Result<Step> {
        let (manager, res, account, plan) = (self.manager, self.res, attempt.account, attempt.plan);
        let FetchResponse { status, headers, mut body, .. } = upstream;
        let mut limits = headers.clone();
        limits.retain(|name| name.starts_with("anthropic-ratelimit-") || name.starts_with("x-codex-"));

        // An error body is read once and first, before quota and billing can turn the refusal of a model into a block of
        // the whole account.
        let mut inspected = None;
        if matches!(status, 400 | 402 | 403 | 429)
            && !res.headers_sent()
            && is_json_content_type(headers.get("content-type"))
        {
            let held = hold_body_within(body, ERROR_BODY_INSPECTION_LIMIT, resolve_body_idle_timeout()).await?;
            if let Some(bytes) = held.whole() {
                if let Some(step) = self.credits_refused(ctx, attempt, status, &headers, &limits, bytes) {
                    return Ok(step);
                }
                if matches!(status, 400 | 402) && is_billing_error(bytes) {
                    if attempt.recheck {
                        manager.defer_family_recheck(account, &[ctx.model(), ctx.advisor_model()]);
                    }
                    manager.mark_billing_rejected(account.index(), now_ms());
                    ctx.tried.insert(account);
                    return Ok(self.unless_gone(ctx, plan.spent()));
                }
                inspected = Some(bytes.clone());
            }
            body = held.into_stream();
        }
        if attempt.recheck && status != 200 {
            manager.defer_family_recheck(account, &[ctx.model(), ctx.advisor_model()]);
        }
        let is_completion = is_completion_path(&classification_path(&self.req.url));
        if status < 400 && is_completion {
            manager.clear_billing_rejected(account.index());
        }

        // A spent window is the account's verdict whatever `x-should-retry` says. An overage status of `rejected` is the
        // normal state of a plan without extra usage and says nothing.
        let window_rejected =
            ["5h", "7d", "7d_oi"].iter().any(|w| is_rejected(&limits, w)) || !codex_spent_windows(&limits).is_empty();
        let no_retry = headers.get("x-should-retry").is_some_and(|v| js::trim(v).eq_ignore_ascii_case("false"));
        let head = Head { status, headers, limits, non_retryable: status == 429 && !window_rejected && no_retry };
        // Headers that come with a refusal of the request are no verdict on the account's quota.
        if !head.non_retryable {
            manager.update_quota(account.index(), &head.limits, ctx.model(), Some(status));
        }
        // Any answer came through the account's proxy; one that is no error came with a working key; one that is no 429
        // shows that a rate-limit hold no longer binds.
        manager.clear_routing_failed(account.index());
        if status < 400 {
            manager.clear_credential_rejected(account.index());
        }
        if status != 429 {
            manager.clear_rate_limited(account.index());
        }

        if status == 429 && !head.non_retryable {
            return Ok(self.rate_limited(ctx, attempt, &head, body, load).await);
        }
        // The provider's trouble, not the account's: one hop, since a second account that answers the same way shows
        // that it is the provider's.
        if !ctx.is_pinned() && status >= 500 && !res.headers_sent() {
            if attempt.recheck {
                return Ok(plan.spent());
            }
            if !ctx.server_error_hopped
                && attempt.may_retry()
                && let Some(alternate) = ctx.alternate(manager, Some(account))
            {
                drop(body);
                ctx.server_error_hopped = true;
                console_log!(
                    "[TeamRouter] Upstream {status} on \"{}\" — failing over once to \"{}\"",
                    attempt.name(),
                    alternate.name()
                );
                return Ok(self.hop(ctx, attempt, alternate));
            }
        }
        if status == 400
            && let Some(bytes) = &inspected
            && let Some(step) = self.bad_request(ctx, attempt, &head, bytes)
        {
            return Ok(step);
        }
        if status == 403 && !res.headers_sent() {
            return Ok(self.forbidden(ctx, attempt, body).await);
        }
        if status == 401 {
            match self.unauthorized(ctx, attempt, body).await {
                Ok(relayed) => body = relayed,
                Err(step) => return Ok(step),
            }
        }

        // The ChatGPT backend answers a stream without a Content-Type. A success without one, to a request for a stream,
        // is relayed as a stream and called one.
        let stream_assumed = head.content_type().unwrap_or("").is_empty() && status < 400 && ctx.stream_requested;
        let content_type =
            if stream_assumed { "text/event-stream" } else { head.content_type().unwrap_or("") }.to_string();
        let is_streaming = content_type.contains("text/event-stream");
        if !attempt.recheck && !ctx.is_pinned() && is_streaming && status < 400 && !res.headers_sent() {
            match self.failed_inside(ctx, attempt, status, body).await {
                Ok(peeked) => body = peeked,
                Err(step) => return Ok(step),
            }
        }
        self.relay(ctx, attempt, &head, body, content_type, stream_assumed).await?;
        Ok(Step::Done)
    }

    /// `step`, unless the client left: then nothing more is spent on it.
    fn unless_gone(&self, ctx: &mut ForwardContext, step: Step) -> Step {
        if self.res.client_gone() { ctx.client_left() } else { step }
    }

    /// Go to `next` for one attempt.
    fn hop(&self, ctx: &mut ForwardContext, attempt: &Attempt<'_>, next: AccountRef) -> Step {
        ctx.hop_to = Some(next);
        ctx.tried.insert(attempt.account);
        self.unless_gone(ctx, attempt.plan.spent())
    }

    /// An answer about usage credits: the plan lacks this model's family, or an option of the request costs extra.
    fn credits_refused(
        &self,
        ctx: &mut ForwardContext,
        attempt: &Attempt<'_>,
        status: u16,
        headers: &Headers,
        limits: &Headers,
        bytes: &bytes::Bytes,
    ) -> Option<Step> {
        let refusal = credits_required_refusal(status, Some(bytes))?;
        // A 429 that reports a spent window is handled as that, whatever its body says of credits.
        if status == 429 && ["5h", "7d", "7d_oi"].iter().any(|w| is_rejected(limits, w)) {
            return None;
        }
        // Claude Code reads a 403 as a dead login, so one about an option takes the path of the other 403s.
        if refusal == CreditsRefusal::Request && status == 403 {
            return None;
        }
        let (manager, account) = (self.manager, attempt.account);
        let relayed =
            UpstreamAnswer { status, headers: relayable_headers(headers, ctx.strip_overage), body: bytes.clone() };
        let about_request = match refusal {
            CreditsRefusal::Family { model, reason, detail } => {
                let model = model.as_deref().or(ctx.model());
                let until = manager.mark_family_refused(account.index(), model, reason, Some(&detail));
                let label = match model_family(model) {
                    "other" => safe_line(model.unwrap_or("null"), 64),
                    family => family_label(family),
                };
                let out = until
                    .map(|until| format!("; out of rotation for {label} until {}", iso_string(until)))
                    .unwrap_or_default();
                console_log!("[TeamRouter] {status} on \"{}\" — {label} needs usage credits{out}", attempt.shown());
                false
            }
            CreditsRefusal::Request => {
                if attempt.recheck {
                    manager.defer_family_recheck(account, &[ctx.model(), ctx.advisor_model()]);
                }
                true
            }
        };
        if attempt.recheck && status == 403 {
            return Some(attempt.plan.spent());
        }
        if about_request || ctx.is_pinned() || attempt.recheck {
            ctx.respond_credits_required(self.res, relayed);
            return Some(Step::Done);
        }
        ctx.credits_refusal = Some(relayed);
        ctx.credits_refused.insert(account);
        ctx.tried.insert(account);
        Some(self.unless_gone(ctx, attempt.plan.spent()))
    }

    // ── 429 ──────────────────────────────────────────────────

    async fn rate_limited(
        &self,
        ctx: &mut ForwardContext,
        attempt: &mut Attempt<'_>,
        head: &Head,
        body: ByteStream,
        load: f64,
    ) -> Step {
        let (manager, res, account, plan) = (self.manager, self.res, attempt.account, attempt.plan);
        let sx = self.server.sx.as_ref();
        let stated = head.headers.get("retry-after");
        let retry_after = Some(stated.map_or(f64::NAN, |v| js::parse_int(v, 10))).filter(|s| !s.is_nan());
        let retry_after = retry_after.unwrap_or(60.0);
        // Without any header the 429 is about the request: a model id, a shape. Pausing the account for it would make
        // every session on it wait for one client's mistake.
        let request_scoped = stated.is_none() && head.limits.is_empty();
        let refusal = if request_scoped {
            let raw = read_error_body(body).await;
            let json = raw.and_then(|raw| js::parse_bytes(&raw).ok()).unwrap_or_default();
            // By reference: indexing for a change panics on JSON of another shape.
            Some(&json["error"]["message"]).filter(|m| js::truthy(m)).map(js::string_of).unwrap_or_default()
        } else {
            drop(body);
            String::new()
        };

        if let Some(step) = self.quota_spent(ctx, attempt, head, retry_after) {
            return step;
        }
        let retry_after = retry_after.clamp(1.0, 300.0);

        // A 429 is mostly about the address it came from, so sx.org can help at once, with a fresh one. Not for an
        // account with a proxy of its own: every attempt leaves through that, and its limit is not the host's.
        let routed = account.borrow().routing.is_some();
        let next_via_sx = if routed { plan.via_sx } else { sx.is_some_and(|sx| sx.use_on_429()) };
        let switching_to_sx = next_via_sx && !plan.via_sx;
        let through = super::Plan { via_sx: next_via_sx, ..plan };
        if !request_scoped {
            if let Some(sx) = sx.filter(|_| !routed) {
                // New tunnels go through sx.org for a while, and it is metered.
                sx.note_rate_limited(retry_after);
            }
            // The account is paused, not taken out: requests wait for it, and then go through a new ramp. Rotating would
            // only move the burst and leave its prompt cache behind.
            let seconds = retry_after.min(rate_limit_absorb_max_seconds());
            manager.pause_account(account.index(), seconds, Some(load));
        }
        if attempt.recheck {
            return plan.spent();
        }

        // One hop, at most, to an account that is idle: it does not move the burst, and a second 429 there shows that
        // the limit is not this account's. A pin never hops.
        if !ctx.is_pinned() && !ctx.rate_limit_hopped && attempt.may_retry() {
            if let Some(alternate) = ctx.alternate(manager, Some(account)) {
                ctx.rate_limit_hopped = true;
                ctx.rate_limit_hop_shared_exit = !routed && alternate.borrow().routing.is_none();
                console_log!(
                    "[TeamRouter] Rate-limit 429 on \"{}\" — failing over once to idle account \"{}\"",
                    attempt.name(),
                    alternate.name()
                );
                return self.hop(ctx, attempt, alternate);
            }
        } else if ctx.rate_limit_hopped && request_scoped {
            if let Some(step) = self.retry_followed(ctx, attempt, switching_to_sx, &refusal).await {
                return step;
            }
        } else if ctx.rate_limit_hopped {
            if ctx.rate_limit_hop_shared_exit {
                let hint = if sx.is_some_and(|sx| sx.use_on_429()) {
                    ""
                } else {
                    " (sx.org mode \"429\" would retry from a fresh egress IP)"
                };
                console_log!(
                    "[TeamRouter] Second account rate-limited too — the limit looks IP-scoped, not per-account{hint}"
                );
            } else {
                console_log!(
                    "[TeamRouter] Second account rate-limited too. They leave through different exits (per-account routing), so this is not one IP-scoped limit"
                );
            }
        }

        if switching_to_sx && attempt.may_retry() {
            console_log!("[TeamRouter] 429 on \"{}\" — retrying via sx.org (fresh egress IP)", attempt.name());
            return self.unless_gone(ctx, through.spent());
        }
        let said = |refusal: &str| {
            if refusal.is_empty() { String::new() } else { format!(" ({})", safe_line(refusal, SAFE_LINE_MAX)) }
        };
        if request_scoped {
            // Without an account to hop to, one short retry covers a passing blip. After that it is the client's turn.
            let delay = resolve_headerless_429_retry_delay_ms();
            if delay > 0.0 && !ctx.rate_limit_hopped && !ctx.request_scoped_retried && attempt.may_retry() {
                ctx.request_scoped_retried = true;
                console_log!(
                    "[TeamRouter] 429 with no rate-limit headers on \"{}\" — retrying once in {delay}ms{}",
                    attempt.name(),
                    said(&refusal)
                );
                self.wait_for_retry(ctx, delay).await;
                return self.unless_gone(ctx, through.spent());
            }
            ctx.outcome.status = Some(429);
            let message = if refusal.is_empty() {
                "Upstream refused this request (429) without rate-limit headers."
            } else {
                &refusal
            };
            // No retry-after: upstream gave none, and the client has its own backoff.
            answer(res, 429, None, "rate_limit_error", message);
            return Step::Done;
        }
        if retry_after <= rate_limit_absorb_max_seconds() && attempt.may_retry() {
            console_log!(
                "[TeamRouter] Rate-limit 429 on \"{}\" — waiting {retry_after}s, retrying same account (no switch)",
                attempt.name()
            );
            self.wait_for_retry(ctx, retry_after * 1000.0).await;
            return self.unless_gone(ctx, through.spent());
        }
        console_log!(
            "[TeamRouter] Rate-limit 429 on \"{}\" — retry-after {retry_after}s over inline cap; returning 429 to client (no switch)",
            attempt.name()
        );
        ctx.outcome.status = Some(429);
        let message = format!("Rate limited; retry in {retry_after}s.");
        answer(res, 429, Some(retry_after), "rate_limit_error", &message);
        Step::Done
    }

    /// A 429 that reports a spent window: waiting is futile, so the request goes to another account. `None` for a mere
    /// rate limit, and when the budget is spent.
    fn quota_spent(
        &self,
        ctx: &mut ForwardContext,
        attempt: &Attempt<'_>,
        head: &Head,
        retry_after: f64,
    ) -> Option<Step> {
        let limits = &head.limits;
        let spent = codex_spent_windows(limits);
        // A family's own window leaves the account fine for every other model.
        let account_wide = is_rejected(limits, "5h")
            || is_rejected(limits, "7d")
            || spent.iter().any(|label| is_account_wide_codex_window(label));
        let fable = is_rejected(limits, "7d_oi") && !account_wide;
        if !(account_wide || fable || !spent.is_empty()) || !(attempt.recheck || attempt.may_retry()) {
            return None;
        }
        let name = attempt.name();
        let windows = safe_line(&spent.join(", "), 80);
        if fable {
            console_log!(
                "[TeamRouter] Fable weekly exhausted on \"{name}\" — switching account for this Fable request"
            );
        } else if !account_wide {
            console_log!("[TeamRouter] {windows} spent on \"{name}\" — switching account for this request");
        } else {
            let hold = retry_after.clamp(1.0, 3600.0);
            let which = if spent.is_empty() { String::new() } else { format!(" ({windows} spent)") };
            // The hold ends within the hour; a window that resets later keeps the account out past it.
            let now = now_ms() / 1000.0;
            let outlasts: Vec<String> = [("5h", "5h"), ("weekly", "7d")]
                .into_iter()
                .filter(|(_, key)| is_rejected(limits, key))
                .filter_map(|(label, key)| {
                    let reset = limits.get(&format!("anthropic-ratelimit-unified-{key}-reset"))?;
                    let left = js::parse_number(reset) - now;
                    (left.is_finite() && left > hold + 60.0)
                        .then(|| format!("{label} window resets in {}", format_wait(left.ceil())))
                })
                .collect();
            let later = if outlasts.is_empty() { String::new() } else { format!(" ({})", outlasts.join(", ")) };
            console_log!(
                "[TeamRouter] Quota rejection (429) on \"{name}\"{which} — throttling {hold}s{later} and switching account"
            );
            self.manager.mark_rate_limited(attempt.account.index(), hold);
        }
        ctx.tried.insert(attempt.account);
        Some(self.unless_gone(ctx, attempt.plan.spent()))
    }

    /// A 429 without headers that followed the request onto a second account: it is about neither. Mostly it passes, so
    /// it is asked once more, on this account: a third would pay for a cold cache to learn what is known. sx.org goes
    /// first when it is armed. `None`: the client gets it.
    async fn retry_followed(
        &self,
        ctx: &mut ForwardContext,
        attempt: &Attempt<'_>,
        switching_to_sx: bool,
        refusal: &str,
    ) -> Option<Step> {
        let name = attempt.name();
        let said = if refusal.is_empty() { String::new() } else { format!(" ({})", safe_line(refusal, SAFE_LINE_MAX)) };
        let delay = resolve_headerless_429_retry_delay_ms();
        // One such wait per request, here or where there was nobody to hop to.
        if delay > 0.0
            && !ctx.request_scoped_retried
            && !switching_to_sx
            && attempt.may_retry()
            && !self.res.headers_sent()
            && !self.res.client_gone()
        {
            ctx.request_scoped_retried = true;
            console_log!(
                "[TeamRouter] 429 followed the request onto \"{name}\" with no rate-limit headers — retrying it once on the same account in {delay}ms{said}"
            );
            self.wait_for_retry(ctx, delay).await;
            if self.res.client_gone() {
                return Some(ctx.client_left());
            }
            if attempt.account.index() >= 0 {
                ctx.hop_to = Some(attempt.account.clone());
                return Some(attempt.plan.spent());
            }
            console_log!("[TeamRouter] \"{}\" was removed during the wait — no retry", attempt.shown());
        }
        console_log!(
            "[TeamRouter] 429 followed the request onto \"{name}\" with no rate-limit headers — it is about the request, not the accounts; returning it to the client{said}"
        );
        None
    }

    // ── 400, 403, 401 ────────────────────────────────────────

    /// A 400 is about the request, except these two: upstream refuses the account itself, or the account's ChatGPT plan
    /// does not serve the model that was sent.
    fn bad_request(
        &self,
        ctx: &mut ForwardContext,
        attempt: &Attempt<'_>,
        head: &Head,
        bytes: &bytes::Bytes,
    ) -> Option<Step> {
        let account = attempt.account;
        if account.borrow().kind != "oauth" || self.res.headers_sent() {
            return None;
        }
        if let Some(refusal) = account_refusal(400, Some(bytes)) {
            self.manager.mark_refused(account, &refusal);
            ctx.refuse(Refusal { account: account.clone(), status: 400, verification: None });
            console_error!(
                "[TeamRouter] 400 on \"{}\"; upstream refused the account ({}), failing over",
                attempt.shown(),
                refusal.code
            );
            return Some(self.unless_gone(ctx, attempt.plan.spent()));
        }
        let model = ctx.model.clone().filter(|m| !m.is_empty())?;
        if account.with(provider_of) != Provider::Codex || codex_unsupported_model(bytes)? != model {
            return None;
        }
        let detail = upstream_error_message(bytes);
        let epoch = Some(attempt.epochs.model_denial);
        let until = self.manager.mark_model_denied(account.index(), Some(&model), detail.as_deref(), epoch);
        ctx.model_unsupported = Some((bytes.clone(), head.content_type().map(str::to_string)));
        ctx.tried.insert(account);
        let until = until.map(|until| format!(" until {}", iso_string(until))).unwrap_or_default();
        console_error!(
            "[TeamRouter] 400 on \"{}\"; its ChatGPT plan does not serve {}, out of rotation for that model{until}, failing over",
            attempt.shown(),
            safe_line(&model, 64)
        );
        Some(self.unless_gone(ctx, attempt.plan.spent()))
    }

    /// Whether the request may go out once on the client's own credential: a call of Claude Code's own that a token for
    /// inference only cannot make. Never a completion, and never past a pin.
    fn may_use_client_credential(&self, ctx: &ForwardContext, attempt: &Attempt<'_>) -> bool {
        let authorization = self.req.headers.get_or_empty("authorization");
        let bearer = authorization.get(..7).is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer "))
            && authorization[7..].starts_with(|c: char| !js::string::is_space(c));
        !attempt.recheck
            && self.req.method == "GET"
            && !ctx.is_pinned()
            && attempt.account.with(|a| a.kind == "oauth" && provider_of(a) == DEFAULT_PROVIDER)
            && bearer
    }

    async fn on_client_credential(&self, ctx: &mut ForwardContext, attempt: &Attempt<'_>) -> Step {
        ctx.outcome.account = Some("(client credential)".into());
        let how = ClientRetry {
            sx: self.server.sx.as_ref(),
            use_sx: attempt.plan.via_sx,
            signal: &ctx.signal,
            strip_overage: ctx.strip_overage,
            strip: &ctx.strip_headers,
        };
        let retried = relay_on_client_credential(self.req, self.res, &self.server.upstream, how).await;
        ctx.outcome.status = Some(retried.status);
        ctx.outcome.abandoned |= retried.abandoned;
        ctx.outcome.upstream_request_id = retried.upstream_request_id;
        Step::Done
    }

    /// A 403 is upstream refusing the account, and the client would take it for its own dead login. The request goes on
    /// without the account.
    async fn forbidden(&self, ctx: &mut ForwardContext, attempt: &Attempt<'_>, body: ByteStream) -> Step {
        let account = attempt.account;
        let bytes = read_error_body(body).await;
        let bytes = bytes.as_deref();
        if bytes.is_some_and(is_oauth_scope_insufficient) && self.may_use_client_credential(ctx, attempt) {
            return self.on_client_credential(ctx, attempt).await;
        }
        let mut refusal = Refusal { account: account.clone(), status: 403, verification: None };
        let mut cooldown = String::new();
        if account.borrow().kind == "oauth" {
            if let Some(bytes) = bytes.filter(|b| is_oauth_entitlement_denied(b)) {
                let denial = EntitlementRefusal {
                    detail: upstream_error_message(bytes),
                    epoch: Some(attempt.epochs.entitlement),
                    seconds: None,
                };
                if let Some(until) = self.manager.mark_entitlement_denied(account.index(), denial) {
                    let count = account.with(|a| a.entitlement_denial.as_ref().map_or(0, |d| d.count));
                    let row = if count > 1 { format!(", {count} in a row") } else { String::new() };
                    cooldown = format!("; OAuth entitlement cooldown until {}{row}", iso_string(until));
                }
                ctx.entitlement_denied.insert(account);
            }
            if let Some(refusal) = account_refusal(403, bytes) {
                self.manager.mark_refused(account, &refusal);
            }
            refusal.verification = bytes.and_then(oauth_verification_hold);
        }
        let name = attempt.name();
        match &refusal.verification {
            Some(hold) => {
                let link = hold.url.as_ref().map(|url| format!(" — complete it at {url}")).unwrap_or_default();
                console_error!(
                    "[TeamRouter] 403 on \"{name}\"; upstream requires identity verification, so the credential is valid and re-login will not help{link}"
                );
            }
            None => {
                console_error!("[TeamRouter] 403 on \"{name}\"; upstream refused the account credential{cooldown}")
            }
        }
        ctx.refuse(refusal);
        attempt.plan.spent()
    }

    /// A 401 is about the credential the proxy put in. An OAuth token can be revoked before it expires, so it is renewed
    /// once per account and request; after that, or without a way to renew, the request goes on without the account.
    /// `Ok` is a body to relay: a token that lacks a scope is not dead, and every such account answers the same.
    async fn unauthorized(
        &self,
        ctx: &mut ForwardContext,
        attempt: &Attempt<'_>,
        body: ByteStream,
    ) -> std::result::Result<ByteStream, Step> {
        let (manager, account, plan) = (self.manager, attempt.account, attempt.plan);
        let renewable =
            account.with(|a| a.kind == "oauth" && a.refresh_token.as_deref().is_some_and(|t| !t.is_empty()));
        let mut body = Some(body);
        if renewable && (attempt.recheck || attempt.may_retry()) && !ctx.reauthed.contains(account) {
            ctx.reauthed.insert(account);
            body = None;
            let then = if attempt.recheck { "" } else { " and retrying" };
            console_log!("[TeamRouter] 401 on \"{}\" — token rejected; forcing refresh{then}", attempt.name());
            manager.ensure_token_fresh(account.index(), true).await;
            if self.res.client_gone() {
                return Err(ctx.client_left());
            }
            if !attempt.recheck {
                return Err(plan.spent());
            }
        }
        if self.res.headers_sent() {
            return Ok(body.unwrap_or_else(ByteStream::empty));
        }
        let bytes = match body {
            Some(body) => read_error_body(body).await,
            None => Some(bytes::Bytes::new()),
        };
        let said = upstream_said(bytes.as_deref());
        let is_oauth = account.borrow().kind == "oauth";
        if let Some(bytes) = bytes.filter(|b| is_oauth && is_oauth_scope_401(b)) {
            let path = self.req.url.split('?').next().unwrap_or("");
            console_error!(
                "[TeamRouter] 401 on \"{}\" for {}: its token lacks a scope this endpoint accepts; the account stays in rotation{said}",
                attempt.shown(),
                safe_line(path, 120)
            );
            if self.may_use_client_credential(ctx, attempt) {
                return Err(self.on_client_credential(ctx, attempt).await);
            }
            return Ok(ByteStream::from_chunks([bytes]));
        }
        if !renewable {
            let why = if is_oauth {
                "upstream rejected its token (401) and it has no refresh token"
            } else {
                "upstream rejected its API key (401)"
            };
            manager.mark_credential_rejected(account.index(), why);
        }
        ctx.refuse(Refusal { account: account.clone(), status: 401, verification: None });
        let then = if attempt.recheck { "returning the pool retry-after" } else { "failing over to another account" };
        console_error!("[TeamRouter] 401 on \"{}\"; {then}{said}", attempt.shown());
        Err(self.unless_gone(ctx, plan.spent()))
    }

    // ── 200 ──────────────────────────────────────────────────

    /// Look for a failure at the head of a stream, when there is something to do about one: an account to hop to, or a
    /// round left (`streamFailover`). `Ok` is the stream to relay.
    async fn failed_inside(
        &self,
        ctx: &mut ForwardContext,
        attempt: &Attempt<'_>,
        status: u16,
        body: ByteStream,
    ) -> std::result::Result<ByteStream, Step> {
        let policy = ctx.stream_failover;
        let account = attempt.account;
        let may_hop = ctx.stream_failure_hops < policy.hops && attempt.may_retry();
        let alternate = if may_hop { ctx.alternate(self.manager, Some(account)) } else { None };
        let may_retry = ctx.stream_failure_retries < policy.retries;
        if alternate.is_none() && !may_retry {
            return Ok(body);
        }
        let peeked = peek_stream_failure(body, resolve_stream_peek_bounds()).await;
        let Some(code) = peeked.failure_code else {
            // Holding the head back took time.
            return if self.res.client_gone() { Err(ctx.client_left()) } else { Ok(peeked.body) };
        };
        let name = attempt.name();
        let still_open = |a: &AccountRef| !self.manager.is_paused(a.index(), now_ms());
        if let Some(alternate) = alternate.filter(still_open) {
            drop(peeked.body);
            ctx.stream_failure_hops += 1.0;
            console_log!(
                "[TeamRouter] Stream failed inside a {status} on \"{name}\" ({code}) — failing over once to \"{}\"",
                alternate.name()
            );
            return Err(self.hop(ctx, attempt, alternate));
        }
        if may_retry {
            drop(peeked.body);
            ctx.stream_failure_retries += 1.0;
            ctx.stream_failure_hops = 0.0;
            console_log!(
                "[TeamRouter] Stream failed inside a {status} on \"{name}\" ({code}) with its hops spent — retrying in {}s (retry {} of {})",
                policy.retry_delay_ms / 1000.0,
                ctx.stream_failure_retries,
                policy.retries
            );
            self.wait_for_retry(ctx, policy.retry_delay_ms).await;
            if self.res.client_gone() {
                return Err(ctx.client_left());
            }
            ctx.forget_recoverable_failures();
            return Err(attempt.plan.anew());
        }
        if self.res.client_gone() { Err(ctx.client_left()) } else { Ok(peeked.body) }
    }

    /// The headers of the answer for the client.
    fn response_headers(
        &self,
        ctx: &ForwardContext,
        attempt: &Attempt<'_>,
        head: &Head,
        content_type: Option<&str>,
    ) -> Headers {
        let mut headers = relayable_headers(&head.headers, ctx.strip_overage);
        if let Some(content_type) = content_type {
            headers.set("content-type", content_type);
        }
        // An error gets neither: `allowed` would be a verdict the proxy never made.
        if attempt.recheck || head.status >= 400 {
            return headers;
        }
        if ctx.synthesize_quota && !head.limits.names().any(|n| n.starts_with("anthropic-ratelimit-unified-")) {
            let stated = attempt.account.with(|a| backend_quota_headers(a.quota.backend.as_ref(), now_ms()));
            for (name, value) in stated.iter() {
                headers.set(name, value);
            }
        }
        // Rotation cannot move a pinned request, so its warnings are real.
        if ctx.pool_quota
            && !ctx.is_pinned()
            && let Some(pool) =
                self.manager.pool_quota_readings(attempt.account, ctx.model(), ctx.advisor_model(), ctx.provider)
        {
            pool_quota_headers(&mut headers, &pool);
        }
        headers
    }

    /// Hand the answer to the client. An error is a connection that failed on the way.
    async fn relay(
        &self,
        ctx: &mut ForwardContext,
        attempt: &mut Attempt<'_>,
        head: &Head,
        body: ByteStream,
        content_type: String,
        stream_assumed: bool,
    ) -> Result<()> {
        let (manager, res, account, status) = (self.manager, self.res, attempt.account, head.status);
        if let Some(log) = attempt.log.open() {
            log.write(&format!(
                "\n\n=== RESPONSE {status} ===\n{}",
                crate::server::request_logs::format_headers(&head.headers)
            ));
        }
        ctx.outcome.status = Some(status);
        ctx.outcome.upstream_request_id = head.headers.get("request-id").map(str::to_string);
        let is_answer = head.non_retryable || is_answer(status);
        res.write_head(status, self.response_headers(ctx, attempt, head, stream_assumed.then_some(&content_type)));
        // No attempt can follow: the bodies need not wait for the end of the answer.
        self.body.take();
        attempt.log.outgoing.body.take();
        // A stay is confirmed only now, with no attempt behind it.
        if status < 400 {
            manager.confirm_stay(account, attempt.resting, ctx.pin_key(), Some(ctx.provider));
        }

        let recorder = &ctx.recorder;
        let on_usage = |input: f64, output: f64| recorder.on_usage(input, output);
        let (pin_key, thread) = (ctx.pin_key(), &ctx.thread);
        let on_message = |id: &str| {
            if let Some(thread) = thread {
                manager.record_thread_message(pin_key, id, thread.continues.as_deref());
            }
        };
        let booked = &ctx.booked;
        let on_totals = |usage: &Value| booked.borrow_mut().book(usage);
        let sink = UsageSink {
            manager,
            account,
            pin_key,
            model: ctx.model(),
            on_usage: Some(&on_usage),
            on_message: Some(&on_message),
            on_totals: Some(&on_totals),
        };

        // An event stream goes through as it arrives. Any other answer is held whole for its usage and the log, up to
        // the limit; one past it is no completion, and the rest of it goes through unread.
        let is_streaming = content_type.contains("text/event-stream");
        let (stream, scanned) = if is_streaming {
            (body, true)
        } else {
            let idle_ms = account.with(resolve_held_answer_idle_timeout);
            match hold_body_within(body, resolve_buffered_response_limit(), idle_ms).await? {
                Held::Whole(bytes) => {
                    extract_usage_from_body(&bytes, sink);
                    if status >= 400
                        && bytes.len() as f64 <= ERROR_BODY_INSPECTION_LIMIT
                        && is_json_content_type(Some(&content_type))
                    {
                        ctx.outcome.error_type = upstream_error_type(&bytes);
                    }
                    if let Some(log) = attempt.log.open() {
                        log.body("RESPONSE BODY", bytes.clone(), Some(&content_type));
                    }
                    attempt.log.close();
                    res.end_with(bytes);
                    ctx.outcome.delivered = is_answer;
                    if is_answer {
                        self.served(ctx, attempt, status);
                    }
                    return Ok(());
                }
                Held::Larger(rest) => {
                    console_log!(
                        "[TeamRouter] A {status} answer from \"{}\" is larger than {}; relaying it as it arrives instead of holding it",
                        attempt.shown(),
                        buffered_response_limit_label()
                    );
                    (rest, false)
                }
            }
        };
        let mut body_log =
            attempt.log.open().and_then(|log| log.body_writer("RESPONSE BODY (streamed)", Some(&content_type)));
        let failure = stream_response(stream, res, body_log.as_mut(), scanned.then_some(sink)).await?;
        drop(body_log);
        attempt.log.close();
        // A stream that died never gets here, so it is not marked as delivered.
        if res.client_gone() {
            ctx.outcome.abandoned = true;
        } else {
            ctx.outcome.delivered = is_answer && !failure.as_deref().is_some_and(is_provider_failure);
        }
        // Not after a failure of any kind the stream reported, even past some output.
        if ctx.outcome.delivered && failure.is_none() {
            self.served(ctx, attempt, status);
        }
        Ok(())
    }

    /// A whole completion proves that the organization, the plan and the family allow this account.
    fn served(&self, ctx: &ForwardContext, attempt: &Attempt<'_>, status: u16) {
        if !(200..300).contains(&status) || !is_completion_path(&classification_path(&self.req.url)) {
            return;
        }
        let (manager, account, epochs) = (self.manager, attempt.account, attempt.epochs);
        manager.clear_entitlement_denied(account, epochs.entitlement);
        manager.clear_model_denied(account, ctx.model(), epochs.model_denial);
        manager.clear_family_refused(account, ctx.model(), epochs.family_refusal);
        manager.clear_family_refused(account, ctx.advisor_model(), epochs.family_refusal);
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn the_waits_on_a_429_come_from_the_environment() {
        let read = |value: Option<&str>| {
            let _env = crate::env::scoped(&[
                ("TEAMCLAUDE_RATE_LIMIT_ABSORB_MAX_SECONDS", value),
                ("TEAMCLAUDE_HEADERLESS_429_RETRY_DELAY_MS", value),
            ]);
            (rate_limit_absorb_max_seconds(), resolve_headerless_429_retry_delay_ms())
        };
        assert_eq!(read(None), (60.0, DEFAULT_HEADERLESS_429_RETRY_DELAY_MS));
        assert_eq!(read(Some("5")), (5.0, 5.0));
        // 0 switches the retry off; as the longest wait it is taken for nothing said.
        assert_eq!(read(Some("0")), (60.0, 0.0));
        for unusable in ["", " ", "soon"] {
            assert_eq!(read(Some(unusable)), (60.0, DEFAULT_HEADERLESS_429_RETRY_DELAY_MS), "{unusable:?}");
        }
        assert_eq!(read(Some("-1")), (-1.0, DEFAULT_HEADERLESS_429_RETRY_DELAY_MS));
    }
}
