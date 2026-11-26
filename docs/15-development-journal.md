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
