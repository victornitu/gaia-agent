//! Evaluation and submission against a mocked scoring API and a scripted
//! model. Nothing here touches the real API or a paid model.

use std::sync::Arc;
use std::time::Duration;

use gaia_agent::agent::{GaiaAgent, ModelHandle, TaskStatus};
use gaia_agent::config::{Limits, ModelConfig};
use gaia_agent::eval::runner::Evaluator;
use gaia_agent::eval::store::{RunStatus, RunStore, SubmissionState};
use gaia_agent::eval::submission::{self, SubmissionError};
use gaia_agent::eval::summarize;
use gaia_agent::gaia::{GaiaClient, Question};
use gaia_agent::net::SafeHttp;
use gaia_agent::redact::Redactor;
use gaia_agent::tools::Services;
use rig::completion::Usage;
use rig::test_utils::{MockCompletionModel, MockTurn};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CODE_URL: &str =
    "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main";

fn questions() -> Vec<Question> {
    vec![
        Question {
            task_id: "task-a".into(),
            question: "Question A?".into(),
            level: Some("1".into()),
            file_name: String::new(),
        },
        Question {
            task_id: "task-b".into(),
            question: "Sum the file.".into(),
            level: Some("1".into()),
            file_name: "numbers.csv".into(),
        },
        Question {
            task_id: "task-c".into(),
            question: "Question C?".into(),
            level: Some("1".into()),
            file_name: String::new(),
        },
    ]
}

async fn scoring_api() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/questions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(questions()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/task-b"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("n\n1\n2\n3\n", "text/csv"))
        .mount(&server)
        .await;
    server
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: RunStore,
    gaia: GaiaClient,
    model: MockCompletionModel,
    evaluator: Evaluator,
}

fn fixture(server: &MockServer, turns: Vec<MockTurn>, limits: Limits, priced: bool) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = RunStore::new(dir.path());
    let gaia = GaiaClient::new(server.uri(), Duration::from_secs(5), 1_000_000).expect("client");
    let model = MockCompletionModel::from_turns(turns);
    let mut handle = ModelHandle::custom(model.clone(), "anthropic/claude-sonnet-5-5");
    if priced {
        handle.spec = rig::catalog::Catalog::builtin()
            .resolve("anthropic/claude-sonnet-5-5")
            .ok()
            .map(|resolved| resolved.shared());
    }
    let services = Services {
        http: SafeHttp::new(Duration::from_secs(5), 1_000_000).expect("http"),
        search: None,
        transcriber: None,
        video: None,
        python: None,
        limits,
    };
    let config = ModelConfig {
        reference: "anthropic/claude-sonnet-5-5".into(),
        max_output_tokens: 1_024,
        temperature: None,
        reasoning_effort: None,
        prompt_cache: false,
        api_key: None,
    };
    let agent = Arc::new(GaiaAgent::new(
        handle,
        config,
        services,
        Redactor::default(),
    ));
    let evaluator = Evaluator {
        agent,
        gaia: gaia.clone(),
        store: store.clone(),
    };
    Fixture {
        _dir: dir,
        store,
        gaia,
        model,
        evaluator,
    }
}

fn limits() -> Limits {
    Limits {
        concurrency: 1,
        task_retries: 0,
        max_cost_usd_per_run: None,
        task_timeout: Duration::from_secs(30),
        ..Limits::default()
    }
}

