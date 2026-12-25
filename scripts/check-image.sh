#!/usr/bin/env bash
# Builds the Docker image both ways in rootless podman and runs it, with fake accounts and no network.
#
#   scripts/check-image.sh [prebuilt] [source]      default: both
#
# TC_BINARY    the static binary for `prebuilt`; default target/x86_64-unknown-linux-musl/release/teamrouter of this
#              checkout, else of the main one (scripts/build-release.sh makes it)
# TC_PODMAN_ROOT, TC_PODMAN_RUNROOT   podman's own storage; default tmp/podman/root and /tmp/tc-podman-run
# TC_KEEP=1    keep the storage and the images afterwards
#
# Needs podman, flock, python3 and file. Nothing is installed; podman gets a clean environment.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
main=$(dirname "$(cd "$root" && cd "$(git rev-parse --git-common-dir)" && pwd)")
store=${TC_PODMAN_ROOT:-$root/tmp/podman/root}
runroot=${TC_PODMAN_RUNROOT:-/tmp/tc-podman-run}
work=$root/tmp/podman/check-image
lock=$main/tmp/build.lock
mkdir -p "$store" "$runroot" "$root/tmp/podman/tmp" "$main/tmp"

podman_cmd=(env -i HOME="$HOME" PATH="$PATH" XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
  TMPDIR="$root/tmp/podman/tmp" podman --root "$store" --runroot "$runroot")
pm() { "${podman_cmd[@]}" "$@"; }

# Removed from podman's user namespace, where subordinate uids' files can be and where its overlay directory stays
# mounted. Without --root: with it, podman would make the storage anew on the way.
remove_storage() {
  env -i HOME="$HOME" PATH="$PATH" XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
    podman unshare sh -c 'umount "$1/overlay" 2>/dev/null; rm -rf "$@"' sh "$@"
}

cleanup() {
  pm rm -af -t 0 >/dev/null 2>&1 || true
  # Files in the mounted directories belong to subordinate uids.
  pm unshare rm -rf "$work" || true
  if [ -z "${TC_KEEP:-}" ]; then
    remove_storage "$store" "$runroot" "$root/tmp/podman/tmp" || true
    rmdir "$root/tmp/podman" 2>/dev/null || true
  fi
}
trap cleanup EXIT
pm rm -af -t 0 >/dev/null 2>&1 || true
pm unshare rm -rf "$work"
mkdir -p "$work"

failures=0
passes=0
ok() {
  passes=$((passes + 1))
  echo "  ok    $1"
}
bad() {
  failures=$((failures + 1))
  echo "  FAIL  $1"
}
# expect <what> <expected> <actual>
expect() {
  if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2], got [$3]"; fi
}
# contains <what> <needle> <haystack>
contains() {
  case "$3" in *"$2"*) ok "$1" ;; *) bad "$1: [$2] is not in [$3]" ;; esac
}
# status_of <command…>: its exit code, output dropped
status_of() {
  local code=0
  "$@" >/dev/null 2>&1 || code=$?
  echo "$code"
}

# Random, so that a search for it in process lists can only find the key itself.
key=tc-$(od -An -N20 -tx1 /dev/urandom | tr -d ' \n')
printf '%s\n' "$key" >"$work/key"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -1)

# ---- build contexts -------------------------------------------------------------------------------------------------

# The tracked files as they are in this checkout.
checkout() {
  mkdir -p "$1"
  git -C "$root" ls-files -z | tar -C "$root" --null -T - -cf - | tar -C "$1" -xf -
}

prebuilt_context() {
  local binary=${TC_BINARY:-}
  if [ -z "$binary" ]; then
    local rel=target/x86_64-unknown-linux-musl/release/teamrouter
    binary=$root/$rel
    [ -x "$binary" ] || binary=$main/$rel
  fi
  [ -x "$binary" ] || { echo "no static binary at $binary; scripts/build-release.sh makes one" >&2; exit 2; }
  echo "prebuilt binary: $binary ($(sha256sum "$binary" | cut -c1-16))"
  checkout "$work/ctx-prebuilt"
  local out=$work/ctx-prebuilt/target/x86_64-unknown-linux-musl/release
  mkdir -p "$out"
  cp "$binary" "$out/teamrouter"
}

