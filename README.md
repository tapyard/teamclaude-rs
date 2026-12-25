# teamrouter-rs

[![crates.io](https://img.shields.io/crates/v/teamrouter-rs.svg)](https://crates.io/crates/teamrouter-rs)
[![CI](https://github.com/tapyard/teamrouter-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/tapyard/teamrouter-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

English | [Русский](README.ru.md)

A local proxy for [Claude Code](https://claude.ai/claude-code) and [Codex](https://github.com/openai/codex) that pools your own
accounts and moves on to the next one when a quota runs out, so long-running agent sessions keep going instead of stopping on a
429.

**This is an unofficial Rust port** of [TeamClaude](https://github.com/KarpelesLab/teamclaude) by KarpelesLab (MIT) and of the
[DZamataev fork](https://github.com/DZamataev/teamclaude) of it, reproducing version 1.1.34. It is not made or endorsed by the
authors of TeamClaude, by Anthropic or by OpenAI. The program it installs is called `teamrouter`; it reads the same config, has the
same commands and answers at the same addresses, so you can switch from the Node version and back.

**Before 0.2.0 it was called `teamclaude-rs`,** with the command `teamclaude`. Following the original's plan to become TeamRouter, it
took that name first. What you have installed, scripted and configured under the old name goes on working:
[Coming from teamclaude-rs 0.1.0](#coming-from-teamclaude-rs-010).

**It is for one person:** you run many coding-agent sessions, you have more than one Claude or ChatGPT account of your own, and you
do not want to sign into the next one by hand. It is not for [sharing accounts](#scope-and-terms-of-service).

What differs from the original: there is **no web dashboard** (the terminal UI, `teamrouter status` and the MCP endpoint are all
there), version numbers are its own, and updates come from crates.io instead of npm. Every other deliberate difference is listed in
[docs/differences.md](docs/differences.md).

Why a port: a small server. Under the same load on one CPU core:

| | TeamClaude 1.1.34 (Node 26) | teamrouter-rs |
|---|---:|---:|
| Memory just after start | 88 MB | 12 MB |
| Memory, peak of the whole run | 331 MB | 49 MB |
| From start to the first answer | 293 ms | 10 ms |
| Short request, whole answer (median) | 1.7 ms | 0.9 ms |
| 100 streams at once, first byte (median) | 72 ms | 4 ms |

Measured on 2026-12-25 on a Steam Deck with the server pinned to one core, against a fake provider on the same machine, with six
fake accounts; medians of three runs. With a real provider the model's own time dominates an answer, so expect the memory
difference, not faster replies. All figures, conditions and the command to repeat them: [docs/benchmarks.md](docs/benchmarks.md).

## Install

Linux is what is tested and what binaries are built for. macOS builds from source but nobody has tested it there; Windows is not
supported.

### With Cargo

Rust 1.89 or newer and a C compiler:

```bash
cargo install teamrouter-rs --locked
```

With [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), which fetches the prebuilt binary of the GitHub release
instead of compiling:

```bash
cargo binstall teamrouter-rs
```

Compiling needs more memory than a server with 1 GB has. There, use a prebuilt binary.

### Prebuilt binary

Each [release](https://github.com/tapyard/teamrouter-rs/releases) carries static Linux binaries for x86_64 and aarch64 that do
not depend on the system's glibc. The expected SHA-256 of each archive is inside the crate published on crates.io, so take the
file from GitHub and the checksum from crates.io:

```bash
version=0.2.0
target=x86_64-unknown-linux-musl      # or aarch64-unknown-linux-musl
name=teamrouter-rs-$version-$target

curl -sSfLO https://github.com/tapyard/teamrouter-rs/releases/download/v$version/$name.tar.gz
curl -sSfL https://static.crates.io/crates/teamrouter-rs/teamrouter-rs-$version.crate \
  | tar -xzO teamrouter-rs-$version/release/binaries.json     # "sha256" of your target
sha256sum $name.tar.gz                                        # must be the same

tar -xzf $name.tar.gz
mkdir -p ~/.local/bin && install -m 755 $name/teamrouter ~/.local/bin/teamrouter
```

A binary you put somewhere yourself can later update itself ([Updating](#updating)) when the file and its directory are yours.
One that belongs to root is updated with `sudo teamrouter update`.

### From source

```bash
git clone https://github.com/tapyard/teamrouter-rs
cd teamrouter-rs
cargo build --release --locked      # target/release/teamrouter
```

A static binary for another machine: see [docs/development.md](docs/development.md#building-and-testing).

### Docker

No image is published; build it from a clone. Mount a directory, not a single file, because saving the config replaces the file.

```bash
docker build -t teamrouter .
docker run --rm -it -v "$PWD/data:/data" teamrouter login
docker run -d -p 3456:3456 -v "$PWD/data:/data" teamrouter
```

Clients outside the container must present `proxy.apiKey` from `data/teamrouter.json`. More:
[Running in a container](docs/usage.md#running-in-a-container).

### Nix

```bash
nix run github:tapyard/teamrouter-rs -- help
```

The flake also has a NixOS module and a Home Manager module: [nix/README.md](nix/README.md).

## Quick start

Claude Code:

```bash
teamrouter login      # sign in through the browser; once for each account
teamrouter server     # the proxy, with a terminal UI
teamrouter run        # in another terminal: Claude Code through the proxy
```

Already signed in to Claude Code? `teamrouter import` takes that login instead. Claude Code still needs a login of its own: the
accounts of the pool are what the proxy uses towards the provider. Over SSH, `login` prints a link you can open anywhere and takes
the pasted code back.

Codex (experimental):

```bash
teamrouter login --codex      # once for each account
teamrouter server
eval "$(teamrouter env)"      # in the shell where you start Codex
codex
```

API keys, third-party backends, several organizations under one email, and a proxy per account are in
[docs/accounts.md](docs/accounts.md).

## Everyday commands

```bash
teamrouter accounts            # accounts, their tier and token state
teamrouter status              # live quotas, needs a running server
teamrouter attach              # the terminal UI of a server running in the background
teamrouter switch <name>       # prefer this account
teamrouter disable <name>      # take an account out of rotation (enable brings it back)
teamrouter priority <name> 1   # rotation order, lower goes first
teamrouter cordon <name>       # no new conversations on it, running ones finish
teamrouter alias --install     # make plain `claude` go through the proxy
teamrouter help                # everything else
```

All of them: [docs/usage.md](docs/usage.md).

## Updating

```bash
teamrouter update      # install the newest version
teamrouter version     # this version, and the TeamClaude version it reproduces
```

New versions come from crates.io. What updates what:

| How it was installed | `teamrouter update` | Background `autoUpdate` |
|---|---|---|
| `cargo install teamrouter-rs` | `cargo binstall` when it is there, else `cargo install --locked` at low priority | the same |
| a prebuilt binary put somewhere by hand | downloads, checks and replaces itself; the previous file stays beside it as `teamrouter.previous` | the same, when the file is your own |
| `teamrouter deploy`, Docker, Nix, a build tree | says how to update that installation | nothing |

Without cargo-binstall an update of a Cargo installation means compiling; in the background that happens only for a server with at
least 4 GB of memory free, and otherwise you are told the command.

The background check asks at most once a day and never runs as root. A running server is never restarted: the new version applies
at the next start. **To turn it off**, set `TEAMROUTER_DISABLE_AUTOUPDATE=1` or put `"autoUpdate": false` in the config. More:
[docs/usage.md](docs/usage.md#updating).

## Running as a service

```bash
teamrouter service install     # a systemd user unit on Linux, a LaunchAgent on macOS
teamrouter service status
```

On a server where you are not logged in, also run `loginctl enable-linger`. For a system service, or deployments from a Git ref with
health check and rollback, see [docs/deployment.md](docs/deployment.md).

## Coming from teamclaude-rs 0.1.0

Nothing has to be done at once: 0.2.0 is the same program under a new name, and **every old name goes on working**: the config
`~/.config/teamclaude.json` and all files beside it, the variables `TEAMCLAUDE_*`, the addresses `/teamclaude/…`, services, aliases,
and the command `teamclaude`, except where Cargo installed it (below). Nothing is moved or renamed on your disk, and 0.1.0 starts again
on the same files.

| How you installed 0.1.0 | What to do |
|---|---|
| A binary you put somewhere | Nothing, or `teamclaude update`. It is replaced in its place and keeps its file name; `ln -s teamclaude teamrouter` beside it gives you the new command |
| `cargo install teamclaude-rs` | The commands below, in their order; `teamclaude update` prints them too. Cargo ties a program to its package, so it cannot be done for you |
| Docker | Build again. An existing `/data/teamclaude.json` is used, and `docker exec … teamclaude …` works |
| Nix | `services.teamclaude` works with a warning; rename it to `services.teamrouter` when you like. [Details](nix/README.md#coming-from-teamclaude-rs-010) |
| `teamclaude deploy` | Deploy as before. The directory, the unit and the command on that server stay `teamclaude` |

If you use the login service or the shell alias, make them again once. They take the place of the old ones, with their config and what
you added to them by hand:

```bash
teamrouter service install     # stops teamclaude.service, carries its settings over, starts teamrouter.service
teamrouter alias --install
```

**With Cargo** the order matters: the service and the alias start the old file until then, and `cargo uninstall` deletes it.

```bash
cargo install teamrouter-rs --locked
teamrouter service install                 # only if you have the login service
teamrouter alias --install                 # only if you have the shell alias
cargo uninstall teamclaude-rs
ln -s teamrouter ~/.cargo/bin/teamclaude   # keeps the old command
```

The last line is for whatever calls `teamclaude` by name: scripts, cron jobs, and in Claude Code's settings the status line
(`teamclaude statusline`) and the Stop hook (`teamclaude stop-hook`), which would fail without a word. You can write `teamrouter` there
instead. The link has to come after the `uninstall`, which would take it along.

`teamclaude-rs` gets no more versions after 0.2.0. What each old name does in detail: [docs/usage.md](docs/usage.md#the-old-name).

## Coming from the Node version

The config, the quota state, the usage history, the MITM certificates and the logs stay where they are and work with both versions.
An existing `teamclaude.json` is used as it is; a config that this port creates is called `teamrouter.json`, which the Node version
finds too. **Do not run both at once on one config:** each would refresh tokens on its own. CLI commands of one version are safe
while the other one's server runs, since they share the file lock.

1. Keep a copy. The config holds tokens, so only you may read it:

   ```bash
   (cd ~/.config && umask 077 && mkdir -p teamclaude-backup && cp -a teamclaude*.* teamclaude-backup/ && ls teamclaude-backup)
   ```

2. Stop the Node server and wait until it has exited: on the way out it writes the tokens it refreshed.
3. Install this port and start it.

Depending on how you ran the Node version:

- **From npm, started by hand.** Its commands are `teamclaude` and `teamrouter` too, so remove the package
  (`npm uninstall -g @karpeleslab/teamclaude`), or put the new file earlier in `PATH`. Check: `teamrouter version` prints
  `teamrouter-rs` in its second line.
- **With `teamclaude service`.** Run `teamrouter service install`. It stops and replaces `teamclaude.service`, which started `node`,
  and keeps the config that one was given.
- **With your own systemd unit.** Replace `node …/src/index.js` in `ExecStart` with the path to the program, for example
  `ExecStart=/usr/local/bin/teamrouter server --headless`, then `systemctl daemon-reload && systemctl restart <your unit>`.
- **With `teamclaude deploy`.** Run the installation once more with the new program. It rewrites the unit so that it starts both
  Rust and Node releases; the old releases stay.

  ```bash
  sudo TEAMROUTER_DEPLOY_BINARY=/root/teamrouter /root/teamrouter deploy install \
    https://github.com/tapyard/teamrouter-rs.git --ref main --switch-remote
  ```

  `--switch-remote` is needed because the repository is another one; without it the command refuses and changes nothing. A failure
  at any step restores everything, the repository address included. Details:
  [docs/deployment.md](docs/deployment.md#migrating-from-the-node-version).

Then check `teamrouter status` (accounts, quotas, the running version) and `teamrouter accounts` (token expiry).

### Going back

1. Stop the server and wait until it has exited. If you ran `teamrouter service install`, run `teamrouter service uninstall`: the
   other version does not know that service, and the two would share a config.
2. Start the other version again. 0.1.0: put `<program>.previous` back in its place, or
   `cargo install teamclaude-rs --version 0.1.0 --locked`, with `"autoUpdate": false` in the config, or it updates itself again. The Node version:
   `npm install -g @karpeleslab/teamclaude`, or the former path in the unit; for a deployment, `teamclaude deploy rollback`. Then
   `teamclaude service install`, if you had it.

The config and the state do **not** have to be restored from the copy: this port keeps fields it does not know and writes the files
in the same form. The copy is only for a damaged file. Refresh tokens are single-use, so an old copy of the config will probably
ask you to sign in again.

## Configuration

The file is `~/.config/teamrouter.json`, or a `teamclaude.json` that is there already (`$XDG_CONFIG_HOME` is respected,
`TEAMROUTER_CONFIG` names another path). Every field and
environment variable is in [docs/configuration.md](docs/configuration.md), an example in [config.example.json](config.example.json).

## Security

- **What it stores.** Account tokens and API keys, in the config and the files beside it, readable by you only. Request logs
  are off unless you turn them on, and contain your conversations.
- **Where it listens.** On `127.0.0.1` port 3456. To accept other machines you set `proxy.host`, and they must present
  `proxy.apiKey` or a client key. The container listens on all of its own interfaces.
- **The MITM certificate authority** is created beside the config and trusted only by the processes you point at it. It is never
  added to the system's trust store.
- **Genuine sources of this port** are the crate [`teamrouter-rs`](https://crates.io/crates/teamrouter-rs) (up to 0.2.0 also
  `teamclaude-rs`) and the repository [github.com/tapyard/teamrouter-rs](https://github.com/tapyard/teamrouter-rs) with its releases,
  nothing else. The original warns
  that TeamClaude (the Node program) is never distributed as a binary archive and that malicious copies of it exist. This port does
  ship binary archives, only as assets of its own releases, with their checksums in the crate ([check them](#prebuilt-binary)).

Report vulnerabilities privately: [SECURITY.md](SECURITY.md).

## Scope and terms of service

One person, their own accounts, and the provider's own client: Claude Code for Claude accounts, the Codex CLI for Codex accounts.
It is not a way to share subscriptions between people, and not a bridge that lets another client spend a subscription login.
Whether your use fits a provider's terms is for you to check; the maintainer's understanding, which is not legal advice, is in
[docs/compliance.md](docs/compliance.md).

## Documentation

| Page | About |
|---|---|
| [accounts](docs/accounts.md) | signing in, importing, API keys, organizations, Codex, third-party backends, a proxy per account |
| [usage](docs/usage.md) | the server, the terminal UI, commands, updating, MCP, logs |
| [configuration](docs/configuration.md) | every field and environment variable |
| [routing](docs/routing.md) | how an account is chosen, routes, pinning, spreading sessions |
| [quota](docs/quota.md) | quotas, keep-warm, waiting for a reset |
| [proxy-modes](docs/proxy-modes.md) | MITM mode, outgoing proxies |
| [deployment](docs/deployment.md) | deploying from Git, rollback |
| [local-ai](docs/local-ai.md), [vscode](docs/vscode.md) | local models; the VS Code extension |
| [compliance](docs/compliance.md) | scope and terms of service |
| [differences](docs/differences.md) | what differs from the Node version |
| [design](docs/design.md), [development](docs/development.md), [benchmarks](docs/benchmarks.md) | how it is built and measured |

## Development

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The Node program is the specification, and both are run against the same scenarios with a fake provider. See
[CONTRIBUTING.md](CONTRIBUTING.md) and [docs/development.md](docs/development.md). Changes per version are in
[CHANGELOG.md](CHANGELOG.md).

## License

MIT, see [LICENSE](LICENSE). The original program is by KarpelesLab and the TeamClaude contributors.

"Claude" and "Claude Code" are trademarks of Anthropic; "Codex" and "ChatGPT" are trademarks of OpenAI. This project is not
affiliated with, endorsed or sponsored by either of them.