#[tokio::test]
async fn evaluates_all_tasks_and_persists_results() {
    let server = scoring_api().await;
    let turns = vec![
        MockTurn::text("FINAL ANSWER: alpha"),
        MockTurn::tool_call("c1", "read_attachment", json!({})),
        MockTurn::text("The file sums to 6.\nFINAL ANSWER: 6"),
        MockTurn::text("FINAL ANSWER: gamma"),
    ];
    let f = fixture(&server, turns, limits(), false);
    let questions = f.gaia.questions().await.expect("questions");
    let manifest = f
        .store
        .create("mock", json!({}), questions, None)
        .expect("run");
    let finished = f
        .evaluator
        .run(&manifest.id, CancellationToken::new(), None)
        .await
        .expect("runs");
    assert_eq!(finished.status, RunStatus::Completed);

    let results = f.store.load_results(&manifest.id).expect("results");
    assert_eq!(results.len(), 3);
    let answers: Vec<_> = results
        .iter()
        .map(|result| result.answer.clone().unwrap_or_default())
        .collect();
    assert_eq!(answers, ["alpha", "6", "gamma"]);
    let with_file = &results[1];
    assert_eq!(
        with_file
            .attachment
            .as_ref()
            .map(|attachment| attachment.file_name.as_str()),
        Some("numbers.csv")
    );

    let summary = summarize(3, &results);
    assert_eq!(summary.answered, 3);
    assert!((summary.completion_rate - 1.0).abs() < f64::EPSILON);
    assert_eq!(
        summary.tool_reliability.get("read_attachment"),
        Some(&(1, 0))
    );
}

#[tokio::test]
async fn resume_runs_only_unfinished_and_failed_tasks() {
    let server = scoring_api().await;
    // Only two model replies: task-a is already done, task-b failed before.
    let turns = vec![
        MockTurn::text("FINAL ANSWER: b"),
        MockTurn::text("FINAL ANSWER: c"),
    ];
    let f = fixture(&server, turns, limits(), false);
    let manifest = f
        .store
        .create("mock", json!({}), questions(), None)
        .expect("run");

    let first = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: a"),
        MockTurn::error("boom"),
    ]);
    let earlier = fixture(
        &server,
        vec![],
        Limits {
            concurrency: 1,
            ..limits()
        },
        false,
    );
    let earlier_agent = GaiaAgent::new(
        ModelHandle::custom(first, "mock"),
        ModelConfig {
            reference: "mock".into(),
            max_output_tokens: 256,
            temperature: None,
            reasoning_effort: None,
            prompt_cache: false,
            api_key: None,
        },
        earlier.evaluator.agent.services.clone(),
        Redactor::default(),
    );
    let a = earlier_agent.solve(&questions()[0], None).await;
    let b = earlier_agent.solve(&questions()[2], None).await;
    assert_eq!(b.status, TaskStatus::Failed);
    f.store.save_result(&manifest.id, &a).expect("save");
    let mut failed_b = b.clone();
    failed_b.task_id = "task-b".into();
    f.store.save_result(&manifest.id, &failed_b).expect("save");
    f.store
        .set_status(&manifest.id, RunStatus::Running)
        .expect("status");
    assert_eq!(f.store.recover_interrupted().expect("recover").len(), 1);

    f.evaluator
        .run(&manifest.id, CancellationToken::new(), None)
        .await
        .expect("resumes");
    assert_eq!(f.model.request_count(), 2, "task-a was not re-run");
    let results = f.store.load_results(&manifest.id).expect("results");
    let answers: Vec<_> = results
        .iter()
        .map(|result| result.answer.clone().unwrap_or_default())
        .collect();
    assert_eq!(answers, ["a", "b", "c"]);
}

#[tokio::test]
async fn attachment_download_failures_are_recorded_per_task() {
    let server = MockServer::start().await;
    Mock::given(path("/files/task-b"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"detail": "missing"})))
        .mount(&server)
        .await;
    let f = fixture(
        &server,
        vec![MockTurn::text("FINAL ANSWER: x")],
        limits(),
        false,
    );
    let manifest = f
        .store
        .create("mock", json!({}), vec![questions()[1].clone()], None)
        .expect("run");
    f.evaluator
        .run(&manifest.id, CancellationToken::new(), None)
        .await
        .expect("runs");
    let result = f
        .store
        .load_result(&manifest.id, "task-b")
        .expect("load")
        .expect("saved");
    assert_eq!(result.status, TaskStatus::Failed);
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("404")),
        "{:?}",
        result.error
    );
    assert_eq!(
        f.model.request_count(),
        0,
        "no model call without the attachment"
    );
}

