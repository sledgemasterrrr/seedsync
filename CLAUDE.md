@AGENTS.md

## Claude Code

- Claude holds two roles here, in separate threads: coordinator and builder.
  Codex is the verifier. See `docs/agents/team.md`.
- Subagents in `.claude/agents`: `researcher` and `implementer` run on Sonnet,
  `reviewer` runs on Opus and is only for code that Codex wrote.
- Hand out searching, reading long logs and well-specified edits. Keep decisions
  about file safety in the main thread.
- A subagent's summary is a claim. Check the file or the test output before you
  build on it or pass it on.
