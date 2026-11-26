# 16 — Limitations and roadmap

## Limitations

| Area | Limitation |
| --- | --- |
| Evidence | No live run, no official score, so the 30% threshold is unverified |
| Sandbox | Isolation tests not executed in development; pure-Python only (no pandas or numpy) |
| Video | Depends on Gemini accepting YouTube URLs; no frame extraction or transcript fallback |
| Images | Board reading relies on the model's vision; no OCR tool |
| Spreadsheets | Cell values only: formatting (colours, fonts) is lost, and some GAIA-style questions depend on it |
| Web | No JavaScript rendering; no Wayback Machine tool for historical non-Wikipedia pages |
| Sessions | In memory, single replica; a restart signs users out (`SPACE_SIGNING_SECRET` is unused) |
| Persistence | Ephemeral disk on Spaces unless a Storage Bucket is mounted |
| Cost | Estimated from list prices; can overshoot the run cap by one task |
| Providers | Only Anthropic is the intended default; other vendors share the same code path but are untested |
| Auth | Live OIDC against huggingface.co is untested |

## Roadmap

1. **Run the benchmark** (owner) and fill in [13-benchmark-results](13-benchmark-results.md).
2. **Replay tests** with `rig-cassette`, recording one full run to make prompt changes regression-testable for free.
3. **Wayback tool** (`archive.org/wayback/available`) for "as of" questions about non-Wikipedia pages.
4. **Spreadsheet formatting:** parse `styles.xml` for fill colours (calamine doesn't expose them).
5. **Verification pass:** a tool-free check of the answer against the question's constraints.
6. **Model routing** with `on_model_select`: an economical model for routine turns.
7. **Signed cookies** (`SPACE_SIGNING_SECRET`) and an `/export` of all runs as one archive.
8. `deny.toml` (licences, duplicate versions) and a CI workflow running the quality gates.
9. A **reusable "trustworthy agent" template**: extract `net`, `sandbox`, `governor`, `redact` and `eval` into a library crate, independent of GAIA.
