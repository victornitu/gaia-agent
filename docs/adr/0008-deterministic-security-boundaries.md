# ADR-0008 — Deterministic security boundaries

- **Status:** Accepted
- **Decision:** No security property depends on model behaviour. Controls live in:
  - the DNS resolver, redirect policy and byte limits (SSRF and exhaustion);
  - the tool set (no privileged tools exist);
  - the governor (budgets);
  - Askama and CSP (XSS);
  - OIDC, the allow-list and CSRF (who may act);
  - the submission state machine (irreversible actions);
  - `Secret` and `Redactor` (leaks).
  The preamble's untrusted-content warning is defence in depth only.
- **Rationale:** A model can be persuaded; a resolver can't.
- **References:** [10-security](../10-security-and-threat-model.md), [09](../09-deterministic-vs-probabilistic.md).
