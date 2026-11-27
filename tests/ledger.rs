//! Regression tests for second-review finding R2-P1-01: one task-level
//! ledger admits every billable operation (model requests, the forced
//! answer, secondary services) against the combined task cost cap. Mock
//! providers and controlled prices only; no cost.
//!
//! Prices: the scripted model carries Claude Sonnet 5.5's catalog prices
//! ($2/M input, $2.5/M cache write, $10/M output). Projections use the
//! conservative input price ($2.5/M); reported usage uses the catalog rules.

mod common;

use std::time::Duration;

use common::*;
use gaia_agent::agent::governor::TraceEvent;
use gaia_agent::agent::{TaskResult, TaskStatus};
use gaia_agent::config::{Limits, ServicePrices, UnknownCostPolicy};
use gaia_agent::integrity::IntegrityPolicy;
use gaia_agent::redact::Redactor;
use http::StatusCode;
use rig::completion::Usage;
use rig::test_utils::{MockCompletionModel, MockTurn};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn search_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
            {"title": "Rust", "url": "https://www.rust-lang.org/", "content": "A language"}
        ]})))
        .mount(&server)
        .await;
    server
}

fn search(id: &str, query: &str) -> MockTurn {
    MockTurn::tool_call(id, "web_search", json!({ "query": query }))
}

fn usage(input: u64, output: u64) -> Usage {
    Usage::new().input_tokens(input).output_tokens(output)
}

fn capped(cap: f64, search_price: f64) -> Limits {
    Limits {
        max_cost_usd_per_task: Some(cap),
        max_cost_usd_per_run: None,
        unknown_cost: UnknownCostPolicy::Refuse,
        task_retries: 1,
        service_prices: ServicePrices {
            search: Some(search_price),
            ..ServicePrices::default()
        },
        ..mock_limits()
    }
}

async fn solve(model: &MockCompletionModel, server: &MockServer, limits: Limits) -> TaskResult {
    let http = private_http(IntegrityPolicy::default());
    agent_with(
        priced(model),
        services(http.clone(), Some(tavily(server, http)), limits),
        Redactor::default(),
    )
    .solve(&question("t", "q"), None)
    .await
}

