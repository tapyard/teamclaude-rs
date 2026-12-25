#!/usr/bin/env bash
# The package as crates.io will get it: what is in it, that it builds by itself, and that the program installed from it starts.
# Publishes nothing.
#
#   scripts/release-check.sh [--allow-dirty] [--offline]      --offline: with the crates already downloaded
set -euo pipefail
unset TC_LANE CARGO_TARGET_DIR # the package is looked for in target/
cd "$(dirname "$0")/.."
flags=(--locked)
for flag in "$@"; do case "$flag" in --allow-dirty | --offline) flags+=("$flag") ;; *) echo "unknown option $flag" >&2; exit 2 ;; esac; done
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
name=$(sed -n 's/^name = "\(.*\)"$/\1/p' Cargo.toml | head -1)
cargo=(cargo)
dcargo=${DCARGO:-$HOME/.local/bin/dcargo}
if [ -x "$dcargo" ]; then cargo=("$dcargo"); if [ -x scripts/cargo.sh ]; then cargo=(scripts/cargo.sh); fi; fi

list=$("${cargo[@]}" package --list "${flags[@]}" | tr -d '\r')
strange=$(grep -vE '^(src/.*\.rs|release/binaries\.json|Cargo\.(toml|toml\.orig|lock)|LICENSE|README\.md|CHANGELOG\.md|\.cargo_vcs_info\.json)$' <<<"$list" || true)
strange+=$(grep -E '(^|/)(tests|.*_tests|fixtures)(\.rs|/)' <<<"$list" || true)
[ -z "$strange" ] || { echo "unexpected in the package:" >&2; echo "$strange" >&2; exit 1; }
for needed in src/main.rs release/binaries.json LICENSE README.md CHANGELOG.md Cargo.lock; do
  grep -qx "$needed" <<<"$list" || { echo "$needed is missing" >&2; exit 1; }
done
[ "$(jq -r .version release/binaries.json)" = "$version" ] || { echo "release/binaries.json is not of $version" >&2; exit 1; }

"${cargo[@]}" package "${flags[@]}" --no-verify
package=$(realpath "target/package/$name-$version.crate")
size=$(stat -c %s "$package")
echo "$(wc -l <<<"$list") files, $size bytes"
[ "$size" -lt 5000000 ] || { echo "the package is too large" >&2; exit 1; }

# As `cargo install` does: from the package alone. In tmp/, because /tmp may be memory.
mkdir -p tmp
work=$(mktemp -d "$PWD/tmp/package.XXXXXX")
trap 'rm -rf "$work"' EXIT
tar xzf "$package" -C "$work"
options=(--locked)
case " ${flags[*]} " in *" --offline "*) options+=(--offline) ;; esac
time CARGO_TARGET_DIR="$work/target" "${cargo[@]}" install "${options[@]}" --path "$work/$name-$version" --root "$work/root"
says=$("$work/root/bin/teamclaude" version | head -1)
[ "$says" = "$version" ] || { echo "the installed program says $says, not $version" >&2; exit 1; }
"$work/root/bin/teamclaude" help >/dev/null
echo "ok: $name $version installs from its package"
