#!/usr/bin/env bash
# Checks a built SeedSync image end to end against the SSH test server:
#   eval "$(tests/e2e/ssh-test-server.sh start)"
#   packaging/docker/test-image.sh seedsync:test
#
# 1. Moving over from v0.8.6: a /config holding only the old settings.cfg,
#    controller.persist and autoqueue.persist (owned by uid 1000, as the old
#    image left them) is imported on first start, the old files stay
#    byte-for-byte the same, and the seedbox files arrive intact.
# 2. Unraid style PUID=99/PGID=100: SeedSync runs as 99:100, never root,
#    and what it writes belongs to 99:100.
# 3. The old `docker run --user UID:GID` way still downloads (ssh needs a
#    name for the user, which the entrypoint provides), and key login works
#    with keys mounted read-only at /keys, whoever owns them.
# 4. `seedsync benchmark` works through `docker exec -u seedsync` without
#    leaving root-owned files in /config.
# 5. The health check turns healthy; lftp is 4.9.3 or newer; 7-Zip can read
#    RAR.
set -euo pipefail

IMAGE=${1:?usage: $0 IMAGE}
: "${SEEDSYNC_TEST_SSH_HOST:?start tests/e2e/ssh-test-server.sh first}"
: "${SEEDSYNC_TEST_SSH_PORT:?}" "${SEEDSYNC_TEST_SSH_USER:?}" "${SEEDSYNC_TEST_SSH_PASSWORD:?}"
SSH_CONTAINER=seedsync-ssh-test
REMOTE=/config/image-test
WORK=$(mktemp -d)
CONTAINERS=()
PORT=8890

cleanup() {
    local rc=$?
    for c in "${CONTAINERS[@]}"; do
        if [ "$rc" != 0 ]; then docker logs "$c" 2>&1 | tail -40 || true; fi
        docker rm -f "$c" >/dev/null 2>&1 || true
    done
    sudo rm -rf "$WORK"
    docker exec "$SSH_CONTAINER" rm -rf "$REMOTE" || true
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "ok: $*"; }

# ---- files on the "seedbox" ----
docker exec "$SSH_CONTAINER" sh -c "
    set -e
    rm -rf $REMOTE && mkdir -p '$REMOTE/Some Show S01/extras'
    head -c 7000001 /dev/urandom > '$REMOTE/big file.bin'
    head -c 300000 /dev/urandom > '$REMOTE/Some Show S01/e01.mkv'
    head -c 12345 /dev/urandom > '$REMOTE/Some Show S01/extras/notes.txt'
    head -c 100 /dev/urandom > '$REMOTE/already-had-this.bin'
    chown -R 1000:1000 $REMOTE
    cd $REMOTE && find . -type f -exec sha256sum {} + | sort -k2"  >"$WORK/remote.sha"

# Everything except the file the old app had already downloaded.
grep -v already-had-this "$WORK/remote.sha" >"$WORK/expected.sha"

legacy_config() {
    local dir=$1 port=$2
    mkdir -p "$dir"
    cat >"$dir/settings.cfg" <<CFG
[General]
debug = False
verbose = False

[Lftp]
remote_address = $SEEDSYNC_TEST_SSH_HOST
remote_username = $SEEDSYNC_TEST_SSH_USER
remote_password = $SEEDSYNC_TEST_SSH_PASSWORD
remote_port = $SEEDSYNC_TEST_SSH_PORT
remote_path = $REMOTE
local_path = /downloads
remote_path_to_scan_script = /tmp
use_ssh_key = False
num_max_parallel_downloads = 2
num_max_parallel_files_per_download = 2
num_max_connections_per_root_file = 3
num_max_connections_per_dir_file = 2
num_max_total_connections = 0
use_temp_file = True

[Controller]
interval_ms_remote_scan = 2000
interval_ms_local_scan = 1000
interval_ms_downloading_scan = 500
extract_path = /downloads
use_local_path_as_extract_path = True

[Web]
port = $port

[AutoQueue]
enabled = True
patterns_only = False
auto_extract = False

CFG
    echo '{"downloaded": ["already-had-this.bin"], "extracted": []}' >"$dir/controller.persist"
    echo '{"patterns": []}' >"$dir/autoqueue.persist"
}

