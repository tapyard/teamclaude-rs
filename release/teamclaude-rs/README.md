# teamclaude-rs is now teamrouter-rs

This crate got a new name with version 0.2.0: [`teamrouter-rs`](https://crates.io/crates/teamrouter-rs), from the repository
[github.com/tapyard/teamrouter-rs](https://github.com/tapyard/teamrouter-rs). It is the same program, an unofficial Rust port of
[TeamClaude](https://github.com/KarpelesLab/teamclaude): a local proxy for Claude Code and Codex that pools your own accounts.

Version 0.2.0 is the last one under this name. It exists so that installed copies of 0.1.0 find the way: it holds the program of
`teamrouter-rs` 0.2.0, built from the same sources, and from then on looks for updates under the new name.

**New installation:**

```bash
cargo install teamrouter-rs --locked     # the command is `teamrouter`
```

**Installed with Cargo as `teamclaude-rs`:** Cargo keeps a program under the package it came from, so change over yourself:

```bash
cargo install teamrouter-rs --locked
teamrouter service install               # only if you had `teamclaude service install`
teamrouter alias --install               # only if you had `teamclaude alias --install`
cargo uninstall teamclaude-rs
ln -s teamrouter ~/.cargo/bin/teamclaude # only if scripts, hooks or cron call `teamclaude`
```

In this order: the service and the alias start the old file until they are made again, `cargo uninstall` deletes it, and would take the
link along. Hooks are the status line (`teamclaude statusline`) and the Stop hook (`teamclaude stop-hook`) in Claude Code's settings.
`teamclaude update` prints the same steps.

**A binary you put somewhere yourself:** nothing to do. `teamclaude update`, or the background update, replaces it in its place, and
it keeps its file name.

The config `~/.config/teamclaude.json`, everything beside it, the variables `TEAMCLAUDE_*` and the addresses `/teamclaude/…` go on
working. The details are in the
[README of teamrouter-rs](https://github.com/tapyard/teamrouter-rs#coming-from-teamclaude-rs-010).

MIT, see `LICENSE`. The original program is by KarpelesLab and the TeamClaude contributors.