build_image() { # build_image <tag> <context> <podman build options…>
  local tag=$1 context=$2
  shift 2
  echo "building $tag"
  # --format docker: the OCI format has no HEALTHCHECK and drops it.
  flock "$lock" "${podman_cmd[@]}" build --format docker --http-proxy=false --memory=6g "$@" -t "$tag" "$context" \
    >"$work/build.log" 2>&1 || { tail -40 "$work/build.log"; exit 1; }
}

# What .dockerignore lets through, from a checkout which also holds what must stay out.
check_context() {
  echo "== .dockerignore"
  local ctx=$work/ctx-ignore
  checkout "$ctx"
  mkdir -p "$ctx/target/x86_64-unknown-linux-musl/release" "$ctx/target/debug" "$ctx/tmp" "$ctx/data"
  echo x >"$ctx/target/x86_64-unknown-linux-musl/release/teamrouter"
  echo x >"$ctx/target/x86_64-unknown-linux-musl/release/teamrouter.d"
  echo x >"$ctx/target/debug/teamrouter"
  for secret in config.json teamrouter.json data/teamclaude.json .env tmp/token teamclaude-ca.pem teamclaude-leaf.key; do
    echo secret >"$ctx/$secret"
  done
  printf 'FROM docker.io/library/alpine:3.25\nCOPY . /ctx\n' >"$work/Containerfile.context"
  pm build --http-proxy=false --no-cache -f "$work/Containerfile.context" -t tc-check:context "$ctx" >"$work/build.log" 2>&1 \
    || { tail -40 "$work/build.log"; exit 1; }
  local got wanted
  got=$(pm run --rm --network none tc-check:context sh -c 'cd /ctx && find . -type f ! -path "./src/*" | LC_ALL=C sort')
  # podman does not walk into target/ for `COPY .` when the exception has a wildcard; it does when the file is named,
  # as the Dockerfile names it. So the two are checked apart.
  wanted=$(printf '%s\n' ./Cargo.lock ./Cargo.toml ./LICENSE ./docker-entrypoint.sh)
  expect "the context holds only what the Dockerfile copies" "$wanted" "$got"
  local path
  for path in target/x86_64-unknown-linux-musl/release/teamrouter target/x86_64-unknown-linux-musl/release/teamrouter.d \
    target/debug/teamrouter config.json teamrouter.json data/teamclaude.json .env tmp/token teamclaude-ca.pem \
    teamclaude-leaf.key; do
    printf 'FROM scratch\nCOPY %s /x\n' "$path" >"$work/Containerfile.context"
    local code
    code=$(status_of pm build --http-proxy=false -f "$work/Containerfile.context" "$ctx")
    case $path in
      */release/teamrouter) expect "the prebuilt binary can be copied" 0 "$code" ;;
      *) if [ "$code" != 0 ]; then ok "$path cannot be copied"; else bad "$path is in the context"; fi ;;
    esac
  done
  local sources in_context
  sources=$(git -C "$root" ls-files src | wc -l)
  in_context=$(pm run --rm --network none tc-check:context sh -c 'find /ctx/src -type f | wc -l')
  expect "every source file is in the context" "$sources" "$in_context"
}

# ---- running --------------------------------------------------------------------------------------------------------

# data <name> <uid:gid of the config, or ""> <port> <extra proxy JSON>: a directory for /data; prints its path.
data() {
  local dir=$work/data/$image_kind-$1
  mkdir -p "$dir"
  cat >"$dir/teamrouter.json" <<EOF
{"proxy":{"port":$3,"apiKey":"$key"$4},
 "upstream":"http://127.0.0.1:9",
 "accounts":[{"name":"fake-one","type":"apikey","apiKey":"sk-ant-api03-fake-one"},
             {"name":"fake-two","type":"apikey","apiKey":"sk-ant-api03-fake-two"}]}
EOF
  chmod 600 "$dir/teamrouter.json"
  if [ -n "$2" ]; then own "$dir/teamrouter.json" "$2"; fi
  echo "$dir"
}
# own <path> <uid:gid> as the container sees them
own() { pm unshare chown -R "$2" "$1"; }
owner_of() { pm unshare stat -c '%u:%g %a' "$1"; }

