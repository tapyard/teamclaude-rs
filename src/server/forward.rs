//! One request against the pool (`src/server.js`, 4780–6426: `forwardRequest`): choose an account, send, and act on the
//! answer until there is one to relay.
//!
//! The sample's function calls itself; here `forward_request` loops over attempts and each step of an attempt says
//! whether another follows (`Step`). What has to outlive an attempt is in `ForwardContext`; nothing reaches the client
//! before the decision about another attempt is final.
//!
//! - `choose.rs`: the account of an attempt, and what happens when there is none;
//! - this file: the request as it goes upstream, admission, sending;
//! - `answers.rs`: what each answer means for the account and the request, and the relay;
//! - `failure.rs`: what a failed connection means.

use std::cell::RefCell;
use std::rc::Rc;

use bytes::Bytes;
use indexmap::IndexSet;
use serde_json::Value;

use super::ProxyContext;
use super::body::{RequestThread, refuses_thread_continue, rewrite_request_body};
use super::listener::{CORRELATION_HEADER, Room};
use super::pins::Pin;
use super::quota_headers::is_overage_header;
use super::refusals::{Refusal, UpstreamAnswer, error_body, respond};
use super::request_logs::{LogLevel, RequestLog, format_headers, open_request_log};
use super::stream::StreamFailover;
use crate::abort::AbortSignal;
use crate::account_manager::{
    AccountManager, AccountRef, AccountSet, AccountStatus, AvailabilityQuery, CapQuery, ObservedGeneration,
    SelectionRequest,
};
use crate::client_usage::UsageRecorder;
use crate::clock::now_ms;
use crate::console_error;
use crate::error::{Error, Result};
use crate::js;
use crate::local_ai::Endpoint;
use crate::oauth::is_token_expired;
use crate::provider::{Provider, apply_auth_headers, default_headers_timeout_for, rewrites_body, upstream_for};
use crate::safe_text::safe_line;
use crate::tool_sanitize::{strip_tool_betas, tool_prefixes_to_strip};
use crate::transport::fetch::FetchResponse;
use crate::transport::{Headers, Parts, Request, Response};
use crate::upstream_fetch::{UpstreamOptions, upstream_fetch};

mod answers;
mod choose;
mod failure;

/// Request headers that belong to the hop to this proxy.
const HOP_BY_HOP_HEADERS: [&str; 9] = [
    "host",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "proxy-authorization",
    "proxy-authenticate",
];

/// Response headers that belong to the hop from the upstream.
const CONNECTION_SPECIFIC_HEADERS: [&str; 8] =
    ["connection", "keep-alive", "transfer-encoding", "upgrade", "proxy-connection", "te", "trailer", "http2-settings"];

pub fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP_HEADERS.contains(&name)
}

pub fn is_connection_specific(name: &str) -> bool {
    CONNECTION_SPECIFIC_HEADERS.contains(&name)
}

/// What a reverse proxy in front of this one adds: about our own hop, and none of an upstream's business.
pub fn is_proxy_forwarded_header(name: &str) -> bool {
    name.starts_with("x-forwarded-") || matches!(name, "x-real-ip" | "forwarded" | "via")
}

/// The client's headers without those of the hop, the usage dimensions, both credentials and `accept-encoding`: the
/// answer is read here, so it has to come plain. Both credentials, since an account sets only its own, and the client's
/// other one would travel to whatever host the account names.
fn upstream_headers(received: &Headers, strip: &IndexSet<String>) -> Headers {
    let mut headers = received.clone();
    headers.retain(|name| {
        !is_hop_by_hop(name)
            && !is_proxy_forwarded_header(name)
            && !matches!(name, "x-api-key" | "authorization" | "accept-encoding")
            && !strip.contains(name)
    });
    headers
}

/// The upstream's headers as the client gets them.
fn relayable_headers(received: &Headers, strip_overage: bool) -> Headers {
    let mut headers = received.clone();
    headers.retain(|name| {
        !is_connection_specific(name)
            && !matches!(name, CORRELATION_HEADER | "content-encoding" | "content-length")
            && !(strip_overage && is_overage_header(name))
    });
    headers
}

