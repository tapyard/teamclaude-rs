# Changelog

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
