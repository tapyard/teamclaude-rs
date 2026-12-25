# Usage

Running the server, running Claude Code through it, and the full command reference.

## Start the proxy server

```bash
teamrouter server
```

From a TTY this shows the interactive TUI: an account table with session/weekly quota bars and reset countdowns, a real-time activity log, and keyboard controls.

With accounts from two providers (Claude and Codex) and a terminal at least 127 columns wide, the account table is drawn as two panes side by side, one per provider, each titled with its provider. Each pane carries its own `►` current-account marker, because each provider pool keeps its own cursor. The panes are used only when both can draw every quota bar their rows have, so a fleet with per-model bars, route columns or blocked-family tags needs a little more than 127 columns; a narrower terminal keeps the single list, with the provider named in the type column (and still one `►` per provider). A row whose subscription has reported a weekly window and no 5-hour one (some Codex plans, and a Claude Ultra plan once Anthropic has lifted its 5-hour limit; see [Accounts without a 5-hour window](quota.md#accounts-without-a-5-hour-window)) draws the weekly bar alone, at the width of both cells, while the rows beside it keep `Ses` and `Wk`; a list made only of such rows drops the `Ses` column outright. On a terminal too narrow for two bars per row, where the other rows draw only `Ses`, such a row draws `Wk` in that one slot. An account that has not reported yet keeps both cells, and a row keeps them when its 5-hour window merely runs out.

It falls back to plain log output when stdout is not a TTY (e.g. running as a service). Pass `--headless` (or `--no-tui`) to force plain-log mode from a terminal — useful for backgrounding the proxy.

### Running in a container

The repository has a `Dockerfile`; no image is published in a registry. Build it from source, or around a binary made with `scripts/build-release.sh`:

```bash
docker build -t teamrouter .
docker build -t teamrouter --build-arg BINARY=prebuilt .

docker run --rm -it -v "$PWD/data:/data" teamrouter login
docker run -d -p 3456:3456 -v "$PWD/data:/data" teamrouter
```

The config is `/data/teamrouter.json`, or `/data/teamclaude.json` where an installation from before 0.2.0 has left that or files named after it. Mount a **directory** on `/data`, never the single config file: a save replaces the file, which a mount of the file itself refuses with `EBUSY`. The server runs as the owner of the config (or `TEAMROUTER_UID`/`TEAMROUTER_GID`). Without any account it exits, so sign in first. Anything reaching the proxy from outside the container is a non-loopback client and must present `proxy.apiKey` (see [proxy.host](configuration.md#fields)).

### Session titles in the activity log

Claude Code sends `x-claude-code-session-id` with each request, so every activity row belongs to a known
session. With `sessionTitles.enabled` set, the row is labelled with that session's name:

```
 ⠋ 17:42:57  adv-review-rewrite POST /v1/messages (claude-opus-5) → claude@example.com (1.9s...)
 ⠋ 17:42:57  emmy-merge         POST /v1/messages (claude-opus-5) → claude@example.com (0.4s...)
 ⠋ 17:42:57                     POST /v1/messages?beta=true (claude-opus-5) → claude@example.com (1.1s...)
```

The name comes from Claude Code's own files under `~/.claude/projects`, in this order:

1. `<session-id>/custom-title.json`, written by `/rename`.
2. A `custom-title` record in the session transcript, which is the only copy for a session renamed before
   that file existed.
3. An `ai-title` record, the title Claude Code generates. Most sessions have one without a rename.

A session with none of these keeps the first six hex characters of its id. So does a request that carries no
session header: a bare SDK or API client reaches the proxy anonymously, and no file names it.

Each label is read once and re-read at most every 30 seconds, off the render path, so a `/rename` reaches the
log without a restart and no frame waits on the disk. Only a session id shaped like a UUID is looked up, and a
title is printed with its control characters removed, since both arrive from outside the proxy.

This is off by default: it reads the tail of every visible session's transcript, which is further than the
proxy reaches for anything else unless asked. Press **g** → **Session titles** to turn the labels on and off
while the proxy runs. Set `sessionTitles.width` to change the columns the label gets. See
[configuration](configuration.md).

Headless, you can re-sync accounts from the config without a restart by POSTing to the local control endpoint (the equivalent of pressing **R** in the TUI):

```bash
curl -X POST http://localhost:3456/teamrouter/reload
```

The switch threshold has a control endpoint of its own — the same change as `teamrouter threshold 90`:

```bash
curl -X POST http://localhost:3456/teamrouter/threshold \
  -H 'content-type: application/json' -d '{"percent": 90}'
```

It is a setting, not a nudge: the number is written to the config file (under its lock, so an edit the CLI or TUI made meanwhile survives) and the server reloads to apply it. The answer carries the stored ratio and, when one number replaced a per-bucket table, `dropped` names the buckets that went. Per-account `accounts[].switchThreshold` overrides are untouched. A request authenticated with a `proxy.clientKeys` entry is refused with 403 — a client key is a tenant of the proxy, not its operator; the shared `proxy.apiKey` and key-exempt loopback callers are allowed.

You usually don't need to call it directly. `login`, `import`, `enable`, `disable`, `cordon`, `uncordon`, `priority`, `ends`, `route`, `threshold`, `distribute`, `expiry`, `probe` and `warmup` notify a running server themselves.

Control-plane **writes** (`reload`, `switch`, `session-pin`, `session-advice/decline`, `threshold`, `priority`, `disable`, `account-cordon`, `account-release`) are refused when the request carries a browser `Origin` or a cross-site `Sec-Fetch-Site`. Loopback is exempt from the proxy API key so the CLI needs no configuration, but that exemption also covers any web page you happen to visit: a page can POST to `127.0.0.1` cross-origin without a preflight, and while it cannot read the reply, the write would still land. `curl` and the CLI send neither header and are unaffected. Reads (`status`) are not restricted — the same-origin policy already stops a page from seeing the response.

`GET /teamrouter/quota` is the compact read endpoint for status-line integrations. It returns tier-weighted fleet aggregates and the underlying per-account limits; see [Fleet quota endpoint](quota.md#fleet-quota-endpoint).

`GET /teamrouter/session-advice?session=<id>` answers which account one session is on and whether to move it, and `POST /teamrouter/session-advice/decline` holds that advice; see [Session move advice](routing.md#session-move-advice). Both are refused for a client key.

Switching the account by hand has the same headless path — the equivalent of pressing **s** in the TUI and confirming with the default target selected:

```bash
teamrouter switch                 # list accounts, marking the current one
teamrouter switch me@example.com  # make that account the preferred one
teamrouter switch me@example.com --session   # move only the session this runs in
```

`--session [<id>]` moves one session instead of the fleet; see [Move one running session](routing.md#move-one-running-session). `teamrouter switch --session [<id>] --to <account>` does the same with the account last, and must be exactly that: the account is the last word, taken as given even when it starts with `-`, and the id, when given, is the one word between `--session` and `--to`. Anything else with `--to`, a word after the account included (an account name with spaces left unquoted), is an error and pins nothing. With no account, `teamrouter switch --session` prints that session's account, each account's weekly usage, any move advice and its `reason`, and when a move is recommended a `move command: teamrouter switch --session <id> --to <account>` line, the account as one shell word, to run exactly as printed (`--json` prints the raw [session advice](routing.md#session-move-advice), without that line); `teamrouter switch --session --stay` declines the advice for `cooldownMinutes`; `--stay` with an account or `--clear` is a usage error.

Both forms need a running server: the choice is runtime state and is never written to the config, so there is nothing to apply on a later restart. The command wraps `POST /teamrouter/switch` with a `{"account": "<name>"}` body, and the account can be given as its display name, its bare email, its `accountUuid`, its `orgUuid`, or the fully qualified `accountUuid/orgUuid` — the last being the only form that tells apart one email that holds accounts in several orgs. The rotation index is deliberately not accepted — it is array position, so a script pinned to `1` would silently follow a different account after a removal.

As in the TUI, a manual choice takes precedence over the automatic rankings (`priority`, and `preferSoonestWeeklyReset` where it is on) while the account remains available. Model-route allowlists, quota thresholds and account caps still apply; switching does not authorize paid extra usage. Once rotation moves off the account (it filled up, was throttled or disabled), the preference is gone and the rankings apply again; a model-scoped diversion or another provider's traffic does not release it. With `distributeSessions` on, new conversations are placed within the best priority tier and do not read the manual choice, so a switch to an account that a higher-priority account outranks is reported as not taking effect. Among accounts of the top priority, `eligible: true` then means a new conversation can be placed there, not that it will be. The choice is runtime state and is not persisted. A switch onto an account that cannot take traffic at all is still recorded, exactly as in the TUI, but the command says so instead of reporting a clean success:

```text
Switched to "me@example.com"
Warning: "me@example.com" is disabled, so requests will not route to it until that changes.
```

So a switch to an account with `allowExtraUsage: true` holds only while that account is under its switch threshold. Past it, rotation moves to any account that can serve normally, as it does without a switch. The target can still be picked by the exhausted-fleet fallback like any other account, and once rotation has moved away, a later automatic return to the account does not bring the earlier choice back.

With `preferExtraUsage: true` alongside `allowExtraUsage: true` on the target, the switch also keeps traffic on that subscription past its threshold, among the subscriptions the preference would use. It does not widen what may be spent: another subscription that can serve normally still goes first, paid credits still wait for included quota left on any subscription, and an API account with a strictly lower `priority` number still outranks it. Where one of those applies, the switch is reported as not taking effect and rotation proceeds as above. See [Extra-usage fallback](quota.md#extra-usage-fallback).

Taking an account out of rotation, or moving it in the priority order, has a headless path too — the HTTP equivalent of `teamrouter disable` / `enable` and `teamrouter priority --first` / `--last`:

```bash
curl -X POST http://localhost:3456/teamrouter/disable \
  -H 'content-type: application/json' -d '{"account": "me@example.com", "disabled": true}'
curl -X POST http://localhost:3456/teamrouter/priority \
  -H 'content-type: application/json' -d '{"account": "me@example.com", "place": "first"}'
curl -X POST http://localhost:3456/teamrouter/account-cordon \
  -H 'content-type: application/json' -d '{"account": "me@example.com", "cordoned": true}'
curl -X POST http://localhost:3456/teamrouter/account-remove \
  -H 'content-type: application/json' -d '{"account": "me@example.com"}'
```

`POST /teamrouter/priority` takes `{"account", "place": "first" | "last"}` or `{"account", "priority": <integer>}`; `POST /teamrouter/disable` takes `{"account", "disabled": true | false}`; `POST /teamrouter/account-remove` takes `{"account"}` and deletes that entry from the config file (credentials included, with no undo) before reloading the running fleet, like `teamrouter remove`. All of them accept an optional `"org"` (name or uuid) for an email that holds accounts in several orgs — an ambiguous name is refused rather than guessed. Unlike `switch`, these are config **writes**: the change is saved to the config file under the same lock the TUI uses, and the server reloads itself afterwards, so it survives a restart. `place` is relative — `first` lands one below the lowest priority in the fleet, `last` one above the highest — and the reply carries the account as it now stands (`{"ok": true, "name": ..., "priority": ...}`, `{"ok": true, "name": ..., "disabled": ...}`, or `{"ok": true, "name": ..., "removed": true}`), so a caller learns the number it did not choose. `POST /teamrouter/account-cordon` takes `{"account", "cordoned": true | false}` (see [Cordoning one account](#cordoning-one-account)) and answers the same way, plus `remaining`, the conversations still on the account, and `inService`, how many other accounts of its provider are neither disabled nor cordoned. An unknown or ambiguous account, or a priority that is not an integer, is a `400` with the reason; a write that landed but whose reload failed is a `500` that says so, since the file did change. A request authenticated with a `proxy.clientKeys` entry is refused with `403`: a client key is for using the fleet, not for changing which accounts it contains. Use the shared proxy key, or call from the proxy's own machine. (`POST /teamrouter/account-remove` also refuses an unauthenticated non-loopback caller when no proxy key is set.)

### Claude Code status line and Stop hook

Two commands read the JSON Claude Code passes on stdin and answer from the running server. Neither can fail Claude Code: stdin is read for at most a second and 256 KiB, each server read gives up after a second, and both exit 0. They take only the proxy port and key from the config, so a bad egress proxy setting does not stop them.

- `teamrouter statusline`, for `statusLine`, prints one line: the session's account (`(pinned)` for a manual pin), each account's weekly usage, and the move the server advises, if any — `on a | a 90% · b 25% | move to b`, or `pinned account unavailable, move to b` when the session's requests are not forwarded to its pinned account ([`pinned-unavailable`](routing.md#session-move-advice)). Account names are printed on one line, control characters removed. Without the session's account it prints `session unknown | fleet 40% | a 90% · b 25%`; with no server, `teamrouter offline`. With `sessionAdvice` off it still shows the account and usage.
- `teamrouter stop-hook`, for the `Stop` hook, prints a hook answer when the advice newly applies, and nothing otherwise or while `sessionAdvice` is off. An `out-of-band` move is announced once until the advice goes away; a change of destination alone is not announced again. A `pinned-unavailable` pin is announced once per pinned account, and again only after the pin has moved to another account that serves. Nothing is announced for `router-moves`, where the router moves the session itself. Suggested moves use the `teamrouter switch --session --to <account>` form, with the account as one shell word, single-quoted unless it is plain. The word is the name with control characters removed and runs of whitespace collapsed, so for a name that has either the printed command names the cleaned name, which matches no account unless one is called exactly that, and fails. The answer is `{"systemMessage": "…"}`; with `sessionAdvice.ask` on, an `out-of-band` move is `{"decision": "block", "reason": "…"}` instead, asking Claude to offer the user the move or `--stay`. A dead pin is never a `block`, since the turn Claude would continue goes to the same account.

The session id is stdin's `session_id`; when the proxy does not know it, `$CLAUDE_CODE_SESSION_ID` is tried. Whether either equals the `x-claude-code-session-id` header the proxy keys sessions by is not established. Once it has something to remember for a session, the Stop hook keeps a file for it, `<session_id>.json` holding `{"outOfBand", "pinnedAnnounced"}`, in `teamclaude-advice/` under the OS temp directory, created mode `0700`; on POSIX systems a directory with other permissions or another owner is not used. Files are left for the OS's temp cleanup. Both commands read with the proxy key, so they need the shared `proxy.apiKey` or a key-exempt loopback caller, not a client key.

### Install the Claude Code surfaces

The status line, the Stop hook and the `/switch` skill are assets of this repository and are not wired up by installing the program. They read the session advice, so the server must have `sessionAdvice` on.

1. Put the `teamrouter` binary on `PATH`.
2. Link the skill. `claude-code/` is not part of the binary, so link it from a clone:

   ```bash
   mkdir -p ~/.claude/skills
   ln -s <clone>/claude-code/skills/switch ~/.claude/skills/switch
   ```

   The skill is `/switch`, or `/switch <account>` to move the session without being asked.
3. Add the status line and the Stop hook to `~/.claude/settings.json`, merging with what is already there:

   ```json
   {
     "statusLine": { "type": "command", "command": "teamrouter statusline" },
     "hooks": {
       "Stop": [
         { "hooks": [{ "type": "command", "command": "teamrouter stop-hook" }] }
       ]
     }
   }
   ```

4. Turn the advice on in the teamrouter config. A move recommendation also needs `expiryRouting`; the pinned-account-unavailable warning does not.

   ```json
   {
     "sessionAdvice": { "enabled": true },
     "expiryRouting": { "enabled": true }
   }
   ```

   Add `"ask": true` to `sessionAdvice` to have the Stop hook ask Claude to offer the move. See [Session move advice](routing.md#session-move-advice).

The skill's frontmatter, `$ARGUMENTS` substitution, inline `!` command and `allowed-tools` field, and the `statusLine` and `Stop` hook settings shapes, follow the Claude Code docs for [skills](https://code.claude.com/docs/en/skills), [status line](https://code.claude.com/docs/en/statusline) and [hooks](https://code.claude.com/docs/en/hooks). The skill pre-approves only `Bash(teamrouter switch --session *)`, and every command it runs starts that way, with the account last behind `--to`. `/switch <account>` takes everything after the command as one account name (Claude Code substitutes `$ARGUMENTS` as typed, and the skill single-quotes it), so a name with spaces needs no quotes, and an extra word makes a name that matches no account and fails. How Claude Code's permission matcher treats shell operators (`;`, `&&`, `|`, `#`, a substitution) inside a command that starts with that prefix is not verified here.

Checked in a real Claude Code session: the status line shows the session's own account and each account's usage; `/switch` shows the advice and asks, and "stay" is recorded; `/switch <account>` moves the session without a permission prompt, and the status line then marks it as pinned. Not yet checked there: the Stop hook's one-line notice at the end of a turn, accepting a recommended move from `/switch`, and the permission rule's handling of a command with a shell operator in it. To keep the permission prompt on every command, remove `allowed-tools` from the skill.

### TUI keyboard shortcuts

| Key | Action |
| --- | --- |
| `s` | Switch active account (`←`/`→` picks the default account or a specific [route](routing.md#model-routes)) |
| `d` | Enable/disable an account |
| `l` | Sign an account in again (opens on the first account in `error`; not in attach mode). A panel shows the sign-in link, clickable and copied to the clipboard, and takes the pasted answer back, so it works over SSH — see [Signing in again from the TUI](accounts.md#signing-in-again-from-the-tui) |
| `r` | Choose an OAuth Claude or Codex account, then read and spend a [banked reset](accounts.md#reading-and-spending-a-reset-by-hand). Starts on the first account holding one; local TUI only |
| `p` | Refresh quota on all accounts (one-shot probe of the zero-spend usage endpoint) |
| `R` | Reload accounts from config |
| `g` | Settings (threshold, quota probe, quota-bar contents, routing, add/remove/reorder/sort accounts, upstream and account proxies, sx.org) |
| `q` | Quit |

In selection mode, use `j`/`k` or the arrow keys to navigate, `Enter` to confirm, `Esc` to cancel.

In the Resets panel, only held grants are listed; spent grants are hidden. Each row shows the kind in bold, the number left, the limits it clears and its expiry. A held but blocked grant is dimmed, with its reason on the same line. The selected grant alone shows its upstream label below the row, dimmed, and its warnings in yellow. Dates and times are local; expiry is a date more than a day away (with the year only if it differs from this year), or a countdown within a day. An empty list says `no banked resets`. `↑`/`↓` or `j`/`k` choose a held grant, `Enter` shows the spend confirmation and warnings, and `y`/`Y` spends it. Any other key cancels the confirmation. Blocked grants cannot be spent; warnings do not block a manual spend. Opening uses a cached reading up to five minutes old without a request, and the header shows its age (`as of 1m ago`). Claude's quota probe fills this cache from its existing usage request; Codex caches its detail rows. Within the panel, `r` reads again after two minutes, or shows `read 40s ago — wait 80s` without a request. A 429 starts the two-minute wait again; upstream `Retry-After` can extend it. Failed reads keep earlier grants visible with `stale`, their original age and the error, plus `retry in 90s` when upstream gives a retry delay. Without a cached reading, only the error is shown. Grant ids and detail rows stay in memory, never config or saved quota. `Esc`/`q` closes the panel. Spending cannot be undone or cancelled once it starts.

The settings screen is a list, not a set of letter shortcuts: `↑`/`↓` move between rows, `←`/`→` change the value in place (threshold by 1%, probe by 30s, modes cycle), `Enter` opens a row that needs typing or a sub-screen, `Esc` goes back.

**Reorder accounts** opens the account list with the same two pairs of keys and one extra job for them: `↑`/`↓` pick the account, `←`/`→` move *that account* up and down the list, `Enter` or `Esc` goes back. Every move applies as you make it and is written a moment after the keys stop (or on leaving the screen), so there is nothing to confirm and nothing to cancel. An account moves among the accounts of its own provider: a mixed Claude and Codex fleet is drawn grouped by provider, so a move that would cross into the other group does nothing. This is the order the list is **drawn** in and nothing else — rotation order is [`priority`](routing.md#choosing-an-account), which the screen never touches. `teamrouter attach` draws the same order: each account in `/teamrouter/status` carries its `displayOrder` (`null` until it has been placed).

**Sort accounts** chooses what orders the list inside each provider group: **arranged** (your order, above), or the soonest reset of one window — **session reset** (five-hour), **weekly reset**, **S7 reset** or **F7 reset** — which puts the account whose window ends soonest at the top: the quota you lose first if nothing spends it. S7 and F7 read the all-models weekly on an account that has no Sonnet or Fable bucket of its own, since that is the window its Sonnet or Fable use counts against. Accounts with no reading for the window go last (for the session sort, that includes every account with no five-hour window open), and your arrangement breaks ties. A third-party backend sorts by its probed windows, with the monthly one standing in for a weekly reset the plan does not have. The reorder screen always shows the arranged order, because that is the order it edits. `teamrouter attach` reads the same `accountSort` from its own config file.

## Run Claude Code through the proxy

```bash
teamrouter run
```

`run` probes the proxy first. If it's up, Claude Code is routed through it; if it's **not** running, `run` errors out rather than silently bypassing the proxy — which would spend your own quota with no rotation. Pass `--auto-fallback` to launch `claude` directly instead when the proxy is down:

```bash
teamrouter run --auto-fallback
```

Since **1.1.0**, `run` defaults to [MITM forward-proxy mode](proxy-modes.md#mitm-proxy-mode-default) so even hardcoded `api.anthropic.com` endpoints are intercepted. For the previous base-URL-only behavior, pass `--no-mitm` — or set `defaultClientMode: "base-url"` in the config (the **Client mode** row on the TUI settings screen) to make that the default for `run` and `env` alike, with `--mitm` opting back in per launch:

```bash
teamrouter run --no-mitm
```

Arguments after `--` go to `claude`:

```bash
teamrouter run -- --model opus
```

**Claude Code still needs a login of its own.** In both modes the client checks its local login (`~/.claude/.credentials.json`, or the Keychain on macOS) before it sends anything, and the proxy only sees a request once that check passes. The pool's accounts do not stand in for it: they are what the proxy uses upstream, and the two expire independently. The exception is a pool account holding this same login, imported with `teamrouter import` or read through `importFrom`: the two then share it, and whichever renews first ends the other's copy (see [Import from Claude Code](accounts.md#import-from-claude-code)). So a `claude` that exits at once with `Failed to authenticate: OAuth session expired and could not be refreshed` is reporting its own login, not the pool — run `claude auth login` and launch again. `run` prints a hint to that effect when `claude` dies within seconds of launch and the local login is missing or past its expiry.

### Setting the environment yourself

`teamrouter env` prints the same export lines `run` uses:

```bash
eval "$(teamrouter env)"           # MITM: HTTPS_PROXY + NODE_EXTRA_CA_CERTS
eval "$(teamrouter env --no-mitm)" # base-URL: ANTHROPIC_BASE_URL only
eval "$(teamrouter env --mitm)"    # MITM regardless of defaultClientMode
claude
```

Only the export lines go to stdout (so `eval` is safe); a short summary and any hints go to stderr. No `ANTHROPIC_API_KEY` is emitted — loopback clients are exempt from the proxy key gate, and setting it would drop Claude Code out of subscription mode. A remote (non-loopback) client must add the proxy key itself.

**The proxy variables are shell-wide.** In MITM mode the eval exports `HTTPS_PROXY` and friends, and every other tool in that shell — `gh`, `git`, a package manager — follows them to a listener that only speaks to the providers' hosts; in a sandboxed shell that can surface as a synthetic 403 from an unrelated command. If that is your shell, set `defaultClientMode: "base-url"` (the **Client mode** row on the TUI settings screen): `env` then emits `ANTHROPIC_BASE_URL` only and, re-evaluated, unsets the proxy variables an earlier MITM eval left pointing at this proxy, leaving a real corporate proxy alone. `teamrouter run` scopes the variables to the `claude` process either way.

**Your own `NO_PROXY` is kept.** `run` and `env` both set `NO_PROXY=localhost,127.0.0.1,::1` and append whatever the launching shell already had. That matters for local development: a dev server on a name like `app.test` resolves to 127.0.0.1 through a local resolver, and a forward to loopback is refused, so a client that proxied it would get a 403 on every retry. `export NO_PROXY=.test` before the eval (or before `run`) and the launched client gets `localhost,127.0.0.1,::1,.test`. The one entry that is dropped is `*` — it would send `api.anthropic.com` around the proxy as well, silently ending rotation; use `--no-mitm` for a direct launch.

**Using an agent multiplexer or a tool that spawns `claude` itself?** Export this environment in the process that launches those `claude` instances — e.g. `eval "$(teamrouter env)"` in the shell you start the multiplexer from. Every spawned `claude` then gets the same routing (and MITM interception of hardcoded endpoints) without going through `teamrouter run`. The trade-off: `run`'s proxy-up/down guard only applies when you launch via `run`, so start the server before the multiplexer.

### Routing plain `claude` automatically

So you don't have to type `teamrouter run` every time, add a shell alias that sends plain `claude` through the proxy:

```bash
teamrouter alias              # print the alias for your shell
teamrouter alias --install    # or write it to your shell rc (--uninstall to remove)
```

This is an interactive-shell alias — it affects `claude` typed at a prompt, not `claude` spawned by editors or scripts. It's a thin passthrough to `teamrouter run`, which holds the proxy-up/down logic (so it errors when the proxy is down; add `--auto-fallback` to launch claude directly instead).

The Claude Code extension for VS Code starts `claude` itself in its chat panel, so neither the alias nor `run` reaches it there. It takes the proxy settings from its own setting instead: see [VS Code extension](vscode.md). In terminal mode (`claudeCode.useTerminal`) on macOS and Linux, and on Windows in a Git Bash or WSL terminal, it types `claude` into an integrated terminal, where the alias does apply.

## Command reference

```bash
teamrouter login             # Add an account via OAuth (--api for an API key)
teamrouter import            # Import credentials from Claude Code
teamrouter server            # Start the proxy (--headless for plain logs)
teamrouter run               # Run Claude Code through the proxy
teamrouter env               # Print export lines for routing claude yourself
teamrouter alias             # Print/install a `claude` alias that routes via the proxy
teamrouter accounts          # List accounts with subscription tier and token status
teamrouter status            # Show live proxy status (requires running server)
teamrouter attach            # Open the live dashboard against a running server
teamrouter service install   # Run the proxy as a login service (uninstall/status/print)
teamrouter switch [name]     # Prefer an account; no name lists them (needs server)
teamrouter statusline        # Claude Code status line: account, usage, move advice
teamrouter stop-hook         # Claude Code Stop hook: notice when move advice applies
teamrouter remove <name>     # Remove an account (by name or email)
teamrouter disable <name>    # Temporarily exclude an account from rotation
teamrouter enable <name>     # Re-enable it (also clears a stuck error state)
teamrouter cordon <name>      # Send it no new conversations; the ones on it stay
teamrouter uncordon <name>    # Send it new conversations again
teamrouter release <name>     # Unpin the conversations on it; each is placed again on its next request
teamrouter priority <name> 1 # Set rotation priority (lower = preferred)
teamrouter ends <name> 2026-12-01 # The account stops being usable then: spend it first (--clear to unset)
teamrouter rename <name> <new> # Rename an account (and the routes that list it)
teamrouter route list        # Manage per-model routes (add/rm)
teamrouter threshold 90      # Utilization at which rotation leaves an account
teamrouter distribute on     # Spread new sessions across equal-priority accounts
teamrouter distribute adaptive --scoring pressure
                             # Adaptive distribution, placing by expiry pressure
teamrouter expiry on         # Prefer accounts whose weekly quota expires soonest
teamrouter probe 300         # Enable background quota refresh (off by default)
teamrouter warmup 600        # Enable keep-warm (off by default, spends quota)
teamrouter warmup reset 15:30 --timezone Europe/Moscow
                             # Schedule warm-up for a daily target reset
teamrouter warmup rolling 15:30 --timezone Europe/Moscow
                             # Anchor resets at 15:30, then continue every 5h
teamrouter api <path>        # Call an API endpoint with account credentials
teamrouter callback login    # Sign in to callback.net: keep OAuth tokens in step across your installs
teamrouter callback status   # (also: sync, logout) — see docs/accounts.md
teamrouter update            # Install a newer version (see Updating below)
teamrouter version           # Print this version and the original's it reproduces
teamrouter help              # Show all commands
```

`teamrouter status` prints the same picture as the TUI, once, as text. Handy over SSH or in a script; `--json` for machine-readable output. The JSON's `server.version` is the version of TeamClaude the server reproduces (`1.1.34`), since clients compare it with the original's versions. `server.implementation` names this port and the version of the process answering (`{"name": "teamrouter-rs", "version": "0.2.0"}`; 0.1.0 called itself `teamclaude-rs`, and the name is that of the program, whichever package it came in) — read once at startup, so right after an update it still names the old code until the restart, where the installed CLI's `teamrouter version` already names the new one; `server.pid` is that process's id, so a caller can tell which server answered on a port. Each account's shared windows carry the time upstream last stated them, beside the value: `quota.unified5hSeenAt` and `quota.unified7dSeenAt`, in epoch milliseconds, for Claude and Codex accounts alike. Only a response or probe that states that window's utilization moves its stamp; a reset time alone, a failed probe or a model-scoped weekly bucket does not. (A Codex subscription states its only 5-hour window inside a model-named family; that reading is the account's 5-hour value, so it moves the 5-hour stamp.) The stamps survive a restart, and a value restored from a state file written before they existed reads `null` until upstream states it again, so `null` means "age unknown", never "just now".

`teamrouter client` manages the per-client keys under `proxy.clientKeys`. `client add <name> [--scope full|inference] [--weekly-usd <n>] [--note <text>]` generates a 256-bit `tc-...` key, writes it atomically, applies it to a running server, and prints it once as `Key (shown once): …` for transfer to that client. The default scope is `inference` (model API only, no `/teamrouter/*` route); `--scope full` is explicit, for a key that may read status and reload too. `weeklyUsd` is a number from `0.01` to `9000000000` with at most two decimals, and `note` is at most 120 characters without control characters; a bad value, a duplicate name or any other usage error exits 2 without touching the config. The entry written is `{name, key, scope, weeklyUsd?, note?, createdAt}` with `createdAt` in ISO-8601 UTC.

`client list [--json]` prints `NAME  KEY  SCOPE  WEEKLY_USD  SPENT_THIS_WEEK  LAST_USED  CREATED`, masking keys as `tc-xx…last4`; an entry without a `scope` field is a legacy key and reads `full`, and an entry whose key is also `proxy.apiKey` is marked `(shared apiKey)`. `SPENT_THIS_WEEK` (since Monday 00:00 UTC) is `$x.xx` for a key with a limit when the server answers, `—` for a key without one, `refused` when the server reports the limit as invalid (the key is refused), and `?` when no server answers; `LAST_USED` comes from the server's `clients` map and is `?` when it cannot be read. A footnote notes that spend resets at server restart unless `proxy.usageHistory` is on. `--json` emits an array of `{name, keyMasked, scope, weeklyUsd, spentUsd, lastUsed, createdAt, note, sharedApiKey, limitRefused}` with `null` where the value is unknown; an invalid limit carries `spentUsd: null, limitRefused: true`. `--show-keys` no longer reveals anything: it prints `Keys are shown once; use: teamrouter client rotate <name>` and exits 2.

`client rotate <name>` replaces the key, keeps every other field and sets `rotatedAt`; `client set <name> [--scope …] [--weekly-usd <n> | --no-limit] [--note <text> | --no-note]` edits in place; `client remove <name>` removes every key with that name. Rotate and set need exactly one matching entry (an unknown or ambiguous name exits 2; remove keeps its every-entry behaviour). Rotate and remove refuse a key that is also `proxy.apiKey` or that another entry still holds, because that credential would remain valid; the command exits 2 instead of reporting a false revocation. `client remove` is also refused (exit 2) when it would leave neither `proxy.apiKey` nor any usable client key: with no keys the proxy is open to every caller, so set the shared key or add another client key first. Every mutation is saved under the config lock and then applied with a reload. A reload that fails exits 1 and says the change is saved but the running server still uses the old keys and settings until a reload or restart succeeds; after a failed rotate the old key remains accepted until then. Already-open MITM tunnels keep the identity of their CONNECT: a removed or rotated key stops new connections, and restarting the server is what cuts the open ones.

`teamrouter attach` opens the terminal dashboard itself against a server that is already running, which is how you get interactive control back when the proxy runs as a background service. It polls the same status endpoint every second and can do the two things the remote control exposes: `s` switches account, `R` reloads config. Settings editing and the request activity stream stay in the server's own TUI because they need state that only that process has. When contact with the server drops, the header marker turns from `▲` to `▼` and what is on screen is the last snapshot, not the current state.

`teamrouter service install` registers the proxy as a user service that starts at login and restarts on its own — a LaunchAgent on macOS, a `systemd --user` unit on Linux (`uninstall`, `status` and `print` round it out; `print` writes the unit to stdout without touching anything). On macOS the LaunchAgent runs with `ProcessType` `Standard`: the `Background` class it used before carried a QoS clamp that starved the proxy under host contention (status timeouts, seconds of event-loop lag). The unit is only written at install time, so an existing install keeps whatever it was installed with until you re-run `teamrouter service install`. The service `PATH` includes `~/.local/bin` when that directory exists, which is where the native Claude Code installer places `claude`. Keep-warm also checks that directory when `claude` is not on the service `PATH`, so an already-installed service finds the binary without another install.

The unit is `teamrouter.service` (`com.karpeleslab.teamrouter` on macOS, which logs to `~/Library/Logs/teamrouter.log`); a service from before 0.2.0 is [replaced](#the-old-name). Re-running `teamrouter service install` rewrites the unit and restarts the proxy on both platforms, so the proxy also picks up an updated install. What you added to the unit or the LaunchAgent by hand stays: the config path (one in `TEAMROUTER_CONFIG` now takes its place), other variables, arguments after `server --headless`, settings such as `MemoryMax`. The command says which config the service uses when it is not the usual one, what it kept, and what it could not carry over, such as a wrapper in front of the program. To start over without all that, run `teamrouter service uninstall` first. Requests in flight are dropped. On macOS the install waits, up to 30 seconds, until launchd has finished removing the old agent before it loads the new one, and retries a load that launchd refuses with `5: Input/output error` up to twice, after 1 and then 2 seconds. If the load still fails, the proxy is likely not running: once `teamrouter service status` reads `not loaded`, run `teamrouter service install` again.

![teamrouter status output](assets/status-redacted.png)

## The old name

Before 0.2.0 this program was called `teamclaude-rs`, its command `teamclaude`, like the [Node program](https://github.com/KarpelesLab/teamclaude) it is a port of. The new name is in everything you read and in everything that is made anew. What you have under the old name goes on working, until 1.0 at least:

| | Since 0.2.0 | The old name |
|---|---|---|
| Command | `teamrouter` | The program works under any file name. The archives of a release have a link `teamclaude` beside it, and so have the container image and the Nix package. `cargo install teamrouter-rs` installs `teamrouter` alone; [a link](../README.md#coming-from-teamclaude-rs-010) keeps the old command for scripts and hooks |
| Environment | `TEAMROUTER_*` | `TEAMCLAUDE_*` is read too; when both are set, the new one wins |
| [Control routes](#control-routes-under-a-second-name) | `/teamrouter/…` | `/teamclaude/…` answers the same |
| Request headers for [usage dimensions](configuration.md#usage-dimensions) | `x-teamrouter-…` | A configured `x-teamclaude-…` or `x-teamrouter-…` header is read under both names, and neither is sent to the provider |
| Answers | `server.implementation.name` in the status is `teamrouter-rs`; it was `teamclaude-rs` | All the rest is unchanged, since other programs look for it: `x-teamclaude-request-id`, the JSON of the control routes, `serverInfo.name` and the tools of MCP, error codes such as `TEAMCLAUDE_HEADERS_TIMEOUT` |
| Login service | `teamrouter.service`, on macOS `com.karpeleslab.teamrouter` | `teamrouter service install` stops a `teamclaude.service` made by this command, carries over its config path, its drop-ins and what was added to it by hand, and keeps its file as `teamclaude.service.old`. When the new service does not start, the old one is put back as it was, stopped or running. `service status` and `service uninstall` take whichever is there |
| Shell alias | marked `# teamrouter alias`; it calls the program that installed it, by its name where that is the one `PATH` leads to, else by its path | `teamrouter alias --install` replaces a block marked `# teamclaude alias`, `--uninstall` removes either |
| [Git deployment](deployment.md) | unchanged | `/opt/teamclaude`, `teamclaude.service`, `/usr/local/bin/teamclaude`: the Node version has to be able to take over |

**Files.** An installation keeps every file where it is; nothing is moved, copied or renamed.

| File | Which one |
|---|---|
| The config | The path in `TEAMROUTER_CONFIG`, else in `TEAMCLAUDE_CONFIG`, else in `$XDG_CONFIG_HOME` or `~/.config`: `teamrouter.json` when it exists, else `teamclaude.json` when it exists or when files named after it lie there (its state, usage history and so on, the certificates aside), else a new `teamrouter.json`. With both files there, `teamrouter.json` is used and the other is not read; the server and the commands say so |
| State, quota samples, usage history, crash log, callback.net sign-in, local AI, lock | Named after the config, whichever name it has: `<config>.state.json`, `<config>.quota-series.json`, `<config>.usage.db`, `<config>-crash.log`, `<config>.callback.json`, `<config>-local-ai/`, `<config>.json.lock` |
| MITM certificates | `teamclaude-ca.pem`, `teamclaude-leaf.pem`, `teamclaude-leaf.key` in the config's directory, for a config of either name: clients on other machines were given these paths, and the Node version uses them |
| `update-check.json` | In the config's directory; each program keeps an entry of its own in it |
| What the Stop hook remembers | `teamclaude-advice/` in the temporary directory, shared with the Node version |

The Node version from 1.1.34 on finds a config of either name by the same rules, and so does 0.1.0. An older Node version knows only `teamclaude.json`: give it the path in `TEAMCLAUDE_CONFIG`.

If only a file called `teamclaude` is on your `PATH`, as after an update in its place, read `teamrouter` in the messages as `teamclaude`, or add the new command beside it: `ln -s teamclaude teamrouter`. Commands that are printed to be run by a program (the move command of `switch --session` and of the Stop hook) have the name you used.

## Control routes under a second name

Every `/teamrouter/…` route the server exposes — `status`, `quota`, `reload`, `switch`, `disable`, `account-cordon`, `account-release`, `priority`, `threshold`, `probe`, `drain`, `undrain` and `mcp` — also answers at the same path under `/teamclaude/…`, with the same gates and the same replies. Scripts and tools written against `/teamclaude/…` keep working unchanged.

The commands of this program use the old name until 1.0: a Node server older than the rename does not know the new one, and would pass such a request on to the provider.

## Cordoning one account

To take one of your accounts out of service without cutting the conversations running on it, cordon it first, and disable or remove it once it is empty:

```bash
teamrouter cordon me@example.com
teamrouter uncordon me@example.com
```

- No new conversation goes to a cordoned account. Rotation, session distribution, the session-reset switch, a failover hop, the exhausted-fleet probe and the extra-usage fallback all pass it over, whatever its priority, as they pass over a disabled account. `status` reports it as `unavailable: "cordoned"`, the last of the reasons, so a spent or failing account still says that instead.
- A conversation already on it stays there: one whose last request the account served, which the proxy pins in every mode, keeps being sent to it until it goes idle for an hour, as a pinned conversation does under `distributeSessions`. The account's own state still moves it the way it moves any pinned conversation: out of quota, a stricter route, a better-priority account, or a rollover under `expiryRouting.preempt`. Requests and streams in flight run to their end. A request that names no conversation (no `x-claude-code-session-id`) is new work and goes elsewhere.
- Pins already in place are left alone: a `TC_ACCT` process and a session pin keep being served. A new one is refused: `teamrouter run` with `TC_ACCT` naming a cordoned account does not start, `teamrouter env` warns, and `POST /teamrouter/session-pin` answers `409`.
- With every account that could serve a request disabled or cordoned, it is refused with the `no_eligible_account` answer, which says the accounts are cordoned.
- The flag is `"cordoned": true` on the account's entry in the config file, written under the config lock and picked up by a reload, so it survives a restart. `uncordon` deletes it. `POST /teamrouter/account-cordon` writes it the same way.
- How many conversations are still on the account is `cordonRemaining` in `/teamrouter/status`and the `Cordoned` line in `teamrouter status`: the conversations pinned to it in the last hour, or the requests open on it, when there are more of those. At 0 nothing has run there for an hour and nothing is open, so disabling or removing it ends nothing running.
- Keep-warm and the banked-reset auto-redeem skip a cordoned account. The quota probe still reads it, and its token is renewed as usual.
- Cordoning and disabling are separate flags: enabling a cordoned account leaves it cordoned.

A cordon is per account. [Draining for maintenance](#draining-for-maintenance) below drains the whole proxy and is runtime state; the two are independent.

## Releasing the conversations on an account

`teamrouter release <name>` (or `POST /teamrouter/account-release` with `{"account": "<name>"}`) deletes the pins on one account while leaving it in service, so each conversation on it is placed again on its next request by the normal ranking, which may put it straight back. It answers how many conversations it released. Use it to send running conversations toward an account whose weekly quota is about to expire without disabling the one they are on, which would take that account away from everyone. On a [cordoned](#cordoning-one-account) account it moves the conversations it would otherwise keep.

It needs a running server and writes nothing to the config, since pins live in the server. A [session pin](routing.md#move-one-running-session) and a [`TC_ACCT`](routing.md#pin-a-session-to-one-account) pin are left alone, and requests in flight finish where they are. With session distribution off, every conversation rests on the current account anyway, so if that is this account traffic stays until you also run `teamrouter switch <other>`; the command says so.

## Draining for maintenance

Before a restart, or while you work on the proxy's machine, drain it so the requests in flight finish instead of being cut:

```bash
curl -X POST http://localhost:3456/teamrouter/drain   -H "x-api-key: $KEY"
curl -X POST http://localhost:3456/teamrouter/undrain -H "x-api-key: $KEY"
```

- While draining, a new request to the forwarded API routes gets `503` with a `retry-after` header and `Connection: close`. The body is `{"type":"error","error":{"type":"overloaded_error","message":"…","details":{"error_code":"draining"}}}`, so a client can retry once the proxy is back. Streams already open run to their end.
- The control routes still answer while draining, so `undrain` works. `GET /teamrouter/status` carries `drain: { draining, since, inFlight }`, where `since` is when the drain began and `inFlight` is the number of requests still running.
- Drain is runtime state. It is not written to the config, and a restart clears it. Only the shared `proxy.apiKey` and the operator's own loopback calls may drain or undrain; a `proxy.clientKeys` entry gets `403`, scoped or not.
- The count covers the requests the forwarding listener admits, including ones intercepted in [MITM mode](proxy-modes.md#mitm-proxy-mode-default), until the proxy has finished with each one. It does not cover blind CONNECT tunnels, the WebSocket channel that Remote Control opens, or absolute-form forward-proxy requests. None of those is refused during a drain either, and all of them are cut when the process exits.
- To have SIGTERM drain as well, set `proxy.drainTimeoutSeconds` (see [Configuration](configuration.md)). It is off by default, and SIGTERM then stops at once as it always has.
- The service manager's own stop timeout caps the drain. `teamrouter service install` writes no `ExitTimeOut` into the LaunchAgent plist and no `TimeoutStopSec` into the systemd unit, so the platform defaults apply: launchd sends SIGKILL once its exit timeout has passed (`man launchd.plist` calls the default "system-defined"), and systemd once its `DefaultTimeoutStopSec` has passed (90 seconds unless the system changes it). A drain window longer than that is cut short by SIGKILL. Keep `proxy.drainTimeoutSeconds` below the timeout that applies to your service, or raise the manager's timeout yourself, in a drop-in or in the unit or plist; `teamrouter service install` keeps it.

## Status dashboard (browser)

This program has no web dashboard. `/teamrouter/dashboard` and `/teamrouter/login/*` answer `404` (`unknown teamrouter control route`), and there is no `teamrouter dashboard` command. Use `teamrouter status`, `teamrouter attach`, the TUI, the [control routes](#control-routes-under-a-second-name) or the [MCP endpoint](#mcp-endpoint). The data and the routes other than sign-in are still served.

### Usage windows

Each client and dimension entry in `/teamrouter/status` carries `windows`: a rolled-up `{ requests, connections, inputTokens, outputTokens }` for the last 5 hours and the last 24 hours, beside the lifetime counters. The proxy tallies traffic into 15-minute slots and keeps only the slots the longest window needs, so a window covers its own length plus at most one slot, and the cost is set by the window rather than by uptime. The slots ride in the state file, so a restart resumes the windows instead of restarting them. A client or value with no traffic in any window carries no `windows` key at all rather than rows of zeros — the windows nest, so an empty longest window means every window is empty. A consumer of `/teamrouter/status` should read an absent `windows` as zero in every window. `5h` is the shared quota window. There is deliberately no 7-day window: the weekly quota is a bucket with a reset instant rather than a rolling window, so an honest weekly figure is "since the reset", not "in the last 168 hours".

With `proxy.sessionDetail` on, the status payload also lists each conversation (see [Configuration](configuration.md#usage-dimensions) and [Session-aware routing](routing.md#session-aware-routing)).

### Routing targets and the caller

The account rotation would pick for a new request is in the status payload as `routes[].target`, `defaultTargets` and `currentAccounts` (the older single-valued `defaultTarget` and `currentAccount` are still emitted). `currentIndexes` is `currentAccounts` by position: an object keyed by provider whose value is the current account's zero-based index into the status `accounts` array, or `null` when nothing can serve that provider — a name alone is ambiguous when two accounts share one, and it is what the attached TUI uses to place each `►`. They describe a fresh request, not one a running conversation has already pinned elsewhere.

`caller` says which key a status read was made with: `{ "kind": "operator" | "client", "client": <client-key name or null>, "refused": [<paths>] }`. `refused` lists the control endpoints this key would get a 403 from, read from the same table the server's check uses; it is empty for the shared proxy key and for a key-less loopback caller.

## MCP endpoint

The running server can expose its control plane to Claude Code (or any other MCP client) as tools, so an agent can check the fleet's quota, switch accounts, or change a rotation setting from inside a session. It is off until the config says otherwise:

```json
{ "proxy": { "mcp": "read" } }
```

`"read"` serves `get_status` (the fleet at a glance: server version, current account, and for each account its priority, whether it is disabled, whether it is cordoned and how many conversations are left on it, whether rotation can use it and why not, sessions and known quota windows), `get_quota` and `get_settings`. `"full"` adds everything the CLI's management commands can do: `switch_account`, `reload_config`, `probe_quota`, `set_account_enabled`, `set_account_cordoned`, `release_account_pins`, `set_account_priority`, `set_account_routing`, `remove_account`, `set_threshold`, `set_distribution`, `set_probe_interval`, `set_warmup`, `set_route`, `remove_route`, `set_blocked_models` and `set_client_mode`. There is no tool for adding accounts or handling account credentials, and none for changing `proxy.mcp` itself. `set_account_routing` does take a proxy URL with its password, and the write log prints that URL masked. `reload_config` re-reads the file and reports how many accounts it added and how many it removed: an account whose entry is gone from the file is dropped from the running fleet (see [accounts](accounts.md)). A reload picks the `proxy.mcp` setting up, so the endpoint can be opened, narrowed or closed while the server runs.

Point Claude Code at it once; `teamrouter run` and `teamrouter env` already keep loopback out of the proxy variables, so the connection goes straight to the server and is key-exempt like every other loopback caller:

```bash
claude mcp add --transport http teamrouter http://localhost:3456/teamrouter/mcp
```

A client elsewhere on the network presents the proxy key the same way the CLI does: `--header "x-api-key: tc-…"`.

The endpoint is one more `/teamrouter/` route and is gated like the others: the proxy key or loopback, no cross-origin requests, and, for a caller admitted without a key, a Host header naming this machine. Three things follow from that. Every holder of any proxy key can read through it, but a named `proxy.clientKeys` key is served the `"read"` tools even when the setting is `"full"`: the write tools — removing an account among them — answer only to the shared `proxy.apiKey` and to key-exempt loopback callers, so handing a client its own key never hands it the fleet. With no proxy key configured at all, the endpoint serves only callers on the proxy's own machine (a loopback peer, no `X-Forwarded-For`/`X-Real-IP`/`Forwarded` header, and `proxy.trustLoopback` not set to `false`) and answers 403 to everyone else; set `proxy.apiKey` to reach it over the network. And a browser-based MCP client cannot reach it, because it sends an `Origin` header and is refused as cross-origin; the endpoint is for clients that run as programs. Each write is logged by the server as one line naming the tool and the arguments.

It speaks both the stateless 2026-07-28 revision of the protocol and the handshake revisions before it, so a client on either works. Replies are plain JSON, never a stream.

## CLIProxyAPI-compatible usage API

Some usage dashboards read a multi-account fleet through the management API of [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) rather than through each provider. The server can answer the part of that API those dashboards use, so the quota of every account in the pool shows up there. It is off until the config says otherwise:

```json
{ "proxy": { "cliproxyApi": "read" } }
```

Point the dashboard's "CLI Proxy" source at the proxy (`http://localhost:3456`) and give it the proxy key as its management key. It sends the key as `Authorization: Bearer <key>` (`X-Management-Key` and `x-api-key` work too); `proxy.apiKey` and full-scope `proxy.clientKeys` keys are accepted, since the data is no more than `/teamrouter/status` already shows a key holder. An inference-scoped client key gets `403` on every `/v0/management/*` path, whether this API is on or off.

Two routes are served:

- `GET /v0/management/auth-files` lists the Claude and Codex subscription accounts as `{ "observed_at", "files": [{ id, auth_index, name, provider, email, status, disabled }] }`, in the fleet's own order. `auth_index` is the account's config entry id, and `status` is `error` for an account whose login was rejected. API-key and third-party backend accounts have no subscription usage and are not listed. CLIProxyAPI's query parameters work as they do there: `name` (an id or a name) and `auth_index` narrow the list, and `page` / `page_size` (default 50) page it, adding `total`, `page`, `page_size` and `has_more`; a paging value that is not a positive whole number is a 400.
- `POST /v0/management/api-call` with `{ "auth_index", "method": "GET", "url" }` answers two URLs: `https://api.anthropic.com/api/oauth/usage` for a Claude account and `https://chatgpt.com/backend-api/wham/usage` for a Codex one. The reply is CLIProxyAPI's envelope, `{ "status_code": 200, "header": {…}, "body": "<json>" }`, with the body in the provider's own shape: `five_hour`, `seven_day` and `weekly_scoped` limits on a 0–100 scale with ISO-8601 reset times for Claude, `rate_limit.primary_window` / `secondary_window` with `used_percent` and epoch-second `reset_at` for Codex.

Unlike CLIProxyAPI, `api-call` relays nothing. The answer is built from the quota the server already tracks; no request goes upstream, no credential is read, and the request's `header` and `data` (including any `$TOKEN$` placeholder) are ignored. Any other URL or method is refused with 403. Codex reset credits are not offered: their list and consume URLs, and `POST /v0/management/reset-quota`, answer 501, because spending a credit is irreversible. Press **r** on the local TUI main screen, then choose the account for a manual spend, or use the server's own [`autoRedeemResets`](quota.md) policy for automatic spending.

The readings are as fresh as the server's: an account in use is read off every response, an idle one only by the [quota probe](quota.md#quota-probe), which is off by default. Turn the probe on for current numbers on idle accounts. Three cases are reported the way the provider would report them, so a dashboard can tell them apart:

- A window the plan meters but that has no live reading — it reset since the last reading — is sent as the provider sends a window that has not started: `{ "utilization": 0, "resets_at": null }` for Claude, `used_percent: 0` with `reset_at: null` for Codex. That is what the server itself believes about the account; usage spent outside the proxy since the reset is not seen until the next reading.
- A window the plan does not meter is `null`: `seven_day` on a Team seat, and the 5-hour window on a Codex plan without one (its weekly window is then the primary).
- An account the server cannot vouch for answers a non-2xx `status_code` inside a 200 envelope, so the dashboard shows it as unreadable rather than idle: 503 for an account never read yet, 401 for one whose login was rejected (what the provider answers a dead token).

The gates are the ones every other route passes, plus the MCP endpoint's rule for a config with no proxy key at all: then only callers on the proxy's own machine are served, and everyone else gets 403. Every path under `/v0/management/` is answered by the proxy itself, on or off, and never forwarded upstream; a WebSocket handshake there is refused with 404.

## Usage history

`/teamrouter/status` keeps lifetime counters and 5-hour and 24-hour windows per client. For a longer look back, broken down by model and account as well, the server can keep a history in a local SQLite file. It is off until the config says otherwise:

```json
{ "proxy": { "usageHistory": true } }
```

Each request forwarded to an account becomes one row: when, which consumer, model and account, the input, cache-read, cache-write and output tokens, and the status. A request the pool could not serve is a row too, with status `429` and the account `(unknown)`. Calls that go straight to the client's own login (its identity and control-plane calls, token refreshes), plain forward-proxy traffic and WebSocket channels are not recorded, and neither are the telemetry batches the activity log hides (`eventLogging`). A `GET` that the [scope-denial retry](routing.md#token-scope-denials) passes on to the client's login is, under the account `(unknown)` with no tokens. A consumer is a `proxy.clientKeys` name, so give each of your machines and integrations its own key to tell them apart. Traffic without a named key is booked as `(shared)` (`proxy.apiKey`), `(local)` (a key-exempt caller on the proxy's own machine) or `(open)` (a proxy with no key at all). Accounts are booked by name. Nothing of a request's content is stored.

`GET /teamrouter/usage?window=5h|24h|7d|30d` answers with `totals` and the same measures per consumer (`callers`), per consumer and model (`callerModels`), per model (`models`) and per account (`accounts`): `requests`, `tokens`, `input`, `cacheRead`, `cacheWrite`, `output`, `refusals` (requests answered `429`) and `capped` (requests refused by a [weekly key limit](#weekly-spending-limit-per-client-key)). `5h` is read from the raw rows; `24h`, `7d` and `30d` from an hourly rollup, snapped to whole hours, with `since` and `until` saying what the window covers. Any other window is a 400. The route sits behind the same gates as `/teamrouter/status`.

The file sits beside the config, named after it: `config.usage.db` for `config.json`, and like the config it is readable by its owner only. Raw rows are kept 90 days and the hourly rollup 400 days, pruned once a day. History never fails or delays a request. A row that cannot be written, a locked file included, is logged and skipped. A file that cannot be opened at start turns history off, says so in the log, and the route then answers `available: false`; a file found corrupt at start is moved aside and a new one started instead. SQLite is built into the binary, so nothing else is needed.

### Session and request ids

Two sessions that share one client key look alike in the rows above: same consumer, often the same model and account. To tell them apart, history can also store two ids on each raw row. This is a second opt-in, off by default:

```json
{ "proxy": { "usageHistory": true, "usageHistorySessions": true } }
```

- `session_id` is the session the request belonged to: the `x-claude-code-session-id` header Claude Code sends (or the Codex CLI's `session-id`), when it is 1 to 128 letters, digits, `.`, `_` and `-`. Otherwise it is empty.
- `request_id` is the upstream's `request-id` response header for the response the client received, when that response came from the upstream and carried one in the same shape. After a failover or a retry it is the last attempt's. A request the proxy answered itself, such as a pool-exhausted `429` or a weekly-limit `403`, has none.

Together they let a local reader group a session's requests with the account that served each one, including after the session changed accounts, and match a row to the transcript entry with the same request id. With the setting off, or on a row written before it was turned on, both columns are empty (`NULL`). Only the raw rows carry them: the hourly rollup and `GET /teamrouter/usage` are unchanged, and the ids are kept as long as the raw rows, 90 days.

The ids are not sent anywhere. They stay in the same local database file, which only its owner can read, and nothing serves them over HTTP; read them from the file directly, for example with `sqlite3 config.usage.db "SELECT ts, session_id, request_id FROM usage"`. Account names are in the `dim` table, joined on `account_id`.

The first start of this version adds the two columns to an existing file, whether or not the setting is on. An older release then finds the file at a version it does not know and turns history off rather than write to it.

## Weekly spending limit per client key

A `proxy.clientKeys` entry can carry `weeklyUsd`, a limit on what that key may spend in a week. It is meant for one of your own agents that runs unattended: a loop that goes wrong stops at the figure instead of using up the week of every account.

```json
{ "proxy": { "clientKeys": [{ "name": "nightly-agent", "key": "tc-…", "scope": "inference", "weeklyUsd": 200 }] } }
```

The spend is an estimate at API list prices, from the usage block of each reply the pool serves the key, priced with the same table as the [prepaid-credit estimate](quota.md#prepaid-api-credit) at the model the account was sent (after its `modelMap`). A reply the table cannot price, such as an unknown model, Priority Tier or a Codex reply, is charged the highest rate the table has in each category, which can be many times its real list price, so such a key stops early; the log says so once per model and reason. A reply with no usage block costs nothing.

The week starts Monday 00:00 UTC. Each request to the pool is checked before an account is chosen: a key at or over its figure gets `403` with a `permission_error` naming the limit, the spend and the reset time. (Not `429`, which Claude Code retries.) Requests already running when the key crosses the figure finish, so the spend can end above it by what they cost. Requests that do not go to the pool, such as the client's own login calls, and requests without a named key are not limited.

`/teamrouter/status` lists each key with a limit under `clientLimits`, with `weeklyUsd`, `spentUsd`, `remainingUsd` and `resetsAt`, or `invalid: true` for a figure that cannot be read (also reported in the log when the config is loaded). With [usage history](#usage-history) on, the usage route counts refused requests under `capped`.

The spend is kept in memory. With usage history on, a restart reads the current week back from the recorded rows. Rows written before this feature carry no cost, so the week of the upgrade starts low. Without usage history a restart starts the week from zero.

## Updating

```bash
teamrouter version      # this port's version, and the version of TeamClaude it reproduces
teamrouter update       # install the newest version
```

New versions come from [crates.io](https://crates.io/crates/teamrouter-rs) only: it says which versions exist, which have been withdrawn (yanked), and the SHA-256 of each package. How the new version is installed depends on how this copy was:

| How it was installed | `teamrouter update` | Background `autoUpdate` |
|---|---|---|
| `cargo install teamrouter-rs` (or `cargo binstall`) | `cargo binstall` when it is there, else `cargo install --locked` at low priority | the same |
| a prebuilt binary put somewhere by hand | downloads it, checks its SHA-256 and replaces itself; the previous file stays beside it as `teamrouter.previous` | the same, when the file is your own |
| `teamrouter deploy`, Docker, Nix, a build tree | says how to update that installation | nothing |

A prebuilt binary comes from the GitHub release, but GitHub does not have to be trusted: the checksum is written into the crate before the crate is published, and a file that does not match is not installed. `cargo binstall` puts its file in place by itself; the updater checks it right after that and puts the old program back when it is not the published one. See [SECURITY.md](../SECURITY.md#checking-a-download).

A prebuilt binary that belongs to root (`/usr/local/bin`, say) is updated with `sudo teamrouter update`; the background update leaves it alone. A copy that `cargo` installed as `teamclaude-rs`, the name before 0.2.0, is told the steps that [change over](../README.md#coming-from-teamclaude-rs-010). A copy `cargo` installed from somewhere else than crates.io (a path or a Git URL) is left alone too, and `update` says so.

The background check runs when the server starts without the TUI, and after a `teamrouter run` session ends. It asks at most once a day and never runs as root. The newest version it saw is kept in `update-check.json` beside the config, and the TUI header and `status` mark that a newer one exists.

Without `cargo-binstall`, updating a copy installed by Cargo means compiling it. In the background that happens only for a running server with at least 4 GB of memory free; at the end of `teamrouter run`, and otherwise, the command to run is printed instead. A version that failed to install is not tried again for a day.

A running server is never restarted: the new version applies at the next start. To restart a [service](#command-reference), run `teamrouter service install` again; on a [Git deployment](deployment.md), update with `teamrouter deploy ref <ref>`.

To turn the background update off, set `TEAMROUTER_DISABLE_AUTOUPDATE=1` in the environment, or `"autoUpdate": false` in the config. `teamrouter update` still works when you run it yourself.

To go back to an earlier version, turn the background update off first, then run `cargo install teamrouter-rs --version <version> --locked`, or put `teamrouter.previous` back in place of `teamrouter`. The versions before 0.2.0 are in the crate `teamclaude-rs`.

## Request logging

Log request/response details to a directory, one file per logged request:

```bash
teamrouter server --log-to /tmp/requests
```

Bodies are truncated past a size cap, and files older than the retention window are deleted — see [`logLevel`, `logMaxBodyBytes` and `logRetentionHours`](configuration.md#fields) to widen or disable them. The first start after upgrading sweeps whatever in that directory is already older than the window.

`--activity-log FILE` appends the TUI activity lines to a file instead, and works in headless mode too.

A request line whose response reported token usage ends with its prompt-cache figures: `cache r180k w3k in1k` is tokens read from the cache, written to it, and sent uncached (`k` from 1000 up). By the share read from the cache, r / (r + w + in), the TUI paints it green at 0.90 or more (hit), yellow from 0.50 (partial) and red below (miss), and dims it when the request neither read nor wrote the cache. A miss also ends with ` MISS`, so it can be found with grep in a log file, which has no colour. After a failover or a retry the figures are the last attempt's.

A request line whose response was a JSON error from the upstream names its type after the status: `(404 thread_not_found, 0.3s)`. The name is `error.details.error_code` when the body has one, else `error.type`, kept only if it is a plain identifier (letters, digits, `_`, `.`, `-`) and cut to 32 characters; nothing else from the body is shown. Errors the proxy answers itself, non-JSON errors and bodies over 64 KiB are shown with the status alone.

Claude Code's telemetry (`/api/event_logging/*`) is high-volume activity-log noise and is hidden from the log by default; see [`eventLogging`](configuration.md#fields) to block or show it instead.

## Request correlation

A caller can name its own requests, so the proxy's log lines and activity can be matched to the caller's records.

- The proxy reads `x-request-id` from the caller. It uses that value when it is one header value of 1 to 128 characters from letters, digits, `.`, `_`, `:` and `-`. Anything else (absent, too long, other characters, or repeated) is replaced by a generated UUID.
- Every response from the proxy's forwarding listener carries the id as `x-teamclaude-request-id`, including refusals and streamed responses. An upstream's own `x-request-id` (Codex sends one) is passed through unchanged.
- The id is for correlation only. It is not an identity, it is not used to deduplicate requests, and it never affects which account is chosen. The inbound `x-request-id` is still forwarded upstream as the caller sent it.
- Each upstream attempt's request-log file starts with a header such as `=== REQUEST (account: live, retry: 1, attempt: 2, request: 1, caller: ticket.42) ===`. `request` is the proxy's number for the request, `attempt` counts the upstream sends for it (a failover, a 429 retry and a stream-failure hop each add one), and `caller` is the caller's id. A hop that is answered with a 401 writes no file of its own, so the files show the attempt that answered.
- The activity hooks (`onRequestStart`, `onRequestEnd`) carry `callerRequestId`, and `onRequestEnd` also carries `attempts`.

## Tools built by others

These are separate projects with their own authors. They are listed because they build on TeamRouter's documented surfaces; nothing here is maintained, reviewed or released by this project, so read a tool's own source and permissions before you install it.

- [Runout Bar](https://github.com/RobinVivant/runout-bar) (macOS, MIT): a menu bar app that reads `teamclaude status --json` and draws one level bar per account, with the time the pool is projected to run out. It switches accounts and probes through the `teamclaude` CLI.

A tool like these should read `teamrouter status --json` or `GET /teamrouter/status`, and act through the CLI or the [control routes](#control-routes-under-a-second-name). Those are the surfaces meant for other programs, and their [old names](#the-old-name) keep working. The config file's layout and the source modules are not an interface and change without notice.
