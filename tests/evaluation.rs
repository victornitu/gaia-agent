//! Evaluation runs, persistence, resume, cancellation and submission,
//! against mocked scoring APIs and scripted or mock-served models. Nothing
//! here touches the real scoring API or a paid model.
//!
//! Regression tests for review findings P1-01 (run-level spend), P1-04
//! (submission acquisition), P2-01 (experiment identity), P2-02
//! (persistence failures), P2-04 (cancellation) and P2-05 (score metrics).

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use gaia_agent::agent::governor::TraceEvent;
use gaia_agent::agent::{ModelHandle, TaskStatus};
use gaia_agent::config::{Limits, UnknownCostPolicy};
use gaia_agent::eval::runner::{EvalError, Evaluator, Progress, ProgressSink, RunControl};
use gaia_agent::eval::store::{RunStatus, RunStore, StoreError, SubmissionRecord, SubmissionState};
use gaia_agent::eval::submission::{self, Approval, SubmissionError};
use gaia_agent::eval::{score_report, summarize, summarize_with_attempts};
use gaia_agent::gaia::{GaiaClient, Question, ScoreResponse};
use gaia_agent::integrity::IntegrityPolicy;
use gaia_agent::net::SafeHttp;
use gaia_agent::redact::Redactor;
use gaia_agent::tools::Services;
use rig::completion::Usage;
use rig::test_utils::{MockCompletionModel, MockTurn};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CODE_URL: &str =
    "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main";
const USER: &str = "victornitu";

fn questions() -> Vec<Question> {
    vec![
        question("task-a", "Question A?"),
        Question {
            file_name: "numbers.csv".into(),
            ..question("task-b", "Sum the file.")
        },
        question("task-c", "Question C?"),
    ]
}

fn no_attachments() -> Vec<Question> {
    vec![
        question("task-a", "Question A?"),
        question("task-c", "Question C?"),
        question("task-d", "Question D?"),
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

fn limits() -> Limits {
    Limits {
        concurrency: 1,
        task_retries: 0,
        max_cost_usd_per_run: None,
        task_timeout: Duration::from_secs(30),
        unknown_cost: UnknownCostPolicy::Allow,
        ..Limits::default()
    }
}

struct Fixture {
    dir: Arc<tempfile::TempDir>,
    store: RunStore,
    gaia: GaiaClient,
    evaluator: Evaluator,
}

fn evaluator_for(
    dir: &Arc<tempfile::TempDir>,
    server: &MockServer,
    handle: ModelHandle,
    services: Services,
) -> Fixture {
    let store = RunStore::new(dir.path());
    let gaia = GaiaClient::new(server.uri(), Duration::from_secs(5), 1_000_000)
        .expect("client")
        .with_submit_timeout(Duration::from_millis(500));
    let mut evaluator = Evaluator::new(
        Arc::new(agent_with(handle, services, Redactor::default())),
        gaia.clone(),
        store.clone(),
    );
    // Development builds are often from an uncommitted tree; the source
    // rule has its own test below.
    evaluator.allow_source_change = true;
    Fixture {
        dir: dir.clone(),
        store,
        gaia,
        evaluator,
    }
}

fn public_services(limits: Limits) -> Services {
    services(
        SafeHttp::new(Duration::from_secs(5), 1_000_000).expect("http"),
        None,
        limits,
    )
}

fn fixture(server: &MockServer, model: &MockCompletionModel, limits: Limits) -> Fixture {
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    evaluator_for(
        &dir,
        server,
        ModelHandle::custom(model.clone(), SONNET),
        public_services(limits),
    )
}

fn create(f: &Fixture, questions: Vec<Question>) -> String {
    f.store
        .create("mock", json!({}), questions, None)
        .expect("run")
        .id
}

async fn run(f: &Fixture, run_id: &str) -> Result<gaia_agent::eval::store::RunManifest, EvalError> {
    f.evaluator.run(run_id, RunControl::default(), None).await
}

// ------------------------------------------------------------ evaluation

#[tokio::test]
async fn evaluates_all_tasks_and_persists_results_and_identity() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: alpha"),
        MockTurn::tool_call("c1", "read_attachment", json!({})),
        MockTurn::text("The file sums to 6.\nFINAL ANSWER: 6"),
        MockTurn::text("FINAL ANSWER: gamma"),
    ]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, f.gaia.questions().await.expect("questions"));
    let finished = run(&f, &run_id).await.expect("runs");
    assert_eq!(finished.status, RunStatus::Completed);
    let experiment = finished
        .experiment
        .expect("identity recorded on first execution");
    assert_eq!(experiment.fingerprint, f.evaluator.experiment.fingerprint);
    assert_eq!(experiment.rig_version, "0.47.1");

    let results = f.store.load_results(&run_id).expect("results");
    let answers: Vec<_> = results
        .iter()
        .map(|result| result.answer.clone().unwrap_or_default())
        .collect();
    assert_eq!(answers, ["alpha", "6", "gamma"]);
    assert_eq!(
        f.store
            .load_attempts(&run_id, "task-b")
            .expect("attempts")
            .len(),
        1
    );
    let summary = summarize(3, &results);
    assert_eq!(summary.answered, 3);
    assert_eq!(
        summary.tool_reliability.get("read_attachment"),
        Some(&(1, 0))
    );
}

#[tokio::test]
async fn attachment_download_failures_are_recorded_per_task() {
    let server = MockServer::start().await;
    Mock::given(path("/files/task-b"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"detail": "missing"})))
        .mount(&server)
        .await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: x")]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![questions()[1].clone()]);
    run(&f, &run_id).await.expect("runs");
    let result = f
        .store
        .load_result(&run_id, "task-b")
        .expect("load")
        .expect("saved");
    assert_eq!(result.status, TaskStatus::Failed);
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("404"))
    );
    assert_eq!(
        model.request_count(),
        0,
        "no model call without the attachment"
    );
}