wait_downloaded() {
    local dl=$1 name=$2
    for _ in $(seq 120); do
        if [ -f "$dl/big file.bin" ] && [ -f "$dl/Some Show S01/extras/notes.txt" ] \
            && (cd "$dl" && sudo find . -type f -not -name '*.lftp*' -exec sha256sum {} + | sort -k2) \
                | cmp -s - "$WORK/expected.sha"; then
            pass "$name: every file arrived and matches the seedbox (SHA-256)"
            return 0
        fi
        sleep 1
    done
    (cd "$dl" && sudo find . -type f -exec sha256sum {} + | sort -k2) | diff - "$WORK/expected.sha" || true
    fail "$name: downloads did not finish or do not match"
}

# Logs in and leaves the session cookie in $2.
login() {
    local port=$1 jar=$2 password=$3
    python3 -c 'import json,sys; print(json.dumps({"password": sys.argv[1]}))' "$password" \
        | curl -fsS -c "$jar" -H 'Content-Type: application/json' --data-binary @- \
            "http://127.0.0.1:$port/api/login" >/dev/null
}

needs_login() {
    local port=$1 code
    code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/api/settings")
    [ "$code" = 401 ] || fail "port $port: /api/settings answered $code without a login, expected 401"
}

wait_healthy() {
    local c=$1
    for _ in $(seq 90); do
        case "$(docker inspect -f '{{.State.Health.Status}}' "$c")" in
            healthy) pass "$c: health check is healthy"; return 0 ;;
        esac
        sleep 1
    done
    fail "$c: never became healthy"
}

# ---- 1 + 2: v0.8.6 config, Unraid PUID/PGID ----
CFG1="$WORK/c1/config" DL1="$WORK/c1/downloads"
legacy_config "$CFG1" "$PORT"
mkdir -p "$DL1"
sudo chown -R 1000:1000 "$CFG1"
sudo chown 99:100 "$DL1"
(cd "$CFG1" && sha256sum settings.cfg controller.persist autoqueue.persist) >"$WORK/legacy.sha"

CONTAINERS+=(seedsync-image-unraid)
docker run -d --name seedsync-image-unraid --network host \
    -e PUID=99 -e PGID=100 \
    -v "$CFG1:/config" -v "$DL1:/downloads" "$IMAGE" >/dev/null
wait_healthy seedsync-image-unraid
wait_downloaded "$DL1" "v0.8.6 config + PUID 99"
[ ! -e "$DL1/already-had-this.bin" ] || fail "a file the old app had downloaded was fetched again"
pass "history from controller.persist was kept (old download not fetched again)"
(cd "$CFG1" && sudo sha256sum -c --quiet "$WORK/legacy.sha") || fail "old config files were changed"
pass "old settings.cfg / *.persist files are unchanged"
needs_login "$PORT"
pass "the API refuses requests without a login"
password=$(docker logs seedsync-image-unraid 2>&1 | sed -n 's/^SeedSync web UI password (made up on first start): //p' | head -1)
[ -n "$password" ] || fail "no first-start password in the container log"
pass "first start printed a password to docker logs"
grep -q 'only answers on this computer' <<<"$(docker logs seedsync-image-unraid 2>&1)" \
    && fail "the image listens on 127.0.0.1 only; Unraid could not reach it"
login "$PORT" "$WORK/jar1" "$password" || fail "could not log in with the printed password"
pass "logged in with the printed password"
settings=$(curl -fsS -b "$WORK/jar1" "http://127.0.0.1:$PORT/api/settings")
python3 - "$settings" <<'PY' || fail "imported settings are wrong"
import json, sys
raw = json.loads(sys.argv[1])["sections"]
s = {sec: {e["key"]: e["value"] for e in entries} for sec, entries in raw.items()}
assert s["Lftp"]["num_max_connections_per_root_file"] == "3", s["Lftp"]
assert s["Lftp"]["local_path"] == "/downloads"
assert s["Controller"]["interval_ms_remote_scan"] == "2000"
assert "test-pw" not in sys.argv[1], "password shown"
assert any(e["key"] == "remote_password" and e["has_value"] for e in raw["Lftp"])
PY
pass "settings were imported and the password is not shown"
users=$(docker top seedsync-image-unraid -eo pid,uid,comm | awk 'NR>1 && $3!="tini" {print $2}' | sort -u)
[ "$users" = "99" ] || fail "processes run as uid(s) $users, expected only 99"
pass "SeedSync and lftp run as uid 99, not root"
docker exec -u seedsync seedsync-image-unraid seedsync benchmark "big file.bin" --runs 1 --dir /downloads/.bench \
    || fail "benchmark inside the container"
pass "seedsync benchmark works through docker exec"
docker exec seedsync-image-unraid seedsync healthcheck || fail "healthcheck run as root"
bad=$(sudo find "$DL1" "$CFG1" \( ! -uid 99 -o ! -gid 100 \) -print | head -5)
[ -z "$bad" ] || fail "files not owned by 99:100: $bad"
pass "everything written belongs to 99:100"

