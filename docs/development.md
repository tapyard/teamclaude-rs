# Development

How to work on the code. What a change has to fit is in [CONTRIBUTING.md](../CONTRIBUTING.md), how the code is laid out in
[design.md](design.md).

## The original

The Node program is the specification of this port: TeamClaude 1.1.34, commit `6d327ce` of the
[DZamataev fork](https://github.com/DZamataev/teamclaude) (branch `dzamataev/develop`) of
[KarpelesLab/teamclaude](https://github.com/KarpelesLab/teamclaude). Its `src/` and `test/` are what you read before changing
behaviour.

The comparison, the benchmarks and `scripts/node-suite.sh` run it from `tmp/node` in your checkout (`tmp/` is not tracked):

```bash
git clone https://github.com/DZamataev/teamclaude tmp/teamclaude
mkdir -p tmp/node && git -C tmp/teamclaude archive 6d327ce | tar x -C tmp/node
```

Run it only with a throwaway `HOME` and `XDG_CONFIG_HOME`, so that it cannot reach your real accounts.

## Building and testing

Rust 1.89 or newer and a C compiler (for `ring` and the bundled SQLite). The tests also use `git` and a POSIX shell, and they run
on Linux.

```bash
cargo build
cargo test                                   # everything
cargo test --lib account_manager::           # one module, while working
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

A static Linux binary, the kind a release carries:

```bash
rustup target add x86_64-unknown-linux-musl  # and musl-gcc: the musl-tools package on Debian and Ubuntu
cargo build --release --locked --target x86_64-unknown-linux-musl
```

`scripts/build-release.sh` does the same where there is no `musl-gcc` and no musl target, by keeping what it needs under `tmp/`,
and can cross-build for the other architecture (`scripts/build-release.sh aarch64-unknown-linux-musl` on x86_64). The release
workflow runs this script; how a release is put together is in [release.md](release.md).

`compare/decisions/run.sh` calls Cargo through `scripts/cargo.sh`, a wrapper for a machine where Cargo lives in a container and
one heavy build may run at a time. Set `DCARGO=cargo` to use your own `cargo` there.

## Comparing with the original

| Command | What it checks | Needs |
|---|---|---|
| `node compare/run.mjs` | the same scenarios against Node and Rust, with a fake provider; see [compare/README.md](../compare/README.md) | Node 26, `unshare`, `ip`, `script`, `tmp/node`, `target/release/teamclaude` |
| `scripts/node-suite.sh` | the original's own whole-program tests, run against the Rust binary | the same |
| `compare/decisions/run.sh` | the choice of account, operation by operation, over random pools; see [its README](../compare/decisions/README.md) | Node, `tmp/node` |
| `node bench/run.mjs` | memory and latency of both, see [benchmarks.md](benchmarks.md) | Node, `taskset`, `unshare`, `tmp/node` |
| `scripts/check-image.sh` | the container image, built both ways and run with fake accounts | rootless podman, `python3` |
| `scripts/check-nix.sh` | the Nix package and modules | rootless podman, network |

`compare/run.mjs` and `node-suite.sh` use `target/release/teamclaude` unless told otherwise, so build it first
(`cargo build --release`).

## Code

- One Rust module per JS module, the same name with underscores: `src/codex-quota.js` → `src/codex_quota.rs`. A large module is a
  directory (`src/account_manager/…`). Function names are kept, in snake_case, so that both versions can be read side by side.
- Behaviour is what the JS code does, including the order of keys, number formatting, rounding, message texts, what counts as
  truthy, and what happens with malformed input. A bug in the JS code is not copied silently: it goes into
  [differences.md](differences.md) with what the port does instead.
- Comments carry over the reason behind a non-obvious rule, briefly. The JS comments are not translated wholesale.
- No `unwrap`, `expect` or indexing that input from a file, a client or an upstream can trip. No `unsafe` without a stated reason.
- No `#[allow(...)]` to get past clippy unless the line says why. No ignored tests.
- No blocking work on the runtime thread beyond the small file reads and writes that the original also does synchronously.
- Never hold a `RefCell` borrow across an `.await`.

## Tests

Every `test(...)`/`it(...)` of the original has a counterpart. Unit tests of a module live in `src/<module>/tests.rs` or
`src/<module>_tests.rs`; tests that need the whole program live in `tests/`. Directly above each Rust test, one marker line per JS
case it covers gives the file and line of the `test(` call in the original:

```rust
// js: codex-quota.test.js:41
// js: codex-quota.test.js:57
#[test]
fn spent_window_blocks_until_reset() {
```

The marker claims that the Rust test checks the same thing with the same inputs and expected values, so it does not go above a
weaker test. A case that only says something about Node itself has no counterpart.

Tests check the mechanism, not the clock: no sleeps, no short deadlines. Time comes from `clock`, which tests can set. Tests use
only fake accounts, loopback servers and temporary directories, and never read the real `HOME`. The support code is described in
[design.md](design.md#10-tests).

Fake credentials in tests keep the original's strings. If the secret scan (`gitleaks dir --redact .`) flags such a line, end it
with `// gitleaks:allow`.
