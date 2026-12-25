#!/usr/bin/env bash
# The first publication under the name teamrouter-rs, and with it the last one of teamclaude-rs, by hand: crates.io lets a workflow
# publish only a crate that exists already, and the old package gets no more versions after this. Works on Linux and macOS.
#
#   scripts/release-first.sh --dry-run     everything but the publication
#   scripts/release-first.sh [--yes]       asks before it publishes; --yes does not
#
# The token is typed in, or taken from CARGO_REGISTRY_TOKEN, so that nobody has to type it:
#   CARGO_REGISTRY_TOKEN=$(<a password manager's command>) scripts/release-first.sh
# It is kept nowhere. It comes from https://crates.io/settings/tokens, with a short life and the scopes publish-new and
# publish-update; delete it afterwards.
#
# Before: the repository is renamed to teamrouter-rs, the tag v<version> is pushed, and its `release` workflow has ended (the job
# `publish` is skipped). Needs cargo, curl, gh (signed in) and jq, in a clean checkout of that tag.
#
# The order leaves nothing half-done. Installed copies act only on what crates.io lists, so: first every archive can be downloaded,
# from the old address too; then the new package, which nobody looks for yet; the old one last, since it sends every copy of 0.1.0 to
# 0.2.0, whose updater trusts teamrouter-rs from then on. So before that the teamrouter-rs on crates.io is proven to be ours: its owners
# and its files. The same goes for whatever is found published at the start. After a failure, the last step included, run it again:
# what is published is passed over.
#
# TC_ASSETS=<dir> takes the archives from a directory (scripts/release-binaries.sh) in the place of GitHub, for a dry run.
set -euo pipefail
token=${CARGO_REGISTRY_TOKEN:-}; unset CARGO_REGISTRY_TOKEN # no program started from here needs to see it
unset TC_LANE CARGO_TARGET_DIR
cd "$(dirname "$0")/.."
. scripts/release-lib.sh
dry=; yes=
for option in "$@"; do case "$option" in --dry-run) dry=1 ;; --yes) yes=1 ;; *) echo "unknown option $option" >&2; exit 2 ;; esac; done
[ -n "$dry" ] || [ -z "${TC_ASSETS:-}" ] || { echo "TC_ASSETS is for --dry-run" >&2; exit 2; }
scripts/release-bridge.sh --applies || { echo "$version has no package under the old name: the workflow publishes it" >&2; exit 1; }
tag=v$version

# look: what crates.io has now, in have_new and have_old. A teamrouter-rs of somebody else ends the script.
look() {
  local rows
  rows=$(index_of "$crate") || exit 1
  [ -z "$rows" ] || same_owners "$crate" "$old_crate" || exit 1
  have_new=; have_old=
  if published "$crate" "$version"; then have_new=1; fi
  if published "$old_crate" "$version"; then have_old=1; fi
}
# prove: that what it has is what was built here. Not while the index still lags behind a publication.
prove() {
  [ -z "$have_new" ] || same_package "$crate" "$version" "$PWD/target/package/$crate-$version.crate" || exit 1
  [ -z "$have_old" ] || same_package "$old_crate" "$version" "$bridge/target/package/$old_crate-$version.crate" || exit 1
}

echo "== The checkout is $tag, and what crates.io has of it"
have_new=; have_old=
if [ -z "${TC_ASSETS:-}" ]; then
  [ -z "$(git status --porcelain)" ] || { echo "the checkout is not clean" >&2; exit 1; }
  [ "$(git describe --tags --exact-match 2>/dev/null)" = "$tag" ] || { echo "HEAD is not at $tag" >&2; exit 1; }
  look
fi
echo "$crate $version: $([ -n "$have_new" ] && echo published || echo "not yet")"
echo "$old_crate $version: $([ -n "$have_old" ] && echo published || echo "not yet")"

