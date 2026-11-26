# 18 — Lessons from the independent review

The first version of this agent was built around the rule *deterministic by default, probabilistic where necessary*. It passed every test it had. An independent reviewer still found defects in exactly the parts that were supposed to be deterministic: budgets, cancellation, submission and persistence.

That is the central lesson of this chapter. **Deterministic code does not, by being deterministic, provide reliable guarantees.** A guarantee has to be stated, given a scope and a lifetime, made atomic where state is shared, and backed by evidence. Each section below takes one finding and treats it as an engineering lesson:

1. what was built;
2. what was wrong;
3. how it would fail;
4. what replaced it;
5. the test;
6. what remains;
7. how the lesson carries over to other agents.

The tracker with the formal dispositions is [17](17-independent-review-and-remediation.md).

---

## 1. Budgets need explicit lifetimes and scopes

**Original.** `GaiaAgent::solve` created the governor, the object that counts tool calls and tokens, inside its retry loop:

```rust
loop {
    attempts += 1;
    let governor = Governor::new(limits.clone(), ..);   // fresh counters
    let outcome = self.run_once(question, task.clone(), governor.clone()).await;
    ...
}
```

**Defect.** A limit is only meaningful relative to a scope: "30 tool calls *per what*?" The code's answer was "per Rust object", and the object lived for one attempt. Nobody had decided that 30 calls was a per-attempt limit. It became one by accident.

**Failure scenario.**
1. The model makes 28 tool calls.
2. The provider returns 503.
3. The retry starts a new governor and the model makes 28 more.
4. The bill doubles while the configuration promises 30.

**Correction.** The budget model now names three scopes (`src/agent/budget.rs`). Run spend lives in the evaluator's ledger. Task limits live in one governor created before the retry loop. Only the conversation-local heuristics (duplicate-call detection, format retries) reset per attempt, through an explicit `begin_attempt`. The decision is now visible in code, not implied by where a `let` statement happens to sit.

**Tests.** `a_transient_failure_cannot_reset_the_tool_budget`, `a_transient_failure_cannot_reset_token_usage`.

**Trade-off.** A retry starts a new conversation, so the model may want to repeat earlier tool calls, and those now count against the shared budget. The page cache (per task) makes repeats cheap, and duplicate detection resets so they are not refused outright.

**In general.** For every limit, write down *what* it counts, *where* the counter lives and *when* it resets. If the answer to "when does it reset?" is "whenever the object is recreated", you have not decided yet.

## 2. Retries can quietly violate correct-looking limits

**Original.** Each attempt ran under `timeout(task_timeout, run)`. A transient failure slept `5 s × attempt` and tried again. The forced answer then ran under its own `timeout(120 s)`.

**Defect.** Every individual timeout was right, but they were never added up. With `task_timeout = 600 s` and one retry, the real worst case was 600 + 5 + 600 + 120 seconds.

**Failure scenario.** A slow provider plus one 503 makes a "10-minute" task run 22 minutes. With concurrency, that delays the run and holds capacity the operator thought was free.

**Correction.** One absolute deadline (`TaskControl::deadline`) is computed *before* the attachment download. Every phase uses `timeout_at` against it. A retry is skipped if its back-off does not fit, and the forced answer has a reserve carved out of the same envelope instead of a separate clock.

**Test.** `retries_cannot_exceed_the_task_deadline`: three retryable errors and three permitted retries, yet the task ends before its four-second deadline with "no time left before the deadline to retry".

**Trade-off.** A task that could have succeeded on a late retry is now marked `Failed`. That is the point of a deadline.

**In general.** Relative timeouts compose by addition; absolute deadlines compose by `min`. Use absolute deadlines for anything with an end-to-end promise.

**A twist found while verifying.** The retry loop was effectively dead. Rig 0.47 reports provider failures as `PromptError::Report`, and our `is_transient` only recognised `PromptError::Provider`, so nothing was ever retried. Both bugs had to be fixed together: fixing only the classification would have *activated* the budget-reset bug. Read your framework's error types before writing a classifier, and test the retry path with a genuinely retryable error.

## 3. Cancellation is not the same as stopping external work

**Original.** The evaluator raced each task against the cancellation token:

```rust
let result = tokio::select! {
    result = self.solve(&question) => result,
    () = cancel.cancelled() => return None,
};
```

The CLI said: "Cancelling: running tasks finish, no new tasks start."

