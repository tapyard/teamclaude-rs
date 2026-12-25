//! `teamrouter help` (`src/index.js`, 3786–4015).
//!
//! The text is the sample's under the new name, without the `dashboard` command (not ported) and with crates.io in the place of npm.

use crate::config::{get_config_path, get_crash_log_path};
use crate::console_log;

const HELP: &str = r#"TeamRouter - Multi-account Claude proxy

Usage: teamrouter [command] [options]

Commands:
  server              Start the proxy server (default; --headless to skip the TUI)
  import              Import credentials from Claude Code
  login               OAuth login via browser (over SSH: copy/paste, as --token)
  login --token       OAuth login via copy/paste (no local callback; for headless/remote)
  login --long-lived --name <name>
                      Copy/paste login for a one-year token, as claude setup-token
                      makes: inference only, never refreshed, no usage reads
  login --codex       Codex (ChatGPT) login via browser; on a terminal the address
                      the browser lands on can be pasted instead (--no-browser)
  login --api         Add an API key account (a last resort by default:
                      --priority <n> to place it, 0 = level with the rest)
  env [--mitm|--no-mitm]
                      Print export lines to point Claude Code at the proxy, for
                      'eval "$(teamrouter env)"'. MITM forward-proxy unless the
                      config's defaultClientMode is "base-url"; a flag decides
                      per call. Handy for agent multiplexers that spawn claude
                      themselves instead of via 'teamrouter run'
  run [--no-mitm] [--auto-fallback] [-- args...]
                      Run Claude Code through the proxy (errors if it's down,
                      unless --auto-fallback launches claude directly instead).
                      Routes via an HTTPS forward proxy + local CA by default, so
                      even hardcoded api.anthropic.com endpoints are intercepted;
                      --no-mitm uses base-URL routing only. Set TC_ACCT to pin
                      the session to one account (see Environment below)
  alias               Print a shell alias so plain 'claude' routes via the proxy
                      (--install to write it to your shell rc; --uninstall to remove)
  service <sub>       Run the proxy as a user service that starts at login and
                      restarts on its own: install | uninstall | status | print
                      (LaunchAgent on macOS, systemd --user unit on Linux;
                      'print' writes the unit to stdout without touching anything)
  deploy <sub>        Install and operate a boot-persistent Git deployment;
                      run 'teamrouter deploy help' for subcommands
  status [--json]     Show rich proxy/account/probe status (live)
                      Use --color=always|never to control ANSI colors
  attach              Open the live dashboard against a running server; s
                      switches account, R reloads config, q leaves it running
  accounts            List configured accounts (never renews a token; --refresh
                      renews ones about to expire and saves them: offline
                      maintenance, stop the server first; running it beside a
                      live server can race its renewals)
  client <sub>        Manage per-client proxy keys: add | list | rotate | set | remove
  switch [NAME]       Make the running server prefer one account (as 's' in the
                      TUI does); with no NAME, list accounts and mark the current
                      --session [ID] moves only that session ($CLAUDE_CODE_SESSION_ID
                      by default), as does exactly --session [ID] --to NAME (NAME
                      last, verbatim); --session --clear drops its pin; --session
                      alone prints its account and move advice (--json), and
                      --session --stay declines that advice for the cooldown
  statusline          Claude Code status line: reads its JSON on stdin, prints the
                      session's account, weekly usage per account and any move
                      advice; prints a neutral line when the server is down
  stop-hook           Claude Code Stop hook: reads its JSON on stdin, prints a
                      notice when the move advice newly applies (nothing while
                      sessionAdvice is off); never fails the turn
  remove <name>       Remove an account (by name or email; --org to disambiguate)
  disable <name>      Temporarily exclude an account from rotation
  enable <name>       Re-enable a disabled account (also clears a stuck error)
  cordon <name>        Send no new conversations to an account; the ones already
                      on it stay there until they finish (uncordon <name> to end)
  release <name>      Unpin the conversations on an account, leaving it in service;
                      each is placed again on its next request
  priority <name> <n> Set rotation priority (lower = preferred; --first/--last)
  ends <name> <time>  Record when an account stops being usable, so it is spent
                      before then: an ISO date or date-time, or epoch ms; a date
                      alone is the start of that day, local time (--clear to unset)
  rename <name> <new> Rename an account, updating the routes that list it
  route [list|add|rm] Per-model routing: pin model globs to specific accounts
                      (add <name> --match "<glob>" [--accounts "<name>"] [--bucket <b>])
  routing <name> [url|none]
                      Per-account egress proxy: send ALL of one account's
                      traffic (completions, token refresh, quota) through its
                      own proxy — http/socks4/socks4a/socks5/socks5h, optional
                      user:pass@ auth; 'none' clears it (also: login --routing)
  threshold [pct]     Utilization at which rotation leaves an account (1-100);
                      per bucket with 'unified7d=90', and '=default' drops one
  distribute [on|off|adaptive|load]
                      Spread new sessions across equal-priority accounts, each
                      pinned to its own for cache reuse (off by default);
                      'adaptive' concentrates them by remaining weekly credit
                      and load (--scoring burndown|pressure; burndown, the
                      default, ignores reset times); 'load' places each new
                      session on the account that served the fewest requests
                      in the last ten minutes
  expiry [on|off]     Expiry-pressure routing: prefer accounts whose weekly quota
                      is ample and resets soonest (off by default; --tolerance
                      <ratio>, --reclaim-hours <hours>, --no-preempt)
  probe [off|secs]    Opt-in background quota refresh for idle accounts
                      (off by default; reads usage endpoint, spends no quota)
  warmup [off|secs]   Opt-in: keep idle accounts' 5h timers running by sending
                      a minimal claude request to each (spends a little quota)
  warmup reset HH:MM --timezone Area/City
                      Schedule daily warm-up for a target reset in an IANA zone
  warmup rolling HH:MM --timezone Area/City
                      Anchor a continuous five-hour reset cadence in an IANA zone
  api <path>          Call an API endpoint with account credentials
  callback login      Sign this install in to callback.net (prints a URL to
                      approve in a browser, then asks for the code it shows;
                      --no-browser to not open one).
                      While signed in, OAuth account tokens are kept in step
                      with every other signed-in install of yours
  callback status     Show who is signed in to callback.net
  callback sync       Reconcile the running server with the store now
  callback logout     Revoke that session and forget it
  local install       Download oxinfer for local AI (localAI.version), verify
                      its SHA-256 against the GitHub release, and install it
  local status        Show the local AI instance (state, pid, port, version)
  update              Check crates.io for a newer teamrouter and install it
  version             Print the installed version
  help                Show this help

