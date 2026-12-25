# Releasing

Development happens in a private repository. The public one, `github.com/tapyard/teamrouter-rs`, receives slices: one commit per
release, without the internal files listed in `scripts/publish-slice.sh`. The crate is `teamrouter-rs` on crates.io; the program it
installs is `teamrouter`.

## Decisions

- **Name.** `teamrouter-rs`, so that `teamrouter` stays free for the authors of the original. Before 0.2.0 it was `teamclaude-rs`. This is an unofficial port and says so
  in the first lines of the README and in the description of the crate.
- **Version.** Its own, from 0.1.0. The README names the version of the original it reproduces (1.1.34), and `teamrouter version`
  prints both.
- **Where a new version comes from.** crates.io is the only authority on what the latest version is and what belongs to it: the
  sparse index (`https://index.crates.io/te/am/teamrouter-rs`) gives the versions, which of them are yanked, and the SHA-256 of
  each package.
- **Prebuilt binaries.** A server with 1 GB of memory cannot compile this. The release workflow builds static Linux binaries,
  attaches them to the GitHub release, and writes their SHA-256 into `release/binaries.json` **inside the package** before it is
  published. The updater takes the package from crates.io, checks it against the index, reads the checksum from it and accepts only
  a binary that matches. So GitHub only serves bytes, and no signing key has to be kept. `cargo binstall` is the exception: it puts its file in
  place first, and the updater checks it right after.
- **What updates what.**

  | How it was installed | `teamrouter update` | background `autoUpdate` |
  |---|---|---|
  | `cargo install teamrouter-rs` | `cargo binstall` when it is there, else `cargo install --locked` at low priority | the same |
  | a prebuilt binary put somewhere by hand | downloads, checks and replaces itself; the previous file stays beside it as `<name>.previous` | the same, when the file is the user's own |
  | `teamrouter deploy`, Docker, Nix, a build tree | says how to update that installation | nothing |

  The background check asks at most once a day, never as root, and is off with `TEAMROUTER_DISABLE_AUTOUPDATE=1` or
  `"autoUpdate": false`, as in the original. A running server is never restarted: the new version applies at the next start.
- **The old package.** Installed copies of 0.1.0 ask crates.io about `teamclaude-rs` only. So that package gets one last version,
  0.2.0: the program of `teamrouter-rs` 0.2.0, the very same binary, in archives named as 0.1.0 expects them
  (`teamclaude-rs-0.2.0-<target>.tar.gz`, with a `teamclaude` inside). `scripts/release-bridge.sh` makes the package from the same tree:
  another name, description, README and name of the program, nothing else. From then on the updater asks about `teamrouter-rs`. The
  package is not yanked, which would leave 0.1.0 without a way forward, and it gets no more versions. A copy that Cargo installed is
  told the steps that change over, since Cargo ties a program to its package. The program calls itself `teamrouter-rs` in the status
  (`server.implementation.name`), whichever package it came in.
- **The old address.** 0.1.0 downloads from `github.com/tapyard/teamclaude-rs`, which GitHub redirects since the repository was
  renamed. That lasts as long as nobody creates a repository of the old name: never do.
- **Not included:** Windows; macOS builds from source, but no binary is published because nobody has tested it there.

## Making a release

1. In the development repository: set the version in `Cargo.toml` (and `Cargo.lock`), add its section `## <version>` to
   `CHANGELOG.md`, commit.
2. `scripts/publish-slice.sh <commit> v<version>` builds the slice and checks it: the version, every relative link, a secret
   scan. It prints what it would push; the same command with `--push` tags the slice and pushes `main` and the tag to the `github`
   remote.
3. The tag starts `.github/workflows/release.yml`: the checks, the binaries for both architectures, the GitHub release, and the
   publication on crates.io.

### 0.2.0, the first under this name

The workflow publishes a package only when crates.io knows the repository as its trusted publisher, which needs a package that exists.
So this one is published by hand, together with the last `teamclaude-rs`:

1. Rename the repository on GitHub to `teamrouter-rs`, and point the remote at it:
   `git remote set-url github git@github.com:tapyard/teamrouter-rs.git`.
2. Push the slice without its tag and let the checks on `main` pass, then push the tag. The workflow stops before crates.io and leaves
   a pre-release with the archives of both packages, which no updater looks at.
3. In a clean checkout of the tag from the public repository, on Linux or macOS: `scripts/release-first.sh --dry-run`, then
   `scripts/release-first.sh`. It publishes `teamrouter-rs`, then `teamclaude-rs`, and marks the release as the latest. The token comes from
   the environment variable `CARGO_REGISTRY_TOKEN` or is typed in.
4. Set up trusted publishing for `teamrouter-rs` as it says. From the next tag on the workflow publishes by itself, and the old package is
   left alone.

The order is the point: copies of 0.1.0 act on one thing, a new version of `teamclaude-rs` in the index, and that comes last. A failure
before it changes nothing for them, and the script can be run again: it passes over what is published, and repeats the last step.

**Whose `teamrouter-rs` it is.** 0.2.0 trusts that package from then on, its next version included, and the name is free until step 3,
while everything needed to imitate the package is public after step 2. So do step 3 right after the workflow has ended. The script
publishes the old package only when the new one on crates.io is ours: it has no owner whom `teamclaude-rs` does not have, and its SHA-256 in
the index is that of the package built from the tag (`cargo package` gives the same bytes for the same tree and version of cargo; when
they differ, the files are compared one by one). It looks at the start, again right before the first publication, and once more before
the second. A `teamrouter-rs` that fails this stops it, whatever version it has. `scripts/test-release-first.sh` plays all of this
through against a crates.io of its own.
