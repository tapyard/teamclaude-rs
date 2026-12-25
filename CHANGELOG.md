# Changelog

## 0.2.0

**teamclaude-rs is now teamrouter-rs**, and the command `teamrouter`. The original is on its way to the name TeamRouter
([its issue #72](https://github.com/KarpelesLab/teamclaude/issues/72)), because it pools more than Claude accounts. Nothing that is installed, scripted
or configured under the old name stops working; [what each old name does](docs/usage.md#the-old-name).

- New: the crate `teamrouter-rs`, the repository `github.com/tapyard/teamrouter-rs` (the old address leads there), the command, all
  texts, the variables `TEAMROUTER_*`, the addresses `/teamrouter/…` in the documentation, the login
  service `teamrouter.service`, the marker of the shell alias, the names in the container image and in the Nix flake.
- An existing `teamclaude.json` is used where it is, with every file beside it. Only a new installation gets `teamrouter.json`, which
  the Node version and 0.1.0 find too. With both there, `teamrouter.json` is used, and the log says so.
- Unchanged for other programs: the JSON of the control routes and of MCP, error codes, headers of answers, and the names of a
  `deploy`ment on a server. One value differs: `server.implementation.name` in the status is `teamrouter-rs` now.
- `service install` and `alias --install` take the place of what they made under the old name. The service keeps its config, its
  systemd drop-ins and what was added to the definition by hand, also when it is installed again; what it cannot keep it names. The alias
  calls the program that installs it, not another one of that name that comes first on `PATH`.
- Copies of 0.1.0 find the new name by themselves, through a last version of `teamclaude-rs`. One that Cargo installed cannot be replaced:
  `teamclaude update` prints [the steps](README.md#coming-from-teamclaude-rs-010).
- A header for usage dimensions such as `x-teamrouter-project` is also read as `x-teamclaude-project`, and the other way round.
- NixOS and Home Manager: `services.teamrouter`; `services.teamclaude` works with a warning. User, group, state directory and config
  keep the old name where `stateVersion` is older than 27.05.

## 0.1.0

First public release: an unofficial Rust port of [TeamClaude](https://github.com/KarpelesLab/teamclaude) 1.1.34, as developed in the
[DZamataev fork](https://github.com/DZamataev/teamclaude).

- A local proxy for Claude Code and Codex that pools your own accounts and rotates on quota, with the original's commands,
  addresses, terminal UI and MCP endpoint.
- Reads and writes the same `teamclaude.json` and state file, so you can switch from the Node version and back.
- No web dashboard. Every deliberate difference is listed in [docs/differences.md](docs/differences.md).
- `teamclaude update` and `autoUpdate` take new versions from crates.io.
- Published as the crate `teamclaude-rs` (`cargo install teamclaude-rs`, `cargo binstall teamclaude-rs`) and as static Linux
  binaries on the GitHub release.
