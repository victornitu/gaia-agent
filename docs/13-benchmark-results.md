# 13 — Benchmark results

## Status: officially scored, 75% (v0.1.0)

### Official result

The first and only submission of baseline run `20261127T162418Z-b606bf` succeeded:

> Score calculated successfully: 15/20 total questions answered correctly (15 valid tasks attempted). High score updated on leaderboard.

| Item | Value |
| --- | --- |
| **Official score** | **75%** (`score: 75.0`, 15 correct of 20 benchmark questions) |
| Correct / submitted | 15 / 15: **100% accuracy among submitted answers**, 0 incorrect |
| Unanswered | 5, all blocked by the official attachment endpoint (HTTP 404) |
| Submission | attempt 1, state `succeeded`, candidate `8190882cec4933c91570076b829086699ad11a3abdbc24a7b9f33520ed57bf11` |
| `agent_code` | <https://huggingface.co/spaces/victornitu/gaia-agent/tree/4b7651b46e776668d3d53dbb76150e14edaf7b69> (tag `v0.1.0`) |
| Server timestamp | `2026-11-27T17:47:29.681512+00:00`. The local record has the request sent at 17:48:04Z and completed at 17:48:06Z; the 35-second difference is clock skew between the server and the local machine |
| Estimated benchmark spend | $1.852024 |

The certificate page asks for a score "above 30%", and **75% clears it**.

Two numbers, two meanings:

- **75%** is the benchmark score: correct answers over all 20 questions.
- **100%** is accuracy among the 15 answers actually submitted.

The five missing answers are an **external limitation**: their input files were unavailable from the official API. Nothing here shows the agent would have answered them correctly; they count as wrong, and the score is 75%.

The submitted answers are byte-identical to the persisted attempt records, verified by hash; none was edited or regenerated. The figures in the rest of this chapter describe what the agent *did*. Answer correctness comes from the server response above, which reports counts only, not which question was right.

All cost figures are **estimates** computed by the application from configured prices and reported usage, not provider invoices.

### Evaluated implementation

| Item | Value |
| --- | --- |
| Repository | <https://huggingface.co/spaces/victornitu/gaia-agent> (renamed from `victornitu/Final_Assignment_Template` on 2026-11-27; the old URL redirects) |
| Baseline tag | `v0.1.0` (annotated) → commit `4b7651b46e776668d3d53dbb76150e14edaf7b69` |
| Public source at that commit | <https://huggingface.co/spaces/victornitu/gaia-agent/tree/4b7651b46e776668d3d53dbb76150e14edaf7b69> |
| Build-input digest | `ffc10474111e5a809cc0f3ddc86918188241483f4b9820a6848d913ffc8cfb4e` (sources not dirty) |
| Experiment fingerprint | `8af891401a2548dc309103094078cdaf0a56af88a1c1ce1bc311e5003bf106c8` |
| Versions | gaia-agent 0.1.0, Rig 0.47.1, rustc 1.100.0 |

Later commits on `main` change documentation only. The build inputs (`Cargo.toml`, `Cargo.lock`, `build.rs`, `src/`, `templates/`) are byte-identical to the tag, so a build of `main` reports the same digest. The tag, not `main`, is the evaluated implementation.

### Live capability verification (2026-11-27)

The same model (`anthropic/claude-sonnet-5-5`) was reached through a standard API-compatible inference gateway on the operator's machine, once per protocol, with `smoke --strict`:

| Check | OpenAI Chat Completions | OpenAI Responses | Anthropic Messages |
| --- | --- | --- | --- |
| Completion (answer protocol) | passed, 1 request | passed, 1 request | passed, 1 request |
| Typed tool calling, complete round trip (random code read through a tool, then answered exactly) | passed, 2 requests | passed, 2 requests | passed, 2 requests |
| Vision (synthetic image) | passed, 2 requests | passed, 2 requests | passed, 2 requests |

Nine passed paid checks, 15 model requests, **$0.11796** estimated in total. Two earlier Chat Completions attempts in the same session never reached the gateway (a connection error before any response). They recorded $0.1025 of *reserved* cost, because usage was incomplete, and are excluded from the total above. Counting them, all paid inference smoke attempts total an estimated $0.2205.

Also live: web search (Tavily, one call, $0.10 estimated), page retrieval, a historical Wikipedia revision, and the offline calculator, chess, document and Python checks. Smoke reports record the protocol and costs but not the source commit. That they ran on the evaluated code is the operator's statement, not something the report proves.

### Controlled runs before the baseline

| Run | Label | Questions | Outcome |
| --- | --- | --- | --- |
| `20261127T161220Z-2a084d` | `sonnet-gateway-smoke-3` | 3 (selection policy below) | 2 answered. The attachment question failed (HTTP 404). The run was re-entered later with the same source, and that task's second attempt was recorded as attempt 2 next to the first: **durable attempt history and resume, exercised live** |
| `20261127T162050Z-3a2155` | `sonnet-gateway-attachment-smoke` | 1 | failed: attachment HTTP 404 |

A run's `resumes` list records only resumes **after a source change** (`resume --allow-source-change`). It is empty for all three runs, as expected: no source changed.

### Full benchmark baseline

Run `20261127T162418Z-b606bf`, label `sonnet-gateway-baseline-20`. Single pass: no task needed a second attempt, and the run was not resumed.

