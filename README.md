<p align="center">
  <img src="docs/images/logo.svg" alt="SeedSync Revamped" width="620">
</p>

<p align="center">
  <strong>Syncs your seedbox to your server, fast, over SSH. Rebuilt in Rust.</strong>
</p>

<p align="center">
  <a href="https://github.com/sledgemasterrrr/seedsync/releases/latest"><img alt="Release" src="https://img.shields.io/github/v/release/sledgemasterrrr/seedsync?label=release"></a>
  <a href="https://github.com/sledgemasterrrr/seedsync/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/sledgemasterrrr/seedsync/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/Rust-1.89+-orange?logo=rust&logoColor=white"></a>
  <a href="LICENSE.txt"><img alt="License" src="https://img.shields.io/badge/license-Apache_2.0-blue"></a>
</p>

SeedSync Revamped watches a folder on your seedbox (or any Linux server you
can SSH into), downloads what shows up to your own machine, and can unpack
archives when they arrive. It is [SeedSync](https://github.com/ipsingh06/seedsync)
v0.8.6 rewritten in Rust: the same job and the same settings, with a new web
UI, faster downloads, and a backend that fixes what it can and tells you
plainly what it can't.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/dashboard-dark.png">
  <img src="docs/images/dashboard.png" alt="The Files page: two downloads in progress with speed and time left, one queued, finished and extracted files, and a file removed locally that auto-queue won't download again">
</picture>

## What it does

- **Downloads over SSH only.** Every scan and transfer is SFTP, so files and
  your password are encrypted on the way. The seedbox's host key is pinned on
  first connect and a changed key stops everything until you accept it.
- **Fast transfers.** lftp with several connections per file, as before, or
  SeedSync's own segmented SFTP downloader. Both resume partial downloads,
  even each other's. `seedsync benchmark` tells you which is faster on your
  seedbox.
- **Password-protected web page.** One password, made up on first start
  or set by you, with lock-out after repeated wrong guesses.
- **Auto-queue** with the same patterns as v0.8.6 (`show.s01` or
  `*.1080p.*`), or everything new.
- **Never downloads twice.** Files you already got and then moved or deleted
  stay skipped, with a Download again button and a per-folder switch.
- **Never freezes silently.** The status bar always says what is happening.
  Dropped connections, stuck downloads and a full disk are retried or
  restarted on their own, and anything that needs you comes with numbered
  steps and a button that fixes it.
- **Unpacks archives** (ZIP, 7z, RAR, tar) after download, and deletes on
  the seedbox, locally or both.
- **Light and dark mode**, and a layout that works on a phone.

<p align="center">
  <img src="docs/images/problem.png" alt="A problem card: can't reach the seedbox, with how-to-fix steps and Try again now, Reconnect and Open settings buttons, while each download shows when it will retry" width="100%">
</p>

## Install

### Unraid

1. Open a terminal on the server (the `>_` icon) and fetch the template:

   ```sh
   wget -O /boot/config/plugins/dockerMan/templates-user/my-seedsync-revamped.xml \
     https://raw.githubusercontent.com/sledgemasterrrr/seedsync/master/packaging/unraid/seedsync-revamped.xml
   ```

2. In the **Docker** tab choose **Add Container**, then pick
   **SeedSync-Revamped** from the **Template** list.
3. Check **Appdata** (`/config`) and **Downloads** (`/downloads`),
   optionally choose a **Web UI password**, then **Apply**.
4. Open the web UI from the container's menu and log in with the password
   printed in the container's **Logs** (or set **Web UI password** in step
   3). Then fill in **Settings**.

### Docker

```sh
docker run -d --name seedsync --restart unless-stopped \
  -p 8800:8800 \
  -e PUID=1000 -e PGID=1000 \
  -v /path/to/config:/config \
  -v /path/to/downloads:/downloads \
  ghcr.io/sledgemasterrrr/seedsync-revamped:latest
```

Then open `http://<server>:8800`, log in with the password from
`docker logs seedsync` (or add `-e SEEDSYNC_WEB_PASSWORD=...`), and fill in
**Settings**: the seedbox
address, user name, password or SSH key, and the seedbox folder to watch.
The image runs on amd64 and arm64.

### Ubuntu 26.04 / Debian testing

Download the `.deb` for your CPU from the
[latest release](https://github.com/sledgemasterrrr/seedsync/releases/latest)
and install it:

```sh
sudo apt install ./seedsync_*_amd64.deb
```

It asks which user to run as and starts the `seedsync` service. Older
releases of Ubuntu and Debian ship an lftp with SFTP bugs, so use Docker
there.

[docs/install.md](docs/install.md) has the details: every Docker option, SSH
key login, logging in, reverse proxies, and the service on Debian.

## Coming from SeedSync 0.8.6

Point SeedSync Revamped at your old config folder (the old container's
`/config`, or `~/.seedsync`). On first start it reads `settings.cfg`,
`controller.persist` and `autoqueue.persist`, so your settings, your
patterns and the list of files already downloaded come along and nothing is
fetched a second time. The old files are only read, never changed. The web
UI stays on port 8800.

## Which download engine?

lftp is the default. To see whether the built-in downloader is faster on
your connection, time both on a real file from your seedbox (each copy is
checked byte for byte, then deleted):

```sh
docker exec -u seedsync seedsync seedsync benchmark "Some.Big.File.mkv" --runs 3 --dir /downloads/.bench
```

Then pick the faster one under **Settings, Downloads**.

## Built to keep running

Every change runs through integration tests against a real SSH server with
faults injected on purpose (dropped connections, killed transfers, a full
disk, restarts mid-download), property tests and fuzzing of everything it
reads from the seedbox, and a soak test that runs the release build for
hours through outages and crash drills and fails on any leak, stall or wrong
byte. See [docs/developing.md](docs/developing.md) to build and test it
yourself.

<p align="center">
  <img src="docs/images/settings.png" alt="The Settings page: seedbox connection with password or SSH key login and a Test connection button" width="100%">
</p>

## Project layout

```text
app/          the seedsync binary
crates/       core, store, remote, transfer, extract, supervisor, web
ui/           Svelte 5 + TypeScript web UI, built into the binary
fuzz/         fuzz targets for every parser
tests/        end-to-end server script and the soak test
packaging/    Docker, Unraid, Debian, systemd
docs/         install and developer guides
legacy/       the original SeedSync v0.8.6, for reference
```

[CHANGELOG.md](CHANGELOG.md) lists what changed in each release.

## License

Apache 2.0, see [LICENSE.txt](LICENSE.txt). Based on
[SeedSync](https://github.com/ipsingh06/seedsync) by Inderpreet Singh. Logo
credits are in [docs/images/CREDITS.md](docs/images/CREDITS.md).
