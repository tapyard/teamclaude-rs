#!/usr/bin/env bash
# Evaluates, builds and runs the flake with Nix in a rootless podman container: the package on this machine's system,
# the other systems' derivations, `nix flake check` (with the NixOS VM test when /dev/kvm can be opened) and both
# modules.
#
#   scripts/check-nix.sh
#
# TC_NIX_IMAGE     default docker.io/nixos/nix
# TC_SAMPLE_NIX    the nix/ directory of the Node version, to compare the units against; default tmp/node/nix of this
#                  checkout or the main one; without it that comparison is skipped
# TC_PODMAN_ROOT, TC_PODMAN_RUNROOT   podman's own storage; default tmp/podman/nix-root and /tmp/tc-podman-run-nix
# TC_KEEP=1        keep the container and the storage; the next run reuses them and the Nix store in them
#
# Needs network (nixpkgs, home-manager, cache.nixos.org), podman, flock and python3. Nothing is installed; podman gets a
# clean environment. The container is --privileged, which rootless gives only the user's own rights: Nix's build
# sandbox needs namespaces of its own.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
main=$(dirname "$(cd "$root" && cd "$(git rev-parse --git-common-dir)" && pwd)")
store=${TC_PODMAN_ROOT:-$root/tmp/podman/nix-root}
runroot=${TC_PODMAN_RUNROOT:-/tmp/tc-podman-run-nix}
image=${TC_NIX_IMAGE:-docker.io/nixos/nix}
lock=$main/tmp/build.lock
logs=$root/tmp/podman/check-nix
name=tc-check-nix
mkdir -p "$store" "$runroot" "$root/tmp/podman/tmp-nix" "$logs" "$main/tmp"

podman_cmd=(env -i HOME="$HOME" PATH="$PATH" XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
  TMPDIR="$root/tmp/podman/tmp-nix" podman --root "$store" --runroot "$runroot")
pm() { "${podman_cmd[@]}" "$@"; }

# Removed from podman's user namespace, where subordinate uids' files can be and where its overlay directory stays
# mounted. Without --root: with it, podman would make the storage anew on the way.
remove_storage() {
  env -i HOME="$HOME" PATH="$PATH" XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
    podman unshare sh -c 'umount "$1/overlay" 2>/dev/null; rm -rf "$@"' sh "$@"
}

cleanup() {
  [ -z "${TC_KEEP:-}" ] || return 0
  pm rm -af -t 0 >/dev/null 2>&1 || true
  remove_storage "$store" "$runroot" "$root/tmp/podman/tmp-nix" "$logs" || true
  rmdir "$root/tmp/podman" 2>/dev/null || true
}
trap cleanup EXIT

failures=0
passes=0
skipped=0
ok() {
  passes=$((passes + 1))
  echo "  ok    $1"
}
bad() {
  failures=$((failures + 1))
  echo "  FAIL  $1"
}
skip() {
  skipped=$((skipped + 1))
  echo "  skip  $1"
}
expect() {
  if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2], got [$3]"; fi
}
contains() {
  case "$3" in *"$2"*) ok "$1" ;; *) bad "$1: [$2] is not in [$3]" ;; esac
}
# in_box <sh script>: run it in the checkout inside the container.
in_box() { pm exec -w /work/src "$name" sh -c "$1"; }
# succeeds <what> <log name> <sh script>: the script's output goes to a log, its end is shown when it fails.
succeeds() {
  local what=$1 log=$logs/$2.log
  if in_box "$3" >"$log" 2>&1; then
    ok "$what"
  else
    bad "$what"
    tail -40 "$log"
  fi
}
# The same behind the project's lock, for what compiles.
succeeds_locked() {
  local what=$1 log=$logs/$2.log
  if flock "$lock" "${podman_cmd[@]}" exec -w /work/src "$name" sh -c "$3" >"$log" 2>&1; then
    ok "$what"
  else
    bad "$what"
    tail -60 "$log"
  fi
}

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -1)
kvm=()
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then kvm=(--device /dev/kvm); fi

