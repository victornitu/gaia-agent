# 13 — Benchmark results

## Status: no live evaluation has been run

No session so far (development 2026-11-25/26, first remediation 2026-11-26, second corrective pass 2026-11-27) has had **model-provider or search credentials**, so no question has been answered by a real model. Nothing below is a measured result. **No official score exists.** The Unit 4 introduction page states the threshold: "your agent needs to score 30% or higher on the benchmark". Which API response field (and denominator) that corresponds to is not documented.

What *has* been verified:

- The scoring API serves 20 Level 1 questions (live `GET /questions`, 2026-11-26).
- The whole pipeline, end to end, with scripted and mock-served models: questions, attachments, tools, the task ledger, durable attempt starts, crash recovery, resume, candidate, submission against a mock ([11](11-testing.md)).
- The real Anthropic wire format against a mock server, priced from the catalog.
- Manually, by the operator (2026-11-27): basic completion through their LiteLLM gateway with `global.anthropic.claude-sonnet-5-5` over Chat Completions, Responses and Anthropic Messages (curl, outside this application). Tool calling, vision, caching and reasoning through the gateway are **not** verified yet.
- Live, without credentials (`gaia-agent smoke`, 2026-11-27): public page retrieval (example.com) and a historical Wikipedia revision; the offline calculator, chess, document and Python checks.

## Readiness

| Capability | Service | Implemented | Offline tested | Configured | Live verified |
| --- | --- | --- | --- | --- | --- |
| Rig completion, answer protocol | Anthropic (`anthropic/claude-sonnet-5-5`) | yes | yes (mock wire) | **no key** | no |
| Typed tool calling | the model plus local tools | yes | yes | **no key** | no |
| Web search | Tavily or Brave | yes | yes (mock) | **no key** | no |
| Page retrieval | public HTTP | yes | yes | yes | **yes** (smoke) |
| Historical Wikipedia | MediaWiki API | yes | partly | yes | **yes** (smoke) |
| Calculator, chess | local | yes | yes | yes | yes (offline) |
| Spreadsheet, document extraction | local | yes | yes | yes | yes (offline) |
| Python sandbox | WASI CPython | yes | yes (12 tests) | yes | yes (offline) |
| Image understanding | vision-capable model | yes | yes (mock) | **no key** | no |
| Audio transcription | OpenAI or Groq | yes | partly (ledger) | **no key** | no |
| Video analysis | Gemini | yes | partly (ledger) | **no key** | no |
| Scoring API | official | yes | yes (mock) | public | `GET /questions` only |
| Hugging Face OAuth | Space | yes | yes (mock OIDC) | Space only | no |

## Staged plan

