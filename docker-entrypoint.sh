#!/bin/sh
# The image's ENTRYPOINT and, through the symlinks /usr/local/bin/teamrouter and, for scripts written before 0.2.0,
# /usr/local/bin/teamclaude, what those commands mean inside the container.
set -e

BIN=/usr/local/libexec/teamrouter
DEFAULT_UID=1000
DEFAULT_GID=1000

# Every setting is also read under its name before 0.2.0, TEAMCLAUDE_*; the new one wins, as in the program.
RUN_UID="${TEAMROUTER_UID-$TEAMCLAUDE_UID}"
RUN_GID="${TEAMROUTER_GID-$TEAMCLAUDE_GID}"
SPLIT_STDERR="${TEAMROUTER_SPLIT_STDERR-$TEAMCLAUDE_SPLIT_STDERR}"

# The config: what a variable names, else the one that is in /data. A new installation gets teamrouter.json; an older one
# keeps teamclaude.json and the files beside it, as in the program (`get_config_path`).
files_beside() {
    for file in "$1.state.json" "$1.usage.db" "$1.quota-series.json" "$1.callback.json" "$1-crash.log" "$1-local-ai"; do
        if [ -e "$file" ]; then
            return 0
        fi
    done
    return 1
}
CONFIG="${TEAMROUTER_CONFIG-$TEAMCLAUDE_CONFIG}"
UNUSED=
if [ -z "$CONFIG" ]; then
    CONFIG=/data/teamrouter.json
    if [ -e "$CONFIG" ]; then
        if [ -e /data/teamclaude.json ]; then
            UNUSED=/data/teamclaude.json
        fi
    elif [ -e /data/teamclaude.json ] || { files_beside /data/teamclaude && ! files_beside /data/teamrouter; }; then
        CONFIG=/data/teamclaude.json
    fi
fi
export TEAMROUTER_CONFIG="$CONFIG"

log() {
    echo "[teamrouter] $*"
}

# Whose the data is: TEAMROUTER_UID/_GID, else the config's owner, else /data's owner unless that is root,
# else 1000.
select_user() {
    if [ -n "$RUN_UID" ]; then
        TARGET_UID="$RUN_UID"
        TARGET_GID="${RUN_GID:-$RUN_UID}"
    elif [ -e "$CONFIG" ]; then
        TARGET_UID="$(stat -c %u "$CONFIG")"
        TARGET_GID="$(stat -c %g "$CONFIG")"
    elif [ -d /data ] && [ "$(stat -c %u /data)" != "0" ]; then
        TARGET_UID="$(stat -c %u /data)"
        TARGET_GID="$(stat -c %g /data)"
    else
        TARGET_UID="$DEFAULT_UID"
        TARGET_GID="$DEFAULT_GID"
    fi
}

# `docker exec teamrouter teamrouter …` comes in as root. A command which saves the config replaces the file, and
# a root-owned 0600 file is one the server cannot read: run as the server's user. stdout and stderr stay as they
# are and nothing is printed, so that `status --json` can be piped.
case "${0##*/}" in
teamrouter | teamclaude)
    if [ "$(id -u)" = "0" ]; then
        select_user
        if [ "$TARGET_UID" != "0" ]; then
            export HOME=/data
            exec su-exec "$TARGET_UID:$TARGET_GID" "$BIN" "$@"
        fi
    fi
    exec "$BIN" "$@"
    ;;
esac

if [ -z "$SPLIT_STDERR" ]; then
    exec 2>&1
fi

if [ -n "$UNUSED" ]; then
    log "warning: there are two configs. $CONFIG is used, $UNUSED is not read: move away the one you do not need"
fi

# Saving renames a new file over the config, which a mount point refuses (EBUSY): the server would run, and lose
# every refreshed token at the next restart.
if awk -v path="$CONFIG" '$5 == path { found = 1 } END { exit !found }' /proc/self/mountinfo 2>/dev/null; then
    log "warning: $CONFIG is mounted as a single file and cannot be saved; mount its directory instead"
fi

if [ "$(id -u)" != "0" ]; then
    # `--user`: PID 1 gets no default signal actions, so Ctrl-C would not stop a one-off command without tini.
    if [ "$$" = "1" ]; then
        exec /sbin/tini -- "$@"
    fi
    exec "$@"
fi

select_user

if [ "$TARGET_UID" = "0" ]; then
    log "warning: running as root"
    exec /sbin/tini -- "$@"
fi

if [ ! -d /data ]; then
    mkdir -p /data
fi
if [ "$(stat -c %u /data)" != "$TARGET_UID" ]; then
    chown "$TARGET_UID:$TARGET_GID" /data 2>/dev/null \
        || log "warning: could not chown /data; relying on mount ownership"
fi

export HOME=/data

log "starting as uid=$TARGET_UID gid=$TARGET_GID home=$HOME config=$CONFIG"

# Numbers, not a user name: a name would take the group from /etc/passwd and drop TARGET_GID.
exec su-exec "$TARGET_UID:$TARGET_GID" /sbin/tini -- "$@"
