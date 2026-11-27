# 19 — Second independent review: tracker

A second independent source review (ChatGPT, against `rust-rig-agent` at `e6287bd` on the Hugging Face remote) reported seven findings and one owner decision. This document is the authoritative record of this corrective pass: for each finding, what I verified, how I reproduced it, what caused it, what changed, which tests now guard it, and what remains. The lessons drawn from it are in [18](18-lessons-from-independent-review.md#second-review-lessons) (A–H); the first review is in [17](17-independent-review-and-remediation.md).

Finding identifiers are prefixed `R2-` to keep them apart from the first review's.

## Starting point

| | |
| --- | --- |
| Branch | `rust-rig-agent`, HEAD `e6287bd`, identical to `origin/rust-rig-agent` (verified with `git fetch`) |
| Working tree | clean |
| Previous remediation | `fff8314` (code and tests), `2c8240e` (quality gates), `e6287bd` (documentation) |
| Baseline | 160 tests, all passing; no live model evaluation; no official score |

## Method

1. Read every function the review cites before accepting a finding.
2. Where practical, reproduce the defect **on the previous commit**: a separate worktree of `e6287bd` with a throwaway test file (not committed; the log is quoted below). A reproduction asserts the defective behaviour, so a passing reproduction means "the defect is real".
3. Fix, then add a regression test that fails on the old behaviour where that can be shown.
4. Where a finding could not be reproduced (a race without an interleaving hook), say so and rely on code inspection plus a deterministic test of the corrected logic.

Reproduction log on `e6287bd` (`cargo test --test r2_repro -- --nocapture`, exit 0, 4 of 4 reproduced):

```text
R2-P1-01 old: model $Some(0.06) + services $Some(0.05) = $0.110 against a $0.10 cap; searches 1
R2-P2-02 old: first run error: results of run … could not be saved; no new tasks were started: ["task-a: storage I/O error: File exists (os error 17)"]
R2-P2-02 old: model requests on resume: 1
R2-P2-04 old: load_attempts on an unreadable directory -> Ok([])
R2-P2-04 old: submit without override after [Uncertain, Rejected] -> ok=true posts=1
```

## Resolution matrix

| Finding | Priority | Verified | Reproduced on `e6287bd` | Resolution | Regression evidence | Status |
| --- | --- | --- | --- | --- | --- | --- |
| R2-P1-01 Combined task spend not enforced at admission | P1 | Confirmed | Yes: $0.11 against a $0.10 cap | One `TaskLedger` per task admits every billable operation | `tests/ledger.rs` (6), `agent::budget` unit tests (10, 7 new) | Fixed |
| R2-P1-02 Crashes lose spend evidence | P1 | Confirmed | By inspection (nothing was written before the result) | Durable attempt-start record before any billable work; reconciliation at the full reservation | `tests/recovery.rs` (6, one with a real `SIGKILL`) | Fixed |
| R2-P2-01 Temporary reservations end the run | P2 | Confirmed | Yes: the old test asserted `BudgetExhausted` with $0.003 spent of $1.50 | Dispatcher distinguishes admit / wait / unaffordable | `tests/recovery.rs` (4), updated `tests/evaluation.rs` | Fixed |
| R2-P2-02 History and effective result can diverge | P2 | Confirmed | Yes: answered task re-run and re-billed on resume | Attempt history is the only authority; the effective result is derived | `tests/recovery.rs` (2) | Fixed |
| R2-P2-03 Recovery check-before-lock race | P2 | Confirmed | No (needs an interleaving hook); confirmed by inspection | Status re-read under the lock (`recover_run`) | `store` unit test with a controlled interleaving | Fixed |
| R2-P2-04 Storage errors fail open | P2 | Confirmed, plus a related submission defect | Yes: unreadable directory read as empty; a rejected retry hid an uncertain submission | `NotFound` only means absent; directory `fsync` errors propagate; whole submission history decides; lost outcome writes reported | `tests/evaluation.rs` (6), `tests/recovery.rs`, `store` unit tests | Fixed |
| R2-P2-05 Experiment and build provenance incomplete | P2 | Confirmed | By inspection | Prices in the fingerprint; build-content digest without `.git`; per-attempt provenance; candidate lists build digests | `provenance` unit tests (4), `tests/evaluation.rs` (2) | Fixed |
| R2-S06 Copyleft dependencies | Owner decision | Confirmed (`evalexpr` AGPL-3.0-only 14.0.0, `shakmaty` GPL-3.0-or-later 0.30.3) | n/a | Both replaced; `cargo deny` passes with no exceptions; `LICENSE` and `THIRD-PARTY-NOTICES.txt` added and shipped in the image | calculator (6) and chess (10) unit tests; `cargo deny check` | Resolved (dependency-policy verification, not legal advice) |
| R2-SEC-1 Redaction of sources and errors | Targeted check | New defect found | Yes (test fails without the fix) | Sources and result errors redacted | `tests/integrity.rs::protected_values_in_queries_urls_and_errors_are_redacted` | Fixed |
| R2-SEC-2 Legacy spreadsheet parsing | Targeted check | Confirmed unbounded | n/a | `xls`/`xlsb`/`ods` refused; the benchmark uses only `xlsx` | `attachments::legacy_spreadsheet_formats_are_refused` | Fixed (capability removed) |
| R2-SEC-3 Submission source URL | Targeted check | Confirmed: default `.../tree/main` is not the evaluated code | n/a | Candidate records the build digests and whether the URL pins the evaluated commit; the CLI warns | `submission::code_urls_pin_a_commit_only_when_they_name_it`, provenance test | Fixed (owner sets the URL) |
| R2-SMOKE Synthetic live-provider checks | Improvement | n/a | n/a | `gaia-agent smoke --capability …` on production paths, envelope-gated | `smoke` unit tests (3); offline and free checks executed | Implemented |
| R2-PLAN Benchmark plan vs configured capabilities | Correction | Confirmed: the old smoke plan picked a video task without Gemini | n/a | Stages A–G in [13](13-benchmark-results.md) | — | Corrected |

## R2-P1-01 — Combined task spend is not enforced at admission

**Verification.** `Governor::admit` and `enter_fallback` (`src/agent/governor.rs` at `e6287bd`) compared `state.model_cost_usd + projections` with the task cap; `ServiceMeter::acquire` (`src/agent/budget.rs`) compared only a call count with its limit. The combined figure existed only in `GaiaAgent::finish`, after the fact. The runner reserved `MAX_COST_USD_PER_TASK` per running task, so the run ledger assumed a bound the task never enforced.

**Reproduction.** A priced mock model spends $0.06 on its first turn and asks for a search priced at $0.05, under a $0.10 task cap: the old code admitted the search and finished at **$0.11**.

**Root cause.** Two loosely coordinated counters for one budget. Each was individually correct; nothing compared their sum with the cap *before* acting.

**Correction.** `TaskLedger` (`src/agent/budget.rs`) is the single authority over a task's estimated spend. It is created once per task and shared by the governor (model requests, research and forced answer, across retries) and the tools (search, transcription, video), under one mutex. Admission compares

```text
reported model spend + unreported-usage estimate + secondary-service spend
  + in-flight reservations + this operation + the forced-answer reserve  <=  task cap
```

* A model request reserves its projection when admitted and settles it from the reported usage.
* A secondary call is charged when admitted (it may be billed even if it fails).
* The forced-answer reserve set at the last model admission is held back from secondary services.
* Invocation limits stay separate: an operation must satisfy both its call limit and the money limit.
* **Unreported usage is charged, not ignored.** A request with no usage report (error, timeout, abort) is charged its full projection. A response that reports only input or only output is charged the projection for the missing part and counted in `requests_with_partial_usage`. Under `refuse`, a response with no usage at all still stops further requests (including the forced answer), because the conversation size is no longer measured.
* `GaiaAgent::finish` builds `Accounting` from the same ledger, so the final figures and the admission decisions cannot disagree. `Accounting::charged_usd()` is what the run ledger charges.

**Tests.** `tests/ledger.rs`:

| Acceptance test | Test |
| --- | --- |
| 1, 2 combined admission; search refused | `a_search_that_would_exceed_the_combined_cap_is_refused` (the reproduction scenario; no search request reaches the mock) |
| 3 transcription and video cannot bypass | `budget::model_admission_and_the_forced_answer_count_secondary_spend` (unit). End-to-end tests are not possible offline for these two: their clients have no mock endpoint and the video tool makes an oEmbed request before metering. Their call sites are one line each (`ledger.acquire(Service::…)` before the request). |
| 4 next request counts secondary spend | `the_next_model_request_counts_secondary_spend` |
| 5 fallback counts the combined budget | same test (only the cheaper forced answer fits) and the unit test above |
| 6 concurrent operations | `budget::concurrent_operations_cannot_reserve_the_same_capacity` (16 threads, exactly ⌊0.10/0.03⌋ admitted), `budget::in_flight_reservations_and_the_answer_reserve_are_held` |
| 7 retries preserve spend | `retries_preserve_combined_spend` |
| 8 missing or partial usage | `partial_usage_is_charged_at_the_projection_and_flagged`, `budget::partial_and_missing_usage_are_charged_at_the_projection` |
| 9 unknown-cost policy | `unpriced_services_follow_the_policy`, `budget::unpriced_services_follow_the_unknown_cost_policy` |
| 10 final accounting agrees with the ledger | `a_search_that_fits_is_admitted_and_charged`, `budget::partial_and_missing_usage_…` (`charged_usd == committed_usd`) |

**Limitations.** Still an estimate: list prices, the operator's per-call prices, and a projection of the next response that can be exceeded by at most one request. A provider-side spending limit remains the only hard ceiling.

## R2-P1-02 — Process crashes can lose expenditure evidence

**Verification.** At `e6287bd`, `Evaluator::run` reserved in memory, called `solve`, and wrote nothing until the result came back. A process killed in between left no record; the next run rebuilt spend from persisted attempts only.

**Correction.** A minimal durable attempt lifecycle (`src/eval/runner.rs`, `src/eval/store.rs`):

1. admit against the run ledger and allocate the attempt number;
2. **persist `starts/<task>.<n>.json`** (`AttemptStart`: run, task, attempt, start time, experiment fingerprint, build digest, reserved USD, PID) with create-exclusive semantics and directory `fsync`;
3. only then start the task. If step 2 fails, the task does not start and the run stops with `StorageFailed`;
4. on completion, create `attempts/<task>.<n>.json` and settle the reservation.

**Recovery policy.** Whoever holds the run lock, the evaluator at start or `recover_interrupted` at web start-up, **reconciles**: every start without a terminal record becomes a terminal `Interrupted` attempt charged at its **full reservation** (`unreported_cost_usd`), marked incomplete. If an orphan has no recorded reservation and no current task ceiling exists to charge, reconciliation refuses (`StoreError::UncertainExpenditure`) and the operator must decide; nothing is guessed. Reconciliation writes with create-exclusive semantics and is idempotent.

**Tests.** `tests/recovery.rs`:

| Acceptance test | Test |
| --- | --- |
| 1 start persisted before the first request | `the_attempt_start_is_persisted_before_the_first_request` (the mock provider checks the directory when the request arrives) |
| 2 failed start prevents execution | `a_failed_start_record_prevents_any_provider_request` (fault injection; zero requests) |
| 3, 4, 5, 9 crash evidence, conservative recovery, no reset, idempotence | `a_killed_process_leaves_recoverable_evidence`: the test re-executes its own binary as a child, which starts a run against a provider that never answers; the parent waits until the request has been received, **kills the child (`SIGKILL`)**, then checks the start record, recovers ($1.00 charged), recovers again (no change), and resumes under a $1.50 cap: `BudgetExhausted` with zero requests, because $1.00 is already charged. With a larger cap the task re-runs as attempt 2. |
| 6 completed attempts settle | `the_attempt_start_is_…` (charged at usage, far below the $1 reservation) |
| 7 cancelled attempts keep their accounting | `an_aborted_attempt_keeps_its_accounting` |
| 8 no second claim | `an_active_attempt_cannot_be_claimed_twice` |
| 10 corrupt start fails safely | `a_corrupt_start_record_fails_safely` |

**Limitations.** Charging the full reservation over-states the spend of a crash that happened before any request; that is the conservative direction. Durability relies on the filesystem honouring `fsync`.

## R2-P2-01 — Temporary reservations can terminate a run

**Verification and reproduction.** The old stream cancelled a permanent `budget_hit` token when `spent + reserved + ceiling > cap`. The old test `concurrent_tasks_respect_the_run_cost_reservation` *asserted* that behaviour: run cap $1.50, task cap $1.00, three tasks costing $0.003 each, outcome `BudgetExhausted` after one task.

**Correction.** The runner is now a small dispatcher (a `FuturesUnordered` of at most `concurrency` tasks). Admission returns:

| Decision | Condition | Effect |
| --- | --- | --- |
| Admit | `spent + reserved + ceiling <= cap` | start, holding the reservation |
| Wait | it fits once reservations settle (`spent + ceiling <= cap`) | wait for the next completion |
| Unaffordable | `spent + ceiling > cap` | no further tasks; `BudgetExhausted` |

Settled spend only grows, so "unaffordable with nothing reserved" is permanent. Waiting is on task completions: no busy-waiting, no unbounded queue. Stop, abort and storage failures end a wait (they are branches of the same `select!`). Persistence-failure blocking is `StorageFailed`; uncertain expenditure blocks before any task starts (reconciliation, above).

**Tests.** `settled_reservations_admit_waiting_tasks` (peak concurrency 2, the third task starts only after a completion), `genuine_exhaustion_stops_new_tasks`, `stop_and_abort_end_a_wait_for_capacity`, `a_storage_failure_stops_admissions`, and the rewritten `reservations_serialize_tasks_and_waiting_is_not_exhaustion` in `tests/evaluation.rs` (now asserts `Completed`, three requests, peak concurrency 1). Unknown-cost policy: `unknown_prices_refuse_the_run_under_the_default_policy`, `store::an_unpriceable_interrupted_attempt_needs_the_operator`.

## R2-P2-02 — Attempt history and effective results can diverge

**Reproduction.** On `e6287bd`, the effective-result write was made to fail after the attempt was recorded: the history held the successful attempt, and the resume ran (and billed) the task again.

**Root cause.** Two individually atomic writes representing one fact.

**Correction.** The attempt history is the **only authority**. `tasks/<task>.json` is no longer written; `load_result` derives the effective result as the terminal attempt with the highest number. Runs from the previous version keep working: their `tasks/` file is read when a task has no attempt history, and it is checked against the history when both exist.

| Case | Rule |
| --- | --- |
| Successful, failed, cancelled attempts | terminal records; the latest is effective; failed, cancelled and interrupted ones are re-run on resume |
| Interrupted | a start without a terminal record, reconciled into `Interrupted` (charged) |
| In progress | a start record while the run lock is held by its executor |
| Multiple attempts | all kept; each counted exactly once in spend |
| Legacy | effective file used when no history exists |
| Conflicts | a record whose task or attempt number disagrees with its file name, or a legacy file claiming a later attempt than the history: `StoreError::Conflict`, never silently resolved |

**Tests.** `the_history_decides_the_effective_result` (stale legacy failure beside a successful attempt 2: no re-run, both attempts visible, spend counted once, submission uses attempt 2, repeated reads stable) and `conflicting_records_are_errors`.

## R2-P2-03 — Recovery check-before-lock race

**Verification.** `recover_interrupted` filtered on the manifest it had listed, took the lock, and set `Interrupted` without re-reading. Not reproduced on the old code: forcing the interleaving needs a hook inside the function.

**Correction.** `RunStore::recover_run` takes the lock, re-reads the manifest, and acts only if it is still `Running`; it reconciles unfinished attempts under the same lock. The other consequential transitions already take the lock before reading (`Evaluator::run`, `submission::submit`).

**Test.** `store::recovery_revalidates_the_status_under_the_lock`: recovery observes `Running` while another store instance holds the lock; the "executor" completes and releases; recovery then runs on its stale observation and leaves `Completed` alone. An abandoned `Running` run is still recovered. `recovery_under_a_storage_fault_changes_nothing` covers a fault during recovery.

## R2-P2-04 — Critical storage errors must fail closed

**Verification and reproduction.** `sync_dir` ignored errors; `load_attempts` and `load_submissions` used `if let Ok(entries)`, so an unreadable directory read as empty (reproduced: `Ok([])`). Related defect, also reproduced: `submit` consulted only the **latest** submission record, so after `[Uncertain, Rejected]` a new POST went out without acknowledging attempt 1.

**Correction.**

* `list_dir`: only `NotFound` means "no records"; any other error is returned. `sync_dir` returns errors, so a create or replace is reported only once its directory entry is durable.
* Submission: the whole history decides. The **blocking** attempt is the latest one that may have been recorded; an override must name exactly it and is recorded on the attempt it authorised (one approval, one request, never standing permission). An unreadable history or a non-durable `Pending` record means no POST.
* If the outcome cannot be written after the POST, `SubmissionError::OutcomeNotRecorded` reports what the server said, and the durable `Pending` record keeps the attempt visible and blocking.
* Definitive rejection follows the API's own schema (checked 2026-11-27): only **400, 404 and 422** are documented for `POST /submit`. Other 4xx (a proxy's 401/403, 408, 429) are now `Uncertain`; before, every 4xx counted as "not recorded".
* Fault injection: `RunStore::faults()` arms named failure points (`attempt-start`, `attempt-record`, `list-attempts`, `list-submissions`, `submission-create`, `submission-update`, `manifest-write`), because permission-based tests are unreliable (root ignores them).

