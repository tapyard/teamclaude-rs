//! A connection that failed: before an answer, or in the middle of one.

use super::{Attempt, Forward, ForwardContext, Step};
use crate::account_routing::{describe_routing, is_routing_failure};
use crate::clock::now_ms;
use crate::error::Error;
use crate::js;
use crate::safe_text::safe_line;
use crate::server::errors::{describe_connect_error, is_transient_upstream_error};
use crate::server::listener::CLIENT_GONE;
use crate::server::refusals::answer;
use crate::transport::parse_url;
use crate::upstream_fetch::UPSTREAM_OVERLOADED;
use crate::{console_error, console_log};

/// The host of an upstream; ports and paths do not make another host.
fn host_of(url: &str) -> String {
    parse_url(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.to_string())
}

impl Forward<'_> {
    pub(super) fn failed(&self, ctx: &mut ForwardContext, attempt: &mut Attempt<'_>, err: &Error) -> Step {
        let (manager, res, account) = (self.manager, self.res, attempt.account);
        let name = attempt.name();
        let client_left = err.is(CLIENT_GONE);
        let overloaded = err.is(UPSTREAM_OVERLOADED);
        if client_left {
            console_log!("[TeamRouter] Client disconnected while waiting on \"{name}\" — upstream request cancelled");
        } else if overloaded {
            console_error!(
                "[TeamRouter] Upstream admission queue full ({}) — 503 to the client, no account rotation",
                describe_connect_error(err)
            );
        } else if is_routing_failure(err) {
            // Held out briefly, so that the requests behind this one do not each pay for the same failed connection.
            let hold = manager
                .mark_routing_failed(account.index(), None)
                .map(|until| format!("; out of rotation for {}s", js::round((until - now_ms()) / 1000.0).max(1.0)))
                .unwrap_or_default();
            let proxy = account.with(|a| a.routing.as_ref().map(describe_routing));
            // The message itself: its cause is a bare socket error that does not mention a proxy.
            console_error!(
                "[TeamRouter] Routing proxy failed for account \"{}\" ({}): {}{hold}",
                attempt.shown(),
                proxy.filter(|p| !p.is_empty()).unwrap_or_else(|| "routing".into()),
                safe_line(&err.message, 300)
            );
        } else {
            console_error!("[TeamRouter] Upstream error (account \"{name}\"): {}", describe_connect_error(err));
        }
        if let Some(log) = attempt.log.open() {
            log.write(&format!("\n\n=== ERROR ===\n{}", err.stack()));
        }
        attempt.log.close();

        if client_left {
            ctx.outcome.status = Some(499);
            return ctx.client_left();
        }
        if overloaded {
            // The proxy is saturated, not the account: every other would wait in the same queue, and the row does not go
            // to an account the request never reached.
            ctx.outcome.status = Some(503);
            ctx.outcome.account = Some("(upstream queue full)".into());
            answer(res, 503, Some(1.0), "overloaded_error", "Proxy upstream queue is full; retry shortly.");
            return Step::Done;
        }
        if attempt.recheck && !res.headers_sent() {
            manager.defer_family_recheck(account, &[ctx.model(), ctx.advisor_model()]);
            return attempt.plan.spent();
        }

        // A dead socket or a host that is down for everybody: cut the connection and the client retries. In the middle of
        // an answer nothing else is possible anyway.
        if is_transient_upstream_error(err, self.other_host_available(ctx, attempt)) {
            ctx.outcome.proxy_closed = true;
            res.destroy();
            return Step::Done;
        }
        // Whatever else failed says nothing about the credential, so the account sits out this request only.
        if attempt.may_retry() && !res.headers_sent() {
            ctx.tried.insert(account);
            return attempt.plan.spent();
        }
        ctx.outcome.status = Some(502);
        if !res.headers_sent() {
            // Generic on purpose: the error names upstream hosts, and that is for the operator's log.
            answer(res, 502, None, "proxy_error", "Upstream error; see the proxy log");
        } else if !res.writable_ended() {
            ctx.outcome.proxy_closed = true;
            res.destroy();
        }
        Step::Done
    }

    /// Whether failing over would dial another host: some account this request has not tried could serve it there. The
    /// advisor does not count, since selection sets it aside when it must. For a pin, always: its next attempt ends with
    /// the plain answer that the pinned account is unavailable, which is better than a cut connection.
    fn other_host_available(&self, ctx: &ForwardContext, attempt: &Attempt<'_>) -> bool {
        if ctx.is_pinned() {
            return true;
        }
        let configured = &self.server.upstream;
        let host = |upstream: Option<&str>| host_of(upstream.unwrap_or(configured));
        let here = attempt.account.with(|a| host(a.upstream.as_deref()));
        self.manager.list().iter().any(|a| {
            a != attempt.account
                && !ctx.tried.contains(a)
                && a.with(|a| host(a.upstream.as_deref())) != here
                && self.manager.is_available(a, ctx.model(), None)
        })
    }
}
