# End-to-end tests

Full runs of the `seedsync` binary against a test SSH server in Docker, with
faults injected on purpose: dropped connections, a killed lftp, a full disk,
deleted remote files and restarts mid-download. Added from plan section 3 on.

Unit tests live next to the code in each crate (`cargo test`).

## SSH test server

`ssh-test-server.sh start` runs `linuxserver/openssh-server` in Docker and
prints the variables the tests read. See `docs/developing.md`.