/// The usage of the answers, as the history and the activity row take it.
#[derive(Clone, Debug, Default)]
pub struct Booked {
    /// The usage block of the attempt that answered.
    pub cache_usage: Option<Value>,
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

impl Booked {
    pub fn book(&mut self, usage: &Value) {
        let count = |key: &str| usage[key].as_f64().unwrap_or(0.0);
        self.input = count("input_tokens");
        self.cache_read = count("cache_read_input_tokens");
        self.cache_write = count("cache_creation_input_tokens");
        self.output = count("output_tokens");
        self.cache_usage = Some(usage.clone());
    }
}

/// How the request ended, for the books.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The serving account's name, or a remark in parentheses.
    pub account: Option<String>,
    pub status: Option<u16>,
    /// Requests sent upstream.
    pub attempts: u32,
    /// The client got an answer it can act on.
    pub delivered: bool,
    /// The client left. Marked where it is seen, never inferred: the proxy cuts connections itself.
    pub abandoned: bool,
    /// The proxy cut the connection.
    pub proxy_closed: bool,
    /// The model the last attempt named upstream.
    pub sent_model: Option<String>,
    pub error_type: Option<String>,
    pub upstream_request_id: Option<String>,
}

/// What the attempts of one request share.
pub struct ForwardContext {
    // Settled when the request was dispatched; a reload applies to later requests.
    pub request_id: u64,
    pub caller_request_id: String,
    pub provider: Provider,
    pub model: Option<String>,
    pub advisor_model: Option<String>,
    pub stream_requested: bool,
    pub fleet_message_threads: bool,
    pub pin_key: Option<String>,
    pub thread: Option<RequestThread>,
    pub recorder: UsageRecorder,
    /// Request headers that are usage dimensions.
    pub strip_headers: IndexSet<String>,
    pub strip_overage: bool,
    pub synthesize_quota: bool,
    pub pool_quota: bool,
    pub log_level: LogLevel,
    pub log_max_body_bytes: f64,
    pub stream_failover: StreamFailover,
    /// Aborts when the client leaves.
    pub signal: AbortSignal,

    pub pin: Option<Pin>,
    pub outcome: Outcome,
    pub booked: RefCell<Booked>,

    // Accounts, not their places: a removal renumbers the list while the request waits.
    /// Those this request does not go to again.
    pub tried: AccountSet,
    /// Those a rollover moved the request away from.
    pub rolled_off: AccountSet,
    /// Those whose token was refreshed for this request after a 401.
    pub reauthed: AccountSet,
    pub refusals: Vec<Refusal>,
    pub entitlement_denied: AccountSet,
    /// Those whose expired token could not be renewed.
    pub unrenewed: AccountSet,

    /// Where the next attempt goes, past selection: a detour that leaves the pool's cursor alone.
    pub hop_to: Option<AccountRef>,
    /// The same for the one attempt that asks again after a family refusal.
    pub recheck_to: Option<AccountRef>,
    pub credits_rechecked: bool,
    pub credits_refusal: Option<UpstreamAnswer>,
    pub credits_refused: AccountSet,
    /// The accounts held back until the rest is dry are open to this request.
    pub reserve_open: bool,
    pub reset_redeem_tried: bool,
    pub waited_for_exhausted: bool,
    pub hold_budget_ms: f64,
    pub rate_limit_hopped: bool,
    /// Both accounts of that hop leave from one address.
    pub rate_limit_hop_shared_exit: bool,
    pub request_scoped_retried: bool,
    pub server_error_hopped: bool,
    pub stream_failure_hops: f64,
    pub stream_failure_retries: f64,
    /// Upstream's 400 about the model and its content type.
    pub model_unsupported: Option<(Bytes, Option<String>)>,
}

