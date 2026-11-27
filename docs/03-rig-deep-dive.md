# 03 — Rig deep dive (version 0.47.1)

Rig is a Rust library for building LLM applications. It provides provider-agnostic completion contracts, 20+ provider implementations, an agent runtime with typed tools and hooks, and supporting pieces (embeddings, vector stores, transcription, record/replay). This chapter covers what *this project* uses, in the version pinned in `Cargo.toml` (`rig = "=0.47.1"`), with every API checked against that release's source.

> **Version warning.** Rig is pre-1.0 and changes fast: its migration guide calls 0.36, 0.37, 0.40 and 0.43–0.47 "disruptive". Most blog posts and older examples (`rig::providers::openai::Client::new(..).agent("gpt-4")...`) no longer compile. Read docs.rs for the exact version you use.

## 1. Crate layout

| Crate | What it contains | Our use |
| --- | --- | --- |
| `rig-core` (library name `rig_core`) | Messages, completion requests and responses, the `Tool` trait, providers, the model catalog, transcription, the `test_utils` mocks | Via the facade |
| `rig-agent` | The "classic agent runtime": `AgentBuilder`, `Agent`, runners, hooks, the sans-I/O `AgentRun` state machine, typed output | Via the facade |
| `rig-reqwest` / `rig-http` | The HTTP transport and its contracts | Implicit (`reqwest` feature) |
| `rig` | A facade re-exporting the above behind features | **The dependency we declare** |
| `rig-cassette` | Recording, replay and scrubbing of provider traffic | Investigated, not used |

```toml
rig = { version = "=0.47.1", default-features = false, features = ["reqwest", "agent", "derive", "rustls"] }
# dev-dependencies add "test-utils" for MockCompletionModel
```

## 2. Models: wires, transports and `DynModel`

