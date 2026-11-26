//! Regression tests for review finding P1-01: execution budgets must hold
//! across the whole task lifecycle (attempts, retries, back-off, forced
//! answer, cancellation). Scripted or mock-served models only; no cost.

mod common;

use std::time::{Duration, Instant};

use common::*;
use gaia_agent::agent::governor::TraceEvent;
use gaia_agent::agent::{TaskControl, TaskStatus};
use gaia_agent::config::{Limits, ServicePrices, UnknownCostPolicy};
use gaia_agent::integrity::IntegrityPolicy;
use gaia_agent::net::SafeHttp;
use gaia_agent::redact::Redactor;
use http::StatusCode;
use rig::completion::Usage;
use rig::test_utils::{MockCompletionModel, MockTurn};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn calc(id: &str, expression: &str) -> MockTurn {
    MockTurn::tool_call(
        id,
        "calculator",
        json!({"operation": "evaluate", "expression": expression}),
    )
}

fn overloaded() -> MockTurn {
    MockTurn::provider_response_error(StatusCode::SERVICE_UNAVAILABLE, "overloaded", "req-1")
}

fn public_http() -> SafeHttp {
    SafeHttp::new(Duration::from_secs(5), 100_000).expect("http")
}

fn budget_stops(trace: &[TraceEvent]) -> Vec<String> {
    trace
        .iter()
        .filter_map(|event| match event {
            TraceEvent::BudgetStop { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

/// Before: each attempt built a new governor, so after a transient error
/// the tool budget started from zero again (2 + 2 = 4 calls against a
/// limit of 3, demonstrated on the unfixed code once retries worked).
#[tokio::test]
async fn a_transient_failure_cannot_reset_the_tool_budget() {
    let model = MockCompletionModel::from_turns([
        calc("1", "1+1"),
        calc("2", "1+2"),
        overloaded(),
        calc("3", "1+3"),
        calc("4", "1+4"),
        MockTurn::text("FINAL ANSWER: 5"),
    ]);
    let limits = Limits {
        max_tool_calls: 3,
        task_retries: 1,
        ..mock_limits()
    };
    let result = scripted(&model, services(public_http(), None, limits))
        .solve(&question("t", "q"), None)
        .await;
    assert_eq!(result.attempts, 2, "{result:?}");
    assert_eq!(
        result.tool_calls, 3,
        "the task-wide budget holds across attempts"
    );
    assert_eq!(result.skipped_tool_calls, 1);
    assert_eq!(result.answer.as_deref(), Some("5"));
}

/// Token usage of a failed attempt counts against the task budget.
///
/// The cap is chosen so that a fresh attempt's first request (projected at
/// about 12.2k tokens including the forced-answer reserve) fits on its own,
/// but not on top of the 2.5k tokens attempt 1 already used. With a budget
/// that reset per attempt, attempt 2 would have been admitted.
#[tokio::test]
async fn a_transient_failure_cannot_reset_token_usage() {
    let used = Usage::new().input_tokens(2_000).output_tokens(500);
    let model = MockCompletionModel::from_turns([
        calc("1", "1+1").with_usage(used),
        overloaded(),
        // Attempt 2's research request is refused by the budget; this turn
        // answers the forced-answer request instead.
        MockTurn::text("FINAL ANSWER: 2")
            .with_usage(Usage::new().input_tokens(500).output_tokens(10)),
    ]);
    let limits = Limits {
        task_retries: 1,
        max_tokens_per_task: 13_500,
        ..mock_limits()
    };
    let result = scripted(&model, services(public_http(), None, limits))
        .solve(&question("t", "q"), None)
        .await;
    assert_eq!(result.attempts, 2, "{result:?}");
    assert_eq!(result.input_tokens, 2_500, "both attempts' usage is kept");
    let stops = budget_stops(&result.trace);
    assert!(
        stops
            .iter()
            .any(|stop| stop.contains("token budget: 2500 used")),
        "attempt 2 started with attempt 1's usage: {stops:?}"
    );
    assert_eq!(result.status, TaskStatus::AnsweredAfterLimit);
}

/// Before: every attempt had its own full timeout, plus back-off. Now one
/// absolute deadline covers everything, and a retry that cannot fit is not
/// started.
#[tokio::test]
async fn retries_cannot_exceed_the_task_deadline() {
    let model = MockCompletionModel::from_turns([overloaded(), overloaded(), overloaded()]);
    let limits = Limits {
        task_retries: 3,
        task_timeout: Duration::from_secs(4),
        ..mock_limits()
    };
    let started = Instant::now();
    let result = scripted(&model, services(public_http(), None, limits))
        .solve(&question("t", "q"), None)
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(result.status, TaskStatus::Failed);
    assert_eq!(result.attempts, 1);
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("no time left")),
        "{:?}",
        result.error
    );
    assert_eq!(
        result.accounting.requests_without_usage, 1,
        "the failed request's cost is unknown, not zero"
    );
}

/// The forced answer used to run outside the governor with its own
/// timeout. Now it must fit the remaining budget, or it is not made.
#[tokio::test]
async fn the_forced_answer_respects_the_remaining_budget() {
    let heavy = Usage::new().input_tokens(8_000).output_tokens(1_000);
    let model = MockCompletionModel::from_turns([
        calc("1", "1+1").with_usage(heavy),
        MockTurn::text("FINAL ANSWER: never requested"),
    ]);
    let limits = Limits {
        max_tokens_per_task: 13_000,
        ..mock_limits()
    };
    let result = scripted(&model, services(public_http(), None, limits))
        .solve(&question("t", "q"), None)
        .await;
    assert_eq!(result.status, TaskStatus::NoAnswer, "{result:?}");
    assert_eq!(
        model.request_count(),
        1,
        "no forced-answer request was sent"
    );
    assert_eq!(result.accounting.model_requests, 1);
    assert!(
        budget_stops(&result.trace)
            .iter()
            .any(|stop| stop.starts_with("no forced answer")),
        "{:?}",
        result.trace
    );
}

/// The model-call cap covers research and the forced answer together.
#[tokio::test]
async fn the_model_call_cap_includes_the_forced_answer() {
    // Research may use 2 of the 3 requests; the third is kept for the
    // forced answer, which is the third scripted reply.
    let model = MockCompletionModel::from_turns([
        calc("1", "1+1"),
        calc("2", "1+2"),
        MockTurn::text("FINAL ANSWER: 4"),
        MockTurn::text("FINAL ANSWER: unreachable"),
    ]);
    let limits = Limits {
        max_model_calls: 3,
        ..mock_limits()
    };
    let result = scripted(&model, services(public_http(), None, limits))
        .solve(&question("t", "q"), None)
        .await;
    assert_eq!(model.request_count(), 3, "{result:?}");
    assert_eq!(result.accounting.model_requests, 3);
    assert_eq!(result.status, TaskStatus::AnsweredAfterLimit);
}

/// Secondary services are counted per attempt, capped, and priced only
/// with an operator-supplied estimate.
#[tokio::test]
async fn secondary_service_calls_are_metered_and_priced() {
    let search = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
            {"title": "Rust", "url": "https://www.rust-lang.org/", "content": "A language"}
        ]})))
        .mount(&search)
        .await;
    let model = MockCompletionModel::from_turns([
        MockTurn::tool_call("1", "web_search", json!({"query": "rust language"})),
        MockTurn::tool_call("2", "web_search", json!({"query": "rust release date"})),
        MockTurn::text("FINAL ANSWER: Rust"),
    ]);
    let http = private_http(IntegrityPolicy::default());
    let limits = Limits {
        max_search_calls: 1,
        service_prices: ServicePrices {
            search: Some(0.02),
            ..ServicePrices::default()
        },
        ..mock_limits()
    };
    let result = scripted(
        &model,
        services(http.clone(), Some(tavily(&search, http)), limits),
    )
    .solve(&question("t", "q"), None)
    .await;
    assert_eq!(result.accounting.service_calls.search, 1);
    assert_eq!(result.accounting.service_cost_usd, Some(0.02));
    assert_eq!(
        search.received_requests().await.unwrap_or_default().len(),
        1
    );
    assert!(result.trace.iter().any(|event| matches!(
        event,
        TraceEvent::PolicyDenied { name, reason, .. } if name == "web_search" && reason.contains("budget")
    )));
    // The scripted model has no price, so the estimate is incomplete.
    assert!(!result.accounting.complete);
}