impl ForwardContext {
    /// A request of `provider` that nothing has happened to yet; the caller sets what it knows.
    pub fn new(provider: Provider, model: Option<String>, signal: AbortSignal) -> Self {
        Self {
            request_id: 0,
            caller_request_id: String::new(),
            provider,
            model,
            advisor_model: None,
            stream_requested: false,
            fleet_message_threads: false,
            pin_key: None,
            thread: None,
            recorder: UsageRecorder::default(),
            strip_headers: IndexSet::new(),
            strip_overage: false,
            synthesize_quota: false,
            pool_quota: false,
            log_level: LogLevel::Off,
            log_max_body_bytes: 0.0,
            stream_failover: StreamFailover::default(),
            signal,
            pin: None,
            outcome: Outcome::default(),
            booked: RefCell::default(),
            tried: AccountSet::default(),
            rolled_off: AccountSet::default(),
            reauthed: AccountSet::default(),
            refusals: Vec::new(),
            entitlement_denied: AccountSet::default(),
            unrenewed: AccountSet::default(),
            hop_to: None,
            recheck_to: None,
            credits_rechecked: false,
            credits_refusal: None,
            credits_refused: AccountSet::default(),
            reserve_open: false,
            reset_redeem_tried: false,
            waited_for_exhausted: false,
            hold_budget_ms: 0.0,
            rate_limit_hopped: false,
            rate_limit_hop_shared_exit: false,
            request_scoped_retried: false,
            server_error_hopped: false,
            stream_failure_hops: 0.0,
            stream_failure_retries: 0.0,
            model_unsupported: None,
        }
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub fn advisor_model(&self) -> Option<&str> {
        self.advisor_model.as_deref()
    }

    pub fn pin_key(&self) -> Option<&str> {
        self.pin_key.as_deref()
    }

    pub fn is_pinned(&self) -> bool {
        self.pin.is_some()
    }

    /// Pinned to one account, or to API keys: such a pin moves for billing only.
    fn is_pinned_to_one(&self) -> bool {
        self.pin.as_ref().is_some_and(|pin| !pin.is_subscription_list())
    }

    fn refuse(&mut self, refusal: Refusal) {
        self.tried.insert(&refusal.account);
        match self.refusals.iter_mut().find(|r| r.account == refusal.account) {
            Some(known) => {
                known.status = refusal.status;
                known.verification = refusal.verification.or(known.verification.take());
            }
            None => self.refusals.push(refusal),
        }
    }

    /// Before a wait is followed by another attempt: forget the failures that waiting can cure. A refused account and
    /// one whose token could not be renewed stay out, and the reserve closes again.
    fn forget_recoverable_failures(&mut self) {
        self.reserve_open = false;
        let (refusals, unrenewed) = (&self.refusals, &self.unrenewed);
        self.tried.retain(|a| refusals.iter().any(|r| r.account == *a) || unrenewed.contains(a));
    }

    /// What this request asks of selection now.
    fn selection(&self) -> SelectionRequest {
        SelectionRequest {
            exclude: self.tried.indices(),
            model: self.model.clone(),
            advisor_model: self.advisor_model.clone(),
            session_id: self.pin_key.clone(),
            provider: self.provider,
            reserve: self.reserve_open,
        }
    }

    /// An account to hop to from `from`. The accounts a rollover moved the request off are out too: hopping back would
    /// undo that decision.
    fn alternate(&self, manager: &AccountManager, from: Option<&AccountRef>) -> Option<AccountRef> {
        let mut request = self.selection();
        request.exclude.extend(self.rolled_off.iter().chain(from).map(AccountRef::index));
        manager.pick_alternate(&request).filter(|a| !manager.is_paused(a.index(), now_ms()))
    }

    fn client_left(&mut self) -> Step {
        self.outcome.abandoned = true;
        Step::Done
    }
}

/// What follows an attempt, or a part of one.
enum Step {
    /// The request is answered, or nobody is left to answer.
    Done,
    Again(Plan),
}

/// How the next attempt starts.
#[derive(Clone, Copy)]
struct Plan {
    /// Attempts spent from the budget, which is the number of accounts.
    retries: usize,
    /// Whether it dials through sx.org.
    via_sx: bool,
}

impl Plan {
    /// Another attempt that costs nothing from the budget, since nothing was sent.
    fn free(self) -> Step {
        Step::Again(self)
    }

    /// Another attempt.
    fn spent(self) -> Step {
        Step::Again(Self { retries: self.retries + 1, ..self })
    }

    /// Another attempt with the budget whole again, after a wait that something else bounds.
    fn anew(self) -> Step {
        Step::Again(Self { retries: 0, ..self })
    }
}

/// The request and where it goes: the same for every attempt.
struct Forward<'a> {
    server: &'a Rc<ProxyContext>,
    manager: &'a Rc<AccountManager>,
    req: &'a Request,
    res: &'a Response,
    /// As it came: each attempt rewrites it for its own account. Let go of once the answer is on its way to the client:
    /// no attempt can follow, and a stream runs for minutes.
    body: RefCell<Bytes>,
}