**Defect.** Three problems in one statement:
- `select!` *drops* the losing future, so running tasks did not finish: the message was false.
- Dropping a future discards its state, including the token usage of requests already sent.
- Dropping the future does not stop the remote provider, which may complete and bill the request, nor a `spawn_blocking` thread, which keeps running.

**Failure scenario.**
1. The operator presses Ctrl-C during a long run.
2. Four requests in flight are billed, but their usage is lost.
3. The run's estimated spend is too low.
4. On resume those tasks are re-run and billed again.
5. Meanwhile a Python sandbox thread keeps a 256 MiB interpreter alive for 30 more seconds.

**Correction.**
- **Two explicit semantics.** *Stop* means no new tasks; running ones finish and are saved. *Abort* means interrupt now.
- **Abort reaches inside.** It is handled inside `solve_with` at each await point, so the governor can *settle* in-flight requests as "usage unknown" before the task returns a `Cancelled` result, which is then saved.
- **Blocking work.** The sandbox's drop guard sets a flag its epoch callback checks every 50 ms.

**Tests.**
- `abort_during_pending_model_requests_saves_both_tasks`, against a deliberately slow mock provider speaking the real Anthropic wire format.
- `abort_during_a_tool_call_saves_the_partial_trace`.
- `cancelling_the_future_stops_the_computation`.

**Trade-off.**
- Local cancellation can never prove that remote work stopped. The application now *says so* (`requests_without_usage`) instead of assuming free.
- Parser threads still cannot be interrupted, only bounded.

**In general.** For each await point, ask what is already happening elsewhere that your local cancellation does not reach. In a Rust async program, "dropping a future" and "stopping the operation" are different things unless you make them the same.

## 4. Atomicity matters more than checking conditions

**Original.**

```rust
if let Some(existing) = store.load_submission(run_id)? && existing.state != Failed && !force {
    return Err(AlreadySubmitted { .. });
}
store.save_submission(run_id, &pending)?;   // then POST
```

**Defect.** The check and the write are two operations. Between them, another submitter (a second browser tab, the CLI in another terminal) can perform the same check, and both proceed to POST.

**Failure scenario.** The operator clicks Submit in the web UI and, impatient, also runs `gaia-agent submit --confirm`. Both see "no submission yet", both POST, and the leaderboard receives two submissions.

**Correction.** Acquisition is now one atomic operation that cannot succeed twice:
- Write the Pending record to a unique temporary file, then `hard_link` it to `submissions/<n>.json`. The operating system refuses the link if the name exists, so exactly one writer wins, across threads and processes.
- An OS advisory lock on the run (`flock`) additionally serialises submission against evaluation.

**Test.** `simultaneous_submissions_produce_at_most_one_post`: eight concurrent submitters, half through a second store instance, give exactly one POST.

**What I could not do: reproduce the original race.** In 40 attempts with two threads it never fired, because the window was microseconds wide. That is precisely why such bugs ship. **A race you cannot reproduce is not a race you do not have.** Reasoning about the interleavings found it; a test that hammers the *new* mechanism proves the fix.

**In general.** Look for "if not exists, then create" and "if allowed, then do" on shared state. Replace each with a primitive that does both at once: create-exclusive, compare-and-swap, a database transaction or a lock held across both.

## 5. Local state cannot guarantee exactly-once remote execution

**Original.** A timeout was recorded as `Uncertain`, which was good. An HTTP 500 was recorded as `Failed`, meaning "not recorded; free to retry".

**Defect.** The scoring API documents 500 as "Server error (e.g., failed to update dataset)". A server can fail *after* writing the leaderboard. A 500 does not prove the submission was not counted.

**Correction.** Outcomes are classified by **what they prove**:
- *Not sent:* the connection was never established.
- *Rejected:* a 4xx, which per the contract means not processed.
- *Uncertain:* everything else that is not a readable success.

Only the first two allow another attempt without ceremony. After *Uncertain* or *Pending* (a crash mid-flight), the operator must name the previous attempt to override it, and the override is recorded.

**The honest guarantee.** Without an idempotency key in the remote API, *exactly-once* is impossible. No amount of local care can tell "the server never saw it" from "the server processed it and the reply was lost". What the application can promise is narrower and true: it never *acquires* the right to submit twice for one decision, and it never repeats an uncertain request on its own.

**Tests.** `a_server_error_is_uncertain`, `a_malformed_success_response_is_uncertain`, `an_unreachable_server_is_not_sent`, `a_pending_record_survives_interruption`.

