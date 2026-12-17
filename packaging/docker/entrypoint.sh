#!/bin/sh
# Starts SeedSync as the user that owns your files.
#
# Started as root (the usual case, and Unraid's): the built-in "seedsync"
# user takes the PUID/PGID you set (Unraid: 99/100), /config is handed to
# it, and SeedSync runs as that user, never as root.
#
# Started with `docker run --user UID:GID` (how SeedSync v0.8.6 was run):
# that user is given a name so ssh works, then SeedSync starts as it.
set -eu

umask "${UMASK:-022}"

is_number() {
    case "$1" in
        '' | *[!0-9]*) return 1 ;;
        *) return 0 ;;
    esac
}

if [ "$(id -u)" = 0 ]; then
    puid="${PUID:-1000}"
    pgid="${PGID:-1000}"
    if ! is_number "$puid" || ! is_number "$pgid"; then
        echo "error: PUID and PGID must be numbers (got PUID=$puid PGID=$pgid)" >&2
        exit 1
    fi
    if [ "$puid" = 0 ]; then
        echo "warning: PUID is 0, so SeedSync runs as root; set PUID/PGID to your own user" >&2
        exec "$@"
    fi
    if [ "$(id -g seedsync)" != "$pgid" ]; then
        groupmod --non-unique --gid "$pgid" seedsync
    fi
    if [ "$(id -u seedsync)" != "$puid" ]; then
        usermod --non-unique --uid "$puid" seedsync
    fi
    # Only /config and the home folder are taken over; /downloads is
    # left alone, it is yours and may be huge. -xdev keeps out of anything
    # mounted inside them (such as a read-only key folder).
    for dir in /config /home/seedsync; do
        find "$dir" -xdev \( ! -user "$puid" -o ! -group "$pgid" \) \
            -exec chown -h "$puid:$pgid" {} + 2>/dev/null \
            || echo "note: could not give everything in $dir to $puid:$pgid" >&2
    done
    # Keys mounted at /keys (any owner, read-only is fine) are copied in
    # with the owner and permissions ssh insists on.
    if [ -d /keys ]; then
        for key in /keys/*; do
            [ -f "$key" ] || continue
            install -o "$puid" -g "$pgid" -m 600 "$key" "/home/seedsync/.ssh/$(basename "$key")"
        done
    fi
    if [ ! -w /downloads ] || [ "$(stat -c %u /downloads)" = 0 ]; then
        echo "note: /downloads is owned by $(stat -c %u:%g /downloads); SeedSync runs as $puid:$pgid and needs to write there" >&2
    fi
    exec setpriv --reuid="$puid" --regid="$pgid" --init-groups -- "$@"
fi

# Running as a user picked with --user. ssh refuses to start for a user
# id with no name, so give it one without touching /etc/passwd.
if ! getent passwd "$(id -u)" >/dev/null 2>&1; then
    wrap_dir="$(mktemp -d)"
    echo "seedsync:x:$(id -u):$(id -g):SeedSync:${HOME}:/usr/sbin/nologin" >"$wrap_dir/passwd"
    echo "seedsync:x:$(id -g):" >"$wrap_dir/group"
    NSS_WRAPPER_PASSWD="$wrap_dir/passwd"
    NSS_WRAPPER_GROUP="$wrap_dir/group"
    LD_PRELOAD="libnss_wrapper.so"
    export NSS_WRAPPER_PASSWD NSS_WRAPPER_GROUP LD_PRELOAD
fi
exec "$@"
