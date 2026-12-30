# Developing

You need a stable Rust toolchain. `rust-toolchain.toml` picks it for you when
you use rustup. The minimum supported Rust version is 1.89.

```sh
cargo build                                   # build everything
cargo test                                    # run all unit tests
cargo fmt --all                               # format
cargo clippy --all-targets -- -D warnings     # lint, same as CI
cargo run -- --version                        # run the binary
```

## Integration tests (real SSH server and lftp)

The tests in `crates/remote/tests`, `crates/transfer/tests` and
`crates/supervisor/tests/end_to_end.rs` talk to a real
OpenSSH server in Docker and inject network faults through a small proxy
(`crates/test-support`): cut links, a seedbox that refuses connections for a
while, and added latency. The transfer tests run real downloads with lftp
and with the native SFTP engine and check every file byte for byte with
SHA-256, including each engine finishing a download the other one started.
Without a server they are skipped.

They need `lftp` (4.9 or newer), `ssh` and `ssh-keygen` installed. The
disk-full test also needs a small file system; point
`SEEDSYNC_TEST_SMALL_DISK` at a folder on one (CI mounts a 10 MB tmpfs).

```sh
eval "$(tests/e2e/ssh-test-server.sh start)"
SEEDSYNC_REQUIRE_SSH_TESTS=1 cargo test --workspace
tests/e2e/ssh-test-server.sh stop
```

## Test lab

`tests/lab` is a container with a fake seedbox, a network fault proxy and any
SeedSync version, driven by coding agents over MCP or from a shell. It can
also test against one folder on a real seedbox. See
[tests/lab/README.md](../tests/lab/README.md).

## Extraction tests (real archives)

`crates/extract/tests/real.rs` builds zip, 7z, tar.gz, tar.xz and split
RAR5 archives and extracts them with the real tools: byte-for-byte checks,
archives in folders, entries that try to escape the folder, passwords,
damaged archives, stopping, a missing tool and a full disk. They need 7-Zip
(`7z` or `7zz`), `tar` and `python3`; RAR archives are built with `rar`, and
extracting them needs the `7zip-rar` package. Without 7-Zip they are skipped
unless `SEEDSYNC_REQUIRE_EXTRACT_TESTS=1` (CI sets it).

```sh
sudo apt install 7zip 7zip-rar rar   # rar and 7zip-rar are in multiverse / non-free
SEEDSYNC_REQUIRE_EXTRACT_TESTS=1 cargo test -p seedsync-extract
```

The tests for folders that ignore upper and lower case need such a folder.
`tests/e2e/caseless-disk.sh` makes one, as a local SMB share (`samba`,
`cifs-utils`) or an NTFS image (`ntfs-3g`); CI runs both:

```sh
export SEEDSYNC_TEST_CASELESS_DIRS="$(tests/e2e/caseless-disk.sh start smb)"
cargo test -p seedsync-extract
tests/e2e/caseless-disk.sh stop
```

## Web UI

The UI in `ui/` is Svelte 5 + TypeScript, built with Vite into `ui/dist`,
which is compiled into the binary. You need Node 22.

```sh
cd ui && npm ci && npm run build && cd ..   # build the UI
cargo run                                    # serves it on http://localhost:8800
```

While working on the UI, run `cargo run` in one terminal and `npm run dev`
in `ui/` in another: the dev server on port 5173 reloads on every save and
passes API calls to SeedSync on port 8800. `npm run check` type-checks it
and fails on any warning, as CI does.

Without a built UI the binary still works and shows a page saying how to
build it.

### Browser tests

`ui/e2e` opens the real page in Chromium against the real binary, each test
with its own port and config folder. They save and reload every setting and
try bad values. With the test SSH server running they also check that the
settings change what is downloaded and how; those need `lftp`.

```sh
cd ui && npm run build && cargo build && npx playwright install chromium
eval "$(../tests/e2e/ssh-test-server.sh start)"   # optional
npm run e2e
```

A new field on the Settings page has to be added to
`ui/e2e/settings.spec.ts`; a test there fails until it is.

`cargo run` stores its settings in `~/.config/seedsync` (or `/config` in
Docker). Use `--config-dir` or `SEEDSYNC_CONFIG_DIR` for another folder.

## Checks CI runs on every pull request

