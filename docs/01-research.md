# 01 — Research notes

All sources were consulted on **2026-11-26**. Each fact is marked:

- **[V]** — verified, against a live endpoint, source code or official documentation.
- **[A]** — an assumption or proposal.

## Assignment requirements

| Fact | Source |
| --- | --- |
| [V] Passing requires "30% or higher on the benchmark". | https://huggingface.co/learn/agents-course/unit4/introduction |
| [V] 20 questions "extracted from the level 1 questions of the validation set from GAIA", filtered by the tools and steps needed. | https://huggingface.co/learn/agents-course/unit4/hands-on |
| [V] Scoring is by **exact match**; do not include the text "FINAL ANSWER" in submissions. | hands-on page |
| [V] `agent_code` is the Space URL `.../tree/main`, "so please keep your space public". | hands-on page |
| [V] The pages state no submission limit and no deadline. | hands-on page |
| [V] The leaderboard is https://huggingface.co/spaces/agents-course/Students_leaderboard, "meant for fun", and entries may be reviewed. | hands-on page |

## Scoring API contract

Verified from `GET https://agents-course-unit4-scoring.hf.space/openapi.json` and live calls:

- [V] `GET /questions` returns 20 objects `{task_id, question, Level, file_name}`. `Level` is a string and `file_name` is `""` when there is no attachment.
- [V] `GET /random-question` returns one such object. `GET /files/{task_id}` returns the attachment bytes.
- [V] `POST /submit` takes `Submission {username (minLength 1), agent_code (minLength 10), answers: [AnswerItem]}`. `AnswerItem.submitted_answer` may be a string, an integer or a number.
- [V] `ScoreResponse {username, score, correct_count, total_attempted, message, timestamp}`. Errors use `{detail: string}`, and validation errors use `{detail: [ValidationError]}`.
- [A] Repeated submissions overwrite the leaderboard entry. Not tested, because testing it would mean submitting.

### Capabilities the questions need

I read the question set only for the general capabilities it requires, never for answers:

| Capability | Questions (count) |
| --- | --- |
| Web and Wikipedia research, often "as of" a date or version | ~11 |
| YouTube video content | 2 |
| Images (a chess position) | 1 |
| Audio (mp3 voice memos) | 2 |
| Code attachment (.py) | 1 |
| Spreadsheet (.xlsx) | 1 |
| Pure reasoning or text manipulation | ~3 |

## Toolchain

- [V] Rust stable is **1.100.0** (2026-11-09). The machine had 1.97.1; `rust-toolchain.toml` pins 1.100.0.
- [V] Docker 29.9.2 is available, Podman is not. The `rust:1.100-slim-bookworm` image exists.
- [V] No `ffmpeg`, `tesseract`, `pdftotext` or `yt-dlp` on the host. None of them are needed by the final design.

## Rig

- [V] The latest release is **0.47.1** (crates.io, 2026-11-25); 0.47.0 came out on 2026-11-20. Its MSRV is 1.97.1.
- [V] **Since 0.37 Rig is split into crates.** `rig-core` (library name `rig_core`) holds provider-agnostic contracts and providers. `rig-agent` holds "Rig's classic agent runtime". The `rig` facade re-exports both. Source: the crates' READMEs and `src/lib.rs`.
- [V] Providers in `rig-core` include Anthropic, OpenAI, Gemini, Groq, Mistral, OpenRouter, xAI, DeepSeek, Ollama, Hugging Face and others (`src/providers/`).
- [V] `Catalog::builtin().connect("vendor/model")` builds a `DynModel<Completion>` from a reference, with prices and capabilities from a bundled models.dev snapshot generated on 2026-11-23 (`src/catalog/`).
- [V] Agent API: `AgentBuilder::new(model).preamble(..).tool(T).add_hook(H).build()`, then `agent.prompt(msg).max_turns(n).await` → `PromptResponse { usage, completion_calls, messages, .. }`.
- [V] Typed tools: `trait Tool { const NAME; type Args: Deserialize; type Output: IntoToolOutput; type Error; fn description; fn parameters; fn call(&self, &mut ToolContext, Args) }`. Tool output may be multimodal (`ToolOutput::content` with images).
- [V] Hooks: `AgentHook` with `on_completion_call`, `on_model_select`, `on_dispatch`, `on_outcome`, `on_model_turn_finished`, `on_invalid_tool_call`, `on_run_start`, `on_run_settled` and others. The actions available include stop, skip, patch, `retry_with_feedback`, and rewriting tool output.
- [V] Structured output: `output_schema::<T>()` and `prompt_typed::<T>()` (native schema or an output tool).
- [V] Multimodal input: `UserContent::{Image, Audio, Video, Document}`. Gemini encodes `Video` URLs as file parts.
- [V] Transcription: `OpenAI::new(key).transcription("whisper-1")` and `groq::new(key)`.
- [V] Testing: the `test-utils` feature provides `MockCompletionModel` and `MockTurn`. The separate `rig-cassette` crate provides record and replay.
- [V] Generation options: `GenerationOptions::cache(CacheRetention::Short)` and `.reasoning(Effort::…)`.
- [V] Catalog facts: `temperature: false` for the Claude 5.x and GPT-5.5 models, so no sampling parameters are sent.

