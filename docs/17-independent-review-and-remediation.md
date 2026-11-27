# 17 — Independent review and remediation

This is the authoritative tracker for the independent static review of the `rust-rig-agent` branch (a ChatGPT review of commit `d7a155d`) and for the corrective pass that followed. Each finding is verified independently, reproduced where possible, corrected or dispositioned with a reason, and backed by tests or other evidence.

The lessons behind these findings, written to teach rather than to track, are in [18-lessons-from-independent-review](18-lessons-from-independent-review.md).

> A second independent review followed this remediation; its findings, fixes and evidence are tracked in [19](19-second-independent-review.md). Where they changed a mechanism described here (budgets, persistence, recovery, submission history, experiment identity, licensing), 19 is the current description.

## How to read this document

- **Verified** gives the verdict on the finding: confirmed, partially confirmed, already resolved, incorrect, or dependent on an external assumption.
- **Evidence** separates what was *reproduced* (a failing run on the unfixed code) from what was *confirmed by reading the code*.
- Test names refer to the test functions. All of them ran in this session; see [Validation](#validation).

## Starting point

| Item | State at the start of the pass |
| --- | --- |
| Branch and commit | `rust-rig-agent` at `d7a155d`, identical to `origin/rust-rig-agent` (the owner had pushed the branch); working tree clean |
| Credentials | none in the environment, and no `.env` (presence was checked, values were never printed) |
| Toolchain | rustc 1.100.0; cargo-audit 0.22.2; cargo-deny 0.20.2; Docker on linux/arm64 |
| Baseline gates | `fmt` 0, `clippy` 0, `cargo test` **84 passed, 0 failed**. This time the five sandbox tests *did* run (31 s): the interpreter was present and the session's permissions allowed it |
| Rig sources consulted | `rig-core`, `rig-agent`, `rig-reqwest`, `rig-http` 0.47.1: hook events, `PromptError` variants, retryability, the mock model, `ConnectOptions`, redirect handling |
| Other sources consulted | `wasmtime` 51 (epoch callbacks), `wasmtime-wasi` 51 (output pipes), `calamine` 0.38 (streaming cells), `zip` 9.8 (raw entries), `openidconnect` 4.1 (signing keys) |

### Reproductions on the unfixed code

A temporary test file (`tests/review_repro.rs`, deleted afterwards) exercised five findings against `d7a155d`:

| Finding | Observed on `d7a155d` |
| --- | --- |
| P2-03 | `extract_final_answer("İİİİİİİİ explanation\nFINAL ANSWER: Paris")` **panicked** at `src/agent/answer.rs:15` (byte index not on a char boundary) |
| P1-03 | Run A (`while True: pass`, 3 s limit) and run B (a 2 s busy loop started 2 s later, 3 s limit). B was **interrupted after about 1 s** with "wall-time limit reached", because A's timer advanced the shared epoch |
| S-03 | A Brave search to a mock API that answered `302` to a second origin: the second origin **received the `X-Subscription-Token` header** (1 request) |
| P1-04 | **Not reproduced.** No double POST in 40 iterations with two OS threads. The check and the write are a few microseconds apart, with no `.await` between them. The race is confirmed by reading the code, and is real across processes |
| P1-01 | **Not directly reproducible**: the retry never happened. Investigating why revealed a new defect, N-01: provider failures arrive as `PromptError::Report` and were classified as non-transient, so the retry loop (and its budget reset) was dead code |

## Resolution matrix

| ID | Priority | Verified | Resolution | Regression tests | Status |
| --- | --- | --- | --- | --- | --- |
| P1-01 | P1 | Confirmed (by code; made reachable by N-01) | Task-scoped governor; one absolute deadline; reserve-based forced answer; service meter; run-level reservations; unknown-cost policy; attempt-preserving spend | `tests/budget.rs` (10), `evaluation::concurrent_tasks_respect_the_run_cost_reservation`, `resuming_preserves_previous_spend`, `unknown_prices_refuse_the_run_under_the_default_policy`, `budget::tests` (4) | **Resolved**, with documented weaker financial guarantee |
| P1-02 | P1 | Confirmed | Prompt policy; `IntegrityPolicy` on every URL and redirect hop; search-query and search-result filtering; denials traced; source provenance | `tests/integrity.rs` (8 of 10), `integrity::tests` (7) | **Resolved**; residual classification risk documented |
| P1-03 | P1 | Confirmed and **reproduced** | Shared epoch ticker plus a per-store deadline callback; cancellation on drop; concurrency semaphore; task deadline passed through | `sandbox::tests` (12, all executed on macOS and in Linux) | **Resolved** |
| P1-04 | P1 | Confirmed by code; not reproduced in-process | Immutable candidate and digest; approval bound to it; OS run lock; exclusive `hard_link` records; outcome classification; explicit override | 11 submission tests in `tests/evaluation.rs` | **Resolved** (at most one acquisition; not exactly-once delivery) |
| P2-01 | P2 | Confirmed | `Experiment` identity and fingerprint; resume refused on mismatch; source changes need `--allow-source-change` and are recorded; append-only attempt history | `resume_refuses_a_different_model_prompt_or_toolset`, `rotating_a_credential_neither_changes_nor_exposes_the_identity`, `a_source_change_needs_explicit_permission_and_is_recorded`, `resume_reruns_failures_and_keeps_attempt_history_and_spend` | **Resolved** |
| P2-02 | P2 | Confirmed (plus N-03 and N-04) | Persistence errors stop the run (`StorageFailed`); `Completed` requires results for every task; unique temporaries, `fsync`, directory sync; corrupt records are errors; listing reports unreadable runs | `a_storage_failure_stops_the_run_and_is_surfaced`, `corrupt_records_are_errors_not_missing_results`, `store::tests` (6) | **Resolved** |
| P2-03 | P2 | Confirmed and **reproduced** (panic) | Line-oriented protocol parsed on the original string; `Extraction` with `Missing`, `Empty` and `Ambiguous`; specific format feedback | `answer::tests` (10, including a 5,000-case generated check) | **Resolved** |
| P2-04 | P2 | Confirmed | `RunControl { stop, abort }`; abort handled inside the task so partial work is saved; `UsageUnknown` for abandoned requests; CLI, web, trace and docs aligned | `stop_before_the_run_starts_runs_nothing`, `stop_between_tasks_lets_the_running_task_finish`, `abort_during_pending_model_requests_saves_both_tasks`, `abort_during_a_tool_call_saves_the_partial_trace`, `budget::an_abort_during_a_model_request_records_uncertain_usage`, `sandbox::cancelling_the_future_stops_the_computation` | **Resolved** |
| P2-05 | P2 | **Depends on an unverified external assumption** | Server figures shown verbatim; derived ratios with explicit denominators from `GET /questions`; no relabelling as accuracy | `score_reports_keep_denominators_apart`, `completion_is_not_accuracy_and_missing_results_are_visible` | **Resolved in presentation**; the server's formula remains unverified |
| S-01 | P2 | Partially confirmed | Answers removed from logs and progress events; answers containing protected values are quarantined; raw answer withheld | `an_answer_containing_a_secret_is_quarantined` | **Resolved** |
| S-02 | P2 | Confirmed | Zip preflight; streamed xlsx with row, column and cell caps; text cap; parser timeout and concurrency limit | `attachments::tests` (5 new) | **Partially resolved**: legacy xls, xlsb and ods remain unbounded inside calamine |
| S-03 | P2 | Confirmed and **reproduced** (credential forwarding); rest of SSRF already sound | Redirect-free API client for credential-bearing calls | `search_credentials_are_not_forwarded_on_redirect` | **Resolved** |
| S-04 | P3 | Already sound; tests were missing | Mock OIDC provider tests; one unverified UI claim reworded | `tests/oidc.rs` (4) | **Resolved for our side**; live Hugging Face OAuth untested |
| S-05 | P2 | Confirmed (MSRV mismatch, no deny policy) plus **new** S-06 | `deny.toml`; MSRV 1.100; digest-pinned base images; audit justification updated | `cargo deny check`, `cargo audit` | **Resolved**; S-06 resolved in the second review (R2-S06) |
| N-01 | P1 (new) | Found during verification | `is_transient` also classifies `PromptError::Report` | `a_transient_failure_cannot_reset_the_tool_budget` (retries now happen) | **Resolved** |
| N-02 | P2 (new) | Found during verification | `recover_interrupted` only marks runs whose lock is free | `store::a_running_run_held_by_a_live_process_is_not_marked_interrupted` | **Resolved** |
| N-03 | P2 (new) | Found during verification | Temporary file names unique per process, thread and call | `store::concurrent_writers_never_produce_an_invalid_record` | **Resolved** |
| S-06 | P2 (new) | Found by `cargo deny` | Licence conflict: `evalexpr` (AGPL-3.0-only) and `shakmaty` (GPL-3.0-or-later) under a crate declared Apache-2.0 | `deny.toml` named both as explicit exceptions; replaced in R2-S06 ([19](19-second-independent-review.md)) | **Resolved** (second review) |

---

## P1 findings

### P1-01 — Execution budgets across the task lifecycle

**Original concern.** A new governor per retry reset counters; the forced answer ran outside the governor with its own 120 s timeout; the run cost cap was checked only against finished tasks; failed attempts were excluded from spend on resume; unknown costs counted as zero; secondary services were invisible; cancellation discarded in-flight usage.

**Independent verification.** Confirmed point by point in `src/agent/mod.rs` and `src/eval/runner.rs` at `d7a155d`:

- `Governor::new` inside the `loop` of `solve`.
- `force_answer` built an agent without the hook, with `timeout(120 s)`.
- `run_once` wrapped each attempt in its own `task_timeout`, so the worst case was `(1 + retries) × timeout + back-off + 120 s`.
- The runner's `spent += result.estimated_cost_usd.unwrap_or(0.0)` both added nothing for unknown costs and skipped `Failed` results on resume.
- `tokio::select!` dropped running tasks along with their counters.

Retries were, however, unreachable in practice (N-01).

**Root cause.** Budgets had no stated *lifetime*. They lived in whatever object happened to exist (an attempt's governor, a run's local variable), so their scope followed the code structure, not the requirement.

**Correction.** Three scopes, documented in `src/agent/budget.rs`:

| Scope | Implementation |
| --- | --- |
| Run | `Evaluator::run`'s `Ledger`: the spend of **every** persisted attempt, plus reservations of running tasks. A task starts only if `spent + reserved + ceiling ≤ cap`. The ceiling is `MAX_COST_USD_PER_TASK` (default $1). |
| Task | One `Governor` and one `ServiceMeter` per task, shared by all attempts and the forced answer. `TaskControl::deadline` is one absolute `Instant` covering attachment download and preparation, attempts, back-off and the forced answer. |
| Attempt | Rig's `max_turns`, duplicate-call detection, format retries (reset by `Governor::begin_attempt`). |

Before each model request, the governor admits it only if:

- `max_model_calls` minus one is not reached (one request is reserved for the forced answer);
- `used tokens + projected request + projected forced answer ≤ max_tokens_per_task`;
- `spent $ + projected request $ + projected forced answer $ ≤ max_cost_usd_per_task`, with projections at the higher of the input and cache-write prices.

The forced answer runs **through the same governor**, needs `enter_fallback()` to confirm it fits, and ends at the task deadline. Research stops at `deadline − min(timeout/5, 60 s)`, and that reserve is kept for the forced answer.

**Unknown cost policy** (`UNKNOWN_COST_POLICY`, default `refuse`):

- When a cost cap is active and the model has no catalog price, or an enabled secondary service has no `*_COST_USD_PER_CALL`, no run or task starts.
- A response without usage stops further requests in that task.
- An admitted request that never returned (error, timeout, abort) is counted in `requests_without_usage`. At run level it is charged at a conservative one-request estimate.
- `allow` proceeds and marks the estimate incomplete.

**Secondary services.** `ServiceMeter` counts search, transcription and video calls *when attempted* (a failed call may still be billed) and caps them per task. A call is priced only with an operator-supplied per-call estimate.

**Guarantee strength** (stated in code and in [09](09-deterministic-vs-probabilistic.md)):

- **Exact:** request, tool and service counts; retries; the deadline (to runtime granularity).
- **Approximate:** tokens and cost. A projection error can overshoot by one request.
- **Not boundable here:** real provider spend. A provider-side spending limit is the only hard financial bound.
- **Concurrency:** at most `EVAL_CONCURRENCY` model requests outstanding.

**Alternatives considered.**
- A persistent financial ledger with two-phase reservations. Rejected as heavier than the requirement; the run lock already makes the ledger single-writer.
- Strict per-request reservations of `max_tokens`. Rejected: it adds nothing over the projection, which already reserves `max_tokens` of output.
- Cancelling at the hard deadline without a forced answer. Rejected: it wastes paid evidence.

**Implementation.**
- `src/agent/budget.rs` (new)
- `src/agent/governor.rs` (`TaskState`, `admit`, `enter_fallback`, `settle_in_flight`)
- `src/agent/mod.rs` (`TaskControl`, `solve_with`, `fallback`, `finish`)
- `src/eval/runner.rs` (`Ledger`, `charge`, admission)
- `src/tools/*` (metering)
- `src/config.rs` (new limits)

**Regression tests and what they prove.**

| Test | Proves | Cannot prove |
| --- | --- | --- |
| `a_transient_failure_cannot_reset_the_tool_budget` | 2 + 1 tool calls across two attempts with a limit of 3; the fourth is skipped | — |
| `a_transient_failure_cannot_reset_token_usage` | Attempt 2's first request is refused because of attempt 1's 2,500 tokens; the same request would fit a fresh budget | — |
| `retries_cannot_exceed_the_task_deadline` | A retry whose back-off does not fit is not attempted; the task ends before its 4 s deadline; the failed request counts as unknown usage | — |
| `the_forced_answer_respects_the_remaining_budget` | No fallback request when it does not fit (1 model request total) | — |
| `the_model_call_cap_includes_the_forced_answer` | Research plus fallback ≤ `max_model_calls` | — |
| `secondary_service_calls_are_metered_and_priced` | Search is capped at 1, counted, priced at the configured estimate; the denial is traced | Real provider prices |
| `unknown_prices_are_refused_by_default`, `unknown_prices_refuse_the_run_under_the_default_policy` | No request without prices under `refuse` | — |
| `a_response_without_usage_stops_spending_under_refuse` | A usage-less response stops further requests | — |
| `reported_usage_is_priced_from_the_catalog` | The real Anthropic wire (mock server) → catalog price → `$0.003` | That the catalog matches the invoice |
| `an_abort_during_a_model_request_records_uncertain_usage` | Abort → `Cancelled`, request counted as unknown | Whether the provider billed it |
| `concurrent_tasks_respect_the_run_cost_reservation` | With two workers, a cap of $1.5 and a $1 ceiling, only one task starts | — |
| `resuming_preserves_previous_spend` | A resume knows $0.61 was spent and starts nothing | — |
| `resume_reruns_failures_and_keeps_attempt_history_and_spend` | Failed attempts' cost is in the run total | — |

**Remaining limitations.**
- The estimate uses list prices, and the projection is heuristic (4 characters per token, a 4,000-token allowance for the preamble and tools).
- Abandoned requests may be billed.
- Search and transcription prices are the operator's estimates.

**Disposition.** Resolved, with the guarantee stated honestly.

### P1-02 — Benchmark integrity

**Original concern.** The runtime prompt did not state the integrity rules, and general web tools could reach the scoring API, other tasks' files, answer dumps and other students' solutions. "The agent cannot retrieve other benchmark tasks through its tools" was stronger than what the code guaranteed.

**Independent verification.** Confirmed. `PREAMBLE` had no integrity section. `fetch_url("https://agents-course-unit4-scoring.hf.space/files/<id>")` passed `validate_url` (public host, port 443). Search results were passed through unfiltered.

**Root cause.** The design reasoned about *privileged tools* (the GAIA client is not a tool), not about *equivalent capabilities* (a generic HTTP GET reaches the same endpoint).

**Correction.**

- **Prompt.** A "Benchmark integrity" section in `PREAMBLE`: no answer keys, datasets, other solutions, leaderboards or scoring service; research the subject; decompose queries.
- **`src/integrity.rs`**, enforced in `SafeHttp::get_url` *and* in the redirect policy:
  - the configured scoring origin and the course scoring host;
  - all `*.hf.space` apps;
  - on code and dataset hosts, paths naming the benchmark or the assignment;
  - anywhere, URLs pairing "gaia" with answer, solution, benchmark, leaderboard or walkthrough.
- **`web_search`**:
  - refuses answer-hunting queries;
  - refuses queries that copy 8 or more consecutive words of the question, unless those words are a quotation in the question;
  - withholds results whose URLs the policy forbids (`withheld_by_policy` count);
  - refused queries are not metered and never reach the provider.
- **Trace and provenance.**
  - Refusals are `PolicyDenied` events, distinct from tool failures.
  - Every fetched URL, redirect target, search query, Wikipedia API call, video URL and attachment read is recorded in `TaskResult.sources`.

**Contamination via exact-question search.** Pasting the question into a search engine is the most direct way to surface published answers, discussions or dumps. Searching for the underlying facts rarely does. The verbatim rule is therefore deterministic. It is deliberately coarse (8 words), and it exempts quotations because looking up a quoted title is ordinary research.

**Alternatives considered.**
- An allow-list of research hosts. Rejected: it cripples legitimate research.
- A model-based classifier of pages. Rejected: probabilistic, and itself injectable.
- Blocking every "gaia" URL. Rejected: it blocks the Gaia spacecraft and the Gaia hypothesis (`legitimate_research_is_allowed`).

**Regression tests.**
- `the_scoring_api_is_not_reachable_from_research_tools`: direct access and another task's attachment.
- `redirects_to_the_scoring_api_are_denied`: the configured origin directly and via a 302. The mock receives 0 requests.
- `prohibited_search_results_are_withheld`: what the model was sent contains none of the synthetic dump text.
- `answer_hunting_queries_never_reach_the_search_provider`.
- `legitimate_research_still_works_and_is_recorded`.
- `prompt_injection_cannot_disable_the_controls`.
- `the_runtime_prompt_states_the_integrity_policy`.
- `the_production_client_carries_the_configured_policy`.
- `integrity::tests` (7).

All fixtures are synthetic; no benchmark answer was retrieved at any point.

**Remaining limitations.**
- Arbitrary pages cannot be classified. A post discussing a question under an innocuous URL is not caught.
- The search provider sees queries.
- `sources` supports review after the fact; it does not prevent anything.

**Disposition.** Resolved for enforceable routes; the residual risk is documented in [10](10-security-and-threat-model.md).

### P1-03 — Sandbox isolation and concurrent deadlines

**Original concern.** The sandbox tests had not run. A shared engine whose epoch each run incremented at its own deadline, combined with `set_epoch_deadline(1)` for every store, would let one run's deadline interrupt the others.

**Independent verification.** Confirmed and reproduced (see the reproductions table above). The original five tests passed in this session on macOS arm64.

**Root cause.**
- Epochs are *engine-wide*, but they were used as if they were per run.
- Separately: dropping the `spawn_blocking` future did not stop the interpreter. It ran until fuel or its own timer ran out, holding its memory.

**Correction** (`src/sandbox.rs`), following Wasmtime's documented pattern:
- **A single ticker thread** advances the epoch every 50 ms.
- **A per-store `epoch_deadline_callback`** traps only that store, when its own deadline passes or its cancellation flag is set.
- **Cancel on drop.** A `CancelOnDrop` guard owned by the awaiting future sets the flag, so a timed-out or aborted task stops its interpreter within a tick.
- **A semaphore** bounds concurrent interpreters (default 2). The permit is held *by the blocking thread*, so a cancelled run keeps its slot until it has really stopped.
- **Task deadline.** `run_until` takes the task deadline; `run_python` passes it.

**Alternatives considered.**
- One engine per run: compiling CPython per call costs seconds.
- Fuel only: fuel is deterministic but not wall time, and a run blocked in a host call burns none.
- Async wasmtime with `UpdateDeadline::Yield`: more machinery, no extra guarantee here.

**Verification.**

| Check | Test | Evidence |
| --- | --- | --- |
| No host network | `cannot_open_network_connections_or_host_files` | executed |
| No host files beyond `/data` | same; `path_traversal_and_other_tasks_files_are_unreachable` | executed |
| No inherited secrets | env is exactly `PYTHONDONTWRITEBYTECODE`, `PYTHONIOENCODING` | executed |
| Read-only attachments | `data_directory_is_read_only` | executed |
| Other tasks' attachments | `path_traversal_and_other_tasks_files_are_unreachable` | executed |
| Memory | `memory_is_capped` (200 MB under a 64 MB cap) | executed |
| Computation | `infinite_loops_are_stopped` | executed |
| Output | `output_is_bounded` (1 MB written, ≤ 4 KiB kept) | executed |
| Independent deadlines | `concurrent_runs_have_independent_deadlines` | executed; fails on the old design |
| Recovery after a timeout | `the_sandbox_keeps_working_after_a_timeout` | executed |
| Cancellation | `cancelling_the_future_stops_the_computation` | executed |
| Task deadline | `a_task_deadline_shortens_the_wall_time` | executed |
| Interpreter missing or altered | `a_missing_or_altered_interpreter_is_refused` | executed |
| Cleanup | per-task `TempDir`, removed on drop | design |

All twelve ran on macOS arm64 and in a Linux arm64 container (see [Validation](#validation)). `REQUIRE_PYTHON_SANDBOX=1` (set by `scripts/check.sh`) turns a missing interpreter into a failure instead of a silent skip.

**Suitability of the pinned interpreter.** WASI preview 1 CPython 3.12 (VMware Labs, 2023, pinned by SHA-256) has no socket API and sees only preopened directories. It is old and unmaintained upstream, but it is a data-only module under wasmtime's control.

**Remaining limitations.**
- Not tested on linux/amd64 (see Validation).
- Pure Python only.
- Each interpreter may use up to 256 MiB.

**Disposition.** Resolved; the Python tool stays enabled because verification succeeded.

### P1-04 — Atomic submission acquisition

**Original concern.**
- Check-then-write race between submitters, in one process or several.
- HTTP 500 treated as a definitive rejection.
- Approval not bound to the payload.
- A run could change between review and submission.

**Independent verification.**
- **Confirmed by code:** `load_submission` then `save_submission`, with nothing serialising them across processes.
- **Not reproduced in-process** (no double POST in 40 threaded iterations): the window is microseconds wide.
- **500 treated as `Failed`:** confirmed.
- **Review and POST built separately:** confirmed. Each rebuilt the payload from whatever results existed at that moment.

**Root cause.** "Check, then act" on shared state, with no atomic primitive. Approval was given to a *page*, not to a *value*.

**Correction** (`src/eval/submission.rs`, `src/eval/store.rs`, `src/gaia.rs`):

1. **`prepare`.** Builds an immutable `Candidate` and refuses `Created` and `Running` runs. The candidate holds the payload, experiment fingerprint, source commit, a digest of `(task_id, run_attempt, finished_at, answer)` for every result, the question counts, and `sha256` over all of it.
2. **Review.** The web page shows the candidate and carries its digest in the form. The CLI prints it and requires `--confirm --candidate <digest>`.
3. **`submit`.** Takes the run's `flock`, rebuilds the candidate, and refuses on a digest mismatch (`StaleCandidate`) or a wrong typed username.
4. **Acquisition.** Creates `submissions/<n>.json` in state `Pending` by writing a temporary file and `hard_link`ing it into place, which fails if the file exists. Only `NotSent` or `Rejected` predecessors allow attempt *n + 1* without ceremony. After `Pending`, `Uncertain` or `Succeeded`, the operator must name the previous attempt (`--override-previous N` / web checkbox), which is recorded as `override_of`.
5. **One POST, classified by what the outcome proves:**

| Outcome | State |
| --- | --- |
| connection never established | `NotSent` |
| 4xx | `Rejected` |
| timeout, connection lost, 5xx, 3xx, unreadable 2xx | `Uncertain` |
| readable 2xx | `Succeeded` |

6. **Crash consistency.** A `Pending` record found later means "unknown", and blocks repeats (`a_pending_record_survives_interruption`).
7. **No resubmitting a changed run.** A run with a possibly recorded submission cannot be resumed (`EvalError::AlreadySubmitted`).

**Mechanism choice.** No database. `flock` serialises everything that touches a run on one host, and `hard_link` creation gives an atomic, persistent "first writer wins" record that survives restarts. SQLite would also work, but it would add a dependency for one row per run.

**Precise guarantee.** At most one submission attempt is *acquired* per decision, and an uncertain attempt is never repeated automatically. **Exactly-once delivery is impossible** without an idempotency key in the scoring API.

**Regression tests.**
- `simultaneous_submissions_produce_at_most_one_post`: 8 concurrent submitters, half through a second `RunStore` standing in for another process. Exactly 1 POST and 1 record.
- `a_changed_answer_invalidates_the_approval`: also covers a too-short digest and a wrong username.
- `a_run_cannot_be_submitted_while_it_is_executing`: lock held by "another process"; `Running` status.
- `a_timeout_is_uncertain_and_blocks_automatic_repeats`: also refuses to resume the run.
- `a_server_error_is_uncertain`.
- `a_malformed_success_response_is_uncertain`.
- `a_validation_rejection_is_definitive_and_can_be_corrected`.
- `an_unreachable_server_is_not_sent`.
- `a_pending_record_survives_interruption`.
- `a_successful_submission_is_recorded_and_not_repeated_without_override`: the override path creates attempt 2 with `override_of = 1`.
- `the_payload_only_contains_answered_tasks`.

All against mock scoring servers.

**Remaining limitations.**
- Advisory locks assume a local filesystem.
- Two hosts sharing a network filesystem are not protected.
- The leaderboard's handling of repeats is undocumented.

**Disposition.** Resolved.

---

## P2 findings

### P2-01 — Resume can mix experiments

**Verification.** Confirmed. `resume` used the current configuration; the manifest kept only the original `settings`. A resumed task overwrote `tasks/<id>.json`, losing the failed attempt.

**Root cause.** Configuration was recorded as *description*, never compared as *identity*.

**Correction** (`src/eval/experiment.rs`):

- **The `Experiment` record:**
  - app version;
  - source commit and dirtiness (from `build.rs`, or the `GAIA_SOURCE_COMMIT` build argument);
  - Rig version;
  - model;
  - generation settings;
  - a SHA-256 over the preamble, fallback prompts, format feedback and task-template version;
  - the tool list;
  - tool configuration (search provider, transcription and video models, interpreter hash and sandbox limits);
  - per-task limits;
  - an integrity-policy hash.
- **`fingerprint`** hashes the comparability fields. The commit is compared separately.
- **Benchmark info.** `BenchmarkInfo` (question count and question-set hash) is recorded at creation, and attachment hashes per result (as before).
- **Excluded:** credentials, concurrency, the run cost cap, the data directory.
- **Resume rules:**
  - *Incompatible* (fingerprint differs): refused, listing what differs.
  - *Source changed* (same fingerprint, different or dirty commit): refused unless `--allow-source-change`, and recorded in `manifest.resumes`.
  - The web UI never allows a source change.
- **History.** Every executed attempt is written to `attempts/<task>.<n>.json` with create-exclusive semantics, before `tasks/<task>.json` (the effective result) is replaced. Summaries take spend from all attempts and outcomes from the effective results.

**Tests.**
- `resume_refuses_a_different_model_prompt_or_toolset`: model, tools and prompt each produce a refusal naming the difference, and nothing runs.
- `rotating_a_credential_neither_changes_nor_exposes_the_identity`.
- `a_source_change_needs_explicit_permission_and_is_recorded`.
- `resume_reruns_failures_and_keeps_attempt_history_and_spend`.
- `evaluates_all_tasks_and_persists_results_and_identity`.

**Limitations.** Dirtiness is evaluated when `build.rs` runs; Docker builds on Hugging Face record `unknown`.

### P2-02 — Persistence failures and misleading completion

**Verification.** Confirmed. `save_result` errors were logged and the run was still marked `Completed`. Also found while verifying:

- **N-03:** the temporary name `<file>.json.tmp-<pid>` was shared by every thread of a process.
- **N-04 (tracked as N-02):** `recover_interrupted` marked *any* `Running` run as interrupted, including one a live CLI process was executing.
- `list()` silently skipped unreadable runs.

**Correction.**

- **Stop on storage failure.** A save error cancels admission (no new task, no new spend), the run ends `StorageFailed` with a note, and the error is returned (`EvalError::Storage`).
- **Honest statuses.**
  - `Completed` requires a persisted, non-cancelled result for every selected question.
  - Otherwise the status is `Cancelled`, `Aborted`, `BudgetExhausted`, `Incomplete` or `StorageFailed`.
  - "Completed" never means "answered" or "correct": see the definitions in [08](08-evaluation-framework.md).
- **Writes.**
  - Unique temporary files are created with `create_new`, `fsync`ed and renamed, and the directory is `fsync`ed.
  - Append-only records are published with `hard_link`.
- **Corrupt records** are `StoreError::Corrupt` everywhere. `list_report` returns unreadable runs, and the CLI shows them.
- **`recover_interrupted`** takes the run lock first.

**What is *not* claimed.** Durability depends on the filesystem honouring `fsync`, and an atomic rename is not by itself durable.

**Tests.**
- `a_storage_failure_stops_the_run_and_is_surfaced`: only 1 of 3 tasks reaches the model; status `StorageFailed`; resumable once storage is fixed.
- `corrupt_records_are_errors_not_missing_results`.
- `concurrent_writers_never_produce_an_invalid_record`: 8 threads × 50 writes, no leftover temporaries.
- `exclusive_records_cannot_be_created_twice`.
- `a_running_run_held_by_a_live_process_is_not_marked_interrupted`.
- `corrupt_records_are_errors_and_unreadable_runs_are_reported`.

### P2-03 — Unicode in answer extraction

**Verification.** Reproduced: a panic at `answer.rs:15`.

**Root cause.** A byte offset computed in `output.to_lowercase()` was applied to `output`.

**Correction.**
- The marker must begin a line (after markdown decoration) and is matched with `eq_ignore_ascii_case` on the original line's first 12 bytes. The marker is ASCII, so no offset crosses a transformation.
- Several markers with different answers are `Ambiguous`, and the model is asked to give one. Repeated identical answers are fine.
- `Empty` and `Missing` are distinguished.
- Normalisation was reviewed: wrapping brackets and quotes are stripped only when the *whole* answer is wrapped and no inner bracket or quote of that kind exists (`[a] and [b]` is kept). Case, inner punctuation and numbers are untouched.
- Structured output (Rig `prompt_typed`) was reconsidered and again rejected for now: provider support differs, and the text protocol is what GAIA specifies ([ADR-0005](adr/0005-answer-formatting.md)).

**Tests:** `answer::tests`. They cover:
- Unicode before the marker (`İ`, `ẞ`, `Σ`);
- combining characters and international names (`Zoë Saldaña`, `Dvořák`, `e\u{301}cole`, `北京`);
- empty, multiple and ambiguous markers;
- markers in prose;
- meaningful punctuation (`C++`, `Rd5+!`, `3/4`, `-5`);
- markdown and multi-line replies;
- adversarial syntax (BOM, RTL override, NUL);
- a generated check of 5,000 strings: no panic, and the answer is always a substring of the input.

### P2-04 — Cancellation semantics

**Verification.** Confirmed. The CLI promised "running tasks finish", but `select!` dropped them. Their partial usage was discarded, and nothing recorded that requests were in flight.

**Correction.**
- **Graceful stop** (first Ctrl-C, web "Stop") sets `RunControl::stop`: no new task starts, running tasks finish within their deadlines and are saved, and the status is `Cancelled`.
- **Immediate abort** (second Ctrl-C, web "Abort now") sets `RunControl::abort`. It is handled *inside* `solve_with` at every await point: download, attempt, back-off, fallback.
  - The governor settles in-flight requests as `UsageUnknown`.
  - A `Cancelled` trace event is recorded.
  - The task result is **saved**, and the status is `Aborted`.
- The sandbox stops within a tick (P1-03).
- Parser threads cannot be interrupted, but are bounded (S-02).
- Persistence is never inside a `select!`, so an abort cannot cut a write in half. A third Ctrl-C exits without saving and is labelled as such.

**Tests.**
- Before start: `stop_before_the_run_starts_runs_nothing`.
- Between tasks: `stop_between_tasks_lets_the_running_task_finish` (then resumes to `Completed`).
- While a model request is pending: `abort_during_pending_model_requests_saves_both_tasks` (two concurrent tasks, real Anthropic wire to a delayed mock).
- While a tool runs: `abort_during_a_tool_call_saves_the_partial_trace`.
- Blocking sandbox: `cancelling_the_future_stops_the_computation`.
- Single task: `an_abort_during_a_model_request_records_uncertain_usage`.

"Immediately before persistence" has no timing-based test. It is covered structurally: the save in `Evaluator::run` is not cancellable, and every aborted task in the tests above was persisted.

### P2-05 — Score, attempted accuracy and coverage

**Verification.** **Depends on an external assumption.**
- The scoring server's source (Space `agents-course/unit4-scoring`) returned HTTP 401 to an anonymous fetch, so the reviewer's claim about the denominator cannot be checked.
- `GET /openapi.json` documents `score` as a number without a unit or formula.
- The hands-on page says the set is 20 Level 1 validation questions scored by exact match. The Unit 4 introduction page states the certificate threshold: "your agent needs to score 30% or higher on the benchmark" (re-read 2026-11-26). Neither page says which response field, or which denominator, that "score" is.

**Correction.**
- **`ScoreReport`** keeps the server's `score`, `correct_count` and `total_attempted` verbatim, and adds `correct / benchmark_questions`, `correct / total_attempted` and `coverage = answers / benchmark_questions`. `benchmark_questions` comes from `GET /questions` at run creation, never a constant.
- **Inference without invention.** It reports which ratio, if any, matches the server's score (`score_interpretation`), and flags contradictions without "fixing" them.
- **`RunSummary`** separates selected, finished, answered, failed and cancelled. `completion_rate` (answers / selected) is labelled "an answer is not necessarily correct", and `benchmark_coverage` is shown when the benchmark size is known.

**Tests.** `score_reports_keep_denominators_apart` covers full and partial submissions, both server conventions, a different benchmark size, zero attempts, an unknown benchmark size and contradictory responses. `completion_is_not_accuracy_and_missing_results_are_visible` covers the summary.

**Disposition.** Resolved in what the application shows. The server's formula stays unverified until a real response is observed; then `score_interpretation` will say which convention it uses.

---

## Security and reliability findings

### S-01 — Redaction and answer visibility

**Verification.** Partially confirmed:
- `Evaluator::run` logged every answer at `info` (on a Space, hosted logs).
- `Progress::TaskFinished` carried answers.
- Raw and normalised answers were stored unredacted, which is correct for exact-match scoring but was undocumented.

**Policy.**

| Data | Where it may appear |
| --- | --- |
| Answers, traces, sources | the private run store, admin-only pages, admin exports, the operator's local CLI |
| Operational logs | task id, status, `has_answer`, timings, counts; **never** answers |
| Credentials | nowhere: redacted from traces, errors and final messages |

An answer containing a protected value is **quarantined** (no answer, raw answer withheld, an explained error) rather than silently rewritten, because a rewritten answer would be a different answer.

**Test:** `an_answer_containing_a_secret_is_quarantined`. The secret appears nowhere in the serialised result, including the tool arguments in the trace.

### S-02 — Resource exhaustion in attachment parsing

**Verification.** Confirmed:
- The 25 MiB download limit bounds compressed input only.
- `calamine` materialised whole ranges sized by cell coordinates, so a few kilobytes declaring `XFD1048576` imply about 17 billion cells.
- docx and pptx members were read with `take` (bounded), but without a member-count or declared-size preflight.
- Extracted text was unbounded.
- Parsers had no timeout or concurrency bound.

**Correction.**
- `zip_preflight`: members ≤ 200 (archives) or 2,000 (Office), declared size ≤ 64 MiB per member and 256 MiB in total, compression ratio ≤ 200:1 for members over 1 MiB.
- xlsx is streamed (`worksheet_cells_reader`), keeping only cells within 5,000 rows × 256 columns and at most 500,000 cells. A truncation flag is shown to the model.
- Text is capped at 2,000,000 characters.
- `PARSE_TIMEOUT` is 60 s; 2 parser threads; the permit is held by the thread.

**Tests.**
- `far_away_cells_are_skipped_not_allocated`: not run against the old code by design, since it would attempt a ~400 GB allocation.
- `office_bombs_and_member_floods_are_refused_before_parsing`.
- `extracted_text_is_capped`.
- `spreadsheets_render_as_csv`.
- The existing bomb and traversal tests.

**Remaining.**
- Legacy xls, xlsb and ods still go through `worksheet_range`.
- A hung parser keeps its thread.
- There is no per-parser memory cap (that would need a subprocess).

**Disposition.** Partially resolved; the residue is documented.

### S-03 — SSRF and credential-bearing clients

**Verification.** Most of the design was confirmed sound:
- IPv4 and IPv6 classification, including mapped, 6to4, NAT64 and Teredo;
- filtering in the resolver, so mixed public and private answers connect only to the public addresses;
- re-validated redirect hops;
- `no_proxy`;
- byte and time limits.

One defect was confirmed and reproduced: search API calls used the redirect-following client, so Brave's custom `X-Subscription-Token` header was forwarded to a cross-origin redirect target. reqwest strips only `Authorization`, cookies and similar headers.

Rig's provider clients (`rig-reqwest`'s shared client) were checked in source: they follow redirects themselves and send only harmless headers cross-origin.

**Correction.** `SafeHttp::api_client` is the same resolver and limits with `redirect::Policy::none()`, used for every credential-bearing search call.

**Test.** `search_credentials_are_not_forwarded_on_redirect`: the redirect target receives 0 requests.

### S-04 — OAuth and authorisation

**Verification.** Our side was already correct:
- discovery;
- PKCE S256;
- `state` compared in constant time and consumed once;
- nonce, issuer, audience, expiry and signature checked by `openidconnect`;
- the session id rotated at sign-in;
- admin allow-list;
- CSRF on every POST;
- local-dev refused on Spaces and non-loopback binds.

What was missing was tests of the flow. One unverified UI statement ("submitting again replaces your leaderboard entry") was found during this pass and reworded.

**Tests** (`tests/oidc.rs`; mock provider; signing key generated per run, never committed):
- `a_valid_sign_in_grants_the_administrator_access`: PKCE in the authorise URL; the rotated session works and the pre-login session id does not.
- `a_signed_in_non_administrator_cannot_see_runs` (403).
- `forged_or_mismatched_tokens_are_rejected`: wrong nonce, audience or issuer; expired; foreign signature.
- `state_mismatch_and_replayed_callbacks_are_rejected_before_any_exchange`: no code exchange on a bad state; replay and stray callbacks rejected.

**Untested.**
- The real huggingface.co flow and its claims (`preferred_username`).
- Cookies inside the Space iframe versus the direct `*.hf.space` URL.

These need a deployed Space.

### S-05 — Dependencies and supply chain

**Verification and correction.**
- **Advisories.** `cargo audit` reports 1 ignored vulnerability and 8 unmaintained warnings. RUSTSEC-2023-0071 was re-justified: production verifies with public keys only. The new `rsa` dev-dependency signs only in tests, with throwaway keys.
- **`deny.toml`** (new) covers:
  - advisories (direct dependencies must be maintained; `chrono` is an explicit, reasoned exception);
  - a permissive licence allow-list;
  - copyleft crates listed one by one;
  - crates.io as the only source;
  - wildcards denied;
  - duplicate versions reported as warnings.
- **MSRV.** `rust-version` was 1.97.1, but the code is tested only on 1.100, and the remediation uses APIs such as `File::try_lock` and `AtomicU32::try_update`. Now 1.100, matching `rust-toolchain.toml` and the Docker image.
- **Docker.** Base images are pinned by multi-architecture index digest. The interpreter stays pinned by `ADD --checksum`. `GAIA_SOURCE_COMMIT` is a build argument.

### S-06 — Licence compatibility (new; owner decision)

`cargo deny` lists `evalexpr` 14 (calculator) as **AGPL-3.0-only** and `shakmaty` 0.30 (chess) as **GPL-3.0-or-later**, while `Cargo.toml` declares `license = "Apache-2.0"`. The source of this crate can carry Apache-2.0. But the *binary* (and the Docker image, a network service) combines AGPL code, and distributing or serving it brings AGPL obligations that an "Apache-2.0" label does not convey.

**Options**, which are for the owner to choose:
1. Relicense the project as AGPL-3.0-or-later (the source is already public).
2. Replace `evalexpr` with a permissively licensed evaluator or a small in-house parser, and `shakmaty` with a permissive chess crate. This changes tool behaviour and therefore the experiment identity; no live runs exist yet.

Until then, `deny.toml` makes these two the only accepted copyleft crates.

---

**Update (second review, 2026-11-27).** Owner decision: keep Apache-2.0 and replace both crates. Done in R2-S06: our own calculator parser and `cozy-chess` (MIT); `cargo deny` passes with no exceptions; `LICENSE` and `THIRD-PARTY-NOTICES.txt` added. See [19](19-second-independent-review.md#r2-s06--dependency-licensing-owner-decision-keep-apache-20).

## Validation

All commands are from this session. Exit codes were observed.

| Command | Environment | Result |
| --- | --- | --- |
| `scripts/check.sh` (fmt, clippy `-D warnings` on all targets and features, `cargo test --all-features --locked` with `REQUIRE_PYTHON_SANDBOX=1`, `cargo audit`, `cargo deny check`, release build, examples build, three examples run) | macOS 26 arm64, Rust 1.100.0 | **exit 0** |
| `cargo test` inventory | same | **160 passed, 0 failed, 0 ignored, 0 skipped**: unit 88, agent 14, budget 10, evaluation 28, integrity 10, oidc 4, web 6 |
| `cargo test --all-features --locked -j 2`, `REQUIRE_PYTHON_SANDBOX=1` | Linux arm64 container (`rust:1.100-slim-bookworm`, pinned digest) | **exit 0, 160 passed**. A first attempt with default parallelism failed at *link* time (most likely memory in the Docker VM); my pipeline then reported exit 0 because `grep` hid cargo's status. I caught that and re-ran with `pipefail`. |
| `docker build` + `doctor` + HTTP smoke | linux/arm64 | build exit 0 (247 MB); sandbox loads; uid 1000; 200 public, 401 protected (including `POST /runs/<id>/abort`); CSP present |
| `docker buildx build --platform linux/amd64` + `doctor` + HTTP smoke | linux/amd64 under QEMU | build exit 0 (229 MB); x86_64; sandbox loads; 200 public, 401 protected. **Test suite not run on amd64** |
| Real Hugging Face Space | — | **not done**: nothing pushed, deployed or submitted |

## Deferred items

| Item | Reason | Where |
| --- | --- | --- |
| Per-parser memory caps (subprocess isolation for parsers) | A larger architectural change; current bounds are documented | [16](16-limitations-and-roadmap.md) |
| Streaming limits for xls, xlsb and ods | calamine exposes cell streaming only for xlsx | [16](16-limitations-and-roadmap.md) |
| Signed session cookies (`SPACE_SIGNING_SECRET`) | Unchanged; in-memory sessions are documented | [16](16-limitations-and-roadmap.md) |
| Replacing `chrono` | Unmaintained, no known vulnerability | `deny.toml` |
| S-06 licence | Owner decision | above |
