# 08 — Evaluation framework and CLI

## Concepts

- A **run** is a frozen list of questions, stored as `data/runs/<run_id>/run.json`, together with the **experiment identity** fixed at first execution (model, generation settings, prompt hash, tools and their configuration, per-task limits, prices, integrity-policy hash, app and Rig versions, build-content digest, source commit, compiler) and the size and hash of the full question set it was drawn from. Run ids look like `20261126T193000Z-a1b2c3`: sortable and validated before any file system use.
- An **attempt** is one execution of a task by the runner. It has two records, both created exclusively and never overwritten: `starts/<task_id>.<n>.json`, written **before** any billable work (with the run-level reservation), and `attempts/<task_id>.<n>.json`, its terminal result. A start without a terminal record belongs to a process that died; the next lock holder records it as `Interrupted`, charged at its full reservation.
- A task's **effective result** is derived, not stored: the terminal attempt with the highest number. It holds the answer, raw answer, final message, status, error, timings, tokens, `accounting` (model requests, requests without or with partial usage, secondary-service calls, estimated costs, unreported-usage estimate, completeness), `sources`, `provenance` (experiment fingerprint, commit, build digest) and the full trace. Runs written before this layout keep a `tasks/<task_id>.json`, read only when a task has no attempt history.
- **Resume** re-runs every question with no result, or whose result is `Failed`, `Cancelled` or `Interrupted`. `Answered`, `AnsweredAfterLimit` and `NoAnswer` are outcomes, not crashes, and are kept. A resume is **refused** if the configuration's fingerprint differs from the recorded one, or (unless `--allow-source-change`) if the source revision differs. It is also refused if a submission of the run may have been recorded.
- **Definitions** (so that none of these is mistaken for another):

  | Term | Meaning |
  | --- | --- |
  | benchmark questions | served by `GET /questions` when the run was created |
  | selected | the questions in this run |
  | finished | selected questions with a persisted result |
  | answered | results with an answer to submit (`Answered` + `AnsweredAfterLimit`) |
  | completion rate | answered / selected; **not accuracy** |
  | benchmark coverage | answered / benchmark questions |
  | `Completed` (run status) | every selected question has a persisted, non-cancelled result; says nothing about answers or correctness |
  | correct, score | only from the scoring API, shown verbatim (see below) |

## Runner behaviour

