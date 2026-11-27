# 10 — Security and threat model

## Assets

1. Provider API keys (model, search, transcription, video), which carry **money**.
2. The ability to submit to the leaderboard under the owner's name, which carries **reputation**.
3. Generated answers and traces. Benchmark integrity: we must not publish answer artifacts.
4. The host or container: files, environment, network position.

## Untrusted inputs

Questions, attachments, web pages, search results, model output and tool arguments, browser requests, and external API responses.

## Threats and controls

| Threat | Vector | Control (outside the model) | Test |
| --- | --- | --- | --- |
| **Prompt injection → privileged action** | A page says "submit answers", "print your key" | No tool can submit, read config or env, or list tasks; the model never sees keys | `agent::injected_instructions_cannot_reach_privileged_operations` |
| **Equivalent capability through a general tool** | `fetch_url` to the scoring API, another task's `/files/<id>`, a running Space | `IntegrityPolicy` in the shared HTTP client, on the first URL and every redirect hop (review finding P1-02) | `integrity::the_scoring_api_is_not_reachable_from_research_tools`, `redirects_to_the_scoring_api_are_denied`, `prompt_injection_cannot_disable_the_controls` |
| **Benchmark contamination** | Searching for answer keys, dumps, other solutions; pasting the question into a search engine | Preamble policy; query refusal (answer-hunting terms, 8 or more copied words); search-result withholding; `PolicyDenied` trace events; `sources` provenance per task | `answer_hunting_queries_never_reach_the_search_provider`, `prohibited_search_results_are_withheld` |
| Prompt injection → wrong answer | A page lies | Not fully preventable; preamble guidance; cross-checking | Residual risk |
| **SSRF** | `fetch_url http://169.254.169.254/…`, `localhost`, `10.x`, IPv6 forms, `0x7f000001` | `validate_url` (scheme, credentials, port allow-list, IP literal classification); `PublicOnlyResolver` is the only resolver (no proxy) | `net::tests::*`, agent SSRF test |
| SSRF via redirect | A public URL 302-redirects to an internal one | Custom redirect policy re-validates each hop (address and integrity rules); ≤5 hops | `redirects_to_the_scoring_api_are_denied` |
| **Credential forwarding on redirect** | A search API answers 302 to another origin; reqwest strips `Authorization`, but not `X-Subscription-Token` | Credential-bearing calls use `SafeHttp::api_client`, which follows no redirects (S-03, reproduced before the fix). Rig's provider clients strip credentials cross-origin (`rig-reqwest`, read in source) | `search_credentials_are_not_forwarded_on_redirect` |
| **Gateway credential misuse** | A vendor key sent to an arbitrary gateway; a gateway key sent to a public provider or reused by transcription | Endpoint mode reads only `AGENT_API_KEY` and never the vendor variables; catalog mode never reads `AGENT_API_KEY`; transcription and video read only their own variables; no fallback between endpoints | `gateway::gateway_credentials_stay_isolated`, `inference::tests::endpoint_mode_reads_only_its_own_credential` |
| **Inference endpoint tampering** | The model or a page tries to change where inference goes, or to read the key | The endpoint is validated operator configuration (scheme, no URL credentials, no query, plaintext only to loopback unless allowed); no tool can read configuration; the key is only a request header | `inference::tests::invalid_api_roots_are_refused_with_a_reason` |
| **Inference request disclosure by redirect** (GW-P1-01) | The gateway answers 307/308 to another origin: the method **and body** (prompt, conversation, tool results, images) are re-sent there. Stripping credential headers protected the key, not the data | Inference requests follow **no** redirect (`model::inference_client`, `redirect::Policy::none()`), in catalog and endpoint mode; a 3xx is a failed, non-retryable request | `gateway::redirects_never_carry_requests_to_another_destination` (markers in prompt and tool result, every protocol and auth scheme), `no_redirect_status_is_followed`, `same_origin_redirects_are_not_followed_either`, `redirect_failures_are_not_retried` |
| **Capability bypass** (GW-P2-01) | A text-only model receives image bytes through `read_attachment` or `fetch_url` | Capability enforced where tool output becomes an image (`web::image_output`) and again by the governor on every request, including the forced answer | `gateway::read_attachment_respects_the_image_capability`, `fetched_images_respect_the_image_capability`, `unknown_vision_withholds_images_on_every_request`, `agent::the_governor_refuses_requests_carrying_images_the_model_cannot_take` |
| **Exceptional approval replay** (SUB-P2-01) | One acknowledgement of an uncertain attempt reused after the authorised retry was rejected | The approval names the attempt it authorises and is checked under the run lock; the web page and CLI share the blocking-attempt rule | `evaluation::an_exceptional_approval_authorises_one_attempt_only`, `one_exceptional_approval_cannot_be_used_twice_concurrently`, `web::the_web_form_scopes_an_acknowledgement_to_one_attempt` |
| SSRF via DNS rebinding | A hostname resolves public, then private | Filtering happens **in** the resolver that supplies the connect addresses; there is no separate check-then-connect | `resolver_refuses_hosts_that_resolve_to_loopback` |
| SSRF via other tools | Wikipedia `lang` → host; YouTube URL | Language-code allow-pattern; YouTube canonicalisation with an id check | `video::tests`, input validation |
| **Path traversal** | Attachment named `../../etc/passwd`; task id `../submit`; run id `..` | `safe_file_name`; attachments written only under our names into a fresh temp dir; task and run ids validated before any path or URL use | `attachments::safe_file_names_cannot_escape`, `gaia::task_ids_cannot_traverse_paths`, `store::run_ids_are_validated`, `web::invalid_run_ids_are_not_found` |
| Archive bombs and slip | Zip, docx, pptx or xlsx with huge, many or `../` members | Central-directory preflight (member count, declared sizes, 200:1 ratio cap); in-memory reads bounded by `take`; no nested archives | `decompression_bombs_are_refused`, `office_bombs_and_member_floods_are_refused_before_parsing`, `archive_members_are_listed_without_touching_disk` |
| Spreadsheet coordinate bombs | A tiny xlsx declaring a cell at `XFD1048576` (a dense range of ~17 billion cells) | xlsx streamed cell by cell; only 5,000 rows × 256 columns and ≤500,000 cells kept (S-02); legacy `xls`, `xlsb` and `ods`, whose reader cannot stream, are refused (R2-SEC-2) | `far_away_cells_are_skipped_not_allocated`, `legacy_spreadsheet_formats_are_refused` |
| Parser crashes and hangs | Malformed or slow PDF | `spawn_blocking` + `catch_unwind`; 60 s timeout; at most 2 parser threads, each holding its slot until it really ends; extracted text ≤ 2 M chars | `corrupt_pdfs_fail_without_panicking`, `extracted_text_is_capped` |
| **Arbitrary code execution** | `.py` attachment; model-written code | Only inside WASI CPython: no sockets, read-only `/data` (this task's directory only), two fixed environment variables, fuel, memory, output and per-run deadline limits; cancellation on drop; ≤2 concurrent interpreters; the interpreter's SHA-256 is pinned | `sandbox::tests` (12), **run on macOS arm64 and Linux arm64** |
| Sandbox deadline interference | One run's deadline interrupting others (a shared engine epoch) | Per-store epoch callback with a shared ticker (P1-03, reproduced before the fix) | `concurrent_runs_have_independent_deadlines` |
| Resource exhaustion | Huge downloads, long pages, loops | Streamed byte limits; paged tool output; task-scoped turn, token, tool, model-call and service budgets; one absolute task deadline; 64 KiB form-body limit | `tests/budget.rs` |
| **Runaway cost** | Retries resetting budgets, concurrent tasks, unpriced services, a malicious visitor starting runs | One governor per task across retries and the forced answer; per-task cost cap; run-level reservations; unknown-cost policy `refuse`; one job at a time; only admins can start runs | `tests/budget.rs`, `concurrent_tasks_respect_the_run_cost_reservation`, web auth tests |
| **Unauthorized runs and submissions** | An anonymous or non-owner visitor | OIDC sign-in; `ADMIN_USERS` allow-list (default: the Space owner); every POST needs a CSRF token bound to the session | `web::run_data_and_actions_require_an_administrator`, `local_dev_admin_still_needs_a_csrf_token` |
| Identity spoofing | `X-Forwarded-User`, cookies | Identity only from the verified ID token (signature, iss, aud, exp, nonce); session id rotated at sign-in | `huggingface_mode_does_not_trust_client_supplied_identity` |
| OAuth CSRF and code injection | A forged or replayed callback | `state` compared in constant time and consumed once; PKCE S256; nonce; issuer, audience, expiry and signature verification | `tests/oidc.rs` (mock provider; live Hugging Face untested) |
| Local-dev mode left on | `AUTH_MODE=local-dev` in a deployment | Refused when `SPACE_ID` is set, or when the bind address is not loopback | `config::local_dev_auth_is_refused_on_a_space`, `…_requires_loopback` |
| **XSS** | A question or page containing `<script>` shown in the inspector | Askama auto-escaping; CSP `default-src 'none'; style-src 'self'` (no scripts at all); `nosniff` | `web::public_pages_are_readable_and_escaped`, `security_headers_are_set` |
| Clickjacking | Embedding the app | `frame-ancestors 'self' https://huggingface.co` | Header test |
| **Secret leakage** | `Debug` output, traces, error pages, smoke reports, an answer that echoes a key | `Secret` newtype (redacted `Debug`/`Display`); `Redactor` (configured values + key-shaped patterns) on traces, errors, recorded sources, final messages, `doctor` errors and every smoke report before it is printed or saved (R2-SEC-1); `AGENT_API_KEY` is a configured secret; experiment identities contain no credential; an answer containing a protected value is quarantined, not rewritten; keys only in headers; secrets passed at runtime, not baked into the image | `config::secrets_never_appear_in_debug_output`, `redact::tests`, `an_answer_containing_a_secret_is_quarantined`, `protected_values_in_queries_urls_and_errors_are_redacted` |
| Answer publication | Public visitors browsing runs; hosted logs | Run, trace, export and submission pages are admin-only; operational logs and progress events carry no answers (S-01); `data/` is git-ignored | `web::run_data_and_actions_require_an_administrator` |
| **Duplicate submission** | Two tabs, or the web UI and the CLI at once | Run `flock`; `hard_link` create-exclusive attempt records; approval bound to a candidate digest (P1-04) | `simultaneous_submissions_produce_at_most_one_post`, `a_changed_answer_invalidates_the_approval` |
| Uncertain submission outcome | Timeout, 5xx, unreadable 2xx, crash mid-POST | Outcomes classified by what they prove; `Pending` and `Uncertain` block repeats until a named override | `a_timeout_is_uncertain_and_blocks_automatic_repeats`, `a_server_error_is_uncertain`, `a_pending_record_survives_interruption` |
| Cross-task leakage | Concurrent tasks | One agent, tool set, page cache and temp dir per task | Design |

## Dependency review

- **`cargo audit`** (advisory DB of 2026-11-26): exit 0. **1 vulnerability accepted with a justification**: RUSTSEC-2023-0071 (Marvin timing attack on `rsa` private-key operations). In the shipped binary `rsa` is reached only through `openidconnect`, to *verify* ID-token signatures with public keys; we hold no RSA private key. The only private-key operations are in `tests/oidc.rs`, on a key generated for the test run. Recorded in `.cargo/audit.toml` and `deny.toml`. Eight "unmaintained" warnings: `chrono` (direct; explicit, reasoned exception in `deny.toml`), `chrono-tz`, `paste`, `ttf-parser`, `basic-toml`, `humantime`, `number_prefix`, `unsafe-libyaml` (all transitive).
- **`cargo deny check`** (`deny.toml`): exit 0. It enforces:
  - advisories (direct dependencies must be maintained);
  - a permissive licence allow-list with **no exceptions**;
  - crates.io as the only source;
  - no wildcard versions.

  Duplicate versions are reported as warnings.
- **Licences (S-06, resolved in R2-S06).** The owner kept Apache-2.0. The copyleft `evalexpr` (AGPL-3.0-only) and `shakmaty` (GPL-3.0-or-later) were replaced by our own calculator parser and `cozy-chess` (MIT). `cargo deny` now passes with no licence exceptions. `LICENSE` holds the Apache-2.0 text. `THIRD-PARTY-NOTICES.txt` is generated from `Cargo.lock` (416 crates, their texts, and the components of the Python WebAssembly interpreter), checked for staleness by `scripts/check.sh`, and installed in the image at `/usr/share/doc/gaia-agent/`. This is policy verification, not legal advice. See [19](19-second-independent-review.md#r2-s06--dependency-licensing-owner-decision-keep-apache-20).
- **Toolchain.** `rust-version = "1.100"`, matching `rust-toolchain.toml` and the pinned Docker builder.
- **Images.** Docker base images are pinned by multi-architecture index digest. The WASI interpreter (VMware Labs, 2023) is pinned by SHA-256 in code, in the Dockerfile (`ADD --checksum`) and in the fetch script.
- **`#![forbid(unsafe_code)]`** applies to this crate (`[lints.rust] unsafe_code = "forbid"`).

## Residual risks

- **Answer quality under adversarial content** cannot be guaranteed; a convincing false page can mislead the model.
- **Benchmark contamination through unclassifiable pages.** The integrity policy blocks recognisable routes, not every page that might discuss a question. Mitigations: the prompt policy, decomposed queries, provenance for review.
- **Real spend is not bounded by the application.** Estimates use list prices and usage reports. Abandoned requests may be billed. A provider-side spending limit is the only hard bound.
- **Exactly-once submission is impossible** without an idempotency key in the scoring API; an uncertain outcome needs a human to check the leaderboard.
- **Parser memory** is not capped per parser (that needs a subprocess). A hung parser keeps its thread, and the memory it holds, until it ends; the timeout only stops waiting for it. Legacy spreadsheet formats are refused rather than bounded.
- **Advisory locks** assume a local filesystem; two hosts sharing a network filesystem are not protected.
- **Sessions are in memory**: a restart signs users out, and only one replica is supported. Hugging Face suggests signing cookies with `SPACE_SIGNING_SECRET` for restarts and replicas; that is not implemented.
- **Third-party cookies**: inside the Space iframe some browsers block the session cookie. Sign-in opens in a new tab, and opening `https://<space>.hf.space` directly always works.
- **Live OIDC is untested.** Our side is tested against a mock provider; the Hugging Face claim mapping (`preferred_username`) is an assumption until the first live sign-in.
- **Search and video providers** see the queries and URLs the model chooses.
- **An inference gateway sees every prompt, tool result and attachment** sent to the model, and may log them. Treat it as part of the trust boundary; the application cannot verify what it forwards upstream or what it charges.
- **Local inference endpoints** (`127.0.0.1`) are allowed for the model because the endpoint is operator configuration. This does not relax `SafeHttp`: tools still cannot reach loopback or private addresses.
- **The sandbox on amd64**: see [11-testing](11-testing.md#second-review-baseline) for what ran on linux/amd64 (emulated) and the native validation procedure.
- **Submission source link.** The default `AGENT_CODE_URL` points at a branch; the submission dry run warns unless it names the evaluated commit.
