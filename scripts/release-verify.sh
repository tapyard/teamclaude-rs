#!/usr/bin/env bash
# Whether the archives which a binaries.json names lie where the updater will look for them, unchanged. To be run before the
# package is published: from then on every installed copy acts on it.
#
#   scripts/release-verify.sh [<base url> [<binaries.json>]]
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/release-lib.sh
base=${1:-https://github.com/$repo/releases/download}
list=${2:-release/binaries.json}
[ "$(jq -r .version "$list")" = "$version" ] || { echo "$list is not of $version" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Both, or a server of the missing kind would be told of a version it cannot install.
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  IFS=$'\t' read -r archive sha256 size < <(jq -r --arg t "$target" '.binaries[$t] // {} | [.archive // "", .sha256 // "", .size // 0] | @tsv' "$list")
  [ -n "$archive" ] || { echo "$list has no $target" >&2; exit 1; }
  # Without credentials, as an updater asks. GitHub may need a moment after the release.
  curl -sSfL --retry 5 --retry-delay 5 --retry-all-errors -o "$work/$archive" "$base/v$version/$archive"
  [ "$(size_of "$work/$archive")" = "$size" ] || { echo "$archive: wrong size" >&2; exit 1; }
  [ "$(sha256_of "$work/$archive")" = "$sha256" ] || { echo "$archive: wrong SHA-256" >&2; exit 1; }
  echo "ok: $base/v$version/$archive"
done