#[tokio::test]
async fn cancellation_stops_new_tasks() {
    let server = scoring_api().await;
    let f = fixture(
        &server,
        vec![MockTurn::text("FINAL ANSWER: a")],
        limits(),
        false,
    );
    let manifest = f
        .store
        .create("mock", json!({}), questions(), None)
        .expect("run");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let finished = f
        .evaluator
        .run(&manifest.id, cancel, None)
        .await
        .expect("runs");
    assert_eq!(finished.status, RunStatus::Cancelled);
    assert!(
        f.store
            .load_results(&manifest.id)
            .expect("results")
            .is_empty()
    );
    assert_eq!(f.model.request_count(), 0);
}

#[tokio::test]
async fn cost_budget_stops_the_run() {
    let server = scoring_api().await;
    let usage = Usage::new().input_tokens(100_000).output_tokens(10_000);
    let turns = vec![
        MockTurn::text("FINAL ANSWER: a").with_usage(usage),
        MockTurn::text("FINAL ANSWER: b"),
    ];
    let limits = Limits {
        max_cost_usd_per_run: Some(0.01),
        ..limits()
    };
    let f = fixture(&server, turns, limits, true);
    let manifest = f
        .store
        .create("mock", json!({}), questions(), None)
        .expect("run");
    let finished = f
        .evaluator
        .run(&manifest.id, CancellationToken::new(), None)
        .await
        .expect("runs");
    assert_eq!(finished.status, RunStatus::BudgetExhausted);
    let results = f.store.load_results(&manifest.id).expect("results");
    assert_eq!(results.len(), 1);
    let cost = results[0].estimated_cost_usd.expect("priced");
    // Sonnet 5.5 list price: $2/M input, $10/M output.
    assert!((cost - 0.3).abs() < 1e-9, "{cost}");
}

#[tokio::test]
async fn submission_payload_only_contains_answered_tasks() {
    let server = scoring_api().await;
    let turns = vec![
        MockTurn::text("FINAL ANSWER: alpha"),
        MockTurn::error("provider down"),
        MockTurn::text("FINAL ANSWER: gamma"),
    ];
    let f = fixture(&server, turns, limits(), false);
    let manifest = f
        .store
        .create(
            "mock",
            json!({}),
            vec![questions()[0].clone(), questions()[2].clone()],
            None,
        )
        .expect("run");
    f.evaluator
        .run(&manifest.id, CancellationToken::new(), None)
        .await
        .expect("runs");
    let results = f.store.load_results(&manifest.id).expect("results");
    let payload =
        submission::build(&manifest.questions, &results, "victornitu", CODE_URL).expect("valid");
    assert_eq!(
        payload.answers.len(),
        1,
        "the failed task is omitted: {payload:?}"
    );
    assert_eq!(payload.answers[0].task_id, "task-a");
    assert!(submission::build(&manifest.questions, &results, "bad name", CODE_URL).is_err());
    assert!(
        submission::build(&questions()[1..2], &results, "victornitu", CODE_URL).is_err(),
        "foreign task ids are refused"
    );
}

async fn submit_fixture(response: ResponseTemplate) -> (MockServer, Fixture, String) {
    let server = scoring_api().await;
    Mock::given(method("POST"))
        .and(path("/submit"))
        .respond_with(response)
        .mount(&server)
        .await;
    let f = fixture(
        &server,
        vec![MockTurn::text("FINAL ANSWER: alpha")],
        limits(),
        false,
    );
    let manifest = f
        .store
        .create("mock", json!({}), vec![questions()[0].clone()], None)
        .expect("run");
    f.evaluator
        .run(&manifest.id, CancellationToken::new(), None)
        .await
        .expect("runs");
    (server, f, manifest.id)
}

