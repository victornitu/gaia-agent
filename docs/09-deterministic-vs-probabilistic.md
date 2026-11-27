# 09 — Deterministic vs probabilistic design

> **Deterministic by default, probabilistic where necessary.**

A language model is a probabilistic component: the same input can produce different outputs, its outputs can be wrong in fluent language, and its behaviour can be steered by its inputs (including text an attacker wrote). Code is deterministic: the same input gives the same output, and its failure modes can be enumerated and tested.

The design rule is to give each responsibility to the component whose failure modes we can best afford.

**A system with deterministic orchestration is still not deterministic.** Two evaluations of this agent can answer differently, because the model samples and the web changes. What the deterministic layer guarantees is the *envelope*: what can happen (which actions exist), how much (budgets), what is recorded (traces) and what leaves the system (validated, explicitly authorised submissions). It cannot guarantee *which* answer comes out.

## Responsibility matrix

Who owns each responsibility, and why. "D" is deterministic code, "P" a probabilistic model.

| Responsibility | Owner | Nature | If the LLM owned it | If rigid code owned it |
| --- | --- | --- | --- | --- |
| Understand the question | model | P | — | Regex parsing of free-form questions fails on paraphrase |
| Plan steps, choose tools | model (Rig loop) | P | — | A fixed pipeline cannot follow evidence |
| Tool argument validation | Rig + serde + tools | D | Malformed URLs and dates reach the network | — |
| Which URLs may be reached | `SafeHttp` + `IntegrityPolicy` | D | The model could be talked into fetching internal hosts or the scoring API | — |
| Read Wikipedia as of a date | tool | D | Guessing what the page said in 2022 | — |
| Read the page, pick evidence | model | P | — | Brittle scraping per site |
| Arithmetic, dates, sorting | calculator / Python | D | Off-by-one and rounding errors | — |
| Spreadsheet, PDF, DOCX parsing | `attachments` | D | Hallucinated cells | — |
| Chess legality, forced mate | `chess_analysis` | D | Illegal "winning" moves | — |
| Image reading, speech, video | model / Whisper / Gemini | P | — | No general deterministic alternative |
| Code execution | WASI sandbox | D boundary | Running code on the host | — |
| Budgets and deadlines | governor, `TaskControl`, runner ledger | D | "I'll be brief" is not a limit | — |
| Combining evidence into an answer | model | P | — | — |
| Answer protocol and normalisation | model writes, code checks | Mixed | The model may "improve" an answer | Code cannot answer |
| Persistence, resume, experiment identity | `RunStore`, `Experiment` | D | — | — |
| Authentication, authorization | OIDC library, `is_admin` | D | "The user says they are the owner" | — |
| Submission | `submission.rs` + a human | D + human | Prompt injection could submit | — |
| Secrets and answer visibility | `Secret`, `Redactor`, admin-only pages | D | Keys echoed into traces | — |

## Guarantee register

Every guarantee the application claims, stated precisely. "Exact" means the code enforces it before anything happens; "approximate" means it is enforced on projections or measurements that can be wrong; "none" means nothing deterministic can promise it. Revised after the [first independent review](17-independent-review-and-remediation.md), which found several earlier claims stronger than the code, and again after the [second](19-second-independent-review.md) (G5, G7–G9, G11–G16, G18 and the new G21–G23).

