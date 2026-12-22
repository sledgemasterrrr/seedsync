#!/usr/bin/env bash
# Installs a built .deb in a clean container and checks it:
#   packaging/debian/test-deb.sh dist/seedsync_0.1.0_amd64.deb ubuntu:26.04
# - installs with apt (pulls lftp >= 4.9.3, ssh, 7-Zip) and runs
# - the systemd unit passes systemd-analyze verify
# - a new install runs as its own non-root "seedsync" user and its web UI
#   answers on this computer only
# - the install question (which user) writes the right service override
# - a v0.8.6 ~/.seedsync folder is imported on first start and left as it was
# - remove and purge clean up
set -euo pipefail

DEB=${1:?usage: $0 DEB IMAGE}
IMAGE=${2:?}
NAME=$(basename "$DEB")

docker run --rm -e DEBIAN_FRONTEND=noninteractive -v "$(cd "$(dirname "$DEB")" && pwd)/$NAME:/tmp/$NAME:ro" "$IMAGE" bash -euo pipefail -c "
apt-get update -qq
apt-get install -y -qq systemd >/dev/null 2>&1
apt-get install -y -qq /tmp/$NAME >/dev/null
echo 'ok: installed with apt'
seedsync --version
command -v lftp >/dev/null && command -v ssh >/dev/null && command -v 7z >/dev/null
echo 'ok: lftp, ssh and 7-Zip came with it'
getent passwd seedsync >/dev/null
grep -qx 'User=seedsync' /etc/systemd/system/seedsync.service.d/override.conf
grep -qx 'SEEDSYNC_BIND=127.0.0.1' /etc/default/seedsync
[ \"\$(stat -c %a /etc/default/seedsync)\" = 600 ]
echo 'ok: runs as its own seedsync system user, web UI on this computer only'
systemd-analyze verify /usr/lib/systemd/system/seedsync.service
echo 'ok: systemd unit verifies'

useradd --create-home alice
echo 'seedsync seedsync/username string alice' | debconf-set-selections
dpkg-reconfigure -f noninteractive seedsync
grep -qx 'User=alice' /etc/systemd/system/seedsync.service.d/override.conf
grep -qx 'Environment=\"HOME=/home/alice\"' /etc/systemd/system/seedsync.service.d/override.conf
echo 'ok: picking a user writes the service override'

mkdir -p /home/alice/.seedsync
printf '[Lftp]\nremote_address = box.example\nremote_username = alice\nremote_path = /files\nlocal_path = /home/alice/dl\n\n[Web]\nport = 8899\n' > /home/alice/.seedsync/settings.cfg
echo '{\"downloaded\": [\"Old.Show\"], \"extracted\": []}' > /home/alice/.seedsync/controller.persist
chown -R alice: /home/alice/.seedsync
before=\$(sha256sum /home/alice/.seedsync/settings.cfg /home/alice/.seedsync/controller.persist)
# The same command the unit runs, as alice.
su -s /bin/sh alice -c 'exec /bin/sh -c \"exec /usr/bin/seedsync run --config-dir \\\"\$HOME/.seedsync\\\"\"' >/tmp/run.log 2>&1 &
pid=\$!
for _ in \$(seq 50); do seedsync healthcheck --config-dir /home/alice/.seedsync >/dev/null 2>&1 && break; sleep 0.2; done
seedsync healthcheck --config-dir /home/alice/.seedsync
kill -TERM \$pid; wait \$pid || true
grep -q 'imported settings and history from SeedSync v0.8.6' /tmp/run.log || { cat /tmp/run.log; exit 1; }
grep -q 'SeedSync web UI password (made up on first start)' /tmp/run.log || { cat /tmp/run.log; exit 1; }
test -f /home/alice/.seedsync/seedsync.db
[ \"\$(stat -c %U /home/alice/.seedsync/seedsync.db)\" = alice ]
[ \"\$(sha256sum /home/alice/.seedsync/settings.cfg /home/alice/.seedsync/controller.persist)\" = \"\$before\" ]
echo 'ok: v0.8.6 ~/.seedsync imported on first start, old files unchanged'
# The documented way to reset a forgotten password, as the service's user.
echo 'deb test new pw' | su -s /bin/sh alice -c 'seedsync set-password --config-dir \"\$HOME/.seedsync\"'
su -s /bin/sh alice -c 'exec /usr/bin/seedsync run --config-dir \"\$HOME/.seedsync\"' >/tmp/run2.log 2>&1 &
pid=\$!
for _ in \$(seq 50); do seedsync healthcheck --config-dir /home/alice/.seedsync >/dev/null 2>&1 && break; sleep 0.2; done
kill -TERM \$pid; wait \$pid || true
if grep -q 'made up on first start' /tmp/run2.log; then cat /tmp/run2.log; exit 1; fi
[ \"\$(stat -c %U /home/alice/.seedsync/seedsync.db)\" = alice ]
echo 'ok: set-password works as the service user and no new password is made up'

apt-get remove -y -qq seedsync >/dev/null
test ! -e /usr/bin/seedsync
test -f /home/alice/.seedsync/seedsync.db
apt-get purge -y -qq seedsync >/dev/null
test ! -e /etc/systemd/system/seedsync.service.d
test ! -e /etc/default/seedsync
echo 'ok: remove keeps settings, purge removes the service override and settings file'
echo 'all package checks passed'
"
