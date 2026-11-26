# 02 — Architecture

One Cargo package (`gaia-agent`), one binary, one library. Every module has a single responsibility:

| Module | Responsibility | Nature |
| --- | --- | --- |
| `config` | Reads and validates the environment; `Secret` newtype | deterministic |
| `net` | `SafeHttp`: SSRF-hardened client (resolver, redirects, size limits, retries) | deterministic |
| `gaia` | Typed scoring-API client | deterministic |
| `attachments` | File identification and text extraction | deterministic |
| `sandbox` | CPython-on-WASI runner with fuel, memory and time limits | deterministic boundary around arbitrary code |
| `services` | Search, transcription and video clients | mixed (transcription and video are models) |
| `tools/*` | Rig `Tool` implementations | deterministic |
| `agent/*` | Prompts, Rig agent assembly, governor hook, answer extraction | **probabilistic core**, deterministic shell |
| `eval/*` | Run store, runner, summary, submission | deterministic |
| `redact` | Removes secrets from stored text | deterministic |
| `app` | Wiring shared by the CLI and the web app | — |
| `cli`, `web/*` | Interfaces | deterministic |

## System context

```mermaid
flowchart TB
  Owner((Space owner)) -->|OAuth sign-in| App
  Visitor((Visitor)) -->|read-only| App
  App[gaia-agent<br/>Docker Space or local] -->|questions, files, submit| Scoring[(Course scoring API)]
  App -->|completions| Provider[(LLM provider<br/>Anthropic, OpenAI, ...)]
  App -->|search| Search[(Tavily / Brave)]
  App -->|pages, Wikipedia API, oEmbed| Web[(Public web)]
  App -->|speech to text| STT[(OpenAI / Groq Whisper)]
  App -->|video QA| Gemini[(Gemini)]
  App -->|OIDC| HF[(huggingface.co)]
```

## Components

```mermaid
flowchart LR
  subgraph Interfaces
    CLI[cli.rs]
    WEB[web/mod.rs + pages.rs<br/>auth.rs]
  end
  subgraph Orchestration
    RUN[eval/runner.rs<br/>Evaluator]
    STORE[eval/store.rs<br/>RunStore]
    SUB[eval/submission.rs]
  end
  subgraph Agent
    GA[agent/mod.rs<br/>GaiaAgent::solve]
    GOV[agent/governor.rs<br/>AgentHook]
    ANS[agent/answer.rs]
    MOD[agent/model.rs<br/>Rig catalog]
  end
  subgraph Tools
    T1[web_search] & T2[fetch_url] & T3[wikipedia] & T4[calculator]
    T5[read_attachment] & T6[run_python] & T7[youtube_video] & T8[chess_analysis]
  end
  CLI --> RUN
  WEB --> RUN
  CLI --> SUB
  WEB --> SUB
  RUN --> STORE
  SUB --> STORE
  RUN --> GA
  GA --> GOV
  GA --> ANS
  GA --> MOD
  GA --> Tools
  T2 & T3 & T7 --> NET[net.rs SafeHttp]
  T5 --> ATT[attachments.rs]
  T6 --> SBX[sandbox.rs]
```

## Evaluation sequence

```mermaid
sequenceDiagram
  participant U as Operator
  participant E as Evaluator
  participant S as RunStore
  participant G as Scoring API
  participant A as GaiaAgent
  U->>E: evaluate --all
  E->>G: GET /questions
  E->>S: create run (manifest: questions, model, limits)
  loop each pending task, N concurrently
    E->>E: cancelled? cost budget left?
    E->>G: GET /files/{task_id} (if any)
    E->>A: solve(question, attachment)
    A-->>E: TaskResult (answer, trace, usage, cost)
    E->>S: save tasks/{task_id}.json (atomic)
  end
  E->>S: status = Completed | Cancelled | BudgetExhausted
  U->>U: review results / inspector
  U->>E: submit --confirm (separate, explicit)
```

## The Rig tool-calling loop

