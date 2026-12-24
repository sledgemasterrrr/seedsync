# Packaging

| Folder | Ships | Tested by |
| --- | --- | --- |
| `docker/` | Docker image for amd64 and arm64 (`ghcr.io/sledgemasterrrr/seedsync-revamped`) | `docker/test-image.sh` |
| `unraid/` | Unraid template and icon | XML checked in CI |
| `debian/` | Debian/Ubuntu package (`seedsync_<version>_<arch>.deb`) | `debian/test-deb.sh` |
| `systemd/` | The service unit the Debian package installs | `systemd-analyze verify` in `test-deb.sh` |

How to install each one is in [docs/install.md](../docs/install.md).
The `Packages` workflow builds both on native amd64 and arm64 runners,
runs the tests below, and on `master` publishes the image as `edge`
(a `v*` tag publishes `latest` and the version).

## Testing locally

```sh
# Docker image
docker build -f packaging/docker/Dockerfile -t seedsync:test .
eval "$(tests/e2e/ssh-test-server.sh start)"
packaging/docker/test-image.sh seedsync:test

# Debian package
cargo build --release --bin seedsync
packaging/debian/build-deb.sh target/release/seedsync 1.1.0 amd64 dist
packaging/debian/test-deb.sh dist/seedsync_1.1.0_amd64.deb ubuntu:26.04
```

`test-image.sh` checks, against the SSH test server: an old v0.8.6
`/config` is imported and left unchanged, files arrive intact (SHA-256),
PUID/PGID 99:100 is used for every process and file, `--user` and key
login from `/keys` work, `seedsync benchmark` works through `docker exec`,
the health check turns healthy, the API refuses requests without a login,
the first-start password is printed to `docker logs` and works,
`SEEDSYNC_WEB_PASSWORD` sets the login, and lftp and 7-Zip (with RAR) are
present.

`test-deb.sh` installs the package with apt in a clean container and checks
the service unit, the install question (which user), the import of an old
`~/.seedsync`, and remove/purge.

The legacy packaging is in `legacy/src/docker` and `legacy/src/debian`.