# ---- 3: --user UID:GID (how v0.8.6 was run) ----
CFG2="$WORK/c2/config" DL2="$WORK/c2/downloads"
legacy_config "$CFG2" $((PORT + 1))
mkdir -p "$DL2"
sudo chown -R 1234:1234 "$WORK/c2"
CONTAINERS+=(seedsync-image-user)
docker run -d --name seedsync-image-user --network host --user 1234:1234 \
    -e SEEDSYNC_WEB_PASSWORD='image test pw 42' \
    -v "$CFG2:/config" -v "$DL2:/downloads" "$IMAGE" >/dev/null
wait_downloaded "$DL2" "--user 1234:1234"
grep -q 'made up on first start' <<<"$(docker logs seedsync-image-user 2>&1)" \
    && fail "a password was made up although SEEDSYNC_WEB_PASSWORD was set"
needs_login $((PORT + 1))
login $((PORT + 1)) "$WORK/jar2" 'image test pw 42' || fail "SEEDSYNC_WEB_PASSWORD did not set the login"
curl -fsS -b "$WORK/jar2" "http://127.0.0.1:$((PORT + 1))/api/settings" >/dev/null || fail "API after login"
pass "SEEDSYNC_WEB_PASSWORD sets the login"

# ---- 3b: key login with keys mounted read-only at /keys (Unraid template) ----
CFG3="$WORK/c3/config" DL3="$WORK/c3/downloads" KEYS="$WORK/c3/keys"
legacy_config "$CFG3" $((PORT + 2))
sed -i -e 's/^use_ssh_key = False/use_ssh_key = True/' -e 's/^remote_password = .*/remote_password =/' "$CFG3/settings.cfg"
mkdir -p "$DL3" "$KEYS"
ssh-keygen -q -t ed25519 -N '' -C seedsync-image-test -f "$KEYS/id_ed25519"
# Owned by root and readable by all: the copy inside must still satisfy ssh.
sudo chown -R root:root "$KEYS" && sudo chmod 644 "$KEYS/id_ed25519"
docker exec -i "$SSH_CONTAINER" sh -c \
    'mkdir -p /config/.ssh && cat >> /config/.ssh/authorized_keys && chown -R 1000:1000 /config/.ssh && chmod 700 /config/.ssh && chmod 600 /config/.ssh/authorized_keys' \
    <"$KEYS/id_ed25519.pub"
sudo chown -R 1000:1000 "$CFG3" "$DL3"
CONTAINERS+=(seedsync-image-keys)
docker run -d --name seedsync-image-keys --network host \
    -v "$CFG3:/config" -v "$DL3:/downloads" -v "$KEYS:/keys:ro" "$IMAGE" >/dev/null
wait_downloaded "$DL3" "key login from /keys"

# ---- 3c: the same as root (PUID=0): root's passwd home is /root but
# SeedSync's is /home/seedsync, and lftp's ssh must still find the key ----
CFG4="$WORK/c4/config" DL4="$WORK/c4/downloads"
legacy_config "$CFG4" $((PORT + 3))
sed -i -e 's/^use_ssh_key = False/use_ssh_key = True/' -e 's/^remote_password = .*/remote_password =/' "$CFG4/settings.cfg"
mkdir -p "$DL4"
CONTAINERS+=(seedsync-image-root-keys)
docker run -d --name seedsync-image-root-keys --network host -e PUID=0 -e PGID=0 \
    -v "$CFG4:/config" -v "$DL4:/downloads" -v "$KEYS:/keys:ro" "$IMAGE" >/dev/null
wait_downloaded "$DL4" "key login from /keys as root (PUID=0)"
docker exec "$SSH_CONTAINER" sed -i '/seedsync-image-test/d' /config/.ssh/authorized_keys

# ---- 4: tools ----
docker run --rm --entrypoint sh "$IMAGE" -c '
    set -e
    v=$(lftp --version | head -1 | sed -n "s/.*Version \([0-9.]*\).*/\1/p")
    [ "$(printf "%s\n4.9.3\n" "$v" | sort -V | head -1)" = 4.9.3 ] || { echo "lftp $v is too old"; exit 1; }
    7z i | grep -q "Rar.so" || { echo "7-Zip has no RAR codec"; exit 1; }
    seedsync --version
' || fail "tools in the image"
pass "lftp >= 4.9.3 and 7-Zip with RAR are in the image"
echo "all image checks passed"