/// P2-01 and P1-01: a resume re-runs only what failed, keeps every
/// attempt, and spend includes the failed attempts.
#[tokio::test]
async fn resume_reruns_failures_and_keeps_attempt_history_and_spend() {
    let server = scoring_api().await;
    let usage = |input| Usage::new().input_tokens(input).output_tokens(1_000);
    let first = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: a").with_usage(usage(10_000)),
        MockTurn::tool_call(
            "1",
            "calculator",
            json!({"operation": "evaluate", "expression": "1+1"}),
        )
        .with_usage(usage(20_000)),
        MockTurn::error("boom"),
        MockTurn::text("FINAL ANSWER: d").with_usage(usage(10_000)),
    ]);
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    let f1 = evaluator_for(&dir, &server, priced(&first), public_services(limits()));
    let run_id = create(&f1, no_attachments());
    let manifest = run(&f1, &run_id).await.expect("runs");
    assert_eq!(
        manifest.status,
        RunStatus::Completed,
        "every task has a terminal result"
    );
    let failed = f1
        .store
        .load_result(&run_id, "task-c")
        .expect("load")
        .expect("saved");
    assert_eq!(failed.status, TaskStatus::Failed);
    // Its reported usage plus the projection of the request that failed
    // without reporting any (R2-P1-01: unreported usage is charged).
    let failed_cost = failed.accounting.charged_usd();
    assert!(
        failed.accounting.unreported_cost_usd > 0.0,
        "the failed request is charged at its projection: {failed:?}"
    );
    assert!(
        failed_cost > failed.estimated_cost_usd.expect("priced"),
        "the failed attempt cost money: {failed:?}"
    );

    let second = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: c").with_usage(usage(10_000))
    ]);
    let f2 = evaluator_for(&dir, &server, priced(&second), public_services(limits()));
    run(&f2, &run_id).await.expect("resumes");
    assert_eq!(second.request_count(), 1, "only the failed task re-ran");

    let attempts = f2.store.load_attempts(&run_id, "task-c").expect("attempts");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, TaskStatus::Failed);
    assert_eq!(attempts[1].status, TaskStatus::Answered);
    assert_eq!(attempts[1].run_attempt, 2);
    let results = f2.store.load_results(&run_id).expect("results");
    let all = f2.store.load_all_attempts(&run_id).expect("all");
    let summary = summarize_with_attempts(3, Some(20), &results, &all);
    let effective_only = summarize(3, &results).estimated_cost_usd;
    assert!(
        (summary.estimated_cost_usd - (effective_only + failed_cost)).abs() < 1e-9,
        "spend includes the failed attempt"
    );
    assert_eq!(summary.benchmark_coverage, Some(3.0 / 20.0));
}

/// P2-02: a result that cannot be saved stops the run; it is not reported
/// as completed, and no further (billable) task starts.
#[tokio::test]
async fn a_storage_failure_stops_the_run_and_is_surfaced() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: a"),
        MockTurn::text("FINAL ANSWER: c"),
        MockTurn::text("FINAL ANSWER: d"),
    ]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, no_attachments());
    f.store.faults().arm("attempt-record");

    let error = run(&f, &run_id)
        .await
        .expect_err("storage failure is an error");
    assert!(matches!(error, EvalError::Storage { .. }), "{error}");
    assert_eq!(
        model.request_count(),
        1,
        "no new task started after the failure"
    );
    let manifest = f.store.load_manifest(&run_id).expect("manifest");
    assert_eq!(manifest.status, RunStatus::StorageFailed);
    assert!(manifest.note.is_some());

    // Fix the storage; the run is resumable and redoes the lost task. The
    // attempt whose result was lost is kept as interrupted and charged.
    f.store.faults().disarm("attempt-record");
    let manifest = run(&f, &run_id).await.expect("resumes");
    assert_eq!(manifest.status, RunStatus::Completed);
    assert_eq!(f.store.load_results(&run_id).expect("results").len(), 3);
    let history = f.store.load_all_attempts(&run_id).expect("history");
    assert_eq!(history.len(), 4, "{history:?}");
    assert_eq!(
        history
            .iter()
            .filter(|attempt| attempt.status == TaskStatus::Interrupted)
            .count(),
        1
    );
}

/// R2-P2-04: an unreadable attempt directory is not an empty one. Nothing
/// runs, because the run's history and spend cannot be established.
#[tokio::test]
async fn an_unreadable_attempt_directory_stops_the_run_before_any_work() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: a")]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![question("task-a", "q")]);
    let attempts = f.store.root().join(&run_id).join("attempts");
    std::fs::remove_dir_all(&attempts).expect("remove");
    std::fs::write(&attempts, b"not a directory").expect("block");
    let error = run(&f, &run_id).await.expect_err("refused");
    assert!(
        matches!(error, EvalError::Store(StoreError::Io(_))),
        "{error}"
    );
    assert_eq!(model.request_count(), 0);
    // The same through fault injection, for platforms where the file trick
    // behaves differently.
    std::fs::remove_file(&attempts).expect("unblock");
    f.store.faults().arm("list-attempts");
    assert!(run(&f, &run_id).await.is_err());
    assert!(f.store.load_attempts(&run_id, "task-a").is_err());
    assert_eq!(model.request_count(), 0);
}

#[tokio::test]
async fn corrupt_records_are_errors_not_missing_results() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: a")]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![question("task-a", "q")]);
    let attempt = f
        .store
        .root()
        .join(&run_id)
        .join("attempts")
        .join("task-a.1.json");
    std::fs::write(&attempt, b"{ truncated").expect("write");
    let error = run(&f, &run_id).await.expect_err("refused");
    assert!(
        matches!(error, EvalError::Store(StoreError::Corrupt { .. })),
        "{error}"
    );
    assert_eq!(
        model.request_count(),
        0,
        "a corrupt result is not silently re-run"
    );
}

// ------------------------------------------------------------ cost admission

