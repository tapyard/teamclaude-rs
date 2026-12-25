#!/usr/bin/env bash
# Whether the archives which release/binaries.json names lie where the updater will look for them, unchanged. To be run before the
# package is published: from then on every installed copy acts on it.
#
#   scripts/release-verify.sh [<base url>]
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
base=${1:-https://github.com/tapyard/teamclaude-rs/releases/download}
[ "$(jq -r .version release/binaries.json)" = "$version" ] || { echo "release/binaries.json is not of $version" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Both, or a server of the missing kind would be told of a version it cannot install.
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  IFS=$'\t' read -r archive sha256 size < <(jq -r --arg t "$target" '.binaries[$t] | [.archive, .sha256, .size] | @tsv' release/binaries.json)
  [ -n "$archive" ] || { echo "release/binaries.json has no $target" >&2; exit 1; }
  # Without credentials, as an updater asks. GitHub may need a moment after the release.
  curl -sSfL --retry 5 --retry-delay 5 --retry-all-errors -o "$work/$archive" "$base/v$version/$archive"
  [ "$(stat -c %s "$work/$archive")" = "$size" ] || { echo "$archive: wrong size" >&2; exit 1; }
  echo "$sha256  $work/$archive" | sha256sum -c --quiet
  echo "ok: $archive"
done
