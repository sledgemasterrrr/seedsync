# Changelog

All notable changes to SeedSync Revamped. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2026-12-21

The first release of SeedSync Revamped: SeedSync v0.8.6 rewritten in Rust,
with the same job (sync a seedbox folder to a local folder over SSH) and the
same settings, plus a new web UI, faster downloads and automatic recovery.

### Added

- **New web UI** with light and dark mode, live status over a single event
  stream, and a phone-friendly layout.
- **Problems explain themselves.** Every problem shows plain words, numbered
  steps and fix buttons: Retry now, Reconnect, Restart download, Clear job,
  Accept the new host key, Re-check disk space and Open settings. The status
  bar always says what SeedSync is doing, so it never sits frozen.
- **Automatic recovery.** Failed scans and downloads retry with backoff, a
  download that makes no progress for 2 minutes is restarted, a full disk
  pauses downloads until there is room, and downloads resume from what is
  already on disk.
- **Re-download protection.** Files you already downloaded and then moved or
  deleted locally are not downloaded again by auto-queue. Each skip is
  logged, a "Previously downloaded" list has a Download again button, and the
  protection can be turned off per top-level folder.
- **Two download engines.** lftp (the default, as in v0.8.6, now driven
  without screen-scraping) and a built-in segmented SFTP downloader. Both
  read and write lftp's resume files, so either can continue the other's
  partial download. `seedsync benchmark <NAME>` times both on your seedbox.
- **Archive extraction and delete** on both sides, with plain-English errors.
- **Packages:** a multi-arch Docker image (amd64 and arm64) at
  `ghcr.io/sledgemasterrrr/seedsync-revamped`, an Unraid template, and a
  `.deb` for Ubuntu 26.04 and Debian testing with a systemd service.
- **Upgrade from v0.8.6:** `settings.cfg`, the download history and the
  auto-queue patterns are imported on first start (or with
  `seedsync import-legacy`). The old files are only read, never changed.
  The web UI keeps port 8800.
- `seedsync healthcheck`, used by the Docker image's health check.

### Security

- Everything goes over SSH (SFTP). There is no FTP mode. The client never
  offers the unencrypted `none` cipher or MAC.
- The seedbox's host key is pinned on the first scan. lftp's ssh is handed
  that exact key and refuses any other, and a changed key stops all
  transfers until you accept it in the UI after a warning.
- The password never appears on a command line, in a URL, in the web API's
  answers or in the logs. The database that stores it is readable only by
  its owner.
- The web UI refuses cross-site writes and requests for host names it was
  not opened by (DNS rebinding). IP addresses and local names such as
  `tower` or `tower.local` always work; other names, such as a reverse
  proxy's, go in Settings under Extra host names.

### Testing

- Integration tests against a real OpenSSH server with fault injection
  (dropped connections, latency, killed lftp, full disk, restarts).
- Property tests and coverage-guided fuzzing for every parser that reads
  outside data, run on every pull request and nightly.
- A soak test that runs the release build for hours through outages and
  crash drills and fails on any leak, stall, wrong byte or re-download.

[1.0.0]: https://github.com/sledgemasterrrr/seedsync/releases/tag/v1.0.0
