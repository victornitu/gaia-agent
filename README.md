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

> **Status:** see [docs/13-benchmark-results.md](docs/13-benchmark-results.md) for the latest verified results and [docs/00-implementation-plan.md](docs/00-implementation-plan.md) for what is done, what is blocked and what needs owner action.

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
  Agent -->|Rig catalog| LLM[(Model provider)]
  Tools -->|SafeHttp: public IPs only| Web2[(Web, Wikipedia,<br/>search API)]
  Tools --> Sandbox[WASI CPython<br/>in wasmtime]
  Eval --> GAIA[(Scoring API)]
```

| Tool | What it does | Deterministic? |
| --- | --- | --- |
| `web_search` | Tavily or Brave search results | yes (the provider ranks results) |
| `fetch_url` | Fetches a page or file and returns readable text, paged, or an image | yes |
| `wikipedia` | Searches and reads articles, including **the revision as of a date** | yes |
| `calculator` | Arithmetic and date arithmetic | yes |
| `run_python` | Python 3.12 (standard library only) in a WebAssembly sandbox | yes |
| `read_attachment` | Task file as text, CSV per sheet, transcript or image | mostly (transcription is a model) |
| `youtube_video` | Video metadata; Gemini answers questions about the video | no (sub-model) |
| `chess_analysis` | Legal moves and forced mates from a FEN | yes |

## Quick start

Prerequisites: Rust 1.100 (pinned in `rust-toolchain.toml`; rustup installs it), and optionally Docker.

```bash
cp .env.example .env              # add ANTHROPIC_API_KEY, and TAVILY_API_KEY for web search
scripts/fetch-python-wasm.sh      # optional: enables run_python (25 MB, checksum verified)
cargo run -- doctor               # checks configuration and connectivity; prints no secrets
cargo run -- questions            # lists the 20 questions
cargo run -- solve --task-id <id> # solves one question and prints the full trace
```

## CLI

| Command | Purpose |
| --- | --- |
| `doctor` | Readiness report: credentials (presence only), model capabilities and price, tools, API reachability |
| `questions [--random] [--json]` | List questions |
| `solve --task-id ID \| --random` | Solve one question; saved as a one-task run |
| `evaluate --limit N \| --all \| --task-id ID…` | Batch run with concurrency, cost budget and Ctrl-C cancellation |
| `resume --run-id RUN` | Re-run unfinished and failed tasks |
| `runs` | List saved runs |
| `results --run-id RUN [--task-id ID] [--json]` | Summary table, or one task's full trace |
| `submit --run-id RUN [--dry-run]` | Validate and save the payload (the default; nothing is sent) |
| `submit --run-id RUN --confirm` | Send it, after you type your username to confirm |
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

To deploy, set the API keys as Space **secrets** and push this repository to the Space remote. Full steps, constraints and what persists are in [docs/12-deployment.md](docs/12-deployment.md).

## Benchmark integrity

The agent answers every question with its configured model and tools at runtime. No answers, task-specific logic or question-specific facts appear anywhere in this repository, and submissions happen only on explicit human confirmation. See [docs/10-security-and-threat-model.md](docs/10-security-and-threat-model.md).

## Documentation

The documentation is written as a self-contained course on building agents with Rig. Suggested reading order: 14 (the learning guide), then 02, 03, 09, 05, 04, then the rest as needed.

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
| ADR | [Architecture decision records](docs/adr/) |

## License

Apache-2.0.
