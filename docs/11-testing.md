# 11 — Testing

No test needs credentials, network access to paid services, or the real scoring API:
- **Model behaviour** is scripted with Rig's `MockCompletionModel`, or served by a local mock that speaks the real Anthropic wire format (Rig's own provider code, a real catalog price, a controllable delay).
- **HTTP services** (scoring API, search, web pages, OIDC provider) are faked with `wiremock`.
- **Data** is synthetic. No benchmark answer is used anywhere.

The previous inventory (84 tests, 79 executed, sandbox skipped) is historical. The numbers below are from the remediation pass of 2026-11-26.

## Inventory (160 tests)

| Target | Count | Covers |
| --- | --- | --- |
| Unit, `src/**` | 88 | Config; SSRF classification and URL validation; the resolver; integrity rules (scoring and Space hosts, benchmark paths, answer pages, answer-hunting and copied queries, legitimate research); scoring-API types; attachments (detection, docx, zip, bombs, member floods, coordinate bombs, text cap, CSV rendering); tools; answer extraction (Unicode, ambiguity, adversarial syntax, 5,000 generated cases) and normalisation; budget model (projections, ceilings, unknown-cost policy, service meter); duplicate-call keys; store (ids, recovery honouring live locks, exclusive creation, concurrent writers, corrupt records); submission validation and digest matching; admin checks; redaction; **sandbox (12)** |
| `tests/agent.rs` | 14 | Tool use; invalid arguments; duplicates; tool budget; token budget → forced answer; turn limit → forced answer; format retry; no answer; provider error; SSRF (as policy denials); injected instructions; untrusted content; research deadline → forced answer; attachments |
| `tests/budget.rs` | 10 | P1-01: tool and token budgets across retries; retries within the deadline; forced answer within the remaining budget; model-call cap including the forced answer; secondary-service metering and pricing; unknown prices refused; usage-less responses; catalog pricing over the real wire; abort with uncertain usage |
| `tests/evaluation.rs` | 28 | Runs, identity and attempts; attachment failures; resume with attempt history and spend; storage failure; corrupt records; run cost reservations; spend across resumes; unknown prices; experiment compatibility (model, tools, prompt, credentials, source); cancellation (before start, between tasks, during model requests, during a tool call); submission (payload, success and override, simultaneous submitters, stale candidate, executing run, timeout, 5xx, malformed 2xx, 4xx, not sent, pending after a crash); score reports and summaries |
| `tests/integrity.rs` | 10 | P1-02, S-01, S-03: prompt policy; the scoring API directly and via redirect; withheld search results; answer-hunting queries never sent; legitimate research and provenance; prompt injection; credential forwarding; secret quarantine; the production client's policy |
| `tests/oidc.rs` | 4 | S-04, against a mock OpenID provider with a per-run signing key: valid sign-in with PKCE and session rotation; non-admin 403; wrong nonce, audience, issuer, expiry or signature; bad state, replay and stray callbacks |
| `tests/web.rs` | 6 | Escaping, security headers, admin-only routes, no client-supplied identity, CSRF, invalid ids |

## Quality gates

`scripts/check.sh` runs every offline gate in order and stops at the first failure. It sets `REQUIRE_PYTHON_SANDBOX=1`, so a missing interpreter is a failure rather than a silent skip.

| Gate | Command | Result |
| --- | --- | --- |
| Format | `cargo fmt --all -- --check` | exit 0 |
| Lint | `cargo clippy --all-targets --all-features --locked -- -D warnings` | exit 0 |
| Tests | `cargo test --all-features --locked` | exit 0; **160 passed, 0 failed, 0 ignored** |
| Advisories | `cargo audit` | exit 0; 1 justified ignore, 8 unmaintained warnings |
| Dependency policy | `cargo deny check` (`deny.toml`) | exit 0 (advisories, bans, licences, sources ok; duplicate-version warnings) |
| Release build | `cargo build --release --locked` | exit 0 |
| Examples | `cargo build --examples --locked`, then each example | exit 0 |

## Environments

| Environment | What ran | Result |
| --- | --- | --- |
| **macOS 26, arm64**, Rust 1.100.0 | `scripts/check.sh` (all gates, sandbox required) | exit 0; 160 passed |
| **Linux arm64** container (`rust:1.100-slim-bookworm`, pinned digest), 14 CPUs | `cargo test --all-features --locked -j 2` with `REQUIRE_PYTHON_SANDBOX=1` | exit 0; **160 passed** (sandbox included). A first attempt with default parallelism failed to *link* the test binaries, most likely from memory pressure in the Docker VM (not a test failure); `-j 2` and no debug info fixed it |
| **Linux arm64** image (`docker build`) | build; `doctor`; HTTP smoke | build exit 0, 247 MB; uid 1000; sandbox loaded; live `GET /questions` 20; `/healthz` 200, `/` 200, `/questions` 200, `/runs` 401, `/runs/<id>/submit` 401, `POST /runs/<id>/abort` 401; CSP header present |
| **Linux amd64** (the Hugging Face target), under QEMU emulation | image build; `doctor`; HTTP smoke | build exit 0; x86_64; uid 1000; sandbox loads; live `GET /questions` 20; 200 public, 401 protected. **The test suite, including the sandbox tests, was not run on amd64** |
| **Real Hugging Face Space** | — | **not done** (not pushed or deployed) |

## Regression tests that reproduce the original defects

| Finding | Shown failing before the fix | Test now |
| --- | --- | --- |
| P2-03 Unicode panic | yes (panic at `answer.rs:15`) | `unicode_before_the_marker_is_safe` |
| P1-03 sandbox deadlines | yes (run B interrupted after 1 s) | `concurrent_runs_have_independent_deadlines` |
| S-03 credential forwarding | yes (token received by the other origin) | `search_credentials_are_not_forwarded_on_redirect` |
| P1-04 submission race | not reproducible in-process (microsecond window) | `simultaneous_submissions_produce_at_most_one_post` exercises the new mechanism |
| P1-01 budget reset | unreachable on the old code (N-01: no retries happened) | `a_transient_failure_cannot_reset_the_tool_budget` |

## What is not covered

- Live provider behaviour (credentials needed). Record-and-replay with `rig-cassette` is the next step.
- The live OIDC flow against huggingface.co, and cookies inside the Space iframe.
- `wikipedia`, `web_search` and `youtube_video` against their real APIs.
- Cancellation exactly at the moment of persistence (covered structurally: the save is not cancellable).
- A parser hang past `PARSE_TIMEOUT` (no reliable synthetic hang input).
- Advisory locks on network filesystems.
