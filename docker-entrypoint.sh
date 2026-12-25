#!/bin/sh
# The image's ENTRYPOINT and, through the symlink /usr/local/bin/teamclaude, what `teamclaude` means inside the
# container.
set -e

BIN=/usr/local/libexec/teamclaude
DEFAULT_UID=1000
DEFAULT_GID=1000
CONFIG="${TEAMCLAUDE_CONFIG:-/data/teamclaude.json}"

log() {
    echo "[teamclaude] $*"
}

# Whose the data is: TEAMCLAUDE_UID/_GID, else the config's owner, else /data's owner unless that is root,
# else 1000.
select_user() {
    if [ -n "$TEAMCLAUDE_UID" ]; then
        TARGET_UID="$TEAMCLAUDE_UID"
        TARGET_GID="${TEAMCLAUDE_GID:-$TEAMCLAUDE_UID}"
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

# `docker exec teamclaude teamclaude …` comes in as root. A command which saves the config replaces the file, and
# a root-owned 0600 file is one the server cannot read: run as the server's user. stdout and stderr stay as they
# are and nothing is printed, so that `status --json` can be piped.
if [ "${0##*/}" = "teamclaude" ]; then
    if [ "$(id -u)" = "0" ]; then
        select_user
        if [ "$TARGET_UID" != "0" ]; then
            export HOME=/data
            exec su-exec "$TARGET_UID:$TARGET_GID" "$BIN" "$@"
        fi
    fi
    exec "$BIN" "$@"
fi

if [ -z "$TEAMCLAUDE_SPLIT_STDERR" ]; then
    exec 2>&1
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
