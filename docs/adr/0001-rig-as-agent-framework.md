# ADR-0001 — Rig as the agent framework

- **Status:** Accepted (2026-11-26)
- **Context:** The assignment requires Rust and Rig. Rig 0.47.1 (released 2026-11-25) split into `rig-core` (contracts, providers), `rig-agent` (runtime) and a `rig` facade, and 0.x releases break APIs often.
- **Decision:** Depend on the `rig` facade, `=0.47.1` (exact pin), with features `reqwest, agent, derive, rustls`; add `test-utils` for tests only.
- **Alternatives:**
  - Depend on `rig-core` and `rig-agent` separately: more import noise, no benefit.
  - Write a custom loop over raw provider HTTP: reimplements tool dispatch, provider encodings and hooks.
  - Use the sans-I/O `AgentRun` stepper directly: maximum control, more code; we don't need cross-process suspension.
- **Rationale:** Rig provides the provider wires, the catalog (capabilities and prices), typed tools, hooks rich enough to express all our budgets, and a scripted mock model for tests.
- **Consequences:** Upgrades need deliberate migration (read `MIGRATING.md`). The docs teach 0.47 specifically.
- **References:** crates.io `rig`, `rig-core`, `rig-agent` 0.47.1; [03-rig-deep-dive](../03-rig-deep-dive.md).
