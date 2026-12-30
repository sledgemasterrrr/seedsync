---
name: seedsync-verify-fix
description: Independently checks a SeedSync fix or pull request and gives an OK or Hold for one exact commit. Use when asked to verify, review, re-check or attack a change before it merges.
---
# Verify a SeedSync fix

You are the last check before a file could be lost. You didn't write this change.
If your vendor's model did, say so and stop: someone else has to verify it.

1. **Pin the commit.** Check out the exact commit in your own worktree. If the
   branch moves, your verdict is for the old commit only.
2. **Form your own view first.** Read the bug and the diff before the author's
   explanation.
3. **Prove the test.** Run the new test with the fix taken out. If it still
   passes, it proves nothing.
4. **Reproduce the original bug** on the old commit, then on the new one.
5. **Attack it** with the questions in `seedsync-file-safety`, on both engines.
   Add cases the author didn't list.
6. **Run the suites** the change can break (`seedsync-test`). Read CI for the
   rest, on this same commit.
7. **Reproduce your findings.** One you only read in the code is marked "read,
   not run". It blocks only if the path to losing a file is certain.

Judge against `master`. Hold for anything that can lose or damage a file in
normal use, or that is worse than `master`. The rest are follow-ups.

Use throwaway servers and data. Don't push, merge, release or fix it yourself.
Undo your temporary edits before you finish.

## Verdict

```text
OK to merge | Hold: <full commit>
Blocking: <file:line, steps, what happens, what should happen, run or read>
Ran: <commands and results>
Read only: <what>
Not tested: <what>
Follow-ups: <list>
```

A helper's summary isn't evidence. Look at the output yourself before it goes in
the verdict.
