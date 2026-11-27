# 15 — Development journal

A chronological record of the work, kept unsanitised. All entries are from 2026-11-26. Development was done by Claude Code (Opus 5.5) on the owner's machine.

### Discovery

- The repository held the Gradio template: 21 commits, all titled "Update app.py". The working tree was clean and the remote pointed at the Space.
- Toolchain: rustc 1.97.1 installed, 1.100.0 available, so I pinned 1.100.0 in `rust-toolchain.toml` rather than upgrading the global toolchain.
- **No credentials:** no model, search or transcription keys in the environment. I decided early to build everything against mocks and to treat live evaluation as an owner step.
- I verified the scoring API from `/openapi.json` instead of the prompt's description. Found: `submitted_answer` may also be a number, and `agent_code` has `minLength: 10`.
- I read the 20 questions **only for capabilities**: video (2), audio (2), xlsx (1), py (1), chess image (1), Wikipedia "as of" (several). This drove the tool list. I didn't look up or record any answers.

### Rig 0.47: incorrect assumptions corrected

- *Assumption:* `rig-core` is "the" crate, with `rig::providers::anthropic::Client` and `client.agent(model)`. *Reality:* since 0.37 the library is `rig_core`, the agent runtime is a separate crate `rig-agent`, and `rig` is a facade. Providers are reached through `Catalog::connect("vendor/model")` → `DynModel<Completion>`. I learned this by downloading and reading the 0.47.1 crate sources, not from blog posts, which are mostly obsolete.
- Learned from the source: `Tool::call` takes `&mut ToolContext`; `map_error` hides messages from the model unless you use explicit constructors; hooks can `skip` a tool call with a reason; the default `max_turns` is 1.
- Surprise: `CompletionRequest` has no `preamble` field; the preamble is a `System` message in `chat_history`. One test failed until I changed it.
- Surprise: refusals (`ToolExecutionError::refused`) are a distinct disposition, and `ToolResult::error()` does not return them. My first trace marked SSRF refusals as `ok: true`; the agent SSRF test caught it, and I switched to `status_name()`.

### Library API friction (all caught by the compiler)

- quick-xml 0.42: names are `&str`, and entity references arrive as separate `GeneralRef` events, so `&amp;` would otherwise vanish. The DOCX test covers it.
- zip 9: `file_names()` yields `Result<Cow<str>>`.
- wasmtime-wasi 51: `preopened_dir(host, guest, FsPerms::ReadOnly)` (the older two-permission form is gone).
- calamine needs the `chrono` feature for `as_datetime`.
- A test expectation was wrong, not the code: `infer` recognises a DOCX by its internal structure even when named `.zip`. I kept the content-first behaviour and fixed the test.

### Design decisions taken while building

- **No structured output.** I considered Rig's `prompt_typed::<FinalAnswer>()` and chose the GAIA text protocol plus a deterministic parser and `retry_with_feedback` ([ADR-0005](adr/0005-answer-formatting.md)).
- **A forced-answer fallback** after budget or turn exhaustion, because Rig returns `chat_history` in `PromptError::MaxTurns`/`Cancelled`, so the evidence isn't wasted.
- **Prompt caching** on by default, after reading catalog prices (cache read = 1/20 of the input price).
- **Run data is admin-only on the web.** The Space is public, and exposing generated answers would publish benchmark answer artifacts.

### Security findings during development

- **A real hazard, found by reasoning about the tests.** Rig's catalog reads `ANTHROPIC_API_KEY` from the *process* environment. The web CSRF test builds config from a map, but if a developer had the key exported, the "valid CSRF" POST would have started a **real, billable** evaluation. Fix: the key flows through `Config` and is passed explicitly with `ConnectOptions::api_key`, so a test without a key cannot spend money.
- Reading Hugging Face's OAuth docs changed three things: the client secret is deprecated in favour of PKCE (now optional); outbound ports are 80, 443 and 8080 only (port 8443 removed from the SSRF allow-list); and the sign-in should open in a new tab.
- `cargo audit` reported RUSTSEC-2023-0071 (rsa, Marvin). I analysed it as not applicable (we only verify signatures with public keys) and recorded the justification in `.cargo/audit.toml` instead of silently ignoring it.

