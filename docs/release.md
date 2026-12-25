# Releasing

Development happens in a private repository. The public one, `github.com/tapyard/teamclaude-rs`, receives slices: one commit per
release, without the internal files listed in `scripts/publish-slice.sh`. The crate is `teamclaude-rs` on crates.io; the program it
installs is `teamclaude`.

## Decisions

- **Name.** `teamclaude-rs`, so that `teamclaude` stays free for the authors of the original. This is an unofficial port and says so
  in the first lines of the README and in the description of the crate.
- **Version.** Its own, from 0.1.0. The README names the version of the original it reproduces (1.1.34), and `teamclaude version`
  prints both.
- **Where a new version comes from.** crates.io is the only authority on what the latest version is and what belongs to it: the
  sparse index (`https://index.crates.io/te/am/teamclaude-rs`) gives the versions, which of them are yanked, and the SHA-256 of
  each package.
- **Prebuilt binaries.** A server with 1 GB of memory cannot compile this. The release workflow builds static Linux binaries,
  attaches them to the GitHub release, and writes their SHA-256 into `release/binaries.json` **inside the package** before it is
  published. The updater takes the package from crates.io, checks it against the index, reads the checksum from it and accepts only
  a binary that matches. So GitHub only serves bytes, and no signing key has to be kept. `cargo binstall` is the exception: it puts its file in
  place first, and the updater checks it right after.
- **What updates what.**

  | How it was installed | `teamclaude update` | background `autoUpdate` |
  |---|---|---|
  | `cargo install teamclaude-rs` | `cargo binstall` when it is there, else `cargo install --locked` at low priority | the same |
  | a prebuilt binary put somewhere by hand | downloads, checks and replaces itself; the previous file stays beside it as `teamclaude.previous` | the same, when the file is the user's own |
  | `teamclaude deploy`, Docker, Nix, a build tree | says how to update that installation | nothing |

  The background check asks at most once a day, never as root, and is off with `TEAMCLAUDE_DISABLE_AUTOUPDATE=1` or
  `"autoUpdate": false`, as in the original. A running server is never restarted: the new version applies at the next start.
- **Not included:** Windows; macOS builds from source, but no binary is published because nobody has tested it there.

## Making a release

1. In the development repository: set the version in `Cargo.toml` (and `Cargo.lock`), add its section `## <version>` to
   `CHANGELOG.md`, commit.
2. `scripts/publish-slice.sh <commit> v<version>` builds the slice and checks it: the version, every relative link, a secret
   scan. It prints what it would push; the same command with `--push` tags the slice and pushes `main` and the tag to the `github`
   remote.
3. The tag starts `.github/workflows/release.yml`: the checks, the binaries for both architectures, the GitHub release, and the
   publication on crates.io.
4. The first version only: the workflow stops before crates.io, which lets a workflow publish just a crate that exists. In a clean
   checkout of the tag from the public repository, run `scripts/release-first.sh --dry-run`, then `scripts/release-first.sh`; it
   says what to set up so that the next tag publishes itself.
