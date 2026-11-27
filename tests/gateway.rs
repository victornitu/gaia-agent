//! Custom inference endpoints: the three standard protocols, end to end,
//! against local mock servers with synthetic credentials.
//!
//! Every test goes through the production path: `Config::from` parses the
//! environment, `ModelHandle::connect` builds Rig's real OpenAI or
//! Anthropic client, and the agent, governor and task ledger run unchanged.
//! The mock servers check what is actually sent: path, headers, the exact
//! remote model id, tool definitions, tool results, and usage accounting.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{private_http, question, services};
use gaia_agent::agent::model::{MetadataSource, ModelError, PricingSource};
use gaia_agent::agent::{GaiaAgent, ModelHandle, TaskStatus};
use gaia_agent::config::{Config, Limits, UnknownCostPolicy};
use gaia_agent::eval::experiment::{Compatibility, Experiment};
use gaia_agent::integrity::IntegrityPolicy;
use gaia_agent::redact::Redactor;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const GATEWAY_KEY: &str = "gw-synthetic-credential-7f3a9c2e";
const VENDOR_KEY: &str = "sk-ant-synthetic-vendor-key-000000000000";
/// Dots, a slash, a colon and hyphens: sent exactly as written.
const REMOTE_ID: &str = "synthetic-gw/claude.sonnet-x:v1";

/// Replies in order, then the last one forever.
struct Replies {
    bodies: Vec<Value>,
    next: AtomicUsize,
}

impl Replies {
    fn new(bodies: Vec<Value>) -> Self {
        Self {
            bodies,
            next: AtomicUsize::new(0),
        }
    }
}

impl Respond for Replies {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let index = self.next.fetch_add(1, Ordering::SeqCst);
        let body = self.bodies[index.min(self.bodies.len() - 1)].clone();
        ResponseTemplate::new(200).set_body_json(body)
    }
}

fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// A gateway configuration: Claude Sonnet's canonical identity, reached
/// through `protocol` at `base_url`, with operator prices ($3/$15 per
/// million, cache read $0.30, cache write $3.75).
fn gateway_env(protocol: &str, base_url: &str, extra: &[(&str, &str)]) -> HashMap<String, String> {
    let mut vars = env(&[
        ("AGENT_MODEL", "anthropic/claude-sonnet-5-5"),
        ("AGENT_PROTOCOL", protocol),
        ("AGENT_BASE_URL", base_url),
        ("AGENT_REMOTE_MODEL_ID", REMOTE_ID),
        ("AGENT_API_KEY", GATEWAY_KEY),
        ("AGENT_MAX_OUTPUT_TOKENS", "1024"),
        ("AGENT_MODEL_INPUT_USD_PER_MTOK", "3"),
        ("AGENT_MODEL_OUTPUT_USD_PER_MTOK", "15"),
        ("AGENT_MODEL_CACHE_READ_USD_PER_MTOK", "0.3"),
        ("AGENT_MODEL_CACHE_WRITE_USD_PER_MTOK", "3.75"),
        ("PYTHON_SANDBOX", "off"),
        // Present in the operator's shell, and must never be used here.
        ("ANTHROPIC_API_KEY", VENDOR_KEY),
    ]);
    for (key, value) in extra {
        vars.insert((*key).to_owned(), (*value).to_owned());
    }
    vars
}

fn limits() -> Limits {
    Limits {
        max_turns: 6,
        max_tool_calls: 5,
        max_tokens_per_task: 1_000_000,
        task_timeout: Duration::from_secs(30),
        task_retries: 0,
        unknown_cost: UnknownCostPolicy::Refuse,
        max_cost_usd_per_task: Some(1.0),
        ..Limits::default()
    }
}

fn agent_for(config: &Config, limits: Limits) -> GaiaAgent {
    let handle = ModelHandle::connect(&config.model).expect("connects");
    GaiaAgent::new(
        handle,
        config.model.clone(),
        services(private_http(IntegrityPolicy::default()), None, limits),
        Redactor::from_config(config),
    )
}

fn calculator_question() -> gaia_agent::gaia::Question {
    question("gw-1", "Use the calculator to compute 17 * 23.")
}

const CALC_ARGS: &str = r#"{"operation":"evaluate","expression":"17 * 23"}"#;

fn chat_tool_call() -> Value {
    json!({
        "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": REMOTE_ID,
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": null,
            "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": "calculator", "arguments": CALC_ARGS}}]}}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 50, "total_tokens": 1050}
    })
}

fn chat_text(text: &str) -> Value {
    json!({
        "id": "chatcmpl-2", "object": "chat.completion", "created": 2, "model": REMOTE_ID,
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": text}}],
        "usage": {"prompt_tokens": 1200, "completion_tokens": 20, "total_tokens": 1220}
    })
}

fn responses_tool_call() -> Value {
    json!({
        "id": "resp_1", "object": "response", "created_at": 1, "status": "completed",
        "model": REMOTE_ID,
        "output": [{"type": "function_call", "id": "fc_1", "call_id": "call_1",
            "name": "calculator", "arguments": CALC_ARGS, "status": "completed"}],
        "usage": {"input_tokens": 1000, "output_tokens": 50, "total_tokens": 1050,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 30}}
    })
}

fn responses_text(text: &str) -> Value {
    json!({
        "id": "resp_2", "object": "response", "created_at": 2, "status": "completed",
        "model": REMOTE_ID,
        "output": [{"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]}],
        "usage": {"input_tokens": 1200, "output_tokens": 20, "total_tokens": 1220,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0}}
    })
}

fn messages_tool_call() -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": REMOTE_ID,
        "content": [{"type": "tool_use", "id": "toolu_1", "name": "calculator",
            "input": {"operation": "evaluate", "expression": "17 * 23"}}],
        "stop_reason": "tool_use", "stop_sequence": null,
        "usage": {"input_tokens": 1000, "output_tokens": 50}
    })
}

fn messages_text(text: &str) -> Value {
    json!({
        "id": "msg_2", "type": "message", "role": "assistant", "model": REMOTE_ID,
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn", "stop_sequence": null,
        "usage": {"input_tokens": 1200, "output_tokens": 20}
    })
}

async fn gateway(route: &str, replies: Vec<Value>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(Replies::new(replies))
        .mount(&server)
        .await;
    server
}

async fn bodies(server: &MockServer) -> Vec<(Request, Value)> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|request| {
            let body = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            (request, body)
        })
        .collect()
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// Cost of the two scripted turns at the operator prices ($3 in, $15 out).
fn two_turn_cost() -> f64 {
    (2_200.0 * 3.0 + 70.0 * 15.0) / 1_000_000.0
}

/// The assertions every protocol shares: the agent called the typed tool,
/// sent its result back, answered, and accounted the reported usage.
fn assert_round_trip(result: &gaia_agent::agent::TaskResult) {
    assert_eq!(result.status, TaskStatus::Answered, "{:?}", result.error);
    assert_eq!(result.answer.as_deref(), Some("391"));
    assert_eq!(result.tool_calls, 1);
    assert_eq!(result.model_calls, 2);
    assert_eq!(result.input_tokens, 2_200);
    assert_eq!(result.output_tokens, 70);
    assert!(result.accounting.complete, "usage was reported");
    let cost = result.estimated_cost_usd.expect("priced");
    assert!((cost - two_turn_cost()).abs() < 1e-9, "{cost}");
}

