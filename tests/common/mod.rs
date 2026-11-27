//! Helpers shared by the integration tests. Everything here is offline:
//! scripted models, local mock servers, synthetic data.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use gaia_agent::agent::{GaiaAgent, ModelHandle};
use gaia_agent::config::{
    Limits, ModelConfig, SearchConfig, SearchProvider, Secret, UnknownCostPolicy,
};
use gaia_agent::gaia::Question;
use gaia_agent::integrity::IntegrityPolicy;
use gaia_agent::net::SafeHttp;
use gaia_agent::redact::Redactor;
use gaia_agent::services::SearchClient;
use gaia_agent::tools::Services;
use rig::test_utils::MockCompletionModel;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub const SONNET: &str = "anthropic/claude-sonnet-5-5";

/// Limits for scripted (unpriced) models.
pub fn mock_limits() -> Limits {
    Limits {
        max_turns: 8,
        max_tool_calls: 10,
        max_tokens_per_task: 1_000_000,
        task_timeout: Duration::from_secs(30),
        task_retries: 0,
        unknown_cost: UnknownCostPolicy::Allow,
        ..Limits::default()
    }
}

pub fn model_config(reference: &str) -> ModelConfig {
    ModelConfig {
        reference: reference.to_owned(),
        max_output_tokens: 1_024,
        temperature: None,
        reasoning_effort: None,
        prompt_cache: false,
        api_key: Some(Secret::new("synthetic-test-key")),
        api_key_env: Some("ANTHROPIC_API_KEY"),
        endpoint: None,
        metadata: Default::default(),
    }
}

/// HTTP that may reach local mock servers, under `policy`.
pub fn private_http(policy: IntegrityPolicy) -> SafeHttp {
    SafeHttp::allowing_private_networks_with_policy_for_tests(
        Duration::from_secs(10),
        1_000_000,
        Arc::new(policy),
    )
    .expect("http")
}

pub fn services(http: SafeHttp, search: Option<SearchClient>, limits: Limits) -> Services {
    Services {
        http,
        search,
        transcriber: None,
        video: None,
        python: None,
        limits,
    }
}

pub fn tavily(server: &MockServer, http: SafeHttp) -> SearchClient {
    SearchClient::new(
        SearchConfig {
            provider: SearchProvider::Tavily,
            api_key: Secret::new("tvly-synthetic-test-key-000000"),
        },
        http,
    )
    .with_base_url(server.uri())
}

pub fn agent_with(handle: ModelHandle, services: Services, redactor: Redactor) -> GaiaAgent {
    let reference = handle.reference.clone();
    GaiaAgent::new(handle, model_config(&reference), services, redactor)
}

pub fn scripted(model: &MockCompletionModel, services: Services) -> GaiaAgent {
    agent_with(
        ModelHandle::custom(model.clone(), "mock/model"),
        services,
        Redactor::default(),
    )
}

/// A scripted model that carries Claude Sonnet 5.5's catalog prices.
pub fn priced(model: &MockCompletionModel) -> ModelHandle {
    ModelHandle::custom(model.clone(), SONNET).with_spec(
        rig::catalog::Catalog::builtin()
            .resolve(SONNET)
            .expect("listed")
            .shared(),
    )
}

pub fn question(task_id: &str, text: &str) -> Question {
    Question {
        task_id: task_id.to_owned(),
        question: text.to_owned(),
        level: Some("1".to_owned()),
        file_name: String::new(),
    }
}

/// An Anthropic Messages reply with usage.
pub fn anthropic_text(text: &str, input_tokens: u64, output_tokens: u64) -> serde_json::Value {
    json!({
        "id": "msg_synthetic",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": input_tokens, "output_tokens": output_tokens}
    })
}

/// A mock Anthropic endpoint answering every request with `body` after
/// `delay`.
pub async fn anthropic_server(body: serde_json::Value, delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(body)
                .set_delay(delay),
        )
        .mount(&server)
        .await;
    server
}

/// The real Anthropic wire, connected to a mock server.
pub fn anthropic_at(server: &MockServer) -> ModelHandle {
    ModelHandle::connect_at(&model_config(SONNET), &server.uri()).expect("connects")
}
