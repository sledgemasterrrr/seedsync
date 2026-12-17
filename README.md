<p align="center">
  <img src="docs/images/logo.svg" alt="SeedSync Revamped" width="620">
</p>

<p align="center">
  <strong>A fast, resilient seedbox sync client — rebuilt in Rust.</strong>
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/Rust-1.89+-orange?logo=rust&logoColor=white"></a>
  <a href="LICENSE.txt"><img alt="License" src="https://img.shields.io/badge/license-Apache_2.0-blue"></a>
  <a href="https://github.com/sledgemasterrrr/seedsync/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/sledgemasterrrr/seedsync/actions/workflows/ci.yml/badge.svg"></a>
</p>

> **Rewrite in progress:** SeedSync is being rebuilt as a single Rust binary with a modern web UI. The original Python + Angular app remains available in [`legacy/`](legacy/README.md) until the rewrite reaches feature parity.

## What it does

SeedSync automatically watches a remote Linux server or seedbox, queues files for download, transfers them to local storage, and can extract archives after they arrive.

- Live dashboard for download speed, progress, ETA, queue state, and recent activity
- Automatic queueing with glob-style patterns
- lftp transfers plus an optional native SFTP engine
- Automatic recovery from dropped connections, restarts, and failed transfers
- Archive extraction for ZIP, 7z, RAR, and tar formats
- SQLite-backed settings and download history
- Docker, Unraid, Debian/Ubuntu, and systemd packaging

## Screenshots

<p align="center">
  <img src="docs/images/dashboard.png" alt="SeedSync Revamped dashboard" width="100%">
</p>

<p align="center">
  <img src="docs/images/settings.png" alt="SeedSync Revamped settings" width="100%">
</p>

## Quick start with Docker

```sh
docker run -d --name seedsync --restart unless-stopped \
  -p 8800:8800 \
  -e PUID=1000 -e PGID=1000 \
  -v /path/to/config:/config \
  -v /path/to/downloads:/downloads \
  ghcr.io/sledgemasterrrr/seedsync-revamped:latest
```

Open `http://<server>:8800`, then add your seedbox address, username, SSH key or password, remote folder, and download folder under **Settings**.

Unraid users can use the included container template at [`packaging/unraid/seedsync-revamped.xml`](packaging/unraid/seedsync-revamped.xml). Debian and Ubuntu package details, Docker mounts, PUID/PGID behavior, and key login are covered in [`docs/install.md`](docs/install.md).

## Moving from SeedSync 0.8.6

SeedSync can import the legacy settings and state on first start. Mount or point the Rust app at the existing `/config` folder (Docker) or `~/.seedsync` directory (Debian package). It reads:

- `settings.cfg`
- `controller.persist`
- `autoqueue.persist`

Importing preserves settings, downloaded and extracted file history, and auto-queue patterns. The legacy files are read-only and are not modified.

## Benchmarking downloads

Compare lftp with the native SFTP engine using a real file from your seedbox:

```sh
docker exec -u seedsync seedsync seedsync benchmark "Some.Big.File.mkv" --runs 3 --dir /downloads/.bench
```

Both copies are checked byte for byte and removed after the test.

## Rust architecture

```text
app/          seedsync binary
crates/       core, store, remote, transfer, extract, supervisor, web
ui/           Svelte 5 + TypeScript web UI
tests/e2e/    end-to-end and fault-injection tests
packaging/    Docker, Unraid, Debian, systemd
docs/         installation and developer documentation
legacy/       frozen SeedSync v0.8.6 implementation
```

See the [rewrite plan](docs/rewrite-plan.md) for the implementation roadmap and [developer guide](docs/developing.md) to build and test the workspace.

## License

Apache 2.0 — see [`LICENSE.txt`](LICENSE.txt). Based on [SeedSync](https://github.com/ipsingh06/seedsync) by Inderpreet Singh.