#[tokio::test]
async fn openai_chat_completions_round_trip() {
    let server = gateway(
        "/v1/chat/completions",
        vec![chat_tool_call(), chat_text("FINAL ANSWER: 391")],
    )
    .await;
    // A pasted `/v1/` suffix is accepted and not doubled.
    let base = format!("{}/v1/", server.uri());
    let config = Config::from(&gateway_env("openai-chat", &base, &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&calculator_question(), None)
        .await;
    assert_round_trip(&result);

    let requests = bodies(&server).await;
    assert_eq!(requests.len(), 2);
    for (request, body) in &requests {
        assert_eq!(request.url.path(), "/v1/chat/completions");
        assert_eq!(
            header(request, "authorization"),
            Some(format!("Bearer {GATEWAY_KEY}").as_str())
        );
        assert_eq!(header(request, "x-api-key"), None);
        assert_eq!(body["model"], REMOTE_ID, "the remote id is sent verbatim");
        assert_eq!(body["max_tokens"], 1024);
        let tools = body["tools"].as_array().expect("tool definitions");
        assert!(
            tools
                .iter()
                .any(|tool| tool["function"]["name"] == "calculator")
        );
        assert_eq!(body["messages"][0]["role"], "system");
        // Prompt caching is off by default on a custom endpoint.
        assert!(body.get("prompt_cache_retention").is_none(), "{body}");
    }
    let second = &requests[1].1["messages"];
    let tool_result = second
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the tool result goes back as a `tool` message");
    assert_eq!(tool_result["tool_call_id"], "call_1");
    assert!(tool_result["content"].to_string().contains("391"));
    assert!(
        second.to_string().contains("\"tool_calls\""),
        "the assistant's call is replayed before its result"
    );
}

#[tokio::test]
async fn openai_responses_round_trip() {
    let server = gateway(
        "/v1/responses",
        vec![responses_tool_call(), responses_text("FINAL ANSWER: 391")],
    )
    .await;
    let config =
        Config::from(&gateway_env("openai-responses", &server.uri(), &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&calculator_question(), None)
        .await;
    // Reasoning tokens are part of output_tokens: not counted twice.
    assert_round_trip(&result);

    let requests = bodies(&server).await;
    assert_eq!(requests.len(), 2);
    for (request, body) in &requests {
        assert_eq!(request.url.path(), "/v1/responses");
        assert_eq!(
            header(request, "authorization"),
            Some(format!("Bearer {GATEWAY_KEY}").as_str())
        );
        assert_eq!(body["model"], REMOTE_ID);
        let tools = body["tools"].as_array().expect("tool definitions");
        assert!(tools.iter().any(|tool| tool["name"] == "calculator"));
        // Rig keeps the conversation locally and re-sends it: no server
        // state is relied upon.
        assert!(body.get("previous_response_id").is_none(), "{body}");
    }
    let input = requests[1].1["input"].as_array().expect("input items");
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "function_call" && item["call_id"] == "call_1")
    );
    let output = input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("the tool result goes back as function_call_output");
    assert_eq!(output["call_id"], "call_1");
    assert!(output["output"].to_string().contains("391"));
}

#[tokio::test]
async fn anthropic_messages_round_trip() {
    let server = gateway(
        "/v1/messages",
        vec![messages_tool_call(), messages_text("FINAL ANSWER: 391")],
    )
    .await;
    let base = format!("{}/v1", server.uri());
    let config = Config::from(&gateway_env("anthropic-messages", &base, &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&calculator_question(), None)
        .await;
    assert_round_trip(&result);

    let requests = bodies(&server).await;
    assert_eq!(requests.len(), 2);
    for (request, body) in &requests {
        assert_eq!(request.url.path(), "/v1/messages");
        assert_eq!(header(request, "x-api-key"), Some(GATEWAY_KEY));
        assert_eq!(header(request, "authorization"), None);
        assert!(header(request, "anthropic-version").is_some());
        assert_eq!(body["model"], REMOTE_ID);
        assert_eq!(body["max_tokens"], 1024);
        assert!(body["system"].to_string().contains("FINAL ANSWER"));
        let tools = body["tools"].as_array().expect("tool definitions");
        let calculator = tools
            .iter()
            .find(|tool| tool["name"] == "calculator")
            .expect("calculator");
        assert!(calculator.get("input_schema").is_some());
        assert!(
            calculator.get("eager_input_streaming").is_none(),
            "no optional streaming field is sent to a gateway"
        );
        // No OpenAI parameter leaks into a Messages request.
        assert!(body.get("messages").is_some() && body.get("input").is_none());
    }
    let messages = requests[1].1["messages"].to_string();
    assert!(messages.contains("\"tool_use\"") && messages.contains("toolu_1"));
    assert!(messages.contains("\"tool_result\""));
    assert!(messages.contains("\"tool_use_id\":\"toolu_1\""));
}

#[tokio::test]
async fn a_deployment_prefix_is_kept_for_every_protocol() {
    for (protocol, route, replies) in [
        (
            "openai-chat",
            "/inference/v1/chat/completions",
            vec![chat_text("FINAL ANSWER: ok")],
        ),
        (
            "openai-responses",
            "/inference/v1/responses",
            vec![responses_text("FINAL ANSWER: ok")],
        ),
        (
            "anthropic-messages",
            "/inference/v1/messages",
            vec![messages_text("FINAL ANSWER: ok")],
        ),
    ] {
        let server = gateway(route, replies).await;
        let base = format!("{}/inference", server.uri());
        let config = Config::from(&gateway_env(protocol, &base, &[])).expect("config");
        let result = agent_for(&config, limits())
            .solve(&question("p", "Say ok."), None)
            .await;
        assert_eq!(
            result.answer.as_deref(),
            Some("ok"),
            "{protocol}: {:?}",
            result.error
        );
        let requests = bodies(&server).await;
        assert_eq!(requests.len(), 1, "{protocol}");
        assert_eq!(requests[0].0.url.path(), route);
    }
}

#[tokio::test]
async fn auth_schemes_are_explicit() {
    // Bearer on the Messages protocol, for gateways that refuse x-api-key.
    let server = gateway("/v1/messages", vec![messages_text("FINAL ANSWER: ok")]).await;
    let config = Config::from(&gateway_env(
        "anthropic-messages",
        &server.uri(),
        &[("AGENT_AUTH", "bearer")],
    ))
    .expect("config");
    agent_for(&config, limits())
        .solve(&question("a", "Say ok."), None)
        .await;
    let requests = bodies(&server).await;
    assert_eq!(
        header(&requests[0].0, "authorization"),
        Some(format!("Bearer {GATEWAY_KEY}").as_str())
    );
    assert_eq!(header(&requests[0].0, "x-api-key"), None);

    // No credential at all, explicitly, for each protocol.
    for (protocol, route, reply) in [
        (
            "openai-chat",
            "/v1/chat/completions",
            chat_text("FINAL ANSWER: ok"),
        ),
        (
            "anthropic-messages",
            "/v1/messages",
            messages_text("FINAL ANSWER: ok"),
        ),
    ] {
        let server = gateway(route, vec![reply]).await;
        let mut vars = gateway_env(protocol, &server.uri(), &[("AGENT_AUTH", "none")]);
        vars.remove("AGENT_API_KEY");
        let config = Config::from(&vars).expect("config");
        let result = agent_for(&config, limits())
            .solve(&question("n", "Say ok."), None)
            .await;
        assert_eq!(result.answer.as_deref(), Some("ok"), "{protocol}");
        let requests = bodies(&server).await;
        assert_eq!(header(&requests[0].0, "authorization"), None, "{protocol}");
        assert_eq!(header(&requests[0].0, "x-api-key"), None, "{protocol}");
    }
}

// ------------------------------------------------- GW-P1-01: redirects

const PROMPT_MARKER: &str = "PROMPT-CONFIDENTIAL-MARKER-4471";
const RESULT_MARKER: &str = "TOOL-RESULT-CONFIDENTIAL-MARKER-9038";

/// A configured gateway that answers the first request normally (a
/// `read_attachment` call, or text) and redirects request number
/// `redirect_at` (1-based) to `location` with `status`.
struct Redirecting {
    first: Value,
    redirect_at: usize,
    status: u16,
    location: String,
    seen: AtomicUsize,
}

impl Respond for Redirecting {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        if n >= self.redirect_at {
            ResponseTemplate::new(self.status).insert_header("location", self.location.as_str())
        } else {
            ResponseTemplate::new(200).set_body_json(self.first.clone())
        }
    }
}

