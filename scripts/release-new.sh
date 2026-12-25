#!/usr/bin/env bash
# Whether <tag> can be released: it is v<version of Cargo.toml>, and crates.io does not have that version. Prints version=<version>.
#
#   scripts/release-new.sh <tag> [<index url>]
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "$version is not a version the updater installs (x.y.z)" >&2; exit 1; }
[ "$1" = "v$version" ] || { echo "the tag is $1, Cargo.toml says $version" >&2; exit 1; }
work=$(mktemp)
trap 'rm -f "$work"' EXIT
status=$(curl -sS --retry 3 -A teamclaude-rs-release -o "$work" -w '%{http_code}' "${2:-https://index.crates.io}/te/am/teamclaude-rs")
case "$status" in
  404) ;; # nothing is published yet
  200)
    # A withdrawn version counts too: its number cannot be used again.
    if jq -e --arg v "$version" 'select(.vers == $v)' "$work" >/dev/null; then
      echo "$version is on crates.io already" >&2; exit 1
    fi ;;
  *) echo "crates.io answered $status" >&2; exit 1 ;;
esac
echo "version=$version"