mkdir -p tmp
# Not in /tmp: cargo runs in a container on some machines, and looks for a git checkout above.
work=$(mktemp -d "$PWD/tmp/first.XXXXXX")
# The list of the checksums belongs into the package and not into the repository.
cp release/binaries.json "$work/before.json"
trap 'cp "$work/before.json" release/binaries.json; rm -rf "$work"' EXIT
echo "== The archives of the GitHub release"
assets=$work/$tag
if [ -n "${TC_ASSETS:-}" ]; then
  mkdir -p "$assets" && cp "$TC_ASSETS"/* "$assets/"
  base=file://$(jq -rn --arg path "$work" '$path | split("/") | map(@uri) | join("/")'); old_base=$base
else
  gh release download "$tag" --repo "$repo" --dir "$assets"
  for archive in "$assets"/*.tar.gz; do gh attestation verify "$archive" --repo "$repo" >/dev/null; done
  base=https://github.com/$repo/releases/download
  # Where 0.1.0 looks: GitHub has to redirect the old name.
  old_base=https://github.com/$old_repo/releases/download
fi
check_sums "$assets/SHA256SUMS"
cp "$assets/binaries.json" release/binaries.json
scripts/release-verify.sh "$base"
scripts/release-verify.sh "$old_base" "$assets/$old_crate.binaries.json"

echo "== The packages"
bridge=$work/bridge
scripts/release-bridge.sh "$bridge" "$assets/$old_crate.binaries.json"
# It takes minutes to install, which was done before it was published.
scripts/release-check.sh --allow-dirty ${have_new:+--no-install}
# Its program is the same; that it installs was checked by the workflow.
scripts/release-check.sh --allow-dirty --no-install --dir "$bridge"
publish() { # <Cargo.toml> [<option>…]
  local manifest=$1; shift
  "${cargo[@]}" publish --locked --allow-dirty --no-verify --manifest-path "$manifest" "$@"
}
prove
[ -n "$have_new" ] || publish "$PWD/Cargo.toml" --dry-run
[ -n "$have_old" ] || publish "$bridge/Cargo.toml" --dry-run
if [ -n "$dry" ]; then echo "dry run: nothing is published"; exit 0; fi

if [ -z "$have_new" ] || [ -z "$have_old" ]; then
  echo
  echo "Next: cargo publish of$([ -n "$have_new" ] || echo " $crate $version,") $old_crate $version. This cannot be taken back; a version can only be yanked."
  if [ -z "$yes" ]; then
    read -r -p "Type the version to go on: " answer
    [ "$answer" = "$version" ] || { echo "stopped" >&2; exit 1; }
  fi
  if [ -z "$token" ]; then read -r -s -p "crates.io token: " token; echo; fi
  # In a file that goes with this script: scripts/cargo.sh puts the variables of cargo on a command line, which `ps` shows. By a
  # relative path, since cargo takes the setting apart at every space and the checkout may lie under one.
  token_file=tmp/$(basename "$work")/token
  (umask 077; printf '%s' "$token" > "$token_file"); unset token
  export CARGO_REGISTRY_CREDENTIAL_PROVIDER="cargo:token-from-stdout cat $token_file"
  # Once more, right before: somebody may have taken the name while this was built or waited for an answer. After this look crates.io
  # itself refuses a name that somebody else has.
  look
  prove
  # cargo waits until crates.io lists what it published.
  [ -n "$have_new" ] || publish "$PWD/Cargo.toml"
  look
  [ -n "$have_new" ] || { echo "crates.io does not list $crate $version yet; run this again in a few minutes" >&2; exit 1; }
  prove
  [ -n "$have_old" ] || publish "$bridge/Cargo.toml"
  unset CARGO_REGISTRY_CREDENTIAL_PROVIDER
  rm -f "$token_file"
fi
gh release edit "$tag" --repo "$repo" --prerelease=false --latest || {
  echo "Both packages are published, but the release is not marked as the latest yet: run this again." >&2
  exit 1
}

cat <<EOF

Published. So that the next tag publishes itself:
  1. https://crates.io/crates/$crate/settings -> Trusted Publishing -> Add: GitHub, owner ${repo%/*}, repository ${repo#*/},
     workflow release.yml, environment crates-io.
  2. gh api -X PUT repos/$repo/environments/crates-io
     gh variable set CRATES_IO_TRUSTED_FOR --repo $repo --body $crate
  3. If https://crates.io/crates/$old_crate/settings has a trusted publisher, remove it: that package gets no more versions.
  4. Delete the token at https://crates.io/settings/tokens.
Never create a repository named $old_repo again: the redirect that copies of 0.1.0 follow would end.
EOF