/// Forward the request and answer it.
pub(super) async fn forward_request(
    server: &Rc<ProxyContext>,
    req: &Request,
    res: &Response,
    body: Bytes,
    ctx: &mut ForwardContext,
) {
    let forward = Forward { server, manager: &server.manager, req, res, body: body.into() };
    let mut plan = Plan { retries: 0, via_sx: server.sx.as_ref().is_some_and(|sx| sx.use_by_default()) };
    while let Step::Again(next) = forward.attempt(ctx, plan).await {
        plan = next;
    }
}

/// The account of one attempt and how it was come by.
struct Chosen {
    account: AccountRef,
    /// The one request that asks again after a family refusal.
    recheck: bool,
    /// What the pool rested on when selection ran; see `confirm_stay`.
    resting: Option<ObservedGeneration>,
}

/// What goes upstream.
struct Outgoing {
    url: String,
    headers: Headers,
    /// Let go of with `Forward::body`, with which it shares what the rewrites left alone, and the room its own bytes
    /// take when they are many.
    body: RefCell<(Parts, Option<Room>)>,
    local: Option<Endpoint>,
}

/// The account counts as busy until the answer has ended; see `begin_activity`.
struct Busy<'a>(&'a AccountManager, &'a AccountRef);

impl<'a> Busy<'a> {
    fn begin(manager: &'a AccountManager, account: &'a AccountRef) -> Self {
        manager.begin_activity(account.index());
        Self(manager, account)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.end_activity(self.1.index());
    }
}

/// A slot taken with `admit`, given back when dropped.
struct Slot<'a> {
    manager: &'a AccountManager,
    account: &'a AccountRef,
    held: bool,
}

impl Slot<'_> {
    /// The load the account was running at.
    fn give_back(mut self, successful: bool) -> f64 {
        self.held = false;
        self.manager.release(self.account.index(), successful).unwrap_or(0.0)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if self.held {
            self.manager.release(self.account.index(), false);
        }
    }
}

/// The holds of the account as the request was sent: an answer about an older state changes nothing.
#[derive(Clone, Copy)]
struct Epochs {
    entitlement: u64,
    model_denial: u64,
    family_refusal: u64,
}

/// One attempt from its sending on.
struct Attempt<'a> {
    account: &'a AccountRef,
    recheck: bool,
    resting: Option<&'a ObservedGeneration>,
    plan: Plan,
    /// How many attempts the budget has.
    budget: usize,
    epochs: Epochs,
    log: AttemptLog<'a>,
}

impl Attempt<'_> {
    fn may_retry(&self) -> bool {
        self.plan.retries < self.budget
    }

    fn name(&self) -> String {
        self.account.name()
    }

    /// The name for a line that upstream or the client had no part in wording.
    fn shown(&self) -> String {
        safe_line(&self.account.name(), 64)
    }
}

/// The log file of an attempt, opened by the first thing written to it: an attempt that is only retried leaves none.
struct AttemptLog<'a> {
    forward: &'a Forward<'a>,
    outgoing: &'a Outgoing,
    /// `None` when nothing is logged.
    settings: Option<(LogLevel, f64)>,
    title: String,
    log: Option<RequestLog>,
}

impl AttemptLog<'_> {
    /// The log, with the request written to it.
    fn open(&mut self) -> Option<&RequestLog> {
        if self.log.is_none() {
            let (dir, (level, max_body_bytes)) = self.forward.server.log_dir.as_deref().zip(self.settings)?;
            let log = open_request_log(dir, level, max_body_bytes);
            let mut headers = self.outgoing.headers.clone();
            for (name, shown) in [("x-api-key", 15), ("authorization", 20)] {
                if let Some(value) = headers.get(name).filter(|v| !v.is_empty()) {
                    let masked = format!("{}...", js::utf16_slice(value, 0, shown));
                    headers.set(name, masked);
                }
            }
            let (method, received) = (&self.forward.req.method, self.forward.body.borrow());
            let sent = self.outgoing.body.borrow().0.clone();
            log.write(&format!("{}\n{method} {}\n{}", self.title, self.outgoing.url, format_headers(&headers)));
            if !sent.is_just(&received) {
                log.write(&format!(
                    "\n(body rewritten by the proxy before sending: {} → {} bytes; the upstream copy follows)",
                    received.len(),
                    sent.len()
                ));
            }
            if !sent.is_empty() {
                log.body("REQUEST BODY", sent, self.forward.req.headers.get("content-type"));
            }
            self.log = Some(log);
        }
        self.log.as_ref()
    }

    /// Nothing more is written.
    fn close(&mut self) {
        self.log = None;
        self.settings = None;
    }
}