| # | Property promised | Enforced by | Holds under these assumptions | Invalidated by | Evidence | Outside the application's control |
| --- | --- | --- | --- | --- | --- | --- |
| G1 | The model can call only the registered tools, with arguments of their declared types | Rig dispatch, serde | Rig 0.47.1 behaves as its source reads | a Rig bug | `invalid_tool_arguments_are_reported_to_the_model` | — |
| G2 | Model-directed HTTP reaches only public addresses on ports 80/443/8080, never a private range, on every redirect hop | `validate_url`, `PublicOnlyResolver` (the only resolver), redirect policy, `no_proxy` | DNS answers are filtered in the resolver that supplies connect addresses | another HTTP client used for model-chosen URLs | `net::tests`, `ssrf_attempts_from_the_model_are_refused` | — |
| G3 | Model-directed HTTP never reaches the scoring API, `*.hf.space` apps, or URLs recognisably about benchmark answers | `IntegrityPolicy` in `SafeHttp::get_url` and in the redirect policy; search query and result filters | the patterns in `integrity.rs` | a page about answers under an innocuous URL (classification is impossible in general) | `tests/integrity.rs`, `integrity::tests` | content of arbitrary web pages; the search provider sees queries |
| G4 | Credential-bearing API calls never follow redirects | `SafeHttp::api_client` (`Policy::none()`) | search calls use it | a new service using `client` instead | `search_credentials_are_not_forwarded_on_redirect` | providers' own infrastructure |
| G5 | Per task: at most `max_tool_calls` tool calls, `max_model_calls` model requests (forced answer included), `max_*_calls` secondary-service calls, `task_retries + 1` conversations | one `Governor` and one `TaskLedger` per task | — | — | `tests/budget.rs`, `budget::invocation_limits_hold_independently_of_money` | — |
| G6 | A task ends by its deadline (download, attempts, back-off, forced answer) | `TaskControl::deadline` and `timeout_at` everywhere; retries skipped if they cannot fit | the async runtime is not starved; blocking parsers are bounded separately | a blocking call outside `spawn_blocking` | `retries_cannot_exceed_the_task_deadline`, `slow_tools_hit_the_task_timeout` | provider latency |
| G7 | Per-task tokens stay within their cap, and the **combined** estimated cost of every billable operation (model requests, forced answer, search, transcription, video) stays within the task cap | governor projections for tokens; one `TaskLedger` admitting every operation under one lock, holding in-flight reservations and a forced-answer reserve; unreported usage charged at its projection | projections are reasonable (4 chars/token, full `max_tokens`); operator per-call prices are realistic | one response larger than projected (overshoot of at most one request) | `tests/ledger.rs`, `budget::concurrent_operations_cannot_reserve_the_same_capacity`, `the_forced_answer_respects_the_remaining_budget` | **approximate** |
| G8 | Run estimated spend stays within the run cap; temporary reservations make a task wait, never end the run | run ledger: settled charges of every attempt (interrupted ones at their full reservation) + reservations ≤ cap; admit / wait / unaffordable | each task stays within its ceiling (G7) | G7 overshoot; unpriced services under `allow` | `settled_reservations_admit_waiting_tasks`, `genuine_exhaustion_stops_new_tasks`, `resuming_preserves_previous_spend` | **real invoices**: only a provider-side spending limit is a hard financial bound |
| G9 | Unknown cost is never silently treated as zero: missing or partial usage is charged at its projection and flagged; under `refuse`, unpriced components are refused and a response with no usage stops further requests | `UNKNOWN_COST_POLICY=refuse` (default); `requests_without_usage`, `requests_with_partial_usage`, `unreported_cost_usd`; incomplete flags | — | the operator choosing `allow` (recorded, flagged) | `unknown_prices_are_refused_by_default`, `a_response_without_usage_stops_spending_under_refuse`, `partial_usage_is_charged_at_the_projection_and_flagged` | whether abandoned requests are billed |
| G10 | Python code cannot use the network, read host files other than its own task's `/data`, see environment secrets, exceed fuel, memory or output caps, or outlive its deadline or cancellation by more than a tick | WASI preview 1 capabilities; wasmtime fuel, `StoreLimits`, per-store epoch callback | wasmtime and the pinned interpreter behave as documented | a wasmtime or WASI escape | `sandbox::tests` (12), run on macOS and Linux | wasmtime itself |
| G11 | A run's results are one experiment, and every attempt names the build that produced it | `Experiment` fingerprint (prices included) compared on every execution; build-content digest compared, changes need explicit permission and are recorded; per-attempt `provenance` | everything comparability-relevant is in the fingerprint or the build inputs | a behaviour change outside the hashed inputs (for example, a provider silently updating a model) | `resume_refuses_a_different_model_prompt_or_toolset`, `a_secondary_service_price_change_is_a_different_experiment`, `provenance::tests` | provider-side model changes; bit-for-bit build reproducibility is **not** claimed |
| G12 | Every attempt that may have spent money is on record before it spends, even if the process dies; the attempt history is the only authority for task state | durable start record before any billable work; reconciliation of orphans at their full reservation; effective result derived from the history | `fsync` is honoured | storage failure (then G13) | `a_killed_process_leaves_recoverable_evidence`, `the_attempt_start_is_persisted_before_the_first_request`, `the_history_decides_the_effective_result` | — |
| G13 | A run is `Completed` only if every selected task has a persisted, non-cancelled, non-interrupted result; a storage failure, including an unreadable record or directory, stops new work and is reported | runner completeness check; `StorageFailed`; fail-closed `list_dir` | — | — | `a_storage_failure_stops_the_run_and_is_surfaced`, `an_unreadable_attempt_directory_stops_the_run_before_any_work` | — |
| G14 | Records are replaced atomically and never half-written; concurrent writers never corrupt a record; a write is reported only once its directory entry is durable | unique temporary + `fsync` + `rename` + directory `fsync` (errors propagate); `hard_link` for append-only records | a POSIX filesystem honouring `fsync` | power loss on a filesystem that ignores `fsync` | `concurrent_writers_never_produce_an_invalid_record` | the storage stack |
| G15 | One process at a time executes, recovers or submits a run, and each acts on state read under the lock | `flock` on `run.lock`; recovery re-reads the manifest under the lock | a local filesystem | network filesystems without lock support | `a_running_run_held_by_a_live_process_is_not_marked_interrupted`, `recovery_revalidates_the_status_under_the_lock` | — |
| G16 | At most one submission attempt is acquired per decision; nothing is sent unless the whole history is readable and a durable `Pending` record exists; an attempt that may have been recorded blocks later ones until acknowledged by number, one request at a time; the submitted payload is exactly the reviewed candidate | candidate digest; `flock`; `hard_link` exclusive record; whole-history check; outcome classification by the API's documented errors (400, 404, 422) | as G14–G15 | — | 16 submission tests in `tests/evaluation.rs` | **exactly-once delivery is impossible** without an idempotency key in the scoring API |
| G17 | Only administrators can start runs, see answers or submit, and every state change carries a session-bound CSRF token | OIDC (signature, iss, aud, exp, nonce, PKCE, state), `is_admin`, `verify_csrf` | Hugging Face's ID tokens carry `preferred_username` | an IdP compromise | `tests/oidc.rs` (mock IdP), `tests/web.rs` | the real Hugging Face flow (untested until deployed) |
| G18 | Credentials never appear in traces, errors, recorded sources, results or logs; answers never appear in operational logs; an answer containing a credential is withheld | `Secret`, `Redactor` (trace, errors, sources), quarantine in `finish`, log fields | the secret is configured or credential-shaped | a secret of unknown shape that the model echoes | `an_answer_containing_a_secret_is_quarantined`, `protected_values_in_queries_urls_and_errors_are_redacted`, `redact::tests` | — |
| G19 | Extraction never panics, and returns text that appears in the model's reply | line-oriented parser on the original string | — | — | `answer::tests` (generated cases included) | — |
| G20 | The answer is correct | **none** | — | — | only the official score | the model, the web, the benchmark |
| G21 | Calculator results are exact for integers (128-bit, overflow is an error) and IEEE-754 for decimals; evaluation is bounded (2,000 characters, 64 levels) and has no side effects | closed parser in `calculator.rs` | — | — | `calculator::tests` | — |
| G22 | Chess legality comes from a rules engine, not the model; the mate search is bounded | `cozy-chess` move generation; 2-million-node budget, `search_complete` flag | the FEN the model wrote is the real position | a wrong FEN transcription (probabilistic) | `chess::tests` | the vision model's transcription |
| G23 | The distributed binary and image contain no copyleft dependency, and ship the notices they owe | `cargo deny` with no licence exceptions; generated `THIRD-PARTY-NOTICES.txt` checked for staleness; both in the image | crate metadata declares licences truthfully | a mis-declared licence upstream | `cargo deny check`, `scripts/third-party-notices.py --check` | **not legal advice** |