# ---- the container and the checkout ---------------------------------------------------------------------------------

if ! { [ -n "${TC_KEEP:-}" ] && pm container exists "$name"; }; then
  pm rm -af -t 0 >/dev/null 2>&1 || true
  pm run -d --name "$name" --privileged "${kvm[@]}" --http-proxy=false --memory=6g --log-driver=k8s-file \
    -e NIX_CONFIG="experimental-features = nix-command flakes
sandbox = true
sandbox-fallback = false
max-jobs = 1
cores = 2" "$image" sleep infinity >/dev/null
fi
pm start "$name" >/dev/null 2>&1 || true
pm exec "$name" sh -c 'rm -rf /work/src /work/sample && mkdir -p /work/src /work/sample'
# The tracked files only, as a flake sees a Git checkout.
git -C "$root" ls-files -z | tar -C "$root" --null -T - -cf - | pm exec -i "$name" tar -C /work/src -xf -
pm exec -i "$name" sh -c 'cat >/work/eval.nix' <"$root/nix/tests/eval.nix"
in_box 'chown -R root:root . && git init -q . && git add -A && git -c user.name=check -c user.email=check@localhost commit -qm check'

sample=${TC_SAMPLE_NIX:-}
if [ -z "$sample" ]; then
  sample=$root/tmp/node/nix
  [ -d "$sample" ] || sample=$main/tmp/node/nix
fi
sample_arg=
if [ -f "$sample/module.nix" ]; then
  tar -C "$sample" -cf - . | pm exec -i "$name" tar -C /work/sample -xf -
  sample_arg=/work/sample
fi

echo "== Nix"
in_box 'nix --version'
in_box 'nix eval --raw --impure --expr "(builtins.fromJSON (builtins.readFile ./flake.lock)).nodes.nixpkgs.locked.rev"; echo'

# ---- evaluation -----------------------------------------------------------------------------------------------------

echo "== flake"
succeeds "the lock file is complete" metadata 'nix flake metadata --no-update-lock-file'
for system in x86_64-linux aarch64-linux aarch64-darwin; do
  succeeds "the package evaluates for $system" "drv-$system" \
    "nix eval --no-update-lock-file --raw .#packages.$system.default.drvPath"
done
expect "no Intel mac outputs with a nixpkgs which has none" false \
  "$(in_box 'nix eval --no-update-lock-file .#packages --apply "p: p ? x86_64-darwin" 2>/dev/null')"
# nixos-26.05, the last to have them.
succeeds "and they evaluate when nixpkgs is an older one" intel-mac \
  'nix eval --raw --no-write-lock-file --override-input nixpkgs github:NixOS/nixpkgs/d2459b10f99a84d4807eb2be29a0bb2ff2330323 .#packages.x86_64-darwin.default.drvPath'
succeeds "nix flake check evaluates the outputs of all systems" check-all \
  'nix flake check --no-update-lock-file --all-systems --no-build'

# ---- the package ----------------------------------------------------------------------------------------------------

echo "== package"
succeeds_locked "nix build .#default, sandboxed" build 'nix build .#default --no-update-lock-file -L'
expect "the program's version" "$version" "$(in_box './result/bin/teamrouter version | head -1')"
contains "self-update is off by default" 'TEAMROUTER_DISABLE_AUTOUPDATE' "$(in_box 'cat result/bin/teamrouter')"
expect "the name up to 0.1.0 runs the same program" "$version" "$(in_box './result/bin/teamclaude version | head -1')"
contains "and so does its flake output" 'Usage: teamrouter' \
  "$(in_box 'nix run --no-update-lock-file .#teamclaude -- help 2>/dev/null')"
expect "what goes to share/" "LICENSE README.md config.example.json" "$(in_box 'echo $(LC_ALL=C ls result/share/teamrouter)')"
contains "nix run .#teamrouter -- help" 'Usage: teamrouter' \
  "$(in_box 'nix run --no-update-lock-file .#teamrouter -- help 2>/dev/null')"
