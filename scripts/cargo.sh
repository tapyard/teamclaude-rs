#!/usr/bin/env bash
# dcargo with one heavy build at a time across all worktrees of this project.
# TC_LANE=<name> selects a separate target directory, so parallel worktrees do not
# invalidate each other's incremental cache.
set -euo pipefail
common=$(cd "$(git rev-parse --git-common-dir)" && pwd)
main=$(dirname "$common")
mkdir -p "$main/tmp" "$main/target"
if [ -n "${TC_LANE:-}" ]; then export CARGO_TARGET_DIR="$main/target/lane-$TC_LANE"; fi
export CARGO_TERM_COLOR=${CARGO_TERM_COLOR:-never}
# distrobox repeats the environment on podman's command line, where `ps` shows it to everybody: pass on only what a build
# needs, and none of the keys an agent's session carries.
keep=()
while IFS= read -r name; do keep+=("$name=${!name}"); done < <(
  compgen -e | grep -E '^(HOME|USER|LOGNAME|SHELL|PATH|LANG|LC_.*|TERM|TMPDIR|XDG_RUNTIME_DIR|DBUS_SESSION_BUS_ADDRESS|CONTAINER_ID|CARGO_.*|RUST.*|CC_.*|TC_DECISIONS|TC_CASES)$')
# -o: the first run after a boot starts the container, whose daemons would otherwise inherit the lock and keep it.
exec env -i "${keep[@]}" flock -o "$main/tmp/build.lock" "${DCARGO:-$HOME/.local/bin/dcargo}" "$@"