### Kinds of determinism, kept apart

- **Deterministic computation:** same input, same output (calculator, normaliser, policy checks).
- **Deterministic policy enforcement:** a check on the only path to an effect (G2–G5).
- **Atomic state transitions:** a primitive that cannot succeed twice (G14–G16).
- **Durable state:** survives a crash, given `fsync` (G12–G14).
- **Concurrency safety:** correct under every interleaving (G10, G15, G16), shown by reasoning plus concurrent tests.
- **Reproducibility:** the same configuration is provably the same (G11). This does *not* mean the same output: models sample and the web changes.
- **External side-effect uncertainty:** some outcomes cannot be known locally (G8, G16).
- **Probabilistic answer quality:** G20.

### Why deterministic code can still fail its guarantees

The first version had all the right components and still broke four guarantees: budgets reset per retry, cancellation dropped work, submission acquisition was non-atomic, and the sandbox's concurrent deadlines interfered. None of these needed a model to go wrong. They were ordinary engineering errors: a counter in the wrong scope, timeouts that add up, check-then-act on shared state, an engine-wide mechanism used as if it were per call.

Determinism makes such errors *reproducible and testable*, but only if you test the conditions under which they occur: retries, concurrency, cancellation, failure. See [18](18-lessons-from-independent-review.md).