**In general.** For every side effect, write a table of failure modes and what each proves about the remote state. Default to "unknown". If you control the API, add an idempotency key; that turns "unknown" into "safe to retry".

## 6. Experiment identity matters

**Original.** A run's manifest recorded the settings at creation. `resume` executed the remaining tasks with whatever configuration the process had *now*.

**Defect.** Change the model, a prompt, the tool set or a limit between `evaluate` and `resume`, and the run silently becomes two experiments under one label. The manifest still claims the original configuration.

**Failure scenario.**
1. Run 10 of 20 tasks with Sonnet; the cost cap stops the run.
2. Raise the cap and switch to Opus "to finish".
3. Resume.
4. The report says "Sonnet, 45%", which describes no experiment that ever happened.

**Correction.** An `Experiment` record:
- hashes everything that changes what a task does: model, generation settings, prompts, tools and their configuration, per-task limits, the integrity policy, and app and Rig versions;
- is fixed at first execution;
- gives the fingerprint that every resume compares. A mismatch is refused, listing the differing components.
- A different source revision with an identical fingerprint needs an explicit `--allow-source-change`, recorded in the manifest.
- Rotating a key changes nothing, and no key is ever recorded.

**Tests.** `resume_refuses_a_different_model_prompt_or_toolset`, `rotating_a_credential_neither_changes_nor_exposes_the_identity`.

**Trade-off.** A deliberate mixed experiment now takes a new run, which is what it always should have been.

**In general.** Separate *identity* (what makes results comparable) from *operation* (how they were produced: concurrency, credentials, paths). Record identity as a hash you compare, not just a description you display.

## 7. Observability must preserve failed attempts

**Original.** `tasks/<task>.json` held the latest result. A resume that re-ran a failed task overwrote the failure, and the run's spend summed only the current results.

**Defect.** The record kept the *outcome* and discarded the *history*, but cost, reliability and debugging all depend on history. Failed attempts cost money and are often the most informative.

**Correction.**
- Every executed attempt is written append-only to `attempts/<task>.<n>.json` (create-exclusive, never overwritten) *before* the effective result is replaced.
- Summaries take spend from all attempts and outcomes from the effective ones.
- The trace gained `AttemptStarted`, `UsageUnknown`, `PolicyDenied` and `Cancelled` events, so a reader can see *why* something stopped.

**Tests.** `resume_reruns_failures_and_keeps_attempt_history_and_spend`.

**In general.** In an evaluation system, treat attempts as events and results as a view over them. Never let a view overwrite its own source.

## 8. Unicode handling can break simple code

**Original.**

```rust
let lower = output.to_lowercase();
let start = lower.rfind("final answer")?;
let rest = &output[start + "final answer".len()..];   // offset from `lower`, applied to `output`
```

**Defect.** `to_lowercase` is not length-preserving in bytes. `İ` (2 bytes) lowercases to `i̇` (3 bytes), so an offset in `lower` points somewhere else in `output`, possibly into the middle of a character, and Rust panics.

**Failure scenario.** A model explains an answer about Istanbul (*İstanbul*) and ends with `FINAL ANSWER: ...`. The extractor panics, and the whole evaluation task crashes on a correct answer. This was reproduced on the original code.

**Correction.**
- Never carry an offset between two differently transformed strings.
- The marker is matched in place on each line, with an ASCII-only case-insensitive comparison of the first 12 bytes, which is safe because the marker itself is ASCII.
- The protocol was tightened at the same time: markers must start a line, several conflicting markers are ambiguous, and an empty marker is distinct from a missing one.

**Tests.**
- Turkish dotted capitals, German sharp s, Greek sigma, combining accents and CJK text.
- Adversarial markers: BOM, RTL override, NUL.
- A generated check over 5,000 strings that extraction never panics and always returns a substring of its input.

**In general.** Treat every `&s[i..j]` where `i` came from a different string as a bug until proven otherwise. Prefer matching and slicing on the same string, or iterate over `char_indices`.

## 9. Security claims require evidence

**Original.** The documentation described sandbox isolation in confident terms. The five tests that would have verified it had not run in the original development session, and the docs said so, but the *design* was also wrong: the shared epoch.

**Defect.** Two separate failures:
- **Unverified.** The tests had not run, so the claim lacked evidence.
- **Incorrect.** The concurrency model was wrong in a way the existing tests could not detect, because they never ran two interpreters at once.

**Failure scenario.** Two tasks use `run_python` concurrently. One loops until its 30 s limit. The other, a legitimate 2 s computation started 28 s later, is killed 2 s in with "wall-time limit reached". Reproduced.