fn read_attachment_call(protocol: &str) -> Value {
    match protocol {
        "openai-chat" => {
            let mut reply = chat_tool_call();
            reply["choices"][0]["message"]["tool_calls"][0]["function"] =
                json!({"name": "read_attachment", "arguments": "{}"});
            reply
        }
        "openai-responses" => {
            let mut reply = responses_tool_call();
            reply["output"][0]["name"] = json!("read_attachment");
            reply["output"][0]["arguments"] = json!("{}");
            reply
        }
        _ => {
            let mut reply = messages_tool_call();
            reply["content"][0]["name"] = json!("read_attachment");
            reply["content"][0]["input"] = json!({});
            reply
        }
    }
}

fn route_of(protocol: &str) -> &'static str {
    match protocol {
        "openai-chat" => "/v1/chat/completions",
        "openai-responses" => "/v1/responses",
        _ => "/v1/messages",
    }
}

fn confidential_attachment() -> gaia_agent::gaia::Attachment {
    gaia_agent::gaia::Attachment {
        file_name: "notes.txt".to_owned(),
        content_type: Some("text/plain".to_owned()),
        bytes: bytes::Bytes::from(format!("Internal notes: {RESULT_MARKER}\n")),
    }
}

/// Run one task against a gateway that redirects request `redirect_at`, and
/// return (requests the gateway received, requests the other origin
/// received, the task result). The other origin would answer anything.
async fn redirected(
    protocol: &str,
    auth: &str,
    status: u16,
    redirect_at: usize,
    retries: u32,
) -> (usize, Vec<(Request, Value)>, gaia_agent::agent::TaskResult) {
    let route = route_of(protocol);
    let elsewhere = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_text("FINAL ANSWER: ok")))
        .mount(&elsewhere)
        .await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(Redirecting {
            first: read_attachment_call(protocol),
            redirect_at,
            status,
            location: format!("{}{route}", elsewhere.uri()),
            seen: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;
    let mut vars = gateway_env(protocol, &server.uri(), &[("AGENT_AUTH", auth)]);
    if auth == "none" {
        vars.remove("AGENT_API_KEY");
    }
    let config = Config::from(&vars).expect("config");
    let mut task = question("r", &format!("Read the notes. {PROMPT_MARKER}"));
    task.file_name = "notes.txt".to_owned();
    let result = agent_for(
        &config,
        Limits {
            task_retries: retries,
            ..limits()
        },
    )
    .solve(&task, Some(confidential_attachment()))
    .await;
    (
        bodies(&server).await.len(),
        bodies(&elsewhere).await,
        result,
    )
}

/// Review finding GW-P1-01, reproduced on the previous commit: a 307 from
/// the configured gateway re-sent the whole request body (prompt, tool
/// results) to another origin, with only the credential headers removed.
/// Now no redirect is followed: the other origin receives nothing at all.
#[tokio::test]
async fn redirects_never_carry_requests_to_another_destination() {
    for (protocol, auth) in [
        ("openai-chat", "bearer"),
        ("openai-responses", "bearer"),
        ("anthropic-messages", "x-api-key"),
        ("anthropic-messages", "bearer"),
        ("openai-chat", "none"),
    ] {
        // The second request carries the tool result; redirect that one.
        let (sent, leaked, result) = redirected(protocol, auth, 307, 2, 0).await;
        assert!(
            leaked.is_empty(),
            "{protocol}/{auth}: {} request(s) left the endpoint",
            leaked.len()
        );
        assert_eq!(
            sent, 2,
            "{protocol}/{auth}: the gateway saw both requests, nothing more"
        );
        assert_eq!(result.status, TaskStatus::Failed, "{protocol}/{auth}");
        let error = result.error.clone().unwrap_or_default();
        assert!(error.contains("307"), "{protocol}/{auth}: {error}");
        let stored = serde_json::to_string(&result).expect("serializes");
        assert!(!stored.contains(GATEWAY_KEY));
        assert!(
            result.trace.iter().any(|event| matches!(event,
                gaia_agent::agent::governor::TraceEvent::ToolResult { output, .. } if output.contains(RESULT_MARKER))),
            "{protocol}/{auth}: the tool result was produced locally"
        );
    }
}

#[tokio::test]
async fn no_redirect_status_is_followed() {
    for status in [301, 302, 303, 307, 308] {
        let (sent, leaked, result) = redirected("openai-chat", "bearer", status, 1, 0).await;
        assert!(leaked.is_empty(), "{status}: followed");
        assert_eq!(sent, 1, "{status}");
        assert_eq!(result.status, TaskStatus::Failed, "{status}");
    }
}

#[tokio::test]
async fn redirect_failures_are_not_retried() {
    // A redirect is a permanent failure, not a transient one: even with a
    // retry allowed, the configured endpoint sees one request and the
    // other origin none.
    let (sent, leaked, result) = redirected("anthropic-messages", "x-api-key", 308, 1, 1).await;
    assert!(leaked.is_empty());
    assert_eq!(sent, 1);
    assert_eq!(result.attempts, 1, "no retry");
}

#[tokio::test]
async fn same_origin_redirects_are_not_followed_either() {
    // The policy is "no redirects": a gateway must be configured with its
    // real API root. A same-origin hop to another path is refused too.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("location", "/moved/v1/chat/completions"),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/moved/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_text("FINAL ANSWER: ok")))
        .mount(&server)
        .await;
    let config = Config::from(&gateway_env("openai-chat", &server.uri(), &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&question("s", "Say ok."), None)
        .await;
    assert_eq!(result.status, TaskStatus::Failed);
    let paths: Vec<String> = bodies(&server)
        .await
        .iter()
        .map(|(request, _)| request.url.path().to_owned())
        .collect();
    assert_eq!(paths, ["/v1/chat/completions"]);
}

#[tokio::test]
async fn provider_errors_are_redacted_charged_and_never_rerouted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": format!("invalid key {GATEWAY_KEY}"), "type": "auth_error"}
        })))
        .mount(&server)
        .await;
    let config = Config::from(&gateway_env("openai-chat", &server.uri(), &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&question("e", "Say ok."), None)
        .await;
    assert_eq!(result.status, TaskStatus::Failed);
    let error = result.error.clone().unwrap_or_default();
    assert!(
        error.contains("401") || error.contains("invalid key"),
        "{error}"
    );
    let stored = serde_json::to_string(&result).expect("serializes");
    assert!(!stored.contains(GATEWAY_KEY), "credential leaked: {stored}");
    assert!(!stored.contains(VENDOR_KEY));
    // An unanswered request may still have been billed: its reservation is
    // charged, never silently dropped.
    assert!(result.accounting.charged_usd() > 0.0);
    assert_eq!(
        bodies(&server).await.len(),
        1,
        "no retry with other settings"
    );

    // An unreachable gateway fails clearly; nothing else is contacted.
    // Port 9 (discard): privileged, so never handed out by `bind(0)`. An
    // earlier version freed an ephemeral port here, which a concurrently
    // starting mock server could receive, so this request landed in
    // another test's server.
    let config =
        Config::from(&gateway_env("openai-chat", "http://127.0.0.1:9", &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&question("d", "Say ok."), None)
        .await;
    assert_eq!(result.status, TaskStatus::Failed);
}

#[tokio::test]
async fn missing_partial_and_cache_usage_are_accounted() {
    // No usage at all: the request is charged at its reservation and the
    // estimate is marked incomplete.
    let mut no_usage = chat_text("FINAL ANSWER: ok");
    no_usage.as_object_mut().expect("object").remove("usage");
    let server = gateway("/v1/chat/completions", vec![no_usage]).await;
    let config = Config::from(&gateway_env("openai-chat", &server.uri(), &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&question("u", "Say ok."), None)
        .await;
    assert_eq!(result.answer.as_deref(), Some("ok"));
    assert!(!result.accounting.complete);
    assert_eq!(result.accounting.requests_without_usage, 1);
    assert!(result.accounting.charged_usd() > 0.0);

    // Output only: partial.
    let mut partial = messages_text("FINAL ANSWER: ok");
    partial["usage"] = json!({"output_tokens": 20});
    let server = gateway("/v1/messages", vec![partial]).await;
    let config =
        Config::from(&gateway_env("anthropic-messages", &server.uri(), &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&question("p", "Say ok."), None)
        .await;
    assert!(!result.accounting.complete);
    assert_eq!(result.accounting.requests_with_partial_usage, 1);

    // Anthropic cache fields: Rig folds reads and writes into input, and
    // each part is priced once at its own rate.
    let mut cached = messages_text("FINAL ANSWER: ok");
    cached["usage"] = json!({
        "input_tokens": 100, "output_tokens": 20,
        "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 200
    });
    let server = gateway("/v1/messages", vec![cached]).await;
    let config =
        Config::from(&gateway_env("anthropic-messages", &server.uri(), &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&question("c", "Say ok."), None)
        .await;
    assert!(result.accounting.complete);
    assert_eq!(result.input_tokens, 1_300);
    let expected = (100.0 * 3.0 + 1_000.0 * 0.3 + 200.0 * 3.75 + 20.0 * 15.0) / 1_000_000.0;
    let cost = result.estimated_cost_usd.expect("priced");
    assert!((cost - expected).abs() < 1e-12, "{cost} != {expected}");

    // OpenAI cached tokens are already inside prompt_tokens.
    let mut cached = chat_text("FINAL ANSWER: ok");
    cached["usage"] = json!({
        "prompt_tokens": 1000, "completion_tokens": 50, "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 800},
        "completion_tokens_details": {"reasoning_tokens": 40}
    });
    let server = gateway("/v1/chat/completions", vec![cached]).await;
    let config = Config::from(&gateway_env("openai-chat", &server.uri(), &[])).expect("config");
    let result = agent_for(&config, limits())
        .solve(&question("o", "Say ok."), None)
        .await;
    assert_eq!(result.input_tokens, 1_000);
    assert_eq!(result.output_tokens, 50, "reasoning is inside output");
    let expected = (200.0 * 3.0 + 800.0 * 0.3 + 50.0 * 15.0) / 1_000_000.0;
    let cost = result.estimated_cost_usd.expect("priced");
    assert!((cost - expected).abs() < 1e-12, "{cost} != {expected}");
}

#[tokio::test]
async fn governance_applies_to_custom_endpoints() {
    // A model that would call tools forever is stopped by the invocation
    // limit, through the same governor.
    let server = gateway("/v1/chat/completions", vec![chat_tool_call()]).await;
    let config = Config::from(&gateway_env("openai-chat", &server.uri(), &[])).expect("config");
    let result = agent_for(
        &config,
        Limits {
            max_model_calls: 2,
            ..limits()
        },
    )
    .solve(&calculator_question(), None)
    .await;
    assert!(bodies(&server).await.len() <= 2);
    assert!(result.model_calls <= 2);

    // A task cap below one request's projected cost refuses before any
    // request is sent.
    let server = gateway("/v1/chat/completions", vec![chat_text("FINAL ANSWER: ok")]).await;
    let config = Config::from(&gateway_env(
        "openai-chat",
        &server.uri(),
        &[("AGENT_MODEL_OUTPUT_USD_PER_MTOK", "9000")],
    ))
    .expect("config");
    let result = agent_for(
        &config,
        Limits {
            max_cost_usd_per_task: Some(0.001),
            ..limits()
        },
    )
    .solve(&question("b", "Say ok."), None)
    .await;
    assert!(!result.status.has_answer());
    assert_eq!(bodies(&server).await.len(), 0);
}

#[test]
fn tool_support_must_be_known() {
    // A model the catalog does not know, without an assertion: refused.
    let vars = gateway_env(
        "openai-chat",
        "http://127.0.0.1:9",
        &[("AGENT_MODEL", "selfhosted/qwen-synthetic")],
    );
    let config = Config::from(&vars).expect("config");
    assert!(matches!(
        ModelHandle::connect(&config.model),
        Err(ModelError::ToolSupportUnknown { .. })
    ));
    // The operator asserts it.
    let mut vars = vars;
    vars.insert("AGENT_MODEL_SUPPORTS_TOOLS".to_owned(), "true".to_owned());
    vars.insert(
        "AGENT_MODEL_MAX_OUTPUT_TOKENS".to_owned(),
        "8000".to_owned(),
    );
    let handle = ModelHandle::connect(&Config::from(&vars).expect("config").model)
        .expect("connects with operator metadata");
    assert_eq!(handle.profile.tools.source, MetadataSource::Operator);
    assert!(!handle.accepts_images(), "unknown vision is not assumed");
    assert_eq!(handle.profile.pricing_source, PricingSource::Operator);
    // The operator denies it.
    vars.insert("AGENT_MODEL_SUPPORTS_TOOLS".to_owned(), "false".to_owned());
    assert!(matches!(
        ModelHandle::connect(&Config::from(&vars).expect("config").model),
        Err(ModelError::NoToolSupport { .. })
    ));
}

#[test]
fn output_limit_is_checked_against_the_model_capacity() {
    let vars = gateway_env(
        "openai-chat",
        "http://127.0.0.1:9",
        &[
            ("AGENT_MODEL_MAX_OUTPUT_TOKENS", "8000"),
            ("AGENT_MAX_OUTPUT_TOKENS", "16000"),
        ],
    );
    let error = ModelHandle::connect(&Config::from(&vars).expect("config").model)
        .err()
        .expect("refused");
    assert!(
        error.to_string().contains("AGENT_MAX_OUTPUT_TOKENS=16000"),
        "{error}"
    );
}

#[test]
fn catalog_metadata_and_pricing_sources_are_distinguished() {
    // A catalog model on a custom endpoint keeps its catalog capabilities,
    // but not its list price unless the operator assumes it.
    let mut vars = gateway_env("openai-chat", "http://127.0.0.1:9", &[]);
    for name in [
        "AGENT_MODEL_INPUT_USD_PER_MTOK",
        "AGENT_MODEL_OUTPUT_USD_PER_MTOK",
        "AGENT_MODEL_CACHE_READ_USD_PER_MTOK",
        "AGENT_MODEL_CACHE_WRITE_USD_PER_MTOK",
    ] {
        vars.remove(name);
    }
    let config = Config::from(&vars).expect("config");
    let handle = ModelHandle::connect(&config.model).expect("connects");
    assert_eq!(handle.profile.tools.source, MetadataSource::Catalog);
    assert_eq!(handle.profile.images.value, Some(true));
    assert_eq!(handle.profile.pricing_source, PricingSource::Unknown);
    let agent = GaiaAgent::new(
        handle,
        config.model.clone(),
        services(private_http(IntegrityPolicy::default()), None, limits()),
        Redactor::default(),
    );
    let refusal = agent.cost_refusal().expect("unknown price is refused");
    assert!(refusal.contains("AGENT_MODEL_PRICING=catalog"), "{refusal}");

    vars.insert("AGENT_MODEL_PRICING".to_owned(), "catalog".to_owned());
    let handle =
        ModelHandle::connect(&Config::from(&vars).expect("config").model).expect("connects");
    assert_eq!(handle.profile.pricing_source, PricingSource::CatalogAssumed);
    assert!(handle.pricing().is_some());

    // Catalog mode is unchanged: list prices, the vendor key.
    let config = Config::from(&env(&[
        ("AGENT_MODEL", "anthropic/claude-sonnet-5-5"),
        ("ANTHROPIC_API_KEY", VENDOR_KEY),
    ]))
    .expect("config");
    assert_eq!(config.model.api_key_env, Some("ANTHROPIC_API_KEY"));
    let handle = ModelHandle::connect(&config.model).expect("connects");
    assert_eq!(handle.profile.pricing_source, PricingSource::CatalogList);
    assert_eq!(handle.connection.protocol, "catalog");
}

#[test]
fn gateway_credentials_stay_isolated() {
    let vars = gateway_env(
        "openai-chat",
        "http://127.0.0.1:4000",
        &[("OPENAI_API_KEY", "sk-synthetic-openai-vendor-0000000000")],
    );
    let config = Config::from(&vars).expect("config");
    // The vendor keys are not the model's credential in endpoint mode.
    assert!(config.model.api_key.is_none());
    assert_eq!(
        config
            .model
            .endpoint
            .as_ref()
            .and_then(|endpoint| endpoint.api_key.as_ref())
            .map(|key| key.expose()),
        Some(GATEWAY_KEY)
    );
    let debug = format!("{config:?}");
    assert!(!debug.contains(GATEWAY_KEY) && !debug.contains(VENDOR_KEY));
    assert!(Redactor::from_config(&config).contains_protected(&format!("echo {GATEWAY_KEY}")));

    // AGENT_API_KEY never enables transcription.
    let mut vars = gateway_env("openai-chat", "http://127.0.0.1:4000", &[]);
    vars.remove("OPENAI_API_KEY");
    vars.remove("GROQ_API_KEY");
    let config = Config::from(&vars).expect("config");
    assert!(config.transcription.is_none());

    // A vendor key without AGENT_API_KEY is never forwarded to the gateway.
    let mut vars = gateway_env("anthropic-messages", "http://127.0.0.1:4000", &[]);
    vars.remove("AGENT_API_KEY");
    let error = Config::from(&vars).expect_err("no gateway credential");
    assert!(error.to_string().contains("AGENT_API_KEY"));
}

fn experiment(vars: &HashMap<String, String>) -> Experiment {
    let config = Config::from(vars).expect("config");
    Experiment::of(&agent_for(&config, limits()))
}

#[test]
fn inference_configuration_is_part_of_the_experiment() {
    let base = gateway_env("openai-chat", "http://127.0.0.1:4000", &[]);
    let recorded = experiment(&base);
    let inference = recorded.inference.clone().expect("inference block");
    assert_eq!(inference["protocol"], "openai-chat");
    assert_eq!(inference["endpoint"], "http://127.0.0.1:4000");
    assert_eq!(inference["remote_model_id"], REMOTE_ID);
    let stored = serde_json::to_string(&recorded).expect("serializes");
    assert!(!stored.contains(GATEWAY_KEY));

    // Rotating the credential (or the auth header style) is not a new
    // experiment; a trailing `/v1` is the same endpoint.
    for change in [
        ("AGENT_API_KEY", "gw-rotated-credential-000000000"),
        ("AGENT_BASE_URL", "http://127.0.0.1:4000/v1/"),
    ] {
        let mut vars = base.clone();
        vars.insert(change.0.to_owned(), change.1.to_owned());
        assert_eq!(
            recorded.compare(&experiment(&vars)),
            Compatibility::Same,
            "{change:?}"
        );
    }

    for (variable, value, component) in [
        ("AGENT_PROTOCOL", "anthropic-messages", "API protocol"),
        (
            "AGENT_BASE_URL",
            "http://127.0.0.1:4001",
            "inference endpoint",
        ),
        ("AGENT_REMOTE_MODEL_ID", "another.alias", "remote model id"),
        ("AGENT_MODEL_SUPPORTS_IMAGES", "false", "model capabilities"),
        ("AGENT_MODEL_MAX_OUTPUT_TOKENS", "4096", "model limits"),
        ("AGENT_MODEL_INPUT_USD_PER_MTOK", "4", "prices"),
        ("AGENT_MAX_OUTPUT_TOKENS", "2048", "generation settings"),
        ("AGENT_PROMPT_CACHE", "on", "generation settings"),
    ] {
        let mut vars = base.clone();
        vars.insert(variable.to_owned(), value.to_owned());
        match recorded.compare(&experiment(&vars)) {
            Compatibility::Incompatible(differences) => assert!(
                differences.iter().any(|difference| difference == component),
                "{variable}: {differences:?}"
            ),
            other => panic!("{variable}: {other:?}"),
        }
    }

    // Plain catalog mode records no inference block, so identities recorded
    // before it existed are unchanged.
    let catalog = experiment(&env(&[
        ("AGENT_MODEL", "anthropic/claude-sonnet-5-5"),
        ("ANTHROPIC_API_KEY", VENDOR_KEY),
        ("PYTHON_SANDBOX", "off"),
    ]));
    assert!(catalog.inference.is_none());
    match recorded.compare(&catalog) {
        Compatibility::Incompatible(differences) => {
            assert!(
                differences.iter().any(|d| d == "API protocol"),
                "{differences:?}"
            )
        }
        other => panic!("{other:?}"),
    }
}

/// A scripted gateway for the smoke checks. `honest` reads the random
/// challenge code out of the tool result in the follow-up request and
/// returns it, a real round trip; otherwise it answers with a guess and
/// never calls the tool.
struct SmokeGateway {
    protocol: &'static str,
    honest: bool,
}

impl Respond for SmokeGateway {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body);
        let code = regex::Regex::new(r"SMK-[A-Z0-9]{10}")
            .ok()
            .and_then(|pattern| pattern.find(&body).map(|found| found.as_str().to_owned()));
        let reply = if body.contains("connectivity check") {
            final_text(self.protocol, "FINAL ANSWER: ready")
        } else if !self.honest {
            final_text(self.protocol, "FINAL ANSWER: SMK-GUESSGUESS")
        } else if let Some(code) = code {
            final_text(self.protocol, &format!("FINAL ANSWER: {code}"))
        } else {
            read_attachment_call(self.protocol)
        };
        ResponseTemplate::new(200).set_body_json(reply)
    }
}

async fn smoke_app(
    protocol: &'static str,
    honest: bool,
    data: &std::path::Path,
) -> (MockServer, gaia_agent::app::App) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route_of(protocol)))
        .respond_with(SmokeGateway { protocol, honest })
        .mount(&server)
        .await;
    let mut vars = gateway_env(protocol, &server.uri(), &[]);
    vars.insert("DATA_DIR".to_owned(), data.to_string_lossy().into_owned());
    let app = gaia_agent::app::App::new(Config::from(&vars).expect("config")).expect("app");
    (server, app)
}