**Tests.** `an_unreadable_attempt_directory_stops_the_run_before_any_work` (file-in-place-of-directory and fault injection), `an_unreadable_submission_history_prevents_submission`, `no_post_without_a_durable_pending_record`, `a_lost_outcome_write_keeps_the_attempt_pending_and_reports_it`, `an_uncertain_attempt_stays_blocking_after_a_rejected_retry` (the reproduction scenario; also proves the override is scoped and single-use), `an_undocumented_client_error_is_uncertain`, `store::recovery_under_a_storage_fault_changes_nothing`; normal operation is the rest of the suite.

**Filesystem assumptions** (also in the store's module docs): a local POSIX filesystem; honest `fsync`; `flock` advisory locks enforced (not guaranteed on network filesystems); `link(2)` for create-exclusive publication.

## R2-P2-05 — Experiment identity and build provenance

**Verification.** Secondary-service prices and model prices were not in the fingerprint, though they now decide admission. Build identity was the Git commit, `unknown` in Docker builds (no `.git`), and "dirty" was a hint, not proof of content.

**Correction.**

* The fingerprint now includes `prices`: the model's catalog prices and the operator's per-call service prices. Changing one is a different experiment (resume refused with `prices` named). Credentials, concurrency, the run cap and the data directory remain outside it.
* `src/provenance.rs`, compiled into `build.rs` too, digests every build input (`Cargo.toml`, `Cargo.lock`, `build.rs`, `src/**`, `templates/**`), excluding hidden files, editor backups, credentials, data, docs, tests and `target/`. It needs no `.git`, so a Docker build and a local build of the same sources share it. The Git commit and `rustc -V` are recorded beside it.
* Source compatibility on resume is decided by the content digest (commit rule only for records without one). An allowed change is recorded in `resumes`, and **every attempt** carries `provenance` (fingerprint, commit, content digest), as does its start record. Submission candidates list the build digests their answers came from.

**Tests.** `provenance::{identical_inputs_give_identical_digests, every_build_input_is_covered, credentials_artifacts_and_unrelated_files_are_excluded, no_git_metadata_is_needed}`, `a_secondary_service_price_change_is_a_different_experiment`, `attempts_and_candidates_carry_build_provenance`, the existing credential-rotation and source-change tests.

**Limitations.** A content digest is not a reproducible build: the same digest and toolchain do not prove bit-identical binaries, and model behaviour is not reproducible at all. The question-set identity remains per run (`manifest.benchmark`), not part of the fingerprint.

## R2-S06 — Dependency licensing (owner decision: keep Apache-2.0)

**Verification.** In `Cargo.lock`, `evalexpr` 14.0.0 declared `AGPL-3.0-only` and `shakmaty` 0.30.3 declared `GPL-3.0-or-later` (crate metadata, checked with `cargo info`). The earlier `deny.toml` exceptions allowed them but did not make an Apache-2.0-only distribution of the binary compliant.

**Calculator.** Candidates: `fasteval` 0.2.4 (MIT; last release 2020-01), `meval` 0.2.0 (Unlicense/MIT; last release 2018-09). Both are unmaintained, and neither offers exact integers. The calculator's language is small, so `src/tools/calculator.rs` now has its own closed parser: numbers, `+ - * / % ^`, parentheses, 20 named functions, `pi` and `e`; no variables, assignment, strings or loops. Exact 128-bit integers (overflow is an error), floats for decimals; at most 2,000 characters and 64 nesting levels. Two deliberate behaviour changes, both corrections: `7 / 2` is now `3.5` (evalexpr truncated to `3`, a trap for an agent), and integer powers are exact (`2^10` is `1024`, not `1024.0`). New tests cover numeric correctness, precision, precedence, associativity, explicit errors (division by zero, overflow, domain, unknown names, malformed input) and nesting bounds.

**Chess.** Candidates: `cozy-chess` 0.3.4 (MIT, 2024-04; FEN parsing with legality validation, legal moves including castling, en passant and promotion, check detection) and `chess` 3.2.0 (MIT, 2021-03, older). Chosen: `cozy-chess` (`=0.3.4`, pinned; one dependency, `cozy-chess-types`, MIT). SAN naming and the mate-in-two search are this crate's own code (no copyleft code consulted or copied). The search now has a node budget (2 million positions) and reports `search_complete`; the 218-move worst case completes in about 7 seconds in a debug build. New tests cover invalid and impossible positions, the 20 opening moves, castling (and castling through check), en passant, promotion, disambiguation by file and rank, check evasion, stalemate, mates in one and two, determinism and the bounded search.

**Licence policy.**

* `deny.toml`: no exceptions; `cargo deny check` reports `licenses ok`. The packages that appear in `cargo metadata` with unusual licences are not in the resolved graph (`option-ext`, MPL-2.0; `libfuzzer-sys`, NCSA) or are a choice that includes MIT (`r-efi`, UEFI targets only).
* `LICENSE`: the official Apache-2.0 text (SHA-256 `cfc7749b…3d30`, from apache.org).
* `THIRD-PARTY-NOTICES.txt`: generated by `scripts/third-party-notices.py` from `Cargo.lock` for the Docker targets: 416 crates, their declared licences, and every distinct licence text they ship (248), plus the Python WebAssembly interpreter's components (CPython 3.12.0 under the PSF licence, wasi-libc, zlib, SQLite, bzip2, libuuid, VMware's Apache-2.0 build scripts). 23 crates publish no licence file; their upstream texts are in `licenses/` with sources listed in `licenses/README.md`. Three (`pdf-extract`, `adobe-cmap-parser`, `type1-encoding-parser`) declare MIT, but their repositories publish no licence file anywhere; they get the standard MIT text naming their crate authors, and this is labelled in the notices.
* `scripts/check.sh` fails if the notices file is stale. The Docker image installs `LICENSE` and the notices in `/usr/share/doc/gaia-agent/`.