impl Forward<'_> {
    async fn attempt(&self, ctx: &mut ForwardContext, plan: Plan) -> Step {
        let budget = self.manager.accounts.borrow().len();
        let chosen = match self.choose(ctx, plan).await {
            Ok(chosen) => chosen,
            Err(step) => return step,
        };
        let account = &chosen.account;
        let name = account.name();
        ctx.outcome.account = Some(name.clone());
        self.manager.record_session(ctx.pin_key(), account.index(), ctx.model());
        if let Some(tell) = self.server.hooks.on_request_routed.get() {
            tell(ctx.request_id, &super::ActivityInfo { account: Some(name), ..Default::default() });
        }

        // Not cut short when the client leaves: a refresh token is spent once.
        self.manager.ensure_token_fresh(account.index(), false).await;
        if let Some(step) = self.not_ready(ctx, plan, budget, account) {
            return step;
        }
        let local = match self.local_endpoint(ctx, account).await {
            Ok(local) => local,
            Err(step) => return step,
        };
        if self.refuse_thread(ctx, account) {
            return Step::Done;
        }
        let outgoing = self.outgoing(ctx, account, local);

        // Paces requests onto an account just switched to. A slot is held only until the head of the answer.
        if !self.manager.admit(account.index(), || self.res.client_gone()).await {
            return ctx.client_left();
        }
        if account.index() < 0 {
            // Removed during the wait: no slot was taken.
            return self.account_left(ctx, plan, account);
        }
        let slot = Slot { manager: self.manager, account, held: true };
        let _busy = Busy::begin(self.manager, account);
        if let Some(step) = self.barred_meanwhile(ctx, plan, budget, &chosen) {
            return step;
        }

        ctx.outcome.attempts += 1;
        // These belong to the attempt that answers.
        ctx.booked.borrow_mut().cache_usage = None;
        ctx.outcome.upstream_request_id = None;
        ctx.outcome.error_type = None;
        let log = AttemptLog {
            forward: self,
            outgoing: &outgoing,
            settings: (ctx.log_level != LogLevel::Off).then_some((ctx.log_level, ctx.log_max_body_bytes)),
            title: format!(
                "=== REQUEST (account: {}, retry: {}, attempt: {}, request: {}, caller: {}) ===",
                account.name(),
                plan.retries,
                ctx.outcome.attempts,
                ctx.request_id,
                safe_line(&ctx.caller_request_id, crate::safe_text::SAFE_LINE_MAX)
            ),
            log: None,
        };
        let mut attempt = Attempt {
            account,
            recheck: chosen.recheck,
            resting: chosen.resting.as_ref(),
            plan,
            budget,
            epochs: account.with(|a| Epochs {
                entitlement: a.entitlement_epoch,
                model_denial: a.model_denial_epoch,
                family_refusal: a.family_refusal_epoch,
            }),
            log,
        };
        let sent = self.send(ctx, account, &outgoing, plan.via_sx).await;
        let load = slot.give_back(sent.as_ref().is_ok_and(|answer| answer.status < 400));
        let outcome = match sent {
            Ok(upstream) => self.answered(ctx, &mut attempt, upstream, load).await,
            Err(err) => Err(err),
        };
        match outcome {
            Ok(step) => step,
            Err(err) => self.failed(ctx, &mut attempt, &err),
        }
    }

    /// The account was removed while the request waited, and nothing was sent. A pin that names it alone names nobody
    /// now; any other request selects again.
    fn account_left(&self, ctx: &mut ForwardContext, plan: Plan, account: &AccountRef) -> Step {
        if ctx.is_pinned_to_one() {
            ctx.respond_pin_gone(self.res);
            return Step::Done;
        }
        ctx.tried.insert(account);
        plan.free()
    }

    /// What the refresh showed that keeps the request off the account.
    fn not_ready(&self, ctx: &mut ForwardContext, plan: Plan, budget: usize, account: &AccountRef) -> Option<Step> {
        if account.index() < 0 {
            return Some(self.account_left(ctx, plan, account));
        }
        let may_retry = plan.retries < budget;
        if account.borrow().status == AccountStatus::Error && may_retry {
            ctx.tried.insert(account);
            return Some(plan.spent());
        }
        // An expired token is not sent: its 401 would force a refresh that fails the same way.
        let expired = account.with(|a| {
            a.kind == "oauth"
                && a.refresh_token.as_deref().is_some_and(|t| !t.is_empty())
                && a.upstream.is_none()
                && is_token_expired(a.expires_at)
        });
        if expired {
            ctx.unrenewed.insert(account);
            ctx.tried.insert(account);
            console_error!(
                "[TeamClaude] Account \"{}\": token expired and not renewed; not sending it upstream",
                safe_line(&account.name(), 64)
            );
            if !ctx.is_pinned_to_one() && may_retry {
                return Some(plan.spent());
            }
            ctx.respond_unrenewed(self.res);
            return Some(Step::Done);
        }
        // The refresh found the account's proxy down; the request would leave through the same one.
        if !ctx.is_pinned() && may_retry && self.manager.is_routing_down(account.index(), now_ms()) {
            ctx.tried.insert(account);
            return Some(plan.spent());
        }
        None
    }

    /// The managed local instance, started when it is not running. An account of it was chosen because the model goes
    /// there, so when it cannot be had nobody else would serve the request.
    async fn local_endpoint(
        &self,
        ctx: &mut ForwardContext,
        account: &AccountRef,
    ) -> std::result::Result<Option<Endpoint>, Step> {
        if !account.borrow().local_ai {
            return Ok(None);
        }
        let local_ai = self.server.hooks.local_ai.borrow().clone();
        let running = match local_ai {
            Some(local_ai) => local_ai.ensure_running().await,
            None => Err(Error::new("local AI is not set up on this server")),
        };
        running.map(Some).map_err(|err| {
            if !self.res.headers_sent() && !self.res.client_gone() {
                ctx.outcome.status = Some(503);
                ctx.outcome.delivered = true;
                let message = format!(
                    "Local AI (account \"{}\") is not available: {}",
                    safe_line(&account.name(), 64),
                    safe_line(&err.message, 300)
                );
                respond(self.res, 503, None, &error_body("api_error", &message));
            }
            Step::Done
        })
    }

    /// Refuse to continue a message thread on an upstream that keeps none. Before a slot is taken, and after the session
    /// was recorded: the whole conversation the client sends next lands on this account and its cache.
    fn refuse_thread(&self, ctx: &mut ForwardContext, account: &AccountRef) -> bool {
        let refuses = account.with(|a| {
            let upstream = Some(self.server.upstream.as_str());
            refuses_thread_continue(&self.body.borrow(), a, &self.req.url, upstream, ctx.fleet_message_threads)
        });
        if !refuses || self.res.headers_sent() || self.res.client_gone() {
            return false;
        }
        ctx.outcome.status = Some(400);
        ctx.outcome.delivered = true;
        // Once per account: the client stops sending threads for that model anyway.
        if !account.update(|a| std::mem::replace(&mut a.thread_refusal_reported, true)) {
            let at =
                if account.borrow().upstream.is_some() { "on the account" } else { "at the top level of the config" };
            console_error!(
                "[TeamClaude] {}: refusing message-thread continues (this upstream keeps no thread state; set \"messageThreads\": true {at} if it does)",
                safe_line(&account.name(), 64)
            );
        }
        let message = "thread: this upstream does not keep thread state; resend the conversation";
        let mut body = error_body("invalid_request_error", message);
        // Read by the client as "no more threads for this model", not as "try this turn again".
        body["error"]["details"] = serde_json::json!({"error_code": "thread_unsupported_request"});
        self.res.write_head(400, [("content-type", "application/json"), ("x-should-retry", "false")]);
        self.res.end_with(js::stringify(&body));
        true
    }

    fn outgoing(&self, ctx: &mut ForwardContext, account: &AccountRef, local: Option<Endpoint>) -> Outgoing {
        let mut headers = upstream_headers(&self.req.headers, &ctx.strip_headers);
        let a = account.borrow();
        apply_auth_headers(&mut headers, &*a);
        if let Some(local) = &local {
            headers.remove("authorization");
            headers.set("x-api-key", local.key.as_str());
        }
        let base = match &local {
            Some(local) => local.url.clone(),
            None => upstream_for(&*a, Some(&self.server.upstream)),
        };
        let content_type = self.req.headers.get("content-type");
        let received = self.body.borrow().clone();
        let body = rewrite_request_body(received.clone(), &a, &self.req.url, content_type);
        let room = self.server.large_bodies.note(body.apart_from(&received));
        // The beta that enables a tool goes with the tool.
        if rewrites_body(&*a) {
            strip_tool_betas(&mut headers, &tool_prefixes_to_strip(&a.strip_request_fields));
        }
        // Read now, so that a reload during the answer does not change what it is priced at.
        let mapped = ctx.model().and_then(|model| a.model_map.get(model)).and_then(Value::as_str);
        ctx.outcome.sent_model = mapped.map(str::to_string).or_else(|| ctx.model.clone());
        if self.is_bodiless() {
            // The body is not sent, so its length must not be either.
            headers.remove("content-length");
        } else if !body.is_just(&received) {
            headers.set("content-length", body.len().to_string());
        }
        Outgoing { url: format!("{base}{}", self.req.url), headers, body: (body, room).into(), local }
    }

    fn is_bodiless(&self) -> bool {
        matches!(self.req.method.as_str(), "GET" | "HEAD")
    }

    /// Whether another request, or a reading, has put the account out of reach while this one waited for its slot.
    /// Nothing was sent, so only the entitlement check, which any number of requests can meet, counts as a retry.
    fn barred_meanwhile(&self, ctx: &mut ForwardContext, plan: Plan, budget: usize, chosen: &Chosen) -> Option<Step> {
        let (manager, account) = (self.manager, &chosen.account);
        let pinned = ctx.is_pinned();
        if !pinned && plan.retries < budget && manager.is_entitlement_denied(account.index()) {
            ctx.tried.insert(account);
            return Some(plan.spent());
        }
        let (model, advisor) = (ctx.model(), ctx.advisor_model());
        let walks_list = ctx.pin.as_ref().is_some_and(Pin::is_subscription_list);
        let query = AvailabilityQuery { named: true, ..AvailabilityQuery::default() };
        let barred =
            manager.cap_bars(account, model, advisor, CapQuery { pinned, recheck_family: chosen.recheck }).is_some()
                || (!pinned && account.borrow().status == AccountStatus::Error)
                || (walks_list
                    && matches!(
                        manager.unavailable_reason_for(account, model, advisor, query),
                        Some("throttled" | "upstream-rejected")
                    ))
                || (chosen.recheck && !self.can_recheck_family(ctx, account))
                || (!pinned && manager.is_billing_rejected(account.index(), now_ms()));
        barred.then(|| {
            ctx.tried.insert(account);
            plan.free()
        })
    }

    async fn send(
        &self,
        ctx: &ForwardContext,
        account: &AccountRef,
        outgoing: &Outgoing,
        via_sx: bool,
    ) -> Result<FetchResponse> {
        /// A local model may be loaded from the disk inside the request that names it first.
        const LOCAL_AI_HEADERS_TIMEOUT_MS: f64 = 30.0 * 60_000.0;
        let local = outgoing.local.is_some();
        let options = UpstreamOptions {
            method: self.req.method.clone(),
            headers: outgoing.headers.clone(),
            body: (!self.is_bodiless()).then(|| outgoing.body.borrow().0.clone()),
            signal: Some(ctx.signal.clone()),
            // The account's own proxy, on every attempt with it; sx.org does not apply to it then.
            routing: account.with(|a| a.routing.clone()).filter(|_| !local),
            // Straight to this machine: a proxy would carry the instance's key off it.
            direct: local,
            default_headers_timeout_ms: if local {
                Some(LOCAL_AI_HEADERS_TIMEOUT_MS)
            } else {
                account.with(default_headers_timeout_for)
            },
            ..UpstreamOptions::default()
        };
        upstream_fetch(&outgoing.url, options, self.server.sx.as_ref(), via_sx).await
    }
}

#[cfg(test)]
pub(super) mod tests;
