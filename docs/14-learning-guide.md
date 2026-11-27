# 14 — Learning guide: building agents with Rust and Rig

A hands-on path through this repository, one chapter per concept. Every chapter can be done **offline** except where marked 💳 (it needs an API key and costs money; the cost is stated).

Prerequisites: Rust basics (ownership, `Result`, traits), and `cargo test` passing on your machine.

---

## 1. A minimal Rig completion request

**Objectives:** call a model without an agent loop; understand `DynModel` and the catalog.

**Read:** `examples/01_completion.rs`; [03-rig-deep-dive §2](03-rig-deep-dive.md#2-models-wires-transports-and-dynmodel).

**Concepts:** a `CompletionRequest` is one round trip. `Catalog::builtin().connect("vendor/model")` returns a `DynModel<Completion>`: a provider wire bound to the HTTP transport, with its type erased so that any provider fits the same variable. `.call(request).await` returns text plus `Usage`.

**Run:**
```bash
cargo run --example 01_completion                                          # mock model
ANTHROPIC_API_KEY=… cargo run --example 01_completion -- anthropic/claude-haiku-5-5   # 💳 < $0.001
```

**Expect:** the mock prints a fixed sentence and empty usage. A real model prints real text and token counts.

**Common mistakes:** following pre-0.37 tutorials (`rig::providers::openai::Client::new(..).agent(..)`). Writing `use rig_core::…` while depending on the facade (it re-exports everything as `rig::…`).

**Exercise:** print `Catalog::builtin().resolve("anthropic/claude-haiku-5-5")?.spec.pricing`.

**Check yourself:** Why is `DynModel` useful in an application, and what does it cost compared with `Model<W, T>`?

## 2. A minimal Rig agent

**Objectives:** `AgentBuilder`, preamble, `prompt().max_turns()`, `PromptResponse`.

**Read:** `examples/02_agent_with_tool.rs`; `src/agent/mod.rs::build_agent`.

**Concepts:** an agent is a model, a preamble and tools. `prompt()` returns an `AgentRunner`, a builder you can `.await` (`IntoFuture`). The preamble becomes a `System` message at the head of the history.

**Run:** `cargo run --example 02_agent_with_tool`

**Expect:**
```text
answer: The sum is 42.
FINAL ANSWER: 42
model requests: 2
request 0: 2 messages, 1 tools offered
request 1: 4 messages, 1 tools offered
```
Request 1 has two more messages: the assistant's tool call and the user-role tool result.

**Mistake:** forgetting `max_turns`. In 0.47 the default is **one** turn (`RunSpec`: `max_turns.unwrap_or(1)`), so any run that calls a tool ends with `PromptError::MaxTurns` before the model can use the result.

**Exercise:** script a third turn that calls `add` again, and watch the history grow to 6 messages.

**Check yourself:** Why do tool *results* travel as user-role messages?

## 3. Your first typed tool

**Objectives:** the `Tool` trait, the schema derived from types, error visibility.

**Read:** `src/tools/calculator.rs`; `src/tools/mod.rs` (`schema`, `ToolError::into_execution_error`).

**Concepts:** `Args: Deserialize + JsonSchema` is both the contract the model sees and the decoder. `map_error` decides what the model learns about a failure. By default it sees only the *kind*; explicit constructors expose the message.

**Run:** `cargo test calculator`

**Mistake:** a hand-written JSON schema that drifts from the Rust struct; the model then sends fields serde rejects.

**Exercise:** add a `percent_change` operation with a test. Then delete `map_error` and observe in an agent test that the model loses the useful message.

**Check yourself:** `7 / 2` returns `3.5`, but `8 / 2` returns `4` (an exact integer). Why is that better for GAIA than truncating integer division (what the earlier evaluator did), and better than always returning a float?

## 4. Connecting several tools

**Objectives:** per-task tool construction; shared vs per-task state.

**Read:** `src/tools/mod.rs` (`Services`, `TaskContext`, `Toolkit::register`).

**Concepts:** `Services` (HTTP client, search, sandbox) is cloned cheaply into every task. `TaskContext` (attachment, page cache) is an `Arc` per task. Registering tools conditionally (search only with a key) also keeps the prompt honest about what is available.

**Exercise:** add a `unit_convert` tool and register it. Make sure the tool list in `prompts::task_prompt` stays correct.

**Check yourself:** What would break if the `PageCache` were global?

## 5. Observing the tool-calling loop

**Objectives:** `AgentHook`; event order; skip vs stop.

**Read:** `examples/03_observing_hooks.rs`; `src/agent/governor.rs`.

**Run:** `cargo run --example 03_observing_hooks`

**Expect:**
```text
turn 1 ← model replied (None output tokens)
turn 1 → clock {}
turn 1 ← tool success: 12:00
turn 2 ← model replied (None output tokens)
turn 2 → clock {}  (duplicate: skipped)
turn 2 ← tool skipped: duplicate call; reuse the earlier result
turn 3 ← model replied (None output tokens)
final: It is noon.
```

**Concepts:** the model's outcome is reported *before* that turn's tools are dispatched. `DispatchAction::skip(reason)` answers the model with `reason`; `stop` ends the run with `PromptError::Cancelled`.

**Exercise:** make the observer stop the run after 2 tool calls, and handle `PromptError::Cancelled { chat_history, .. }`.

## 6. Integrating the GAIA API

**Read:** `src/gaia.rs`; [07-gaia-api](07-gaia-api.md).

**Run:** `cargo run -- questions` (free; live API)

**Concepts:** typed `serde` structs mirror the OpenAPI schema (`#[serde(rename = "Level")]`). Reads retry; submission never retries automatically. Classify each submission outcome by what it proves (not sent, rejected, uncertain, succeeded), and acquire the right to submit atomically: see `src/eval/submission.rs` and [18 § 4–5](18-lessons-from-independent-review.md).

**Mistakes:** treating a submission timeout or a 500 as "not recorded" and retrying, which can create duplicates; checking "already submitted?" and then writing, which two processes can both pass.

**Exercise:** write a wiremock test for `random_question`.

## 7. Processing attachments

**Read:** `src/attachments.rs`; `src/tools/attachment.rs`.

**Concepts:** identify files by content (`infer`), not by name. Parse in memory. Wrap panicky parsers in `catch_unwind`. Bound archives by member count *and* by decompressed bytes (`take`).

**Run:** `cargo test attachments`

**Exercise:** add ODT support (it is zipped XML, like DOCX).

**Check yourself:** Why is `safe_file_name("..")` equal to `"attachment"`?

## 8. Multimodal capabilities

**Read:** `src/agent/mod.rs::prompt_message` (an image in the user message); `src/tools/web.rs::image_output` (an image as a tool result); `src/services.rs::VideoAnalyzer` (Gemini video); `Transcriber`.

**Concepts:** images can enter the conversation two ways: in the prompt, or as a multimodal tool result. Video is delegated to a *second model*, so its output is evidence, not truth.

💳 **Exercise:** with an Anthropic key, solve the chess-image question with `cargo run -- solve --task-id cca530fc-…` (≈ $0.05–0.20). Then inspect whether the model used `chess_analysis` and whether its FEN matched the image.

## 9. Enforcing execution boundaries

**Read:** `src/net.rs`; `src/sandbox.rs`; [10-security](10-security-and-threat-model.md).

**Concepts:** put limits where the model cannot negotiate them: the DNS resolver, the redirect policy, the integrity policy, the byte counter, wasmtime fuel, memory and per-store deadlines, the governor. Then check that each limit has the right **scope** (attempt, task, run) and survives retries, concurrency and cancellation ([18](18-lessons-from-independent-review.md)).

**Run:** `cargo test net`, then `scripts/fetch-python-wasm.sh && cargo test sandbox`

**Exercise:** add a test proving that `http://[::ffff:169.254.169.254]/` is refused.

**Check yourself:** Why does filtering inside the resolver defeat DNS rebinding, when checking the IP before `get()` would not?

## 10. Testing with mocked model responses

**Read:** `tests/agent.rs`.

**Concepts:** a `MockCompletionModel` script *is* the model's behaviour. Assert on what you *sent* (`model.requests()`): tools, history, preamble.

**Run:** `cargo test --test agent`

**Exercise:** script a model that calls an unknown tool `"browser"` and assert the run still answers.

## 11. Building an evaluation runner

**Read:** `src/eval/runner.rs`, `store.rs`.

**Concepts:** `buffer_unordered(n)` for bounded concurrency; two cancellation tokens (stop vs abort) and why `select!` on a task future loses its state; atomic and durable writes (unique temporary, `fsync`, rename, directory `fsync`); append-only attempts; an experiment fingerprint compared on resume; cost reservations for concurrent tasks. Run `cargo test --test evaluation` and `cargo test --test budget`.

**Run:** `cargo test --test evaluation`

**Exercise:** add a `--retry-no-answer` flag to resume. It must record new attempts, not overwrite old ones, and it must keep the experiment identity check.

## 12. Adding observability

**Read:** `TraceEvent` in `governor.rs`; `cli.rs::print_trace`; `templates/task.html`; `main.rs` (tracing, `LOG_FORMAT=json`).

**Concepts:** one trace format feeds the CLI, the web inspector and the JSON export. Redact secrets before storing. Record the visible text, not hidden reasoning.

**Exercise:** add per-tool latency to `ToolResult` events.

## 13. Deploying to Hugging Face

**Read:** `Dockerfile`; [12-deployment](12-deployment.md).

**Run:**
```bash
docker build -t gaia-agent .
docker run --rm -p 7860:7860 gaia-agent      # open http://localhost:7860
```

**Mistakes made in this project:** `ADD <url>` creates root-only files, and `COPY --chmod` also changes the directories it creates (both are in the [journal](15-development-journal.md)). A dash `HEALTHCHECK` using `/dev/tcp` fails silently.

## 14. Investigating agent failures

💳 **Workflow:** `evaluate --limit 3`, then `results --run-id R`, then `results --run-id R --task-id T` (or the web inspector). Classify each failure:

| Symptom in the trace | Likely cause | General fix |
| --- | --- | --- |
| Correct page fetched, wrong number in the answer | Mental arithmetic | Stronger calculator nudge in the preamble |
| Wrong Wikipedia revision | `as_of` not used | Better tool description |
| `ToolSkipped … already made` repeatedly | Looping | Lower turn budget; better error messages |
| `AnsweredAfterLimit` | Budget too small, or research spiralling | Inspect tokens per turn; page sizes |
| Answer has units or extra words | Format | Check the normaliser; preamble rules |

**Rule:** fix the *capability* (tools, descriptions, prompts, limits), never a specific question.

## 15. Improving benchmark performance

Ideas, in order of expected value per dollar:

1. Configure every service (search, transcription, video).
2. Try `AGENT_REASONING_EFFORT=medium`.
3. Add a verification pass: a second, tool-free call that checks the answer against the question's constraints.
4. Model routing: Haiku for easy turns, Sonnet or Opus for synthesis, via `on_model_select`.
5. Record runs with `rig-cassette` to replay prompts after changes.

Measure completion rate, tool failure rate and cost locally. **Submit only when you would be happy with the score as final.**

## 16. Learning from an independent review

**Read:** [18-lessons-from-independent-review](18-lessons-from-independent-review.md), then [17](17-independent-review-and-remediation.md) and the guarantee register in [09](09-deterministic-vs-probabilistic.md#guarantee-register).

**Concepts:**
- Budgets need scopes and lifetimes.
- Deadlines compose by `min`; timeouts compose by addition.
- Cancellation does not stop remote work.
- Check-then-act is not atomic.
- Exactly-once needs the remote side's help.
- Identity must be compared, not just recorded.
- An unverified security claim is not yet a claim.

**Run:** `scripts/check.sh`, the full offline gate with the sandbox required.

**Exercise:** pick one guarantee from the register (G1–G23). Write a test that would fail if its *enforcer* were removed. Then remove the enforcer temporarily and watch the test fail.

**Check yourself:** why did the race in P1-04 never reproduce, and why is that not evidence that it was harmless?

## 17. Learning from a second review

**Read:** lessons A–H at the end of [18](18-lessons-from-independent-review.md#second-review-lessons), then [19](19-second-independent-review.md).

**Concepts:**
- A budget is enforced where the decision to spend is made, not where spend is reported (`TaskLedger`).
- Write intent before effect; recovery must never under-state what an effect might have cost (attempt starts, reconciliation).
- One authority per fact; everything else is derived (attempt history, effective result).
- Read *after* locking; anything read before is a hint.
- "Not now" is not "never": wait on the event that frees capacity.
- An error reading a record that authorises an action must lead to "deny".
- Identify builds by content; record identity on every unit of work.
- Licences are a property of the distributed artefact.

**Run:**

```bash
cargo test --test recovery a_killed_process -- --nocapture   # a real SIGKILL and what the disk keeps
cargo test --test ledger                                     # combined admission
cargo run -- smoke --capability calculator --capability chess --capability python
```

**Exercise:** in `TaskLedger::acquire`, remove `state.answer_reserve_usd` from the comparison and run `cargo test --test ledger`. Which test fails, and what would have happened in a real task?

**Check yourself:** the crash test kills its child with `SIGKILL` instead of cancelling a future. What could an `async` cancellation have hidden?

## 18. Reaching a model through a gateway

**Goal:** understand the difference between a model, a protocol, a gateway and a deployed model id, and how Rig lets you choose each one.

1. Read [20 §A](20-inference-gateways-and-api-protocols.md#a-inference-gateway-architecture) and draw the four boxes for your own setup.
2. Read `src/inference.rs`: protocols are an enum, the base URL is normalized once (`ApiRoot`), and endpoint mode never reads vendor keys.
3. Read `src/agent/model.rs::connect_endpoint` beside `rig-core`'s `ProviderConfig::completion_model`, and see why `ConnectOptions` alone was not enough ([03 §13](03-rig-deep-dive.md#13-custom-endpoints-providerconfig-instead-of-the-catalog)).
4. Run `cargo test --test gateway -- --nocapture` and compare the three protocols' requests with [20 §C](20-inference-gateways-and-api-protocols.md#c-the-three-api-protocols): the same tool exchange in three shapes.
5. Set `AGENT_PROTOCOL=openai-chat` with a fake key and run `doctor`. Every line says where a fact came from, and nothing is contacted.
6. With authorisation, run `smoke --strict` once per protocol and compare tokens and latency.

**Lesson:** identity and transport are different axes. Keep them in different variables, record both in the experiment, and verify each optional feature where it will actually be used.
