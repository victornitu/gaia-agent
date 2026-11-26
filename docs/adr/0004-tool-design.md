# ADR-0004 — Tool design

- **Status:** Accepted
- **Decision:**
  - Each tool is a Rust type implementing `rig::tool::Tool`, with typed `Args` and a schemars-derived schema.
  - Error messages are written for the model and made visible on purpose (`ToolExecutionError::new` / `refused`).
  - Long content is paged (`offset`, `find`).
  - Tools are built per task, with per-task state in an `Arc<TaskContext>`.
  - All HTTP goes through `SafeHttp`.
  - Deterministic tools are used wherever correctness is checkable: calculator, Wikipedia revisions, chess rules, spreadsheet parsing.
- **Alternatives:**
  - Provider-hosted tools (e.g. a provider's web search): limits, SSRF rules and traces would be out of our hands.
  - A generic "shell" tool: unsafe.
  - Dumping whole pages: context blow-up.
- **Consequences:** More tools to maintain, but each can be tested in isolation.
- **References:** [05-tool-system](../05-tool-system.md).
