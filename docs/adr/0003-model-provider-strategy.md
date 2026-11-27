# ADR-0003 — Model provider strategy

- **Status:** Accepted; extended by [ADR-0016](0016-model-identity-and-transport.md) (custom endpoints and protocols, operator metadata)
- **Context:** The runtime must not depend on Claude Code. Credentials are unknown in advance.
- **Decision:** `AGENT_MODEL=vendor/model`, connected through `rig::catalog::Catalog::connect_with`, with the key read by our `Config` and passed explicitly. The default is `anthropic/claude-sonnet-5-5` ($2/$10 per M tokens). Haiku 5.5 is the economical option and Opus 5.5 the strongest reference. The catalog supplies tool and vision capability checks and the prices for cost estimates.
- **Alternatives:** Hard-code the Anthropic client; let Rig read keys from the environment.
- **Rationale:** Switching providers is a configuration change. Passing the key explicitly means tests built from a config map can never pick up a real key from the developer's shell (a real hazard found during development).
- **Consequences:** Models outside the catalog can't be priced; `doctor` says so.
- **References:** [06-model-providers](../06-model-providers.md).
