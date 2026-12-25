#!/usr/bin/env bash
# Replays the sample's decisions against the Rust AccountManager, pool after pool.
#   compare/decisions/run.sh [first seed] [last seed]        (default 1 5000)
# TC_SAMPLE: the sample's directory, tmp/node by default. TC_LANE: as for scripts/cargo.sh. JOBS: how many at once (4).
set -euo pipefail
cd "$(dirname "$0")/../.."
export NODE=${NODE:-$(command -v node || echo "$HOME/.local/bin/node")}
TEST=$(scripts/cargo.sh test --lib --no-run --message-format=json |
  "$NODE" -e 'for (const l of require("fs").readFileSync(0, "utf8").split("\n")) { if (l[0] !== "{") continue; const m = JSON.parse(l); if (m.executable && m.target.name === "teamrouter") console.log(m.executable); }' | tail -1)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
export TEST WORK
batch() {
  local trace=$WORK/$1.jsonl status=0
  HOME=$WORK "$NODE" compare/decisions/trace.mjs --seeds "$1-$2" --out "$trace" 2>/dev/null
  TC_DECISIONS=$trace "$TEST" --exact account_manager::tests::decisions::decisions_are_the_samples --nocapture \
    >"$trace.txt" 2>&1 || status=1
  echo "seeds $1-$2: $(grep -m1 ' pools, ' "$trace.txt" || true)"
  [ "$status" -eq 0 ] || grep -v '^$\|^running\|^test \|^failures\|^note\| pools, ' "$trace.txt"
  rm -f "$trace" "$trace.txt"
  return "$status"
}
export -f batch
for ((from = ${1:-1}; from <= ${2:-5000}; from += 100)); do
  echo "$from $((from + 99 < ${2:-5000} ? from + 99 : ${2:-5000}))"
done | xargs -P "${JOBS:-4}" -L 1 bash -c 'batch "$1" "$2"' batch