/// P1-01 and R2-P2-01: tasks reserve their ceiling before starting, and a
/// task that does not fit beside a running one waits for it to settle
/// instead of ending the run. Here the $1.5 run cap fits one $1 reservation
/// at a time, and every task costs a fraction of a cent, so all three run,
/// one after the other.
#[tokio::test]
async fn reservations_serialize_tasks_and_waiting_is_not_exhaustion() {
    let server = scoring_api().await;
    let usage = Usage::new().input_tokens(1_000).output_tokens(100);
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: a").with_usage(usage),
        MockTurn::text("FINAL ANSWER: c").with_usage(usage),
        MockTurn::text("FINAL ANSWER: d").with_usage(usage),
    ]);
    let limits = Limits {
        concurrency: 2,
        max_cost_usd_per_task: Some(1.0),
        max_cost_usd_per_run: Some(1.5),
        ..limits()
    };
    let f = fixture(&server, &model, limits);
    let f = Fixture {
        evaluator: Evaluator::new(
            Arc::new(agent_with(
                priced(&model),
                public_services(f.evaluator.agent.limits().clone()),
                Redactor::default(),
            )),
            f.gaia.clone(),
            f.store.clone(),
        ),
        ..f
    };
    let run_id = create(&f, no_attachments());
    let (running, peak) = (
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
    let sink: ProgressSink = {
        let (running, peak) = (running.clone(), peak.clone());
        Arc::new(move |event| match event {
            Progress::TaskStarted { .. } => {
                let now = running.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
            }
            Progress::TaskFinished { .. } => {
                running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        })
    };
    let manifest = f
        .evaluator
        .run(&run_id, RunControl::default(), Some(sink))
        .await
        .expect("runs");
    assert_eq!(manifest.status, RunStatus::Completed, "{:?}", manifest.note);
    assert_eq!(model.request_count(), 3);
    assert_eq!(
        peak.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the second $1 reservation never fit beside the first"
    );
    assert_eq!(f.store.load_results(&run_id).expect("results").len(), 3);
}

/// P1-01: a resume starts from the spend already recorded.
#[tokio::test]
async fn resuming_preserves_previous_spend() {
    let server = scoring_api().await;
    // $2/M x 300k + $10/M x 1k = $0.61
    let usage = Usage::new().input_tokens(300_000).output_tokens(1_000);
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: a").with_usage(usage),
        MockTurn::text("FINAL ANSWER: c").with_usage(usage),
    ]);
    let limits = Limits {
        max_cost_usd_per_task: Some(1.0),
        max_cost_usd_per_run: Some(1.5),
        max_tokens_per_task: 1_000_000,
        ..limits()
    };
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    let f = evaluator_for(
        &dir,
        &server,
        priced(&model),
        public_services(limits.clone()),
    );
    let run_id = create(&f, no_attachments());
    let manifest = run(&f, &run_id).await.expect("runs");
    // First task: $0.61 spent; second needs 0.61 + 1.0 > 1.5.
    assert_eq!(manifest.status, RunStatus::BudgetExhausted);
    assert_eq!(model.request_count(), 1);
    let again =
        MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: c").with_usage(usage)]);
    let resumed = evaluator_for(&dir, &server, priced(&again), public_services(limits));
    let manifest = run(&resumed, &run_id).await.expect("resumes");
    assert_eq!(manifest.status, RunStatus::BudgetExhausted);
    assert_eq!(
        again.request_count(),
        0,
        "the resume knew $0.61 was already spent"
    );
}

#[tokio::test]
async fn unknown_prices_refuse_the_run_under_the_default_policy() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: a")]);
    let f = fixture(
        &server,
        &model,
        Limits {
            unknown_cost: UnknownCostPolicy::Refuse,
            max_cost_usd_per_run: Some(5.0),
            ..limits()
        },
    );
    let run_id = create(&f, vec![question("task-a", "q")]);
    let error = run(&f, &run_id).await.expect_err("refused");
    assert!(matches!(error, EvalError::CostPolicy(_)), "{error}");
    assert_eq!(model.request_count(), 0);
    assert_eq!(
        f.store.load_manifest(&run_id).expect("manifest").status,
        RunStatus::Created
    );
}

// ------------------------------------------------------------ experiment identity

#[tokio::test]
async fn resume_refuses_a_different_model_prompt_or_toolset() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: a")]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![question("task-a", "q"), question("task-c", "q")]);
    run(&f, &run_id).await.expect("runs");
    f.store
        .update_manifest(&run_id, |manifest| manifest.status = RunStatus::Cancelled)
        .expect("status");

    // A different model.
    let other = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: c")]);
    let different_model = evaluator_for(
        &f.dir,
        &server,
        ModelHandle::custom(other.clone(), "openai/gpt-5.5"),
        public_services(limits()),
    );
    match run(&different_model, &run_id).await {
        Err(EvalError::IncompatibleExperiment { differences, .. }) => {
            assert!(differences.contains(&"model".to_owned()), "{differences:?}")
        }
        other => panic!("expected refusal, got {other:?}"),
    }

    // A different tool set (web search enabled).
    let search = MockServer::start().await;
    let http = private_http(IntegrityPolicy::default());
    let with_search = evaluator_for(
        &f.dir,
        &server,
        ModelHandle::custom(other.clone(), SONNET),
        services(http.clone(), Some(tavily(&search, http)), limits()),
    );
    match run(&with_search, &run_id).await {
        Err(EvalError::IncompatibleExperiment { differences, .. }) => {
            assert!(differences.contains(&"tools".to_owned()), "{differences:?}")
        }
        other => panic!("expected refusal, got {other:?}"),
    }

    // A different prompt (simulated on the record: the binary's prompts
    // are constants).
    f.store
        .update_manifest(&run_id, |manifest| {
            let experiment = manifest.experiment.as_mut().expect("recorded");
            experiment.prompt_sha256 = "0".repeat(64);
            experiment.fingerprint = "f".repeat(64);
        })
        .expect("edit");
    match run(&f, &run_id).await {
        Err(EvalError::IncompatibleExperiment { differences, .. }) => {
            assert_eq!(differences, ["prompts"])
        }
        other => panic!("expected refusal, got {other:?}"),
    }
    assert_eq!(
        other.request_count(),
        0,
        "nothing ran under a mixed configuration"
    );
}

#[tokio::test]
async fn rotating_a_credential_neither_changes_nor_exposes_the_identity() {
    let server = scoring_api().await;
    let search = MockServer::start().await;
    let model = MockCompletionModel::from_turns([]);
    let with_key = |key: &str| {
        let http = private_http(IntegrityPolicy::default());
        let client = gaia_agent::services::SearchClient::new(
            gaia_agent::config::SearchConfig {
                provider: gaia_agent::config::SearchProvider::Tavily,
                api_key: gaia_agent::config::Secret::new(key),
            },
            http.clone(),
        )
        .with_base_url(search.uri());
        let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
        evaluator_for(
            &dir,
            &server,
            ModelHandle::custom(model.clone(), SONNET),
            services(http, Some(client), limits()),
        )
    };
    let first = with_key("tvly-synthetic-first-key-1111");
    let second = with_key("tvly-synthetic-second-key-2222");
    assert_eq!(
        first.evaluator.experiment.fingerprint,
        second.evaluator.experiment.fingerprint
    );
    let recorded = serde_json::to_string(&first.evaluator.experiment).expect("json");
    assert!(!recorded.contains("tvly-synthetic"), "{recorded}");
}

