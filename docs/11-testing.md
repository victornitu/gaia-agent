# 11 — Testing

No test needs credentials, network access to paid services, or the real scoring API:
- **Model behaviour** is scripted with Rig's `MockCompletionModel`, or served by a local mock that speaks the real Anthropic wire format (Rig's own provider code, a real catalog price, a controllable delay).
- **HTTP services** (scoring API, search, web pages, OIDC provider) are faked with `wiremock`.
- **Data** is synthetic. No benchmark answer is used anywhere.

Earlier inventories (84 tests, then 160) are historical. The numbers below are from the second-review pass of 2026-11-27.

## Inventory (266 tests)

| Target | Count | Covers |
| --- | --- | --- |
| Unit, `src/**` | 132 | Config (**vendor key read in catalog mode**, prompt-cache defaults, invalid protocols); **inference endpoints** (API-root normalization, refused URLs, plaintext policy, strict protocols, catalog vs endpoint mode, credential isolation, opaque remote ids, explicit unauthenticated mode, operator metadata validation); SSRF classification and URL validation; the resolver; integrity rules; scoring-API types; attachments (detection, docx, zip, bombs, member floods, coordinate bombs, text cap, CSV rendering, **legacy spreadsheets refused**); **calculator** (exact integers, precedence, floats, functions, explicit errors, nesting bounds); **chess** (validation, SAN for castling, en passant, promotion and disambiguation, check evasion, stalemate, mates in one and two, bounded search, determinism); answer extraction and normalisation; **task ledger** (combined admission, in-flight and answer reserves, partial and missing usage, unknown-cost policy, 16-thread race); duplicate-call keys; store (ids, **recovery revalidated under the lock**, **reconciliation and its idempotence**, **unpriceable interrupted attempts**, **recovery under a storage fault**, exclusive creation, concurrent writers, corrupt records); submission validation, digest matching and **commit pinning**; **build-content digest** (4); **smoke inputs** (3); **smoke round-trip evidence** (each superficial success fails; challenge codes); admin checks; redaction; sandbox (12) |
| `tests/agent.rs` | 15 | Tool use; **governor refuses image-bearing requests for a text-only model** (backstop); invalid arguments; duplicates; tool and token budgets; turn limit; format retry; no answer; provider error; SSRF as policy denials; injected instructions; untrusted content; research deadline; attachments |
| `tests/budget.rs` | 10 | P1-01: budgets across retries; deadlines; forced answer; model-call cap; secondary-service metering; unknown prices; usage-less responses; catalog pricing over the real wire; abort with uncertain usage |
| `tests/ledger.rs` | 6 | **R2-P1-01**: a search over the combined cap is refused; a fitting search is charged; the next request and the forced answer count secondary spend; retries keep combined spend; partial usage; unpriced services per policy |
| `tests/evaluation.rs` | 39 | Runs, identity and attempts; attachment failures; resume and spend; storage failure (fault injection); **unreadable attempt directory**; corrupt records; **reservations serialise without exhausting the run**; spend across resumes; unknown prices; experiment compatibility including **prices**; cancellation; submission (payload, override, simultaneous submitters, stale candidate, executing run, timeout, 5xx, malformed 2xx, 422, **429 uncertain**, not sent, pending after a crash, **uncertain attempt still blocking after a rejected retry**, **unreadable history**, **no durable pending record**, **lost outcome write**, **an exceptional approval authorises one attempt and cannot be replayed or used twice concurrently**, **the blocking attempt is read from the whole history**); **build provenance on attempts and candidates**; score reports |
| `tests/recovery.rs` | 12 | **R2-P1-02**: start persisted before the first request; failed start prevents requests; **real process kill** with recovery and no reset; one claim per attempt; corrupt start records; aborted attempts' accounting. **R2-P2-01**: waiting tasks admitted on settlement; genuine exhaustion; stop and abort while waiting; storage failure stops admissions. **R2-P2-02**: the history decides; conflicting records |
| `tests/integrity.rs` | 11 | P1-02, S-01, S-03 and **R2-SEC-1** (protected values in queries, URLs and errors are redacted) |
| `tests/gateway.rs` | 30 | **Custom endpoints, all three protocols** against mock gateways: **no redirect followed; the other origin receives zero requests (markers in prompt and tool result; 301–308; every auth scheme)**; **images withheld on every path for text-only or unknown vision (task message, `read_attachment`, `fetch_url`, forced answer)**; **per-request input and context capacity**; **strict tool round trip proven on each protocol, a guessed answer fails**; **consecutive smoke reports kept**; paths with and without `/v1` and with a deployment prefix; exact remote id; Bearer, x-api-key and no auth; tool definitions, typed tool calls and tool-result round trips; images sent only when supported; usage with cache and reasoning tokens priced exactly once; missing and partial usage; provider errors redacted and charged; unreachable gateway; governance limits; tool-support and output-capacity checks; pricing sources; credential isolation (no transcription, no vendor key forwarding); experiment identity per component and credential rotation; strict and redacted smoke reports; direct OpenAI catalog mode |
| `tests/oidc.rs` | 4 | S-04, against a mock OpenID provider |
| `tests/web.rs` | 7 | Escaping, security headers, admin-only routes, no client-supplied identity, CSRF, invalid ids, **the submit form scopes an acknowledgement to one attempt** |