fn denials(result: &TaskResult) -> Vec<String> {
    result
        .trace
        .iter()
        .filter_map(|event| match event {
            TraceEvent::PolicyDenied { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

async fn searches(server: &MockServer) -> usize {
    server.received_requests().await.unwrap_or_default().len()
}

/// Tests 1 and 2. Reproduced on the previous commit: the same script ended
/// at $0.06 (model) + $0.05 (search) = $0.11 against a $0.10 cap, because
/// the search was admitted on its call count alone.
#[tokio::test]
async fn a_search_that_would_exceed_the_combined_cap_is_refused() {
    let server = search_server().await;
    let model = MockCompletionModel::from_turns([
        // 20k in, 2k out: $0.04 + $0.02 = $0.06.
        search("1", "rust language").with_usage(usage(20_000, 2_000)),
        MockTurn::text("FINAL ANSWER: Rust").with_usage(usage(100, 10)),
    ]);
    let result = solve(&model, &server, capped(0.10, 0.05)).await;
    assert_eq!(
        searches(&server).await,
        0,
        "the search request was never sent"
    );
    assert_eq!(result.accounting.service_calls.search, 0);
    assert!(
        denials(&result)
            .iter()
            .any(|reason| reason.contains("task cost cap")),
        "{:?}",
        result.trace
    );
    assert!(
        result.accounting.charged_usd() <= 0.10,
        "{:?}",
        result.accounting
    );
}

/// The same search fits when the cap leaves room for it and for the
/// forced-answer reserve.
#[tokio::test]
async fn a_search_that_fits_is_admitted_and_charged() {
    let server = search_server().await;
    let model = MockCompletionModel::from_turns([
        search("1", "rust language").with_usage(usage(20_000, 2_000)),
        MockTurn::text("FINAL ANSWER: Rust").with_usage(usage(100, 10)),
    ]);
    let result = solve(&model, &server, capped(1.0, 0.05)).await;
    assert_eq!(searches(&server).await, 1);
    assert_eq!(result.status, TaskStatus::Answered);
    assert_eq!(result.accounting.service_cost_usd, Some(0.05));
    // Test 10: the final figures are the ledger's: model + services.
    let model_cost = 0.06 + (100.0 * 2.0 + 10.0 * 10.0) / 1e6;
    assert!(
        (result.accounting.model_cost_usd.expect("priced") - model_cost).abs() < 1e-9,
        "{:?}",
        result.accounting
    );
    assert!((result.accounting.charged_usd() - (model_cost + 0.05)).abs() < 1e-9);
    assert_eq!(
        result.estimated_cost_usd,
        Some(result.accounting.known_cost_usd())
    );
    assert!(result.accounting.complete);
}

/// Tests 4 and 5: the next model request is admitted against model *and*
/// secondary spend. With free searches the third request fits; with $0.20
/// already spent on two searches it does not, although the model spend
/// alone is identical, and only the cheaper forced answer is admitted.
#[tokio::test]
async fn the_next_model_request_counts_secondary_spend() {
    let script = || {
        MockCompletionModel::from_turns([
            search("1", "rust language").with_usage(usage(2_000, 100)),
            search("2", "rust history").with_usage(usage(2_000, 100)),
            MockTurn::text("FINAL ANSWER: Rust").with_usage(usage(2_000, 100)),
        ])
    };
    let free = script();
    let server = search_server().await;
    let result = solve(&free, &server, capped(0.25, 0.0)).await;
    assert_eq!(result.status, TaskStatus::Answered, "{:?}", result.trace);
    assert_eq!(free.request_count(), 3);

    let paid = script();
    let server = search_server().await;
    let result = solve(&paid, &server, capped(0.25, 0.10)).await;
    assert_eq!(searches(&server).await, 2);
    // The third research request did not fit beside $0.20 of searches; the
    // forced answer (no tools, 2048 output tokens, no further reserve) did,
    // and used the scripted third turn.
    assert_eq!(
        result.status,
        TaskStatus::AnsweredAfterLimit,
        "{:?}",
        result.trace
    );
    let stops: Vec<_> = result
        .trace
        .iter()
        .filter_map(|event| match event {
            TraceEvent::BudgetStop { reason, .. } => Some(reason.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        stops
            .iter()
            .any(|reason| reason.contains("secondary services")),
        "{stops:?}"
    );
    assert!(
        result.accounting.charged_usd() <= 0.25,
        "{:?}",
        result.accounting
    );
}

/// Test 7: a transient error starts a new conversation, but the services
/// already used, and their cost, carry over.
#[tokio::test]
async fn retries_preserve_combined_spend() {
    let server = search_server().await;
    let model = MockCompletionModel::from_turns([
        search("1", "rust language").with_usage(usage(1_000, 100)),
        MockTurn::provider_response_error(StatusCode::SERVICE_UNAVAILABLE, "overloaded", "req-1"),
        search("2", "rust history").with_usage(usage(1_000, 100)),
        MockTurn::text("FINAL ANSWER: Rust").with_usage(usage(1_000, 100)),
    ]);
    let limits = Limits {
        task_timeout: Duration::from_secs(60),
        ..capped(1.0, 0.01)
    };
    let result = solve(&model, &server, limits).await;
    assert_eq!(result.attempts, 2, "{:?}", result.trace);
    assert_eq!(result.accounting.service_calls.search, 2);
    assert_eq!(result.accounting.service_cost_usd, Some(0.02));
    // The failed request reported nothing: charged at its projection.
    assert_eq!(result.accounting.requests_without_usage, 1);
    assert!(result.accounting.unreported_cost_usd > 0.0);
    assert!(!result.accounting.complete);
}

/// Test 8: a response that reports input but not output tokens is not
/// treated as fully accounted for.
#[tokio::test]
async fn partial_usage_is_charged_at_the_projection_and_flagged() {
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: 4").with_usage(Usage::new().input_tokens(1_000))
    ]);
    let server = search_server().await;
    let result = solve(&model, &server, capped(1.0, 0.01)).await;
    assert_eq!(result.status, TaskStatus::Answered);
    assert_eq!(result.accounting.requests_with_partial_usage, 1);
    assert_eq!(result.accounting.requests_without_usage, 0);
    // 1000 reported input tokens plus the full 1024-token output projection.
    let expected = (1_000.0 * 2.5 + 1_024.0 * 10.0) / 1e6;
    assert!(
        (result.accounting.unreported_cost_usd - expected).abs() < 1e-9,
        "{:?}",
        result.accounting
    );
    assert!(!result.accounting.complete);
    assert!(
        result
            .trace
            .iter()
            .any(|event| matches!(event, TraceEvent::UsageUnknown { .. }))
    );
}

/// Test 9: an unpriced service under `allow` is admitted and leaves the
/// estimate incomplete; under `refuse` the configuration never starts.
#[tokio::test]
async fn unpriced_services_follow_the_policy() {
    let server = search_server().await;
    let model = MockCompletionModel::from_turns([
        search("1", "rust language").with_usage(usage(1_000, 100)),
        MockTurn::text("FINAL ANSWER: Rust").with_usage(usage(1_000, 100)),
    ]);
    let allow = Limits {
        unknown_cost: UnknownCostPolicy::Allow,
        service_prices: ServicePrices::default(),
        ..capped(1.0, 0.0)
    };
    let result = solve(&model, &server, allow).await;
    assert_eq!(searches(&server).await, 1);
    assert_eq!(result.accounting.service_cost_usd, None);
    assert!(!result.accounting.complete);

    let refuse = Limits {
        service_prices: ServicePrices::default(),
        ..capped(1.0, 0.0)
    };
    let model = MockCompletionModel::from_turns([search("1", "x")]);
    let server = search_server().await;
    let result = solve(&model, &server, refuse).await;
    assert_eq!(result.status, TaskStatus::Failed);
    assert_eq!(model.request_count(), 0);
    assert_eq!(searches(&server).await, 0);
}