This is dependency-policy verification, not legal advice.

## Targeted secondary checks

**R2-SEC-1 Redaction.** Reviewed paths: fallback errors (redacted), source provenance (**not redacted: fixed**), tool URLs and queries in the trace (redacted), partial responses (final message redacted), secondary-provider errors (trace redacted; the result `error` field is now redacted too), raw and normalised answers (quarantined, never rewritten: S-01), evaluation exports (`results --json` prints the stored, already-redacted records). Test: `protected_values_in_queries_urls_and_errors_are_redacted`, which fails without the fix (verified).

**R2-SEC-2 Legacy spreadsheets.** The course questions use only `.xlsx` (see [01](01-research.md)). `xls`, `xlsb` and `ods` are now refused with an explicit message, instead of being read as whole ranges. Remaining limitations: a parser thread that outlives its timeout cannot be killed, and per-parser memory is not capped.

**R2-SEC-3 Submission URL.** The default `AGENT_CODE_URL` ends in `/tree/main`, which still holds the course template until a merge. The candidate now records `source_sha256s` and `agent_code_pins_source`; the dry run prints the evaluated commit and warns unless the URL is `…/tree/<commit>` for that commit. Setting it is an owner action at submission time. The real endpoint was not contacted.

## R2-SMOKE — Synthetic live-provider checks