Each stage starts only when the stage before it passed, and uses only capabilities verified there. Costs are **estimates** from list prices; set a provider-side limit before stage B (see [I](#owner-prerequisites)).

### Stage A — offline verification (done)

`scripts/check.sh` (all gates) and the Linux container suite: see [11](11-testing.md#second-review-baseline). No cost.

### Stage B′ — core live model through an inference gateway

With a gateway (see [20 §D](20-inference-gateways-and-api-protocols.md#d-litellm-integration-tutorial)), run stage B once per protocol with `--strict`, starting with `AGENT_PROTOCOL=openai-chat`. Record each smoke report's `protocol`, outcome, tokens and estimated cost in the results table. Use a separate run label per protocol: the experiment identity keeps them apart.

### Stage B — core live model (needs `ANTHROPIC_API_KEY` and an envelope)

```bash
cargo run -- doctor
cargo run -- smoke --capability completion --capability tool-calling --capability vision --max-cost-usd 0.20
```

Verifies a Rig completion, a typed tool call (the trace must show `calculator`), image input, usage reporting (tokens shown), ledger admission (cost shown, under the envelope) and the `FINAL ANSWER` protocol. Expected spend: well under $0.10 at Sonnet 5.5 list prices (a few thousand tokens per check; the cap is the envelope).

### Stage C — search and retrieval (needs a search key and its per-call price)

```bash
SEARCH_COST_USD_PER_CALL=<your estimate> cargo run -- smoke --capability search --capability web-fetch --capability wikipedia --max-cost-usd 0.05
```

Verifies a search request, policy filtering (`withheld_by_policy` is reported), page retrieval and historical Wikipedia. The recorded sources appear in every task's `sources` during stage F.

### Stage D — local computation and attachments (free)

```bash
cargo run -- smoke --capability calculator --capability chess --capability document --capability python
```

Image understanding was covered in stage B.

### Stage E — audio and video (optional, each needs its own key and price)

```bash
TRANSCRIPTION_COST_USD_PER_CALL=<estimate> cargo run -- smoke --capability transcription --max-cost-usd 0.05
VIDEO_COST_USD_PER_CALL=<estimate> cargo run -- smoke --capability video --max-cost-usd 0.20
```

If either is not configured, record the coverage it costs: about 2 audio and 2 video questions (see the expectations below). Those questions are then expected to fail, and they are **excluded from stage F's selection**.

### Stage F — three-question controlled evaluation

**Selection policy, fixed before looking at any answer.** Walk `GET /questions` in served order (task ids and question text only, never answers) and take:

1. the first question that needs only **web research** (no attachment, no video link);
2. the first question with an **attachment whose capability passed** in stages B–E (with only Anthropic and Tavily: a spreadsheet, code or image attachment; not audio);
3. the first **reasoning or computation** question (no attachment, no link, solvable by calculation or logic).

If Gemini passed stage E, replace (3) with the first **video** question. Record the chosen task ids and the reason for each before running. The task ids are recorded with the run (manifest) and in the operator's notes, not in this repository.

Notes for a gateway configuration (2026-11-27):

- **(1) needs web search**: the gateway provides inference only. Configure Tavily or Brave, with `SEARCH_COST_USD_PER_CALL`, and pass `smoke --strict --capability search` first; without it, (1) is not a fair test of the agent.
- **(2) depends on vision**: in served order, the first attachment question is an image. Choose it only if `smoke --strict --capability vision` passed through the chosen protocol; otherwise the next supported attachment (code or spreadsheet), skipping audio while transcription is off.
- Do not use `evaluate --limit 3`: the first three served questions are not this selection.

```bash
EVAL_CONCURRENCY=1 MAX_COST_USD_PER_RUN=2 MAX_COST_USD_PER_TASK=0.50 \
  cargo run --release --locked -- evaluate --task-id "$TASK_A" --task-id "$TASK_B" --task-id "$TASK_C" \
  --label sonnet-gateway-smoke-3
cargo run --release --locked -- results --run-id <RUN>                  # status, tokens, cost, time per task
cargo run --release --locked -- results --run-id <RUN> --task-id <A>    # trace: tools, sources, budget stops
R=$(cargo run -q --release --locked -- results --run-id <RUN> --json)
echo "$R" | jq '.manifest.experiment | {fingerprint, model, inference, prices}'   # experiment identity
echo "$R" | jq '.results[] | {task_id, status, answer, model_calls, tool_calls, input_tokens, output_tokens, estimated_cost_usd, accounting, sources}'
echo "$R" | jq '.results[] | {task_id, stops: [.trace[] | select(.type == "budget_stop") | .reason]}'
echo "$R" | jq '.summary, (.attempts | length)'                          # totals and attempt history
```

Inspect: tool selection, evidence and `sources`, errors, the answer protocol, ledger stops (`BudgetStop` reasons), `accounting` (complete or not, unreported spend), the attempt history (`starts/` and `attempts/` in the run directory), durations and tokens. **Do not submit this run.** A plausible answer is not evidence of accuracy.

### Stage G — full benchmark (needs explicit spending authorisation)

| Setting | Value |
| --- | --- |
| Model | the configured default, `anthropic/claude-sonnet-5-5`. Do not switch to another model without live evidence from stage F |
| Capabilities | those that passed stages B–E |
| Secrets | `ANTHROPIC_API_KEY`, `TAVILY_API_KEY` (or `BRAVE_SEARCH_API_KEY`); optional `OPENAI_API_KEY`/`GROQ_API_KEY`, `GEMINI_API_KEY` |
| Prices | `SEARCH_COST_USD_PER_CALL` (required with search), `TRANSCRIPTION_COST_USD_PER_CALL`, `VIDEO_COST_USD_PER_CALL` when enabled |
| Concurrency | `EVAL_CONCURRENCY=2` |
| Budgets | `MAX_COST_USD_PER_TASK=1`, `MAX_COST_USD_PER_RUN=10` |
| Provider-side limit | set a monthly limit in the provider console (the only hard ceiling) |
| Estimate | $3–7 and 15–45 minutes (assumptions, not measurements) |

```bash
EVAL_CONCURRENCY=2 MAX_COST_USD_PER_TASK=1 MAX_COST_USD_PER_RUN=10 \
  cargo run -- evaluate --all --label full
cargo run -- results --run-id <RUN>
cargo run -- results --run-id <RUN> --json > /tmp/full-run.json   # export; keep it out of Git (contains answers)
cargo run -- submit --run-id <RUN>                                # dry run: candidate, digest, provenance warnings
```

Sending the submission is a separate, explicit decision (see [08](08-evaluation-framework.md#submission-safety)).

### Owner prerequisites

Never paste API keys into a chat and never commit them. Locally, put them in `.env` (git-ignored; template `.env.example`), or export them in the shell for one command. On the Space, add them as **Secrets** (Settings → Variables and secrets); non-secret settings such as prices and caps go in **Variables**.

## Earlier protocol (comparative experiments)

| # | Experiment | Command | Purpose |
| --- | --- | --- | --- |
| 1 | Near model-only baseline | `AGENT_MAX_TURNS=1 evaluate --all --label baseline` | Lower bound without research |
| 2 | Basic tools | `PYTHON_SANDBOX=off TRANSCRIPTION_PROVIDER=none evaluate --all --label basic` | Value of the multimodal and computation tools |
| 3 | Full agent | stage G | The submission candidate |

Only the full agent's run (or an improved re-run) is submitted, **once**. The others are compared on completion rate, tool failures, durations and cost, never on correctness. Each experiment is its own run with its own recorded identity.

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