### Blocked: the sandbox tests

- The permission policy of the development session refused to run the WASI interpreter tests on the host: executing a downloaded binary, even under wasmtime. I did not try to work around it. The tests exist and skip when the interpreter is absent. **They have not been run.**

### Docker: two permission bugs

1. The first container started, but `doctor` showed the sandbox disabled: `Permission denied`. `ADD --checksum <url>` creates the file with mode 0600, owned by root, and the app runs as UID 1000.
2. Fix attempt 1: `COPY --chmod=0444`. Still failing: `ls` showed `?????????`, because `--chmod` also applied to the `/opt/python` directory it created, making it unsearchable. Fix 2: create the directory explicitly with `install -d -m 0755` first. Verified: `doctor` in the container shows `✓ python sandbox`.
3. Removed a `HEALTHCHECK` that used bash's `/dev/tcp` under dash; it would always have failed.

### Process mistakes

- Twice I chained `cargo fmt --check …; git commit`, with `;` instead of `&&`, so a failing gate didn't block the commit: one formatting diff and one clippy lint were committed and fixed in the following commit. Lesson: gate commits with `&&`, always.
- Several first drafts of documentation stated unverified numbers (a "tenth" for the cache price, a test count, third-party prices). These were corrected before committing; the docs now mark estimates as such.

### Outcome

The implementation, tests, container and documentation are complete. **No live benchmark run and no official score** exist yet; see [13-benchmark-results](13-benchmark-results.md).

---

## Remediation session (independent review)

Same day, a second session. An independent static review (ChatGPT) of `d7a155d` reported 4 P1, 5 P2 and 5 security findings. Each was verified before anything was changed. The tracker is [17](17-independent-review-and-remediation.md); the lessons are [18](18-lessons-from-independent-review.md).

### Baseline

- The branch was already on the Hugging Face remote (pushed by the owner); the working tree was clean, and there were still no credentials.
- This time, **all 84 tests ran**, including the five sandbox tests. The permission policy that blocked them in the first session did not intervene.

### Reproducing before fixing

A throwaway test file ran the findings against the unfixed code:
- **P2-03:** the extractor panicked on `İ`.
- **P1-03:** a second interpreter was killed by the first one's timer after 1 s.
- **S-03:** the Brave key reached a redirect target.
- **P1-04:** the submission race did *not* reproduce in 40 threaded iterations (a microsecond window), so it is recorded as confirmed by code only.
- **P1-01:** could not be shown at all. The retry never happened. Digging into *why* found **N-01**: Rig 0.47 reports provider failures as `PromptError::Report`, which our classifier ignored. The retry path, and with it the budget reset the reviewer found, was dead code that the obvious fix would have brought to life.

### Decisions taken while fixing

- **Budgets.** A task-scoped governor (not a per-attempt one), one absolute deadline, and a reserve for the forced answer *inside* the envelope. The forced answer now goes through the same governor; it no longer has its own clock.
- **Projections, not reservations, per request.** The governor admits a request if used + projected request + projected forced answer fits. A full two-phase ledger was rejected as heavier than the requirement.
- **Unknown costs refuse by default.** This is user-visible friction: an operator with a Tavily key must now state a per-call price estimate. That is the point: the old default silently counted search as free.
- **Sandbox.** Wasmtime's documented pattern: a shared ticker plus a per-store callback. Engine-per-run was rejected (seconds of compilation per call).
- **Submission.** `hard_link` for create-exclusive records, plus `flock` for the run, instead of SQLite: same guarantee, no new dependency. Rust 1.89+ `File::try_lock` made `flock` a standard-library call.
- **Experiment identity.** The source commit is compared separately from the configuration fingerprint. Otherwise every commit during development would make every run incompatible. A source change is allowed only explicitly, and recorded.
- **OIDC tests** need a signing key. A committed test key would be a private key in a public repository and could trip Hugging Face's secret scanning, so the tests generate one per run (an `rsa` dev-dependency already in the tree).

### Things that went wrong in this session