/// With a cost cap and the default policy, an unpriced model is not used.
#[tokio::test]
async fn unknown_prices_are_refused_by_default() {
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: x")]);
    let limits = Limits {
        unknown_cost: UnknownCostPolicy::Refuse,
        ..mock_limits()
    };
    let result = scripted(&model, services(public_http(), None, limits))
        .solve(&question("t", "q"), None)
        .await;
    assert_eq!(result.status, TaskStatus::Failed);
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("cannot be estimated")),
        "{:?}",
        result.error
    );
    assert_eq!(model.request_count(), 0);
}

/// A priced model whose response carries no usage: under `refuse`, no
/// further request is made, and the gap is recorded.
#[tokio::test]
async fn a_response_without_usage_stops_spending_under_refuse() {
    let model =
        MockCompletionModel::from_turns([calc("1", "1+1"), MockTurn::text("FINAL ANSWER: 2")]);
    let limits = Limits {
        unknown_cost: UnknownCostPolicy::Refuse,
        ..mock_limits()
    };
    let result = agent_with(
        priced(&model),
        services(public_http(), None, limits),
        Redactor::default(),
    )
    .solve(&question("t", "q"), None)
    .await;
    assert_eq!(model.request_count(), 1, "{result:?}");
    assert_eq!(result.accounting.requests_without_usage, 1);
    assert!(!result.accounting.complete);
    assert_eq!(result.status, TaskStatus::NoAnswer);
}

