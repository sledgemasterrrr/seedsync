#!/usr/bin/env bash
# Builds the SeedSync .deb from an already built binary:
#   packaging/debian/build-deb.sh target/release/seedsync 0.1.0 amd64 dist/
# Needs dpkg-deb and objdump (binutils).
set -euo pipefail

BIN=${1:?usage: $0 BINARY VERSION ARCH OUTDIR}
VERSION=${2:?}
ARCH=${3:?amd64 or arm64}
OUT=${4:?}
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)

case "$ARCH" in amd64 | arm64) ;; *) echo "unsupported arch $ARCH" >&2; exit 2 ;; esac

# The newest glibc symbol version the binary needs sets libc6's minimum.
glibc=$(objdump -T "$BIN" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/GLIBC_//' | sort -uV | tail -1)
[ -n "$glibc" ] || { echo "could not read the glibc version $BIN needs" >&2; exit 1; }

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
PKG=$STAGE/seedsync

install -D -m 0755 "$BIN" "$PKG/usr/bin/seedsync"
install -D -m 0644 "$ROOT/packaging/systemd/seedsync.service" "$PKG/usr/lib/systemd/system/seedsync.service"
install -D -m 0644 "$ROOT/LICENSE.txt" "$PKG/usr/share/doc/seedsync/copyright"
mkdir -p "$PKG/DEBIAN"
for f in config postinst prerm postrm; do
    install -m 0755 "$HERE/$f" "$PKG/DEBIAN/$f"
done
install -m 0644 "$HERE/templates" "$PKG/DEBIAN/templates"

size=$(du -sk --exclude=DEBIAN "$PKG" | cut -f1)
cat >"$PKG/DEBIAN/control" <<CONTROL
Package: seedsync
Version: $VERSION
Architecture: $ARCH
Maintainer: SeedSync <https://github.com/sledgemasterrrr/seedsync/issues>
Installed-Size: $size
Depends: libc6 (>= $glibc), lftp (>= 4.9.3), openssh-client, debconf (>= 0.5) | debconf-2.0
Recommends: 7zip | p7zip-full
Suggests: 7zip-rar
Section: net
Priority: optional
Homepage: https://github.com/sledgemasterrrr/seedsync
Description: SeedSync Revamped: fast, self-healing sync from your seedbox
 SeedSync Revamped is SeedSync rewritten in Rust. It keeps a local folder in sync with a folder on your seedbox over
 SSH (SFTP). It downloads new files automatically, resumes after any
 interruption, extracts archives and is run from a web page on port 8800.
 This version replaces SeedSync 0.8.6 and keeps its settings and history.
CONTROL

mkdir -p "$OUT"
deb="$OUT/seedsync_${VERSION}_${ARCH}.deb"
dpkg-deb --root-owner-group --build -Zxz "$PKG" "$deb" >/dev/null
echo "$deb"
