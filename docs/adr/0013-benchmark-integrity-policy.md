# ADR-0013 — Benchmark-integrity policy

- **Status:** Accepted (2026-11-26, independent review P1-02)
- **Context:** No *privileged* tool reached the scoring API, but `fetch_url` (a general capability) could reach it, along with other tasks' attachments, running Spaces and answer dumps. The runtime prompt did not state the integrity rules.
- **Decision:** Three layers.
  1. **Instruction:** a benchmark-integrity section in the preamble.
  2. **Enforcement:** `IntegrityPolicy` inside `SafeHttp` (every model-directed URL and every redirect hop):
     - blocks the configured scoring origin, the course scoring host and all `*.hf.space` apps;
     - blocks benchmark or assignment paths on code and dataset hosts;
     - blocks URLs pairing "gaia" with answer-like terms anywhere.

     `web_search` refuses answer-hunting queries and queries copying 8 or more consecutive words of the question (quotations excepted), and withholds forbidden results.
  3. **Evidence:** `PolicyDenied` trace events, and `sources` provenance per task.
- **Alternatives:**
  - An allow-list of hosts: cripples research.
  - An LLM classifier: probabilistic and injectable.
  - Blocking every "gaia" URL: blocks the Gaia spacecraft and the hypothesis.
- **Consequences:**
  - Recognisable routes are closed deterministically.
  - Arbitrary pages cannot be classified, so a residual contamination risk remains, documented and reviewable through provenance.
- **References:** [17 § P1-02](../17-independent-review-and-remediation.md#p1-02--benchmark-integrity), [18 § 10–11](../18-lessons-from-independent-review.md), `src/integrity.rs`, `tests/integrity.rs`.
