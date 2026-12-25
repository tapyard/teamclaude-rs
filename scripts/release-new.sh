#!/usr/bin/env bash
# Whether <tag> can be released: it is v<version of Cargo.toml>, and crates.io does not have that version. Prints version=<version>.
#
#   scripts/release-new.sh <tag> [<index url>]
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/release-lib.sh
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "$version is not a version the updater installs (x.y.z)" >&2; exit 1; }
[ "$1" = "v$version" ] || { echo "the tag is $1, Cargo.toml says $version" >&2; exit 1; }
if published "$crate" "$version" "${2:-}"; then echo "$version is on crates.io already" >&2; exit 1; fi
echo "version=$version"