`gaia-agent smoke --capability <name>` (CLI only; the web app does not expose it). Capabilities: `calculator`, `chess`, `document`, `python` (offline); `web-fetch`, `wikipedia` (public network, free); `completion`, `tool-calling`, `vision` (model); `search`, `transcription`, `video` (secondary services). `all` runs everything but `video`. Each check goes through the production code path (the same `GaiaAgent`, governor, ledger, tools and service clients) with synthetic inputs: a sum, `17 × 23`, a generated PNG of a red square, a generated one-second tone, example.com, a 2020 Wikipedia revision, and the public 2005 video "Me at the zoo". It reports provider and model, required configuration, whether credentials are present, the expected shape, the result, duration, tokens and estimated cost.

**Paid checks need `--max-cost-usd`**: model checks run under a task ledger capped at what is left of that envelope; secondary checks need a configured per-call price that fits in it. Without an envelope they are reported as `skipped_no_budget`; without credentials, `not_configured` (unverified). Reports are saved to `DATA_DIR/smoke/`.

Executed in this pass (no credentials available): `calculator`, `chess`, `document`, `python` passed (offline); `web-fetch` (example.com) and `wikipedia` (revision 931696181 of 2019-12-20) **passed live**; `completion`, `search` and `video` were correctly reported `not_configured`. No paid check was run.

