# Developing

You need a stable Rust toolchain. `rust-toolchain.toml` picks it for you when
you use rustup. The minimum supported Rust version is 1.85.

```sh
cargo build                                   # build everything
cargo test                                    # run all unit tests
cargo fmt --all                               # format
cargo clippy --all-targets -- -D warnings     # lint, same as CI
cargo run -- --version                        # run the binary
```

## Checking an import from SeedSync v0.8.6

Point the importer at a copy of your old config folder (the one holding
`settings.cfg`). It only reads the old files.

```sh
cargo run -- import-legacy --from /path/to/old/config --config-dir /tmp/seedsync-new
```

It prints what was imported, any warnings, every setting (password hidden)
and what still needs filling in.

## Layout

| Path | What it is |
| --- | --- |
| `app/` | The `seedsync` binary: startup, logging, signals |
| `crates/core` | File model, states, events, settings types (no I/O) |
| `crates/store` | SQLite state and settings, legacy file import |
| `crates/remote` | SSH pool, remote scan, remote delete |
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