Options:
  --name NAME         Set account name (import/login)
  --routing URL       Per-account egress proxy for the account being added
                      (import/login), e.g. socks5h://alice:s3cret@host:1080 —
                      every connection for it tunnels through this proxy, the
                      sign-in included. Signing in again with --name reuses the
                      routing the account already has; --routing none signs in
                      without a proxy and clears it
  --no-check          Skip the proxy test that --routing and 'routing <url>' run
                      first (for a proxy that is not up yet)
  --org NAME|UUID     Disambiguate when an email spans multiple orgs (remove/priority/api)
  --from PATH         Credentials path (import, default: ~/.claude/.credentials.json;
                      on macOS the default falls back to the Keychain)
  --json JSON         Import from inline JSON (import), e.g.:
                      --json '{"accessToken":"...","refreshToken":"...","expiresAt":1234}'
  --log-to DIR        Log requests/responses to DIR (server, one file per request)
  --activity-log FILE Append TUI activity lines to FILE (server; works in headless mode too)
  --headless          Run the server without the interactive TUI (for backgrounding)
  --no-mitm           (run) skip the forward proxy; route via ANTHROPIC_BASE_URL only
  --auto-fallback     (run) if the proxy is down, launch claude directly instead
                      of erroring out (bypasses the proxy: no rotation)

Environment:
  TC_ACCT             Pin a session to ONE account, bypassing rotation. Works in
                      both modes. Accepts accountUuid, orgUuid,
                      accountUuid/orgUuid, or a display name/email:
                        TC_ACCT=me@example.com teamrouter run
                      A comma list of API-key accounts (TC_ACCT=a,b,c) moves
                      along the list when billing refuses the current one; a
                      list of subscriptions keeps the session to them, in
                      order, moving on when one's quota is spent.
                      Prefer a UUID for anything scripted: display names are
                      rewritten when an email gains a second org. Read by 'run'
                      and 'env', then removed from the environment so it never
                      reaches claude or the tools it spawns. An unknown account
                      is refused rather than silently rotated.
  TEAMROUTER_CONFIG   Path to the config file (default below)
  TEAMROUTER_DISABLE_AUTOUPDATE=1
                      Skip the background self-update check
  Before 0.2.0 this program was called TeamClaude. Every TEAMROUTER_* variable
  is also read as TEAMCLAUDE_*, and the new name wins when both are set. Where
  only a 'teamclaude' is installed, it is this same program: type that.