## R2-PLAN — Benchmark plan

The previous plan picked a video question for the three-question run although only Anthropic and Tavily keys were planned. [13](13-benchmark-results.md) now has stages A–G, each gated on the capabilities actually verified at the stage before, and a selection policy that only picks questions whose required capabilities passed their smoke check.

## Deliberate test changes

| Test (before) | Change | Why |
| --- | --- | --- |
| `concurrent_tasks_respect_the_run_cost_reservation` | renamed; now expects `Completed` with peak concurrency 1 | it encoded R2-P2-01 |
| `resume_reruns_failures_…` | the failed attempt's charge includes its unreported request | R2-P1-01: unreported usage is charged |
| `a_storage_failure_stops_the_run_…` | fault injection instead of a file over `attempts/`, and the lost attempt is now visible as `Interrupted` | that trick now fails closed before any work, which a new test asserts |
| `corrupt_records_are_errors_…`, `a_changed_answer_invalidates_the_approval` | use attempt records instead of `tasks/` files | R2-P2-02: the history is the authority |
| `a_source_change_needs_explicit_permission_…` | edits the content digest instead of the commit | R2-P2-05 |
| calculator `2^10`, `7 / 2` | `1024`, `3.5` | corrected semantics (R2-S06) |

## Validation

Recorded in [11](11-testing.md#second-review-baseline): 215 tests, 0 failed, 0 ignored, on macOS arm64 (`scripts/check.sh`, exit 0) and in a Linux arm64 container; the Linux amd64 status is recorded there as well.

## Disposition by consequence

| Blocks | Items | State |
| --- | --- | --- |
| Safe live execution | R2-P1-01, R2-P1-02, R2-P2-01, R2-P2-04 | fixed |
| Public deployment | R2-S06 (licence), R2-SEC-2 | fixed |
| Official submission | R2-P2-04 (submission history), R2-SEC-3 (pinned URL: owner sets it), R2-P2-05 | fixed |
| Deferred improvements | parser memory caps, multi-host storage, idempotent remote submission (needs the API) | [16](16-limitations-and-roadmap.md) |