- My first scenario for "a retry cannot reset token usage" was wrong: attempt 1 used so many tokens that the budget stopped it before the transient error. The test failed for the wrong reason. I redesigned it so the cap admits a fresh attempt but not one carrying the earlier usage, which is exactly the difference under test.
- Several existing tests changed meaning, not just shape. SSRF refusals are now `PolicyDenied`, not failed tool results. A timeout now produces a forced answer from the gathered evidence instead of `NoAnswer`. Each change was made deliberately and the tests updated to the new contract; none was loosened to pass.
- **The first Linux container test run failed to link** (memory in the Docker VM). My command piped cargo's output through `grep` without `pipefail`, so it reported exit 0. I noticed the link errors in the output and re-ran properly (`-j 2`, no debug info, exit status captured): 160 passed. The lesson from the first session (gate with `&&`) applies to pipes too.
- **The amd64 smoke script** died on `status=$?`, because `status` is read-only in zsh. The image had built; the smoke test was re-run separately.
- **I wrote an unverified claim into the docs, then corrected it.** I wrote that the course "does not state" 30% as a certificate threshold, after reading only the hands-on page. The introduction page does state it ("score 30% or higher on the benchmark"). What is genuinely unverified is which API field that refers to.
- I also caught myself giving a specific per-call Tavily price in a document as if verified, and replaced it with "your estimate".

### Findings beyond the review

- **N-01:** transient errors were never retried.
- **N-02:** startup recovery marked runs of *live* processes as interrupted.
- **N-03:** temporary file names shared per process.
- **S-06:** `cargo deny` showed `evalexpr` (AGPL-3.0-only) and `shakmaty` (GPL-3.0-or-later) under an Apache-2.0 crate. That is a licensing decision for the owner, not something to "fix" silently.

### Outcome

All confirmed P1 and P2 findings are resolved. 160 tests pass on macOS arm64 and Linux arm64. The arm64 and amd64 images build and pass smoke tests. Still no live run, no deployment, no submission: those need credentials and owner approval.

## Second corrective pass (second independent review, 2026-11-27)

### Baseline

HEAD `e6287bd`, identical to `origin/rust-rig-agent`, clean tree, 160 tests passing. The reviewer had read the pushed branch.

### Reproducing first, on the old commit

A worktree of `e6287bd` in the session scratchpad got a throwaway test file with four reproductions: the combined spend ($0.11 against a $0.10 cap), the re-billed task after a partial write, the unreadable directory read as empty, and a rejected retry hiding an uncertain submission. All four reproduced. Two findings could not be shown that way: the crash gap (by inspection: nothing was written before the result) and the recovery race (needs an interleaving hook). Their new tests demonstrate the corrected behaviour instead.

### Decisions taken while fixing

- **One ledger, not a third counter.** The governor kept its token and call limits; all money moved into `TaskLedger`, which the tools already reached through `TaskContext`. That replaced `ServiceMeter` without adding a layer.
- **Charge unreported usage instead of stopping.** A request with no usage report is charged its projection; partial reports are filled from the projection. Under `refuse`, a response with *no* usage still stops further requests. Keeping that rule kept an existing test's meaning instead of weakening it.
- **Derive, don't reconcile.** Making the history the only authority was smaller and safer than a reconciliation step between two files.
- **Wait on completions, not on a timer.** The dispatcher has a `FuturesUnordered` and three admission outcomes. A `Notify`-based design was considered and rejected: the dispatcher is the only admitter, so the next completion is the only event that can change the answer.
- **Fault injection over permissions.** `chmod 000` does nothing under root (the Docker test container), so named fault points give deterministic fail-closed tests.
- **A crash test that really crashes.** The test binary re-executes itself and the parent sends `SIGKILL`.
- **Our own calculator parser.** `fasteval` and `meval` are permissive but unmaintained since 2020 and 2018, and neither has exact integers. The grammar the agent needs fits in about 300 lines. Two behaviours changed deliberately: `7/2 = 3.5` and exact integer powers.
- **`cozy-chess` plus our own SAN.** It validates positions more strictly than the previous engine. Three of my new test positions were illegal (the side not to move in check), and so was one disambiguation fixture: fixture mistakes, not engine bugs.

### Things that went wrong in this session

