# 20 — Inference gateways and API protocols

> **The GAIA agent knows how to speak standard inference APIs. It does not need to know what infrastructure implements them.**

This chapter explains how the agent reaches a model through an operator-configured endpoint: an inference gateway such as LiteLLM, a self-hosted server such as vLLM or Ollama, an enterprise gateway, or the vendor's own API. It covers the architecture (A), how Rig 0.47.1 implements it and how this project uses it (B), the three protocols in detail (C), a LiteLLM tutorial (D), complete configuration examples (E), troubleshooting (F), and a protocol for comparative experiments (G).

Status labels used throughout:

- **Implemented**: the code exists in this repository.
- **Mock-tested**: covered by `tests/gateway.rs` against local mock servers (synthetic credentials, no real model).
- **Live-verified**: observed against a real deployment. On 2026-11-27 (`v0.1.0`), the application itself ran `smoke --strict` through a standard API-compatible gateway, with one model, over all three protocols. The checks were completion, typed tool calling with a complete tool-result round trip, and vision: nine passed checks, 15 model requests, an estimated $0.118 in total ([13](13-benchmark-results.md#live-capability-verification-2026-11-27)). A full 20-question baseline then ran over Chat Completions. **Not** live-verified: prompt caching and reasoning parameters, and full benchmark runs over Responses or Anthropic Messages.

All gateway examples in this chapter are synthetic or generic (`example-gw/...` aliases, the common local default `127.0.0.1:4000`). The operator's real gateway configuration is private and is not documented here.

---

## A. Inference gateway architecture

```mermaid
flowchart LR
    A[GAIA Rust Agent] --> B[Rig Completion Abstraction<br/>DynModel&lt;Completion&gt;]
    B --> C[OpenAI Chat Completions<br/>POST /v1/chat/completions]
    B --> D[OpenAI Responses<br/>POST /v1/responses]
    B --> E[Anthropic Messages<br/>POST /v1/messages]
    C --> F[Configured Inference Gateway]
    D --> F
    E --> F
    F --> G[Upstream Model A]
    F --> H[Upstream Model B]
    F --> I[Self-hosted Model]
```

### What an inference gateway is

An inference gateway is an HTTP server that **exposes one or more standard inference APIs** and **forwards each request to an upstream model**, translating between formats where necessary. Clients see a stable URL, a stable credential and stable model aliases, and the gateway hides where the model actually runs. Typical responsibilities:

- **Protocol translation**: accept an OpenAI Chat Completions request and send the upstream provider whatever format it needs, then translate the reply back.
- **Routing and aliases**: map a client-facing model name (`example-gw/claude-sonnet-5-5`) to a concrete upstream deployment, possibly with load balancing or regional routing.
- **Authentication**: issue the client a gateway credential, and hold the upstream providers' credentials itself.
- **Accounting**: count tokens, attribute spend to keys or teams, enforce quotas.
- **Policy**: rate limits, logging, content filters, model allow-lists.

**LiteLLM** is one such gateway (its "proxy server" mode). It exposes OpenAI-compatible endpoints (`/v1/chat/completions`, `/v1/responses`, `/v1/models`, ...) and an Anthropic-compatible `/v1/messages`, and routes each model alias to an upstream provider according to its own configuration. Which endpoints and optional features a particular LiteLLM deployment offers depends on its version and configuration. **Do not assume that every LiteLLM deployment exposes the same endpoints or capabilities.**

### Four things that are easy to confuse

| Concept | What it is | Example | Where it appears here |
| --- | --- | --- | --- |
| **Underlying model** | The trained model that produces tokens | Claude Sonnet 5.5 | `AGENT_MODEL` (canonical identity) |
| **API protocol** | The request and response format on the wire | OpenAI Chat Completions | `AGENT_PROTOCOL` |
| **API provider / gateway** | The server that accepts the request | a LiteLLM proxy on `127.0.0.1:4000` | `AGENT_BASE_URL` |
| **Deployed model identifier** | The name *that server* uses for the model | `example-gw/claude-sonnet-5-5` | `AGENT_REMOTE_MODEL_ID` |

All four vary independently. Claude Sonnet reached through an OpenAI-format gateway is still Claude Sonnet. Its capabilities, limits and (arguably) its prices are Claude Sonnet's. Only the transport differs. That is why the application keeps **identity and metadata** (catalog reference plus operator overrides) separate from **transport** (protocol, endpoint, remote id, credential). See [ADR-0016](adr/0016-model-identity-and-transport.md).

### Why the application does not need to know the upstream infrastructure

The gateway's whole purpose is to make the upstream transparent. If the agent knew that a model ultimately runs on a particular cloud, it would need that cloud's SDK, credentials, regions and request format, which duplicates what the gateway already does and couples the agent to one deployment. Instead the agent speaks one of three public, documented protocols to one URL with one credential. The same binary then works against the vendor's own API, a local vLLM, or a corporate gateway, by configuration alone.

This project therefore contains **no** cloud-specific SDK, credential handling, region logic or model routing, and **no** LiteLLM-specific client. LiteLLM is simply one server that implements the standard protocols.

### Credential boundaries

```
 operator shell ──AGENT_API_KEY──▶ GAIA agent ──Authorization/x-api-key──▶ gateway ──(gateway's own upstream credentials)──▶ upstream
                                         │
                                         └── never sends ANTHROPIC_API_KEY / OPENAI_API_KEY to the gateway
```

- The **gateway credential** (`AGENT_API_KEY`) authenticates the agent to the gateway. It is used for nothing else: not for transcription, not for any other provider.
- **Upstream credentials** live in the gateway. The agent never sees them.
- **Vendor keys** (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ...) are read only in catalog mode, and only sent to that vendor's own endpoint.

### Routing and aliases

The remote model id is an **opaque string** chosen by the gateway operator. It may contain dots, colons, slashes and hyphens (`openai.gpt-oss-120b-1:0`, `us.deepseek.r1-v1:0`). The agent sends it **verbatim** as the request's `model` field: it never splits, rewrites or interprets it. An alias may also change meaning over time (the gateway operator can repoint it), which is one reason the experiment identity records the remote id and endpoint (section G).

### Cost and usage reporting

The gateway reports token usage in the protocol's format. Rig normalizes it (section B.6), and the agent prices it **itself**, from the effective prices in the model profile:

| Kind of figure | Meaning | Where |
| --- | --- | --- |
| Reported token usage | What the gateway's reply says was consumed | `TaskResult.input_tokens`/`output_tokens` |
| Catalog list price | Rig catalog price for the vendor's own API | `PricingSource::CatalogList` |
| Gateway pricing assumption | The catalog list price assumed to apply through the gateway (`AGENT_MODEL_PRICING=catalog`) | `PricingSource::CatalogAssumed` |
| Explicit operator pricing | `AGENT_MODEL_*_USD_PER_MTOK`, possibly an explicit zero | `PricingSource::Operator` |
| Unknown price | No price; refused while a cost cap is set under `UNKNOWN_COST_POLICY=refuse` | `PricingSource::Unknown` |
| Estimated expenditure | reported usage × effective prices (+ reservations for unreported usage) | `estimated_cost_usd`, `accounting` |
| Actual upstream billing | What someone is invoiced; **never known to the agent** | your gateway's or provider's billing |

A local gateway is **not** free by default: it may forward every request to a paid upstream. So a custom endpoint gets **no price** unless the operator sets one or explicitly assumes the catalog's.

### Limits of protocol compatibility

Implementing a protocol's *endpoint* does not mean implementing *every feature* of it. A gateway may accept Chat Completions but reject `tools`, drop images, ignore `reasoning_effort`, reject OpenAI's `prompt_cache_retention`, omit `usage`, or translate tool schemas imperfectly for its upstream. Each optional feature must be verified separately (section D, step 11), and the agent never silently switches protocol, drops tools or retries with different parameters after an incompatibility.

---

## B. Rig provider architecture (as implemented in 0.47.1)

All references are to the pinned `rig-core 0.47.1` source and to this repository.

### B.1 Catalog and specs

`rig::catalog::Catalog::builtin()` is a snapshot of models.dev metadata. `Catalog::resolve("anthropic/claude-sonnet-5-5")` returns a `ModelSpec` with `tools`, `input.image`, `max_input_tokens`, `context_window`, `max_output_tokens`, `pricing: Option<Pricing>` and `caching.retention`. `Pricing { input, output, cache_read, cache_write }` is in USD per million tokens, and `Pricing::cost(&Usage)` prices one reply.

### B.2 Provider registry and dialects

`rig::providers::registry` maps a vendor to a **protocol family** (`Format::OpenAi`, `Format::Anthropic`, `Format::Gemini`) and a **dialect**: a constant describing one server's quirks (default base URL, key variable, auth header, which optional fields it accepts). `openai::wire::OPENAI` and `anthropic::wire::ANTHROPIC` are the vendors' own dialects. `anthropic::wire::Quirks::gateway()` is Rig's documented default for Messages-format gateways.

`ProviderConfig` is the explicit configuration: `ProviderConfig::OpenAi(OpenAIConfig)` or `ProviderConfig::Anthropic(AnthropicConfig)`. Its method

```rust
ProviderConfig::completion_model(&self, model: &str, http: DynHttpClient, facts: ModelFacts)
    -> DynModel<Completion>
```

builds Rig's own completion wire for an **arbitrary model id**, on a given HTTP client, encoding with given facts. This is the method endpoint mode uses.

### B.3 Two connection paths

**Catalog mode** (`AGENT_PROTOCOL` unset or `auto`, unchanged behaviour), `src/agent/model.rs::connect_catalog`:

```rust
Catalog::builtin().connect_with("anthropic/claude-sonnet-5-5",
    ConnectOptions::new().api_key(vendor_key))
```

The catalog row picks the family and dialect. `ConnectOptions` can override the **family** (`.format(Format::Anthropic)`) and the **base URL** (`.base_url(..)`), which the tests use through `ModelHandle::connect_at`. **Verified limitation:** `ConnectOptions` cannot choose between Chat Completions and Responses (the OpenAI *route*), and the model id it sends is always the catalog reference's. It therefore cannot express "Claude Sonnet, via Chat Completions, as `example-gw/claude-sonnet-5-5`" without inventing a fictitious `openai/...` reference. We do not do that.

**Endpoint mode** (`AGENT_PROTOCOL` set), `src/agent/model.rs::connect_endpoint`:

```rust
// OpenAI Chat Completions or Responses
let mut config = openai::OpenAIConfig::new(key)          // dialect: openai::wire::OPENAI
    .with_base_url(root.openai_base_url())               // "{root}/v1"
    .with_route(openai::Route::Chat);                    // or Route::Responses
config.auth = openai::wire::Auth::Bearer;                // OptionalBearer + empty key = no header
ProviderConfig::OpenAi(config)

// Anthropic Messages
let mut dialect = anthropic::wire::ANTHROPIC;
dialect.quirks = anthropic::wire::Quirks::gateway();
dialect.quirks.tool_input_streaming = anthropic::wire::ToolInputStreaming::Off;
dialect.quirks.auth = anthropic::wire::Auth::ApiKey;    // or OptionalBearer
ProviderConfig::Anthropic(AnthropicConfig::with_key(&dialect, key)
    .with_base_url(root.anthropic_base_url()))           // "{root}", Rig appends /v1/messages

// then, for either
config.completion_model(&remote_model_id, Transport::default().shared()?, ModelFacts::new(spec))
```

Both paths return `DynModel<Completion>`, stored in `ModelHandle.model`. The agent loop, hooks, tools and ledger never see which wire is underneath.

### B.4 Base URLs: one convention, normalized in one place

Rig's two families expect different base URLs. The OpenAI wire appends `/chat/completions` or `/responses` to a base that **includes** `/v1` (`https://api.openai.com/v1`). The Anthropic wire appends `/v1/messages` to a base **without** it, and `anthropic::wire::normalize_base_url` strips a trailing `/v1`, `/messages` or `/v1/messages`.

So that one value works for all three protocols, `AGENT_BASE_URL` is the **API root**: the server plus any deployment prefix, **without** `/v1`. `src/inference.rs::ApiRoot::parse` normalizes it once:

| Input | Normalized root | Chat Completions request |
| --- | --- | --- |
| `http://127.0.0.1:4000` | `http://127.0.0.1:4000` | `http://127.0.0.1:4000/v1/chat/completions` |
| `http://127.0.0.1:4000/` | same | same |
| `http://127.0.0.1:4000/v1` or `/v1/` | same (one trailing `/v1` is accepted and removed) | same |
| `https://gw.example.com/inference` | `https://gw.example.com/inference` | `https://gw.example.com/inference/v1/chat/completions` |
| `https://GW.example.com:443/inference/v1` | `https://gw.example.com/inference` | same |

**Refused** (configuration error naming `AGENT_BASE_URL`): a missing scheme; schemes other than `http`/`https`; credentials in the URL (`https://user:pw@...`); a query or fragment; a path that names an endpoint (`/chat/completions`, `/completions`, `/responses`, `/messages`, `/models`); `/v1/v1`; empty segments (`//`); surrounding whitespace; and plaintext `http://` to a non-loopback host unless `AGENT_ALLOW_PLAINTEXT_HTTP=true`. Duplicate segments such as `/v1/v1/messages` therefore cannot occur. The tests check each case (`src/inference.rs`, `tests/gateway.rs::a_deployment_prefix_is_kept_for_every_protocol`). A server whose OpenAI-compatible API is **not** under `{root}/v1` is outside this convention.

### B.5 Remote model ids and facts

`completion_model` sends `remote_model_id` verbatim. The canonical spec is passed as `ModelFacts::new(spec)`. Verified in `catalog/facts.rs`: a wire consults bound facts only when **both** the vendor and the id match (`ModelFacts::for_model(vendor, model)`). Claude's facts therefore never shape an OpenAI-protocol request, and shape an Anthropic-protocol request only when the remote id equals the catalog id. For an unknown id, Rig's wires fall back to the vendor's naming rules. Both the OpenAI rule (`openai::reads_images`) and the Anthropic rule treat unknown ids as image-capable at the *wire* level, so whether an image is sent is decided by **our** profile, not Rig's guess.

### B.6 Usage normalization

Rig's `completion::Usage` is normalized across protocols (verified in `anthropic/streaming.rs::Counts::usage` and the OpenAI decoders):

- `input_tokens` = **every** input token, including cache reads and writes. Anthropic reports these separately, and Rig adds them in. OpenAI's `prompt_tokens` already includes `cached_tokens`.
- `output_tokens` = every output token, **reasoning included**. `reasoning_tokens` is a breakdown, not an addition.
- `cached_input_tokens` / `cache_creation_input_tokens` are breakdowns of `input_tokens`.

`Pricing::cost` prices `input − cache_read − cache_write` at the input rate and each cache part at its own rate. Nothing is double-counted. `tests/gateway.rs::missing_partial_and_cache_usage_are_accounted` checks exact costs for Anthropic cache fields and for OpenAI cached and reasoning tokens.

### B.7 Model metadata and the profile

`src/agent/model.rs::ModelProfile::resolve` combines, field by field, in this precedence:

1. **Explicit operator configuration** (`AGENT_MODEL_*`) → `MetadataSource::Operator`.
2. **Verified metadata**: *reserved*. Nothing automated counts as verification: `/v1/models` listings are advertisements, and a passing smoke check is evidence the operator then turns into an assertion.
3. **Rig catalog** entry of the canonical reference → `MetadataSource::Catalog`.
4. **Unknown** → `MetadataSource::Unknown`.

Consequences:

- Unknown **tool** support refuses to connect (`ModelError::ToolSupportUnknown`), because the agent requires tools.
- **Vision** that is unknown or unsupported is an execution constraint, not just prompt text (review finding GW-P2-01). Images are withheld from the task message, which says so. Every tool returns a structured note instead of the image (`tools::web::image_output`, the only place tool output becomes an image, for `read_attachment` and `fetch_url`). And the governor refuses any request whose conversation still holds image content (`RequestLimits::images`), including the forced answer.
- **Input capacity** (`max_input_tokens`) and **context window** (combined input + output) are separate facts. Sonnet's catalog entry lists a 1,000,000-token context window and no input limit; the first version of this code presented the context window as the input limit. The governor checks both before every request (section B.9).
- `AGENT_MAX_OUTPUT_TOKENS` above a known output capacity is refused.
- **Prices**: see section A.

### B.8 Generation options per protocol

The agent sends `max_tokens` (`AGENT_MAX_OUTPUT_TOKENS`), and optionally `temperature`, `reasoning(effort)` and `cache(retention)`. Rig maps each option per wire and, by default (`OnUnsupported::Error`), **fails the request** if the catalog says the model cannot honour it. Our consequences:

- Prompt caching is **off by default on a custom endpoint**. Rig's OpenAI wire would add `prompt_cache_retention`, an OpenAI-specific parameter a gateway may reject. Opt in with `AGENT_PROMPT_CACHE=on` after a smoke check.
- In catalog mode the agent requests the shortest retention the model's catalog entry honours. Before this change the default configuration requested `Short` for `openai/gpt-5.5`, whose catalog entry lists only 24-hour retention, and Rig refused **every request**. This was found by `tests/gateway.rs::direct_openai_catalog_mode_is_unchanged`.
- Reasoning effort and temperature are sent only when set. Whether the gateway honours them is a live question.

### B.9 Lifecycle hooks and deterministic governance

Nothing about governance depends on the transport. The `Governor` hook (`src/agent/governor.rs`) sees each request and reply of *any* `DynModel`. It admits each model call against the shared `TaskLedger` (projected cost at the profile's prices, invocation limits, token limits), settles reported usage, and charges the reservation of a request that got no reply. Deadlines, cancellation, durable attempt history and run reservations are unchanged. `tests/gateway.rs::governance_applies_to_custom_endpoints` shows the invocation limit and a cost cap stopping gateway requests.

**Per-request model capacity (GW-P3-01).** Separate from the task's *cumulative* token budget and from its *cost* budget, each request must fit the model:

| Limit | What it bounds | Source |
| --- | --- | --- |
| Model input capacity | estimated input tokens of one request | `AGENT_MODEL_MAX_INPUT_TOKENS`, else the catalog's `max_input_tokens` |
| Model context window | estimated input + requested output of one request | `AGENT_MODEL_CONTEXT_WINDOW_TOKENS`, else the catalog's `context_window` |
| Model output capacity | the configured `AGENT_MAX_OUTPUT_TOKENS` | checked once, at connect time |
| Task token budget | tokens summed over every request of a task | `AGENT_MAX_TOKENS_PER_TASK` |
| Cost budgets | estimated USD per task and per run | `MAX_COST_USD_PER_TASK`, `MAX_COST_USD_PER_RUN` |

The estimate reuses the governor's existing projection. After the first response it is the reported input plus output of the previous request plus new tool output; before it, the serialized conversation at 4 characters per token plus a 4,000-token allowance for the preamble and tool schemas. Images count 1,600 tokens each instead of their base64 length. A request that does not fit is **not sent**. The reason is traced (`BudgetStop`), the evidence gathered so far is kept, and the bounded forced answer is attempted only if it fits too. Nothing is truncated, dropped or compacted. This is an estimate: character counts are not tokenizers, provider message overhead and image tokenization differ, and a provider can still reject a request the estimate admitted. With unknown capacity (neither fact known) this check cannot be made, and `doctor` says so. Tests: `tests/gateway.rs::{requests_within_the_model_capacity_are_sent, accumulated_tool_results_can_exceed_the_input_capacity, the_context_window_counts_the_requested_output, model_capacity_is_distinct_from_the_task_token_budget}`.

### B.10 HTTP client and redirects: the endpoint is a destination boundary

**Inference requests follow no redirect** (`src/agent/model.rs::inference_client`), in endpoint and catalog mode. They go through Rig's own reqwest adapter (`rig::http_client::ReqwestClient::from`) around a `reqwest::Client` built with `redirect::Policy::none()`. rig-reqwest keeps a caller's client's redirect policy, turns the 3xx into a non-success error, and does not classify 3xx as retryable. So a redirect is a failed request, reported with its status, and nothing is sent anywhere else, not even to another path on the same server. Configure the real API root.

Why header stripping was not enough (review finding GW-P1-01): the first version used Rig's shared client. On a cross-origin redirect it removes `Authorization` and `x-api-key` (verified in `rig-reqwest`), but on **307 and 308 it re-sends the method and the body**. An inference body is the whole conversation: system prompt, question, tool results, attachments and images. The credential stayed home, the data did not. The test that "proved" safety asserted that the other origin received the requests without credentials.

Four separate properties:

- **Credential confidentiality**: the key is never sent to an unintended destination.
- **Request-content confidentiality**: the prompt and conversation are never sent to an unintended destination.
- **Destination authorization**: only the operator-configured endpoint receives inference requests; neither the model nor a server's `Location` header can add another.
- **Trusted vs untrusted destinations**: the inference endpoint is trusted operator configuration (so `127.0.0.1` is allowed there). Model-directed web requests go through `SafeHttp`, a different client with SSRF protection, which still refuses loopback and private addresses and re-validates every redirect hop.

Tests: `tests/gateway.rs::{redirects_never_carry_requests_to_another_destination, no_redirect_status_is_followed, redirect_failures_are_not_retried, same_origin_redirects_are_not_followed_either}`. They put confidential markers in the prompt and in a tool result, cover every protocol and auth scheme and 301/302/303/307/308, and assert that the other server receives **zero** requests. The main test fails against the previous transport. An HTTPS-to-HTTP downgrade is impossible by construction, since no redirect of any kind is followed; it has no separate TLS test.

---

## C. The three API protocols

Sources: the OpenAI API reference (Chat Completions, Responses), the Anthropic Messages API reference, and the Rig 0.47.1 implementation. Rows describe the **standard**. The last column of the support matrix (section C.5) says what was verified where.

### C.1 Comparison

| Property | Chat Completions | Responses | Anthropic Messages |
| --- | --- | --- | --- |
| Endpoint | `POST /v1/chat/completions` | `POST /v1/responses` | `POST /v1/messages` |
| Authentication | `Authorization: Bearer <key>` | `Authorization: Bearer <key>` | `x-api-key: <key>` + `anthropic-version: 2023-06-01` (many gateways also accept Bearer) |
| Conversation representation | `messages`: array of `{role, content}` with roles `system`/`developer`, `user`, `assistant`, `tool` | `input`: array of typed **items** (`message`, `function_call`, `function_call_output`, `reasoning`, ...) | `messages`: alternating `user`/`assistant`, each with an array of typed content **blocks** |
| System instructions | A `system` (or `developer`) message | Top-level `instructions` (Rig's default for OpenAI) | Top-level `system` (string or text blocks) |
| Tool definitions | `tools: [{type:"function", function:{name, description, parameters}}]` | `tools: [{type:"function", name, description, parameters}]` (flat) | `tools: [{name, description, input_schema}]` |
| Tool invocation format | Assistant message with `tool_calls: [{id, type:"function", function:{name, arguments:"<JSON string>"}}]` | Output item `{type:"function_call", call_id, name, arguments:"<JSON string>"}` | Content block `{type:"tool_use", id, name, input:{...object...}}` |
| Tool-result format | Message `{role:"tool", tool_call_id, content}` | Input item `{type:"function_call_output", call_id, output}` | `user` content block `{type:"tool_result", tool_use_id, content}` |
| Conversation state | Stateless: the client re-sends history | Can be stateful (`previous_response_id`, `store`), or stateless if the client re-sends items. **Rig re-sends history locally** and sends no `previous_response_id` (verified in the mock tests) | Stateless: the client re-sends history |
| Image input | Content part `{type:"image_url", image_url:{url:"data:image/png;base64,..."}}` | Content part `{type:"input_image", image_url:"data:..."}` | Block `{type:"image", source:{type:"base64", media_type, data}}` |
| Reasoning support | `reasoning_effort` (reasoning models) | `reasoning: {effort, summary}`; reasoning items can be replayed | `thinking: {type, budget_tokens}` / adaptive thinking; signed thinking blocks replayed |
| Prompt caching | Automatic on OpenAI; `prompt_cache_key`, `prompt_cache_retention` | Same as Chat | Explicit `cache_control` breakpoints on blocks |
| Token usage | `usage.prompt_tokens` (includes `prompt_tokens_details.cached_tokens`), `completion_tokens` (includes `completion_tokens_details.reasoning_tokens`) | `usage.input_tokens` (incl. `input_tokens_details.cached_tokens`), `output_tokens` (incl. `output_tokens_details.reasoning_tokens`) | `usage.input_tokens` (**excludes** cache), `cache_read_input_tokens`, `cache_creation_input_tokens`, `output_tokens` |
| Streaming | SSE `chat.completion.chunk`; usage only with `stream_options.include_usage` | SSE typed events (`response.output_text.delta`, ...) | SSE typed events (`message_start`, `content_block_delta`, ...) |
| Gateway portability | **Highest**: the de facto lingua franca; most gateways and local servers implement it | Newer; fewer servers implement it fully, especially stateful features | Implemented by Anthropic and a growing set of gateways; translation to non-Anthropic upstreams varies |

This agent does not stream. Rig's agent issues unary requests, and the mock tests serve plain JSON replies.

### C.2 Chat Completions: a complete tool exchange

Synthetic model id and abbreviated prompts. The shapes are those Rig sent in `tests/gateway.rs`.

Request 1:

```http
POST /v1/chat/completions
Authorization: Bearer <AGENT_API_KEY>
Content-Type: application/json
```
```json
{
  "model": "example-gw/sonnet-alias",
  "messages": [
    {"role": "system", "content": [{"type": "text", "text": "You are a meticulous research agent ..."}]},
    {"role": "user", "content": "Answer the following question. ... compute 17 * 23 ..."}
  ],
  "tools": [{"type": "function", "function": {
    "name": "calculator",
    "description": "Deterministic calculator ...",
    "parameters": {"type": "object", "properties": {"operation": {"$ref": "#/$defs/Operation"}, "expression": {"type": ["string", "null"]}}, "required": ["operation"], "$defs": {"...": "..."}}
  }}],
  "max_tokens": 4096
}
```

Reply 1 (the model calls the tool):

```json
{"id": "chatcmpl-1", "object": "chat.completion", "model": "example-gw/sonnet-alias",
 "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": null,
   "tool_calls": [{"id": "call_1", "type": "function",
     "function": {"name": "calculator", "arguments": "{\"operation\":\"evaluate\",\"expression\":\"17 * 23\"}"}}]}}],
 "usage": {"prompt_tokens": 1000, "completion_tokens": 50, "total_tokens": 1050}}
```

Request 2 (Rig appends the assistant turn and the tool result):

```json
{"model": "example-gw/sonnet-alias",
 "messages": [
   {"role": "system", "content": [{"type": "text", "text": "..."}]},
   {"role": "user", "content": "... compute 17 * 23 ..."},
   {"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function",
     "function": {"name": "calculator", "arguments": "{\"operation\":\"evaluate\",\"expression\":\"17 * 23\"}"}}]},
   {"role": "tool", "tool_call_id": "call_1", "content": "{\"result\":\"391\"}"}
 ],
 "tools": ["... unchanged ..."], "max_tokens": 4096}
```

Reply 2: `{"choices": [{"message": {"role": "assistant", "content": "FINAL ANSWER: 391"}, "finish_reason": "stop"}], "usage": {...}}`.

### C.3 Responses: the same exchange

```http
POST /v1/responses
Authorization: Bearer <AGENT_API_KEY>
```
```json
{"model": "example-gw/sonnet-alias",
 "instructions": "You are a meticulous research agent ...",
 "input": [{"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "... compute 17 * 23 ..."}]}],
 "tools": [{"type": "function", "name": "calculator", "description": "...", "parameters": {"...": "..."}}],
 "max_output_tokens": 4096}
```

Reply 1:

```json
{"id": "resp_1", "object": "response", "status": "completed", "model": "example-gw/sonnet-alias",
 "output": [{"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "calculator",
             "arguments": "{\"operation\":\"evaluate\",\"expression\":\"17 * 23\"}", "status": "completed"}],
 "usage": {"input_tokens": 1000, "output_tokens": 50, "total_tokens": 1050,
           "output_tokens_details": {"reasoning_tokens": 30}}}
```

Request 2 re-sends the history as items. There is no `previous_response_id`: Rig keeps conversation state locally.

```json
{"model": "example-gw/sonnet-alias", "instructions": "...",
 "input": [
   {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "..."}]},
   {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "calculator",
    "arguments": "{\"operation\":\"evaluate\",\"expression\":\"17 * 23\"}", "status": "completed"},
   {"type": "function_call_output", "call_id": "call_1", "output": "{\"result\":\"391\"}", "status": "completed"}
 ],
 "tools": ["..."], "max_output_tokens": 4096}
```

Reply 2: `{"output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "FINAL ANSWER: 391"}]}], "usage": {...}}`. Note that the 30 reasoning tokens are *inside* `output_tokens: 50`.

### C.4 Anthropic Messages: the same exchange

```http
POST /v1/messages
x-api-key: <AGENT_API_KEY>
anthropic-version: 2023-06-01
```
```json
{"model": "example-gw/sonnet-alias",
 "system": [{"type": "text", "text": "You are a meticulous research agent ..."}],
 "messages": [{"role": "user", "content": [{"type": "text", "text": "... compute 17 * 23 ..."}]}],
 "tools": [{"name": "calculator", "description": "...", "input_schema": {"type": "object", "...": "..."}}],
 "max_tokens": 4096}
```

Reply 1:

```json
{"id": "msg_1", "type": "message", "role": "assistant", "model": "example-gw/sonnet-alias",
 "content": [{"type": "tool_use", "id": "toolu_1", "name": "calculator",
              "input": {"operation": "evaluate", "expression": "17 * 23"}}],
 "stop_reason": "tool_use",
 "usage": {"input_tokens": 1000, "output_tokens": 50}}
```

Request 2: the tool call is replayed as an assistant block, and the result goes back in a **user** turn:

```json
{"model": "example-gw/sonnet-alias", "system": ["..."],
 "messages": [
   {"role": "user", "content": [{"type": "text", "text": "..."}]},
   {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "calculator",
     "input": {"operation": "evaluate", "expression": "17 * 23"}}]},
   {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
     "content": [{"type": "text", "text": "{\"result\":\"391\"}"}]}]}
 ],
 "tools": ["..."], "max_tokens": 4096}
```

Anthropic's `input_tokens` **excludes** cache reads and writes. Rig adds `cache_read_input_tokens` and `cache_creation_input_tokens` into its normalized `input_tokens`.

In endpoint mode, tool definitions carry no `eager_input_streaming` field (the agent does not stream, and a strict translator may reject the field), and no OpenAI parameters are ever sent on this protocol.

### C.5 Support matrix

| Capability | Chat Completions | Responses | Anthropic Messages |
| --- | --- | --- | --- |
| Request path, prefix, `/v1` normalization | implemented, mock-tested | implemented, mock-tested | implemented, mock-tested |
| Exact remote model id | implemented, mock-tested | implemented, mock-tested | implemented, mock-tested |
| Auth: standard header | Bearer, mock-tested | Bearer, mock-tested | x-api-key, mock-tested |
| Auth: alternative | — | — | Bearer (`AGENT_AUTH=bearer`), mock-tested |
| Auth: none (`AGENT_AUTH=none`) | mock-tested | implemented (same code as Chat) | mock-tested |
| Basic completion | mock-tested; **live-verified by the operator (curl)** | mock-tested; **live-verified (curl)** | mock-tested; **live-verified (curl)** |
| Typed tool call parsed | mock-tested | mock-tested | mock-tested |
| Tool-result round trip | mock-tested | mock-tested | mock-tested |
| Strict smoke round-trip evidence (random challenge) | mock-tested | mock-tested | mock-tested |
| Image input (task message and tool results) | mock-tested | mock-tested | mock-tested |
| Images withheld for text-only / unknown vision, every path | mock-tested | mock-tested | mock-tested |
| No redirect followed (body and key stay at the endpoint) | mock-tested | mock-tested | mock-tested |
| Request capacity checked before sending | mock-tested | shared governor | shared governor |
| Usage normalization (cache, reasoning) | mock-tested | reasoning mock-tested | cache mock-tested |
| Missing / partial usage | mock-tested | implemented (shared accounting) | mock-tested |
| Reasoning effort | implemented (Rig mapping); not tested here | implemented; not tested here | implemented; not tested here |
| Prompt caching | off by default; opt-in untested against a gateway | same | same |
| Any of the above **through the agent against the real gateway** | **not yet**: run section D | **not yet** | **not yet** |

---

## D. LiteLLM integration tutorial

Localhost is used as a development example, not a requirement. Replace the URL with your gateway's. Never paste a real key into a file you commit; the examples read it from the shell.

### 1. Connect to the gateway

Confirm the server answers (most LiteLLM deployments expose a health route; yours may differ):

```bash
curl -sS -o /dev/null -w '%{http_code}\n' http://127.0.0.1:4000/health/liveliness
```

### 2. Base URL

Use the API root, without `/v1`: `AGENT_BASE_URL=http://127.0.0.1:4000`. A trailing `/v1` is accepted and removed. A deployment prefix stays: `https://gw.example.com/inference`.

### 3. Supply the credential without exposing it

Put the key in a shell variable from your own secret store (for example `export GATEWAY_TOKEN=...` from a password manager, **not** typed into a committed file), then map it:

```bash
export AGENT_API_KEY="$GATEWAY_TOKEN"     # never echo it; `doctor` reports only presence
```

### 4. Discover models (when the server implements it)

```bash
curl -sS http://127.0.0.1:4000/v1/models -H "Authorization: Bearer $AGENT_API_KEY" | jq -r '.data[].id'
```

The list is an **advertisement**, not proof that a model calls tools or reads images. LiteLLM may also report limits through its own routes. Treat those as operator metadata to copy into `AGENT_MODEL_MAX_*` if you trust them.

### 5. Choose the remote id

Copy an id exactly, for example `example-gw/claude-sonnet-5-5`. It is sent verbatim.

### 6–8. Test each protocol by hand (each costs a few tokens)

```bash
# Chat Completions
curl -sS http://127.0.0.1:4000/v1/chat/completions \
  -H "Authorization: Bearer $AGENT_API_KEY" -H 'Content-Type: application/json' \
  -d '{"model":"example-gw/claude-sonnet-5-5","max_tokens":20,
       "messages":[{"role":"user","content":"Reply with the word ready."}]}' | jq '.choices[0].message.content, .usage'

# Responses
curl -sS http://127.0.0.1:4000/v1/responses \
  -H "Authorization: Bearer $AGENT_API_KEY" -H 'Content-Type: application/json' \
  -d '{"model":"example-gw/claude-sonnet-5-5","max_output_tokens":20,
       "input":"Reply with the word ready."}' | jq '.output, .usage'

# Anthropic Messages (the agent sends x-api-key by default; try both if unsure)
curl -sS http://127.0.0.1:4000/v1/messages \
  -H "x-api-key: $AGENT_API_KEY" -H 'anthropic-version: 2023-06-01' -H 'Content-Type: application/json' \
  -d '{"model":"example-gw/claude-sonnet-5-5","max_tokens":20,
       "messages":[{"role":"user","content":"Reply with the word ready."}]}' | jq '.content, .usage'
```

If `/v1/messages` answers with Bearer but not with `x-api-key`, set `AGENT_AUTH=bearer`.

### 9. Configure the agent

See examples 3–5 in section E. You only switch `AGENT_PROTOCOL` between them.

### 10. `doctor` (free: contacts no model)

```bash
cargo run --release -- doctor
```

Check: the protocol, the full endpoint URL, the remote id, "AGENT_API_KEY (set), sent as bearer", the capability sources, and the pricing line.

### 11. Synthetic smoke checks (paid, bounded by `--max-cost-usd`)

```bash
cargo run --release --locked -- smoke --strict --capability completion --capability tool-calling --max-cost-usd 0.30
cargo run --release --locked -- smoke --strict --capability vision --max-cost-usd 0.20
```

`--strict` exits non-zero unless every requested check **passed**. A missing credential, a check skipped for lack of an envelope, an unexpected answer and a reply without usage all fail it.

`tool-calling` is a **round-trip challenge** (review finding GW-P2-02). The check attaches a generated text file holding a fresh random verification code (`SMK-XXXXXXXXXX`; synthetic, not a secret). It passes only if the trace shows, in order:

1. a typed `read_attachment` call from the model;
2. its dispatch and successful execution;
3. a result carrying the code;
4. a further model response after that result;
5. the exact code as the answer;
6. complete usage.

The model cannot know the code without the round trip. The old version passed on the arithmetic answer `391` plus a `calculator` call event, which a capable model can produce without the tool result.

**Why $0.30, when the checks cost a few cents.** The envelope is not an estimate of spend. Each request is *admitted* only if the projected cost of that request and of a possible forced answer fits what is left, and those projections reserve the full `AGENT_MAX_OUTPUT_TOKENS`. At $10/M output, 4,096 tokens reserve about $0.04 per request, twice. A $0.10 envelope can refuse the second request of the round trip before it is sent. Estimated actual spend for both checks is about $0.02–0.05 at Sonnet list prices. The envelope bounds *estimates*, not your invoice.

### 12. Usage and estimated spend

Each smoke run prints tokens and estimated cost per check and saves a redacted report to its own file, `DATA_DIR/smoke/<timestamp>-<random>.json` (consecutive runs never overwrite each other). The report includes `protocol`, `endpoint`, `remote_model_id` and, for `tool-calling`, the `evidence` steps:

```bash
jq '.[] | {capability, outcome, protocol, input_tokens, output_tokens, estimated_cost_usd, evidence}' data/smoke/*.json
```

Estimates use **your** prices (`AGENT_MODEL_*_USD_PER_MTOK`) or the assumed catalog ones. Compare them with the gateway's own spend reporting, if it has any.

### 13. A controlled GAIA evaluation

Not `--limit 3`: the first three questions served are not a representative sample. Choose the task ids **before** running, by the selection policy of [13 §F](13-benchmark-results.md#stage-f--three-question-controlled-evaluation): one web-research question, one attachment question whose capability passed the smoke checks, and one reasoning or computation question. Choose from question text and attachment type only; never look at answers. Web research needs a configured and verified search service (`TAVILY_API_KEY` or `BRAVE_SEARCH_API_KEY`, with its per-call price): the gateway provides inference, not search.

```bash
EVAL_CONCURRENCY=1 MAX_COST_USD_PER_RUN=2 MAX_COST_USD_PER_TASK=0.50 \
  cargo run --release --locked -- evaluate --task-id "$TASK_A" --task-id "$TASK_B" --task-id "$TASK_C" \
  --label sonnet-gateway-smoke-3
cargo run --release --locked -- results --run-id <id>
```

Each running task reserves its full `MAX_COST_USD_PER_TASK` against the run cap until it settles (ADR-0011). With concurrency 1, $2 covers three $0.50 reservations plus spend. Nothing is submitted: `submit` is a separate, dry-run-by-default command.

---

## E. Configuration examples

Every variable below is recognized by the application (`src/config.rs`, `src/inference.rs`). Model aliases in examples 6–7 are synthetic.

**Example 1: direct Anthropic (catalog mode)**

```dotenv
AGENT_MODEL=anthropic/claude-sonnet-5-5
ANTHROPIC_API_KEY=...            # from your shell or secret store
```

**Example 2: direct OpenAI (catalog mode)**

```dotenv
AGENT_MODEL=openai/gpt-5.5
OPENAI_API_KEY=...
TRANSCRIPTION_PROVIDER=none      # otherwise OPENAI_API_KEY also enables Whisper transcription
```

**Example 3: LiteLLM, OpenAI Chat Completions** (recommended first)

```dotenv
AGENT_MODEL=anthropic/claude-sonnet-5-5
AGENT_PROTOCOL=openai-chat
AGENT_BASE_URL=http://127.0.0.1:4000
AGENT_REMOTE_MODEL_ID=example-gw/claude-sonnet-5-5
# AGENT_API_KEY comes from the shell: export AGENT_API_KEY="$GATEWAY_TOKEN"

AGENT_PROMPT_CACHE=off
AGENT_MAX_OUTPUT_TOKENS=4096
AGENT_MODEL_PRICING=catalog      # or explicit AGENT_MODEL_*_USD_PER_MTOK, see below
TRANSCRIPTION_PROVIDER=none
UNKNOWN_COST_POLICY=refuse
EVAL_CONCURRENCY=1
```

Claude Sonnet is in Rig's catalog, so tools, vision and limits come from it (source: catalog). The gateway's price is **not** known to the catalog. Either assume the list price (`AGENT_MODEL_PRICING=catalog`, recorded as "assumed for this endpoint"), or state your own:

```dotenv
AGENT_MODEL_INPUT_USD_PER_MTOK=2
AGENT_MODEL_OUTPUT_USD_PER_MTOK=10
AGENT_MODEL_CACHE_READ_USD_PER_MTOK=0.1
AGENT_MODEL_CACHE_WRITE_USD_PER_MTOK=2.5
```

**Example 4: LiteLLM, OpenAI Responses**: as example 3 with `AGENT_PROTOCOL=openai-responses`.

**Example 5: LiteLLM, Anthropic Messages**: as example 3 with `AGENT_PROTOCOL=anthropic-messages`, plus `AGENT_AUTH=bearer` only if the gateway refuses `x-api-key`.

**Example 6: unknown or self-hosted model**

```dotenv
AGENT_MODEL=selfhosted/qwen-27b-instruct      # canonical name of your choosing; not in Rig's catalog
AGENT_PROTOCOL=openai-chat
AGENT_BASE_URL=http://127.0.0.1:8000          # e.g. a local vLLM server
AGENT_REMOTE_MODEL_ID=qwen-27b-instruct
AGENT_AUTH=none                                # this local server needs no key

AGENT_MODEL_SUPPORTS_TOOLS=true                # your assertion; verify with smoke --strict
AGENT_MODEL_SUPPORTS_IMAGES=false
AGENT_MODEL_MAX_INPUT_TOKENS=98304
AGENT_MODEL_MAX_OUTPUT_TOKENS=32768
AGENT_MAX_OUTPUT_TOKENS=4096                   # per request, must not exceed the line above
AGENT_MODEL_INPUT_USD_PER_MTOK=0               # an explicit zero is a declaration:
AGENT_MODEL_OUTPUT_USD_PER_MTOK=0              #   recorded as operator pricing, not "unknown"
```

Without `AGENT_MODEL_SUPPORTS_TOOLS=true`, connecting is refused: the agent needs tools and will not assume them.

**Example 7: remote enterprise gateway over HTTPS**

```dotenv
AGENT_MODEL=anthropic/claude-sonnet-5-5
AGENT_PROTOCOL=openai-chat
AGENT_BASE_URL=https://inference.example.com/llm
AGENT_REMOTE_MODEL_ID=team-a/sonnet-prod
AGENT_MODEL_INPUT_USD_PER_MTOK=2.4             # your organisation's internal rate
AGENT_MODEL_OUTPUT_USD_PER_MTOK=12
# AGENT_API_KEY from the shell or the platform's secret store
```

### Variable reference

| Variable | Type / values | Default | Rules |
| --- | --- | --- | --- |
| `AGENT_MODEL` | `vendor/model` | `anthropic/claude-sonnet-5-5` | Canonical identity; non-empty vendor and model |
| `AGENT_PROTOCOL` | `auto`, `openai-chat`, `openai-responses`, `anthropic-messages` | `auto` (catalog mode) | Anything else is an error; no fallback between protocols |
| `AGENT_BASE_URL` | URL (API root) | — | Required in endpoint mode; refused in catalog mode; see B.4 |
| `AGENT_REMOTE_MODEL_ID` | opaque string | the model part of `AGENT_MODEL` | Endpoint mode only; no whitespace or control characters; sent verbatim |
| `AGENT_API_KEY` | secret | — | Endpoint mode only; required unless `AGENT_AUTH=none`; never read in catalog mode, never used by other services |
| `AGENT_AUTH` | `bearer`, `x-api-key`, `none` | protocol standard (Bearer / x-api-key) | `x-api-key` only for `anthropic-messages`; `none` forbids `AGENT_API_KEY` |
| `AGENT_ALLOW_PLAINTEXT_HTTP` | bool | `false` | Permits `http://` to a non-loopback host |
| `AGENT_MODEL_SUPPORTS_TOOLS` / `_IMAGES` | bool | catalog, else unknown | Operator assertion, overrides catalog |
| `AGENT_MODEL_MAX_INPUT_TOKENS` / `_OUTPUT_TOKENS` | 1..=100000000 | catalog, else unknown | Advertised capacity; input checked before each request (estimated); output checked against `AGENT_MAX_OUTPUT_TOKENS` at connect |
| `AGENT_MODEL_CONTEXT_WINDOW_TOKENS` | 1..=100000000 | catalog `context_window`, else unknown | Combined input + requested output, checked before each request (estimated) |
| `AGENT_MODEL_INPUT_USD_PER_MTOK`, `_OUTPUT_` | 0..=10000 | — | Both or neither |
| `AGENT_MODEL_CACHE_READ_USD_PER_MTOK`, `_CACHE_WRITE_` | 0..=10000 | unknown | Need input and output prices |
| `AGENT_MODEL_PRICING` | `auto`, `catalog` | `auto` | `catalog` + explicit prices is an error |
| `AGENT_PROMPT_CACHE` | bool | on in catalog mode, **off** in endpoint mode | Now strict: unknown values are an error |
| `AGENT_MAX_OUTPUT_TOKENS` | 256..=128000 | 8192 | Per-request limit (unchanged) |
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ... | secret | — | Catalog mode: the first set of the variables Rig's registry names for the vendor |

**Credential precedence**, precisely: in catalog mode the vendor's own variables, in Rig's order (`ProviderId::api_key_envs`). In endpoint mode `AGENT_API_KEY` only, or nothing with `AGENT_AUTH=none`. There is no cross-over in either direction, and no fallback.

---

## F. Troubleshooting

| Symptom | Likely cause | What to do |
| --- | --- | --- |
| `401`/`403` in the task error | Wrong or missing `AGENT_API_KEY`; wrong header style | `doctor` shows "set" and the header. For Messages, try `AGENT_AUTH=bearer`. Test with curl (D.6) |
| `404` model not found / "invalid model" | The remote id is not an alias on that gateway | Copy it exactly from `/v1/models`; ids are case- and punctuation-sensitive |
| `404` on the path | Base URL points below the API root, or the server is not under `{root}/v1` | `doctor` prints the full endpoint URL; compare with your curl test |
| `.../v1/v1/...` | Cannot happen: such URLs are refused at startup | Give the root, e.g. `http://127.0.0.1:4000` |
| "unknown protocol" | Typo in `AGENT_PROTOCOL` | Exactly `openai-chat`, `openai-responses` or `anthropic-messages` |
| Protocol works in curl but not in the agent | An optional field the gateway rejects: tool schema features (`$defs`/`$ref`/`oneOf`), `prompt_cache_retention`, `reasoning_effort` | Keep `AGENT_PROMPT_CACHE=off` and no reasoning effort; run `smoke --strict --capability completion` then `tool-calling` to isolate |
| "tool support … is unknown" | Model not in Rig's catalog | Set `AGENT_MODEL_SUPPORTS_TOOLS=true` once you know it works, then verify with smoke |
| Tool-calling smoke `Responded`, no tool call | The model or gateway did not emit a typed call | Try another protocol (a separate experiment, not a fallback) or model |
| Vision smoke `NotConfigured` | Images unknown or unsupported | Set `AGENT_MODEL_SUPPORTS_IMAGES=true` only after checking the model reads images |
| `UnsupportedOption` / reasoning errors | Rig refuses an option the catalog says the model lacks; or the gateway rejects it | Unset `AGENT_REASONING_EFFORT` / `AGENT_TEMPERATURE` |
| "usage incomplete" | Gateway reply without `usage` | Charged at the reservation and marked incomplete; strict smoke fails. Check the gateway's configuration |
| Cost refusal: "model (no price …)" | Custom endpoint without prices under `UNKNOWN_COST_POLICY=refuse` | Set `AGENT_MODEL_*_USD_PER_MTOK` or `AGENT_MODEL_PRICING=catalog` |
| Budget admission refused | A cap below one request's projected cost | Raise `MAX_COST_USD_PER_TASK` or lower `AGENT_MAX_OUTPUT_TOKENS` |
| Timeouts | Slow upstream, or task deadline | `AGENT_TASK_TIMEOUT_SECS`; transient errors are retried `EVAL_TASK_RETRIES` times with **the same** settings |
| TLS errors | Private CA for an enterprise gateway | Install the CA in the system trust store (or set `SSL_CERT_FILE`); never disable verification |
| Error with status 301/302/303/307/308 | The gateway redirects | Redirects are never followed for inference, because the body would go with them: set `AGENT_BASE_URL` to the final API root |
| "model input capacity" / "model context window" stop | The estimated request exceeds the model's limits (e.g. a 20,000-token model after long tool results) | A larger model, a lower `AGENT_MAX_OUTPUT_TOKENS`, or correct `AGENT_MODEL_*` limits; nothing is truncated automatically |
| Image tasks answered "cannot see the image" | Vision unknown or unsupported: images are withheld everywhere | Set `AGENT_MODEL_SUPPORTS_IMAGES=true` only after `smoke --strict --capability vision` passes |
| "plaintext http:// to the non-loopback host" | `http://` to a LAN host | Use HTTPS, or `AGENT_ALLOW_PLAINTEXT_HTTP=true` on a trusted network |

**Docker networking.** Inside a container, `127.0.0.1` is the **container itself**, not your machine. On macOS Docker Desktop use `AGENT_BASE_URL=http://host.docker.internal:4000` (not loopback, so it also needs `AGENT_ALLOW_PLAINTEXT_HTTP=true`, or use HTTPS). On Linux either run with `--network host` (then `127.0.0.1` works) or add `--add-host=host.docker.internal:host-gateway`. The gateway must listen on an interface the container can reach.

**Hugging Face Space.** A hosted Space runs on Hugging Face's infrastructure and **cannot reach your machine's loopback** or private network. Do not expose a private gateway to the internet to make this work. Run gateway experiments locally (CLI or local Docker). The Space keeps using a direct provider, or a gateway your organisation already operates on the public internet with proper authentication.

---

## G. Comparative experiments

The aim is to vary **one probabilistic factor** while the deterministic machinery (prompts, tools, limits, ledger, answer extraction) stays fixed. The experiment identity (`src/eval/experiment.rs`) records the inference block, so runs are never mixed: a resume after changing the protocol, endpoint, remote id, capabilities, limits or pricing is refused and names the differing component. Rotating the key is not a change.

### Experiment A: same model, different protocols

Fixed: `AGENT_MODEL`, `AGENT_REMOTE_MODEL_ID`, `AGENT_BASE_URL`, prices, `AGENT_MAX_OUTPUT_TOKENS`, temperature (unset), `AGENT_PROMPT_CACHE=off`, no reasoning effort, all limits, `EVAL_CONCURRENCY=1`. Varied: `AGENT_PROTOCOL`.

Unavoidable differences to record: system instructions are a message (Chat), `instructions` (Responses) or `system` (Messages); tool schemas are wrapped differently; Messages requires `max_tokens`; the gateway's translation to its upstream may differ per protocol.

```bash
for p in openai-chat openai-responses anthropic-messages; do
  AGENT_PROTOCOL="$p" cargo run --release --locked -- smoke --strict --json \
     --capability completion --capability tool-calling --max-cost-usd 0.30 > "smoke-$p.json"
  printf '%s: exit=%s\n' "$p" "$?"
done
jq -s 'map(.[] | {protocol, remote_model_id, capability, outcome,
                  tool_call: .evidence.tool_call_received, tool_result: .evidence.tool_result_returned,
                  next_request: .evidence.subsequent_model_request, usage_complete: .evidence.usage_complete,
                  input_tokens, output_tokens, estimated_cost_usd, duration_ms, detail})' smoke-*.json
```

One sample per protocol establishes compatibility, not speed or quality: do not rank protocols on it. Then run the same three pre-selected GAIA task ids (section D.13) once per protocol, each with its own label (`A-chat`, `A-responses`, `A-messages`).

Measure, per run: completion success, tool-calling reliability (trace `ToolCall` events), multi-turn handling (tasks with more than one tool call), answer formatting (`FormatRetry` events, answer status), tokens, estimated cost, latency (`duration_ms`), errors and capability differences. `results --json` exposes all of these.

### Experiment B: different models, same protocol

Fixed: `AGENT_PROTOCOL=openai-chat`, endpoint, limits, prompts. Varied: `AGENT_MODEL` (canonical identity, or a synthetic one plus `AGENT_MODEL_*` metadata for models outside the catalog) and `AGENT_REMOTE_MODEL_ID`. A gateway's model list is not evidence of tools or vision. For a model outside the catalog, assert tools and set its capacities explicitly; leave vision unset (withheld) until its own vision smoke passes. Each model first passes `smoke --strict --capability completion --capability tool-calling`, and models that fail it are excluded and noted. Example for a small model (gateway-advertised limits are not verified):

```bash
AGENT_MODEL=selfhosted/qwen3-8b AGENT_REMOTE_MODEL_ID=qwen3-8B \
AGENT_MODEL_SUPPORTS_TOOLS=true AGENT_MODEL_MAX_INPUT_TOKENS=20000 AGENT_MODEL_MAX_OUTPUT_TOKENS=20000 \
AGENT_MODEL_INPUT_USD_PER_MTOK=<your rate> AGENT_MODEL_OUTPUT_USD_PER_MTOK=<your rate> \
  cargo run --release --locked -- smoke --strict --capability completion --capability tool-calling --max-cost-usd 0.30
```

A 20,000-token input capacity is enforced per request. Long GAIA research conversations will hit it, and those tasks stop with a recorded reason rather than an oversized request. Start with synthetic checks, then representative GAIA tasks evaluated locally.

Do **not** submit each variant to the official leaderboard to obtain correctness labels. `submit` stays a separate, deliberate step. No automated multi-model benchmark framework is introduced: these are separate runs of the existing evaluator, identified by their experiment fingerprints.
