# ADR-0011 — Execution budget scopes

- **Status:** Accepted (2026-11-26, independent review P1-01); amended 2026-11-27 (second review R2-P1-01, R2-P2-01)
- **Context:** Budgets were enforced by an object created per attempt, so a transient error reset them. Each phase had its own relative timeout. The forced answer bypassed the governor. Run spend ignored failed attempts and counted unknown costs as zero.
- **Decision:** Three explicit scopes (see `src/agent/budget.rs`):
  - **Run:** a ledger in the evaluator. A task starts only if known spend of every persisted attempt + reservations of running tasks + the task's ceiling (`MAX_COST_USD_PER_TASK`) fits `MAX_COST_USD_PER_RUN`.
  - **Task:** one `Governor` and one `TaskLedger` for all attempts and the forced answer; one absolute deadline (`TaskControl`). One model request and `min(timeout/5, 60 s)` are reserved for the forced answer, which is admitted only if its projection fits.
  - **Attempt:** Rig `max_turns`, duplicate detection, format retries.

  Costs that cannot be estimated are refused while a cap is active (`UNKNOWN_COST_POLICY=refuse`), unless the operator chooses `allow`.

  **Amendment (2026-11-27).** The task's money lives in one place: the `TaskLedger`. It admits every billable operation (model requests, the forced answer, search, transcription, video) against `known + unreported + in-flight + this operation + forced-answer reserve <= task cap`, under one lock. Unreported or partially reported usage is charged at its projection. The run ledger's admission has three outcomes (admit, wait for a settlement, unaffordable), so temporary reservations never end a run. Each attempt's reservation is persisted in its start record before any billable work (ADR-0006).
  **Amendment (2026-11-27, gateway review GW-P3-01).** A fourth, per-request constraint sits beside the three scopes: each model request, including the forced answer, must fit the model's **input capacity** (estimated input tokens) and **context window** (estimated input plus requested output), when known. It is not a budget, since nothing accumulates, and a request that does not fit is not sent, with the reason traced. Estimates use the governor's existing projection (reported usage plus new tool output, 4 characters per token before the first response, images at a fixed 1,600-token allowance). Nothing is truncated or compacted.
- **Alternatives:**
  - A persistent two-phase financial ledger: heavier than needed with a single-writer run lock. (The durable start record gives the crash evidence such a ledger would.)
  - Pricing secondary services into the governor as a third counter: the original defect, two counters for one budget.
  - Hard cancellation at the deadline without a forced answer: wastes evidence already paid for.
  - Counting unknown costs as zero: silently unsafe.
- **Consequences:**
  - Request, tool and service counts and the deadline are exact.
  - Tokens and cost are projected and can overshoot by one request.
  - Real spend can only be bounded by a provider-side limit.
  - Operators must supply per-call prices for paid secondary services, or choose `allow`.
- **References:** [17 § P1-01](../17-independent-review-and-remediation.md#p1-01--execution-budgets-across-the-task-lifecycle), [18 § 1–3](../18-lessons-from-independent-review.md), `tests/budget.rs`.