# The interval is disabled so that no systemd timer is made (`podman healthcheck run` runs the image's command), and
# the logs are kept in podman's own storage instead of the journal.
run_options=(--health-interval=disable --log-driver=k8s-file)
# start <name> <data dir> [podman run options…]
start() {
  local name=$1 dir=$2
  shift 2
  pm run -d --name "$name" --network none "${run_options[@]}" -v "$dir:/data" "$@" "$image" >/dev/null
}
# idle <name> <data dir> [options…]: the container without a server.
idle() {
  local name=$1 dir=$2
  shift 2
  pm run -d --name "$name" --network none "${run_options[@]}" -v "$dir:/data" "$@" \
    --entrypoint sleep "$image" 600 >/dev/null
}
listening() { # listening <name> <port>
  local hex
  hex=$(printf '%04X' "$2")
  for _ in $(seq 100); do
    pm exec "$1" sh -c "grep -q ':$hex [0-9A-F]*:0000 0A' /proc/net/tcp /proc/net/tcp6" 2>/dev/null && return 0
    sleep 0.1
  done
  echo "$1 does not listen on $2:"
  pm logs "$1" 2>&1 | tail -20
  return 1
}
# The image's HEALTHCHECK command, run as the runtime runs it; prints the exit code.
hc() { status_of pm exec "$1" /bin/sh -c "$healthcheck"; }
# The same through podman's own mechanism.
health_run() { status_of pm healthcheck run "$1"; }
health_status() { pm inspect "$1" --format '{{.State.Health.Status}}'; }
server_ids() { # "uid:gid" of the server process, real ids
  pm exec "$1" sh -c 'p=$(pidof teamrouter); awk "/^Uid:/{u=\$2} /^Gid:/{g=\$2} END{print u \":\" g}" /proc/$p/status'
}
stop_and_exit_code() {
  pm stop -t 20 "$1" >/dev/null
  pm inspect "$1" --format '{{.State.ExitCode}}'
}
# healthy <name> <what>
healthy() {
  expect "$2: the healthcheck command succeeds" 0 "$(hc "$1")"
  expect "$2: podman healthcheck run succeeds" 0 "$(health_run "$1")"
  expect "$2: the container is healthy" healthy "$(health_status "$1")"
}
unhealthy() {
  expect "$2: the healthcheck command fails" 1 "$(hc "$1")"
  expect "$2: podman healthcheck run fails" 1 "$(health_run "$1")"
}

# ---- checks ---------------------------------------------------------------------------------------------------------

check_metadata() {
  echo "== $image_kind: image"
  healthcheck=$(pm image inspect "$image" --format '{{index .HealthCheck.Test 1}}')
  expect "the healthcheck is a shell command" CMD-SHELL "$(pm image inspect "$image" --format '{{index .HealthCheck.Test 0}}')"
  contains "it tests for a config first" '[ -s "$c" ] && teamrouter' "$healthcheck"
  contains "and asks the program itself" 'teamrouter status --json' "$healthcheck"
  expect "interval, timeout, start period, retries" "30s 5s 10s 3" \
    "$(pm image inspect "$image" --format '{{.HealthCheck.Interval}} {{.HealthCheck.Timeout}} {{.HealthCheck.StartPeriod}} {{.HealthCheck.Retries}}')"
  expect "entrypoint and command" "[docker-entrypoint.sh teamrouter] [server --headless]" \
    "$(pm image inspect "$image" --format '{{.Config.Entrypoint}} {{.Config.Cmd}}')"
  local env
  env=$(pm image inspect "$image" --format '{{range .Config.Env}}{{println .}}{{end}}')
  contains "self-update is off" 'TEAMCLAUDE_DISABLE_AUTOUPDATE=1' "$env"
  case "$env" in *_CONFIG=*) bad "the entrypoint finds the config: $env" ;; *) ok "the entrypoint finds the config" ;; esac
  contains "it listens beyond loopback" 'TEAMCLAUDE_HOST=0.0.0.0' "$env"
  case "$env" in *CARGO*) bad "build settings stay in the build stage: $env" ;; *) ok "build settings stay in the build stage" ;; esac
  contains "port 3456 is exposed" '3456/tcp' "$(pm image inspect "$image" --format '{{.Config.ExposedPorts}}')"
  expect "the program's version" "$version" \
    "$(pm run --rm --network none --entrypoint /usr/local/libexec/teamrouter "$image" version | head -1)"
  pm run --rm --network none --entrypoint cat "$image" /usr/local/libexec/teamrouter >"$work/binary"
  contains "the binary is static" 'static' "$(file -b "$work/binary")"
  contains "no node in the image" 'no node' "$(pm run --rm --network none --entrypoint sh "$image" -c 'command -v node || echo no node')"
}

