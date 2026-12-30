---
name: seedsync-merge-release
description: The gate for merging a SeedSync pull request and the steps to prepare a release. Use before any merge, when writing release notes, or when asked to ship a version.
---
# Merge and release SeedSync

## Merge gate (coordinator only)

All of these, for the **same** commit, which is the pull request's current head:

- [ ] Every GitHub check has finished and passed. The two publish jobs are
      skipped on pull requests, which is normal.
- [ ] The verifier wrote "OK to merge" for this exact commit, and the verifier's
      vendor didn't write the change. For docs or test-only changes, green
      checks and the coordinator's own read are enough.
- [ ] No open blocking finding or unanswered review comment.
- [ ] `CHANGELOG.md` and the docs match what the code does.
- [ ] The owner has seen screenshots if the look changed.
- [ ] The base is up to date. If `master` moved in the same files, merge it in
      and get a recheck of that merge.

Use a merge commit, as before. Never force, never merge around a red check.
A merge to `master` publishes the `edge` image, so watch that run finish.
Then update the notes and tell the thread whose branch comes next.

## Prepare a release

1. Pick the version: a schema or behaviour change is at least a minor version.
2. Update the version in `Cargo.toml`, `Cargo.lock`, `ui/package.json` and
   `ui/package-lock.json`, then search for the old number elsewhere.
3. Turn Unreleased in `CHANGELOG.md` into the version section. Say plainly what
   changes for the user, what isn't repaired, and how to go back.
4. Schema changed? Tell users to copy their config folder first, and test the
   upgrade from the last release (`packaging/docker/test-upgrade.py`).
5. Merge that pull request through the gate above.
6. **Stop. The owner publishes** on GitHub's release page. The tag must start
   with `v`, or nothing is built. Give them the tag and the notes.
7. Check afterwards: image tags for both CPU types, both `.deb` files, checksums.
