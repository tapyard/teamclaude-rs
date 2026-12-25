# Shared by the release scripts; sourced from the root of the checkout. Works with the bash 3.2 and the tools of macOS too.
# shellcheck shell=bash
repo=tapyard/teamrouter-rs
crate=teamrouter-rs
# The package and the repository up to 0.1.0 (scripts/release-bridge.sh).
old_crate=teamclaude-rs
old_repo=tapyard/teamclaude-rs

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)

# On the development machine cargo lives in a container, behind a lock.
cargo=(cargo)
dcargo=${DCARGO:-$HOME/.local/bin/dcargo}
if [ -x "$dcargo" ]; then cargo=("$dcargo"); if [ -x scripts/cargo.sh ]; then cargo=(scripts/cargo.sh); fi; fi

size_of() { wc -c < "$1" | tr -d ' '; }
sha256_of() {
  if command -v sha256sum >/dev/null; then sha256sum < "$1"; else shasum -a 256 < "$1"; fi | cut -d' ' -f1
}
# check_sums <file as sha256sum writes it>: every file it names is beside it and matches.
check_sums() {
  local sum name
  while read -r sum name; do
    [ "$(sha256_of "$(dirname "$1")/$name")" = "$sum" ] || { echo "$name: wrong SHA-256" >&2; return 1; }
    echo "$name: OK"
  done < "$1"
}
user_agent=teamrouter-rs-release

# index_of <crate> [<index url>]: what crates.io lists of it, a JSON object per version; nothing when there is no such crate. Any other
# answer is an error.
index_of() {
  local answer status path
  path=$(printf '%s' "$1" | cut -c1-2)/$(printf '%s' "$1" | cut -c3-4)/$1
  answer=$(mktemp)
  status=$(curl -sS --retry 3 -A "$user_agent" -o "$answer" -w '%{http_code}' "${2:-https://index.crates.io}/$path") || status=nothing
  case "$status" in
    404) ;; # nothing of this name is published yet
    200) cat "$answer" ;;
    *) rm -f "$answer"; echo "crates.io answered $status" >&2; return 1 ;;
  esac
  rm -f "$answer"
}
# checksum_of <crate> <version> [<index url>]: the SHA-256 crates.io lists for it, nothing when it has no such version. A withdrawn
# version counts too: its number cannot be used again.
checksum_of() {
  local rows
  rows=$(index_of "$1" "${3:-}") || return 1
  [ -z "$rows" ] || jq -r --arg v "$2" 'select(.vers == $v) | .cksum' <<<"$rows"
}
# published <crate> <version> [<index url>]: 0 when crates.io has it, 1 when not. Anything else crates.io says ends the script.
published() {
  local checksum
  checksum=$(checksum_of "$1" "$2" "${3:-}") || exit 1
  [ -n "$checksum" ]
}

# same_package <crate> <version> <the .crate built here>: whether crates.io has that very package. The same tree and the same cargo give
# the same bytes; another version of cargo may pack them differently, so then the files themselves are compared.
same_package() {
  local listed work
  listed=$(checksum_of "$1" "$2") || return 1
  [ -n "$listed" ] || { echo "crates.io does not list $1 $2" >&2; return 1; }
  if [ "$listed" = "$(sha256_of "$3")" ]; then echo "ok: $1 $2 on crates.io is the package built here ($listed)"; return; fi
  work=$(mktemp -d)
  mkdir "$work/crates.io" "$work/here"
  if curl -sSfL --retry 3 -A "$user_agent" -o "$work/theirs" "https://static.crates.io/crates/$1/$1-$2.crate" \
    && [ "$(sha256_of "$work/theirs")" = "$listed" ] \
    && tar xzf "$work/theirs" -C "$work/crates.io" && tar xzf "$3" -C "$work/here" \
    && [ -z "$(find "$work/crates.io" ! -type f ! -type d)" ] \
    && diff -r "$work/here" "$work/crates.io" > "$work/diff"; then
    rm -rf "$work"
    echo "ok: $1 $2 on crates.io has the same files as the package built here, packed differently"
    return
  fi
  echo "stopped: crates.io has a $1 $2 that is NOT the package built here" >&2
  if [ -s "$work/diff" ]; then
    grep -E '^(diff|Only in|Binary)' "$work/diff" | sed "s|$work/||g; s|^diff -r |differs: |" | head -20 >&2
    echo "Where only Cargo.toml or Cargo.lock differs, another version of cargo may have written it: use the one it was published with." >&2
  fi
  rm -rf "$work"
  return 1
}

# owners_of <crate>: the numbers of the accounts that own it, as a JSON list.
owners_of() {
  local answer
  sleep 1 # crates.io asks its clients for no more than one question a second
  answer=$(curl -sSf --retry 3 -A "$user_agent" -H 'Accept: application/json' "https://crates.io/api/v1/crates/$1/owners") \
    && jq -ce '[.users[].id] | if length > 0 then . else error("no owners") end' <<<"$answer"
}
# same_owners <crate> <a crate of ours>: whether nobody owns the first who does not own the second. The files say who wrote a package and
# not who published it: they are public as soon as the tag is, and an owner can publish the next version too.
same_owners() {
  local theirs ours
  [ "${TC_OWNERS_SEEN:-}" != "$1" ] || { echo "$1: its owners were looked at by hand"; return; }
  if ! theirs=$(owners_of "$1") || ! ours=$(owners_of "$2"); then
    echo "stopped: crates.io did not say who owns $1. If https://crates.io/crates/$1 has the same owners as" >&2
    echo "https://crates.io/crates/$2, and only then, run this again with TC_OWNERS_SEEN=$1" >&2
    return 1
  fi
  if ! jq -en --argjson theirs "$theirs" --argjson ours "$ours" '$theirs - $ours == []' >/dev/null; then
    echo "stopped: $1 on crates.io belongs to somebody who does not own $2" >&2
    return 1
  fi
  echo "ok: $1 on crates.io belongs to the owners of $2"
}