#[tokio::test]
async fn strict_tool_round_trips_pass_on_every_protocol() {
    let data = tempfile::tempdir().expect("tempdir");
    for protocol in PROTOCOLS {
        let (server, app) = smoke_app(protocol, true, data.path()).await;
        let reports = gaia_agent::smoke::run(&app, &["tool-calling".to_owned()], Some(0.5), true)
            .await
            .expect("runs");
        assert!(
            gaia_agent::smoke::strict_failures(&reports).is_empty(),
            "{protocol}: {reports:#?}"
        );
        let evidence = reports[0].evidence.clone().expect("evidence");
        assert!(evidence.passed(), "{protocol}: {evidence:?}");
        assert_eq!(
            bodies(&server).await.len(),
            2,
            "{protocol}: two model requests"
        );
    }
}

#[tokio::test]
async fn a_correct_looking_answer_without_a_round_trip_fails_strict_mode() {
    let data = tempfile::tempdir().expect("tempdir");
    let (_server, app) = smoke_app("openai-chat", false, data.path()).await;
    let reports = gaia_agent::smoke::run(&app, &["tool-calling".to_owned()], Some(0.5), true)
        .await
        .expect("runs");
    assert_eq!(reports[0].outcome, gaia_agent::smoke::Outcome::Responded);
    assert!(!gaia_agent::smoke::strict_failures(&reports).is_empty());
    let evidence = reports[0].evidence.clone().expect("evidence");
    assert!(!evidence.tool_call_received && !evidence.expected_answer_matched);
}