#[tokio::test]
async fn a_source_change_needs_explicit_permission_and_is_recorded() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: a"),
        MockTurn::text("FINAL ANSWER: c"),
    ]);
    let mut f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![question("task-a", "q"), question("task-c", "q")]);
    run(&f, &run_id).await.expect("runs");
    f.store
        .update_manifest(&run_id, |manifest| {
            manifest
                .experiment
                .as_mut()
                .expect("recorded")
                .source_sha256 = "0".repeat(64);
        })
        .expect("edit");
    f.evaluator.allow_source_change = false;
    assert!(matches!(
        run(&f, &run_id).await,
        Err(EvalError::SourceChanged { .. })
    ));
    f.evaluator.allow_source_change = true;
    let manifest = run(&f, &run_id).await.expect("allowed");
    assert_eq!(manifest.resumes.len(), 1);
    assert!(manifest.resumes[0].source_change_allowed);
}

// ------------------------------------------------------------ cancellation

#[tokio::test]
async fn stop_before_the_run_starts_runs_nothing() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: a")]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, no_attachments());
    let control = RunControl::default();
    control.stop.cancel();
    let manifest = f.evaluator.run(&run_id, control, None).await.expect("runs");
    assert_eq!(manifest.status, RunStatus::Cancelled);
    assert!(f.store.load_results(&run_id).expect("results").is_empty());
    assert_eq!(model.request_count(), 0);
}

#[tokio::test]
async fn stop_between_tasks_lets_the_running_task_finish() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: a"),
        MockTurn::text("FINAL ANSWER: c"),
        MockTurn::text("FINAL ANSWER: d"),
    ]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, no_attachments());
    let control = RunControl::default();
    let stop = control.stop.clone();
    let sink: ProgressSink = Arc::new(move |event| {
        if matches!(event, Progress::TaskFinished { .. }) {
            stop.cancel();
        }
    });
    let manifest = f
        .evaluator
        .run(&run_id, control, Some(sink))
        .await
        .expect("runs");
    assert_eq!(manifest.status, RunStatus::Cancelled);
    let results = f.store.load_results(&run_id).expect("results");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, TaskStatus::Answered);
    // The rest is resumable.
    let manifest = run(&f, &run_id).await.expect("resumes");
    assert_eq!(manifest.status, RunStatus::Completed);
    assert_eq!(model.request_count(), 3);
}

/// Abort while model requests are in flight, with two tasks running: both
/// are saved as cancelled with their requests counted as unknown cost.
#[tokio::test]
async fn abort_during_pending_model_requests_saves_both_tasks() {
    let server = scoring_api().await;
    let provider = anthropic_server(
        anthropic_text("FINAL ANSWER: late", 10, 10),
        Duration::from_secs(10),
    )
    .await;
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    let f = evaluator_for(
        &dir,
        &server,
        anthropic_at(&provider),
        public_services(Limits {
            concurrency: 2,
            ..limits()
        }),
    );
    let run_id = create(&f, vec![question("task-a", "q"), question("task-c", "q")]);
    let control = RunControl::default();
    let abort = control.abort.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        abort.cancel();
    });
    let started = Instant::now();
    let manifest = f.evaluator.run(&run_id, control, None).await.expect("runs");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(manifest.status, RunStatus::Aborted);
    let results = f.store.load_results(&run_id).expect("results");
    assert_eq!(results.len(), 2);
    for result in &results {
        assert_eq!(result.status, TaskStatus::Cancelled);
        assert_eq!(result.accounting.requests_without_usage, 1);
    }
    let summary = summarize(2, &results);
    assert!(
        !summary.cost_complete,
        "possibly billed requests make the estimate incomplete"
    );
}

/// Abort while a tool is running: the tool call is on record, its result
/// never arrived, and the task is saved as cancelled.
#[tokio::test]
async fn abort_during_a_tool_call_saves_the_partial_trace() {
    let server = scoring_api().await;
    let pages = MockServer::start().await;
    Mock::given(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("late")
                .set_delay(Duration::from_secs(10)),
        )
        .mount(&pages)
        .await;
    let model = MockCompletionModel::from_turns([
        MockTurn::tool_call(
            "1",
            "fetch_url",
            json!({"url": format!("{}/slow", pages.uri())}),
        ),
        MockTurn::text("FINAL ANSWER: never"),
    ]);
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    let f = evaluator_for(
        &dir,
        &server,
        ModelHandle::custom(model.clone(), SONNET),
        services(private_http(IntegrityPolicy::default()), None, limits()),
    );
    let run_id = create(&f, vec![question("task-a", "q")]);
    let control = RunControl::default();
    let abort = control.abort.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        abort.cancel();
    });
    f.evaluator.run(&run_id, control, None).await.expect("runs");
    let result = f
        .store
        .load_result(&run_id, "task-a")
        .expect("load")
        .expect("saved");
    assert_eq!(result.status, TaskStatus::Cancelled);
    assert!(
        result
            .trace
            .iter()
            .any(|event| matches!(event, TraceEvent::ToolCall { name, .. } if name == "fetch_url"))
    );
    assert!(
        !result
            .trace
            .iter()
            .any(|event| matches!(event, TraceEvent::ToolResult { .. }))
    );
    assert_eq!(model.request_count(), 1);
}

// ------------------------------------------------------------ submission

const SCORE: &str = r#"{"username": "victornitu", "score": 5.0, "correct_count": 1, "total_attempted": 1, "message": "ok", "timestamp": "now"}"#;

async fn submittable(response: ResponseTemplate) -> (MockServer, Fixture, String) {
    let server = scoring_api().await;
    Mock::given(method("POST"))
        .and(path("/submit"))
        .respond_with(response)
        .mount(&server)
        .await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: alpha")]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![questions()[0].clone()]);
    run(&f, &run_id).await.expect("runs");
    (server, f, run_id)
}