check_healthcheck() {
  echo "== $image_kind: healthcheck"
  local dir
  dir=$(data default "" 3456 "")
  start default "$dir"
  listening default 3456
  healthy default "default port"

  dir=$(data port "" 4567 "")
  start port "$dir"
  listening port 4567
  expect "changed port: nothing listens on 3456" 1 "$(status_of pm exec port nc -z 127.0.0.1 3456)"
  healthy port "changed port"

  dir=$(data trust "" 3456 ',"trustLoopback":false')
  start trust "$dir"
  listening trust 3456
  contains "trustLoopback=false: loopback without the key is refused" '401' \
    "$(pm exec trust wget -q -O /dev/null http://127.0.0.1:3456/teamrouter/status 2>&1 || true)"
  healthy trust "trustLoopback=false"

  dir=$(data proxied "" 3456 ',"trustLoopback":false')
  local dead=http://127.0.0.1:9
  start proxied "$dir" -e http_proxy=$dead -e HTTP_PROXY=$dead -e https_proxy=$dead -e HTTPS_PROXY=$dead \
    -e all_proxy=$dead -e ALL_PROXY=$dead
  listening proxied 3456
  healthy proxied "http_proxy set"

  mkdir -p "$work/data/$image_kind-missing"
  idle missing "$work/data/$image_kind-missing"
  unhealthy missing "no config"
  expect "no config: the healthcheck made none" "" "$(pm exec missing ls -A /data)"
  pm exec missing sh -c ': > /data/teamrouter.json'
  unhealthy missing "empty config"
  expect "empty config: still empty" 0 "$(pm exec missing stat -c %s /data/teamrouter.json)"

  dir=$(data dead "" 3456 "")
  idle dead "$dir"
  unhealthy dead "no server"
  pm rm -f -t 0 port trust proxied missing dead >/dev/null
}

# A stopped server makes `status` wait, so the healthcheck can be looked at while it runs.
check_key_on_no_command_line() {
  echo "== $image_kind: the key is on no command line"
  local server
  server=$(pm exec default pidof teamrouter)
  pm exec default kill -STOP "$server"
  # podman prints the check's verdict; only the exit code is wanted.
  status_of pm healthcheck run default >"$work/hung.code" &
  local runner=$!
  # The pattern is split so that this shell's own command line does not match it.
  pm exec default sh -c '
    pattern="libexec/team""router status --json"
    i=0
    while [ $i -lt 400 ]; do
      all=$(for f in /proc/[0-9]*/cmdline; do tr "\0" " " < "$f" 2>/dev/null; echo; done)
      case "$all" in *"$pattern"*) printf "%s\n" "$all"; exit 0 ;; esac
      i=$((i + 1)); sleep 0.01
    done
    exit 1' >"$work/inside.cmdlines" || true
  ps -e -ww -o args= >"$work/host.cmdlines"
  wait "$runner"
  pm exec default kill -CONT "$server"
  contains "the check was seen running in the container" 'libexec/teamrouter status --json' "$(cat "$work/inside.cmdlines")"
  contains "and podman running it on the host" 'healthcheck run default' "$(cat "$work/host.cmdlines")"
  expect "no command line in the container holds the key" 0 "$(grep -c -F -f "$work/key" "$work/inside.cmdlines" || true)"
  expect "no command line on the host holds the key" 0 "$(grep -c -F -f "$work/key" "$work/host.cmdlines" || true)"
  # 1 is the command failing; podman answers 125 when the runtime's own timeout ends it first.
  case $(cat "$work/hung.code") in
    1 | 125) ok "a server which does not answer does not pass the check" ;;
    *) bad "a server which does not answer: healthcheck run gave $(cat "$work/hung.code")" ;;
  esac
  expect "and healthy again once it does" 0 "$(health_run default)"
  expect "SIGTERM ends the server with 0" 0 "$(stop_and_exit_code default)"
  pm rm default >/dev/null
}