#[tokio::test]
async fn strict_smoke_checks_exercise_the_configured_endpoint() {
    let data = tempfile::tempdir().expect("tempdir");
    let (server, app) = smoke_app("openai-chat", true, data.path()).await;
    let capabilities = vec!["completion".to_owned(), "tool-calling".to_owned()];
    let reports = gaia_agent::smoke::run(&app, &capabilities, Some(0.5), true)
        .await
        .expect("runs");
    assert!(
        gaia_agent::smoke::strict_failures(&reports).is_empty(),
        "{reports:#?}"
    );
    for report in &reports {
        assert_eq!(report.protocol.as_deref(), Some("openai-chat"));
        assert_eq!(report.remote_model_id.as_deref(), Some(REMOTE_ID));
        assert!(report.estimated_cost_usd.is_some_and(|cost| cost > 0.0));
    }

    // Without an envelope, strict mode fails: skipped is not passed.
    let reports = gaia_agent::smoke::run(&app, &capabilities, None, true)
        .await
        .expect("runs");
    assert_eq!(gaia_agent::smoke::strict_failures(&reports).len(), 2);

    // The operator says the model reads no images: strict fails, nothing
    // is sent.
    let mut vars = gateway_env(
        "openai-chat",
        &server.uri(),
        &[("AGENT_MODEL_SUPPORTS_IMAGES", "false")],
    );
    vars.insert(
        "DATA_DIR".to_owned(),
        data.path().to_string_lossy().into_owned(),
    );
    let no_vision = gaia_agent::app::App::new(Config::from(&vars).expect("config")).expect("app");
    let before = bodies(&server).await.len();
    let reports = gaia_agent::smoke::run(&no_vision, &["vision".to_owned()], Some(0.5), true)
        .await
        .expect("runs");
    assert_eq!(
        reports[0].outcome,
        gaia_agent::smoke::Outcome::NotConfigured
    );
    assert_eq!(bodies(&server).await.len(), before);

    // Reports are redacted before printing and saving.
    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string(format!("bad request for key {GATEWAY_KEY}")),
        )
        .mount(&failing)
        .await;
    let mut vars = gateway_env("openai-chat", &failing.uri(), &[]);
    vars.insert(
        "DATA_DIR".to_owned(),
        data.path().to_string_lossy().into_owned(),
    );
    let app = gaia_agent::app::App::new(Config::from(&vars).expect("config")).expect("app");
    let reports = gaia_agent::smoke::run(&app, &["completion".to_owned()], Some(0.5), true)
        .await
        .expect("runs");
    assert!(!gaia_agent::smoke::strict_failures(&reports).is_empty());
    for entry in std::fs::read_dir(data.path().join("smoke")).expect("saved") {
        let saved = std::fs::read_to_string(entry.expect("entry").path()).expect("read");
        assert!(!saved.contains(GATEWAY_KEY), "{saved}");
    }
}

