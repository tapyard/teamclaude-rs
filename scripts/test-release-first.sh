#!/usr/bin/env bash
# scripts/release-first.sh against a crates.io, a GitHub and a cargo of this test: nothing here reaches the network. The checkout lies
# under a path with a space. Needs git, jq and the GNU tools.
#
#   scripts/test-release-first.sh
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
mkdir -p tmp
T=$(mktemp -d "$PWD/tmp/release test.XXXXXX")
trap 'rm -rf "$T"' EXIT
co=$T/check\ out
export S=$T/state D=$T/dist CURL
CURL=$(command -v curl)
mkdir -p "$co" "$D" "$T/bin" "$T/keep"

git ls-files -z -co --exclude-standard -- Cargo.toml Cargo.lock .gitignore LICENSE README.md CHANGELOG.md release scripts src/main.rs src/lib.rs \
  | tar --null -T - -cf - | tar xf - -C "$co"
# The version these scripts are for, whatever the repository has reached.
sed -i '0,/^version = .*/s//version = "0.2.0"/' "$co/Cargo.toml"
printf '{\n  "version": "0.2.0",\n  "binaries": {}\n}\n' > "$co/release/binaries.json"
git -C "$co" -c init.defaultBranch=main init -q
git -C "$co" add -A
git -C "$co" -c user.name=t -c user.email=t@example.invalid commit -qm "Release v0.2.0"
git -C "$co" tag v0.2.0

# What the workflow left on GitHub.
for name in teamrouter-rs teamclaude-rs; do
  list='{}'
  for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    file=$name-0.2.0-$target.tar.gz
    echo "$file" | gzip -n > "$D/$file"
    list=$(jq --arg t "$target" --arg a "$file" --arg s "$(sha256sum < "$D/$file" | cut -d' ' -f1)" --argjson n "$(stat -c %s "$D/$file")" \
      '.[$t] = {archive: $a, sha256: $s, size: $n}' <<<"$list")
  done
  out=binaries.json; [ "$name" = teamrouter-rs ] || out=$name.binaries.json
  jq -n --argjson b "$list" '{version: "0.2.0", binaries: $b}' > "$D/$out"
done
(cd "$D" && sha256sum -- * > "$T/sums" && mv "$T/sums" SHA256SUMS)

cat > "$T/bin/curl" <<'X'
#!/usr/bin/env bash
out=/dev/stdout; code=; for a in "$@"; do case "$a" in http*|file:*) url=$a ;; esac; done
while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift ;; -w) code=1 ;; esac; shift; done
echo "curl $url" >> "$S/log"
name=${url##*/}
case "$url" in
  https://index.crates.io/*) if [ -f "$S/index/$name" ]; then cat "$S/index/$name" > "$out"; printf 200; else printf 404; fi ;;
  https://static.crates.io/crates/*) cp "$S/crates/$name" "$out" ;;
  https://crates.io/api/v1/crates/*/owners) name=${url%/owners}; cat "$S/owners/${name##*/}" > "$out" ;;
  https://github.com/tapyard/team*-rs/releases/download/v0.2.0/*) cp "$D/$name" "$out" ;;
  file://*) "$CURL" -sSf -o "$out" "$url" ;;
  *) echo "nobody at $url" >&2; exit 6 ;;
