# ADR-0005 — Answer formatting

- **Status:** Accepted
- **Context:** Scoring is by exact match. The course says not to include "FINAL ANSWER" in the submission. GAIA's official prompt asks the model to end with `FINAL ANSWER: …`.
- **Decision:**
  - The preamble contains GAIA's formatting rules verbatim.
  - Rust extracts the text after the last `FINAL ANSWER` marker (first line only) and normalises only presentation: emphasis, wrapping quotes, backticks or brackets, a sentence period that is not an abbreviation, whitespace.
  - The governor sends a final turn without the marker back with feedback, at most twice.
  - Raw output, raw answer and validated answer are stored separately.
- **Alternatives:**
  - Rig structured output (`prompt_typed::<Answer>`): provider-dependent, and a JSON-wrapped answer still needs the same normalisation.
  - Aggressive normalisation (number reformatting, number words): changes meaning.
- **Consequences:** If the model ignores the protocol three times, the task is `NoAnswer`. Better visible than guessed.
- **References:** GAIA paper (arXiv:2311.12983); `src/agent/answer.rs`.
