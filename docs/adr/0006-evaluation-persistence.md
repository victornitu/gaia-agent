# ADR-0006 — Evaluation persistence

- **Status:** Accepted
- **Decision:** One directory per run (`run.json` manifest, `tasks/<id>.json`, `attempts/<id>.<n>.json`, `submissions/<n>.json`). Ids are validated before any path use.
  - **Amended 2026-11-26** (review P2-02).
    - Mutable records are written to a temporary file unique per process, thread and call, `fsync`ed, renamed, and the directory is `fsync`ed.
    - Append-only records (attempts, submissions) are published with `hard_link`, which fails if the record exists.
    - A run's `flock` (`run.lock`) admits one executor or submitter at a time; startup recovery marks a `Running` run as interrupted only if no live process holds that lock.
    - Corrupt records are errors.
    - A storage failure stops the run (`StorageFailed`). See ADR-0012 and ADR-0014.
- **Alternatives:** SQLite (queries and transactions, but opaque to `jq`/`git diff`; another dependency); in-memory only (loses work).
- **Rationale:** 20 tasks per run do not need a database. Files are inspectable, exportable and make resume trivial.
- **Consequences:** No cross-run queries; on Spaces the disk is ephemeral, so export runs or mount a Storage Bucket.
