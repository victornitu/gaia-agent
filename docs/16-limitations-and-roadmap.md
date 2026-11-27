# 16 — Limitations and roadmap

Updated after the [first](17-independent-review-and-remediation.md) and [second](19-second-independent-review.md) independent reviews, and after the first live baseline (`v0.1.0`, 2026-11-27; see [13](13-benchmark-results.md)).

## Limitations

| Area | Limitation |
| --- | --- |
| Evidence | One live 20-question run, officially scored **75%** (15/20; all 15 submitted answers correct). That is one run of one model: no variance estimate, no repeat, no comparison. The score cannot say how the agent would fare on the 5 attachment questions |
| Benchmark inputs | All five attachment questions were unanswerable: the official `GET /files/{task_id}` returned HTTP 404 for each (reproduced with `curl`). The agent does not fetch attachments from unofficial sources, so these questions stay unanswered while the outage lasts |
| Failure taxonomy | A task failed by an upstream input outage and a task failed by the agent share the status `failed`; only the error text tells them apart |
| Hosting | The public Space serves only as the source repository. It still requests ZeroGPU hardware, which is Gradio-only; since the Docker configuration was pushed, Hugging Face reports `CONFIG_ERROR` and nothing runs. Switching to CPU Basic was refused without a PRO subscription, which the owner declined. Hosted runtime verification is therefore blocked by the platform's hardware and subscription rules, not by an application regression. Local execution is the operational environment |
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
| Live checks | Model (three protocols), tool round trip, vision, search, retrieval: live-verified. Transcription and video: never run, deliberately disabled |
| Calculator | A closed arithmetic language: no variables, units or symbolic algebra (use `run_python`) |
| Providers | Only Anthropic is the intended default; other vendors share the same code path but are untested |
| Inference gateways | Three protocols live-verified through one standard API-compatible gateway with one model: completion, typed tool calls with full round trips, vision and usage reporting. Prompt caching and reasoning parameters are not live-verified. Only Chat Completions was used for a full benchmark run |
| Protocol coverage | Only OpenAI Chat Completions, OpenAI Responses and Anthropic Messages in endpoint mode; servers whose OpenAI API is not under `{root}/v1` are outside the base-URL convention; no streaming |
| Model metadata | Operator assertions are not verified automatically; there is no machine-readable "verified" metadata source; `/v1/models` is not read by the application |
| Gateway pricing | Estimates use operator or assumed catalog prices; gateway markups, discounts and upstream billing are invisible to the application |
| Context limits | Input capacity and context window are checked before each request, by **estimate** (4 characters per token, a fixed 1,600 tokens per image, a 4,000-token allowance for preamble and tools before the first response); a provider may still reject a request the estimate admitted, or the estimate may refuse one that would fit. No compaction: a long task on a small model stops with a recorded reason |
| Redirects | Inference follows no redirect at all; a gateway behind a redirecting load balancer must be configured with its final URL. Secondary services (transcription, video) still use Rig's shared client, which strips credentials but replays bodies on 307/308 to the provider's redirect target |
| Hosted gateways | A Hugging Face Space cannot reach a local gateway |
| Auth | Live OIDC against huggingface.co is untested (tested against a mock provider) |
| Licensing | Resolved: permissive dependencies only; three crates declare MIT without publishing a licence text (standard text used, labelled). Not legal advice |

## Roadmap

### Follow-up improvements recorded at the v0.1.0 release (not started)

Recorded during release consolidation, deliberately not implemented in that pass. Each change to the agent changes the experiment identity and needs a new run.

| # | Improvement | Why |
| --- | --- | --- |
| F1 | **Free attachment-availability preflight** against the official API before a run | The five 404s would have been known before any spend or selection decision |
| F2 | **Structured failure categories** separating upstream input failures (attachment unavailable, scoring API errors) from agent failures (limits, no answer, tool errors) | Today both are `failed` plus error text |
| F3 | **Attachment-download timing and trace entries** | Failed downloads appear only as an error; no duration or HTTP status field in the trace |
| F4 | **Consistent protocol serialization** in manifests and reports | The manifest records `open-ai-chat`, while configuration and smoke reports use `openai-chat` |
| F5 | **Investigate HTML extraction warnings** seen during retrieval | Possible lost content on some pages |
| F6 | **More targeted document retrieval** (section or page selection rather than whole pages) | Input tokens dominate cost: 426,627 in versus 9,877 out |
| F7 | **Prompt-caching experiments** | Caching was off in the baseline (`prompt_cache: false`); repeated prefixes are the obvious saving |
| F8 | **Dynamic tool registration experiments** (offer only the tools a question needs) | Smaller tool definitions per request; possibly fewer misdirected calls |
| F9 | **Compare alternative models and protocols** ([20 §G](20-inference-gateways-and-api-protocols.md#g-comparative-experiments)) | Only one model over one protocol has a full run |
| F10 | **Verify the search provider's actual pricing** | $0.10 per search is an operator estimate; search was 49% of the baseline's estimated spend |
| F11 | **Harden the secondary audio and video transports** (no shared-client redirect replay, explicit timeouts verified live) before enabling them | Both services are disabled; their clients still use Rig's shared HTTP client (see Redirects above) |

### Earlier roadmap

- ~~Run `smoke --strict` through the gateway for each protocol~~ (done, 2026-11-27); experiments A and B remain ([20 §G](20-inference-gateways-and-api-protocols.md#g-comparative-experiments), F9).
- Optional: an opt-in `doctor --discover` reading `/v1/models` (advisory only).
- Record-and-replay (`rig-cassette`) of real gateway exchanges as regression fixtures.

1. ~~**Run the benchmark**~~ and ~~**submit**~~ (done: baseline `20261127T162418Z-b606bf`, officially 75%). Next: the follow-ups above, starting with F1 and F2 so that an attachment outage is visible before a run.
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
