<p align="center"><img src="docs/images/logo.svg" alt="SeedSync Revamped" width="560"></p>

# SeedSync Revamped

SeedSync Revamped is SeedSync rewritten in Rust. It syncs files from a remote Linux server, like your seedbox, to your
local machine. It scans the remote side, queues new files (automatically if you
like), downloads them fast and can extract archives when they land.

> **Status: Rust rewrite in progress.** This repository is being rebuilt in
> Rust as a single binary with a new web UI, faster transfers and automatic
> recovery from errors. Until the rewrite reaches feature parity, the working
> app is the original SeedSync v0.8.6 in [`legacy/`](legacy/README.md).

## Goals of the rewrite

- Every feature of SeedSync v0.8.6, so you can switch without losing anything.
- Transfers that recover on their own from dropped connections, crashes,
  seedbox reboots, full disks and restarts.
- Faster transfers, with lftp by default and an optional native SFTP engine.
- A modern web UI with live progress, speed, ETA and readable errors.
- One small binary and Docker image, including an Unraid template.

See [docs/rewrite-plan.md](docs/rewrite-plan.md) for the plan and
[docs/developing.md](docs/developing.md) to build it.

## Layout

```
app/          the seedsync binary
crates/       core, store, remote, transfer, extract, supervisor, web
ui/           new web UI
tests/e2e/    end-to-end and fault-injection tests
packaging/    Docker, Unraid, Debian, systemd
docs/         plan and developer docs
legacy/       original Python + Angular SeedSync v0.8.6 (frozen)
```

## License

Apache 2.0, see [LICENSE.txt](LICENSE.txt). Based on
[SeedSync](https://github.com/ipsingh06/seedsync) by Inderpreet Singh.