# started_as <data dir> [podman run options…]: what the entrypoint logs for `teamrouter version`.
started_as() {
  local dir=$1
  shift
  pm run --rm --network none -v "$dir:/data" "$@" "$image" version 2>&1
}

check_users() {
  echo "== $image_kind: uid and gid"
  local dir log

  dir=$(data owner 4242:4343 3456 "")
  log=$(started_as "$dir")
  contains "the config's owner" 'starting as uid=4242 gid=4343 home=/data config=/data/teamrouter.json' "$log"
  start owner "$dir"
  listening owner 3456
  expect "the server runs as the config's owner" 4242:4343 "$(server_ids owner)"
  expect "tini is PID 1" tini "$(pm exec owner cat /proc/1/comm)"
  expect "/data was given to that user" "4242:4343" "$(pm exec owner stat -c %u:%g /data)"
  healthy owner "server under another uid"

  # docker exec comes in as root: the program has to drop to the server's user, or its saves lock the server out.
  local json
  json=$(pm exec owner teamrouter status --json)
  if printf '%s' "$json" | python3 -I -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if "fake-two" in json.dumps(d) else 1)'; then
    ok "docker exec … status --json is clean JSON"
  else
    bad "docker exec … status --json: $json"
  fi
  expect "the config before a change" "4242:4343 600" "$(owner_of "$dir/teamrouter.json")"
  local before after
  before=$(pm unshare stat -c %i "$dir/teamrouter.json")
  expect "docker exec … priority succeeds" 0 "$(status_of pm exec owner teamrouter priority fake-two 7)"
  after=$(pm unshare stat -c %i "$dir/teamrouter.json")
  if [ "$before" != "$after" ]; then ok "the save replaced the file"; else bad "the save did not replace the file"; fi
  expect "the config keeps its owner and mode" "4242:4343 600" "$(owner_of "$dir/teamrouter.json")"
  contains "the change is in the file" '"priority": 7' "$(pm unshare cat "$dir/teamrouter.json")"
  expect "nothing in /data belongs to root" "" "$(pm exec owner find /data -user 0)"
  healthy owner "after the change"
  expect "SIGTERM ends it with 0" 0 "$(stop_and_exit_code owner)"
  pm rm owner >/dev/null

  contains "TEAMROUTER_UID outranks the owner" 'starting as uid=1234 gid=1234 ' "$(started_as "$dir" -e TEAMROUTER_UID=1234)"
  contains "TEAMROUTER_GID goes with it" 'starting as uid=1234 gid=55 ' \
    "$(started_as "$dir" -e TEAMROUTER_UID=1234 -e TEAMROUTER_GID=55)"
  contains "TEAMROUTER_GID alone says nothing" 'starting as uid=4242 gid=4343 ' "$(started_as "$dir" -e TEAMROUTER_GID=55)"

  # Uid 1000 with another group: a user name would have brought group 1000 from /etc/passwd.
  dir=$(data group 1000:1000 3456 "")
  own "$dir/teamrouter.json" 1000:55
  start group "$dir" -e TEAMROUTER_UID=1000 -e TEAMROUTER_GID=55
  listening group 3456
  expect "the server has the given group" 1000:55 "$(server_ids group)"
  pm rm -f -t 0 group >/dev/null

  dir=$work/data/$image_kind-volume
  mkdir -p "$dir"
  own "$dir" 2222:3333
  contains "without a config, /data's owner" 'starting as uid=2222 gid=3333 ' "$(started_as "$dir")"

  dir=$work/data/$image_kind-rootvol
  mkdir -p "$dir"
  contains "/data is root's and empty: 1000" 'starting as uid=1000 gid=1000 ' "$(started_as "$dir")"
  expect "and /data is given to 1000" "1000:1000 755" "$(owner_of "$dir")"

  dir=$(data asroot "" 3456 "")
  start asroot "$dir" -e TEAMROUTER_UID=0
  listening asroot 3456
  contains "uid 0 is said to be root" 'warning: running as root' "$(pm logs asroot 2>&1)"
  expect "and runs as root" 0:0 "$(server_ids asroot)"
  healthy asroot "running as root"
  expect "SIGTERM ends it with 0" 0 "$(stop_and_exit_code asroot)"
  pm rm asroot >/dev/null

  dir=$(data user 1234:1234 3456 "")
  own "$dir" 1234:1234
  start user "$dir" --user 1234:1234
  listening user 3456
  expect "--user: the server runs as that user" 1234:1234 "$(server_ids user)"
  expect "--user: tini is PID 1" tini "$(pm exec user cat /proc/1/comm)"
  contains "--user: the log is there" 'TeamRouter Proxy' "$(pm logs user 2>&1)"
  case "$(pm logs user 2>&1)" in *'starting as'*) bad "--user: the entrypoint still picked a user" ;; *) ok "--user: no user is picked" ;; esac
  healthy user "--user"
  expect "--user: docker exec … priority succeeds" 0 "$(status_of pm exec user teamrouter priority fake-two 3)"
  expect "--user: the config keeps its owner and mode" "1234:1234 600" "$(owner_of "$dir/teamrouter.json")"
  expect "--user: SIGTERM ends it with 0" 0 "$(stop_and_exit_code user)"
  pm rm user >/dev/null

  # A mount of the single file cannot be saved (EBUSY); the entrypoint says so at the start.
  dir=$(data single "" 3456 "")
  local warning
  warning=$(pm run --rm --network none -v "$dir/teamrouter.json:/data/teamrouter.json" "$image" version 2>&1)
  contains "a config mounted as a single file is warned about" 'is mounted as a single file and cannot be saved' "$warning"
}

