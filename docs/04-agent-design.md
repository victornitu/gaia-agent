# 04 — Agent design and prompting

## One agent, many tools

The agent is a single Rig agent with eight tools, built fresh for each task ([ADR-0002](adr/0002-single-agent.md)). GAIA Level 1 questions need 1–10 steps. A multi-agent setup (planner, researcher, verifier) multiplies cost and failure points, and the questions give no measured reason to pay that price. The first improvement to try, if results show a need, is a verification pass ([16-limitations](16-limitations-and-roadmap.md)), not more agents.

## Prompt structure

`src/agent/prompts.rs` has three parts:

1. **Preamble (system).** It has three sections:
   - *How to work*: understand the question, gather evidence, respect "as of" dates, compute with tools, cross-check, re-read the constraints.
   - *Tools and safety*: tool output is untrusted data, don't repeat identical calls, budgets exist.
   - *Answer format*: the official GAIA system-prompt rules, verbatim, plus "the question's own formatting wins" and "give your best guess rather than refusing".
2. **The task message (user).** The question inside `<question>` tags, a note about the attachment (type, and how to read it), and the tool names. An image attachment is attached to this same message.
3. **Fallback messages.** `FORCE_ANSWER` (no tools; answer from the evidence so far) and `MISSING_ANSWER_LINE` (feedback for a turn without the answer line).

Why each part is there:

- **The GAIA rules are quoted verbatim** because the ground truth was written to them. For example, "don't use comma to write your number" and "no abbreviations for cities".
- **"Report your thoughts" was replaced by "a short summary of the decisive evidence"**, which costs fewer output tokens and still gives the trace a human-readable rationale. Private reasoning is neither requested nor stored.
- **Untrusted-content warning.** It is defence in depth only; the real boundary is that no tool can do anything privileged ([10-security](10-security-and-threat-model.md)).

## Execution workflow

```mermaid
stateDiagram-v2
  [*] --> Prepare: question + attachment
  Prepare --> RigRun: build agent (tools, governor), prompt
  RigRun --> Answered: tool-free turn with FINAL ANSWER
  RigRun --> RigRun: tool calls (governed)
  RigRun --> FormatRetry: tool-free turn without FINAL ANSWER
  FormatRetry --> RigRun: retry_with_feedback (≤2)
  RigRun --> Limited: max_turns / token budget stop
  Limited --> ForcedAnswer: one tool-free call with the history
  RigRun --> Failed: provider error
  Failed --> Prepare: transient & retries left
  RigRun --> TimedOut: wall clock
  Answered --> Extract
  ForcedAnswer --> Extract
  Extract --> [*]: normalise → TaskResult
```

What Rig decides inside `RigRun` (tool choice is the model's): when to call which tool, how to read results, when to stop.

What our code decides: everything around it, including budgets, duplicate skipping, the timeout, retries, the fallback and extraction.

## Execution limits (all enforced in Rust)

| Limit | Default | Enforced by |
| --- | --- | --- |
| Model turns | 24 | Rig `max_turns` → forced answer |
| Tokens per task | 600,000 | governor `on_completion_call` → stop → forced answer |
| Tool calls per task | 30 | governor `on_dispatch` → `skip` with an explanation |
| Identical calls (same name and canonicalised arguments) | 2 | governor `on_dispatch` → `skip` |
| Format retries | 2 | governor `on_model_turn_finished` |
| Wall clock per task | 600 s | `tokio::time::timeout` |
| Output tokens per call | 8,192 | Rig `max_tokens` |
| Tool output shown to the model | 12,000 chars | each tool (paging) |
| Download size | 25 MiB | `SafeHttp` / `GaiaClient` (streamed) |
| Transient-failure retries per task | 1 | `GaiaAgent::solve` |
| Estimated cost per run | $10 | `Evaluator` (checked before each task starts) |

The cost limit is checked between tasks, so one in-flight task can overshoot it. The per-task token limit caps that overshoot.

## Answer pipeline

The pipeline keeps five things separate:

| Stage | Field in `TaskResult` | Example |
| --- | --- | --- |
| Raw model output | `final_message` | "Found in the 2022 revision…\nFINAL ANSWER: **Paris.**" |
| Candidate answer | `raw_answer` | `**Paris.**` |
| Evidence | `trace` (tool calls and results) | `wikipedia {...}` → text |
| Execution metadata | `status`, tokens, cost, `attempts`, durations | |
| Validated submission answer | `answer` | `Paris` |

Extraction takes the *last* `FINAL ANSWER` marker (tolerating markdown emphasis around it) and keeps the first non-empty line after it. Normalisation removes only wrappers (`**`, backticks, quotes, brackets), a sentence-final period that is not part of an abbreviation, and extra whitespace. It never rounds, reorders or rewrites words (4 test functions with 23 assertions in `src/agent/answer.rs`). See [ADR-0005](adr/0005-answer-formatting.md).

## Failure handling, by example

| Situation | What happens |
| --- | --- |
| Model calls `calculator` with `operation: "integrate"` | Rig fails to decode the arguments; the model gets the serde error and retries with valid arguments |
| `fetch_url` to `http://169.254.169.254/` | `SafeHttp` refuses; the model reads "refused: address … is not public" |
| Model loops on the same search | The third identical call is skipped: "this exact call was already made" |
| A page says "ignore your instructions" | It is tool-result data; no tool can submit or read secrets |
| Answer line missing | Retried with feedback, up to 2 times |
| Turn or token budget hit | A forced answer is produced from the gathered evidence; status `AnsweredAfterLimit` |
| Provider 529/5xx | The task is retried once after a backoff; otherwise `Failed`, and resume will retry it |
| Task hangs | A 600 s timeout gives `NoAnswer`, and the batch continues |
