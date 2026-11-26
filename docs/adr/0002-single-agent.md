# ADR-0002 — A single agent with a tool collection

- **Status:** Accepted
- **Context:** GAIA Level 1 tasks take 1–10 steps. Multi-agent designs (planner, researcher, critic) are fashionable.
- **Decision:** One Rig agent per task, with eight tools. A video "sub-agent" exists only as a tool that calls Gemini, because no other component can watch video.
- **Alternatives:** A planner-executor split; a critic agent; model routing.
- **Rationale:** Each extra agent adds tokens, latency, failure points and debugging surface, and there is no measured need. The trace of a single loop is easy to read.
- **Consequences:** If evaluation shows systematic answer-checking failures, add a *verification pass* (one tool-free call) before adding agents.
- **References:** [04-agent-design](../04-agent-design.md).
