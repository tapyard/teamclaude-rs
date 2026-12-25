# teamclaude-rs

[![crates.io](https://img.shields.io/crates/v/teamclaude-rs.svg)](https://crates.io/crates/teamclaude-rs)
[![CI](https://github.com/tapyard/teamclaude-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/tapyard/teamclaude-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

English | [Русский](README.ru.md)

A local proxy for [Claude Code](https://claude.ai/claude-code) and [Codex](https://github.com/openai/codex) that pools your own
accounts and moves on to the next one when a quota runs out, so long-running agent sessions keep going instead of stopping on a
429.

**This is an unofficial Rust port** of [TeamClaude](https://github.com/KarpelesLab/teamclaude) by KarpelesLab (MIT) and of the
[DZamataev fork](https://github.com/DZamataev/teamclaude) of it, reproducing version 1.1.34. It is not made or endorsed by the
authors of TeamClaude, by Anthropic or by OpenAI. The program it installs is called `teamclaude`; it reads the same config, has the
same commands and answers at the same addresses, so you can switch from the Node version and back.

**It is for one person:** you run many coding-agent sessions, you have more than one Claude or ChatGPT account of your own, and you
do not want to sign into the next one by hand. It is not for [sharing accounts](#scope-and-terms-of-service).

What differs from the original: there is **no web dashboard** (the terminal UI, `teamclaude status` and the MCP endpoint are all
there), version numbers are its own, and updates come from crates.io instead of npm. Every other deliberate difference is listed in
[docs/differences.md](docs/differences.md).

Why a port: a small server. Under the same load on one CPU core:

| | TeamClaude 1.1.34 (Node 26) | teamclaude-rs |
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
cargo install teamclaude-rs --locked
```

With [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), which fetches the prebuilt binary of the GitHub release
instead of compiling:

```bash
cargo binstall teamclaude-rs
```

Compiling needs more memory than a server with 1 GB has. There, use a prebuilt binary.

### Prebuilt binary

Each [release](https://github.com/tapyard/teamclaude-rs/releases) carries static Linux binaries for x86_64 and aarch64 that do
not depend on the system's glibc. The expected SHA-256 of each archive is inside the crate published on crates.io, so take the
file from GitHub and the checksum from crates.io:

```bash
version=0.1.0
target=x86_64-unknown-linux-musl      # or aarch64-unknown-linux-musl
name=teamclaude-rs-$version-$target

curl -sSfLO https://github.com/tapyard/teamclaude-rs/releases/download/v$version/$name.tar.gz
curl -sSfL https://static.crates.io/crates/teamclaude-rs/teamclaude-rs-$version.crate \
  | tar -xzO teamclaude-rs-$version/release/binaries.json     # "sha256" of your target
sha256sum $name.tar.gz                                        # must be the same

tar -xzf $name.tar.gz
mkdir -p ~/.local/bin && install -m 755 $name/teamclaude ~/.local/bin/teamclaude
```

A binary you put somewhere yourself can later update itself ([Updating](#updating)) when the file and its directory are yours.
One that belongs to root is updated with `sudo teamclaude update`.

### From source

```bash
git clone https://github.com/tapyard/teamclaude-rs
cd teamclaude-rs
cargo build --release --locked      # target/release/teamclaude
```

A static binary for another machine: see [docs/development.md](docs/development.md#building-and-testing).

### Docker

No image is published; build it from a clone. Mount a directory, not a single file, because saving the config replaces the file.

```bash
docker build -t teamclaude .
docker run --rm -it -v "$PWD/data:/data" teamclaude login
docker run -d -p 3456:3456 -v "$PWD/data:/data" teamclaude
```

Clients outside the container must present `proxy.apiKey` from `data/teamclaude.json`. More:
[Running in a container](docs/usage.md#running-in-a-container).

### Nix

```bash
nix run github:tapyard/teamclaude-rs -- help
```

The flake also has a NixOS module and a Home Manager module: [nix/README.md](nix/README.md).

## Quick start

Claude Code:

```bash
teamclaude login      # sign in through the browser; once for each account
teamclaude server     # the proxy, with a terminal UI
teamclaude run        # in another terminal: Claude Code through the proxy
```

Already signed in to Claude Code? `teamclaude import` takes that login instead. Claude Code still needs a login of its own: the
accounts of the pool are what the proxy uses towards the provider. Over SSH, `login` prints a link you can open anywhere and takes
the pasted code back.

Codex (experimental):

```bash
teamclaude login --codex      # once for each account
teamclaude server
eval "$(teamclaude env)"      # in the shell where you start Codex
codex
```

API keys, third-party backends, several organizations under one email, and a proxy per account are in
[docs/accounts.md](docs/accounts.md).

## Everyday commands

```bash
teamclaude accounts            # accounts, their tier and token state
teamclaude status              # live quotas, needs a running server
teamclaude attach              # the terminal UI of a server running in the background
teamclaude switch <name>       # prefer this account
teamclaude disable <name>      # take an account out of rotation (enable brings it back)
teamclaude priority <name> 1   # rotation order, lower goes first
teamclaude cordon <name>       # no new conversations on it, running ones finish
teamclaude alias --install     # make plain `claude` go through the proxy
teamclaude help                # everything else
```

All of them: [docs/usage.md](docs/usage.md).

## Updating

```bash
teamclaude update      # install the newest version
teamclaude version     # this version, and the TeamClaude version it reproduces
```

New versions come from crates.io. What updates what:

| How it was installed | `teamclaude update` | Background `autoUpdate` |
|---|---|---|
| `cargo install teamclaude-rs` | `cargo binstall` when it is there, else `cargo install --locked` at low priority | the same |
| a prebuilt binary put somewhere by hand | downloads, checks and replaces itself; the previous file stays beside it as `teamclaude.previous` | the same, when the file is your own |
| `teamclaude deploy`, Docker, Nix, a build tree | says how to update that installation | nothing |

Without cargo-binstall an update of a Cargo installation means compiling; in the background that happens only for a server with at
least 4 GB of memory free, and otherwise you are told the command.

The background check asks at most once a day and never runs as root. A running server is never restarted: the new version applies
at the next start. **To turn it off**, set `TEAMCLAUDE_DISABLE_AUTOUPDATE=1` or put `"autoUpdate": false` in the config. More:
[docs/usage.md](docs/usage.md#updating).

## Running as a service

```bash
teamclaude service install     # a systemd user unit on Linux, a LaunchAgent on macOS
teamclaude service status
```

On a server where you are not logged in, also run `loginctl enable-linger`. For a system service, or deployments from a Git ref with
health check and rollback, see [docs/deployment.md](docs/deployment.md).

## Coming from the Node version

The config, the quota state, the usage history, the MITM certificates and the logs stay where they are and work with both versions.
**Do not run both at once on one config:** each would refresh tokens on its own. CLI commands of one version are safe while the
other one's server runs, since they share the file lock.

1. Keep a copy. The config holds tokens, so only you may read it:

   ```bash
   (cd ~/.config && umask 077 && mkdir -p teamclaude-backup && cp -a teamclaude*.* teamclaude-backup/ && ls teamclaude-backup)
   ```

2. Stop the Node server and wait until it has exited: on the way out it writes the tokens it refreshed.
3. Install this port and start it.

Depending on how you ran the Node version:

- **From npm, started by hand.** Remove the package (`npm uninstall -g @karpeleslab/teamclaude`), or put the new file earlier in
  `PATH`. Check: `teamclaude help` does not mention `dashboard`.
- **With `teamclaude service`.** After replacing the program, run `teamclaude service install` again, so that the unit starts the
  program and not `node`.
- **With your own systemd unit.** Replace `node …/src/index.js` in `ExecStart` with the path to the program, for example
  `ExecStart=/usr/local/bin/teamclaude server --headless`, then `systemctl daemon-reload && systemctl restart teamclaude`.
- **With `teamclaude deploy`.** Run the installation once more with the new program. It rewrites the unit so that it starts both
  Rust and Node releases; the old releases stay.

  ```bash
  sudo TEAMCLAUDE_DEPLOY_BINARY=/root/teamclaude /root/teamclaude deploy install \
    https://github.com/tapyard/teamclaude-rs.git --ref main --switch-remote
  ```

  `--switch-remote` is needed because the repository is another one; without it the command refuses and changes nothing. A failure
  at any step restores everything, the repository address included. Details:
  [docs/deployment.md](docs/deployment.md#migrating-from-the-node-version).

Then check `teamclaude status` (accounts, quotas, the running version) and `teamclaude accounts` (token expiry).

### Going back

1. Stop the server and wait until it has exited.
2. Start the Node version again: `npm install -g @karpeleslab/teamclaude`, or the former path in the unit; for a deployment,
   `teamclaude deploy rollback`.

The config and the state do **not** have to be restored from the copy: this port keeps fields it does not know and writes the files
in the same form. The copy is only for a damaged file. Refresh tokens are single-use, so an old copy of the config will probably
ask you to sign in again.

## Configuration

The file is `~/.config/teamclaude.json` (`$XDG_CONFIG_HOME` is respected, `TEAMCLAUDE_CONFIG` names another path). Every field and
environment variable is in [docs/configuration.md](docs/configuration.md), an example in [config.example.json](config.example.json).

## Security

- **What it stores.** Account tokens and API keys, in `teamclaude.json` and the files beside it, readable by you only. Request logs
  are off unless you turn them on, and contain your conversations.
- **Where it listens.** On `127.0.0.1` port 3456. To accept other machines you set `proxy.host`, and they must present
  `proxy.apiKey` or a client key. The container listens on all of its own interfaces.
- **The MITM certificate authority** is created beside the config and trusted only by the processes you point at it. It is never
  added to the system's trust store.
- **Genuine sources of this port** are the crate [`teamclaude-rs`](https://crates.io/crates/teamclaude-rs) and the repository
  [github.com/tapyard/teamclaude-rs](https://github.com/tapyard/teamclaude-rs) with its releases, nothing else. The original warns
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

## Renaming to TeamRouter

The original is gradually renaming TeamClaude to TeamRouter. The new name is accepted everywhere here too: the variables
`TEAMROUTER_*` (they win over `TEAMCLAUDE_*`), the addresses `/teamrouter/…`, the file `~/.config/teamrouter.json` when it exists,
and `teamrouter` as a second name of the command (`ln -s teamclaude teamrouter`). The old names remain the main ones.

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