/// A fresh approval of the run as it is now: an acknowledgement is scoped
/// to the next attempt of the current history, as a review would show it.
fn approve(f: &Fixture, run_id: &str, override_of: Option<u32>) -> Approval {
    let candidate = submission::prepare(&f.store, run_id, USER, CODE_URL).expect("candidate");
    let history = f.store.load_submissions(run_id).expect("history");
    Approval {
        candidate_sha256: candidate.short_digest().to_owned(),
        typed_username: USER.to_owned(),
        override_of,
        attempt: override_of.map(|_| submission::next_attempt(&history)),
    }
}

async fn send(
    f: &Fixture,
    run_id: &str,
    approval: &Approval,
) -> Result<ScoreResponse, SubmissionError> {
    submission::submit(&f.store, &f.gaia, run_id, USER, CODE_URL, approval, "test").await
}

async fn posts(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .count()
}

#[tokio::test]
async fn the_payload_only_contains_answered_tasks() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([
        MockTurn::text("FINAL ANSWER: alpha"),
        MockTurn::error("provider down"),
    ]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![questions()[0].clone(), questions()[2].clone()]);
    run(&f, &run_id).await.expect("runs");
    let manifest = f.store.load_manifest(&run_id).expect("manifest");
    let results = f.store.load_results(&run_id).expect("results");
    let payload = submission::build(&manifest.questions, &results, USER, CODE_URL).expect("valid");
    assert_eq!(payload.answers.len(), 1);
    assert_eq!(payload.answers[0].task_id, "task-a");
    assert!(submission::build(&manifest.questions, &results, "bad name", CODE_URL).is_err());
    assert!(submission::build(&questions()[1..2], &results, USER, CODE_URL).is_err());
}

#[tokio::test]
async fn a_successful_submission_is_recorded_and_not_repeated_without_override() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let response = send(&f, &run_id, &approve(&f, &run_id, None))
        .await
        .expect("submitted");
    assert_eq!(response.correct_count, 1);
    let record = f
        .store
        .load_submission(&run_id)
        .expect("load")
        .expect("record");
    assert_eq!(record.state, SubmissionState::Succeeded);
    assert_eq!(record.sequence, 1);
    assert!(record.candidate_sha256.len() == 64);

    let again = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(
        matches!(
            again,
            Err(SubmissionError::AlreadySubmitted { sequence: 1, .. })
        ),
        "{again:?}"
    );
    assert_eq!(posts(&server).await, 1);
    // The explicit exceptional path, acknowledging attempt 1.
    send(&f, &run_id, &approve(&f, &run_id, Some(1)))
        .await
        .expect("override");
    assert_eq!(posts(&server).await, 2);
    let history = f.store.load_submissions(&run_id).expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].override_of, Some(1));
}

/// P1-04: many simultaneous submitters (some through a second store
/// instance, standing in for another process) produce at most one POST.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn simultaneous_submissions_produce_at_most_one_post() {
    let (server, f, run_id) = submittable(
        ResponseTemplate::new(200)
            .set_body_raw(SCORE, "application/json")
            .set_delay(Duration::from_millis(300)),
    )
    .await;
    let approval = approve(&f, &run_id, None);
    let mut handles = Vec::new();
    for index in 0..8 {
        let store = if index % 2 == 0 {
            f.store.clone()
        } else {
            RunStore::new(f.dir.path())
        };
        let (gaia, run_id, approval) = (f.gaia.clone(), run_id.clone(), approval.clone());
        handles.push(tokio::spawn(async move {
            submission::submit(&store, &gaia, &run_id, USER, CODE_URL, &approval, "racer").await
        }));
    }
    let mut succeeded = 0;
    for handle in handles {
        match handle.await.expect("joins") {
            Ok(_) => succeeded += 1,
            Err(
                SubmissionError::Store(StoreError::Busy(_))
                | SubmissionError::AlreadySubmitted { .. },
            ) => {}
            Err(other) => panic!("unexpected: {other}"),
        }
    }
    assert_eq!(succeeded, 1);
    assert_eq!(posts(&server).await, 1);
    assert_eq!(f.store.load_submissions(&run_id).expect("history").len(), 1);
}

/// Approval is bound to the candidate: if an answer changes after review,
/// the reviewed digest no longer matches and nothing is sent.
#[tokio::test]
async fn a_changed_answer_invalidates_the_approval() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let approval = approve(&f, &run_id, None);
    let mut result = f
        .store
        .load_result(&run_id, "task-a")
        .expect("load")
        .expect("saved");
    // A later attempt (as a resume would record) changes the answer.
    result.answer = Some("beta".to_owned());
    result.run_attempt += 1;
    f.store.save_attempt(&run_id, &result).expect("save");
    let outcome = send(&f, &run_id, &approval).await;
    assert!(
        matches!(outcome, Err(SubmissionError::StaleCandidate { .. })),
        "{outcome:?}"
    );
    let short = Approval {
        candidate_sha256: "abc".to_owned(),
        ..approve(&f, &run_id, None)
    };
    assert!(matches!(
        send(&f, &run_id, &short).await,
        Err(SubmissionError::StaleCandidate { .. })
    ));
    let wrong_user = Approval {
        typed_username: "someone-else".to_owned(),
        ..approve(&f, &run_id, None)
    };
    assert!(matches!(
        send(&f, &run_id, &wrong_user).await,
        Err(SubmissionError::Invalid(_))
    ));
    assert_eq!(posts(&server).await, 0);
}

#[tokio::test]
async fn a_run_cannot_be_submitted_while_it_is_executing() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let approval = approve(&f, &run_id, None);
    // Another process holds the run (an evaluation in progress).
    let held = RunStore::new(f.dir.path()).lock_run(&run_id).expect("lock");
    assert!(matches!(
        send(&f, &run_id, &approval).await,
        Err(SubmissionError::Store(StoreError::Busy(_)))
    ));
    drop(held);
    f.store
        .set_status(&run_id, RunStatus::Running)
        .expect("status");
    assert!(matches!(
        submission::prepare(&f.store, &run_id, USER, CODE_URL),
        Err(SubmissionError::NotSubmittable { .. })
    ));
    assert_eq!(posts(&server).await, 0);
}

