# ADR-0006 — Evaluation persistence

- **Status:** Accepted
- **Decision:** One directory per run (`run.json` manifest, `tasks/<id>.json`, `submission.json`), written atomically (temp file, then rename). Ids are validated before any path use.
- **Alternatives:** SQLite (queries and transactions, but opaque to `jq`/`git diff`; another dependency); in-memory only (loses work).
- **Rationale:** 20 tasks per run do not need a database. Files are inspectable, exportable and make resume trivial.
- **Consequences:** No cross-run queries; on Spaces the disk is ephemeral, so export runs or mount a Storage Bucket.