```mermaid
sequenceDiagram
  participant GA as GaiaAgent
  participant R as Rig agent runtime
  participant H as Governor hook
  participant M as Model provider
  participant T as Tool (Rust)
  GA->>R: agent.prompt(message).max_turns(24).options(cache)
  loop until a turn has no tool calls, or limits
    R->>H: on_completion_call (token budget left?)
    R->>M: CompletionRequest (preamble, history, tool schemas)
    M-->>R: assistant content (text and/or tool calls)
    R->>H: on_outcome (record usage + visible text)
    R->>H: on_model_turn_finished (final turn has FINAL ANSWER? else retry)
    loop each tool call
      R->>R: decode JSON args into Tool::Args (serde)
      R->>H: on_dispatch (budget, duplicate check → proceed or skip)
      R->>T: call(&mut ToolContext, args)
      T-->>R: Output or ToolError (model-visible message)
      R->>H: on_outcome (record result)
    end
    R->>R: append tool results to history
  end
  R-->>GA: PromptResponse / PromptError::{MaxTurns, Cancelled, Provider}
  GA->>GA: extract FINAL ANSWER, normalise, or forced-answer fallback
```

## Attachment processing

```mermaid
flowchart LR
  F[GET /files/id<br/>size-limited] --> D{detect<br/>magic bytes, then name}
  D -->|image| P[base64 image block in the first user message]
  D -->|text/csv/json/code| X[UTF-8 text]
  D -->|xlsx/xls/ods| C[calamine → CSV per sheet]
  D -->|pdf| PDF[pdf-extract in spawn_blocking + catch_unwind]
  D -->|docx/pptx| O[zip + quick-xml]
  D -->|zip| Z[in-memory listing,<br/>member/size limits, no nesting]
  D -->|audio| A[Whisper via Rig transcription]
  F --> SB[copy under a safe name into a private temp dir<br/>→ read-only /data in the sandbox]
  X & C & PDF & O & Z & A --> RA[read_attachment: paged text]
```

## Authentication and submission

```mermaid
sequenceDiagram
  participant B as Browser
  participant W as gaia-agent
  participant HF as huggingface.co
  B->>W: GET /login
  W->>HF: discovery (.well-known/openid-configuration, once)
  W->>W: PKCE verifier, state, nonce → server-side session
  W-->>B: 303 → HF authorize
  B->>HF: sign in, consent
  HF-->>B: 302 → /oauth/callback?code&state
  B->>W: callback
  W->>W: state matches? (constant time), remove pending login
  W->>HF: token exchange (code + PKCE verifier)
  W->>W: verify ID token: signature (JWKS), iss, aud, exp, nonce
  W->>W: rotate session id; store preferred_username
  Note over W: authorization = username ∈ ADMIN_USERS
  B->>W: POST /runs/{id}/submit (CSRF token, checkbox, typed username)
  W->>W: build + validate payload; refuse if a prior submission is pending/uncertain/succeeded
  W->>W: write submission.json state=Pending
  W->>HF: POST /submit (once, 120 s)
  W->>W: Succeeded | Failed | Uncertain
```

## Trust boundaries

```mermaid
flowchart TB
  subgraph Trusted["Trusted: our code and configuration"]
    CFG[Config + secrets] --> APP[Rust application]
  end
  subgraph SemiTrusted["Authenticated, authorization-checked"]
    ADMIN[Admin browser session]
  end
  subgraph Untrusted["Untrusted inputs"]
    Q[Questions] --- ATT[Attachments] --- WEB[Web pages, search results] --- MODEL[Model output and tool arguments] --- ANON[Anonymous requests]
  end
  Untrusted -->|validated, size-limited, escaped| APP
  ADMIN -->|CSRF + allow-list| APP
  APP -->|only tool results and the question| MODEL
```

The model sees the preamble, the question, the attachment (or a note about it) and tool results, and nothing else. It never sees configuration, keys, the file system or other tasks.

## Data, control and error flow

- **State.** A run lives in `data/runs/<run_id>/`. The run manifest freezes the question set and settings, and each task result is written once, atomically. Web-session state lives in memory, so a restart signs everyone out. The active job lives in a `Mutex<Option<Job>>`, so only one runs at a time.
- **Errors** are typed per layer (`NetError`, `GaiaError`, `ToolError`, `PromptError`, `StoreError`, `SubmissionError`, `AppError`). Tool errors become model-visible feedback, not failures. Provider errors fail a task, after one retry if they are transient (`ProviderError::is_retryable`). A failed task never stops the batch. Store errors surface to the operator.
- **Lifecycle of a run:** `Created → Running → Completed | Cancelled | BudgetExhausted`, plus `Interrupted` (detected at startup). Every state except `Completed` can be resumed, and resuming re-runs missing and `Failed` tasks.