esac
X
cat > "$T/bin/gh" <<'X'
#!/usr/bin/env bash
echo "gh $1 $2" >> "$S/log"
case "$1 $2" in
  "release download") while [ "$1" != --dir ]; do shift; done; mkdir -p "$2"; cp "$D"/* "$2/" ;;
  "release edit") if [ -f "$S/edit-fails" ]; then rm "$S/edit-fails"; echo "HTTP 502" >&2; exit 1; fi ;;
esac
X
# list <name> <crate file> [<version>]: crates.io has it now.
cat > "$T/bin/list" <<'X'
#!/usr/bin/env bash
version=${3:-0.2.0}
cp "$2" "$S/crates/$1-$version.crate"
printf '{"name":"%s","vers":"%s","cksum":"%s"}\n' "$1" "$version" "$(sha256sum < "$2" | cut -d' ' -f1)" >> "$S/index/$1"
X
cat > "$T/bin/cargo" <<'X'
#!/usr/bin/env bash
set -euo pipefail
command=$1; shift
manifest=$PWD/Cargo.toml; path=; to=; listing=; dry=
while [ $# -gt 0 ]; do
  case "$1" in --manifest-path) manifest=$2; shift ;; --path) path=$2; shift ;; --root) to=$2; shift ;; --list) listing=1 ;; --dry-run) dry=1 ;; esac; shift
done
dir=${path:-$(dirname "$manifest")}
name=$(sed -n 's/^name = "\(.*\)"$/\1/p' "$dir/Cargo.toml" | head -1); program=$(sed -n 's/^default-run = "\(.*\)"$/\1/p' "$dir/Cargo.toml")
files='Cargo.toml Cargo.lock LICENSE README.md CHANGELOG.md release/binaries.json src/main.rs'
crate=$dir/target/package/$name-0.2.0.crate
pack() {
  mkdir -p "$(dirname "$crate")"
  tar -C "$dir" --transform "s|^|$name-0.2.0/|" --mtime=@0 --owner=0 --group=0 -cf - $files | gzip -n"${LEVEL:-9}" > "$crate"
}
[ -n "$listing" ] || echo "cargo $command $name${dry:+ --dry-run}" >> "$S/log"
case "$command" in
  package) if [ -n "$listing" ]; then tr ' ' '\n' <<<"$files"; else pack; fi ;;
  install) mkdir -p "$to/bin"; printf '#!/bin/sh\necho 0.2.0\n' > "$to/bin/$program"; chmod +x "$to/bin/$program" ;;
  publish)
    if [ -n "$dry" ]; then if [ -f "$S/late" ]; then . "$S/late"; rm "$S/late"; fi; exit; fi
    # As cargo does: taken apart at the spaces.
    read -r -a provider <<<"$CARGO_REGISTRY_CREDENTIAL_PROVIDER"
    [ "${provider[0]}" = cargo:token-from-stdout ]
    [ "$("${provider[@]:1}")" = secret ] || { echo "no token" >&2; exit 101; }
    [ "$(stat -c %a "${provider[2]}")" = 600 ] && [ -z "${CARGO_REGISTRY_TOKEN:-}" ]
    if [ -f "$S/publish-fails" ] && [ "$(cat "$S/publish-fails")" = "$name" ]; then rm "$S/publish-fails"; echo "error: 503" >&2; exit 101; fi
    [ ! -f "$S/owners/$name" ] || grep -q '"id":1}' "$S/owners/$name" || { echo "error: 403, not an owner" >&2; exit 101; }
    pack; echo "PUBLISHED $name" >> "$S/log"
    [ -f "$S/lags" ] || { list "$name" "$crate"; echo '{"users":[{"id":1}]}' > "$S/owners/$name"; } ;;
esac
X
chmod +x "$T"/bin/*

fresh() { rm -rf "$S"; mkdir -p "$S/index" "$S/crates" "$S/owners"; echo '{"users":[{"id":1}]}' > "$S/owners/teamclaude-rs"; list teamclaude-rs "$co/LICENSE" 0.1.0; }
owner() { echo "{\"users\":[{\"id\":$2}]}" > "$S/owners/$1"; }
PATH=$T/bin:$PATH
code=; said=
run() { # [NAME=value…] [option…]
  : > "$S/log"
  code=0
  said=$(cd "$co" && env DCARGO=/none CARGO_REGISTRY_TOKEN=secret "$@" 2>&1) || code=$?
}
first=scripts/release-first.sh
bad() { echo "FAILED: $case: $1" >&2; echo "$said" >&2; cat "$S/log" >&2; exit 1; }
expect() { # <exit code> <published> [<text>]
  [ "$code" = "$1" ] || bad "exit code $code, not $1"
  [ "$(sed -n 's/^PUBLISHED //p' "$S/log" | tr '\n' ' ')" = "$2" ] || bad "published: $(grep PUBLISHED "$S/log" || true)"
  [ -z "${3:-}" ] || grep -qF -- "$3" <<<"$said" || bad "it does not say: $3"
  [ -z "$(git -C "$co" status --porcelain)" ] || bad "the checkout is changed"
  [ -z "$(ls "$co/tmp" 2>/dev/null)" ] || bad "left in tmp: $(ls "$co/tmp")"
  echo "ok  $case"
}
edited() { grep -q '^gh release edit' "$S/log"; }
both='teamrouter-rs teamclaude-rs '

case='a dry run publishes nothing'
fresh; run $first --dry-run; expect 0 '' 'dry run: nothing is published'; ! edited || bad "the release is edited"
case='both packages, the new one first, and the release is the latest'
fresh; run $first --yes; expect 0 "$both"; edited || bad "the release is not edited"
cp "$S/crates/teamrouter-rs-0.2.0.crate" "$S/crates/teamclaude-rs-0.2.0.crate" "$T/keep/"
case='again: nothing is published, the last step is repeated'
run $first --yes; expect 0 ''; edited || bad "the release is not edited"
case='the last step fails'
fresh; touch "$S/edit-fails"; run $first --yes; expect 1 "$both" 'run this again'
case='  and again'
run $first --yes; expect 0 ''; edited || bad "the release is not edited"
case='the second publication fails'
fresh; echo teamclaude-rs > "$S/publish-fails"; run $first --yes; expect 101 'teamrouter-rs '; ! edited || bad "the release is edited"
case='  and again: the first is proven and passed over'
run $first --yes; expect 0 'teamclaude-rs ' 'ok: teamrouter-rs 0.2.0 on crates.io is the package built here'
case='another cargo packed it differently'
fresh; owner teamrouter-rs 1; list teamrouter-rs "$T/keep/teamrouter-rs-0.2.0.crate"; run LEVEL=1 $first --yes
expect 0 'teamclaude-rs ' 'has the same files as the package built here'
case='the index does not list it yet'
fresh; touch "$S/lags"; run $first --yes; expect 1 'teamrouter-rs ' 'run this again in a few minutes'

for dry in --yes --dry-run; do
  case="the name is somebody else's, with the very same package ($dry)"
  fresh; owner teamrouter-rs 666; list teamrouter-rs "$T/keep/teamrouter-rs-0.2.0.crate"; run $first $dry
  expect 1 '' 'belongs to somebody who does not own teamclaude-rs'; ! grep -q download "$S/log" || bad "it went on"
  case="the name is somebody else's, with another version ($dry)"
  fresh; owner teamrouter-rs 666; list teamrouter-rs "$co/LICENSE" 0.0.1; run $first $dry; expect 1 '' 'belongs to somebody'
  mkdir "$T/other"; tar xzf "$T/keep/teamrouter-rs-0.2.0.crate" -C "$T/other"; echo '// more' >> "$T/other/teamrouter-rs-0.2.0/src/main.rs"
  tar -C "$T/other" -czf "$T/keep/other.crate" teamrouter-rs-0.2.0; rm -rf "$T/other"
  case="our owner, other files ($dry)"
  fresh; owner teamrouter-rs 1; list teamrouter-rs "$T/keep/other.crate"; run $first $dry
  expect 1 '' 'NOT the package built here'; grep -q 'differs: .*src/main.rs' <<<"$said" || bad "it does not name the file"
  case="the last teamclaude-rs is another ($dry)"
  fresh; list teamclaude-rs "$T/keep/other.crate"; run $first $dry; expect 1 '' 'a teamclaude-rs 0.2.0 that is NOT the package built here'
done
case='the name is taken while this is built'
fresh; echo "echo '{\"users\":[{\"id\":666}]}' > \"\$S/owners/teamrouter-rs\"; list teamrouter-rs \"$T/keep/teamrouter-rs-0.2.0.crate\"" > "$S/late"
run $first --yes; expect 1 '' 'belongs to somebody'
case='crates.io does not say who owns it'
fresh; list teamrouter-rs "$T/keep/teamrouter-rs-0.2.0.crate"; run $first --yes; expect 1 '' 'TC_OWNERS_SEEN=teamrouter-rs'
case='  and somebody looked'
run TC_OWNERS_SEEN=teamrouter-rs $first --yes; expect 0 'teamclaude-rs '
case='a dry run with archives from a directory'
fresh; run TC_ASSETS="$D" $first --dry-run; expect 0 '' 'dry run: nothing is published'
