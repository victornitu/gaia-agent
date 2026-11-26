# 13 — Benchmark results

## Status: no live evaluation has been run

Neither the original development session nor the remediation session (2026-11-26) had **model-provider or search credentials**, so no question has been answered by a real model. Nothing below is a measured result. **No official score exists yet.** The Unit 4 introduction page states the threshold: "your agent needs to score 30% or higher on the benchmark" for the certificate. Which API response field (and denominator) that "score" corresponds to is not documented, and has not been verified.

What *has* been verified:

- The scoring API serves 20 Level 1 questions (live `GET /questions`, 2026-11-26).
- The full pipeline works end to end with a scripted model: fetch questions, download attachments, run the agent with tools, persist results and attempts, resume under the same experiment identity, prepare a candidate, and submit against a mock server ([11-testing](11-testing.md)).
- The real Anthropic wire format (Rig's provider code) works against a mock server, including usage-based cost estimates from the catalog (`budget::reported_usage_is_priced_from_the_catalog`).
- The container starts, reaches the live scoring API and loads the Python sandbox.

## Readiness

| Capability | Required service | Configuration available | Verified live |
| --- | --- | --- | --- |
| Primary model | Anthropic (Claude Sonnet 5.5 via Rig catalog) | **no** (`ANTHROPIC_API_KEY` unset) | no (wire format verified against a mock) |
| Web search | Tavily or Brave | **no** | no (mocked) |
| Web retrieval | public HTTP | yes | partially: the container reached the live scoring API's public `/questions` |
| Wikipedia | MediaWiki API | yes (no key needed) | no |
| Calculator | local Rust | yes | yes (unit tests) |
| Python sandbox | WASI interpreter | yes (`vendor/`, image) | yes: 12 tests on macOS arm64 and Linux arm64 |
| Images | vision-capable model | needs the model key | no |
| Audio | OpenAI or Groq transcription | **no** | no |
| Video | Gemini | **no** | no |
| Scoring API | official GAIA API | yes (public) | `GET /questions` only; `/submit` never called |
| Authentication | Hugging Face OAuth | only on a Space | no (mock provider only) |

## Planned protocol

| # | Experiment | Command | Purpose |
| --- | --- | --- | --- |
| 1 | Smoke | `evaluate --limit 3 --label smoke` | Check tool reliability, format and cost per task |
| 2 | Near model-only baseline | `AGENT_MAX_TURNS=1 evaluate --all --label baseline` | Lower bound without research |
| 3 | Basic tools | `PYTHON_SANDBOX=off TRANSCRIPTION_PROVIDER=none evaluate --all --label basic` | Value of the multimodal and computation tools |
| 4 | Full agent | `evaluate --all --label full` | The submission candidate |

Only experiment 4 (or an improved re-run of it) is submitted, **once**. Experiments 1–3 are compared on completion rate, tool failures, durations and cost, never on correctness, which only the official score reveals. Each experiment is its own run with its own recorded identity; runs are never resumed under a different configuration.

### Stage B — provider smoke tests (synthetic inputs, owner approval needed)

| Check | Command | Expected cost |
| --- | --- | --- |
| Configuration | `cargo run -- doctor` | free |
| One completion | `cargo run --example 01_completion -- anthropic/claude-sonnet-5-5` | < $0.01 |
| One typed tool call | `cargo run --example 02_agent_with_tool` with the model argument (as in the learning guide) | < $0.01 |
| One web search, one page, one image | a `solve` on a synthetic question is not possible through the CLI (it takes benchmark task ids), so these are exercised in stage C; tool failures show in the trace | — |

### Stage C — three-question controlled evaluation

Selection policy, fixed before running: the first question **with** an attachment of a parsable type, the first **video** question, and the first question needing **only web research**, in the order served by `GET /questions`. That mixes the tool families instead of picking the easiest. Pass their task ids with `--task-id` (three times). Settings: `EVAL_CONCURRENCY=1`, `MAX_COST_USD_PER_RUN=1`, `MAX_COST_USD_PER_TASK=0.50`, `SEARCH_COST_USD_PER_CALL=<your estimate from your search plan>` (required by the default unknown-cost policy; not a verified price). Inspect each trace for tool reliability, evidence, answer format, budget behaviour, `accounting` and `sources`. Plausible-looking answers are **not** evidence of accuracy.

### Stage D — full run

`EVAL_CONCURRENCY=2`, `MAX_COST_USD_PER_RUN=10`, `MAX_COST_USD_PER_TASK=1`. Expected duration 15–45 minutes and expected spend $3–7 on Sonnet 5.5 (both **estimates**, not measurements). The ceiling reservation means at most 2 tasks run at once while spend + reservations stays under $10. Sources of cost uncertainty: tokenizer differences, cache-hit rates, abandoned requests, search and transcription plans.

## Results table (to fill in)

| Run id | Label | Model | Answered | After limit | No answer | Failed | Mean time | Tokens in/out | Est. cost | Official score |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| — | — | — | — | — | — | — | — | — | — | — |

## Expectations (assumptions, not results)

Coverage by capability, if every service is configured:

| Capability | Questions | Notes |
| --- | --- | --- |
| Web and Wikipedia | ~11 | The `as_of` revision support targets the "2022 version" style questions |
| Reasoning only | ~3 | Calculator and Python help with table and logic checks |
| Spreadsheet, code | 2 | Spreadsheet CSV conversion, then exact sums; the code question can be run in the sandbox |
| Audio | 2 | Needs a transcription key |
| Video | 2 | Needs a Gemini key; without one, these are probably wrong |
| Chess image | 1 | Hard: depends on the model transcribing the board into FEN correctly |

A capable model with search should clear 30% comfortably. That is a hypothesis to test, not a claim.
