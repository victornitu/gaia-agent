# 06 — Model providers and costs

## Selecting a model

`AGENT_MODEL` is the model's **canonical identity**, a Rig catalog reference `vendor/model`. By default (catalog mode) it also chooses how the model is reached, and the key is read from the vendor's variable, the first set of those Rig's registry names for the vendor (`ProviderId::api_key_envs`):

| Vendor | Example reference | Key variable |
| --- | --- | --- |
| Anthropic | `anthropic/claude-sonnet-5-5` (default) | `ANTHROPIC_API_KEY` |
| OpenAI | `openai/gpt-5.5` | `OPENAI_API_KEY` |
| OpenRouter | `openrouter/<model>` | `OPENROUTER_API_KEY` |
| Groq, Mistral | `groq/...`, `mistral/...` | `GROQ_API_KEY`, `MISTRAL_API_KEY` |

To reach the same model through an inference gateway or a self-hosted server, set `AGENT_PROTOCOL` (`openai-chat`, `openai-responses`, `anthropic-messages`), `AGENT_BASE_URL`, `AGENT_REMOTE_MODEL_ID` and `AGENT_API_KEY`. See [20-inference-gateways-and-api-protocols](20-inference-gateways-and-api-protocols.md). Vendor keys are not read in that mode.

**Fixed while adding endpoints (2026-11-27):** the vendor key was never actually copied into the model configuration (`api_key: None`), so `ModelHandle::connect` could not connect outside the tests, which built the configuration by hand. Catalog mode now reads it. In addition, the default prompt-cache request (short retention) was refused by Rig for `openai/gpt-5.5`, whose catalog entry lists only 24-hour retention. The agent now requests a retention the catalog lists.

No provider has been called live during development (no credentials were available). Only the catalog lookup and key handling were exercised; the agent logic was tested against Rig's mock model. All vendors share the same `Catalog::connect_with` code path. Gemini is used for video only, through `GEMINI_API_KEY`.

`doctor` checks that the key is present, the model is in the catalog, it **supports tool calling** (otherwise it is refused at connect time) and whether it accepts images (if not, image attachments are described in text instead of attached).

## Prices used for estimates

The effective price has a recorded **source**: the operator's `AGENT_MODEL_*_USD_PER_MTOK` (including an explicit zero); the catalog list price (catalog mode); the catalog list price *assumed* for a custom endpoint (`AGENT_MODEL_PRICING=catalog`); or unknown. A custom endpoint never inherits catalog prices silently, because a gateway's charges are not the catalog's. Unknown prices are refused while a cost cap is set under `UNKNOWN_COST_POLICY=refuse`.

These are Rig's built-in catalog prices (a models.dev snapshot, 2026-11-23), in USD per million tokens. They are list prices, not invoices: batch discounts, long-context tiers and provider-hosted tool fees are excluded.

| Model | Input | Output | Cache read | Cache write | Context | Role |
| --- | --- | --- | --- | --- | --- | --- |
| `anthropic/claude-opus-5-5` | 4 | 20 | 0.20 | 5 | 1M | strongest reference |
| `anthropic/claude-sonnet-5-5` | 2 | 10 | 0.10 | 2.5 | 1M | **default** |
| `anthropic/claude-haiku-5-5` | 0.10 | 0.50 | 0.01 | 0.125 | 1M | economical (0.5/2.5 above 100k context) |
| `anthropic/claude-fable-5-1` | 10 | 50 | 0.25 | 12.5 | 1M | not recommended here |
| `openai/gpt-5.5` | 5 | 30 | 0.50 | — | 1.05M | alternative |

## Cost model for one benchmark run

This is an assumption-based estimate, to be replaced by measured values in [13-benchmark-results](13-benchmark-results.md). A typical task runs 6–10 model turns. The conversation prefix grows to roughly 20–40k tokens, so the input across all turns is about 150k tokens per task. Output is about 3–5k tokens.

| Model | Per task, no cache | 20 tasks, no cache | 20 tasks, ~70% cache hits |
| --- | --- | --- | --- |
| Sonnet 5.5 | ≈ $0.35 | ≈ $7 | ≈ $3 |
| Haiku 5.5 | ≈ $0.02 | ≈ $0.40 | ≈ $0.20 |
| Opus 5.5 | ≈ $0.70 | ≈ $14 | ≈ $6 |

Other services (prices **not verified** here; check the providers' current pricing pages): search is a handful of queries per task; transcription covers two short memos; Gemini video analysis covers two short clips. These are expected to be small next to the model cost.

The default `MAX_COST_USD_PER_RUN=10` therefore lets one full Sonnet run finish, and stops a runaway one.

## Capabilities that fail clearly

| Requirement | If missing |
| --- | --- |
| Tool calling | `ModelError::NoToolSupport` (catalog or operator says no) or `ToolSupportUnknown` (nobody says) at connect time |
| Image input | Unsupported **or unknown**: images are withheld everywhere. The task prompt says so, `read_attachment` and `fetch_url` return a structured note with the file's metadata instead of the image, and the governor refuses any request that would still carry one |
| Request size | A request whose estimated input exceeds the model's input capacity, or whose input plus requested output exceeds its context window, is not sent; the stop is traced |
| Output capacity | `AGENT_MAX_OUTPUT_TOKENS` above the known capacity is refused at connect time |
| Search key | `web_search` is not registered; the prompt lists only the available tools |
| Transcription key | `read_attachment` on audio returns "audio transcription is not configured" |
| Gemini key | `youtube_video` returns metadata and a note |
| Sampling parameters | Claude 5.x and GPT-5.5 report `temperature: false`; none is sent unless `AGENT_TEMPERATURE` is set |

## Claude Code is not the runtime

This project was developed with Claude Code (Opus 5.5), but the application never uses Claude Code's credentials or session. It calls providers only with keys you configure.
