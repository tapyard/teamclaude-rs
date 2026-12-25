#!/usr/bin/env bash
# The first publication, by hand: crates.io lets a workflow publish only a crate that exists already.
#
#   scripts/release-first.sh --dry-run     everything but the publication
#   scripts/release-first.sh               asks before it publishes; the token is typed in and kept nowhere
#
# Before: the tag v<version> is pushed to github.com/tapyard/teamclaude-rs, and its `release` workflow has ended (the job `publish`
# is skipped). Needs cargo, gh (signed in) and jq, in a clean checkout of that tag. The token comes from
# https://crates.io/settings/tokens with the scope publish-new alone and a short life; delete it afterwards.
#
# TC_ASSETS=<dir> takes the archives from a directory (scripts/release-binaries.sh) in the place of GitHub, for a dry run.
set -euo pipefail
cd "$(dirname "$0")/.."
repo=tapyard/teamclaude-rs
dry=
case "${1:-}" in --dry-run) dry=1 ;; '') ;; *) echo "unknown option $1" >&2; exit 2 ;; esac
[ -n "$dry" ] || [ -z "${TC_ASSETS:-}" ] || { echo "TC_ASSETS is for --dry-run" >&2; exit 2; }
cargo=(cargo)
dcargo=${DCARGO:-$HOME/.local/bin/dcargo}
if [ -x "$dcargo" ]; then cargo=("$dcargo"); if [ -x scripts/cargo.sh ]; then cargo=(scripts/cargo.sh); fi; fi
unset TC_LANE CARGO_TARGET_DIR
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
tag=v$version

echo "== The checkout is $tag, and crates.io does not have it"
if [ -z "${TC_ASSETS:-}" ]; then
  [ -z "$(git status --porcelain)" ] || { echo "the checkout is not clean" >&2; exit 1; }
  [ "$(git describe --tags --exact-match 2>/dev/null)" = "$tag" ] || { echo "HEAD is not at $tag" >&2; exit 1; }
  scripts/release-new.sh "$tag"
fi

work=$(mktemp -d)
# The list of the checksums belongs into the package and not into the repository.
cp release/binaries.json "$work/before.json"
trap 'cp "$work/before.json" release/binaries.json; rm -rf "$work"' EXIT
echo "== The archives of the GitHub release"
if [ -n "${TC_ASSETS:-}" ]; then
  mkdir -p "$work/$tag" && cp "$TC_ASSETS"/* "$work/$tag/"
  base=file://$work
else
  gh release download "$tag" --repo "$repo" --dir "$work/$tag"
  for archive in "$work/$tag"/*.tar.gz; do gh attestation verify "$archive" --repo "$repo" >/dev/null; done
  base=https://github.com/$repo/releases/download
fi
(cd "$work/$tag" && sha256sum -c SHA256SUMS)
cp "$work/$tag/binaries.json" release/binaries.json
scripts/release-verify.sh "$base"

echo "== The package builds, and the program in it starts"
scripts/release-check.sh --allow-dirty
"${cargo[@]}" publish --dry-run --locked --allow-dirty --no-verify

if [ -n "$dry" ]; then echo "dry run: nothing is published"; exit 0; fi
echo
echo "Next: cargo publish of teamclaude-rs $version. This cannot be taken back; a version can only be yanked."
read -r -p "Type the version to go on: " answer
[ "$answer" = "$version" ] || { echo "stopped" >&2; exit 1; }
read -r -s -p "crates.io token: " token; echo
# In a file that goes with this script: scripts/cargo.sh puts the variables of cargo on a command line, which `ps` shows.
(umask 077; printf '%s' "$token" > "$work/token"); unset token
CARGO_REGISTRY_CREDENTIAL_PROVIDER="cargo:token-from-stdout cat $work/token" \
  "${cargo[@]}" publish --locked --allow-dirty --no-verify
rm -f "$work/token"
gh release edit "$tag" --repo "$repo" --prerelease=false --latest

cat <<EOF

Published. So that the next tag publishes itself:
  1. https://crates.io/crates/teamclaude-rs/settings -> Trusted Publishing -> Add: GitHub, owner tapyard, repository teamclaude-rs,
     workflow release.yml, environment crates-io.
  2. gh api -X PUT repos/$repo/environments/crates-io
     gh variable set CRATES_IO_TRUSTED --repo $repo --body true
  3. Delete the token at https://crates.io/settings/tokens.
EOF