#[tokio::test]
async fn a_timeout_is_uncertain_and_blocks_automatic_repeats() {
    let (server, f, run_id) = submittable(
        ResponseTemplate::new(200)
            .set_body_raw(SCORE, "application/json")
            .set_delay(Duration::from_secs(3)),
    )
    .await;
    let outcome = send(&f, &run_id, &approve(&f, &run_id, None)).await;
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
    let again = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(matches!(
        again,
        Err(SubmissionError::AlreadySubmitted { .. })
    ));
    assert_eq!(posts(&server).await, 1);
    // Resuming the run is refused too: its answers may be on the leaderboard.
    assert!(matches!(
        run(&f, &run_id).await,
        Err(EvalError::AlreadySubmitted(_))
    ));
}

#[tokio::test]
async fn a_server_error_is_uncertain() {
    let (_server, f, run_id) = submittable(
        ResponseTemplate::new(500).set_body_json(json!({"detail": "failed to update dataset"})),
    )
    .await;
    let outcome = send(&f, &run_id, &approve(&f, &run_id, None)).await;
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
}

#[tokio::test]
async fn a_malformed_success_response_is_uncertain() {
    let (_server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_string("<html>proxy</html>")).await;
    let outcome = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(
        matches!(outcome, Err(SubmissionError::Uncertain(_))),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_validation_rejection_is_definitive_and_can_be_corrected() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(422).set_body_json(json!({"detail": "invalid"}))).await;
    let outcome = send(&f, &run_id, &approve(&f, &run_id, None)).await;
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
        SubmissionState::Rejected
    );
    let again = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(
        matches!(again, Err(SubmissionError::Rejected(_))),
        "a definitive rejection may be retried: {again:?}"
    );
    assert_eq!(posts(&server).await, 2);
}

#[tokio::test]
async fn an_unreachable_server_is_not_sent() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: alpha")]);
    let f = fixture(&server, &model, limits());
    let run_id = create(&f, vec![questions()[0].clone()]);
    run(&f, &run_id).await.expect("runs");
    // Port 9 is privileged and never handed out by `bind(0)`: a freed
    // ephemeral port could be reused by a concurrent test's mock server.
    let gaia = GaiaClient::new(
        "http://127.0.0.1:9".to_owned(),
        Duration::from_secs(2),
        1_000,
    )
    .expect("client");
    let outcome = submission::submit(
        &f.store,
        &gaia,
        &run_id,
        USER,
        CODE_URL,
        &approve(&f, &run_id, None),
        "test",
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
        SubmissionState::NotSent
    );
}

