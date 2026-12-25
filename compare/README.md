# Comparing the Node and Rust versions

`run.mjs` runs the same scenarios against the original (`tmp/node`, see [docs/development.md](../docs/development.md#the-original))
and against the built program, records everything that came out, and shows the differences. It has no dependencies; it needs
Node 26 and an ordinary Linux with `unshare`, `ip` and `script`.

```sh
node compare/run.mjs                          # the original against target/release/teamrouter
node compare/run.mjs --rust <path>            # against another file
node compare/run.mjs --against node           # the original against itself: there must be no differences
node compare/run.mjs --scenario 'refresh*,429/quota-5h'
node compare/run.mjs --slow                   # together with the slow/* group, which needs three minutes
node compare/run.mjs --list                   # all scenarios
node --test compare/selftest.mjs              # a check of the comparison itself
```

| Option | Meaning |
|---|---|
| `--only node\|rust\|both` | run one version without comparing |
| `--print` | print the records whole: handy while writing a scenario |
| `--json <file>` | the full report with the records of both versions |
| `--show <n>` | how many differences to show per scenario (12) |
| `--jobs <n>` | how many scenarios run at once (4; the slow ones all run at once) |
| `--slow` | add the slow scenarios; `--scenario 'slow/*'` runs only them |
| `--repeat <n>` | repeat the whole set |
| `--sample <directory>` | another copy of the original |
| `--rules` | what exactly normalisation hides |

Exit code: 0 means no differences, 1 means there are some, 2 means the run failed. The whole set takes about two minutes.

## How it works

The scenarios run in several Linux namespaces (`ns.sh`, one per worker), one after another in each. A namespace has only
loopback, every address leads there, and names are answered by its own DNS. So the programs under test know nothing about the
substitution: they talk to the real `api.anthropic.com`, `platform.claude.com`, `chatgpt.com` over HTTPS, and `provider.mjs`
answers. Not a single packet leaves. A lookup of an unknown name or a connection to an unknown address fails the scenario
("tried to look up …").

Every run gets a new home directory; `~/.claude`, `~/.codex`, `~/.config` and the user's sockets are closed off inside.
`systemctl`, `npm`, `xdg-open` and `claude` are stand-ins that only record how they were called.

The Rust program has to trust the certificate from `NODE_EXTRA_CA_CERTS` (as Node does) or from `SSL_CERT_FILE`: the variables
point to the same temporary CA.

A scenario's record holds the answers (status, headers, body, transfer mode, cuts), everything the provider received, the output
and exit codes of commands, the server log, the final files of the home directory with their permissions, and the contents of
SQLite.

- `run.mjs` starts and reports; `worker.mjs` is the worker inside a namespace;
- `harness.mjs` is what scenarios use; `client.mjs` is an HTTP client over sockets; `provider.mjs` is the providers and proxies;
- `normalize.mjs`, `diff.mjs` normalise and compare; `scenarios/` holds the scenarios.

## Allowed differences

`allowed.json` is a list of entries. `row` is the first column of a row of [docs/differences.md](../docs/differences.md);
without such a row the entry is an error. An entry that was never needed in a full run is an error too.

```json
{ "row": "…", "scenario": "429*", "path": "/steps/**/reason", "kind": "value", "node": "regular expression", "rust": "…", "note": "…" }
```

`row` and `path` are required. In `path`, `*` is one level, `**` any number of them. `kind`: `value`, `missing` (only Node has
it), `extra` (only Rust has it), `order` (order of keys). `node` and `rust` check the values themselves. The narrower an entry,
the better.

- `where` is what else must be in the Rust record for the permission to apply: `{ "/steps/ask/status": "^200$" }`. Entries with
  a wide `path` need it: without it they would let a 500 answer through too.
- `count` is how many differences the entry covers in one scenario. Without it, a log line that Rust has one fewer of would let
  the line disappear altogether.
- An entry that checks neither side (`node`, `rust`, `where`) has to explain that in `note`, or it is an error.

## Adding a scenario

In a fitting file of `scenarios/`:

```js
scenario('refresh/my-case', { about: 'one line for --list' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') }), t.key('k', { priority: 1 })] });
  t.quota('a', { status: 'allowed', u5: 0.4, r5: t.sec('2h') });          // quota headers in the answers to account a
  p.on({ path: '/v1/messages', account: 'a' }, { status: 503, json: {} }, 1); // answer like this once
  await t.start();
  await t.ask('first request', { session: 's1', stream: true });          // POST /v1/messages
  await t.get('quota', '/teamclaude/quota');
  await t.cli('priority', ['priority', 'a', '3']);
  t.edit((c) => { c.switchThreshold = 0.5; });                            // edit the file on disk
  await t.restart();
  await t.status();
});
```

- Take moments of time from `t.in('2h')` (ms), `t.sec('2h')`, `t.iso('2h')`: normalisation knows them by name.
- Tokens are named after the account: `sk-ant-oat01-a-1` is the first token of `a`, `…-a-2` the one after a refresh. The
  provider knows from them who came.
- Set the order of events with gates, not pauses: an answer `{ before: 'x' }` or a part of a stream `{ gate: 'x' }` waits for
  `p.open('x')`, `await p.reached('x')` waits until they get there. Wait for a condition with `t.until(...)`, for a log line with
  `t.logged(/.../)`.
- If requests run at the same time, say `unordered: true` and give each a `tag`. If the program itself sends several requests at
  once (the quota probe, `accounts`), `unordered: 'requests'` is enough: the log is then still compared in order.
- A `?` in the report is something suspicious that is the same in both versions: a request with no answer, a wait that did not
  happen. If that is intended, list the steps in `expected`.
- Check a new scenario with `--only node --print`, then `--against node --repeat 3`.

## The way from 0.1.0

`upgrade.mjs` runs the published program of 0.1.0 in the same closed world and takes it through the last version of `teamclaude-rs` to a
later `teamrouter-rs`, with the archives and packages of a release and a GitHub that redirects the renamed repository:

```sh
node compare/upgrade.mjs <program of 0.1.0> <directory of scripts/release-binaries.sh, with both .crate files> <a later program>
```

## Time

A defect that shows after half a minute of work is invisible to a two-second scenario. What the server does by the clock, and
where it is checked:

| What | Period | Scenario |
|---|---|---|
| The ramp-up window after an account switch and a pause | 30 s, `stormRamp` | `time/ramp-window`, `time/pause-over`, `slow/switch-and-saves` |
| A re-check of a resting account, stale readings | 60 s and 30 min, `TEAMCLAUDE_*_MS` | `time/throttle-floor`, `time/stale-readings` |
| A token is running out and runs out | 5 min before expiry | `time/token-renewed-again`, `slow/tokens-and-probes` |
| Quota probe, keep-warm | `quotaProbeSeconds`, `warmupSeconds` | `time/probe-rounds`, `time/warm-rounds`, `slow/tokens-and-probes` |
| Forgotten sessions; inactive ones | 1 h; 2 min | `time/sessions-forgotten`; `slow/switch-and-saves` |
| Terminal title, event-loop delay | 2 s; 1 s and 30 s | `time/terminal-title`; `time/stalled-loop`, `slow/holds` |
| Writing state, sampling quota, usage history, the warning about an expiring sign-in | 60 s | `slow/switch-and-saves` (after `SIGKILL`) |
| The credit report, the ban on refreshing a token too often | 1 min and more; 10 s | `slow/tokens-and-probes` |
| Rest after a key or proxy refusal, the memory of a `/usage` answer, the exit address | 60, 30, 10, 30 s | `slow/holds` |
| Time limits for head and body, an idle connection and tunnel | 120, 120, 120, 30 s | `slow/idle` |

Longer than three minutes, and therefore not compared: cleaning request logs while running (10 min; at start, see
`control/log-retention`), points of the quota series after the first (15 min), reading the profile again (1 h), the warm-up
schedule, synchronisation with callback.net (a day).

The steps of a slow scenario sit on seconds from its start (`await at(35)`), away from what the server does by itself: at the
60th, the 120th and the 180th.

## What is normalised

Only what cannot match between two runs is replaced; the full list is `--rules`.

- Time: `<T:+2h>` is a moment chosen by the scenario; `<now@1>` is the clock during phase 1 (a phase starts with each server
  start or with `t.mark()`); `<now@1+30s>` is 30 seconds after an event of that phase. Other dates stay as they are.
- A countdown (`Retry-After`, "in 58s") is `<until T:+2h>` or `<~60s>`; values up to 15 seconds are compared exactly.
- UUIDs, issued keys, `state` and PKCE: equal values get one number, `code_verifier` is checked against its `code_challenge`.
- PIDs, durations, the `server.eventLoop` figures, the machine's name, 15-minute and hourly accounting intervals;
  `affinity.routed` counters are summed by minute.
- Numbers that depend on the clock (`pressure`, the rates in forecasts) are compared with a tolerance of 2 %; `concCap` is hidden
  in concurrent scenarios.
- Headers: case and order of names, `Date`, `Connection: keep-alive`. `Content-Length` is checked against the body instead of
  being compared.
- **The name.** The port has been called TeamRouter since 0.2.0, the original is TeamClaude. In sentences of the original (its output,
  log lines, texts in answers, help) the name is replaced by the port's before comparing: `TeamClaude` as a word, `teamclaude` in
  front of a command or as a word of a sentence, `TEAMCLAUDE_…` as the name of a variable (`renamedText` in `normalize.mjs`). What
  the name is only a part of is never touched, so a difference there is reported: routes (`/teamclaude/…`), headers
  (`x-teamclaude-…`), file, unit and package names, JSON keys, error codes, values that are nothing but the name, and everything sent to
  a provider or to another program. Where the port differs in those on purpose, `allowed.json` has an entry for the exact lines and
  [differences.md](../docs/differences.md) a row ("The name…").
- A scenario marked `fresh: true` starts without a config. The one the port makes is `teamrouter.json`; there, and only there,
  `.config/teamclaude.json` of the original's record reads the same, so that the contents are compared.
- Node stack frames are removed, the message above them stays. The path to the program itself is written as `<exec>`.

The order of JSON keys, the way it is printed (on one line or indented), file permissions and message texts are compared.
