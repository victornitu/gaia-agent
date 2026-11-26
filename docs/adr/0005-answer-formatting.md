# ADR-0005 — Answer formatting

- **Status:** Accepted
- **Context:** Scoring is by exact match. The course says not to include "FINAL ANSWER" in the submission. GAIA's official prompt asks the model to end with `FINAL ANSWER: …`.
- **Decision:**
  - The preamble contains GAIA's formatting rules verbatim.
  - Rust extracts the answer from a **marker line**: a line beginning (after markdown decoration) with `final answer` in any ASCII case and a colon. The marker is matched on the original string, never through an offset into a transformed copy (review finding P2-03: lowercasing changed byte lengths and caused a panic). Several markers with different answers are ambiguous and nothing is submitted. Normalisation removes only presentation that wraps the *whole* answer: emphasis, quotes, backticks or brackets without inner ones of the same kind; a sentence period that is not an abbreviation; whitespace.
  - The governor sends a final turn without exactly one answer back with specific feedback (missing or ambiguous), at most twice per attempt.
  - An answer containing a configured secret or a credential shape is quarantined, not rewritten.
  - Raw output, raw answer and validated answer are stored separately.
- **Alternatives:**
  - Rig structured output (`prompt_typed::<Answer>`): provider-dependent, and a JSON-wrapped answer still needs the same normalisation.
  - Aggressive normalisation (number reformatting, number words): changes meaning.
- **Consequences:** If the model ignores the protocol three times, the task is `NoAnswer`. Better visible than guessed.
- **References:** GAIA paper (arXiv:2311.12983); `src/agent/answer.rs`.
