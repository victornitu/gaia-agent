# 08 — Evaluation framework and CLI

## Concepts

- A **run** is a frozen list of questions plus the model and settings, stored as `data/runs/<run_id>/run.json`. Run ids look like `20261126T193000Z-a1b2c3`: sortable and validated before any file system use.
- A **task result** (`tasks/<task_id>.json`) is written atomically once the task finishes. It holds the answer, raw answer, final message, status, error, timings, tokens, estimated cost, call counts, attempts and the full trace.
- **Resume** re-runs every question with no result, or with a `Failed` result. `Answered`, `AnsweredAfterLimit` and `NoAnswer` results are kept; they are outcomes, not crashes. To re-try them, start a new run.
- **Completion is not accuracy.** The summary counts answered tasks; only the scoring API knows which answers are correct. Never infer correctness from anything else.

## Runner behaviour

- Tasks run with `EVAL_CONCURRENCY` (default 2) using `buffer_unordered`. Results are saved as they arrive.
- **Cancellation** (Ctrl-C, or the web Cancel button): no new task starts; in-flight tasks are dropped and *not* saved, so resume re-runs them. A second Ctrl-C exits immediately.
- **Cost budget:** before a task starts, the estimated cost of the run so far (including earlier sessions of the same run) is compared with `MAX_COST_USD_PER_RUN`. Once it is exceeded, the run ends as `BudgetExhausted`, which can be resumed after you raise the budget.
- **Restart safety:** `serve` marks runs left in `Running` as `Interrupted`.
- An attachment download failure is recorded as a `Failed` task, and no model call is made.

## Commands

Every command reads `.env`. The `doctor` and trace outputs below are **illustrative** (formats are real; values assume configured keys, since no live run has happened yet).

```text
$ cargo run -- doctor
gaia-agent 0.1.0 (Rig 0.47.1)
✓ model credentials      ANTHROPIC_API_KEY is set
✓ model                  anthropic/claude-sonnet-5-5
✓ tool calling           supported
✓ image input            supported
✓ pricing (catalog)      $2/M input, $10/M output
✓ web search             tavily
✗ audio transcription    not configured (OPENAI_API_KEY or GROQ_API_KEY)
...
✓ scoring API            20 questions at https://agents-course-unit4-scoring.hf.space
```

```bash
cargo run -- questions                       # id, level, [attachment], question
cargo run -- questions --random --json
cargo run -- solve --task-id 8e867cd7-cff9-4e6c-867a-ff5ddc2550be   # prints the timeline and answer
cargo run -- solve --random
cargo run -- evaluate --limit 3 --label smoke
cargo run -- evaluate --task-id ID1 --task-id ID2
cargo run -- evaluate --all --label full
cargo run -- resume --run-id 20261126T193000Z-a1b2c3
cargo run -- runs
cargo run -- results --run-id 20261126T193000Z-a1b2c3
cargo run -- results --run-id 20261126T193000Z-a1b2c3 --task-id <ID>        # timeline
cargo run -- results --run-id 20261126T193000Z-a1b2c3 --json > run.json      # export
cargo run -- submit --run-id 20261126T193000Z-a1b2c3 --dry-run               # writes submission-preview.json
cargo run -- submit --run-id 20261126T193000Z-a1b2c3 --confirm               # asks you to type the username
cargo run -- serve                                                            # web app
```

A trace, as printed by `solve` and `results --task-id`:

```text
[   0.0s] model turn 1: 2210 in / 95 out tokens, calls wikipedia
[   0.9s] → wikipedia {"action":"search","query":"…"}
[   1.6s] ← wikipedia ok: {"query":"…","results":[…]}
[   3.1s] model turn 2: …
…
Answer: …   (raw: …)
42.3s, 7 model calls, 6 tool calls, 61234 in / 2101 out tokens, est. $0.1435
```

## Submission safety

See [07-gaia-api](07-gaia-api.md) and `src/eval/submission.rs`. The `submission.json` state machine:

```mermaid
stateDiagram-v2
  [*] --> Pending: written before POST
  Pending --> Succeeded: 200 + ScoreResponse
  Pending --> Failed: 4xx/5xx with a body
  Pending --> Uncertain: timeout / connection lost / unreadable response
  Failed --> Pending: may submit again
  Succeeded --> Pending: only with --force-resubmit
  Uncertain --> Pending: only with --force-resubmit (check the leaderboard first)
```

## Experiments

Comparisons (model-only baseline, basic tools, full agent) are configured with environment variables and labels:

```bash
# Near model-only baseline: one turn, then the forced tool-free answer
AGENT_MAX_TURNS=1 cargo run -- evaluate --all --label "model-only"
# Basic tools: no Python, no video, no transcription
PYTHON_SANDBOX=off TRANSCRIPTION_PROVIDER=none cargo run -- evaluate --all --label "basic-tools"
cargo run -- evaluate --all --label "full"
```

Only the run you choose to submit should ever reach the scoring API. The scoring API is not a dev-loop oracle: submitting experiments to learn which answers are right would be answer extraction.