## Hugging Face Spaces

| Fact | Source |
| --- | --- |
| [V] Docker Spaces default to `app_port` 7860, and the container runs as UID 1000. | https://huggingface.co/docs/hub/spaces-sdks-docker |
| [V] Variables are build args and runtime environment variables; secrets are runtime environment variables (or build-time secret mounts). | same |
| [V] Outbound traffic is allowed only to ports 80, 443 and 8080. | https://huggingface.co/docs/hub/spaces-overview |
| [V] `hf_oauth: true` injects `OAUTH_CLIENT_ID`, `OAUTH_CLIENT_SECRET` (marked *deprecated: use PKCE*), `OAUTH_SCOPES` (always `openid profile`), `OPENID_PROVIDER_URL` and `SPACE_SIGNING_SECRET`. | https://huggingface.co/docs/hub/spaces-oauth |
| [V] The redirect URI may be any URL on the Space. The sign-in button should use `target=_blank` because of iframe cookie issues. | same |
| [V] Built-in variables include `SPACE_ID`, `SPACE_HOST` and `SPACE_AUTHOR_NAME`. | spaces-overview |
| [V] The disk is ephemeral. The old persistent storage feature "is no longer available"; Storage Buckets mount at a path you choose. | spaces-storage, spaces-config-reference |
| [V] CPU Basic offers 2 vCPU and 16 GB RAM for free, with a 50 GB non-persistent disk. Free Spaces sleep when unused. | spaces-overview |
| [V] "Gradio and Docker Spaces run on compute and require a paid plan to create." | spaces-overview |

## Libraries chosen

Versions are those in `Cargo.lock`.

| Need | Choice | Why |
| --- | --- | --- |
| HTTP | reqwest 0.13 (rustls) | Rig already uses it, so there is one HTTP stack. A custom DNS resolver enables the SSRF defence. |
| Web | axum 0.8, tower-sessions 0.15, askama 0.16 | Small and maintained. Askama compiles templates and escapes HTML. |
| OIDC | openidconnect 4.1 (no default features) | Discovery, PKCE, nonce and ID-token verification, with a 15-line adapter to our reqwest. |
| Spreadsheets | calamine 0.38 | Pure Rust; xlsx is streamed. Legacy xls, xlsb and ods are refused (2026-11-27, R2-SEC-2). |
| PDF | pdf-extract 0.12 | Pure Rust. It can panic on bad input, so calls are wrapped in `catch_unwind`. |
| DOCX/PPTX | zip 9 + quick-xml 0.42 | OOXML is zipped XML, so no extra dependency is needed. |
| HTML → text | html2text 0.17 | Renders tables as text, which matters for Wikipedia. |
| File types | infer 0.22 | Identifies files by magic number, not by name. |
| Calculator | our own parser (`src/tools/calculator.rs`) | Replaced evalexpr 14 (AGPL-3.0-only) on 2026-11-27; see [19](19-second-independent-review.md). |
| Chess | cozy-chess 0.3.4 (MIT) | Replaced shakmaty 0.30 (GPL-3.0-or-later) on 2026-11-27. |
| Python | wasmtime 51 + CPython 3.12 WASI build (VMware Labs) | Real isolation without containers. See [ADR-0007](adr/0007-code-execution-policy.md). |

## Open questions

- **[V, 2026-11-27] Pricing plan for Docker Spaces.** Git accepted a push changing `sdk:` to `docker` on the existing free Space. The Space kept its ZeroGPU hardware, and Hugging Face then reported `CONFIG_ERROR` ("ZeroGPU is only available on Gradio SDK"). Moving to CPU Basic required a PRO subscription. See [12 § Hosting status](12-deployment.md#hosting-status).
- **[A] HF ID-token claims.** I assume `preferred_username` is the HF username, as the OIDC standard and HF's docs suggest. This is untested live because no OAuth app is available locally.
- **[A] Gemini model name.** `gemini-3.8-flash` comes from Rig's constants and catalog, and accepting YouTube URLs is documented Gemini behaviour. Both are untested here (no key).
- **[A] Scoring normalisation.** The course says "exact match"; GAIA's own scorer normalises numbers and lists. The agent follows GAIA's formatting rules, so it scores correctly under either.
