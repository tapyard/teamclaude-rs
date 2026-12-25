#!/usr/bin/env bash
# Packs what scripts/build-release.sh built and writes down its checksums where the updater reads them.
#
#   scripts/release-binaries.sh <out dir> [<target>=<program>…]     default: the programs under target/
#
# <out dir> gets one archive per target, SHA256SUMS and a copy of release/binaries.json; release/binaries.json in the checkout is
# rewritten and goes into the package (docs/release.md). The same programs give the same archives.
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd); shift
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
name=$(sed -n 's/^name = "\(.*\)"$/\1/p' Cargo.toml | head -1)
if [ $# -eq 0 ]; then
  for program in target/*-unknown-linux-musl/release/teamclaude; do set -- "$@" "$(cut -d/ -f2 <<<"$program")=$program"; done
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# The time of the commit, so that packing twice gives the same bytes.
epoch=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || echo 0)}

# The program contains the code of these crates, and their licences ask to be passed on with it.
cargo=(cargo)
dcargo=${DCARGO:-$HOME/.local/bin/dcargo}
if [ -x "$dcargo" ]; then cargo=("$dcargo"); if [ -x scripts/cargo.sh ]; then cargo=(scripts/cargo.sh); fi; fi
licences() { # <target>
  "${cargo[@]}" metadata --format-version 1 --locked --filter-platform "$1" 2>/dev/null | tr -d '\r' \
    | jq -r '.packages[] | select(.source) | [.name, .version, .license // "", .manifest_path] | @tsv' | sort \
    | while IFS=$'\t' read -r crate number licence manifest; do
      printf '======== %s %s (%s)\n\n' "$crate" "$number" "$licence"
      find "$(dirname "$manifest")" -maxdepth 1 -type f \( -iname 'LICEN[SC]E*' -o -iname 'COPYING*' -o -iname 'NOTICE*' \) | sort \
        | while read -r file; do cat "$file"; printf '\n\n'; done
    done
}

binaries='{}'
for pair in "$@"; do
  target=${pair%%=*}; program=${pair#*=}
  [ -f "$program" ] || { echo "no program at $program" >&2; exit 1; }
  if readelf -l "$program" | grep -q INTERP; then echo "$program is not static" >&2; exit 1; fi
  if [ "${target%%-*}" = "$(uname -m)" ]; then
    says=$("$program" version | head -1)
    [ "$says" = "$version" ] || { echo "$program says it is $says, Cargo.toml says $version" >&2; exit 1; }
  fi
  top=$name-$version-$target
  mkdir "$work/$top"
  install -m 755 "$program" "$work/$top/teamclaude"
  install -m 644 LICENSE README.md "$work/$top/"
  licences "$target" > "$work/$top/THIRD-PARTY-LICENSES.txt"
  [ -s "$work/$top/THIRD-PARTY-LICENSES.txt" ] || { echo "no licences of the crates for $target" >&2; exit 1; }
  tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$epoch" --format=ustar -cf - "$top" | gzip -9n > "$out/$top.tar.gz"
  binaries=$(jq --arg target "$target" --arg archive "$top.tar.gz" \
    --arg sha256 "$(sha256sum < "$out/$top.tar.gz" | cut -d' ' -f1)" --argjson size "$(stat -c %s "$out/$top.tar.gz")" \
    --arg program "$(sha256sum < "$program" | cut -d' ' -f1)" \
    '.[$target] = {archive: $archive, sha256: $sha256, size: $size, programSha256: $program}' <<<"$binaries")
done
[ "$binaries" != '{}' ] || { echo "nothing to pack" >&2; exit 1; }
jq -n --arg version "$version" --argjson binaries "$binaries" '{version: $version, binaries: $binaries}' > release/binaries.json
cp release/binaries.json "$out/"
(cd "$out" && sha256sum "$name-$version"-*.tar.gz binaries.json > SHA256SUMS && cat SHA256SUMS)