/// A Pending record left by a process that died mid-submission blocks any
/// automatic repeat: its outcome is unknown.
#[tokio::test]
async fn a_pending_record_survives_interruption() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let candidate = submission::prepare(&f.store, &run_id, USER, CODE_URL).expect("candidate");
    f.store
        .create_submission(
            &run_id,
            &SubmissionRecord {
                sequence: 1,
                state: SubmissionState::Pending,
                submitted_by: "crashed".into(),
                attempted_at: chrono::Utc::now(),
                completed_at: None,
                candidate_sha256: candidate.sha256.clone(),
                payload: candidate.payload.clone(),
                response: None,
                error: None,
                override_of: None,
            },
        )
        .expect("record");
    let outcome = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(
        matches!(
            outcome,
            Err(SubmissionError::AlreadySubmitted {
                state: SubmissionState::Pending,
                ..
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(posts(&server).await, 0);
}

// ------------------------------------------------------------ score metrics

fn response(score: f64, correct: u32, attempted: u32) -> ScoreResponse {
    ScoreResponse {
        username: USER.into(),
        score,
        correct_count: correct,
        total_attempted: attempted,
        message: "m".into(),
        timestamp: "t".into(),
    }
}

/// P2-05: the server's figures are shown verbatim; derived ratios use the
/// question count recorded from `GET /questions`, never a constant.
#[test]
fn score_reports_keep_denominators_apart() {
    // Full submission: 6 of 20.
    let full = score_report(&response(30.0, 6, 20), 20, Some(20));
    assert_eq!(full.correct_over_benchmark, Some(0.3));
    assert_eq!(full.coverage, Some(1.0));
    assert_eq!(
        full.score_interpretation.as_deref(),
        Some("percent of all benchmark questions")
    );
    assert!(full.warnings.is_empty());

    // Partial submission where the server divides by the full benchmark.
    let partial = score_report(&response(10.0, 2, 5), 5, Some(20));
    assert_eq!(partial.correct_over_benchmark, Some(0.1));
    assert_eq!(partial.correct_over_attempted, Some(0.4));
    assert_eq!(partial.coverage, Some(0.25));
    assert_eq!(
        partial.score_interpretation.as_deref(),
        Some("percent of all benchmark questions")
    );

    // Partial submission where the server divides by attempts.
    let per_attempt = score_report(&response(40.0, 2, 5), 5, Some(20));
    assert_eq!(
        per_attempt.score_interpretation.as_deref(),
        Some("percent of attempted questions")
    );

    // A different benchmark size.
    let larger = score_report(&response(30.0, 15, 50), 50, Some(50));
    assert_eq!(larger.correct_over_benchmark, Some(0.3));

    // Nothing attempted: no division by zero.
    let empty = score_report(&response(0.0, 0, 0), 0, Some(20));
    assert_eq!(empty.correct_over_attempted, None);
    assert_eq!(empty.coverage, Some(0.0));

    // Unknown benchmark size: no benchmark-relative figures are invented.
    let unknown = score_report(&response(30.0, 6, 20), 20, None);
    assert_eq!(unknown.correct_over_benchmark, None);
    assert_eq!(unknown.coverage, None);

    // Contradictory responses are flagged, not "fixed".
    let odd = score_report(&response(250.0, 9, 5), 3, Some(20));
    assert!(
        odd.warnings
            .iter()
            .any(|warning| warning.contains("exceeds"))
    );
    assert!(
        odd.warnings
            .iter()
            .any(|warning| warning.contains("more attempts than answers"))
    );
    assert!(
        odd.warnings
            .iter()
            .any(|warning| warning.contains("outside 0-100"))
    );
    assert!(odd.describe().contains("Server-reported score: 250"));
}

#[test]
fn completion_is_not_accuracy_and_missing_results_are_visible() {
    let results = Vec::new();
    let summary = summarize_with_attempts(3, Some(20), &results, &results);
    assert_eq!(summary.finished, 0);
    assert_eq!(summary.completion_rate, 0.0);
    assert_eq!(summary.benchmark_coverage, Some(0.0));
}

// ------------------------------------------------- second review: R2-P2-04

/// Reproduced on the previous commit: only the latest record was read, so
/// after [Uncertain, Rejected] a third POST went out with no override. Now
/// the earlier uncertain attempt still blocks, and only an acknowledgement
/// of *that* attempt unblocks it.
#[tokio::test]
async fn an_uncertain_attempt_stays_blocking_after_a_rejected_retry() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let record = |sequence, state, override_of| SubmissionRecord {
        sequence,
        state,
        submitted_by: "test".into(),
        attempted_at: chrono::Utc::now(),
        completed_at: None,
        candidate_sha256: String::new(),
        payload: gaia_agent::gaia::Submission {
            username: USER.into(),
            agent_code: CODE_URL.into(),
            answers: vec![],
        },
        response: None,
        error: None,
        override_of,
    };
    f.store
        .create_submission(&run_id, &record(1, SubmissionState::Uncertain, None))
        .expect("1");
    f.store
        .create_submission(&run_id, &record(2, SubmissionState::Rejected, Some(1)))
        .expect("2");
    let blocked = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(
        matches!(
            blocked,
            Err(SubmissionError::AlreadySubmitted { sequence: 1, .. })
        ),
        "{blocked:?}"
    );
    // Acknowledging the rejected attempt is not acknowledging the uncertain one.
    let wrong = send(&f, &run_id, &approve(&f, &run_id, Some(2))).await;
    assert!(matches!(
        wrong,
        Err(SubmissionError::AlreadySubmitted { .. })
    ));
    assert_eq!(posts(&server).await, 0);
    // The run cannot be re-executed either: attempt 1 may be on record.
    assert!(matches!(
        run(&f, &run_id).await,
        Err(EvalError::AlreadySubmitted(_))
    ));
    let sent = send(&f, &run_id, &approve(&f, &run_id, Some(1))).await;
    assert!(sent.is_ok(), "{sent:?}");
    let history = f.store.load_submissions(&run_id).expect("history");
    assert_eq!(history.len(), 3, "the whole history is kept");
    assert_eq!(history[2].override_of, Some(1));
    // The acknowledgement was for one request: attempt 3 (succeeded) now
    // blocks, and acknowledging attempt 1 again does not pass.
    let again = send(&f, &run_id, &approve(&f, &run_id, Some(1))).await;
    assert!(
        matches!(
            again,
            Err(SubmissionError::AlreadySubmitted { sequence: 3, .. })
        ),
        "{again:?}"
    );
    assert_eq!(posts(&server).await, 1);
}

#[tokio::test]
async fn an_unreadable_submission_history_prevents_submission() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let approval = approve(&f, &run_id, None);
    f.store.faults().arm("list-submissions");
    let outcome = send(&f, &run_id, &approval).await;
    assert!(
        matches!(outcome, Err(SubmissionError::Store(StoreError::Io(_)))),
        "{outcome:?}"
    );
    assert_eq!(posts(&server).await, 0);
    // Resuming is refused too: "no submissions" cannot be established.
    assert!(run(&f, &run_id).await.is_err());
}

#[tokio::test]
async fn no_post_without_a_durable_pending_record() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let approval = approve(&f, &run_id, None);
    f.store.faults().arm("submission-create");
    let outcome = send(&f, &run_id, &approval).await;
    assert!(
        matches!(outcome, Err(SubmissionError::Store(_))),
        "{outcome:?}"
    );
    assert_eq!(posts(&server).await, 0);
    assert!(
        f.store
            .load_submissions(&run_id)
            .expect("history")
            .is_empty()
    );
}

/// The POST happened but its outcome could not be written: the operator is
/// told what the server said, and the durable Pending record keeps the
/// attempt visible (and blocking) as unknown.
#[tokio::test]
async fn a_lost_outcome_write_keeps_the_attempt_pending_and_reports_it() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let approval = approve(&f, &run_id, None);
    f.store.faults().arm("submission-update");
    let outcome = send(&f, &run_id, &approval).await;
    match &outcome {
        Err(SubmissionError::OutcomeNotRecorded {
            sequence: 1,
            state: SubmissionState::Succeeded,
            outcome,
            ..
        }) => assert!(outcome.contains("score 5"), "{outcome}"),
        other => panic!("{other:?}"),
    }
    f.store.faults().disarm("submission-update");
    let history = f.store.load_submissions(&run_id).expect("history");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].state, SubmissionState::Pending);
    let again = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(matches!(
        again,
        Err(SubmissionError::AlreadySubmitted { .. })
    ));
    assert_eq!(posts(&server).await, 1);
}

/// Only the 4xx responses the API documents for invalid input prove that
/// nothing was recorded; a proxy's 429 does not.
#[tokio::test]
async fn an_undocumented_client_error_is_uncertain() {
    let (_server, f, run_id) =
        submittable(ResponseTemplate::new(429).set_body_string("slow down")).await;
    let outcome = send(&f, &run_id, &approve(&f, &run_id, None)).await;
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
}

// ------------------------------------------------- second review: R2-P2-05

#[tokio::test]
async fn a_secondary_service_price_change_is_a_different_experiment() {
    let server = scoring_api().await;
    let model = MockCompletionModel::from_turns([MockTurn::text("FINAL ANSWER: a")]);
    let priced = |price| Limits {
        service_prices: gaia_agent::config::ServicePrices {
            search: Some(price),
            ..Default::default()
        },
        ..limits()
    };
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    let handle = || ModelHandle::custom(model.clone(), "mock/model");
    let f = evaluator_for(&dir, &server, handle(), public_services(priced(0.01)));
    let run_id = create(&f, vec![question("task-a", "q"), question("task-c", "q")]);
    run(&f, &run_id).await.expect("runs");
    let changed = evaluator_for(&dir, &server, handle(), public_services(priced(0.02)));
    match run(&changed, &run_id).await {
        Err(EvalError::IncompatibleExperiment { differences, .. }) => {
            assert_eq!(differences, vec!["prices".to_owned()]);
        }
        other => panic!("{other:?}"),
    }
}