- I first ran a live smoke check with `--max-cost-usd 0.05`. The permission system refused it: setting a spending envelope is the owner's decision even when no key is configured. I re-ran with only the free checks.
- Several test expectations of mine were wrong at first: one about the forced answer (it *was* admitted, correctly), the chess positions above, and a price-change test that was more convoluted than needed. Each was fixed by correcting the test after checking the code's behaviour by hand, never by loosening the code.
- 23 crates publish no licence file in their package; three have none upstream either. The notices generator fails loudly on such crates instead of omitting them, which is how they were found.

### Findings beyond the review

- **R2-SEC-1:** recorded `sources` (queries and URLs written by the model) were not redacted. A test now shows the leak with the fix reverted.
- **Submission classification:** every 4xx used to count as "not recorded"; the API documents only 400, 404 and 422.

### Outcome

All second-review findings are resolved or documented ([19](19-second-independent-review.md)). 215 tests pass, with none skipped, on macOS arm64 and in a Linux arm64 container; amd64 results are in [11](11-testing.md#second-review-baseline). Still no live model run, deployment or submission: those need credentials and the owner's approval.

## 2026-11-27 — Configurable endpoints and standard protocols

**Goal:** reach models through inference gateways (LiteLLM first) over OpenAI Chat Completions, OpenAI Responses or Anthropic Messages, keeping the model's identity separate from its transport ([ADR-0016](adr/0016-model-identity-and-transport.md), [20](20-inference-gateways-and-api-protocols.md)).

### What the Rig source settled

- `ConnectOptions` overrides the family and base URL but not the OpenAI route or the model id. `ProviderConfig::completion_model(id, http, facts)` does both, using Rig's own clients, so no parallel HTTP client and no Rig upgrade were needed.
- Bound `ModelFacts` apply only when vendor and id match. Passing Claude's spec to an OpenAI-protocol wire is therefore harmless.
- The two families expect different base URLs (`.../v1` for OpenAI, the root for Anthropic). One `ApiRoot` normalization serves both.
- `rig-reqwest`'s shared client strips `x-api-key` as well as `Authorization` on cross-origin redirects.

### Bugs found on the way (pre-existing)

- The vendor key was never copied into `ModelConfig` (`api_key: None`), so the model could not connect outside tests that built the configuration by hand. No live run had ever exercised `Config::from_env` → `connect`.
- The default prompt-cache option (short retention) made Rig refuse every request for `openai/gpt-5.5`, which only keeps a 24-hour cache. Found by the new direct-OpenAI regression test.
- With a non-vision model, the prompt still said an image "is included with this message".

### Outcome

245 tests pass (215 before; 17 new protocol tests in `tests/gateway.rs`, 13 new unit tests). Still no live inference from this session: the operator runs the documented `smoke --strict` commands with their own credential.

## 2026-11-27 — Gateway review: resolution

A focused corrective pass after the independent review of the gateway work (accepted architecture unchanged). Each finding was verified in the code and, where practical, reproduced by disabling the fix and watching its test fail.

| Finding | Verification and root cause | Correction | Regression evidence | Limitations | Disposition |
| --- | --- | --- | --- | --- | --- |
| **GW-P1-01** redirect confidentiality | Confirmed in `rig-reqwest 0.47.1` (`follow_redirects`): on 307/308 the shared client re-sends method and body to the `Location`, stripping only credential headers. The old test asserted exactly that behaviour | Inference uses Rig's `ReqwestClient` around a client with `redirect::Policy::none()` (`model::inference_client`), in endpoint **and** catalog mode; a 3xx is a non-retryable failure | `redirects_never_carry_requests_to_another_destination` (markers in prompt and tool result; chat/bearer, responses/bearer, messages/x-api-key, messages/bearer, chat/none) **fails against the old transport** ("1 request(s) left the endpoint"); `no_redirect_status_is_followed` (301–308), `redirect_failures_are_not_retried`, `same_origin_redirects_are_not_followed_either` | Same-origin redirects are refused too (simplest correct policy); HTTPS→HTTP is impossible by construction, not separately TLS-tested; transcription and video clients still use the shared client | Resolved |
| **GW-P2-01** vision enforcement | Confirmed: `read_attachment` and `fetch_url` both called `web::image_output` unconditionally | `TaskContext::images` from the effective profile; `image_output` returns a structured note when not allowed; the governor refuses any request carrying image content for such a model (forced answer included) | Body inspection on all three protocols (`read_attachment_respects_the_image_capability`, `fetched_images_respect_the_image_capability`, `unknown_vision_withholds_images_on_every_request`); backstop test with a deliberately broken tool path (`agent::the_governor_refuses_requests_carrying_images_the_model_cannot_take`). Disabling the tool check makes the first test fail and the governor stop the request | A stored history containing images from an earlier, differently configured run is not replayed (each task starts fresh) | Resolved |
| **GW-P2-02** strict tool evidence | Confirmed: the check passed on `391` plus a `ToolCall` event | Random-code challenge through `read_attachment`; `RoundTrip` requires call → success → result with the code → later model response → exact answer → complete usage; printed per step | Unit tests for each superficial success; `strict_tool_round_trips_pass_on_every_protocol` (the mock reads the code from the tool result it receives); `a_correct_looking_answer_without_a_round_trip_fails_strict_mode` | The trace shows a further model response after the result, not the request body itself; the exact-code answer closes that gap | Resolved |
| **GW-P3-01** input and context limits | Confirmed: capacity was display-only; and `max_input_tokens` fell back to `context_window` (Sonnet lists only a context window) | Separate `context_window` fact (`AGENT_MODEL_CONTEXT_WINDOW_TOKENS`); `RequestLimits::refusal` in admission and the forced-answer check; images at a fixed allowance in projections | `requests_within_the_model_capacity_are_sent`, `accumulated_tool_results_can_exceed_the_input_capacity` (the oversized request never reaches the mock; **fails with the check disabled**), `the_context_window_counts_the_requested_output`, `model_capacity_is_distinct_from_the_task_token_budget`; identity test covers the new limit | Character-based estimate; no tokenizer, no compaction | Resolved within documented estimation limits |
| **SUB-P2-01** approval replay | Confirmed by reading `submit`: the override matched only the blocking attempt | `Approval::attempt`, required with an override and checked under the run lock; CLI `--attempt`, web hidden field; shared `blocking_attempt`/`next_attempt` (the web page read only the latest record) | `an_exceptional_approval_authorises_one_attempt_only` (**fails with the check disabled**), `one_exceptional_approval_cannot_be_used_twice_concurrently`, `the_blocking_attempt_is_read_from_the_whole_history`, `web::the_web_form_scopes_an_acknowledgement_to_one_attempt` | Exactly-once delivery still impossible without an idempotency key | Resolved |
| Smoke operations | Model checks: 120 s task deadline (existing). Transcription and video clients have **no** request timeout: confirmed in `services.rs` | 120 s deadline around both direct calls (charge kept on timeout); report files unique and created exclusively | `consecutive_smoke_reports_are_all_kept`; existing redaction and strict tests | — | Resolved |

### Things that went wrong in this pass

- A redirect test started failing intermittently under parallel load, with an "unauthorised" server recording a request. Before changing any assertion, the stray request was printed: it carried an `Authorization` header (a followed redirect would not) and the smoke-check prompt. One of my new tests had written `let (_, app) = smoke_app(..)`, which drops the mock server at once; wiremock handed its port to the redirect test, and the smoke requests landed there. Fixed by keeping the server alive. Two older tests that freed an ephemeral port to simulate an unreachable server had the same latent race and now use port 9.
- A first Linux container run failed with `ld terminated with signal 9`: the linker ran out of memory at `-j 4`. The documented `-j 2` was used.

## 2026-11-27 — First live evaluation and the v0.1.0 release

**Goal:** run the agent live for the first time, then consolidate the repository for the first official submission, without another development cycle.

### What ran live (operator's machine, a standard API-compatible gateway, one model)

- `smoke --strict` over Chat Completions, Responses and Anthropic Messages passed: completion, typed tool calls with complete round trips, and vision. That was nine checks, 15 model requests and $0.118 estimated. Two earlier attempts failed before reaching the gateway (a connection error) and were charged their reservation, as designed.
- Search, page retrieval and historical Wikipedia passed.
- A three-question controlled run, then a one-question attachment check, then the 20-question baseline `20261127T162418Z-b606bf`. The baseline answered 15 questions (one through the forced-answer reserve), failed 5 on missing attachments, and spent $1.85 estimated (49% of it on search).

### What the live runs taught

- **Upstream inputs fail too.** The official attachment endpoint returned HTTP 404 for all five attachment questions. The agent failed those tasks before spending anything and did not look for the files elsewhere. Today that failure looks the same as an agent failure (`failed` plus text); F1 and F2 in [16](16-limitations-and-roadmap.md#follow-up-improvements-recorded-at-the-v010-release-not-started) record the fix.
- **The governor decided, not the model.** One task's next research request would have taken its committed spend from $0.357 to about $0.514, over the $0.50 ceiling. The ledger refused it before sending. The reserved forced-answer request then answered, at $0.391 in total. This is the deterministic-system-around-a-probabilistic-model idea working on a real task, with numbers in the trace.
- **Durable history worked across a re-entry.** In the three-question run, a failed task was attempted again later, with the same source, and recorded as attempt 2 beside attempt 1.
- **Input dominates cost.** 426,627 input tokens against 9,877 output tokens: retrieved pages, not answers, are what costs money (F6, F7).

### Release consolidation

- Annotated tag `v0.1.0` on the evaluated commit `4b7651b`. `main` fast-forwarded to it: no merge commit, nothing rewritten, `rust-rig-agent` kept.
- The Space was renamed by the owner from `Final_Assignment_Template` to `gaia-agent`, and the old URLs redirect. `main` and the tag were pushed over SSH, then this documentation commit was added on top. The tag still marks the evaluated code. The build inputs on `main` are unchanged, so `Cargo.toml`'s `repository` field and the User-Agent in `src/net.rs` keep the old (redirecting) URL on purpose.
- Release verification: `scripts/check.sh --docker` exited 0 (266 tests). No paid request was made in that pass.
- The evidence audit recomputed every published figure from the local records. Four clarifications are listed in [13](13-benchmark-results.md#evidence-audit-release-pass-2026-11-27).
- Documentation examples now use a synthetic gateway alias (`example-gw/claude-sonnet-5-5`) instead of the real deployment id.

### Things that went wrong

- **Hosting.** The Space had inherited ZeroGPU hardware from the course template. ZeroGPU is Gradio-only, and moving to CPU Basic needed a PRO subscription. The owner paused the Space and kept it as the public code link. Once `main` was pushed, Hugging Face moved it from `PAUSED` to `CONFIG_ERROR` ("ZeroGPU is only available on Gradio SDK"), so the platform now states the restriction itself. The source stays public and nothing runs. Hosted runtime verification is blocked by the platform, not by the application ([12](12-deployment.md#hosting-status)).
- **Push authentication.** The first push after the rename failed because the SSH agent held no key that Hugging Face recognised. Nothing reached the remote; the push was repeated once the owner loaded the key.
- **Exit codes in pipelines.** A `git push … | tail` hid the failure, and the next command in the chain ran. The lesson from the second review applies to release scripts too: capture the exit status, never the last stage of a pipe.

## 2026-11-27 — Official result: 75%

The owner submitted the reviewed candidate once (`8190882c…`, attempt 1). The server answered:

> Score calculated successfully: 15/20 total questions answered correctly (15 valid tasks attempted). High score updated on leaderboard.

- **75%** official score; **15 of 15 submitted answers correct**, so 100% accuracy among submitted answers.
- The five unanswered questions were the attachment questions the official API could not serve. They remain an external limitation and count as wrong. Nothing shows the agent would have answered them.
- **The forced answer was right.** The task whose research the cost governor stopped at the $0.50 ceiling answered from its reserve, and that answer is among the 15 correct ones. The deterministic budget cut the research, and the reserve still produced a correct answer.
- **Provenance held end to end.** The submitted answers are byte-identical to the persisted attempt records. The `agent_code` link pins `v0.1.0` = `4b7651b`, the exact evaluated source, and the local submission record states `succeeded` with the server's response verbatim. The server's timestamp is 35 s earlier than the local send time: clock skew, recorded rather than adjusted.
- Closeout: `rust-rig-agent` was deleted locally and on the Space. It was fully merged into `main`, and the tag preserves its last commit.

One run of one model is a data point, not a distribution. The follow-ups in [16](16-limitations-and-roadmap.md#follow-up-improvements-recorded-at-the-v010-release-not-started) say how to make the next run more informative.
