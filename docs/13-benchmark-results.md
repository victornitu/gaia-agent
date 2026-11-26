# 13 — Benchmark results

## Status: no live evaluation has been run

The development environment had **no model-provider or search credentials**, so no question has been answered by a real model. Nothing below is a measured result. **No official score exists yet, and the passing threshold (≥30%) has not been verified.**

What *has* been verified:

- The scoring API serves 20 Level 1 questions (live `GET /questions`, 2026-11-26).
- The full pipeline works end to end with a scripted model: fetch questions, download attachments, run the agent with tools, persist results, resume, build the submission payload, and submit against a mock server ([11-testing](11-testing.md)).
- The container starts, reaches the live scoring API and loads the Python sandbox.

## Planned protocol

| # | Experiment | Command | Purpose |
| --- | --- | --- | --- |
| 1 | Smoke | `evaluate --limit 3 --label smoke` | Check tool reliability, format and cost per task |
| 2 | Near model-only baseline | `AGENT_MAX_TURNS=1 evaluate --all --label baseline` | Lower bound without research |
| 3 | Basic tools | `PYTHON_SANDBOX=off TRANSCRIPTION_PROVIDER=none evaluate --all --label basic` | Value of the multimodal and computation tools |
| 4 | Full agent | `evaluate --all --label full` | The submission candidate |

Only experiment 4 (or an improved re-run of it) is submitted, **once**. Experiments 1–3 are compared on completion rate, tool failures, durations and cost, never on correctness, which only the official score reveals.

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