/// Every attempt records the build that ran it, and the submission
/// candidate names the build contents its answers came from.
#[tokio::test]
async fn attempts_and_candidates_carry_build_provenance() {
    let (_server, f, run_id) =
        submittable(ResponseTemplate::new(200).set_body_raw(SCORE, "application/json")).await;
    let result = f
        .store
        .load_result(&run_id, "task-a")
        .expect("load")
        .expect("saved");
    let provenance = result.provenance.expect("recorded");
    assert_eq!(
        provenance.source_sha256,
        gaia_agent::eval::experiment::SOURCE_SHA256
    );
    assert_eq!(provenance.source_sha256.len(), 64);
    assert_eq!(
        provenance.experiment_fingerprint,
        f.evaluator.experiment.fingerprint
    );
    let candidate = submission::prepare(&f.store, &run_id, USER, CODE_URL).expect("candidate");
    assert_eq!(
        candidate.source_sha256s,
        vec![gaia_agent::eval::experiment::SOURCE_SHA256.to_owned()]
    );
    let start = f
        .store
        .load_starts(&run_id, "task-a")
        .expect("starts")
        .pop()
        .expect("start");
    assert_eq!(
        start.source_sha256.as_deref(),
        Some(provenance.source_sha256.as_str())
    );
}

// ------------------------------------------------- SUB-P2-01: replay

fn submission_record(sequence: u32, state: SubmissionState) -> SubmissionRecord {
    SubmissionRecord {
        sequence,
        state,
        submitted_by: "test".into(),
        attempted_at: chrono::Utc::now(),
        completed_at: None,
        candidate_sha256: String::new(),
        payload: gaia_agent::gaia::Submission {
            username: USER.into(),
            agent_code: CODE_URL.into(),
            answers: vec![],
        },
        response: None,
        error: None,
        override_of: None,
    }
}

/// Review finding SUB-P2-01, reproduced on the previous commit: after
/// attempt 1 became uncertain, one acknowledgement of attempt 1 authorised
/// attempt 2; when attempt 2 was rejected, attempt 1 still blocked, and the
/// very same approval authorised attempt 3, then 4, ... Now the
/// acknowledgement names the attempt it authorises.
#[tokio::test]
async fn an_exceptional_approval_authorises_one_attempt_only() {
    let (server, f, run_id) =
        submittable(ResponseTemplate::new(422).set_body_string("{\"detail\":\"invalid\"}")).await;
    f.store
        .create_submission(&run_id, &submission_record(1, SubmissionState::Uncertain))
        .expect("1");
    // Ordinary submission is blocked by the uncertain attempt.
    let blocked = send(&f, &run_id, &approve(&f, &run_id, None)).await;
    assert!(matches!(
        blocked,
        Err(SubmissionError::AlreadySubmitted { sequence: 1, .. })
    ));
    // An acknowledgement without the attempt it authorises is refused.
    let mut unscoped = approve(&f, &run_id, Some(1));
    unscoped.attempt = None;
    assert!(matches!(
        send(&f, &run_id, &unscoped).await,
        Err(SubmissionError::UnscopedAcknowledgement { of: 1, next: 2 })
    ));
    assert_eq!(posts(&server).await, 0);
    // A fresh approval for attempt 2 sends once; the server rejects it.
    let approval = approve(&f, &run_id, Some(1));
    assert_eq!(approval.attempt, Some(2));
    assert!(matches!(
        send(&f, &run_id, &approval).await,
        Err(SubmissionError::Rejected(_))
    ));
    assert_eq!(posts(&server).await, 1);
    // Replaying that approval does not send again.
    assert!(matches!(
        send(&f, &run_id, &approval).await,
        Err(SubmissionError::StaleAcknowledgement {
            granted: 2,
            next: 3
        })
    ));
    assert_eq!(posts(&server).await, 1);
    // A new approval against the updated history may authorise attempt 3.
    let fresh = approve(&f, &run_id, Some(1));
    assert_eq!(fresh.attempt, Some(3));
    assert!(matches!(
        send(&f, &run_id, &fresh).await,
        Err(SubmissionError::Rejected(_))
    ));
    assert_eq!(posts(&server).await, 2);
    let history = f.store.load_submissions(&run_id).expect("history");
    assert_eq!(history.len(), 3, "every attempt stays visible");
    assert_eq!(history[0].state, SubmissionState::Uncertain);
    assert_eq!(history[1].override_of, Some(1));
    assert_eq!(history[2].override_of, Some(1));
}

/// Concurrent submitters holding the same exceptional approval: at most one
/// acquires the attempt it names.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn one_exceptional_approval_cannot_be_used_twice_concurrently() {
    let (server, f, run_id) = submittable(
        ResponseTemplate::new(200)
            .set_body_raw(SCORE, "application/json")
            .set_delay(Duration::from_millis(200)),
    )
    .await;
    f.store
        .create_submission(&run_id, &submission_record(1, SubmissionState::Uncertain))
        .expect("1");
    let approval = approve(&f, &run_id, Some(1));
    let f = std::sync::Arc::new(f);
    let mut handles = Vec::new();
    for _ in 0..6 {
        let (f, run_id, approval) = (f.clone(), run_id.clone(), approval.clone());
        handles.push(tokio::spawn(async move {
            send(&f, &run_id, &approval).await.is_ok()
        }));
    }
    let mut sent = 0;
    for handle in handles {
        sent += usize::from(handle.await.expect("joins"));
    }
    assert_eq!(sent, 1);
    assert_eq!(posts(&server).await, 1);
}

#[test]
fn the_blocking_attempt_is_read_from_the_whole_history() {
    let history = vec![
        submission_record(1, SubmissionState::Uncertain),
        submission_record(2, SubmissionState::Rejected),
    ];
    // The web page used to read only the latest record and offered no
    // acknowledgement here, while the submission itself was blocked.
    assert_eq!(
        submission::blocking_attempt(&history).map(|r| r.sequence),
        Some(1)
    );
    assert_eq!(submission::next_attempt(&history), 3);
    assert_eq!(
        submission::blocking_attempt(&history[1..]).map(|r| r.sequence),
        None
    );
}
