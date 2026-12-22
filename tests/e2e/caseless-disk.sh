#!/usr/bin/env bash
# Folders that ignore upper and lower case, for the extraction tests:
#   smb   a Samba share on this machine, mounted over SMB (needs samba,
#         cifs-utils and the kernel's cifs module)
#   ntfs  an NTFS image that ignores case (needs ntfs-3g and FUSE)
#
# Usage: caseless-disk.sh start smb|ntfs   prints the folder
#        caseless-disk.sh stop
# Needs root (uses sudo when not root). For tests only: the share has no
# password and listens on 127.0.0.1, port 4455.
set -euo pipefail

base="${SEEDSYNC_CASELESS_BASE:-/tmp/seedsync-caseless}"
port=4455
as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

start_smb() {
    local dir="$base/smb"
    mkdir -p "$dir/share" "$dir/mount" "$dir/state"
    cat > "$dir/smb.conf" <<EOF
[global]
    server role = standalone server
    interfaces = 127.0.0.1
    bind interfaces only = yes
    smb ports = $port
    map to guest = Bad User
    guest account = $(id -un)
    private dir = $dir/state
    lock directory = $dir/state
    state directory = $dir/state
    cache directory = $dir/state
    pid directory = $dir/state
    ncalrpc dir = $dir/state/ncalrpc
    log file = $dir/state/log
    log level = 3
[share]
    path = $dir/share
    guest ok = yes
    read only = no
    force user = $(id -un)
    create mask = 0777
    directory mask = 0777
    case sensitive = no
    preserve case = yes
EOF
    # Ubuntu may confine smbd to its usual folders; this share isn't one.
    local free=()
    if [ -d /sys/kernel/security/apparmor ] && command -v aa-exec >/dev/null; then
        free=(aa-exec -p unconfined --)
    fi
    chmod 777 "$dir/share"
    as_root ${free[@]+"${free[@]}"} smbd -D -s "$dir/smb.conf"
    for _ in $(seq 50); do
        (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
        sleep 0.1
    done
    as_root mount -t cifs //127.0.0.1/share "$dir/mount" \
        -o "guest,port=$port,vers=3.0,uid=$(id -u),gid=$(id -g),noperm"
    if ! mkdir "$dir/mount/probe" || ! rmdir "$dir/mount/probe"; then
        echo "the SMB share can't be written to:" >&2
        ls -lan "$dir" "$dir/mount" >&2
        as_root tail -n 80 "$dir/state/log" >&2 || true
        as_root dmesg | grep -iE "cifs|smbd|apparmor" | tail -n 20 >&2 || true
        return 1
    fi
    echo "$dir/mount"
}

start_ntfs() {
    local dir="$base/ntfs"
    mkdir -p "$dir/mount"
    truncate -s 64M "$dir/disk.img"
    as_root mkfs.ntfs -F -Q "$dir/disk.img" >/dev/null 2>&1
    as_root lowntfs-3g -o "ignore_case,loop,uid=$(id -u),gid=$(id -g)" \
        "$dir/disk.img" "$dir/mount" >&2
    echo "$dir/mount"
}

case "${1:-} ${2:-}" in
    "start smb") start_smb ;;
    "start ntfs") start_ntfs ;;
    "stop ")
        for kind in smb ntfs; do
            if mountpoint -q "$base/$kind/mount"; then as_root umount "$base/$kind/mount"; fi
        done
        if [ -f "$base/smb/state/smbd.pid" ]; then
            as_root kill "$(as_root cat "$base/smb/state/smbd.pid")" || true
        fi
        as_root rm -rf "$base"
        ;;
    *) echo "usage: $0 start smb|ntfs | stop" >&2; exit 2 ;;
esac
