# Handoff

State on 2026-12-29 (US Eastern). **Check GitHub first, this page goes stale.**
Update it whenever an item below is finished.

## Where things are

- `v1.1.0` is released, from `b05decb`. Database schema 2. `master` also has
  the test lab and a test fix since then, no product changes.
- Two product pull requests are open. Both are green and wait for the independent check.
- The test lab is in `master` (`tests/lab/README.md`). The owner chose the fake
  seedbox only for their server, to prove that files arrive complete and
  undamaged, not to measure speed. It wasn't installed there yet.
- Every other branch is fully merged. No unpushed work is known.

| PR | Branch | Head | What it does |
| --- | --- | --- | --- |
| [14](https://github.com/sledgemasterrrr/seedsync/pull/14) | `claude/project-thread-t9noq4` | `67a7436` | Every download is checked by SHA-256 and swapped in safely. Schema 3 |
| [17](https://github.com/sledgemasterrrr/seedsync/pull/17) | `claude/project-thread-fp0emx` | `d520625` | Native engine writes to disk while downloading. Contains all of PR 14 |

**Known bug in 1.1.0:** with lftp, a file replaced on the seedbox while it
downloads can end up a mix of both versions and still show as downloaded (lab
scenario `changed_on_seedbox`). PR 14 at `67a7436` passes that and the other ten
scenarios with both engines, on the fake seedbox. The lab's author ran this. It
supports PR 14 but doesn't replace the check below.

## Next, in order

1. **Verify PR 14 at `67a7436`** with the `seedsync-verify-fix` skill. It answers
   the seventh Hold (on `35ecc67`), and nobody has checked that answer. Attack these:
   - Temporary names on, start, Stop, Delete local, on both engines: no error,
     nothing left hidden in `.seedsync-fetch`, neighbours untouched. Can this
     remove a proven older `x.lftp` the user still needs?
   - A file edited while an older version's download is copied aside: the edit
     must survive. Can the retry go on forever without telling the user?
   - A file that arrives while an unchecked copy is hashed: it must survive, also
     after an interrupted swap is resumed.
2. Fix the PR 14 description. It still says a mismatch deletes the copy, which
   stopped being true in the rework. The changelog is right.
3. Merge PR 14 when it passes the gate. From then on 1.0.0 and 1.1.0 refuse the
   upgraded database, so the changelog and `docs/install.md` must say how to go
   back (copy the config folder first; a `seedsync.db.v2-backup` is also made).
4. **Verify and merge PR 17.** Bring in `master` first. It has never been checked
   on top of PR 14's final version. Earlier findings: a failed disk write must
   end the download with an error, never as success.
5. Speed test with several files on the real seedbox. The owner runs it on 1.1.0
   or newer. It decides the recommended connection settings.
6. Rerun the native engine there with PR 17. Only a result at least as good as
   lftp's makes native the default. Until then lftp stays the default.
7. Prepare the next release. The owner publishes it.

## Known gaps, not started

- Seedbox delete: a short window between the second listing and the delete.
- Upgrade backup: writes made after the snapshot are only in the upgraded file.
- `crates/extract/src/moves.rs`: `old/` is synced before the originals move into
  it, but not after.
- lftp status files: a damaged one is still trusted, lftp rewrites it in place,
  and a file under 128 KiB in a folder with a leftover status file isn't handled.
- Links inside seedbox folders are listed but not downloaded.
- Some fixes lack a test shown to fail with that fix switched off.
- Never tested: a real Unraid user share (does a rename stay a rename, what the
  mover does to inodes and dates), a real power cut, a fetch folder on another disk.
- Names with accents stored in two Unicode forms count as two names.
- Behind a reverse proxy everyone shares one login lockout counter.
- `docs/README.md` and `docs/rewrite-plan.md` describe the finished rewrite and
  are due a tidy.

## Traps that cost time

- `pget -c` without a status file trusts the whole file length, so an early stop
  left blank ranges in a file that looked complete. `pget -n 1` and
  `mirror --use-pget-n=1` ignore the status file.
- lftp never applies `net:connection-limit`. SeedSync splits connections itself.
- lftp hangs silently on a full disk. After a kill its process can linger for up
  to a quarter of a second.
- PR 14 and 17 can fail `far_away_seedbox_is_still_fast` in CI: Rust 1.101 made
  debug builds slower and the old test wants a fixed speed. The fixed test is in
  `master`, so merge that in first.
- lftp must be 4.9.3 or newer in what we ship, hence Ubuntu 26.04 in the image.
- Linux reports a lost write once per open file. Remember every flush error.
- The Linux SMB client remembers for about a second that a name didn't exist.
- Number boxes in Svelte send numbers. The settings API wants text.
- `ui/e2e/settings.spec.ts` must list every settings field, and
  `seedbox.spec.ts` checks the exact lftp command.
- Undo code kept losing files. Swaps only move forward, from a saved list.

## Where the details are

- `docs/developing.md`: building, every test suite, what each CI check does.
- `docs/install.md`: install, upgrade, going back, benchmark.
- `CHANGELOG.md`: what users were told. Module headers in `crates/transfer` and
  `crates/supervisor` explain the designs.
- The owner's private notes hold the decisions with their reasons, the server
  setup, the speed results and the old review reports.