### Fault injection

`RunStore::faults()` arms named storage failure points (`attempt-start`, `attempt-record`, `list-attempts`, `list-submissions`, `submission-create`, `submission-update`, `manifest-write`). Tests use it to exercise fail-closed paths deterministically, on any OS and as any user; permission-based tests are unreliable (root ignores permissions). Nothing is armed unless a test arms it.

### The crash test

`tests/recovery.rs::a_killed_process_leaves_recoverable_evidence` re-executes the test binary itself as a child process (selected with an environment variable). The child starts a run against a mock provider that never answers and signals once the request has arrived; the parent then kills it with `SIGKILL` and inspects the run directory from outside. Unlike an `async` cancellation, a kill runs no destructors and no cleanup, so the test shows what the disk holds after a real crash.

## Quality gates

`scripts/check.sh` runs every offline gate in order and stops at the first failure (`set -euo pipefail`; each gate's exit status is checked directly, never through a pipe). It sets `REQUIRE_PYTHON_SANDBOX=1`, so a missing interpreter is a failure rather than a silent skip.

| Gate | Command | Result (macOS arm64, 2026-11-27) |
| --- | --- | --- |
| Format | `cargo fmt --all -- --check` | exit 0 |
| Lint | `cargo clippy --all-targets --all-features --locked -- -D warnings` | exit 0, no warnings |
| Tests | `cargo test --all-features --locked` | exit 0; **215 passed, 0 failed, 0 ignored** |
| Advisories | `cargo audit` | exit 0; 1 justified ignore (RUSTSEC-2023-0071, test-only private-key use), 8 unmaintained warnings (allowed, listed in `.cargo/audit.toml`) |
| Dependency policy | `cargo deny check` | exit 0: advisories, bans, **licences (no exceptions)**, sources ok; duplicate-version warnings only |
| Third-party notices | `python3 scripts/third-party-notices.py --check` | exit 0 (up to date) |
| Release build | `cargo build --release --locked` | exit 0 |
| Examples | `cargo build --examples --locked`, then each of the three examples | exit 0 |

## Release verification (2026-11-27, `v0.1.0` = `4b7651b`)

| Environment | Command | Result |
| --- | --- | --- |
| **macOS 26 arm64**, rustc 1.100.0, Docker 29.9.2 | `scripts/check.sh --docker` on `main` = the evaluated commit | exit 0: fmt, clippy `-D warnings`, **266 passed, 0 failed, 0 ignored** (sandbox required), audit, deny, notices, release build, the three examples (offline mock model), Docker build, container `doctor` (sources `ffc10474…cfb4e`, commit `4b7651b`) |
| **Linux arm64** | not re-run in this pass | 266 passed at `67887b6` (below). `4b7651b` changes no build input |
| Live, paid | not run in this pass | Results of the live session: [13](13-benchmark-results.md) |

## Gateway-review baseline (2026-11-27, code at `67887b6`)

| Environment | Command | Result |
| --- | --- | --- |
| **macOS 26 arm64**, rustc 1.100.0 | `scripts/check.sh` (fmt, clippy `-D warnings`, tests with the sandbox required, audit, deny, notices, release build, examples) | exit 0; **266 passed, 0 failed, 0 ignored**; warnings: the 8 allowed advisories and `cargo deny` duplicate-crate notices, unchanged (no dependency changes) |
| **Linux arm64** container (`rust:1.100-slim-bookworm`, pinned digest), rustc 1.100.0 | `cargo test --all-features --locked -j 2` with `REQUIRE_PYTHON_SANDBOX=1`, exit status captured | exit 0; **266 passed, 0 failed, 0 ignored** (sandbox and crash tests included). A first attempt at `-j 4` failed to *link* (`ld terminated with signal 9`, container memory), not a test failure |
| Docker image (arm64) | build; `smoke --strict` for calculator, chess, document, python; `doctor` with a gateway configuration; strict paid check without a credential | build exit 0; strict offline smoke exit 0; `doctor` reports protocol, endpoint, remote id, credential source, limits and pricing source; the strict paid check exits 1 (not configured), as required |
| Stability | the gateway suite run 25 times in a row after the port-reuse fix; the full suite 3 times | all passed |
| **amd64** | — | **not run this pass** (no native amd64 host; the emulated run of the previous pass is not native validation). Procedure below |
| Paid providers / the LiteLLM gateway | — | **not run**: no credential in this session and no authorised spend |

## Second-review baseline

| Environment | What ran | Result |
| --- | --- | --- |
| **macOS 26, arm64**, Rust 1.100.0 | `scripts/check.sh` (all gates, sandbox required) | exit 0; **215 passed, 0 failed, 0 ignored** |
| **Linux arm64** container (`rust:1.100-slim-bookworm`, pinned digest) | `cargo test --all-features --locked -j 2`, `REQUIRE_PYTHON_SANDBOX=1`, piped with `pipefail` and the exit status captured | `cargo test` exit 0; **215 passed, 0 failed, 0 ignored** (sandbox and crash test included) |
| **Linux amd64** container (same image, `--platform linux/amd64`, emulated on Apple silicon) | same command, `-j 4`, then `--no-fail-fast` | parallel run: **214 passed, 1 failed**, `cargo test` exit 101. The failure is `agent::slow_tools_hit_the_task_timeout`: 2.91 s against its 2 s wall-clock assertion (1 s task deadline) while 14 tests shared emulated CPUs. That test alone: passed 3 of 3 (0.93 s); all of `tests/agent.rs` with `--test-threads=1`: 14 passed, exit 0. Unit tests, including the 12 sandbox tests (wasmtime generating x86-64 code), and every other target: passed. **Every test passes on amd64; one timing assertion is sensitive to CPU starvation under emulation** (G6 assumes an unstarved runtime). This is emulation, not native amd64 validation |
| Docker images (arm64 native, amd64 emulated) | build, `doctor`, offline `smoke`, HTTP | both pass; identical build-content digest; details in [12](12-deployment.md#verification) |
| Live checks without credentials | `gaia-agent smoke` for `calculator`, `chess`, `document`, `python`, `web-fetch`, `wikipedia` | all passed; `web-fetch` (example.com) and `wikipedia` (a 2019 revision) went to the live internet |
| Paid providers | — | **not run**: no credentials, no authorised budget |

### Native amd64 validation procedure

On any x86_64 Linux machine with Docker (or a CI runner):

```bash
git clone --branch v0.1.0 https://huggingface.co/spaces/victornitu/gaia-agent
cd gaia-agent
scripts/fetch-python-wasm.sh
docker run --rm -v "$PWD":/src -w /src -e REQUIRE_PYTHON_SANDBOX=1 \
  rust:1.100-slim-bookworm@sha256:bb875b0f8ce726053e259034848c471840e96bfe591fd52556178ae9a05e6126 \
  bash -c 'set -o pipefail; cargo test --all-features --locked; echo "exit=$?"'
```

Expected: `exit=0` and the same test counts as above.

## Regression tests that reproduce the original defects

Second review (reproduced on `e6287bd` in a separate worktree; log in [19](19-second-independent-review.md#method)):

| Finding | Shown failing before the fix | Test now |
| --- | --- | --- |
| R2-P1-01 combined spend | yes: $0.11 against a $0.10 cap | `a_search_that_would_exceed_the_combined_cap_is_refused` |
| R2-P2-01 temporary contention | yes: the old test asserted `BudgetExhausted` | `settled_reservations_admit_waiting_tasks` |
| R2-P2-02 two writes | yes: completed task re-run on resume | `the_history_decides_the_effective_result` |
| R2-P2-04 unreadable directory | yes: `Ok([])` | `an_unreadable_attempt_directory_stops_the_run_before_any_work` |
| R2-P2-04 hidden uncertain submission | yes: POST sent without override | `an_uncertain_attempt_stays_blocking_after_a_rejected_retry` |
| R2-SEC-1 sources unredacted | yes: test fails with the fix reverted | `protected_values_in_queries_urls_and_errors_are_redacted` |
| R2-P1-02 crash evidence | by inspection (nothing written before the result) | `a_killed_process_leaves_recoverable_evidence` |
| R2-P2-03 recovery race | not reproducible without a hook | `recovery_revalidates_the_status_under_the_lock` |

First review:

| Finding | Shown failing before the fix | Test now |
| --- | --- | --- |
| P2-03 Unicode panic | yes (panic at `answer.rs:15`) | `unicode_before_the_marker_is_safe` |
| P1-03 sandbox deadlines | yes (run B interrupted after 1 s) | `concurrent_runs_have_independent_deadlines` |
| S-03 credential forwarding | yes (token received by the other origin) | `search_credentials_are_not_forwarded_on_redirect` |
| P1-04 submission race | not reproducible in-process (microsecond window) | `simultaneous_submissions_produce_at_most_one_post` exercises the new mechanism |
| P1-01 budget reset | unreachable on the old code (N-01: no retries happened) | `a_transient_failure_cannot_reset_the_tool_budget` |

## What is not covered

- Live provider and gateway behaviour in the automated suite. The suite is mock-only by design. Live results come from `smoke --strict` and the baseline run, recorded in [13](13-benchmark-results.md), not from `cargo test`. Caching and reasoning parameters remain unverified live.
- Live provider behaviour (credentials needed). Record-and-replay with `rig-cassette` is the next step.
- The live OIDC flow against huggingface.co, and cookies inside the Space iframe.
- Transcription and Gemini video analysis against their real APIs (disabled). `web_search`, `wikipedia`, `fetch_url` and `youtube_video` metadata were exercised live in the 2026-11-27 smoke checks and baseline.
- Transcription and video metering end to end: their clients have no mock endpoint; the ledger rules are unit-tested and the call sites are one line each.
- Cancellation exactly at the moment of persistence (covered structurally: the save is not cancellable).
- A parser hang past `PARSE_TIMEOUT` (no reliable synthetic hang input).
- Advisory locks on network filesystems.
