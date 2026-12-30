---
name: seedsync-test
description: Chooses and runs SeedSync's tests, from quick checks to a real SSH server, browser, Docker, fuzz, soak and the test lab. Use before a commit, a pull request or a verdict, and when a test fails or seems flaky.
---
# Test SeedSync

Setup details for every suite are in `docs/developing.md`. A new checkout needs
`scripts/agent-setup.sh` first.

## Which tests

| Changed | Run |
| --- | --- |
| Anything | fmt, clippy, `cargo test --workspace --locked` |
| `crates/transfer`, `crates/remote` | SSH server: `cargo test -p seedsync-transfer -p seedsync-remote` |
| `crates/supervisor`, `crates/store` | SSH server: `cargo test -p seedsync-supervisor -p seedsync-store` |
| `crates/extract` | `SEEDSYNC_REQUIRE_EXTRACT_TESTS=1 cargo test -p seedsync-extract`, plus `tests/e2e/caseless-disk.sh` |
| `ui/`, `crates/web` | `npm run check`, then the browser tests |
| `packaging/` | `packaging/README.md` |
| Speed | Release build only, disk flushed before each run |

```sh
eval "$(tests/e2e/ssh-test-server.sh start)"
export SEEDSYNC_REQUIRE_SSH_TESTS=1        # a skipped test now fails
cargo test -p seedsync-transfer --test lftp_engine stopped   # one group
tests/e2e/ssh-test-server.sh stop
```

Browser tests: `cd ui && npm run build && cd .. && cargo build && cd ui && npm run e2e`.

## Reading results

- Check that the tests ran. Without the `REQUIRE` variables a missing server or
  tool means "skipped", which prints as ok.
- `links_that_lead_outside_are_left_out` fails where `tar` is wrapped by the
  sandbox. If it is the only failure, check it on `master` or in CI.
- Changed `ui/`? Rebuild it before cargo, or you test the old page.
- After a failure, rerun only what failed while you fix it. A test that passes
  on the second try is a bug in the code or the test. Find out which.
- Compare files by SHA-256, never by size.

## Test lab

The lab runs a whole SeedSync of any version against a fake seedbox, with
network faults. Setup, tools, test order and limits: `tests/lab/README.md`. If
that folder isn't on your branch yet, use the SSH server above.

- It runs on your own computer with Docker and needs no logins (target `local`).
  Agents reach it as MCP server `seedsync-lab`, a shell with
  `tests/lab/call.py`. The token is in `SEEDSYNC_LAB_TOKEN`, never in a file here.
- Start with `lab_status`, `install_build`, then `run_scenarios` with `["all"]`.
  For a branch, run the **Lab build** workflow on it first and install
  `build-<commit>`.
- Show that a scenario can fail: run it on a build that has the bug.
  `passed: null` means the test couldn't run, not that it passed.
- One agent holds the lab at a time. Finish with `wipe_lab` and `release_lab`.
- The `seedbox` target is the owner's real seedbox. Use it only if the owner set
  it up and asked for that test, with small files, after `local` passes.
- Never point any test at the owner's live SeedSync or download folder.