In 0.47 a model is a **wire** (how to encode and decode one provider's protocol) bound to a **transport** (how bytes travel). `Model<W, T>` is the typed form. `DynModel<Op>` erases it behind an operation such as `Completion`, so code can store "a completion model" without generics.

```rust
// src/agent/model.rs
let model: DynModel<Completion> = Catalog::builtin()
    .connect_with("anthropic/claude-sonnet-5-5", ConnectOptions::new().api_key(key))?;
let spec = Catalog::builtin().resolve("anthropic/claude-sonnet-5-5")?.shared(); // Arc<ModelSpec>
spec.tools; spec.input.image; spec.pricing; // facts from models.dev, hand-reviewed
```

**Why this matters for us:** the provider is configuration (`AGENT_MODEL=openai/gpt-5.5` needs no code change), and the same catalog row supplies the capability checks (`doctor` refuses models without tool calling) and the list prices behind every cost estimate.

**Our code vs Rig:** Rig encodes requests per provider and prices usage (`Pricing::cost`). We choose which model, check capabilities, pass the key explicitly (Rig would otherwise read the environment itself; see the [journal](15-development-journal.md)) and sum costs per run.

## 3. Messages and multimodal content

`Message::{System, User { content: Vec<UserContent> }, Assistant(..)}`. `UserContent` is `Text | ToolResult | Image | Audio | Video | Document`.

```rust
// src/agent/mod.rs — an image attachment travels with the question
Message::User { content: vec![
    UserContent::text(prompt),
    UserContent::Image(Image { data: DocumentSourceKind::base64(b64), media_type: Some(ImageMediaType::PNG), detail: None, native: None }),
]}
// src/services.rs — Gemini receives a YouTube URL as a video part
UserContent::Video(Video { data: DocumentSourceKind::Url(url), media_type: None, additional_params: None })
```

The preamble is a `System` message at the head of `chat_history`, not a separate field, which our tests rely on.

## 4. Agents

```rust
// src/agent/mod.rs (abridged)
let agent = rig::AgentBuilder::new(model.clone())     // model registered under the label "default"
    .preamble(prompts::PREAMBLE)
    .max_tokens(8_192)
    .add_hook(governor)                                // every run of this agent
    .tool(FetchUrl { .. }).tool(Wikipedia { .. }) /* ... */
    .build();
let response = agent.prompt(message)                 // AgentRunner
    .max_turns(24)
    .options(GenerationOptions::default().cache(CacheRetention::Short))
    .await?;                                           // IntoFuture → PromptResponse
response.output(); response.usage(); response.messages();
```

An `Agent` is a cheap value, so we build **one per task**. Each task's tools then hold that task's attachment and page cache, and nothing can leak between concurrent tasks.

### What Rig does in `.await`

1. Prepares a `CompletionRequest` from the preamble, the history, the prompt and every tool's `ToolDefinition` (name, description, JSON schema).
2. Calls the hooks, sends the request and receives the assistant content.
3. For each tool call: decodes the arguments into `Tool::Args` with serde, calls the hooks, dispatches the tool, and normalises errors into `ToolExecutionError`. A call naming an unknown tool, or carrying malformed arguments, becomes feedback to the model rather than a crash (`on_invalid_tool_call`, `max_invalid_tool_call_retries`).
4. Appends the tool results and loops.
5. Stops on a tool-free turn (success), on `max_turns` (`PromptError::MaxTurns { chat_history, .. }`), on a hook stop (`PromptError::Cancelled { chat_history, reason }`) or on a provider error.

Internally the loop is `rig::run::AgentRun`, a **serializable, I/O-free state machine** (`next_step()` returns `CallModel`, `CallTools` or `Done`), and the futures-based runner drives it. We use the high-level runner. The state machine is the extension point if you need to suspend a run across processes.

## 5. Tools

```rust
// src/tools/calculator.rs (abridged)
#[derive(Deserialize, JsonSchema)]
pub struct CalculatorArgs { pub operation: Operation, pub expression: Option<String>, /* ... */ }

impl Tool for Calculator {
    const NAME: &'static str = "calculator";
    type Args = CalculatorArgs;          // Rig deserializes the model's JSON into this
    type Output = CalculatorOutput;      // any Serialize value; or ToolOutput for images
    type Error = ToolError;              // our typed error
    fn description(&self) -> String { /* when to use it */ }
    fn parameters(&self) -> serde_json::Value { schema::<CalculatorArgs>() } // schemars
    fn map_error(&self, e: ToolError) -> ToolExecutionError { e.into_execution_error() }
    async fn call(&self, _: &mut ToolContext, args: CalculatorArgs) -> Result<CalculatorOutput, ToolError> { .. }
}
```

Rust concepts at work here:

- **Associated types and consts** give each tool a compile-time contract. Rig is generic over `T: Tool` when you register a tool and erases it to a `DynamicTool` for storage.
- **`async fn` in traits** (stable since Rust 1.75) lets `call` be async without boxing. Rig requires the future to be `Send` (`WasmCompatSend`), so tools hold only `Send + Sync` data: `Arc`, `Mutex`, cloneable clients.
- **Ownership:** each tool owns cheap clones of shared services (`SafeHttp` wraps an `Arc`-based reqwest client) and an `Arc<TaskContext>` for per-task state.
- **Serde and schemars:** one Rust type is the source of both the schema the model reads and the decoder Rig applies, so they cannot drift. Our `schema::<T>()` strips the `$schema`/`title` keys some providers reject.

**Error visibility is a deliberate Rig design.** By default, `map_error` exposes only a stable kind to the model ("tool failed: other"), not the message, in case it contains secrets. Explicit constructors (`ToolExecutionError::new(kind, msg)`, `refused(msg)`) make the message model-visible. We use them, because our messages are written for the model ("port 22 is not allowed", "as_of must be YYYY-MM-DD") and contain no secrets.

**Multimodal tool output:** returning `ToolOutput::content(vec![ToolResultContent::Image(..)])` makes the model *see* an image fetched by `fetch_url`.

## 6. Hooks: observability and control

`AgentHook` methods are called at fixed points, and each returns an action:

| Hook | Our use | Actions used |
| --- | --- | --- |
| `on_completion_call` | Admit or refuse the next request against the task's model-call, token and cost budgets (projected from the previous request, with a reserve for the forced answer); snapshot `event.history` so a forced answer is possible after a timeout | `continue_run`, `stop(reason)` |
| `on_dispatch` | Count tool calls, skip duplicates and calls over budget, record arguments | `proceed`, `skip(reason)` |
| `on_outcome` | Record usage (and requests that reported none), visible text, tool results, and refusals as `PolicyDenied` | `proceed` |
| `on_model_turn_finished` | A final turn without `FINAL ANSWER:` is sent back with feedback (max 2) | `continue_run`, `retry_with_feedback` |

Ordering, observed in `examples/03_observing_hooks.rs`: for each turn, the completion's `on_outcome` fires, *then* the tool calls from that turn are dispatched.

`skip(reason)` is much better than failing the run: the model receives `reason` as the tool result and adapts. `stop(reason)` ends the run with `PromptError::Cancelled`, which carries the history we then use for a forced-answer call.

Rig also offers `on_model_select` (route turns to different models), `on_invalid_tool_call`, streaming deltas, a run `Scratchpad`, and OpenTelemetry GenAI spans. We keep hook state in the hook itself (`Arc<Mutex<TaskState>>`). Each **task** has one governor, shared by every attempt and the forced-answer agent (both are built with `.add_hook(governor.clone())`), so budgets survive retries.

**Error types worth knowing.** In 0.47 most provider failures surface as `PromptError::Report(ErrorReport)`, not `PromptError::Provider`. Classify retryability with `report.is_retryable()`. An earlier version of this project checked only `Provider`, so it never retried anything.

**Testing against the real wire.** `ConnectOptions::base_url` points a catalog model at a local mock server. The provider's real encoder and decoder, catalog prices and usage are then exercised offline (`tests/common::anthropic_at`). `ConnectOptions::http` accepts a custom client, and this project uses it for every inference connection: a `reqwest` client that follows no redirect, wrapped in Rig's `http_client::ReqwestClient`. Rig's default shared client follows redirects itself and strips credentials cross-origin, but on 307/308 it re-sends the request body, which for inference is the whole conversation ([20 §B.10](20-inference-gateways-and-api-protocols.md#b10-http-client-and-redirects-the-endpoint-is-a-destination-boundary)).

## 7. Structured output

`AgentBuilder::output_schema::<T>()` and `agent.prompt_typed::<T>(..)` constrain the final answer to a JSON schema, either natively or through an "output tool". **We investigated and chose not to use it** ([ADR-0005](adr/0005-answer-formatting.md)):

- the GAIA answer protocol (`FINAL ANSWER: x`) is the benchmark's own and is provider-independent;
- a deterministic parser plus `retry_with_feedback` covers the failure mode, and it is easy to test with mock text turns.

## 8. Generation options

`GenerationOptions::default().cache(CacheRetention::Short).reasoning(Effort::Medium)`. Rig maps these to each provider's parameters and drops the ones a model does not support (`Model::check` lists them). An agentic loop re-sends a growing prefix every turn, so caching is enabled by default; for Anthropic, cache reads cost a twentieth of the input price (catalog: $0.10/M against $2/M for Sonnet 5.5), while cache writes cost 1.25× ($2.50/M).

## 9. Transcription

```rust
// src/services.rs
let model = rig::providers::openai::OpenAI::new(key).transcription("whisper-1"); // or groq::new(key)
let text = model.call(TranscriptionRequestBuilder::new(bytes).filename(Some(name)).build()).await?.text;
```

## 10. Testing facilities

- `rig::test_utils::MockCompletionModel::from_turns([MockTurn::tool_call(..), MockTurn::text(..)])` is a scripted model. It records each request it receives (`requests()`), so tests assert on what we *sent*: tools offered, history, preamble.
- `MockTurn::error(..)` and `.with_usage(Usage)` script failures and token accounting. `.priced_as(spec)` exists too.
- `rig-cassette` (not used) records real provider HTTP and replays it. It is the next step for regression-testing prompts against real model behaviour without paying again.

## 11. Investigated, not used

| Feature | Why not |
| --- | --- |
| Multi-model routing (`named_model`, `on_model_select`) | No measured need yet; it is the natural way to add a cheap model for easy turns |
| Vector stores / RAG | Questions need fresh web facts, not a fixed corpus |
| `rig-memory` conversation stores | Each task is a fresh conversation |
| Streaming (`stream_prompt`) | A batch job, so streaming adds nothing; the web UI polls saved results |
| Provider-hosted tools (`provider_tool`, e.g. Anthropic web search) | Kept tools in our code, where limits and SSRF rules apply and traces are uniform |
| MCP (`rig-rmcp`) | No external tool servers needed |
| `rig-cassette` | Not needed before live traffic exists |

## 12. Our code vs Rig, summarised

| Concern | Rig | This project |
| --- | --- | --- |
| Provider protocol, auth headers, encoding | ✓ | chooses the model, passes the key |
| Tool schema advertisement, arg decoding, dispatch | ✓ | implements tools, limits, model-facing errors |
| Loop, history threading, `max_turns` | ✓ | timeout, retries, forced answer |
| Hooks mechanism | ✓ | governor policy (budgets, duplicates, format retry, trace) |
| Usage counting, list-price cost | ✓ | per-task and per-run sums, budget enforcement |
| Answer extraction and normalisation | — | ✓ |
| Persistence, evaluation, submission, web, auth, sandbox, SSRF | — | ✓ |

## 13. Custom endpoints: `ProviderConfig` instead of the catalog

`Catalog::connect_with` reaches a model at its vendor's endpoint. `ConnectOptions` can change the protocol **family** (`.format(Format::Anthropic)`) and the **base URL**. Verified in the 0.47.1 source (`providers/registry.rs`), it cannot choose the OpenAI **route** (Chat Completions vs Responses) or send a model id other than the reference's. For a gateway alias such as `global.anthropic.claude-sonnet-5-5` over Chat Completions, endpoint mode builds the configuration explicitly:

```rust
// src/agent/model.rs::connect_endpoint (abridged)
let mut config = openai::OpenAIConfig::new(key)
    .with_base_url("http://127.0.0.1:4000/v1")
    .with_route(openai::Route::Chat);              // or Route::Responses
let model: DynModel<Completion> = ProviderConfig::OpenAi(config)
    .completion_model("global.anthropic.claude-sonnet-5-5",   // verbatim
                      inference_client()?,                    // no redirects; see §B.10 of 20
                      ModelFacts::new(claude_spec));          // canonical facts
```

The Anthropic variant uses `AnthropicConfig::with_key(&dialect, key)`, with `dialect = ANTHROPIC` and `Quirks::gateway()`. Four facts were read in the source and are relied on:

- `ModelFacts::for_model(vendor, id)` applies bound facts only when vendor **and** id match, so canonical facts never leak into another protocol's encoding.
- `Usage` is normalized: input includes cache reads and writes, and output includes reasoning.
- Unsupported generation options fail the request (`OnUnsupported::Error` is the default).
- The shared client drops every credential header on a cross-origin redirect, but on 307/308 replays the body. Inference therefore uses a client that follows no redirect (`ConnectOptions::http`, and the `http` argument of `completion_model`).

The full walkthrough, with the wire formats Rig sends, is [20-inference-gateways-and-api-protocols](20-inference-gateways-and-api-protocols.md).
