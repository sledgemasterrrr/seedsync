#!/usr/bin/env bash
# Starts a throwaway OpenSSH server in Docker for the integration tests and
# prints the environment variables the tests read.
#
#   eval "$(tests/e2e/ssh-test-server.sh start)"
#   cargo test --workspace
#   tests/e2e/ssh-test-server.sh stop
#
# The server allows password and key logins for user "seed". Two settings
# are changed from the defaults so parallel tests are not throttled:
#   PerSourcePenalties no  (OpenSSH 9.8+ blocks a source after failed logins,
#                           and some tests fail logins on purpose)
#   MaxStartups 100        (many tests connect at once)
set -euo pipefail

NAME=seedsync-ssh-test
IMAGE=linuxserver/openssh-server:latest
PORT=${SEEDSYNC_TEST_SSH_PORT:-2222}
PASSWORD=seedsync-test-pw

case "${1:-}" in
  start)
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    docker run -d --name "$NAME" \
      -e PUID=1000 -e PGID=1000 -e TZ=Etc/UTC \
      -e USER_NAME=seed -e USER_PASSWORD="$PASSWORD" -e PASSWORD_ACCESS=true \
      -p "127.0.0.1:${PORT}:2222" "$IMAGE" >/dev/null
    # Wait for the first start to write its config, then relax the limits.
    for _ in $(seq 60); do
      docker exec "$NAME" test -f /config/sshd/sshd_config 2>/dev/null && break
      sleep 1
    done
    docker exec "$NAME" sh -c \
      'printf "\nPerSourcePenalties no\nMaxStartups 100\n" >> /config/sshd/sshd_config'
    docker restart "$NAME" >/dev/null
    for _ in $(seq 60); do
      if grep -q 'ls.io-init\] done' < <(docker logs "$NAME" 2>&1) \
        && (exec 3<>"/dev/tcp/127.0.0.1/${PORT}") 2>/dev/null; then
        break
      fi
      sleep 1
    done
    sleep 2
    echo "export SEEDSYNC_TEST_SSH_HOST=127.0.0.1"
    echo "export SEEDSYNC_TEST_SSH_PORT=${PORT}"
    echo "export SEEDSYNC_TEST_SSH_USER=seed"
    echo "export SEEDSYNC_TEST_SSH_PASSWORD=${PASSWORD}"
    ;;
  stop)
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    ;;
  *)
    echo "usage: $0 start|stop" >&2
    exit 2
    ;;
esac
