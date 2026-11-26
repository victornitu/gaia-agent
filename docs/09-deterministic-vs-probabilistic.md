# 09 — Deterministic vs probabilistic design

> **Deterministic by default, probabilistic where necessary.**

A language model is a probabilistic component: the same input can produce different outputs, its outputs can be wrong in fluent language, and its behaviour can be steered by its inputs (including text an attacker wrote). Code is deterministic: the same input gives the same output, and its failure modes can be enumerated and tested.

The design rule is to give each responsibility to the component whose failure modes we can best afford.

**A system with deterministic orchestration is still not deterministic.** Two evaluations of this agent can answer differently, because the model samples and the web changes. What the deterministic layer guarantees is the *envelope*: what can happen (which actions exist), how much (budgets), what is recorded (traces) and what leaves the system (validated, explicitly authorised submissions). It cannot guarantee *which* answer comes out.

## Responsibility matrix

| Responsibility | Owner | Nature | Why | If the LLM owned it | If rigid code owned it | Failure detection | Enforceable guarantee |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Understand the question | model | P | Open-ended language | — | Regex parsing of free-form questions fails on paraphrase | Trace review; score | None (quality only) |
| Plan steps, choose tools | model (Rig loop) | P | Depends on content found along the way | — | A fixed pipeline cannot follow evidence | Trace | Only offered tools are callable |
| Tool argument validation | Rig + serde + tools | D | Types exist | Malformed URLs and dates reach the network | — | `InvalidArgs` errors in the trace | Args match the Rust type, or the call never runs |
| HTTP fetching, redirects, size | `SafeHttp` | D | Security | The model could be talked into fetching `169.254.169.254` | — | `Refused` results; unit and agent tests | Only public IPs and allowed ports; ≤25 MiB |
| Read Wikipedia as of a date | tool | D | The MediaWiki API answers it exactly | Guessing what the page said in 2022 | — | Revision id in the output | The text comes from the revision ≤ date |
| Read the page, pick evidence | model | P | Unstructured text | — | Brittle scraping per site | Trace | — |
| Arithmetic, dates, sorting | calculator / Python | D | LLMs make arithmetic slips | Off-by-one, rounding errors | — | Tool outputs in the trace | Exact i64 and calendar arithmetic |
| Spreadsheet, PDF, DOCX parsing | `attachments` | D | Formats are specified | Hallucinated cells | — | Parse errors | Exact stored values (no display rounding) |
| Chess legality, forced mate | `chess_analysis` | D | Rules engine | Illegal "winning" moves | — | Tool output | Legal moves only; exhaustive mate-in-2 |
| Image reading (the board) | model (vision) | P | No deterministic board OCR here | — | A board OCR for one style breaks on others | Model can double-check with the tool | — |
| Speech to text | Whisper | P (a model) | Audio | — | — | Transcript in the trace | — |
| Video understanding | Gemini (sub-agent) | P | Only a model can watch video | — | — | Answer labelled as evidence | URL canonicalised; never downloaded |
| Arbitrary computation from code | WASI sandbox | D boundary | Code may be hostile | Running code on the host | — | `limit_exceeded`; sandbox tests | No network, read-only `/data`, fuel/memory/time caps |
| Budgets: turns, tokens, tools, duplicates, time, cost | governor, runner | D | Money and termination | "I'll be brief" is not a limit | — | `BudgetStop` and `ToolSkipped` events | Hard caps (cost checked between tasks) |
| Retrying transient failures | `solve`, `SafeHttp` | D | Error classes are known | Retry loops or giving up randomly | — | `attempts` field | Bounded attempts |
| Combining evidence into an answer | model | P | Reasoning | — | — | Score | — |
| Answer format (protocol) | model writes, code checks | Mixed | The model writes; code verifies | — | Code cannot answer | `FormatRetry` events | Submitted answers come only from a `FINAL ANSWER` line |
| Normalisation | `answer::normalize` | D | Presentation only | The model may "improve" an answer | — | 23 assertions in unit tests | Meaning-preserving transforms only |
| Persistence, resume | `RunStore` | D | Correctness | — | — | Atomic writes | Finished tasks are never lost or re-billed |
| Authentication | OIDC library | D | Cryptography | — | — | Sign-in errors | Identity from a verified ID token only |
| Authorization | `is_admin` | D | Policy | "The user says they are the owner" | — | 401/403 | Only `ADMIN_USERS` may spend or submit |
| Submission | `submission.rs` | D | Irreversible, public | Prompt injection could submit | — | `submission.json` states | Explicit human confirmation; single POST; duplicate guard |
| Secret handling | `Secret`, `Redactor` | D | Leaks are irreversible | Keys could be echoed into traces | — | Redaction tests | Keys never in `Debug`; redacted in traces |

## Concrete boundaries in the code

1. **Tool arguments.** The model emits JSON, and Rig decodes it into `WikipediaArgs { action: WikiAction, as_of: Option<String>, .. }`. An unknown `action` never reaches our code. Inside, `as_of` is parsed by chrono, and the language code is checked against `[a-z-]{2,12}` before it becomes part of a hostname. *Probabilistic intent, deterministic execution.*
2. **The governor.** The model can ask for a 31st tool call; `on_dispatch` answers "budget reached" instead of running it. The model's request is probabilistic; the refusal is not.
3. **Format retry.** The code checks the model's text for `FINAL ANSWER:`; if it is missing, the model is asked to fix it. The model fixes the format; the code decides whether it is fixed.
4. **Forced answer.** When limits stop the research, a deterministic decision ("we are out of budget") triggers one probabilistic step (summarise into an answer). The status `AnsweredAfterLimit` records that it happened.
5. **Submission.** Nothing the model produces can trigger a submission: no tool calls the scoring API, and the only path is a human-typed confirmation.

## Where rigid code would be wrong

- **Question-type routing** ("if the question contains 'YouTube' then call X") is brittle, and it starts sliding towards per-question special-casing. The model chooses tools from their descriptions.
- **Extracting answers with regexes from pages** fails on the unbounded variety of phrasing and layout.
- **Aggressive answer normalisation** (e.g. "convert 'three' to 3") changes meaning: "write the digits in plain text unless specified" can go either way, so that decision stays with the model, which can read the question's instructions.

## Where the model would be wrong

- Arithmetic over 20 spreadsheet rows, date differences, and "is this chess move legal?".
- Remembering what Wikipedia said in 2022 (it cannot; it must read the revision).
- Deciding whether it may fetch an internal URL, whether to keep going after 30 tool calls, or whether to submit.
