---
title: GAIA Agent - Rust and Rig
emoji: 🦀
colorFrom: indigo
colorTo: indigo
sdk: docker
app_port: 7860
pinned: false
hf_oauth: true
# optional, default duration is 8 hours/480 minutes. Max duration is 30 days/43200 minutes.
hf_oauth_expiration_minutes: 480
short_description: GAIA Level 1 agent in Rust with the Rig framework
---

# GAIA Agent in Rust with Rig

My final assignment for Unit 4 of the [Hugging Face Agents Course](https://huggingface.co/learn/agents-course/unit4/hands-on): an agent that answers 20 GAIA Level 1 questions. It's written in **Rust** and uses the **[Rig](https://rig.rs) 0.47.1** agent framework. It replaces the course's Python/Gradio template.

The guiding principle: **deterministic by default, probabilistic where necessary.** The model (Claude Sonnet 5.5 by default) reads the question, plans, picks tools and writes the answer. Rust code does everything else: HTTP, parsing, arithmetic, budgets, retries, security checks, persistence and submission.

> **Status (v0.1.0, 2026-11-27): officially scored 75%** (15 of 20 correct). All 15 submitted answers were correct, which is 100% accuracy among submitted answers.
>
> - The evaluated implementation is tag [`v0.1.0`](https://huggingface.co/spaces/victornitu/gaia-agent/tree/4b7651b46e776668d3d53dbb76150e14edaf7b69) (commit `4b7651b`).
> - All three inference protocols were verified live: completion, full tool round trips and vision.
> - The other 5 questions could not be attempted: the official attachment endpoint returned HTTP 404 for each. That is an external limitation, not evidence the agent would have answered them.
> - One answer came from the forced-answer reserve after the cost governor refused further research. It was correct.
> - Estimated spend was $1.85; one submission, first attempt.
>
> Details: [docs/13](docs/13-benchmark-results.md). Status and owner actions: [docs/00](docs/00-implementation-plan.md).
>
> **This Space does not run** (Hugging Face reports a configuration error: ZeroGPU hardware is Gradio-only). It is the public source repository; the agent runs locally (see [Docker / Hugging Face Space](#docker--hugging-face-space)).

## Architecture at a glance

```mermaid
flowchart LR
  subgraph Space["Docker Space / local machine"]
    CLI[CLI] --> Eval
    Web[Axum web app<br/>HF OAuth, CSRF] --> Eval
    Eval[Evaluator<br/>concurrency, resume,<br/>cost budget] --> Agent
    Agent[GaiaAgent<br/>one Rig agent per task] --> Gov[Governor hook<br/>budgets + trace]
    Agent --> Tools[Typed Rig tools]
    Eval --> Store[(Run store<br/>JSON files)]
  end
  Agent -->|Rig: catalog provider, or<br/>Chat Completions / Responses /<br/>Anthropic Messages endpoint| LLM[(Model provider<br/>or inference gateway)]
  Tools -->|SafeHttp: public IPs only| Web2[(Web, Wikipedia,<br/>search API)]
  Tools --> Sandbox[WASI CPython<br/>in wasmtime]
  Eval --> GAIA[(Scoring API)]
```

| Tool | What it does | Deterministic? |
| --- | --- | --- |
| `web_search` | Tavily or Brave search results | yes (the provider ranks results) |
| `fetch_url` | Fetches a page or file and returns readable text, paged, or an image | yes |
| `wikipedia` | Searches and reads articles, including **the revision as of a date** | yes |
| `calculator` | Exact arithmetic (own parser) and date arithmetic | yes |
| `run_python` | Python 3.12 (standard library only) in a WebAssembly sandbox | yes |
| `read_attachment` | Task file as text, CSV per sheet, transcript or image | mostly (transcription is a model) |
| `youtube_video` | Video metadata; Gemini answers questions about the video | no (sub-model) |
| `chess_analysis` | Legal moves and forced mates from a FEN (`cozy-chess` rules) | yes |

## Quick start

Prerequisites: Rust 1.100 (pinned in `rust-toolchain.toml`; rustup installs it), and optionally Docker.

```bash
cp .env.example .env              # add ANTHROPIC_API_KEY, and TAVILY_API_KEY for web search
scripts/fetch-python-wasm.sh      # optional: enables run_python (25 MB, checksum verified)
cargo run -- doctor               # checks configuration and connectivity; prints no secrets
cargo run -- questions            # lists the 20 questions
cargo run -- solve --task-id <id> # solves one question and prints the full trace
scripts/check.sh                  # every offline quality gate (no credentials, no cost)
cargo run -- smoke --capability calculator --capability python   # free offline capability checks
```

## Model endpoints

By default the model is reached through Rig's catalog: `AGENT_MODEL=anthropic/claude-sonnet-5-5` plus `ANTHROPIC_API_KEY`. To reach it through an inference gateway (LiteLLM, vLLM, Ollama, an enterprise gateway), keep the same canonical identity and add a transport:

```dotenv
AGENT_MODEL=anthropic/claude-sonnet-5-5          # what the model is (metadata, capabilities)
AGENT_PROTOCOL=openai-chat                       # openai-chat | openai-responses | anthropic-messages
AGENT_BASE_URL=http://127.0.0.1:4000             # API root; /v1 is added per protocol
AGENT_REMOTE_MODEL_ID=example-gw/claude-sonnet-5-5   # sent verbatim
AGENT_MODEL_PRICING=catalog                      # or AGENT_MODEL_*_USD_PER_MTOK
# export AGENT_API_KEY=...                       # the gateway's own credential
```

Vendor keys are never sent to a custom endpoint, the gateway key is used for nothing else, and there is no fallback between protocols or endpoints. See [docs/20](docs/20-inference-gateways-and-api-protocols.md) for the protocols, a LiteLLM tutorial and troubleshooting.

## CLI

| Command | Purpose |
| --- | --- |
| `doctor` | Readiness report: canonical model, protocol, endpoint, remote model id, credential source (presence only), capabilities and limits with their sources, pricing source, tools, API reachability. Contacts no model |
| `questions [--random] [--json]` | List questions |
| `solve --task-id ID \| --random` | Solve one question; saved as a one-task run |
| `evaluate --limit N \| --all \| --task-id ID…` | Batch run with concurrency, cost budget and Ctrl-C cancellation |
| `resume --run-id RUN [--allow-source-change]` | Re-run unfinished, failed and cancelled tasks, under the run's recorded experiment identity |
| `runs` | List saved runs |
| `results --run-id RUN [--task-id ID] [--json]` | Summary table, or one task's full trace |
| `submit --run-id RUN [--dry-run]` | Prepare and show the candidate and its digest (the default; nothing is sent) |
| `submit --run-id RUN --confirm --candidate DIGEST` | Send exactly that candidate once, after you type your username to confirm; after a possibly recorded attempt, `--override-previous N --attempt M` authorises exactly attempt M |
| `smoke --capability NAME… [--max-cost-usd USD] [--strict]` | Check capabilities one at a time on synthetic inputs (no GAIA questions); paid checks only within the envelope; `--strict` exits non-zero unless every requested check passed; `tool-calling` requires a proven round trip (a random code read through a tool) |
| `serve` | Start the web app on `BIND_ADDR` |

Each command has full examples in [docs/08-evaluation-framework.md](docs/08-evaluation-framework.md).

## Web application

Run `AUTH_MODE=local-dev cargo run -- serve` and open <http://127.0.0.1:7860>. Pages:

- **Dashboard**: model, tools, readiness and budgets.
- **Questions**: browse the questions and run any one of them.
- **Runs**: start and follow evaluations, cancel or resume them.
- **Execution inspector**: the timeline of model turns and tool calls for each task.
- **Submission review**: explicit confirmation, then the official score.

On the Space, sign-in uses Hugging Face OAuth. Only the administrators may see run data or spend API budget; by default that is the Space owner (`ADMIN_USERS`). Anonymous visitors see the dashboard and the questions only.

## Docker / Hugging Face Space

```bash
docker build -t gaia-agent .
docker run --rm -p 7860:7860 --env-file .env -e AUTH_MODE=disabled gaia-agent
```

The image runs anywhere Docker does.

The hosted Space at <https://huggingface.co/spaces/victornitu/gaia-agent> **does not run**. It still has the ZeroGPU hardware inherited from the course template, and since this Docker configuration was pushed, Hugging Face reports `CONFIG_ERROR`: "ZeroGPU is only available on Gradio SDK". Moving it to CPU hardware requires a PRO subscription.

The Space therefore serves only as the public source repository, and evaluation runs locally with the CLI. This is a platform restriction, not an application defect. Constraints, what persists, and how it would be deployed on suitable hardware are in [docs/12-deployment.md](docs/12-deployment.md#hosting-status).

## Benchmark integrity

The agent answers every question with its configured model and tools at runtime. No answers, task-specific logic or question-specific facts appear anywhere in this repository. The runtime agent is instructed not to look for answer keys or other solutions, and its research tools cannot reach the scoring API, running Spaces or recognisable benchmark-answer material; every source it reads is recorded. Submissions happen only after a human approves a specific candidate. See [docs/10-security-and-threat-model.md](docs/10-security-and-threat-model.md).

## Documentation

The documentation is written as a self-contained course on building agents with Rig. Suggested reading order: 14 (the learning guide), then 02, 03, 09, 05, 04, then the rest as needed. For model endpoints and API protocols: 20, then 03 §13 and 06. For the independent reviews and what they changed: 18 (lessons, including A–H from the second review), then 19 (second-review tracker), 17 (first-review tracker), and the revised 09 (guarantee register).

| # | Document |
| --- | --- |
| 00 | [Implementation plan and status](docs/00-implementation-plan.md) |
| 01 | [Research notes (sources, verified facts, open questions)](docs/01-research.md) |
| 02 | [Architecture](docs/02-architecture.md) |
| 03 | [Rig deep dive](docs/03-rig-deep-dive.md) |
| 04 | [Agent design and prompting](docs/04-agent-design.md) |
| 05 | [Tool system and tool contracts](docs/05-tool-system.md) |
| 06 | [Model providers and costs](docs/06-model-providers.md) |
| 07 | [The GAIA scoring API](docs/07-gaia-api.md) |
| 08 | [Evaluation framework and CLI](docs/08-evaluation-framework.md) |
| 09 | [Deterministic vs probabilistic design](docs/09-deterministic-vs-probabilistic.md) |
| 10 | [Security and threat model](docs/10-security-and-threat-model.md) |
| 11 | [Testing](docs/11-testing.md) |
| 12 | [Deployment](docs/12-deployment.md) |
| 13 | [Benchmark results](docs/13-benchmark-results.md) |
| 14 | [Learning guide](docs/14-learning-guide.md) |
| 15 | [Development journal](docs/15-development-journal.md) |
| 16 | [Limitations and roadmap](docs/16-limitations-and-roadmap.md) |
| 17 | [Independent review and remediation (tracker)](docs/17-independent-review-and-remediation.md) |
| 18 | [Lessons from the independent reviews](docs/18-lessons-from-independent-review.md) |
| 19 | [Second independent review (tracker)](docs/19-second-independent-review.md) |
| 20 | [Inference gateways and API protocols](docs/20-inference-gateways-and-api-protocols.md) |
| ADR | [Architecture decision records](docs/adr/) |

## License

Licensed under the [Apache License 2.0](LICENSE). Every dependency is permissively licensed: `cargo deny check` enforces an allow-list with no exceptions ([ADR-0015](docs/adr/0015-permissive-dependency-licensing.md)). [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) lists the crates compiled into the binary, the components of the bundled Python WebAssembly runtime, and their licence texts. It is generated by `scripts/third-party-notices.py` and installed in the Docker image under `/usr/share/doc/gaia-agent/`.
