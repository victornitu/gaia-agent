# 16 — Limitations and roadmap

Updated after the [first](17-independent-review-and-remediation.md) and [second](19-second-independent-review.md) independent reviews.

## Limitations

| Area | Limitation |
| --- | --- |
| Evidence | No live run and no official score; the course's certificate threshold ("30% or higher on the benchmark", Unit 4 introduction page) has not been reached or verified |
| Scoring | The server's score formula (denominator, unit) is not public; the app shows it verbatim and derives ratios with explicit denominators |
| Cost | Estimates from catalog list prices and reported usage; abandoned requests may be billed; secondary-service prices are operator estimates; only a provider-side limit bounds real spend |
| Budgets | Token and combined cost caps act on projections and can overshoot by one request; interrupted attempts are charged their full reservation (conservative, may over-state) |
| Integrity | Recognisable routes to benchmark answers are blocked; arbitrary pages cannot be classified |
| Submission | At most one acquisition per decision, never automatic repeats, but exactly-once delivery is impossible without an idempotency key in the API |
| Sandbox | Pure Python only (no pandas or numpy); see [11](11-testing.md#second-review-baseline) for amd64 |
| Parsers | No per-parser memory cap; a hung parser keeps its thread; legacy xls, xlsb and ods are refused (not needed by the benchmark) |
| Video | Depends on Gemini accepting YouTube URLs; no frame extraction or transcript fallback |
| Images | Board reading relies on the model's vision; no OCR tool |
| Spreadsheets | Cell values only: formatting (colours, fonts) is lost |
| Web | No JavaScript rendering; no Wayback Machine tool for historical non-Wikipedia pages |
| Sessions | In memory, single replica; a restart signs users out (`SPACE_SIGNING_SECRET` is unused) |
| Locks | Advisory `flock` assumes a local filesystem |
| Persistence | Ephemeral disk on Spaces unless a Storage Bucket is mounted |
| Provenance | The build-content digest is always recorded; the Git commit is `unknown` in images built by Hugging Face (no build arguments). A digest identifies sources, not a reproducible binary |
| Live checks | `smoke` checks for the model, search, transcription and video have not been run (no credentials) |
| Calculator | A closed arithmetic language: no variables, units or symbolic algebra (use `run_python`) |
| Providers | Only Anthropic is the intended default; other vendors share the same code path but are untested |
| Auth | Live OIDC against huggingface.co is untested (tested against a mock provider) |
| Licensing | Resolved: permissive dependencies only; three crates declare MIT without publishing a licence text (standard text used, labelled). Not legal advice |

## Roadmap

1. **Run the benchmark** (owner): stages B–G in [13-benchmark-results](13-benchmark-results.md); then turn attention to answer quality.
2. **Native amd64 CI run** of `scripts/check.sh` (procedure in [11](11-testing.md#native-amd64-validation-procedure)).
3. **Replay tests** with `rig-cassette`, recording one real run so prompt and budget changes become regression-testable for free.
4. **Parser isolation**: run document parsers in a subprocess with an rlimit (memory and CPU), or a wasm build of the parsers.
5. **Wayback tool** (`archive.org/wayback/available`) for "as of" questions about non-Wikipedia pages.
6. **Spreadsheet formatting**: parse `styles.xml` for fill colours.
7. **Verification pass**: a tool-free check of the answer against the question's constraints.
8. **Signed cookies** (`SPACE_SIGNING_SECRET`) and an export of all runs as one archive.
9. **Replace `chrono`** (unmaintained) with `jiff` or `time`.
10. **CI**: the repository lives on Hugging Face, which has no CI runner. Options: a GitHub mirror running `scripts/check.sh` in Actions; a pre-push hook running `scripts/check.sh --quick`; or a scheduled job on any machine. None is configured: it would need another repository or service, which the owner has not asked for.
11. A **reusable "trustworthy agent" template**: extract `net`, `integrity`, `sandbox`, `governor`, `budget`, `redact` and `eval` into a library crate, independent of GAIA.

### Deferred from the review

| Item | Priority | Why deferred |
| --- | --- | --- |
| Parser subprocess isolation | P2 | Architectural; current bounds documented |
| Legacy spreadsheet formats | — | Refused instead (R2-SEC-2) |
| Idempotent submission | — | Needs an idempotency key in the scoring API |
| Multi-host storage | — | Local JSON files and `flock` are sufficient for one Space; a shared database would be a redesign |
| Signed sessions | P3 | Single replica; documented |
| Model routing, multi-agent, RAG | — | Out of scope for a corrective pass |