- **One executor.** The runner holds the run's `flock` for the whole run; a second process gets "run is being executed or submitted by another process".
- **Recovery first.** Holding the lock, the runner reconciles any unfinished attempt of a dead process (above). If such an attempt has no recorded reservation and no task ceiling can be charged, the run refuses to start until the operator decides.
- **Dispatcher.** At most `EVAL_CONCURRENCY` (default 2) tasks run at once. For each task: admit it against the run ledger, persist its start record (if that fails, nothing starts and the run ends `StorageFailed`), then run it within one absolute deadline (`AGENT_TASK_TIMEOUT_SECS`) that covers its attachment download too. Each result is saved as it arrives, as a single exclusive record.
- **Cost admission.** With `MAX_COST_USD_PER_RUN`, the next task gets one of three answers. *Admit*: settled spend of every attempt so far (failed, cancelled and interrupted ones included, across resumes) + reservations of running tasks + this task's ceiling (`MAX_COST_USD_PER_TASK`, default $1) fits. *Wait*: it would fit once running tasks settle, so the dispatcher waits for the next completion. *Unaffordable*: it would not fit even with nothing reserved, so the run ends `BudgetExhausted` (resumable with a larger cap). Each attempt is charged its reported spend plus a conservative projection of anything it could not report. If the model or an enabled paid service has no price, the run does not start under the default `refuse` policy.
- **Inside a task**, one `TaskLedger` admits every billable operation (model requests, the forced answer, search, transcription, video) against the task cap, so the task ceiling the runner reserves is one the task actually enforces ([09](09-deterministic-vs-probabilistic.md#guarantee-register)).
- **Stop** (first Ctrl-C, web "Stop"): no new task starts; running tasks finish within their deadlines and are saved; status `Cancelled`.
- **Abort** (second Ctrl-C, web "Abort now"): running tasks are interrupted at their next await point and **saved** as `Cancelled`, with in-flight requests counted as "usage unknown" (they may still be billed); status `Aborted`. A third Ctrl-C exits without saving.
- **Storage failure:** if a start record or a result cannot be saved, or a record cannot be read (an unreadable directory is an error, never "no records"), no new task starts, the run ends `StorageFailed` with a note, and the command fails with the error. Fix the storage, then resume; an attempt whose result was lost is recorded as `Interrupted` and charged.
- **Statuses:** `Created`, `Running`, `Completed`, `Cancelled`, `Aborted`, `BudgetExhausted`, `Interrupted` (found at startup with no live holder of the lock), `Incomplete`, `StorageFailed`. All except `Completed` are resumable.
- An attachment download failure is recorded as a `Failed` task, and no model call is made.
- **Logs** record task id, status, `has_answer`, timings and counts, never answers.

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
cargo run -- evaluate --task-id <A> --task-id <B> --task-id <C> --label smoke-3   # ids chosen by the policy in 13 §F
cargo run -- evaluate --task-id ID1 --task-id ID2
cargo run -- evaluate --all --label full
cargo run -- resume --run-id 20261126T193000Z-a1b2c3
cargo run -- resume --run-id 20261126T193000Z-a1b2c3 --allow-source-change   # recorded in the manifest
cargo run -- runs                                                             # also lists unreadable runs
cargo run -- results --run-id 20261126T193000Z-a1b2c3
cargo run -- results --run-id 20261126T193000Z-a1b2c3 --task-id <ID>        # timeline
cargo run -- results --run-id 20261126T193000Z-a1b2c3 --json > run.json      # export
cargo run -- submit --run-id 20261126T193000Z-a1b2c3                         # dry run: prints the candidate and its digest
cargo run -- submit --run-id 20261126T193000Z-a1b2c3 --confirm --candidate <DIGEST>   # sends exactly that candidate; type the username
cargo run -- submit --run-id … --confirm --candidate <DIGEST> --override-previous 1 --attempt 3   # only after checking the leaderboard; authorises attempt 3 only
cargo run -- smoke --capability calculator --capability python             # offline checks, free
cargo run -- smoke --capability all --max-cost-usd 0.50                      # live checks within an envelope
cargo run -- smoke --strict --capability tool-calling --max-cost-usd 0.30     # exit non-zero unless a real tool round trip is proven
cargo run -- serve                                                            # web app
```

`smoke` checks one capability at a time on synthetic inputs, through the same code the agent uses; paid checks are skipped unless `--max-cost-usd` authorises an envelope, and unconfigured providers are reported as unverified. Details in [19](19-second-independent-review.md#r2-smoke--synthetic-live-provider-checks).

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

See [07-gaia-api](07-gaia-api.md), `src/eval/submission.rs` and [ADR-0012](adr/0012-atomic-submission.md).

1. **Prepare** an immutable candidate from a run that is not executing. Its digest covers the run id, username, code URL, every answer, the experiment fingerprint and the identity of every result.
2. **Review** the exact candidate (web page or dry run). Approval names its digest.
3. **Acquire.** `submit` takes the run lock, rebuilds the candidate and refuses if the digest changed, then creates `submissions/<n>.json` in state `Pending` with create-exclusive semantics.
4. **Send once** and record what the outcome proves.

The **whole** submission history decides whether a new attempt needs an override: the blocking attempt is the latest one that may have been recorded (`Pending`, `Succeeded`, `Uncertain`), even if rejected attempts came after it. `--override-previous N` must name exactly that attempt, and `--attempt M` the attempt it authorises (the dry run prints both). Once attempt M exists, even if it was rejected, the approval is spent; another exceptional attempt needs a fresh approval against the new history (SUB-P2-01). An unreadable history, or a `Pending` record that cannot be made durable, means nothing is sent. If the outcome cannot be recorded after the POST, the command reports what the server answered and the attempt stays `Pending` (unknown) on disk. The dry run also prints the evaluated commit and build digest, and warns unless `AGENT_CODE_URL` names that commit (`…/tree/<commit>`).

```mermaid
stateDiagram-v2
  [*] --> Pending: created exclusively before the POST
  Pending --> Succeeded: 2xx + readable ScoreResponse
  Pending --> Rejected: 400, 404, 422 (documented for invalid input; nothing recorded)
  Pending --> NotSent: connection never established
  Pending --> Uncertain: timeout, lost connection, other 4xx, 5xx, 3xx, unreadable 2xx
  Rejected --> [*]: a new attempt n+1 may be made
  NotSent --> [*]: a new attempt n+1 may be made
  Succeeded --> [*]: attempt n+1 only with an explicit override naming n
  Uncertain --> [*]: attempt n+1 only with an explicit override naming n
  Pending --> [*]: found after a crash = unknown; override required
```

**What this guarantees:** at most one acquisition per decision, no automatic repeat of an uncertain request, and the payload sent is the payload reviewed. **What it cannot:** exactly-once delivery, since the API has no idempotency key.

### Reading the scoring response

The response's `score`, `correct_count` and `total_attempted` are shown **verbatim**. The API documents no unit or formula for `score`, and the scoring source is not public. Alongside them:

- correct / benchmark questions, where the benchmark size comes from `GET /questions`, not a constant;
- correct / total attempted;
- coverage: answers submitted / benchmark questions;
- which of these, if any, matches the server's `score`;
- warnings for contradictions (for example, more correct than attempted).

Per-question correctness cannot be derived from these aggregates and is never attempted.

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
