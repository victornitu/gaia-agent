# ADR-0011 — Execution budget scopes

- **Status:** Accepted (2026-11-26, independent review P1-01)
- **Context:** Budgets were enforced by an object created per attempt, so a transient error reset them. Each phase had its own relative timeout. The forced answer bypassed the governor. Run spend ignored failed attempts and counted unknown costs as zero.
- **Decision:** Three explicit scopes (see `src/agent/budget.rs`):
  - **Run:** a ledger in the evaluator. A task starts only if known spend of every persisted attempt + reservations of running tasks + the task's ceiling (`MAX_COST_USD_PER_TASK`) fits `MAX_COST_USD_PER_RUN`.
  - **Task:** one `Governor` and one `ServiceMeter` for all attempts and the forced answer; one absolute deadline (`TaskControl`). One model request and `min(timeout/5, 60 s)` are reserved for the forced answer, which is admitted only if its projection fits.
  - **Attempt:** Rig `max_turns`, duplicate detection, format retries.

  Costs that cannot be estimated are refused while a cap is active (`UNKNOWN_COST_POLICY=refuse`), unless the operator chooses `allow`.
- **Alternatives:**
  - A persistent two-phase financial ledger: heavier than needed with a single-writer run lock.
  - Hard cancellation at the deadline without a forced answer: wastes evidence already paid for.
  - Counting unknown costs as zero: silently unsafe.
- **Consequences:**
  - Request, tool and service counts and the deadline are exact.
  - Tokens and cost are projected and can overshoot by one request.
  - Real spend can only be bounded by a provider-side limit.
  - Operators must supply per-call prices for paid secondary services, or choose `allow`.
- **References:** [17 § P1-01](../17-independent-review-and-remediation.md#p1-01--execution-budgets-across-the-task-lifecycle), [18 § 1–3](../18-lessons-from-independent-review.md), `tests/budget.rs`.
