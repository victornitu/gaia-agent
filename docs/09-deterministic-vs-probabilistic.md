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

Every guarantee the application claims, stated precisely. "Exact" means the code enforces it before anything happens; "approximate" means it is enforced on projections or measurements that can be wrong; "none" means nothing deterministic can promise it. Revised after the [independent review](17-independent-review-and-remediation.md), which found several earlier claims stronger than the code.

| # | Property promised | Enforced by | Holds under these assumptions | Invalidated by | Evidence | Outside the application's control |
| --- | --- | --- | --- | --- | --- | --- |
| G1 | The model can call only the registered tools, with arguments of their declared types | Rig dispatch, serde | Rig 0.47.1 behaves as its source reads | a Rig bug | `invalid_tool_arguments_are_reported_to_the_model` | — |
| G2 | Model-directed HTTP reaches only public addresses on ports 80/443/8080, never a private range, on every redirect hop | `validate_url`, `PublicOnlyResolver` (the only resolver), redirect policy, `no_proxy` | DNS answers are filtered in the resolver that supplies connect addresses | another HTTP client used for model-chosen URLs | `net::tests`, `ssrf_attempts_from_the_model_are_refused` | — |
| G3 | Model-directed HTTP never reaches the scoring API, `*.hf.space` apps, or URLs recognisably about benchmark answers | `IntegrityPolicy` in `SafeHttp::get_url` and in the redirect policy; search query and result filters | the patterns in `integrity.rs` | a page about answers under an innocuous URL (classification is impossible in general) | `tests/integrity.rs`, `integrity::tests` | content of arbitrary web pages; the search provider sees queries |
| G4 | Credential-bearing API calls never follow redirects | `SafeHttp::api_client` (`Policy::none()`) | search calls use it | a new service using `client` instead | `search_credentials_are_not_forwarded_on_redirect` | providers' own infrastructure |
| G5 | Per task: at most `max_tool_calls` tool calls, `max_model_calls` model requests (forced answer included), `max_*_calls` secondary-service calls, `task_retries + 1` conversations | one `Governor` and one `ServiceMeter` per task | — | — | `tests/budget.rs` | — |
| G6 | A task ends by its deadline (download, attempts, back-off, forced answer) | `TaskControl::deadline` and `timeout_at` everywhere; retries skipped if they cannot fit | the async runtime is not starved; blocking parsers are bounded separately | a blocking call outside `spawn_blocking` | `retries_cannot_exceed_the_task_deadline`, `slow_tools_hit_the_task_timeout` | provider latency |
| G7 | Per-task tokens and estimated cost stay within their caps | governor projections plus measured usage | projections are reasonable (4 chars/token, reserves) | one request larger than projected (overshoot of at most one request) | `the_forced_answer_respects_the_remaining_budget`, `a_transient_failure_cannot_reset_token_usage` | **approximate** |
| G8 | Run estimated spend stays within the run cap | runner ledger: known spend of every attempt + reservations ≤ cap | each task stays within its ceiling (G7) | G7 overshoot; unpriced services under `allow` | `concurrent_tasks_respect_the_run_cost_reservation`, `resuming_preserves_previous_spend` | **real invoices**: only a provider-side spending limit is a hard financial bound |
| G9 | Unknown cost is never silently treated as zero while a cap is active | `UNKNOWN_COST_POLICY=refuse` (default); `requests_without_usage`; incomplete flags | — | the operator choosing `allow` (recorded, flagged) | `unknown_prices_are_refused_by_default`, `a_response_without_usage_stops_spending_under_refuse` | whether abandoned requests are billed |
| G10 | Python code cannot use the network, read host files other than its own task's `/data`, see environment secrets, exceed fuel, memory or output caps, or outlive its deadline or cancellation by more than a tick | WASI preview 1 capabilities; wasmtime fuel, `StoreLimits`, per-store epoch callback | wasmtime and the pinned interpreter behave as documented | a wasmtime or WASI escape | `sandbox::tests` (12), run on macOS and Linux | wasmtime itself |
| G11 | A run's results are one experiment | `Experiment` fingerprint compared on every execution; source changes need explicit permission and are recorded | everything comparability-relevant is in the fingerprint | a behaviour change outside the hashed inputs (for example, a provider silently updating a model) | `resume_refuses_a_different_model_prompt_or_toolset` | provider-side model changes |
| G12 | Every executed attempt is on record; spend includes failed attempts | append-only `attempts/` written before the effective result | the filesystem is writable | storage failure (then G13) | `resume_reruns_failures_and_keeps_attempt_history_and_spend` | — |
| G13 | A run is `Completed` only if every selected task has a persisted, non-cancelled result; a storage failure stops new work and is reported | runner completeness check; `StorageFailed` | — | — | `a_storage_failure_stops_the_run_and_is_surfaced` | — |
| G14 | Records are replaced atomically and never half-written; concurrent writers never corrupt a record | unique temporary + `fsync` + `rename` + directory `fsync`; `hard_link` for append-only records | a POSIX filesystem honouring `fsync` | power loss on a filesystem that ignores `fsync` | `concurrent_writers_never_produce_an_invalid_record` | the storage stack |
| G15 | One process at a time executes or submits a run | `flock` on `run.lock` | a local filesystem | network filesystems without lock support | `a_running_run_held_by_a_live_process_is_not_marked_interrupted` | — |
| G16 | At most one submission attempt is acquired per decision; an uncertain one is never repeated automatically; the submitted payload is exactly the reviewed candidate | candidate digest; `flock`; `hard_link` exclusive record; outcome classification | as G14–G15 | — | 11 submission tests in `tests/evaluation.rs` | **exactly-once delivery is impossible** without an idempotency key in the scoring API |
| G17 | Only administrators can start runs, see answers or submit, and every state change carries a session-bound CSRF token | OIDC (signature, iss, aud, exp, nonce, PKCE, state), `is_admin`, `verify_csrf` | Hugging Face's ID tokens carry `preferred_username` | an IdP compromise | `tests/oidc.rs` (mock IdP), `tests/web.rs` | the real Hugging Face flow (untested until deployed) |
| G18 | Credentials never appear in traces, errors, results or logs; answers never appear in operational logs; an answer containing a credential is withheld | `Secret`, `Redactor`, quarantine in `finish`, log fields | the secret is configured or credential-shaped | a secret of unknown shape that the model echoes | `an_answer_containing_a_secret_is_quarantined`, `redact::tests` | — |
| G19 | Extraction never panics, and returns text that appears in the model's reply | line-oriented parser on the original string | — | — | `answer::tests` (generated cases included) | — |
| G20 | The answer is correct | **none** | — | — | only the official score | the model, the web, the benchmark |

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