**Correction.**
- A per-store deadline callback with a shared ticker (P1-03).
- New tests for concurrency, cancellation, recovery, path traversal and output limits.
- Every sandbox test was run on macOS and in Linux.
- `REQUIRE_PYTHON_SANDBOX=1` turns "interpreter missing, test skipped" into a failure in the quality-gate script, so a green run cannot silently mean "nothing was checked".

**In general.**
- A security property needs a test that *would fail* if the property did not hold. Ask whether the test ever ran, and whether it exercised the conditions under which the property matters (concurrency, cancellation, hostile input).
- "Skipped" must never look like "passed".

## 10. A missing privileged tool does not mean a missing capability

**Original.** The GAIA client (questions, other tasks' attachments, submission) was never registered as a model tool. The documentation concluded that the agent could not reach other tasks.

**Defect.** The model had `fetch_url`, a general HTTP GET. `https://agents-course-unit4-scoring.hf.space/files/<other task id>` is a public URL on port 443, so the SSRF filter (built for *private* networks) had no reason to refuse it. The privilege was gone; the capability was not.

**Failure scenario.** A web page, or a confused model, leads the agent to the scoring host. It downloads another task's attachment, or explores the API. Nothing malicious is required.

**Correction.** Capabilities are now checked by *effect*, not by *tool*. The integrity policy is applied inside the shared HTTP client, for every tool and every redirect hop. The configured scoring origin, the course host and all `*.hf.space` apps are unreachable from research tools.

**Test.** `redirects_to_the_scoring_api_are_denied` points the policy at a mock "scoring" server and confirms it receives **zero** requests, directly or through a redirect.

**In general.** List the *effects* you want to prevent, not the *tools* you want to withhold. Then check each general-purpose capability (HTTP, shell, file access, code execution) against that list. General tools subsume specific ones.

## 11. Benchmark integrity needs both instructions and deterministic controls

**Original.** The development brief forbade answer keys, dumps, other students' solutions and scoring exploits, but that brief bound the *developer*. The runtime prompt said nothing, and nothing in code enforced it.

**Defect.** The rules that make a benchmark result meaningful were not part of the system being evaluated.

**Correction.**
- **Instruction layer** (probabilistic, but it shapes intent): a benchmark-integrity section in the preamble. It explains what not to look for and asks for decomposed research queries, which are better research anyway.
- **Enforcement layer** (deterministic):
  - URL and redirect rules;
  - refusal of answer-hunting queries and of queries that paste long stretches of the question;
  - withholding of search results that point at benchmark material.
- **Evidence layer:** every source read is recorded, and every refusal is a `PolicyDenied` trace event, for after-the-fact contamination review.

**Tests.** `prompt_injection_cannot_disable_the_controls`: a page claims the policy is disabled; the scripted model obeys; the tool still refuses. `prohibited_search_results_are_withheld`.

**What remains.**
- The open web cannot be classified perfectly. A post discussing a question under an innocuous URL passes.
- This is why the three layers exist together. Instructions reduce how often the agent goes looking, enforcement closes the routes that can be named, and provenance lets a human check the rest.

**In general.** When a constraint matters, express it three times: as an instruction (to shape behaviour), as code (to bound it) and as a record (to audit it). Each layer covers the others' blind spots.

---

## The meta-lesson: where deterministic guarantees actually come from

| Property | Comes from | Not from |
| --- | --- | --- |
| Deterministic computation | pure functions (calculator, normaliser, policy checks) | the language being "safe" |
| Deterministic policy enforcement | the check sitting on the only path (resolver, HTTP client, governor) | the check existing somewhere |
| Atomic state transitions | a primitive that cannot succeed twice (exclusive create, lock, CAS) | a check followed by a write |
| Durable state | `fsync` and directory sync, on a filesystem that honours them | `rename` alone |
| Concurrency safety | reasoning about interleavings, plus tests that run things concurrently | single-threaded tests passing |
| Reproducibility | a recorded, compared identity | a recorded description |
| External side effects | a classification of outcomes by what they prove | optimism |
| Answer quality | **nothing deterministic**: models, sources, evaluation | — |

Deterministic orchestration bounds *what can happen*. It does not decide *what will happen*, and it is only as trustworthy as its own implementation. That implementation can contain races, wrong assumptions and plain bugs like any other code. The rule *deterministic by default* is the start of an engineering obligation, not a substitute for one.