fn payload(f: &Fixture, run_id: &str) -> gaia_agent::gaia::Submission {
    let manifest = f.store.load_manifest(run_id).expect("manifest");
    let results = f.store.load_results(run_id).expect("results");
    submission::build(&manifest.questions, &results, "victornitu", CODE_URL).expect("payload")
}

#[tokio::test]
async fn successful_submission_is_recorded_and_not_repeated() {
    let score = json!({"username": "victornitu", "score": 100.0, "correct_count": 1, "total_attempted": 1, "message": "ok", "timestamp": "now"});
    let (server, f, run_id) = submit_fixture(ResponseTemplate::new(200).set_body_json(score)).await;
    let response = submission::submit(
        &f.store,
        &f.gaia,
        &run_id,
        payload(&f, &run_id),
        "test",
        false,
    )
    .await
    .expect("submitted");
    assert_eq!(response.correct_count, 1);
    let record = f
        .store
        .load_submission(&run_id)
        .expect("load")
        .expect("record");
    assert_eq!(record.state, SubmissionState::Succeeded);

    let again = submission::submit(
        &f.store,
        &f.gaia,
        &run_id,
        payload(&f, &run_id),
        "test",
        false,
    )
    .await;
    assert!(matches!(
        again,
        Err(SubmissionError::AlreadySubmitted { .. })
    ));
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/submit")
            .count(),
        1
    );
    let body: serde_json::Value = serde_json::from_slice(
        &requests
            .iter()
            .find(|request| request.url.path() == "/submit")
            .expect("submit")
            .body,
    )
    .expect("json");
    assert_eq!(body["answers"][0]["submitted_answer"], "alpha");
    assert_eq!(body["agent_code"], CODE_URL);
}

#[tokio::test]
async fn timed_out_submission_is_uncertain_and_blocks_retries() {
    let slow = ResponseTemplate::new(200).set_delay(Duration::from_secs(3));
    let (server, f, run_id) = submit_fixture(slow).await;
    let gaia = f
        .gaia
        .clone()
        .with_submit_timeout(Duration::from_millis(300));
    let outcome = submission::submit(
        &f.store,
        &gaia,
        &run_id,
        payload(&f, &run_id),
        "test",
        false,
    )
    .await;
    assert!(
        matches!(outcome, Err(SubmissionError::Uncertain(_))),
        "{outcome:?}"
    );
    assert_eq!(
        f.store
            .load_submission(&run_id)
            .expect("load")
            .expect("record")
            .state,
        SubmissionState::Uncertain
    );
    let again = submission::submit(
        &f.store,
        &gaia,
        &run_id,
        payload(&f, &run_id),
        "test",
        false,
    )
    .await;
    assert!(matches!(
        again,
        Err(SubmissionError::AlreadySubmitted { .. })
    ));
    let count = server
        .received_requests()
        .await
        .expect("recorded")
        .iter()
        .filter(|request| request.url.path() == "/submit")
        .count();
    assert_eq!(count, 1, "no automatic retry");
}

#[tokio::test]
async fn rejected_submission_can_be_retried() {
    let (_server, f, run_id) = submit_fixture(
        ResponseTemplate::new(422).set_body_json(json!({"detail": [{"msg": "bad"}]})),
    )
    .await;
    let outcome = submission::submit(
        &f.store,
        &f.gaia,
        &run_id,
        payload(&f, &run_id),
        "test",
        false,
    )
    .await;
    assert!(
        matches!(outcome, Err(SubmissionError::Rejected(_))),
        "{outcome:?}"
    );
    assert_eq!(
        f.store
            .load_submission(&run_id)
            .expect("load")
            .expect("record")
            .state,
        SubmissionState::Failed
    );
    let again = submission::submit(
        &f.store,
        &f.gaia,
        &run_id,
        payload(&f, &run_id),
        "test",
        false,
    )
    .await;
    assert!(
        matches!(again, Err(SubmissionError::Rejected(_))),
        "a failed submission does not block another attempt"
    );
}