# What an image of 0.1.0 left in /data, how it was started, and the command scripts have for it.
check_old_names() {
  echo "== $image_kind: the names up to 0.1.0"
  local dir log
  dir=$(data older 4242:4343 3456 "")
  pm unshare mv "$dir/teamrouter.json" "$dir/teamclaude.json"
  log=$(started_as "$dir")
  contains "an existing teamclaude.json is used" 'starting as uid=4242 gid=4343 home=/data config=/data/teamclaude.json' "$log"
  start older "$dir"
  listening older 3456
  healthy older "a config of the old name"
  expect "docker exec … teamclaude priority succeeds" 0 "$(status_of pm exec older teamclaude priority fake-two 7)"
  expect "the old config keeps its owner and mode" "4242:4343 600" "$(owner_of "$dir/teamclaude.json")"
  contains "the change is in that file" '"priority": 7' "$(pm unshare cat "$dir/teamclaude.json")"
  expect "SIGTERM ends it with 0" 0 "$(stop_and_exit_code older)"
  expect "and there is no file of the new name" "" "$(pm unshare sh -c 'ls "$1" | grep teamrouter || true' sh "$dir")"
  pm rm older >/dev/null
  contains "the old variables still count" 'starting as uid=1234 gid=55 ' \
    "$(started_as "$dir" -e TEAMCLAUDE_UID=1234 -e TEAMCLAUDE_GID=55)"
  contains "TEAMCLAUDE_CONFIG names the config" 'config=/data/other.json' \
    "$(started_as "$dir" -e TEAMCLAUDE_CONFIG=/data/other.json)"
  start older "$dir" -e TEAMCLAUDE_HOST=127.0.0.1
  listening older 3456
  expect "TEAMCLAUDE_HOST outranks the image's own" 1 "$(pm exec older sh -c 'grep -c " 0100007F:0D80 .* 0A" /proc/net/tcp')"
  pm rm -f -t 0 older >/dev/null
}

# ---- main -----------------------------------------------------------------------------------------------------------

ways=("$@")
[ ${#ways[@]} -gt 0 ] || ways=(prebuilt source)

check_context
for image_kind in "${ways[@]}"; do
  image=tc-check:$image_kind
  case $image_kind in
    prebuilt)
      prebuilt_context
      build_image "$image" "$work/ctx-prebuilt" --build-arg BINARY=prebuilt
      ;;
    source)
      # A clean checkout: no target/, so the `prebuilt` stage must not be built.
      checkout "$work/ctx-source"
      build_image "$image" "$work/ctx-source" --build-arg CARGO_BUILD_JOBS=2
      grep -E 'Compiling teamrouter|Finished' "$work/build.log" | tail -2 || true
      ;;
    *)
      echo "unknown way: $image_kind" >&2
      exit 2
      ;;
  esac
  check_metadata
  check_healthcheck
  check_key_on_no_command_line
  check_users
  check_old_names
done

echo "$passes passed, $failures failed"
[ "$failures" -eq 0 ]
