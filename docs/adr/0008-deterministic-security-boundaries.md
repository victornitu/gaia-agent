# ADR-0008 — Deterministic security boundaries

- **Status:** Accepted
- **Decision:** No security property depends on model behaviour. Controls live in:
  - the DNS resolver, redirect policy and byte limits (SSRF and exhaustion);
  - the tool set (no privileged tools exist), **and** the integrity policy inside the shared HTTP client, because a general tool can reach what a privileged tool would (amended 2026-11-26, review P1-02; see ADR-0013);
  - the governor and run ledger (budgets, with explicit scopes: ADR-0011);
  - Askama and CSP (XSS);
  - OIDC, the allow-list and CSRF (who may act);
  - candidate-bound, atomically acquired submission (irreversible actions: ADR-0012);
  - `Secret` and `Redactor` (leaks).
  The preamble's untrusted-content warning and integrity rules are defence in depth only.
- **Lesson (2026-11-26):** placing a control outside the model is necessary but not sufficient. The control must also be correct under retries, concurrency and cancellation, and backed by tests that exercise those conditions. See [18](../18-lessons-from-independent-review.md).
- **Rationale:** A model can be persuaded; a resolver can't.
- **References:** [10-security](../10-security-and-threat-model.md), [09](../09-deterministic-vs-probabilistic.md).
