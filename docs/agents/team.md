# The team: who does what, and on which model

Checked 2026-12-29. Models change quickly: check the vendors' pages again before
relying on a name or price here.

## Roles

| Role | Runs on | Does | Never does |
| --- | --- | --- | --- |
| **Coordinator** (1 thread) | Claude Opus 5.6, medium effort | Plans, writes task briefs, decides, merges, keeps the notes, talks to the owner | Write product code, verify fixes |
| **Builder** (Claude) | Claude Opus 5.6, high effort | Transfer, extraction, delete, database and supervisor code; root causes | Verify or merge its own work |
| Builder's helpers | Claude Sonnet 5.6, medium | UI, docs, tests to a written spec, research with sources | Decide file-safety questions |
| **Verifier** (Codex) | GPT-6.3 Astra, high effort | Independent check of every fix: attacks it, reproduces, gives a verdict | Fix what it verifies |
| Verifier's helpers | GPT-6 Luna, high effort | Find code, run listed test commands, sort long logs | Give verdicts, state facts without a file, line or log excerpt |

If Codex ever writes the code, the roles swap: Claude's `reviewer` agent (Opus)
checks it. **The vendor that wrote a change never gives its verdict.**

## Why these models

Scores are from Artificial Analysis (independent) unless noted.

| | Opus 5.6 | Sonnet 5.6 | GPT-6.3 Astra | GPT-6 Luna |
| --- | --- | --- | --- | --- |
| Terminal-Bench 4.1 (agentic coding) | **73.2%** | 62.6% | 66.2% | not comparable (13% on 4.0) |
| FrontierCode 2.0 | **50.9%** | 48.9% | 48.4% | - |
| AutomationBench (multi-step workflows) | **91.8%** | 83.4% | 82.4% | 53% |
| Terminal-Bench-Science | 77.6% | 70.5% | **82.9%** | - |
| Price per million tokens, in / out | $4 / $20 | $2 / $10 | $8 / $40 | **$0.10 / $0.50** |

- **Opus coordinates and builds the risky parts.** It leads the coding and
  workflow tests. At medium effort it also leads Sonnet by more (58.9 to 49.1 on
  the Intelligence Index) than at maximum effort (64.8 to 59.1), so a cheap
  coordinator should be Opus at medium, not Sonnet.
- **Sonnet takes work with a clear spec.** On FrontierCode it is only 2 points
  behind Opus for half the token price. It falls further behind on long terminal
  work, so root causes and file safety stay with Opus.
- **Astra verifies.** The main reason is independence: a model from another
  vendor is less likely to share the builder's blind spot (our reasoning, not a
  measured result). In CodeRabbit's code review test it caught 68.8% of known
  issues, against 62.5 to 63.8% for Opus 5.5 (they have no 5.6 result, and the
  sets weren't identical). It also needs far fewer tokens per task than Opus.
- **What that means for QA:** Astra still missed about 3 in 10 known issues, and
  only 31.5% of its comments were right. So one clean review is not proof, and a
  finding needs a reproduction before it blocks a merge. Tests stay the gate.
- **Luna does the bulk work and nothing else.** It costs about 1/80 of Astra. It
  also made things up in 77% of the cases where it didn't know the answer
  (AA-Omniscience), so it never researches facts alone or judges a fix.

Sources: [Claude models](https://platform.claude.com/docs/en/models/overview),
[Codex models](https://learn.chatgpt.com/docs/models),
[OpenAI prices](https://developers.openai.com/api/docs/pricing),
[independent scores](https://llmleaderboard.com/guides/claude-5-6-vs-gpt-6-3-astra),
[scores by effort](https://testingmodels.com/blog/claude-5-6-benchmarks-explained),
[code review test](https://www.coderabbit.ai/blog/gpt-6-3-astra-code-review),
[Luna](https://www.datacamp.com/blog/gpt-6-sol-and-luna),
[Luna, independent](https://go.tabbit.ai/model/gpt-6-luna/reviews/artificial-analysis-independent-benchmark-cost-and-coding-evaluation).

## Spending less without losing quality

1. Pick the cheapest model that can do the job, by the table above. Raise the
   effort before you change to a dearer model.
2. Don't pay a strong model to read. Luna or Sonnet finds the lines, then Opus
   or Astra reads those lines itself.
3. Give a brief with the goal, commit, files, limits and what "done" looks like.
   Vague briefs cost more than strong models.
4. One verifier pass per commit. After a Hold, the recheck covers the change and
   whatever it touches, not the whole pull request again.
5. **Two Holds in the same area means stop patching.** The coordinator asks for
   a simpler design first. Pull request 14 went through seven Holds; the ones
   that ended a whole class of bugs were the redesigns.
6. Run only the tests that a change can break while working. Run the full set
   once, before the verdict.

## In T3 Code

- Start the coordinator as a Claude thread. It hands out work with T3's
  `delegate_task`, choosing the provider and model, and asks for a new worktree.
- The delegated thread has its own composer, so the owner can talk to it.
- Delegated threads can't watch pull requests. The coordinator watches them.
- A delegated thread never gets more permission than its parent. Use **Auto**
  for all three. T3's own default is Full access. Below Full access, a worktree
  an agent creates skips the setup script, so its first step is
  `scripts/agent-setup.sh`.
- Trust the project in Codex. Until then it skips the `.codex` folder.
