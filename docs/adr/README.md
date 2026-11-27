# Architecture decision records

| ADR | Decision | Status |
| --- | --- | --- |
| [0001](0001-rig-as-agent-framework.md) | Rig 0.47.1 (facade crate, pinned exactly) | Accepted |
| [0002](0002-single-agent.md) | One agent with tools, not multi-agent | Accepted |
| [0003](0003-model-provider-strategy.md) | Model as configuration through Rig's catalog | Accepted (extended by 0016) |
| [0004](0004-tool-design.md) | Typed, bounded, per-task tools | Accepted |
| [0005](0005-answer-formatting.md) | GAIA text protocol + deterministic, line-oriented extraction | Accepted (amended 2026-11-26) |
| [0006](0006-evaluation-persistence.md) | JSON files per run; attempt history as the only authority; durable writes; run locks | Accepted (amended 2026-11-26, 2026-11-27) |
| [0007](0007-code-execution-policy.md) | Python only inside WASI/wasmtime, per-run deadlines | Accepted; tests executed (amended 2026-11-26) |
| [0008](0008-deterministic-security-boundaries.md) | All security controls outside the model | Accepted (amended 2026-11-26) |
| [0009](0009-authentication-authorization.md) | HF OIDC + admin allow-list + CSRF | Accepted |
| [0010](0010-hugging-face-deployment.md) | Docker Space, single binary | Accepted (source published; hosted runtime blocked by Space hardware) |
| [0011](0011-execution-budget-scopes.md) | Run, task and attempt budget scopes; one task ledger; unknown-cost policy | Accepted (amended 2026-11-27) |
| [0012](0012-atomic-submission.md) | Candidate-bound, atomically acquired submission; whole-history rule | Accepted (amended 2026-11-27) |
| [0013](0013-benchmark-integrity-policy.md) | Benchmark integrity: instruction, enforcement, evidence | Accepted |
| [0014](0014-experiment-identity.md) | Experiment identity (prices, build-content digest) and append-only attempt history | Accepted (amended 2026-11-27) |
| [0015](0015-permissive-dependency-licensing.md) | Apache-2.0 with permissive dependencies only; generated notices | Accepted |
| [0016](0016-model-identity-and-transport.md) | Model identity separate from transport: protocol, endpoint, remote id, credential, operator metadata | Accepted |