The server always accepts both base-URL and proxy/CONNECT clients, so instances
launched with and without --no-mitm can share one server.

A running server re-syncs accounts from config on POST /teamrouter/reload
(local only). add/login/enable/disable/priority trigger it automatically.
POST /teamrouter/switch {"account": "<name>"} makes one account the preferred
one, which is what 'teamrouter switch' calls.

MCP endpoint (off by default). With "proxy": { "mcp": "read" } the server
serves its status, quota and settings as MCP tools at /teamrouter/mcp; "full"
adds the tools that change them (switch, enable/disable, priority, remove,
threshold, distribute, probe, warmup, routes, routing, blocked models, client
mode).
Connect Claude Code with:
  claude mcp add --transport http teamrouter http://localhost:3456/teamrouter/mcp
Same gates as the other /teamrouter/ routes. A named client key is served
read-only even in "full" mode: the write tools answer to the shared proxy key
and to local callers. With no proxy key configured, only local callers are served.

CLIProxyAPI-compatible usage API (off by default). With
"proxy": { "cliproxyApi": "read" } a usage dashboard that reads CLIProxyAPI's
management API sees every subscription account: GET /v0/management/auth-files
lists them, and POST /v0/management/api-call answers the Claude and Codex usage
URLs from the quota the server already tracks. Nothing is relayed upstream and
no credential leaves the proxy. The dashboard's management key is the proxy key
(or a client key), sent as Authorization: Bearer.

Upstream proxy. On a host with no direct route to the internet, set
"upstreamProxy": "http://user:pass@host:3128" (or just "host:3128") and every
outbound connection — request forwarding, OAuth login, token refresh, profile
and usage — is CONNECT-tunneled through it, TLS end to end. HTTPS_PROXY /
ALL_PROXY are honored when the config says nothing, NO_PROXY exempts hosts, and
"upstreamProxy": false ignores the environment entirely. Settable live in the
TUI settings screen. Distinct from "proxy" (the local port Claude Code talks to)
and from sx.org (a specific residential-egress provider with its own policy).

Per-account routing. One account can have its own egress proxy instead: set
"routing": "socks5h://user:pass@host:1080" on the account, or run
'teamrouter routing <name> <url>', or pass --routing to login/import. Every
connection for that account — forwarding, token refresh, profile, usage and
quota — tunnels through that proxy with TLS end to end; no other account is
affected, and the account bypasses both the fleet upstream proxy and sx (its
contract is that its traffic never leaves by another path). Schemes: http
(CONNECT), socks4, socks4a, socks5, socks5h — the a/h forms resolve hostnames
at the proxy; optional user:pass@ auth (SOCKS4 takes a username only). A bare
host:port is http. Shown masked in 'accounts', status, and the TUI.
A new URL is tested before it is saved (a tunnel to the account's upstream, no
request sent); --no-check skips that, and 'routing <name> --check' tests the
one an account already has. 'login --name <account>' signs a routed account in
again through the routing it already has. If the proxy goes down, the request
fails over to the next account and the routed one sits out for 30 seconds.

Egress pin (opt-in, off unless configured). Set "egress": { "pin": "auto" } to
hold requests whenever the exit IP is not the pinned one — a VPN that dropped
mid-session otherwise sends the request from an unexpected region, and upstream
answers 403, which Claude Code reports as a dead session and demands a re-login.
"auto" pins whatever address the server sees first; an explicit IP (or a list of
them) pins those. Held requests wait up to holdSeconds (default 120), then get a
503. See config.example.json.

A crates.io or GitHub copy self-updates in the background (once a day, applied
on the next launch). Disable with TEAMROUTER_DISABLE_AUTOUPDATE=1 or
"autoUpdate": false in the config.
"#;

/// `showHelp`.
pub fn show_help() {
    console_log!(
        "{HELP}\nConfig: {} (~/.config/teamrouter.json, or a teamclaude.json that is there already)\nCrash log: {} (server; written when the process dies unexpectedly)\n",
        get_config_path().display(),
        get_crash_log_path().display()
    );
}