fn red_square() -> gaia_agent::gaia::Attachment {
    gaia_agent::gaia::Attachment {
        file_name: "square.png".to_owned(),
        content_type: Some("image/png".to_owned()),
        bytes: bytes::Bytes::from(gaia_agent::smoke::red_square_png()),
    }
}

#[tokio::test]
async fn images_are_sent_only_when_supported() {
    for (protocol, route, reply, image_marker) in [
        (
            "openai-chat",
            "/v1/chat/completions",
            chat_text("FINAL ANSWER: red"),
            "\"image_url\"",
        ),
        (
            "openai-responses",
            "/v1/responses",
            responses_text("FINAL ANSWER: red"),
            "\"input_image\"",
        ),
        (
            "anthropic-messages",
            "/v1/messages",
            messages_text("FINAL ANSWER: red"),
            "\"type\":\"image\"",
        ),
    ] {
        // Claude Sonnet's catalog entry reads images.
        let server = gateway(route, vec![reply.clone()]).await;
        let config = Config::from(&gateway_env(protocol, &server.uri(), &[])).expect("config");
        let mut task = question("i", "What colour is the square?");
        task.file_name = "square.png".to_owned();
        let result = agent_for(&config, limits())
            .solve(&task, Some(red_square()))
            .await;
        assert_eq!(result.answer.as_deref(), Some("red"), "{protocol}");
        let body = bodies(&server).await[0].1.to_string();
        assert!(body.contains(image_marker), "{protocol}: {body}");
        assert!(body.contains("it is included with this message"));

        // The operator says no: withheld, and the prompt says so.
        let server = gateway(route, vec![reply]).await;
        let config = Config::from(&gateway_env(
            protocol,
            &server.uri(),
            &[("AGENT_MODEL_SUPPORTS_IMAGES", "false")],
        ))
        .expect("config");
        agent_for(&config, limits())
            .solve(&task, Some(red_square()))
            .await;
        let body = bodies(&server).await[0].1.to_string();
        assert!(!body.contains(image_marker), "{protocol}");
        assert!(body.contains("not known to read images"), "{protocol}");
    }
}

