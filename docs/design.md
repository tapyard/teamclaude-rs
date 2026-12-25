# Design of teamrouter-rs

How the Node program is laid out in Rust, and what the modules rely on. How to work on the code is in
[development.md](development.md), the deliberate differences in [differences.md](differences.md). Line ranges refer to the
original's `src/` at commit `6d327ce` of the [DZamataev fork](https://github.com/DZamataev/teamclaude) (TeamClaude 1.1.34);
[development.md](development.md#the-original) says how to get that copy.

## 1. Runtime

- One crate: the library `teamrouter` and the program `teamrouter` (`src/main.rs`). Up to 0.1.0 both were called `teamclaude`; the
  file works under any name (`brand.rs` has both).
- A single-threaded `tokio::runtime::LocalRuntime`. `spawn_local` works anywhere, no `LocalSet` is needed, there are no `Send`
  bounds. Nobody changes state between two `await`s, the same guarantee as in JS. JS promises run in the order of the microtask
  queue and tokio tasks promise no such order: where the original relies on it, the order is set explicitly.
- Blocking work (DNS, request logs, RSA generation) goes to `tokio::task::spawn_blocking`, at most four threads, of which DNS
  takes at most two. Writes of the config, the state and the quota series each have a thread per write: a queue for the pool does
  not hold them up. Short reads and writes of files that the original does synchronously happen right in the loop.
- Release build: `opt-level 3`, LTO, one codegen unit, static musl. The allocator is musl's.

## 2. Ownership and borrowing

- Shared state is `Rc`. `AccountManager` lives in an `Rc<AccountManager>`, its methods take `&self` (the waiting ones
  `self: &Rc<Self>`), and each field has its own `Cell` or `RefCell`. There is deliberately no `RefCell<AccountManager>`
  wrapper: callbacks (`onAccountError`, saving a token) re-enter the manager.
- An account is an `AccountRef` (`Rc<RefCell<Account>>`), compared by identity, like JS objects. Read with `a.with(|a| …)`,
  change with `a.update(|a| …)`. **From inside the closure, call neither the manager nor functions that take the same account**:
  many of the original's "reading" methods write (`_clearExpiredQuotas` is called from `_isAvailable`). Copy the numbers you
  need out first.
- `a.borrow()` gives a snapshot (`AccountView`), not a lock: a change made while the snapshot is held goes through in a release
  build (the snapshot stays as it was), and in a debug build fails with a clear message (`expect_unread`). So a "reader that
  sometimes writes" does not bring a request down, and tests find such places. Inside `update`, the same account must not be read
  through another `AccountRef`.
- A place in the list is `index: i64`, −1 after removal. Across an `await` carry the `AccountRef`, not the index; `ctx.tried`
  and similar sets are `AccountSet`.
- The list of accounts, while it is walked and methods are called, is a copy: `manager.list()`.
- The config is `LiveConfig = Rc<RefCell<Value>>`: one object, read again for every request; a reload changes it in place.
- Never hold a `RefCell` borrow across an `await` (clippy's `await_holding_refcell_ref` catches only the explicit form).

## 3. Numbers, strings, JSON

- Numbers that came from JSON, headers, the environment and `Date.now()` are `f64`; absence (`null`/`undefined`) is `Option`.
  Own counters are integers. Time is `f64`, epoch milliseconds. Polymorphic config fields (`switchThreshold`, `maxUsage`,
  `modelMap`) stay `Value`.
- `js::stringify`/`stringify_indent` is the only way to write JSON (`serde_json::to_string` gives `1.0` and another order).
  Read with `js::parse`, `js::parse_bytes`. `value["a"]["b"]` is `value?.a?.b`; `.get()` tells `undefined` from `null`.
- A trap: `json!(1) != json!(1.0)`. Compare numbers with `as_f64()` or `js::value::deep_equal`.
- `js::{truthy, number_of, string_of, parse_number, parse_int, parse_float, to_fixed, round, to_string}`,
  `js::number::{to_exponential, to_locale_string}`, `js::date::*` (parsing, ISO, local time by `TZ`),
  `js::string::*` (`trim`, `utf16_len`, `utf16_slice`, `pad_*`, latin1, base64 "like Buffer"), `encode_uri_component`.
- `regex-lite` is for simple patterns; it has no `\p{…}`, see `safe_text::is_control_like`.

## 4. Errors

There is one type, `error::Error`, a JS error object: `name`, `message`, `code`, `status`, `answered`, `cause`, `errors`,
`extra`. The fields are accessed directly: `err.message`, `err.is("ECONNRESET")`, `err.name == "AbortError"`. Texts and codes
are Node's (`Error::fs`, `Error::connect`, `Error::syscall`); the codes, `TEAMCLAUDE_*` as in the original, are constants next to whoever creates
them. `ConfigOpError` and other classes are `with_name`. `Error` is cloneable (a shared result of several waiters).
`process.exit(n)` deep inside a command is: print, and return `Err(Error::exit(n))`.

Clippy forbids `unwrap`/`expect` outside tests. A panic in a request handler cuts only its own connection; the crash handler
(`crash_log.rs`) writes the file and ends the process for a panic outside handlers, like `uncaughtException`.

## 5. Time, cancellation, console, environment

- `clock`: `now_ms()`, `monotonic_ms()`, `sleep`, `with_timeout`, `set_timeout`, `set_interval` (the timer lives without a
  handle, `clear()` stops it). Tests use `clock::freeze(ms)` or `clock::follow_tokio(ms)`.
- `abort::{AbortController, AbortSignal}` where the original passes a `signal`. Elsewhere, cancelling is dropping the future.
- `Response::departure_signal(reason)` signals that the client left (`requestAbort` in `server.js`).
- `console_log!`, `console_error!`, `console_warn!`; `console::replace` swaps the functions and returns the former ones (TUI,
  activity log, holding output back until the TUI starts). Do not keep `console::current()` for later: the function is looked up
  on each call.
- `env::var` instead of `std::env`; `brand::env_var("NAME")` is the pair `TEAMROUTER_`/`TEAMCLAUDE_`.
- `crypto`: random bytes, UUID, SHA-256, base64url, constant-time comparison.

## 6. HTTP

The `transport` layer has Node's shapes; hyper is not visible outside it.

- **Server** (`transport::server`): `Server::new(Rc<dyn Handler>, ServerOptions)`, `listen`, `close` (accepts no new
  connections, closes idle ones, lets busy ones answer), `close_all_connections`, `closed().await`,
  `serve(io, info, Protocol)` to hand in a ready connection (MITM). A handler is a task of its own and outlives a client that
  left.
- **`Request`**: `method`, a mutable `url`, `headers`, `authority` (h2; pseudo-headers are not in `headers`), `socket`,
  `tc_client`, `body`, `read_body()`, `destroy()`.
- **`Response`** (cloneable): `set_header`, `write_head`, `write(..).await` waits for `drain`, `false` means there is no client;
  `push`, `end`, `end_with`, `send_json`, `destroy`, `headers_sent`, `writable_ended`, `client_gone`, `closed().await`. The
  HTTP/1 head leaves with the first bytes of the body, as in Node. If all copies are dropped without `end`, the connection is
  cut. For tests there is `Response::detached()`.
- **`Headers`**: names are lower case, in the order they appeared, repeats follow Node's rules, values are latin1 strings.
- **`ByteStream`** is `ReadableStream`: `next()`, `bytes()`, `text()`, `json()`, `preceded_by` (give back what was read),
  `channel()` for tests; cancelling is `drop`. Exactly as much is read as is asked for.
- **Upgrade and CONNECT**: `Handler::upgrade`/`connect` receive `Handshake { request, socket }`; the handler writes the status
  line (`socket.write_text`, `socket.refuse("403 Forbidden")`). Splicing is `transport::io::splice`.
- **Request parsing** (`transport::framing`) is stricter than hyper and equal to Node: 400 for an unknown method, for
  `Transfer-Encoding` together with `Content-Length`, for a repeat of either, and for a bare LF. The time limit for receiving a
  request is 408 after 90 s for the head and 330 s for the whole request; waiting for the answer and the answer itself are not
  limited.
- **Client** (`transport::client`): the length always equals the body that is sent; TCP keepalive is on for sockets;
  `request(ClientRequest)`; `Agent::Pool` reuses connections, `Agent::Once` opens one per request (tunnels). A body that was not
  read to the end closes the connection. On 101 there is `response.upgrade`.
- **`transport::fetch::fetch`** is the global `fetch` (redirects, `TypeError: fetch failed` with a `cause`); tests use
  `override_fetch`. **`upstream_fetch`** is the forwarding path (admission, header timeout, the account's own proxy, sx, the
  global proxy); **`proxy_fetch`** is for service calls (OAuth, profile, quotas).
- **TLS** (`transport::tls`): rustls with ring, Mozilla roots and `NODE_EXTRA_CA_CERTS`; `accept` for MITM reports ALPN and SNI.
  Certificates are in `x509.rs` (issuing, and `Certificate` in place of `X509Certificate`).
- DNS: `transport::net::lookup`, `connect`; tests use `override_lookup`, and forbidding addresses is
  `forward_target::guarded_lookup`.

## 7. Callbacks

The `hooks` object is `server::Hooks`: fields `Hook<dyn Fn…>` are empty until set, and are set after the server is created. An
asynchronous hook returns `LocalBoxFuture<'static, Result<…>>`. Call them outside any borrow:
`if let Some(f) = hooks.reload.get() { f().await? }`. The original's injectable functions (`refreshFn`, `probeFn`, `log`) are
`Rc<dyn Fn…>` fields with the real implementation as the default. An operation shared by several waiters (`_refreshPromise`) is
`futures_util::future::Shared<LocalBoxFuture<…>>`.

## 8. Module map

The module `src/x-y.js` is `src/x_y.rs`; `src/usage/*` and `src/deploy/*` are directories of the same names. `dashboard.js` and
`dashboard-login.js` are left out, `types.js` is `error.rs`. Large files are split:

| Rust | Lines of the original |
|---|---|
| **`account_manager/`** | **`account-manager.js`** |
| `mod.rs` | 1000–1210: structure, constructor |
| `account.rs` | 36–950: account fields, normalising a config entry |
| `thresholds.rs` | 1212–1514: thresholds and caps |
| `ramp.rs` | 525–601, 1516–1628, 1775–1875: storm control, pauses, saving bindings |
| `holds.rs` | 340–400, 1879–2245: holds after refusals |
| `select.rs` | 2246–2430, 2622–3060: `getActiveAccount`, exclusions, `_select` |
| `sessions.rs` | 3060–3245, 3489–3780, 3903–4040: choosing for a session, advice |
| `adaptive.rs` | 3249–3480, 3782–3900: distribution modes |
| `fallback.rs` | 1631–1770, 2443–2620, 4223–4500: extra usage, probes, episodes |
| `availability.rs` | 4068–4220, 4501–4810: `unavailableReason`, `eligibility` |
| `draining.rs` | 4815–4985: draining sessions and cordon |
| `routes.rs` | 4043–4065, 4990–5100, 6001–6195: routes, cursors, pins |
| `expiry.rs` | 5104–5995: expiry pressure, rollover |
| `sweep.rs` | 6197–6455: expired windows |
| `reset_switch.rs` | 6459–6970: moving after a reset, the best of the available |
| `readings.rs` | 402–446, 6976–7240, 7507–7845: quota readings |
| `activity.rs` | 7243–7505: activity, outside spend, tokens |
| `tokens.rs` | 7848–8440: token refresh, adding and removing |
| `persist.rs` | 230–400, 8446–8550: state on disk |
| `status.rs`, `forecasts.rs` | 8551–8765, 8786–8905 |
| `shutdown.rs` | 8908–9027 |
| **`server/`** | **`server.js`** |
| `mod.rs` | 919–957, 1845–1956: `ProxyContext`, `create_proxy_server` |
| `auth.rs` | 594–917, 1958–2028: keys, loopback, checks against web pages |
| `control.rs` | 958–1843: control checks and routes |
| `pins.rs` | 2045–2205 |
| `listener.rs` | 2399–3365: `createProxyRequestListener` |
| `forward.rs` | 4780–6426: `forwardRequest` |
| `stream.rs` | 4306–4545, 6428–6795: the stream, usage accounting, a refusal inside a 200 |
| `body.rs` | 6797–7040 |
| `retry.rs`, `refusals.rs` | 7020–7191; 4059–4305, 4545–4705 |
| `errors.rs` | 126–433, 2207–2232, 3991–4056 |
| `quota_headers.rs` | 435–592 |
| `relay.rs`, `upgrade.rs` | 2234–2456, 3370–3464, 3656–3751, 4720–4778; 3466–3654 |
| `request_logs.rs` | 3754–3985 |
| **`cli/`** | **`index.js`** |
| `mod.rs`, `help.rs` | 225–395; 3786–4015 |
| `server_command/` | 397–1340: `mod` (start and stop), `reload`, `credentials`, `hooks`, `activity`, `title`, `sign_in` |
| `login.rs`, `env_run.rs` | 125–133, 1342–1805, 4017–4222; 1807–2046 |
| `status.rs`, `switch.rs`, `surface.rs` | 2048–2213; 2235–2414; 2416–2546 |
| `accounts.rs`, `settings.rs` | 2548–2808; 173–201, 2810–3185 |
| `callback.rs`, `account_ops.rs` | 81–131, 218–223, 3187–3366; 158–216, 3368–3784 |
| `helpers.rs` | 4224–4431 |
| **`tui/`** | **`tui.js`** |
| `mod.rs` | 902–1240: the class, start, stop, the log |
| `text.rs`, `columns.rs` | 32–275; 277–900 |
| `input.rs`, `actions.rs` | 1243–1445, 1706–2001; 1798–1930, 2003–2133, 2249–2280, 2544–2780 |
| `settings.rs`, `routes.rs` | 1443–1705, 1732–1800, 2279–2535, 3874–3990; 3991–4270 |
| `resets.rs`, `render.rs`, `rows.rs` | 875–898, 2134–2247, 3107–3165; 2781–3520, 3852–3873, 4271–4343; 3521–3850 |

Own modules with no counterpart in the original: `js/` (including `json_error`, the texts of `JSON.parse` errors), `exit` (in
place of `process.on('exit')`), `control_client` (the commands' requests to a running server), `transport/`, `clock`, `console`, `env`, `error`, `abort`, `crypto`.

`updater.rs` is the one place where the behaviour is the port's own on purpose: it takes new versions from crates.io instead of
npm. The decisions are in [release.md](release.md).

`forwardRequest` in the original is recursive; in Rust it is a loop over attempts with a `ForwardContext` (`ctx`), where
`return forwardRequest(…)` becomes `continue`. Fields of `ctx` that live for one attempt are declared inside the loop.

## 9. State of the port

Everything is ported except the web dashboard (section 12). Every deliberate difference in behaviour is listed in
[differences.md](differences.md).

## 10. Tests

- Unit tests sit next to the code; `#[tokio::test(flavor = "local")]` when a loop is needed. Tests through the whole program are
  in `tests/`.
- One support library serves both cases: `tests/support/` (`crate::support` or `mod support`).
  `FakeUpstream::start(|req| Reply::sse()…)` is a scripted provider (`chunk`, `event`, `wait(&gate)`, `stall`, `reset`,
  `close`); `RawClient`, `get`, `post` are a byte-level client; `ConnectProxy`, `Socks5Proxy`, `Socks4Proxy`; `TempDir`,
  `TempHome`; `spawn_server` is the real program on its own port; `spawn::run` is a CLI command; `Gate`, `within`, `eventually`,
  `closed_port`, `pass_time`.
- Unit tests do not see the real environment at all (except `PATH`, `TMPDIR`); variables are set with `env::scoped`. Child
  processes get a clean one.
- `console::capture()` collects output. Shared state is in `thread_local!`; each test has its own thread.
- `start_paused = true` cannot be used with real sockets: a stopped clock jumps to the nearest timer while the thread waits for
  the network. For a stretch without network there is `support::pass_time`.
- To change the original's module-global settings (`import('…?queue-test')`), create an object with others:
  `UpstreamClient::from_env()`.

## 11. Order of porting

The port was done in packages of files that do not overlap, in the order below. The size is the original's lines of code without
comments. It is kept as a map of what depends on what.

| Package | Contents | Lines | Needs |
|---|---|---|---|
| **A** Request body and price | `model`, `conversation`, `account_uuid_rewrite`, `tool_pair_sanitize`, `tool_sanitize`, `cache_control_sanitize`, `content_block_sanitize`, `responses_usage`, `usage_label`, `billing_error`, `json_format_stream`, `request_log`, `anthropic_pricing`, `anthropic_cost_report`, `api_credit`, `client_usage`, `compact_before_switch`, `oauth_usage`, `egress_guard`, `event_loop_monitor`, `early_log`, `crash_log`, `osc`, `terminal_title`, `claude_env` | 2300 | — |
| **B** Sessions, forecast, history | `session_tracker`, `session_pins`, `session_advice`, `session_titles`, `adaptive_distribution`, `outside_spend`, `band_decision`, `rollover`, `forecast`, `fleet_forecast`, `quota_series`, `quota_summary`, `codex_quota`, `codex_reset_policy`, `reset_readings`, `usage/` | 2550 | — |
| **C** Config and sign-in | `config`, `account_pairing`, `identity`, `refresh_token_expiry`, `ends_at`, `account_refusal`, `oauth`, `codex_auth`, `codex_usage`, `login_flow`, `callback_auth`, `resolve_accounts`, `backend_quota`, `warmup_schedule` | 2880 | — |
| **D** Deployment and installation | `deploy/`, `service`, `updater`, `archive_extract`, `oxinfer_install`, `alias` | 3240 | — |
| **F** AccountManager: data | `account`, `thresholds`, `ramp`, `holds`, `sweep`, `readings`, `activity`, `tokens`, `persist`, `shutdown` | 1900 | A, B, C |
| **G** AccountManager: selection | `select`, `sessions`, `adaptive`, `fallback`, `availability`, `draining`, `routes`, `expiry`, `reset_switch`, `status`, `forecasts`; `test-helpers/routing-*.js` (another 3700 lines of models for property checks) | 2170 | F |
| **J** Background services | `credential_sync`, `prober`, `warmer`, `claude_resets`, `codex_reset_credits`, `reset_actions`, `sync_accounts`, `local_ai` | 3190 | F |
| **I** Server: forwarding | `listener`, `forward`, `stream`, `body`, `retry`, `refusals`, `errors`, `quota_headers`, `pins`, `request_logs` | 2200 | G |
| **H** Server: control | `mod`, `auth`, `control`, `relay`, `upgrade`, `mitm`, `cliproxy_api`, `mcp_tools` | 2300 | G |
| **K** CLI | `cli/`, `cli_client`, `claude_code_surface`, `advice_notice_state` | 3520 | H, I, J, L |
| **L** TUI and status | `tui/`, `tui_remote`, `status_renderer` | 3880 | G |

Waves: **A + B + C** → **F + D** → **G + J** → **I + H + L** → **K**.

At the seams:

- F before G: selection calls window sweeping, thresholds and holds, and there are almost no callbacks.
- `config_ops` uses the normalisation from `account_manager/account.rs`, so it is in H; the CLI (K) and `mcp_tools` build on it.

## 12. The dashboard

The addresses `/teamrouter/dashboard` and `/teamrouter/login/*` are unknown and get the ordinary answer for an unknown control
route: 404 `{"error":"unknown teamrouter control route (check the path and the method)"}`. The command `teamrouter dashboard` is
an unknown command, exit code 1.

## Appendix. Which tests belong to which package

A rough assignment by imports: a test file of the original is listed at the latest package without which it cannot run.
Individual cases inside a file often check modules of earlier packages.

- **A: Request body and price** (14): account-uuid-rewrite, api-credit-cycle, cache-control-sanitize, claude-env, content-block-sanitize, early-log, egress-guard, event-loop-monitor, json-format-stream, model, osc, terminal-title, tool-sanitize, usage-limit-cost.
- **B: Sessions, forecast, history** (10): band-decision, codex-reset-policy, conversation, quota-summary-weekly-window, session-tracker, teamclaude-quota-consumer, usage-route-capped, usage-schema-v2, usage-weekly-limit, usage.
- **C: Config and sign-in** (23): backend-quota-kimi, backend-quota-moonshot, backend-quota-nanogpt, backend-quota-zai, codex-auth, codex-login-paste, codex-usage, config-atomic-save, config-first-run-proxy, config-lock-file, config-missing-accounts, crash-log, import-credentials, login-flow, oauth-callback, oauth-login-flow, oauth-parse-code, profile-tier, profile-token-rejection, resolve-accounts, save-disk-entries, token-response, warmup-schedule.
- **D: Deployment and installation** (9): deploy-cli, deploy-git-releases, deploy-layout, deploy-manager, deploy-uninstall, local-ai-archive, local-ai-install, service, updater.
- **F: AccountManager data** (10): account-id, dead-refresh-token, family-bucket-staleness, identity-provider, identity, near-quota-bucket, quota-summary, refresh-429, save-credential-mirroring, token-persist-before-publish.
- **J: Background services** (16): account-max-spend, account-pairing, account-routing-manager, api-credit-cost-report, credential-sync, local-ai-config, per-account-threshold, reload-duplication, reload-keeps-error, reload-refresh-less, reload-removes-absent, reload-then-save, reset-actions, reset-readings, sync-accounts-pairing, sync-removed-in-flight.
- **G: AccountManager selection** (43): account-disable, account-error-recovery, adaptive-distribution, adaptive-five-hour-soft-margin, adaptive-pressure-five-hour, advisor-routing, affinity-persistence, affinity-restart-model, codex-quota, compact-before-switch, even-placement-order, expiry-pressure, expiry-routing-config, fable-retry-keeps-cursor, family-scoped-cursor, load-distribution, per-bucket-threshold, per-model-routing, prefer-soonest-weekly-reset, probe-on-exhaustion, provider-cursor, quota-persistence, quota-probe, quota-series, recent-models, rotation-priority, route-cursor, route-pin, route-target, routing-config-model, scoped-weekly, selection-hardening, session-advice, session-distribution, session-reset-provider, session-reset-race, session-token-accounting, stale-hold-after-signin, status-expired-windows, storm-control, throttle-revalidation, unified-status-family, upstream-header-hardening.
- **I: Server forwarding** (78): account-max-usage, account-pin, activity-cache-usage, activity-error-type, advisor-cap-modes, after-resets, api-credit-local, auth-401-failover, backend-quota-headers, bounded-failover, claude-resets, client-disconnect, client-error-cause, codex-quota-headers, codex-quota-rejection, compact-before-switch-server, conversation-distribution, egress-hold, event-logging-mode, exhausted-message, exhaustion-retry-after, expiry-reclaim, expiry-rollover-server, hold-log-lines, hold-recovered-accounts, hop-keeps-cursor, local-ai-routing, max-usage-paths, message-threads-refusal, message-threads-routing, model-blocklist, no-forward-without-renewal, nonretryable-429, path-dot-segments, pin-list, pinned-provider, pool-quota-headers, privacy-consents-relay, process-unique-request-ids, provider-routing, request-body-cap, request-correlation, request-log-bounds, request-log-sweep, request-scoped-429, responses-usage, safe-text, scope-401-keeps-account, scope-403-client-credential, server-401, server-403, server-429, server-error-paths, server-keepalive, server-log, server-resets, session-id-ingress, session-starved, shutdown-token-barrier, sse-parse-bounds, stream-failure-failover, streaming-usage-merge, strip-request-fields, third-party-backend, third-party-cache-control, third-party-content-blocks, third-party-tools, tool-pair-sanitize, unreachable-upstream, unrenewed-retry-after, upstream-credential-hygiene, upstream-overload, upstream-timeout, usage-attribution, usage-server, usage-sessions, usage-wiring, warmer.
- **H: Server control, MITM, MCP** (56): account-release, account-remove, activity-entries, artifact-frame-relay, bind-host-check, brand-rename, chatgpt-passthrough, client-key-scope-quota, client-key-scope, client-usage, cliproxy-api, codex-model-limits, config-ops, connect-auth, connect-error-message, control-csrf, control-route-404, dns-rebinding, http-forward-proxy, local-ai-server, mcp-endpoint, mcp-protocol, mcp-servers-relay, mcp-tools, mitm-alpn, mitm-drain, mitm-integration, mitm-pin, mitm-provider-hosts, mitm-proxy-key-bearer, mitm-upgrade-host, mitm, oauth-client-credential, oauth-usage, overage-headers, quota-endpoint, quota-seen-at, remote-control-bridge-relay, remote-control-relay, reverse-proxy-loopback, server-account-controls, server-auth, server-drain, server-login, server-reload, server-switch, server-threshold, session-advice-endpoint, subscription-switch, upgrade-attribution, upgrade-auth, upgrade-response-head, upgrade-target, upstream-error-classification, usage-route, usage-weekly-limit-server.
- **L: TUI and status** (66): account-cordon, account-ends-at, account-refusal, activity-effort, activity-log-mode, adaptive-pressure, api-credit-display, api-credit-redaction, apikey-401-cooldown, backend-quota, billing-error, billing-hold, claude-banked-resets, claude-session-window, codex-model-unsupported, codex-reset-credits, credits-required-failover, entitlement-quarantine, entitlement-reason, error-reason, expiry-rollover, extra-usage-contract, extra-usage-fallback, fleet-forecast, forecast, long-lived-account, manual-switch-priority, outside-spend, profile-recheck, refresh-account-on-hold, refresh-token-expiry, session-pin, session-titles, spend-warning, status-renderer, subscription-fallback-status, switch-threshold, tui-account-crossing, tui-account-order, tui-account-proxy, tui-account-sort, tui-accounts, tui-bar, tui-credit-row, tui-current-marker, tui-display-width, tui-error-reason, tui-frame-window, tui-header-version, tui-hostile-input, tui-login-panel, tui-login, tui-name-column, tui-paint-nonblocking, tui-provider-column, tui-remote, tui-reorder, tui-repaint, tui-resets, tui-route-selection, tui-routes, tui-row-width, tui-settings, tui-split-panes, unified-status, weekly-gate.
- **K: CLI** (54): account-cordon-server, accounts-no-renew, adaptive-reload, advisor-eligibility, affinity-startup, alias, callback-auth, callback-phishing-warning, claude-code-surface, cli-accounts-providers, cli-atomic-config, cli-client, cli-distribute, cli-ends, cli-env, cli-expiry, cli-import-atomic, cli-login-api-atomic, cli-probe, cli-rename, cli-route, cli-routing, cli-status-pipe, cli-switch, cli-threshold, cli-warmup, codex-reset-strategy, config-entry-ids, control-plane-reload, deploy-launcher, deploy-service, dns-transient, extra-usage-priority, import-pooled-credential, local-ai-e2e, log-after-tui-patch, mcp-e2e, mitm-served-ca, oauth-long-lived, reload-account-fields, reload-account-routing, reload-compact-before-switch, reload-event-logging-blocklist, reload-stream-failover, reload-strip-overage-headers, routing-failover, routing-sx-429, server-drain-shutdown, server-listen-error, server-persists-account-ids, server-warmup-schedule, status-server-version, switch-on-session-reset, usage-history-config.
