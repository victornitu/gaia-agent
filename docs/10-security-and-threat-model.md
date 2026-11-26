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
| Prompt injection → wrong answer | A page lies | Not fully preventable; preamble guidance; cross-checking | Residual risk |
| **SSRF** | `fetch_url http://169.254.169.254/…`, `localhost`, `10.x`, IPv6 forms, `0x7f000001` | `validate_url` (scheme, credentials, port allow-list, IP literal classification); `PublicOnlyResolver` is the only resolver (no proxy) | `net::tests::*`, agent SSRF test |
| SSRF via redirect | A public URL 302-redirects to an internal one | Custom redirect policy re-validates each hop; ≤5 hops | Policy code; same validator |
| SSRF via DNS rebinding | A hostname resolves public, then private | Filtering happens **in** the resolver that supplies the connect addresses; there is no separate check-then-connect | `resolver_refuses_hosts_that_resolve_to_loopback` |
| SSRF via other tools | Wikipedia `lang` → host; YouTube URL | Language-code allow-pattern; YouTube canonicalisation with an id check | `video::tests`, input validation |
| **Path traversal** | Attachment named `../../etc/passwd`; task id `../submit`; run id `..` | `safe_file_name`; attachments written only under our names into a fresh temp dir; task and run ids validated before any path or URL use | `attachments::safe_file_names_cannot_escape`, `gaia::task_ids_cannot_traverse_paths`, `store::run_ids_are_validated`, `web::invalid_run_ids_are_not_found` |
| Archive bombs and slip | Zip with huge or `../` members | In-memory only; ≤200 members; ≤64 MiB per member and total (bounded by `take`); no nested archives | `decompression_bombs_are_refused`, `archive_members_are_listed_without_touching_disk` |
| Parser crashes | Malformed PDF | `spawn_blocking` + `catch_unwind`; errors become tool errors | `corrupt_pdfs_fail_without_panicking` |
| **Arbitrary code execution** | `.py` attachment; model-written code | Only inside WASI CPython: no sockets, read-only `/data`, empty environment, fuel, memory and epoch limits; the interpreter's SHA-256 is pinned | `sandbox::tests` (**not run in development; see below**) |
| Resource exhaustion | Huge downloads, long pages, loops | Streamed byte limits; paged tool output; turn, token, tool and time budgets; 64 KiB form-body limit | Agent budget tests |
| **Runaway cost** | Loops, a malicious visitor starting runs | Budgets; per-run cost cap; one job at a time; only admins can start runs | `cost_budget_stops_the_run`, web auth tests |
| **Unauthorized runs and submissions** | An anonymous or non-owner visitor | OIDC sign-in; `ADMIN_USERS` allow-list (default: the Space owner); every POST needs a CSRF token bound to the session | `web::run_data_and_actions_require_an_administrator`, `local_dev_admin_still_needs_a_csrf_token` |
| Identity spoofing | `X-Forwarded-User`, cookies | Identity only from the verified ID token (signature, iss, aud, exp, nonce); session id rotated at sign-in | `huggingface_mode_does_not_trust_client_supplied_identity` |
| OAuth CSRF and code injection | A forged callback | `state` compared in constant time and consumed once; PKCE S256; nonce | Code review (live OIDC untested) |
| Local-dev mode left on | `AUTH_MODE=local-dev` in a deployment | Refused when `SPACE_ID` is set, or when the bind address is not loopback | `config::local_dev_auth_is_refused_on_a_space`, `…_requires_loopback` |
| **XSS** | A question or page containing `<script>` shown in the inspector | Askama auto-escaping; CSP `default-src 'none'; style-src 'self'` (no scripts at all); `nosniff` | `web::public_pages_are_readable_and_escaped`, `security_headers_are_set` |
| Clickjacking | Embedding the app | `frame-ancestors 'self' https://huggingface.co` | Header test |
| **Secret leakage** | `Debug` output, traces, error pages | `Secret` newtype (redacted `Debug`/`Display`); `Redactor` (configured values + key-shaped patterns) on traces and errors; keys only in headers, never in URLs; secrets passed at runtime, not baked into the image | `config::secrets_never_appear_in_debug_output`, `redact::tests` |
| Answer publication | Public visitors browsing runs | Run, trace, export and submission pages are admin-only; `data/` is git-ignored | `web::run_data_and_actions_require_an_administrator` |
| Duplicate or uncertain submission | Retry after a timeout | `Pending` written first; one POST; `Uncertain` blocks further attempts until a human forces one | `timed_out_submission_is_uncertain_and_blocks_retries` |
| Cross-task leakage | Concurrent tasks | One agent, tool set, page cache and temp dir per task | Design |

## Dependency review

- `cargo audit` (advisory DB of 2026-11-26): **1 vulnerability, accepted with a justification**: RUSTSEC-2023-0071 (Marvin attack on `rsa` private-key operations). It is reached only through `openidconnect`, which uses `rsa` to *verify* signatures with public keys; we hold no RSA private key. Recorded in `.cargo/audit.toml`. There are 8 "unmaintained" warnings: `chrono`, `chrono-tz` (transitive), `paste`, `ttf-parser` (pdf-extract), `basic-toml` (askama build time), `humantime`, `number_prefix`, `unsafe-libyaml`. None is a known vulnerability; `chrono` is a direct dependency and could be replaced with `jiff` later.
- `#![forbid(unsafe_code)]` applies to this crate (`[lints.rust] unsafe_code = "forbid"`).
- The WASI interpreter is a third-party binary (VMware Labs, 2023), pinned by SHA-256 in code, in the Dockerfile (`ADD --checksum`) and in the fetch script.

## Residual risks

- **Answer quality under adversarial content** cannot be guaranteed; a convincing false page can mislead the model.
- **The sandbox tests were not executed** in the development session. The isolation argument rests on WASI preview 1 semantics (no socket API; capability-based filesystem) and wasmtime's limits. Run `cargo test sandbox` before relying on it.
- **Sessions are in memory**: a restart signs users out, and only one replica is supported. Hugging Face suggests signing cookies with `SPACE_SIGNING_SECRET` for restarts and replicas; that is not implemented.
- **Third-party cookies**: inside the Space iframe, some browsers block the session cookie. Sign-in opens in a new tab, and opening `https://<space>.hf.space` directly always works.
- **The cost cap is an estimate** from list prices; an in-flight task can overshoot it by up to the per-task token budget.
- **Live OIDC is untested** (no OAuth app locally). The library verifies tokens, but the HF-specific claim mapping (`preferred_username`) is an assumption until the first live sign-in.
- **Search and video providers** see the queries and URLs the model chooses.