/// Real wire format and catalog prices against a mock provider: the
/// recorded cost is computed from the reported usage.
#[tokio::test]
async fn reported_usage_is_priced_from_the_catalog() {
    let server = anthropic_server(
        anthropic_text("Evidence.\nFINAL ANSWER: 7", 1_000, 100),
        Duration::ZERO,
    )
    .await;
    let limits = Limits {
        unknown_cost: UnknownCostPolicy::Refuse,
        ..mock_limits()
    };
    let result = agent_with(
        anthropic_at(&server),
        services(public_http(), None, limits),
        Redactor::default(),
    )
    .solve(&question("t", "q"), None)
    .await;
    assert_eq!(result.answer.as_deref(), Some("7"), "{result:?}");
    // $2/M input, $10/M output.
    let cost = result.accounting.model_cost_usd.expect("priced");
    assert!((cost - 0.003).abs() < 1e-9, "{cost}");
    assert!(result.accounting.complete);
}

/// An operator abort while a model request is in flight: the task ends
/// promptly, is marked cancelled, and the request is counted as possibly
/// billed rather than free.
#[tokio::test]
async fn an_abort_during_a_model_request_records_uncertain_usage() {
    let server = anthropic_server(
        anthropic_text("FINAL ANSWER: late", 10, 10),
        Duration::from_secs(10),
    )
    .await;
    let agent = agent_with(
        anthropic_at(&server),
        services(public_http(), None, mock_limits()),
        Redactor::default(),
    );
    let control = TaskControl::new(Duration::from_secs(30));
    let abort = control.abort.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        abort.cancel();
    });
    let started = Instant::now();
    let result = agent.solve_with(&question("t", "q"), None, control).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(result.status, TaskStatus::Cancelled);
    assert_eq!(result.accounting.model_requests, 1);
    assert_eq!(result.accounting.requests_without_usage, 1);
    assert!(
        result
            .trace
            .iter()
            .any(|event| matches!(event, TraceEvent::UsageUnknown { .. }))
    );
    assert!(
        result
            .trace
            .iter()
            .any(|event| matches!(event, TraceEvent::Cancelled { .. }))
    );
}
