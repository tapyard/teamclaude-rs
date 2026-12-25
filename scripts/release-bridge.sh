#!/usr/bin/env bash
# The last version of the package under its old name, `teamclaude-rs`, made from this same tree (docs/release.md, "The old package").
#
# Installed copies of 0.1.0 ask crates.io about `teamclaude-rs` only. Its 0.2.0 is the program of `teamrouter-rs` 0.2.0, whose
# updater asks about the new name. What differs is what 0.1.0 and cargo look at: the name of the package and of the program in it,
# the description, the README, and release/binaries.json with the archives of that name.
#
#   scripts/release-bridge.sh --applies                 exit code 0 when the version of Cargo.toml is the one that gets a bridge
#   scripts/release-bridge.sh <directory> [<binaries.json>]     write the package's sources there; default: a list without binaries
#
# Works on Linux and macOS.
set -euo pipefail
bridge_version=0.2.0
old=teamclaude-rs
new=teamrouter-rs

cd "$(dirname "$0")/.."
root=$PWD
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
if [ "${1:-}" = --applies ]; then [ "$version" = "$bridge_version" ]; exit; fi
[ $# -ge 1 ] || { sed -n '8,9p' "$0" >&2; exit 2; }
[ "$version" = "$bridge_version" ] || { echo "only $bridge_version is published as $old, this is $version" >&2; exit 1; }
out=$1
[ ! -e "$out" ] || [ -z "$(ls -A "$out")" ] || { echo "$out is not empty" >&2; exit 1; }
mkdir -p "$out/release"
out=$(cd "$out" && pwd)

# Each line that names the package or its program, and nothing else: [lib] stays `teamrouter`, as the sources say.
awk -v old="$old" -v new="$new" '
  /^\[/ { section = $0 }
  section == "[package]" && $0 == "name = \"" new "\"" { print "name = \"" old "\""; done++; next }
  section == "[package]" && /^description = / {
    print "description = \"Renamed to " new ": the last version under this name, for copies of 0.1.0 that update themselves. Unofficial Rust port of TeamClaude, a local proxy that pools your own Claude and ChatGPT accounts\""
    done++; next
  }
  section == "[package]" && $0 == "default-run = \"teamrouter\"" { print "default-run = \"teamclaude\""; done++; next }
  section == "[[bin]]" && $0 == "name = \"teamrouter\"" { print "name = \"teamclaude\""; done++; next }
  { print }
  END { if (done != 4) { print "Cargo.toml is not as expected (" done " of 4 lines changed)" > "/dev/stderr"; exit 1 } }
' Cargo.toml > "$out/Cargo.toml"
awk -v old="$old" -v new="$new" '
  $0 == "name = \"" new "\"" { print "name = \"" old "\""; done++; next }
  { print }
  END { if (done != 1) { print "Cargo.lock has no " new > "/dev/stderr"; exit 1 } }
' Cargo.lock > "$out/Cargo.lock"
cp -R src LICENSE CHANGELOG.md "$out/"
cp release/teamclaude-rs/README.md "$out/README.md"
if [ $# -ge 2 ]; then
  cp "$2" "$out/release/binaries.json"
else
  printf '{\n  "version": "%s",\n  "binaries": {}\n}\n' "$version" > "$out/release/binaries.json"
fi
echo "$old $version in $out (from $root)"
