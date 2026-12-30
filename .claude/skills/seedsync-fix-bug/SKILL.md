---
name: seedsync-fix-bug
description: Fixes a SeedSync bug from report to pull request. Use for any bug report, failing test, wrong file, stuck download, UI error, or a Hold from the verifier.
---
# Fix a SeedSync bug

1. **Reproduce it** on `master` with a throwaway server. If you can't, say so
   and gather more evidence. Don't fix a guess.
2. **Find the cause**, not the symptom. Name the file and line, and say why the
   existing tests missed it.
3. **Write a test that fails** because of the bug. Keep the failing output.
4. **Fix it** with the smallest change that removes the cause. For code that
   writes, moves or deletes user files, read `seedsync-file-safety` first.
5. **Look for its siblings**: the other engine, folders as well as single files,
   temporary names on and off, stop, restart, hard kill, an upgrade.
6. **Run the tests** with `seedsync-test`. Show the new test failing without the
   fix and passing with it.
7. **Update** `CHANGELOG.md` under Unreleased in words a user understands, and
   the docs if behaviour changed.
8. **Open a pull request**: the bug, the cause, the fix, how it was tested, and
   what wasn't. No private names, addresses or paths.
9. **Report the exact commit** to the coordinator, who sends it to the verifier.

## After a Hold

Reproduce each finding before changing anything. If one is wrong, say why with
evidence. If findings keep landing in the same place, propose a simpler design
to the coordinator.
