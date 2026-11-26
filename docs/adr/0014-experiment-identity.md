# ADR-0014 — Experiment identity and attempt history

- **Status:** Accepted (2026-11-26, independent review P2-01, P2-02); amends ADR-0006
- **Context:** A resume used the current configuration under the original manifest, and a re-run overwrote the failed attempt, so runs could silently mix experiments and lose spend history.
- **Decision:**
  - **Identity.** An `Experiment` record covers app and Rig versions, model, generation settings, a prompt hash, tools and tool configuration, per-task limits and an integrity-policy hash. It is fixed at first execution, and its fingerprint is compared on every execution. A mismatch is refused, naming what differs.
  - **Source revision** (from `build.rs` or `GAIA_SOURCE_COMMIT`): a change is refused unless `--allow-source-change`, which is recorded in the manifest.
  - **History.** Every attempt is written append-only (`attempts/<task>.<n>.json`) before the effective result is replaced. Summaries take spend from all attempts.
  - **Excluded:** credentials and operational settings (concurrency, run cap, paths).
- **Alternatives:**
  - Allow mixed runs with per-task identity: complicates every comparison.
  - Recording the configuration without comparing it: what we had.
- **Consequences:**
  - A deliberate change of configuration means a new run.
  - Images built by Hugging Face record the source as `unknown`.
- **References:** [17 § P2-01](../17-independent-review-and-remediation.md#p2-01--resume-can-mix-experiments), [18 § 6–7](../18-lessons-from-independent-review.md), `src/eval/experiment.rs`.