expect "nix run (default app)" "$version" "$(in_box 'nix run --no-update-lock-file . -- version 2>/dev/null | head -1')"

# ---- flake check ----------------------------------------------------------------------------------------------------

echo "== nix flake check"
if [ ${#kvm[@]} -gt 0 ]; then
  succeeds_locked "nix flake check, the NixOS VM test included" flake-check \
    'nix flake check --no-update-lock-file -L'
  # The log of the test, also when the result was already in the store.
  succeeds "the VM test's result is there" vm-test \
    'nix build --no-update-lock-file --no-link .#checks.x86_64-linux.nixos-module && nix log .#checks.x86_64-linux.nixos-module'
  contains "the VM test ran to its end" 'test script finished' "$(cat "$logs/vm-test.log")"
  grep -aE '^machine: \(finished: |^test script finished' "$logs/vm-test.log" | sed 's/^/        /'
else
  skip "the NixOS VM test: /dev/kvm cannot be opened here"
  succeeds_locked "checks.package builds" check-package 'nix build --no-update-lock-file --no-link .#checks.x86_64-linux.package'
  succeeds "the VM test's derivation evaluates" vm-drv \
    'nix eval --no-update-lock-file --raw .#checks.x86_64-linux.nixos-module.drvPath'
fi

# ---- modules --------------------------------------------------------------------------------------------------------

echo "== modules"
expr="(import /work/eval.nix { src = \"git+file:///work/src\"; sample = \"$sample_arg\"; })"
[ -n "$sample_arg" ] || skip "comparison with the Node version's units: no sample at $sample"
if in_box "nix eval --impure --json --expr 'let r = $expr; in { inherit (r) passed failed units; }'" \
  >"$logs/modules.json" 2>"$logs/modules.log"; then
  while IFS=$'\t' read -r verdict what; do
    if [ "$verdict" = ok ]; then ok "$what"; else bad "$what"; fi
  done < <(python3 -I -c '
import json, sys
r = json.load(open(sys.argv[1]))
for what in r["passed"]: print("ok", what, sep="\t")
for what in r["failed"]: print("bad", what, sep="\t")' "$logs/modules.json")
  python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["units"])' "$logs/modules.json" | sed 's/^/        /'
else
  bad "the modules evaluate"
  tail -40 "$logs/modules.log"
fi

# What was built: $1 is an attribute of `runnable`. A failure ends the script, with Nix's message.
built() {
  in_box "nix build --impure --no-link --print-out-paths --expr '$expr.runnable.$1' 2>/work/eval.log" ||
    { in_box 'tail -30 /work/eval.log' >&2; return 1; }
}

echo "== units"
systemd=$(built systemd)
nixos_unit=$(built nixosUnit)
home_unit=$(built homeUnit)
in_box "cat $home_unit/teamrouter.service" | sed 's/^/        /'
# verify wants the unit's program to exist and every setting to be known; SYSTEMD_UNIT_PATH gives it the targets.
succeeds "systemd-analyze accepts the NixOS unit" verify-nixos \
  "SYSTEMD_UNIT_PATH=$nixos_unit:$systemd/example/systemd/system $systemd/bin/systemd-analyze verify --man=no $nixos_unit/teamrouter.service"
succeeds "systemd-analyze accepts the Home Manager unit" verify-home \
  "mkdir -p /work/verify && HOME=/work/verify XDG_RUNTIME_DIR=/work/verify SYSTEMD_UNIT_PATH=$home_unit:$systemd/example/systemd/user $systemd/bin/systemd-analyze verify --user --man=no $home_unit/teamrouter.service"
cat "$logs/verify-nixos.log" "$logs/verify-home.log" | sed 's/^/        /'
spaced_unit=$(built spacedUnit)
contains "values with spaces are quoted" 'Environment="SPACED=a b"' "$(in_box "cat $spaced_unit/teamrouter.service")"
succeeds "and systemd reads them whole" verify-spaced \
  "mkdir -p /work/verify && said=\$(HOME=/work/verify XDG_RUNTIME_DIR=/work/verify SYSTEMD_UNIT_PATH=$spaced_unit:$systemd/example/systemd/user $systemd/bin/systemd-analyze verify --user --man=no $spaced_unit/teamrouter.service 2>&1) && case \$said in *'Invalid environment'*) echo \"\$said\"; exit 1 ;; esac"

pm exec -i "$name" sh -c 'cat >/work/seed.json' <<'EOF'
{"proxy":{"port":3456,"apiKey":"tc-check"},"upstream":"http://127.0.0.1:9",
 "accounts":[{"name":"seeded-account","type":"apikey","apiKey":"sk-ant-api03-fake"}]}
EOF

# The Home Manager service as systemd would start it: ExecStartPre, then ExecStart in its directory.
home_service=$(built homeService)
cat >"$logs/home.sh" <<EOF
rm -rf /work/hm && mkdir -p /work/hm && chmod 755 /work/hm
# The server's banner is waited for before \`status\` is asked: run earlier, it would write the config itself.
listening() {
  i=0
  until grep -q 'TeamRouter Proxy' /work/hm/server.log 2>/dev/null; do
    i=\$((i + 1)); [ \$i -lt 100 ] || break; sleep 0.1
  done
  /work/src/result/bin/teamrouter status --json >/work/hm/status.json
}
$home_service >/work/hm/server.log 2>&1 &
server=\$!
export TEAMROUTER_CONFIG=/work/hm/.config/teamclaude.json
listening
grep -q seeded-account /work/hm/status.json && echo "serves the seeded account"
echo "config \$(stat -c %a \$TEAMROUTER_CONFIG)"
echo "state directory \$(stat -c %a /work/hm/.local/state/teamclaude)"
kill -TERM \$server
code=0; wait \$server || code=\$?
echo "exit \$code"
# A second start keeps the config which is there.
changed=\$(cat \$TEAMROUTER_CONFIG)
printf '%s\\n' "\${changed/seeded-account/renamed-account}" >\$TEAMROUTER_CONFIG
$home_service >/work/hm/server.log 2>&1 &
server=\$!
listening
grep -q renamed-account /work/hm/status.json && echo "the config was not seeded again"
kill -TERM \$server
wait \$server || true
EOF
pm exec -i "$name" sh <"$logs/home.sh" >"$logs/home.log" 2>&1 || true
expect "the Home Manager service runs, seeds once and ends with 0 on SIGTERM" \
  "$(printf '%s\n' 'serves the seeded account' 'config 600' 'state directory 700' 'exit 0' 'the config was not seeded again')" \
  "$(cat "$logs/home.log")"

# The NixOS preStart by itself, on a directory which already exists (the VM test covers a missing one).
pre_start=$(built nixosPreStart)
cat >"$logs/prestart.sh" <<EOF
rm -rf /work/existing /work/logs && mkdir -p /work/existing && chmod 755 /work/existing
$pre_start && echo seeded
echo "directory \$(stat -c %a /work/existing)"
echo "config \$(stat -c '%a %U:%G' /work/existing/teamrouter.json)"
echo "log directory \$(stat -c %a /work/logs)"
echo changed >/work/existing/teamrouter.json
$pre_start && cat /work/existing/teamrouter.json
EOF
pm exec -i "$name" sh <"$logs/prestart.sh" >"$logs/prestart.log" 2>&1 || true
expect "the NixOS preStart leaves an existing directory and config alone" \
  "$(printf '%s\n' seeded 'directory 755' 'config 600 root:root' 'log directory 700' changed)" \
  "$(cat "$logs/prestart.log")"

expect "nothing rewrote the checkout" "" "$(in_box 'git status --porcelain | grep -v "^?? result$" || true')"

echo "$passes passed, $failures failed, $skipped skipped"
[ "$failures" -eq 0 ]
