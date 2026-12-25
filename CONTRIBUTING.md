# Contributing

teamrouter-rs is an unofficial Rust port of [TeamClaude](https://github.com/KarpelesLab/teamclaude). This page says what the
project is for, since that decides what gets merged, and then how to send a change.

## What the project is for

TeamRouter serves **one person's work**: someone running many coding-agent sessions at once, across several accounts of their own,
who needs the switch between accounts to happen without them. The "team" is the agents.
[docs/compliance.md](docs/compliance.md) has the full statement.

That scope applies to every provider the proxy supports (Anthropic, OpenAI/Codex and third-party backends alike) and to every
provider added later.

### In scope

- Anything that makes one person's pool of their own accounts work better: rotation, quota tracking, routing, pinning, the TUI,
  token upkeep, diagnostics.
- Reaching your own proxy from your own other machines and agents (client keys, non-loopback binding, token sync across your
  installs).
- New providers and backends, on the same terms as the existing ones: accounts the user holds, used through that provider's own
  client where it has one.

### Out of scope

A change is declined, however well made, when its purpose is one of these:

- **Sharing accounts between people.** Multi-tenant features, per-person onboarding or invitations, handing out credentials that
  let someone else spend the pool, making it easier to use accounts that are not the operator's own, billing or metering people
  against each other, running it as a service for others.
- **Other harnesses on subscription credentials.** Compatibility work whose point is to let a client other than the provider's own
  CLI (Claude Code for Claude accounts, the Codex CLI for Codex accounts) spend a subscription login.

If you are unsure which side an idea falls on, open an issue and describe the use case before writing the code. A feature can be
in scope for one use and out for another; say which you have in mind, and write the docs for that one. A description that talks
about "users" or "a shared proxy" will be asked who those are.

### This port and the original

- **The Node version is the specification.** Behaviour, message texts, file formats and the order of keys follow its code and
  tests. A bug in it is not copied silently: it goes into [docs/differences.md](docs/differences.md) with what the port does
  instead.
- A new feature that the original does not have belongs in the original first. The port follows it.
- The web dashboard is left out on purpose.

## Sending a change

1. Read [docs/development.md](docs/development.md): building, the copy of the original, code and test conventions.
2. Run the checks:

   ```bash
   cargo fmt --check
   cargo clippy --all-targets -- -D warnings
   cargo test
   ```

   If your change touches what a client or a provider sees, also run `node compare/run.mjs` and `scripts/node-suite.sh`
   ([docs/development.md](docs/development.md#comparing-with-the-original)). Checks are not weakened or switched off to get a
   result.
3. Open a pull request against `main`. It is not merged here: this repository receives one commit per release
   ([docs/release.md](docs/release.md)). The maintainer applies an accepted change to the development repository, it arrives with
   the next release, and [CHANGELOG.md](CHANGELOG.md) credits you.

### What a change should bring

- **Say what you verified.** If a change rests on a provider's wire behaviour, say what you observed and against what, and say
  plainly what you could not check live. Never include tokens, account ids or anything else that identifies an account.
- **Tests.** A behaviour has a test, without sleeps and without real accounts.
- **Documentation.** A change a user can see updates the page under `docs/` that covers it, and a new config key gets a row in
  [docs/configuration.md](docs/configuration.md) and an example in `config.example.json`.
- **Conservative defaults.** Anything that makes calls on its own, spends quota or money, or changes what reaches the client is off
  unless the operator turns it on.
- **Few dependencies.** Common, maintained crates with a compatible licence. Memory counts: the target server has 1 GB.
- **No panics on input.** Nothing a file, a client or an upstream says may panic the server.

AI-assisted contributions are fine. You are responsible for what you submit: read it, and be ready to explain it.

Security problems are not reported in public issues: see [SECURITY.md](SECURITY.md).