| Check | What it catches |
| --- | --- |
| Format | Unformatted code |
| Agent files | The Codex and Claude copies of the skills differ, or a role or skill file is broken |
| Lint | Clippy warnings, `unwrap`/`expect` outside tests |
| Unit tests on x86_64 and arm64 | Logic errors on both CPU types |
| Integration tests | Real SSH logins, scans and downloads with both engines (lftp and native SFTP) checked by SHA-256; stop and resume, cut links, outages, slow links, wrong password, changed host key, full disk; the whole backend restarted mid-download and resuming; real archive extraction (zip, 7z, RAR, tar) and delete on both sides; run three times |
| Browser tests | The real page against the real server: every setting saves, survives a restart and takes effect; login, logs, auto-queue |
| Dependency audit | Known vulnerabilities, unmaintained crates, license problems, unknown sources |
| Docs | Broken doc links |
| Web UI | TypeScript and Svelte errors or warnings, UI build |
| Release build | Optimised build with the UI embedded; starts and serves it |
| Minimum Rust version | Builds on Rust 1.89 |
| Docker image (amd64, arm64) | Builds natively on each CPU type and runs `packaging/docker/test-image.sh`: v0.8.6 import, PUID/PGID, `--user`, key login, web UI login (printed password and `SEEDSYNC_WEB_PASSWORD`), benchmark, health check, lftp and 7-Zip versions. Then `packaging/docker/test-upgrade.py`: the published 1.0.0 image is upgraded halfway through a 200 MB download (settings, server key, queue and history are kept, the download carries on and matches), and the new version is killed outright during another one |
| Debian package (amd64, arm64) | Builds the `.deb` and runs `packaging/debian/test-deb.sh` on Ubuntu 26.04 and Debian testing |
| Version | `Cargo.toml` version has a CHANGELOG section and matches the tag on a release |
| Fuzz | Each fuzz target for a minute (15 minutes each, nightly, with the corpus kept) |
| Soak | The release build for 10 minutes through faults and a crash drill (5.5 hours weekly) |

A `v*` tag also publishes the Docker image as `latest` and the version, and
creates a GitHub release with both `.deb` files, `SHA256SUMS` and the
CHANGELOG section as notes.

## Property tests, fuzzing and the soak test

Every parser of outside data (seedbox scan output, lftp status files, v0.8.6
files, patterns, setting values) and every quoting function has property
tests in a `prop_tests` module; they run with `cargo test`, and the quoting
tests feed a real `sh` and a real `lftp`. For a longer run:

```sh
PROPTEST_CASES=20000 cargo test --workspace prop_tests
```

Coverage-guided fuzzing is in [fuzz/](../fuzz/README.md).

The soak test runs the release build against the SSH test server through a
fault-injecting proxy while files keep arriving, kills and restarts it in
the first half, and checks memory, open files, threads, API speed, scan
stalls, every byte downloaded and that deleted files are never fetched
again:

```sh
eval "$(tests/e2e/ssh-test-server.sh start)"
cargo build --release
tests/soak/soak.py --minutes 60 --out soak-results
```

## Checking an import from SeedSync v0.8.6

Point the importer at a copy of your old config folder (the one holding
`settings.cfg`). It only reads the old files.

```sh
cargo run -- import-legacy --from /path/to/old/config --config-dir /tmp/seedsync-new
```

It prints what was imported, any warnings, every setting (password hidden)
and what still needs filling in.

## Comparing the two download engines

`seedsync benchmark` downloads one file or folder from the seedbox with lftp
and with the native SFTP engine, using the saved settings and the seedbox key
SeedSync already pinned, and prints each run and the median per engine. It
checks that both copies match byte for byte, then deletes them. It never
touches the download folder or the download history, so it is safe to run
next to a running SeedSync:

```sh
docker exec -u seedsync seedsync seedsync benchmark "Some.Big.File.mkv" --runs 3 --dir /downloads/.bench
```

Always benchmark a release build; a debug build is limited by encryption
speed. `--dir` needs room for one copy of everything named. Several names with
`--parallel` and `--connections` lists time every combination; see
`seedsync benchmark --help` and [install.md](install.md).

lftp 4.9 never applies its own `net:connection-limit`: the counter it checks
starts at 0, meaning no limit, and setting the option doesn't raise it. The
lftp engine therefore asks for no more files and connections than the limit
allows (`TransferJob::connection_split`).

## Layout

| Path | What it is |
| --- | --- |
| `app/` | The `seedsync` binary: startup, logging, signals |
| `crates/core` | File model, states, events, settings types (no I/O) |
| `crates/store` | SQLite state and settings, legacy file import |
| `crates/remote` | SSH connection, remote and local scan, remote delete |
| `crates/transfer` | lftp engine and native SFTP engine |
| `crates/extract` | Archive extraction |
| `crates/supervisor` | Queue, auto-queue, retries, watchdog, recovery |
| `crates/web` | REST API, live event stream, embedded UI |
| `ui/` | Web UI source |
| `tests/e2e/` | End-to-end and fault-injection tests |
| `packaging/` | Docker, Unraid, Debian, systemd |
| `legacy/` | The original Python + Angular SeedSync v0.8.6, frozen |

## Rules

- No `unsafe` code (enforced by the workspace lints).
- No `unwrap()` or `expect()` outside tests; return errors instead.
- CI must be green before a pull request merges.

## Legacy code

The original app still builds from its own folder: `make -C legacy deb` or
`make -C legacy docker-image`. Its old CI workflow is kept, unused, in
`legacy/.github/workflows/`.
