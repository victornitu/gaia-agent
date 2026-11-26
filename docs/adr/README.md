# Architecture decision records

| ADR | Decision | Status |
| --- | --- | --- |
| [0001](0001-rig-as-agent-framework.md) | Rig 0.47.1 (facade crate, pinned exactly) | Accepted |
| [0002](0002-single-agent.md) | One agent with tools, not multi-agent | Accepted |
| [0003](0003-model-provider-strategy.md) | Model as configuration through Rig's catalog | Accepted |
| [0004](0004-tool-design.md) | Typed, bounded, per-task tools | Accepted |
| [0005](0005-answer-formatting.md) | GAIA text protocol + deterministic extraction | Accepted |
| [0006](0006-evaluation-persistence.md) | JSON files per run and task | Accepted |
| [0007](0007-code-execution-policy.md) | Python only inside WASI/wasmtime | Accepted (tests pending) |
| [0008](0008-deterministic-security-boundaries.md) | All security controls outside the model | Accepted |
| [0009](0009-authentication-authorization.md) | HF OIDC + admin allow-list + CSRF | Accepted |
| [0010](0010-hugging-face-deployment.md) | Docker Space, single binary | Accepted (deployment pending approval) |