| Setting | Value |
| --- | --- |
| Model / protocol | `anthropic/claude-sonnet-5-5` / `openai-chat` through the gateway |
| Tools | `web_search` (Tavily), `fetch_url`, `wikipedia`, `calculator`, `chess_analysis`, `read_attachment`, `youtube_video` (metadata only), `run_python` |
| Disabled | audio transcription, video analysis |
| Ceilings | $0.50 per task, $10 per run; concurrency 1; 24 turns, 30 tool calls, 32 model requests, 600,000 tokens per task |

| Metric | Value |
| --- | ---: |
| Questions selected / completed | 20 / 20 |
| Answered normally | 14 |
| Answered after a limit (forced answer) | 1 |
| Failed | 5 |
| Answer coverage | 15 / 20 = 75% |
| Coverage among questions whose attachment was available (or had none) | 15 / 15 = 100% |
| Input / output tokens | 426,627 / 9,877 |
| Model requests / tool calls | 50 / 40 |
| Requests without usage | 0 |
| Estimated spend | **$1.852024** (inference $0.952024 + search 9 × $0.10 = $0.90) |
| Recorded task time (sum) | 130,479 ms (mean 6.5 s per task) |

Tool reliability:

| Tool | Calls | Failed | Failure causes |
| --- | ---: | ---: | --- |
| `fetch_url` | 16 | 4 | two HTTP 404 (an educational site's moved pages), one HTTP 403 (a sports-statistics site refusing automated clients), one invalid relative URL written by the model |
| `web_search` | 9 | 0 | |
| `wikipedia` | 13 | 0 | |
| `youtube_video` | 2 | 0 | |

Every failed tool call was returned to the model as a structured result; none ended a task.

### The attachment outage

All five failures are the questions that declare an attachment. For each, the official scoring API answered `GET /files/{task_id}` with **HTTP 404** ("No file path associated with task_id"). This was reproduced independently with `curl`. The agent refused to guess: the task failed before any model request and cost nothing. Missing attachments were **not** fetched from unofficial sources (see [ADR-0013](adr/0013-benchmark-integrity-policy.md)). These five questions stay unanswered in the submission candidate.

### The expenditure governor at work

One task reached the $0.50 task ceiling's admission check. Its ledger had committed about $0.357. The next research request was estimated at $0.084, and the reserved forced-answer request at $0.073. Admitting the research request would have committed about $0.514, over the ceiling, so it was **refused before it was sent**. The reserved forced-answer path then produced an answer from the evidence gathered so far, and the task finished at $0.39084, under its ceiling. **That answer was correct.** The server reports counts, not per-question results, but all 15 submitted answers were correct and this task's answer was one of them.

Deterministic Rust code made this decision from recorded numbers, not the model. The reserve exists so that a refusal still leaves room for an answer ([ADR-0011](adr/0011-execution-budget-scopes.md), [09](09-deterministic-vs-probabilistic.md)).

### Evidence audit (release pass, 2026-11-27)

The figures above were recomputed from the local run manifest, the 20 attempt records and the smoke reports. They agree with the operator's summary, with these clarifications:

1. The smoke total is $0.11796. An earlier summary truncated it to $0.1179.
2. The two failed connection attempts above were not in that summary.
3. Smoke reports do not record the source commit.
4. The Linux arm64 test pass (266 passed) ran at `67887b6`. The evaluated commit `4b7651b` differs from it only in documentation, `README.md` and `.env.example`, none of which is a build input.

Raw results, traces, answers and submission previews stay in the local, git-ignored `data/` directory and are not published.

## Readiness (after the baseline)

| Capability | Service | Implemented | Offline tested | Live verified |
| --- | --- | --- | --- | --- |
| Rig completion, answer protocol | gateway, three protocols | yes | yes (mock wire) | **yes** (smoke, baseline) |
| Typed tool calling, full round trip | the model plus local tools | yes | yes | **yes**, all three protocols |
| Image input | vision-capable model | yes | yes (mock) | **yes**, all three protocols |
| Web search | Tavily | yes | yes (mock) | **yes** (smoke, 9 calls in the baseline) |
| Page retrieval | public HTTP | yes | yes | **yes** |
| Historical Wikipedia | MediaWiki API | yes | partly | **yes** |
| Calculator, chess, documents, Python sandbox | local | yes | yes | yes (offline smoke) |
| Audio transcription | OpenAI or Groq | yes | partly (ledger) | no: disabled |
| Video analysis | Gemini | yes | partly (ledger) | no: disabled |
| Scoring API | official | yes | yes (mock) | `GET /questions`, `GET /files` (404s), `POST /submit` (one attempt, succeeded) |
| Hugging Face OAuth / hosted app | Space | yes | yes (mock OIDC) | no: the Space cannot run on its hardware (see [12](12-deployment.md#hosting-status)) |

## Staged plan (as planned before the baseline)

Kept as written before the live runs: stages B′, C, D, F and G were executed as described in the results above. Stage E (audio and video) was skipped.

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

## Results table

| Run id | Label | Model | Answered | After limit | No answer | Failed | Mean time | Tokens in/out | Est. cost | Official score |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `20261127T162418Z-b606bf` | `sonnet-gateway-baseline-20` | `anthropic/claude-sonnet-5-5` (openai-chat) | 14 | 1 | 0 | 5 (attachments unavailable) | 6.5 s | 426,627 / 9,877 | $1.85 | **75%** (15/20; 15/15 submitted correct) |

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

A capable model with search should clear 30% comfortably. That was a hypothesis when written; the official result (75%) is above.