#[tokio::test]
async fn direct_openai_catalog_mode_is_unchanged() {
    let server = gateway("/v1/responses", vec![responses_text("FINAL ANSWER: ok")]).await;
    let config = Config::from(&env(&[
        ("AGENT_MODEL", "openai/gpt-5.5"),
        ("OPENAI_API_KEY", "sk-synthetic-openai-vendor-0000000000"),
        ("TRANSCRIPTION_PROVIDER", "none"),
        ("PYTHON_SANDBOX", "off"),
    ]))
    .expect("config");
    assert!(config.model.endpoint.is_none());
    assert!(config.model.prompt_cache, "catalog mode keeps caching on");
    let handle =
        ModelHandle::connect_at(&config.model, &format!("{}/v1", server.uri())).expect("connects");
    assert_eq!(handle.profile.pricing_source, PricingSource::CatalogList);
    let agent = GaiaAgent::new(
        handle,
        config.model.clone(),
        services(private_http(IntegrityPolicy::default()), None, limits()),
        Redactor::from_config(&config),
    );
    let result = agent.solve(&question("o", "Say ok."), None).await;
    assert_eq!(result.answer.as_deref(), Some("ok"), "{:?}", result.error);
    let requests = bodies(&server).await;
    assert_eq!(requests[0].1["model"], "gpt-5.5");
    assert_eq!(
        header(&requests[0].0, "authorization"),
        Some("Bearer sk-synthetic-openai-vendor-0000000000")
    );
}

// --------------------------------------- GW-P2-01: images on every path

/// The base64 encoding of the PNG signature: present in a request body
/// exactly when PNG bytes were sent, whatever the protocol's image shape.
const PNG_BASE64: &str = "iVBORw0KGgo";

fn with_usage(protocol: &str, mut reply: Value, input: u64, output: u64) -> Value {
    match protocol {
        "openai-chat" => {
            reply["usage"] = json!({"prompt_tokens": input, "completion_tokens": output,
                                    "total_tokens": input + output})
        }
        "openai-responses" => {
            reply["usage"] = json!({"input_tokens": input, "output_tokens": output,
                                    "total_tokens": input + output})
        }
        _ => reply["usage"] = json!({"input_tokens": input, "output_tokens": output}),
    }
    reply
}

fn final_text(protocol: &str, text: &str) -> Value {
    match protocol {
        "openai-chat" => chat_text(text),
        "openai-responses" => responses_text(text),
        _ => messages_text(text),
    }
}

fn image_task() -> gaia_agent::gaia::Question {
    let mut task = question("img", "What colour is the square in the attached image?");
    task.file_name = "square.png".to_owned();
    task
}

const PROTOCOLS: [&str; 3] = ["openai-chat", "openai-responses", "anthropic-messages"];

#[tokio::test]
async fn read_attachment_respects_the_image_capability() {
    for protocol in PROTOCOLS {
        for (images, expect_png) in [("false", false), ("true", true)] {
            let server = gateway(
                route_of(protocol),
                vec![
                    read_attachment_call(protocol),
                    final_text(protocol, "FINAL ANSWER: red"),
                ],
            )
            .await;
            let config = Config::from(&gateway_env(
                protocol,
                &server.uri(),
                &[("AGENT_MODEL_SUPPORTS_IMAGES", images)],
            ))
            .expect("config");
            let result = agent_for(&config, limits())
                .solve(&image_task(), Some(red_square()))
                .await;
            let requests = bodies(&server).await;
            assert_eq!(requests.len(), 2, "{protocol}/{images}: {:?}", result.error);
            let second = requests[1].1.to_string();
            assert_eq!(
                second.contains(PNG_BASE64),
                expect_png,
                "{protocol}/{images}: {second}"
            );
            if !expect_png {
                assert!(!requests[0].1.to_string().contains(PNG_BASE64));
                assert!(
                    second.contains("image_included"),
                    "{protocol}: structured note"
                );
                assert!(second.contains("has not been analysed"), "{protocol}");
                assert!(second.contains("square.png"), "{protocol}: metadata kept");
            }
        }
    }
}

#[tokio::test]
async fn fetched_images_respect_the_image_capability() {
    let images = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/square.png"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(gaia_agent::smoke::red_square_png()),
        )
        .mount(&images)
        .await;
    let url = format!("{}/square.png", images.uri());
    for (supports, expect_png) in [("false", false), ("true", true)] {
        let mut call = chat_tool_call();
        call["choices"][0]["message"]["tool_calls"][0]["function"] = json!({
            "name": "fetch_url", "arguments": json!({"url": url}).to_string()
        });
        let server = gateway(
            "/v1/chat/completions",
            vec![call, chat_text("FINAL ANSWER: red")],
        )
        .await;
        let config = Config::from(&gateway_env(
            "openai-chat",
            &server.uri(),
            &[("AGENT_MODEL_SUPPORTS_IMAGES", supports)],
        ))
        .expect("config");
        agent_for(&config, limits())
            .solve(&question("f", "What colour is the image at the URL?"), None)
            .await;
        let requests = bodies(&server).await;
        assert_eq!(requests.len(), 2, "{supports}");
        assert_eq!(
            requests[1].1.to_string().contains(PNG_BASE64),
            expect_png,
            "{supports}"
        );
    }
}

