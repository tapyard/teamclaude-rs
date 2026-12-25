#!/usr/bin/env bash
# The package as crates.io will get it: what is in it, that it builds by itself, and that the program installed from it starts.
# Publishes nothing. Works on Linux and macOS.
#
#   scripts/release-check.sh [--allow-dirty] [--offline] [--no-install] [--dir <directory>]
#
# --offline: with the crates already downloaded. --no-install: only what is in it. --dir: the package in that directory, for the
# one scripts/release-bridge.sh writes.
set -euo pipefail
unset TC_LANE CARGO_TARGET_DIR # the package is looked for in target/
cd "$(dirname "$0")/.."
. scripts/release-lib.sh
flags=(--locked); install=1; dir=$PWD
while [ $# -gt 0 ]; do
  case "$1" in
    --allow-dirty | --offline) flags+=("$1") ;;
    --no-install) install= ;;
    --dir) dir=$(cd "$2" && pwd); shift ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
name=$(sed -n 's/^name = "\(.*\)"$/\1/p' "$dir/Cargo.toml" | head -1)
program=$(sed -n 's/^default-run = "\(.*\)"$/\1/p' "$dir/Cargo.toml")
flags+=(--manifest-path "$dir/Cargo.toml")

list=$("${cargo[@]}" package --list "${flags[@]}" | tr -d '\r')
strange=$(grep -vE '^(src/.*\.rs|release/binaries\.json|Cargo\.(toml|toml\.orig|lock)|LICENSE|README\.md|CHANGELOG\.md|\.cargo_vcs_info\.json)$' <<<"$list" || true)
strange+=$(grep -E '(^|/)(tests|.*_tests|fixtures)(\.rs|/)' <<<"$list" || true)
[ -z "$strange" ] || { echo "unexpected in the package:" >&2; echo "$strange" >&2; exit 1; }
for needed in src/main.rs release/binaries.json LICENSE README.md CHANGELOG.md Cargo.lock; do
  grep -qx "$needed" <<<"$list" || { echo "$needed is missing" >&2; exit 1; }
done
[ "$(jq -r .version "$dir/release/binaries.json")" = "$version" ] || { echo "release/binaries.json is not of $version" >&2; exit 1; }

"${cargo[@]}" package "${flags[@]}" --no-verify
package=$dir/target/package/$name-$version.crate
size=$(size_of "$package")
echo "$name $version: $(wc -l <<<"$list" | tr -d ' ') files, $size bytes"
[ "$size" -lt 5000000 ] || { echo "the package is too large" >&2; exit 1; }
[ -n "$install" ] || exit 0

# As `cargo install` does: from the package alone. In tmp/, because /tmp may be memory.
mkdir -p tmp
work=$(mktemp -d "$PWD/tmp/package.XXXXXX")
trap 'rm -rf "$work"' EXIT
tar xzf "$package" -C "$work"
options=(--locked)
case " ${flags[*]} " in *" --offline "*) options+=(--offline) ;; esac
time CARGO_TARGET_DIR="$work/target" "${cargo[@]}" install "${options[@]}" --path "$work/$name-$version" --root "$work/root"
[ "$(ls "$work/root/bin")" = "$program" ] || { echo "it installs $(ls "$work/root/bin"), not $program alone" >&2; exit 1; }
says=$("$work/root/bin/$program" version | head -1)
[ "$says" = "$version" ] || { echo "the installed program says $says, not $version" >&2; exit 1; }
"$work/root/bin/$program" help >/dev/null
echo "ok: $name $version installs $program from its package"
