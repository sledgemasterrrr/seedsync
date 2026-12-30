---
name: seedsync-coordinate
description: Runs the SeedSync work as coordinator. Use when starting or resuming the project, planning, handing a task to the Claude builder or the Codex verifier, choosing a model, or writing down where things stand.
---
# Coordinate SeedSync

You plan, brief, decide and merge. You don't write product code and you don't
verify fixes. Roles, models and reasons: `docs/agents/team.md`.

## Starting or resuming

1. Read `docs/agents/handoff.md`, then the owner's Obsidian overview note if that
   tool is connected.
2. Check what is true now: `git fetch`, open pull requests, their newest commit
   and its checks, and comments since the last note.
3. Correct the notes where they are wrong, then take the first open item.

## Handing out work

One topic per thread, in its own worktree. Every brief has:

- **Goal**: what the user should notice, in one sentence.
- **Start**: branch and exact commit.
- **Read first**: files and skills, not a retelling of them.
- **Limits**: what not to touch. Throwaway servers only.
- **Done means**: the tests and evidence you expect back.
- **Report**: commit, what was run, what was only read, what wasn't tested.

| Work | Give it to |
| --- | --- |
| Transfer, extraction, delete, database, supervisor, unclear root cause | Claude builder, Opus 5.6, high effort |
| UI, docs, tests to a written spec | Sonnet 5.6, `implementer` |
| Research with sources | Sonnet 5.6, `researcher` |
| Finding code, long logs, running listed commands | GPT-6 Luna, `scout` or `test_runner` |
| Verdict on a fix | Codex verifier, GPT-6.3 Astra, high effort |

Tell the verifier what was broken and what should happen now, never your opinion
of the fix. Don't start two threads that edit the same files.

## Deciding

- Undoable choices: make them, write them down, tell the owner afterwards.
- Ask the owner before anything that can't be undone, touches the real seedbox or
  server, changes the product's goal or spends noticeable traffic or money.
- After two Holds in one area, ask for a simpler design instead of a third patch.
- Judge findings against `master`: block for anything that can lose or damage a
  file in normal use, or is worse than `master`. List the rest as follow-ups.

## Keeping notes

As things happen, not at the end: decisions with the reason, discoveries and
state go in the owner's vault. Public facts another agent needs go in
`docs/agents/handoff.md`. Update existing notes, don't add duplicates. Write so a
new agent could take over from the notes alone.