#[tokio::test]
async fn unknown_vision_withholds_images_on_every_request() {
    // A model outside the catalog: tools asserted, vision unknown. The
    // task image, the read_attachment result and the forced answer all
    // stay text.
    let server = gateway(
        "/v1/chat/completions",
        vec![
            read_attachment_call("openai-chat"),
            chat_text("FINAL ANSWER: red"),
        ],
    )
    .await;
    let config = Config::from(&gateway_env(
        "openai-chat",
        &server.uri(),
        &[
            ("AGENT_MODEL", "selfhosted/text-model"),
            ("AGENT_MODEL_SUPPORTS_TOOLS", "true"),
        ],
    ))
    .expect("config");
    let result = agent_for(
        &config,
        Limits {
            // One research request, then the forced answer.
            max_model_calls: 2,
            ..limits()
        },
    )
    .solve(&image_task(), Some(red_square()))
    .await;
    let requests = bodies(&server).await;
    assert_eq!(requests.len(), 2, "{:?}", result.trace);
    for (index, (_, body)) in requests.iter().enumerate() {
        let body = body.to_string();
        assert!(
            !body.contains(PNG_BASE64),
            "request {index} carried the image"
        );
    }
    let first = requests[0].1.to_string();
    assert!(
        first.contains("not known to read images"),
        "the prompt says it was withheld"
    );
    let forced = requests[1].1.to_string();
    assert!(
        forced.contains("image_included"),
        "the forced answer replays the text note"
    );
    // Text attachments are unaffected.
    let server = gateway(
        "/v1/chat/completions",
        vec![
            read_attachment_call("openai-chat"),
            chat_text("FINAL ANSWER: ok"),
        ],
    )
    .await;
    let config = Config::from(&gateway_env(
        "openai-chat",
        &server.uri(),
        &[
            ("AGENT_MODEL", "selfhosted/text-model"),
            ("AGENT_MODEL_SUPPORTS_TOOLS", "true"),
        ],
    ))
    .expect("config");
    let mut task = question("t", "Read the notes.");
    task.file_name = "notes.txt".to_owned();
    agent_for(&config, limits())
        .solve(&task, Some(confidential_attachment()))
        .await;
    let requests = bodies(&server).await;
    assert!(requests[1].1.to_string().contains(RESULT_MARKER));
}

// ---------------------------------- GW-P3-01: model request capacity

fn big_attachment() -> gaia_agent::gaia::Attachment {
    gaia_agent::gaia::Attachment {
        file_name: "big.txt".to_owned(),
        content_type: Some("text/plain".to_owned()),
        bytes: bytes::Bytes::from("lorem ipsum dolor sit amet ".repeat(2_000)),
    }
}

/// A first request reported at 5,000 input tokens that reads a large text
/// attachment: the next request is projected at about 5,050 plus the tool
/// output (12,000 characters at most, ~3,000 tokens).
async fn capacity_run(extra: &[(&str, &str)]) -> (usize, gaia_agent::agent::TaskResult) {
    capacity_run_with(extra, limits()).await
}

async fn capacity_run_with(
    extra: &[(&str, &str)],
    limits: Limits,
) -> (usize, gaia_agent::agent::TaskResult) {
    let server = gateway(
        "/v1/chat/completions",
        vec![
            with_usage(
                "openai-chat",
                read_attachment_call("openai-chat"),
                5_000,
                50,
            ),
            chat_text("FINAL ANSWER: ok"),
        ],
    )
    .await;
    let config = Config::from(&gateway_env("openai-chat", &server.uri(), extra)).expect("config");
    let mut task = question("c", "Summarise the attachment in one word.");
    task.file_name = "big.txt".to_owned();
    let result = agent_for(&config, limits)
        .solve(&task, Some(big_attachment()))
        .await;
    (bodies(&server).await.len(), result)
}

fn stops(result: &gaia_agent::agent::TaskResult) -> Vec<String> {
    result
        .trace
        .iter()
        .filter_map(|event| match event {
            gaia_agent::agent::governor::TraceEvent::BudgetStop { reason, .. } => {
                Some(reason.clone())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn requests_within_the_model_capacity_are_sent() {
    let (sent, result) = capacity_run(&[("AGENT_MODEL_MAX_INPUT_TOKENS", "98304")]).await;
    assert_eq!(sent, 2);
    assert_eq!(result.answer.as_deref(), Some("ok"));
    assert!(stops(&result).is_empty());
}

#[tokio::test]
async fn accumulated_tool_results_can_exceed_the_input_capacity() {
    // The first request (~4,100 estimated) fits 7,000; the second does not,
    // and neither does the forced answer, which re-sends everything.
    let (sent, result) = capacity_run(&[("AGENT_MODEL_MAX_INPUT_TOKENS", "7000")]).await;
    assert_eq!(sent, 1, "the oversized request never reached the provider");
    assert!(!result.status.has_answer());
    let stops = stops(&result);
    assert!(stops[0].contains("model input capacity"), "{stops:?}");
    assert!(
        stops[1].starts_with("no forced answer") && stops[1].contains("input capacity"),
        "{stops:?}"
    );
    // The evidence gathered so far is kept in the trace.
    assert!(result.trace.iter().any(|event| matches!(event,
        gaia_agent::agent::governor::TraceEvent::ToolResult { name, ok: true, .. } if name == "read_attachment")));
}

#[tokio::test]
async fn the_context_window_counts_the_requested_output() {
    // Input alone (~4,100) fits 4,500, but input plus the 1,024 requested
    // output tokens does not fit a 4,500-token context window.
    let (sent, _) = capacity_run(&[("AGENT_MODEL_MAX_INPUT_TOKENS", "4500")]).await;
    assert!(
        sent >= 1,
        "an input limit of 4,500 admits the first request"
    );
    let (sent, result) = capacity_run(&[("AGENT_MODEL_CONTEXT_WINDOW_TOKENS", "4500")]).await;
    assert_eq!(sent, 0);
    assert!(
        stops(&result)[0].contains("context window"),
        "{:?}",
        stops(&result)
    );
}

#[tokio::test]
async fn model_capacity_is_distinct_from_the_task_token_budget() {
    // A generous task budget does not admit a request the model cannot take,
    let (sent, result) = capacity_run(&[("AGENT_MODEL_MAX_INPUT_TOKENS", "3000")]).await;
    assert_eq!(sent, 0);
    assert!(stops(&result)[0].contains("model input capacity"));
    // and a large model does not lift the task budget.
    let (sent, result) = capacity_run_with(
        &[("AGENT_MODEL_MAX_INPUT_TOKENS", "1000000")],
        Limits {
            max_tokens_per_task: 6_000,
            ..limits()
        },
    )
    .await;
    assert_eq!(sent, 0);
    assert!(
        stops(&result)[0].contains("token budget"),
        "{:?}",
        stops(&result)
    );
}

#[tokio::test]
async fn consecutive_smoke_reports_are_all_kept() {
    let data = tempfile::tempdir().expect("tempdir");
    let (_server, app) = smoke_app("openai-chat", true, data.path()).await;
    for _ in 0..5 {
        gaia_agent::smoke::run(&app, &["calculator".to_owned()], None, true)
            .await
            .expect("runs");
    }
    let saved = std::fs::read_dir(data.path().join("smoke"))
        .expect("dir")
        .count();
    assert_eq!(saved, 5, "no report overwrote another");
}