## Concrete boundaries in the code

1. **Tool arguments.** The model emits JSON, and Rig decodes it into `WikipediaArgs { action: WikiAction, as_of: Option<String>, .. }`. An unknown `action` never reaches our code. Inside, `as_of` is parsed by chrono, and the language code is checked against `[a-z-]{2,12}` before it becomes part of a hostname. *Probabilistic intent, deterministic execution.*
2. **The governor.** The model can ask for a 31st tool call; `on_dispatch` answers "budget reached" instead of running it. One governor serves the whole task, every attempt and the forced answer, so a retry cannot reset the count. The model's request is probabilistic; the refusal is not.
3. **Format retry.** The code checks the model's text for `FINAL ANSWER:`; if it is missing, the model is asked to fix it. The model fixes the format; the code decides whether it is fixed.
4. **Forced answer.** When limits stop the research, a deterministic decision ("we are out of budget") triggers one probabilistic step (summarise into an answer), but only if that step itself fits the remaining budget and deadline. The status `AnsweredAfterLimit` records that it happened.
5. **Submission.** Nothing the model produces can trigger a submission. No tool calls the scoring API, and general tools cannot reach it either (G3). The only path is a human approving a specific candidate digest.

## Where rigid code would be wrong

- **Question-type routing** ("if the question contains 'YouTube' then call X") is brittle, and it starts sliding towards per-question special-casing. The model chooses tools from their descriptions.
- **Extracting answers with regexes from pages** fails on the unbounded variety of phrasing and layout.
- **Aggressive answer normalisation** (e.g. "convert 'three' to 3") changes meaning: "write the digits in plain text unless specified" can go either way, so that decision stays with the model, which can read the question's instructions.

## Where the model would be wrong

- Arithmetic over 20 spreadsheet rows, date differences, and "is this chess move legal?".
- Remembering what Wikipedia said in 2022 (it cannot; it must read the revision).
- Deciding whether it may fetch an internal URL or the scoring API, whether to keep going after 30 tool calls, or whether to submit.
- Deciding whether a source is benchmark material it should not read: the model is told, and the code enforces what it can recognise.

## Transport is deterministic configuration; behaviour through it is not

Which protocol, endpoint, remote model id, credential, capabilities and prices apply is decided by validated configuration before any request (`src/inference.rs`, `ModelProfile`). Nothing about it is chosen by the model or adjusted at run time: no protocol fallback, no retry with different parameters, no automatic routing. What remains probabilistic is how a given model **behaves** through a given protocol and gateway: whether it emits typed tool calls, follows the answer format, or uses the tool results. That is why a protocol or endpoint change is a different experiment (the identity records it), and why capability claims are assertions until `smoke --strict` has observed them. See [20 §G](20-inference-gateways-and-api-protocols.md#g-comparative-experiments).

## Capabilities are constraints, not descriptions

Configuration that describes a model only matters if code enforces it on every path. A text-only declaration that only shaped the first prompt still let `read_attachment` send image bytes (GW-P2-01); a known 20,000-token input limit that was only displayed let a long conversation be sent anyway (GW-P3-01); an endpoint that was "the configured one" still let a redirect carry the conversation elsewhere (GW-P1-01). Each is now enforced where content leaves the process: tool output conversion, the governor's admission of every request, and the inference HTTP client. A smoke check that "passed" on a plausible answer is likewise replaced by one that checks the trace for a complete round trip with data the model could not have known.
