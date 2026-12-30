# SeedSync Revamped: instructions for every agent

SeedSync Revamped copies files from a seedbox to a home server over SSH. It is
a Rust rewrite of SeedSync 0.8.6: same job, faster, better looking, and able to
sort out its own errors. The owner's bar is "bulletproof": **a wrong, lost or
overwritten file is the worst thing this program can do.** Speed comes second.

Codex reads this file directly. Claude Code reads it through `CLAUDE.md`.

## Start here

1. Read [docs/agents/handoff.md](docs/agents/handoff.md): what is open, in what
   order, and the traps already found.
2. Check the live state before trusting any note: `git fetch`, open pull
   requests, the checks on their newest commit.
3. If an Obsidian (vault) tool is connected, read the project's overview note.
   That vault is the source of truth for decisions. The coordinator's first
   message says where it is. Never copy private details from it into this repo.
4. Know your role: [docs/agents/team.md](docs/agents/team.md). Coordinator,
   builder and verifier are separate threads, and nobody verifies their own work.

## Layout

One program (`app/`) made of crates. The supervisor owns the queue and all
state, workers scan, transfer and extract, a built-in web server shows the page.

| Path | What |
| --- | --- |
| `crates/core` | States, settings, patterns (no I/O) |
| `crates/store` | SQLite, migrations, import from 0.8.6 |
| `crates/remote` | SSH, remote and local scans |
| `crates/transfer` | lftp engine (default) and native SFTP engine |
| `crates/extract` | Unpacking, staged moves |
| `crates/supervisor` | Queue, retries, recovery, problems shown to the user |
| `crates/web`, `ui/` | API and Svelte 5 page, browser tests in `ui/e2e` |
| `packaging/`, `tests/` | Docker, Unraid, .deb; SSH server, disk and soak tests |
| `legacy/` | The old Python app. Frozen: never edit it |

## Commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked                 # SSH tests skip without a server
cd ui && npm ci && npm run check && npm run build && cd ..
eval "$(tests/e2e/ssh-test-server.sh start)"    # throwaway SSH server, needs Docker
SEEDSYNC_REQUIRE_SSH_TESTS=1 cargo test --workspace --locked
```

- Build `ui/` **before** `cargo build`: the page is compiled into the binary,
  also in debug builds, so the other order tests an old page.
- A test that "passed" may have been skipped. For transfer work, always set the
  `REQUIRE` variables. Details: the `seedsync-test` skill and `docs/developing.md`.
- Don't share `CARGO_TARGET_DIR` between worktrees. Stale binaries ran that way.

## Rules

**Files**
- Never write to, claim, replace or delete a file in the download folder that
  SeedSync can't prove is its own. When unsure, keep it and say so.
- Never delete on the seedbox without a fresh listing and a verified local copy.
- "Downloaded" means checked, not "the size looks right".
- Before touching transfer, extraction, swap or delete code, read the
  `seedsync-file-safety` skill.

**Code**
- No `unsafe`. No `unwrap()` or `expect()` outside tests.
- Every bug fix comes with a test that fails without the fix. Show both runs.
- Check a new best practice or library claim against two sources.
- The page must always say what is happening, in plain words, with fix steps.
- Show the owner screenshots, light and dark, before merging a new look.

**Real servers and secrets**
- Test only against throwaway local servers or the project's test lab. Never
  touch the owner's seedbox, server or running container unless the owner asked
  for that exact test.
- This repo is public. No addresses, logins, tokens, server paths, file names
  from the seedbox or private notes in code, commits, pull requests or logs.
- Transfers are SSH/SFTP only. No unencrypted fallback.

**Git**
- Branch from `master`, one topic per pull request, never push to `master`.
- No force pushes, no skipped tests to get green.
- Merging: only the coordinator, after the gate in the `seedsync-merge-release`
  skill. Releases and `v*` tags: only the owner.

## Skills

Kept in `.agents/skills` (Codex) and copied to `.claude/skills` (Claude Code).
Edit the first, then run `python3 scripts/agent-files.py sync`. CI checks they match.

| Skill | Use it for |
| --- | --- |
| `seedsync-coordinate` | Planning, handing out work, choosing models, keeping notes |
| `seedsync-fix-bug` | Reproducing and fixing a bug |
| `seedsync-file-safety` | Anything that writes, moves or deletes user files |
| `seedsync-test` | Which tests to run and how, including the test lab |
| `seedsync-verify-fix` | The independent check before a merge |
| `seedsync-merge-release` | Merge gate, changelog, release preparation |

## Reporting

Lead with the result and the exact commit. Say what you ran, what you only read
and what you didn't test. "CI was green" is not "I tested it".
