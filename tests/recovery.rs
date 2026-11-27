//! Regression tests for second-review findings R2-P1-02 (durable attempt
//! lifecycle and crash recovery), R2-P2-01 (temporary reservations versus
//! budget exhaustion) and R2-P2-02 (attempt history as the only authority).
//! Mock providers, synthetic tasks, fault injection and one real process
//! kill; no cost.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use gaia_agent::agent::{ModelHandle, TaskStatus};
use gaia_agent::config::{Limits, UnknownCostPolicy};
use gaia_agent::eval::runner::{EvalError, Evaluator, Progress, ProgressSink, RunControl};
use gaia_agent::eval::store::{AttemptStart, RunStatus, RunStore, StoreError};
use gaia_agent::eval::submission;
use gaia_agent::eval::summarize_with_attempts;
use gaia_agent::gaia::{GaiaClient, Question};
use gaia_agent::net::SafeHttp;
use gaia_agent::redact::Redactor;
use gaia_agent::tools::Services;
use rig::test_utils::{MockCompletionModel, MockTurn};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const CODE_URL: &str =
    "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main";

/// Task cap $1, run cap as given: one running task reserves $1.
fn capped(run_cap: f64, concurrency: usize) -> Limits {
    Limits {
        concurrency,
        task_retries: 0,
        max_cost_usd_per_task: Some(1.0),
        max_cost_usd_per_run: Some(run_cap),
        unknown_cost: UnknownCostPolicy::Refuse,
        task_timeout: Duration::from_secs(30),
        ..Limits::default()
    }
}

fn public_services(limits: Limits) -> Services {
    services(
        SafeHttp::new(Duration::from_secs(5), 1_000_000).expect("http"),
        None,
        limits,
    )
}

fn evaluator(dir: &Path, handle: ModelHandle, limits: Limits) -> Evaluator {
    // Questions here have no attachments, so the scoring API is never called.
    let gaia =
        GaiaClient::new("http://127.0.0.1:9", Duration::from_secs(1), 1_000).expect("client");
    let mut evaluator = Evaluator::new(
        Arc::new(agent_with(
            handle,
            public_services(limits),
            Redactor::default(),
        )),
        gaia,
        RunStore::new(dir),
    );
    evaluator.allow_source_change = true;
    evaluator
}

fn tasks(ids: &[&str]) -> Vec<Question> {
    ids.iter()
        .map(|id| question(id, "Synthetic question?"))
        .collect()
}

fn create(store: &RunStore, questions: Vec<Question>) -> String {
    store
        .create(SONNET, json!({}), questions, None)
        .expect("create")
        .id
}

fn answers(count: usize) -> MockCompletionModel {
    MockCompletionModel::from_turns((0..count).map(|_| {
        MockTurn::text("FINAL ANSWER: x").with_usage(
            rig::completion::Usage::new()
                .input_tokens(1_000)
                .output_tokens(100),
        )
    }))
}

/// Records progress events in order.
fn recorder() -> (ProgressSink, Arc<Mutex<Vec<String>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink: ProgressSink = {
        let events = events.clone();
        Arc::new(move |event| {
            let line = match event {
                Progress::TaskStarted { task_id } => format!("start {task_id}"),
                Progress::TaskFinished { task_id, .. } => format!("finish {task_id}"),
                _ => return,
            };
            events.lock().expect("lock").push(line);
        })
    };
    (sink, events)
}

fn peak_running(events: &[String]) -> usize {
    let (mut running, mut peak) = (0usize, 0usize);
    for event in events {
        if event.starts_with("start") {
            running += 1;
            peak = peak.max(running);
        } else {
            running -= 1;
        }
    }
    peak
}

// ------------------------------------------------------------ R2-P1-02

/// A mock provider that notes whether an attempt-start record existed when
/// the first request arrived.
struct ChecksStart {
    starts: PathBuf,
    seen_before_request: Arc<AtomicBool>,
}

impl Respond for ChecksStart {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let present = std::fs::read_dir(&self.starts)
            .map(|entries| entries.count() > 0)
            .unwrap_or(false);
        self.seen_before_request.store(present, Ordering::SeqCst);
        ResponseTemplate::new(200).set_body_json(anthropic_text("FINAL ANSWER: 1", 1_000, 100))
    }
}

/// Test 1: the start record is durable before the first provider request.
#[tokio::test]
async fn the_attempt_start_is_persisted_before_the_first_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = RunStore::new(dir.path());
    let run_id = create(&store, tasks(&["task-a"]));
    let seen = Arc::new(AtomicBool::new(false));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ChecksStart {
            starts: store.root().join(&run_id).join("starts"),
            seen_before_request: seen.clone(),
        })
        .mount(&server)
        .await;
    let evaluator = evaluator(dir.path(), anthropic_at(&server), capped(10.0, 1));
    let manifest = evaluator
        .run(&run_id, RunControl::default(), None)
        .await
        .expect("runs");
    assert_eq!(manifest.status, RunStatus::Completed);
    assert!(
        seen.load(Ordering::SeqCst),
        "no start record at the first request"
    );
    let start = store
        .load_starts(&run_id, "task-a")
        .expect("starts")
        .pop()
        .expect("start");
    assert_eq!(start.reserved_usd, Some(1.0));
    assert_eq!(start.run_attempt, 1);
    // Test 6: the completed attempt settles: one terminal record, charged
    // its reported usage, not its reservation.
    let attempt = store
        .load_result(&run_id, "task-a")
        .expect("load")
        .expect("saved");
    assert_eq!(attempt.run_attempt, 1);
    assert!(
        attempt.accounting.charged_usd() < 0.01,
        "{:?}",
        attempt.accounting
    );
}

/// Test 2: a start record that cannot be persisted stops the task before
/// any provider request.
#[tokio::test]
async fn a_failed_start_record_prevents_any_provider_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let model = answers(2);
    let evaluator = evaluator(dir.path(), priced(&model), capped(10.0, 1));
    let run_id = create(&evaluator.store, tasks(&["task-a", "task-b"]));
    evaluator.store.faults().arm("attempt-start");
    let error = evaluator
        .run(&run_id, RunControl::default(), None)
        .await
        .expect_err("storage failure");
    assert!(matches!(error, EvalError::Storage { .. }), "{error}");
    assert_eq!(model.request_count(), 0);
    assert_eq!(
        evaluator
            .store
            .load_manifest(&run_id)
            .expect("manifest")
            .status,
        RunStatus::StorageFailed
    );
}

const CRASH_CHILD: &str = "GAIA_TEST_CRASH_CHILD_DIR";

/// The child half of the crash test: run one task against a provider that
/// never answers, report when the request has been sent, and wait to be
/// killed.
async fn crash_child(dir: PathBuf) {
    let server = anthropic_server(
        anthropic_text("FINAL ANSWER: never", 1_000, 100),
        Duration::from_secs(120),
    )
    .await;
    let run_id = std::fs::read_to_string(dir.join("run-id")).expect("run id");
    let evaluator = evaluator(&dir, anthropic_at(&server), capped(10.0, 1));
    tokio::spawn(async move {
        let _ = evaluator.run(&run_id, RunControl::default(), None).await;
    });
    loop {
        if !server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty()
        {
            std::fs::write(dir.join("request-sent"), b"").expect("marker");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Tests 3, 4, 5 and 9, with a real process kill (SIGKILL), not an async
/// cancellation: the process that sent a billable request dies before it
/// can record anything. Before this pass, nothing about that attempt was on
/// disk, and a resume started from zero spend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_process_leaves_recoverable_evidence() {
    if let Ok(dir) = std::env::var(CRASH_CHILD) {
        crash_child(PathBuf::from(dir)).await;
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let store = RunStore::new(dir.path());
    let run_id = create(&store, tasks(&["task-a", "task-b"]));
    std::fs::write(dir.path().join("run-id"), &run_id).expect("run id");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "a_killed_process_leaves_recoverable_evidence",
            "--exact",
            "--nocapture",
        ])
        .env(CRASH_CHILD, dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("child");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !dir.path().join("request-sent").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never sent a request"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    child.kill().expect("kill");
    let status = child.wait().expect("wait");
    assert!(!status.success());

    // Test 3: the evidence survived the kill.
    assert_eq!(
        store.load_manifest(&run_id).expect("manifest").status,
        RunStatus::Running
    );
    let starts = store.load_starts(&run_id, "task-a").expect("starts");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].reserved_usd, Some(1.0));
    assert!(
        store
            .load_attempts(&run_id, "task-a")
            .expect("attempts")
            .is_empty()
    );

    // Test 4: recovery records the attempt as interrupted and keeps its
    // full reservation as spend.
    assert_eq!(
        store.recover_interrupted().expect("recover"),
        vec![run_id.clone()]
    );
    let interrupted = store
        .load_result(&run_id, "task-a")
        .expect("load")
        .expect("recorded");
    assert_eq!(interrupted.status, TaskStatus::Interrupted);
    assert_eq!(interrupted.accounting.charged_usd(), 1.0);
    assert!(!interrupted.accounting.complete);
    let manifest = store.load_manifest(&run_id).expect("manifest");
    assert_eq!(manifest.status, RunStatus::Interrupted);
    assert!(manifest.note.is_some_and(|note| note.contains("charged")));

    // Test 9: recovery is idempotent.
    assert!(store.recover_interrupted().expect("again").is_empty());
    assert!(store.reconcile(&run_id, None).expect("again").is_empty());
    assert_eq!(store.load_all_attempts(&run_id).expect("history").len(), 1);

    // Test 5: a resume cannot start from zero. $1 of the $1.5 cap is taken
    // by the interrupted attempt, so no $1 reservation fits.
    let model = answers(2);
    let resumed = evaluator(dir.path(), priced(&model), capped(1.5, 1));
    let manifest = resumed
        .run(&run_id, RunControl::default(), None)
        .await
        .expect("runs");
    assert_eq!(manifest.status, RunStatus::BudgetExhausted);
    assert_eq!(model.request_count(), 0);
    // With room in the cap, the interrupted task runs again as attempt 2.
    let resumed = evaluator(dir.path(), priced(&model), capped(5.0, 1));
    let manifest = resumed
        .run(&run_id, RunControl::default(), None)
        .await
        .expect("runs");
    assert_eq!(manifest.status, RunStatus::Completed);
    let history = store.load_attempts(&run_id, "task-a").expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].run_attempt, 2);
    assert_eq!(history[1].status, TaskStatus::Answered);
}

/// Test 8: two writers cannot both claim one attempt, and a live executor's
/// run cannot be executed by a second one.
#[test]
fn an_active_attempt_cannot_be_claimed_twice() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = RunStore::new(dir.path());
    let run_id = create(&store, tasks(&["task-a"]));
    let start = AttemptStart {
        run_id: run_id.clone(),
        task_id: "task-a".into(),
        run_attempt: 1,
        started_at: chrono::Utc::now(),
        experiment_fingerprint: None,
        source_sha256: None,
        reserved_usd: Some(1.0),
        pid: 1,
    };
    store.begin_attempt(&start).expect("first");
    assert!(matches!(
        RunStore::new(dir.path()).begin_attempt(&start),
        Err(StoreError::Exists(_))
    ));
    assert_eq!(
        store.next_attempt_number(&run_id, "task-a").expect("next"),
        2
    );
    let _held = store.lock_run(&run_id).expect("lock");
    assert!(matches!(
        RunStore::new(dir.path()).lock_run(&run_id),
        Err(StoreError::Busy(_))
    ));
}

/// Test 10: a corrupt start record is an error, not a missing one.
#[tokio::test]
async fn a_corrupt_start_record_fails_safely() {
    let dir = tempfile::tempdir().expect("tempdir");
    let model = answers(1);
    let evaluator = evaluator(dir.path(), priced(&model), capped(10.0, 1));
    let run_id = create(&evaluator.store, tasks(&["task-a"]));
    let starts = evaluator.store.root().join(&run_id).join("starts");
    std::fs::write(starts.join("task-a.1.json"), b"{ truncated").expect("write");
    let error = evaluator
        .run(&run_id, RunControl::default(), None)
        .await
        .expect_err("refused");
    assert!(
        matches!(error, EvalError::Store(StoreError::Corrupt { .. })),
        "{error}"
    );
    assert_eq!(model.request_count(), 0);
}

/// Test 7: an aborted attempt has both records, and its unanswered
/// request is charged.
#[tokio::test]
async fn an_aborted_attempt_keeps_its_accounting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let server = anthropic_server(
        anthropic_text("FINAL ANSWER: late", 1_000, 100),
        Duration::from_secs(10),
    )
    .await;
    let evaluator = evaluator(dir.path(), anthropic_at(&server), capped(10.0, 1));
    let run_id = create(&evaluator.store, tasks(&["task-a"]));
    let control = RunControl::default();
    let abort = control.abort.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        abort.cancel();
    });
    let manifest = evaluator.run(&run_id, control, None).await.expect("runs");
    assert_eq!(manifest.status, RunStatus::Aborted);
    let result = evaluator
        .store
        .load_result(&run_id, "task-a")
        .expect("load")
        .expect("saved");
    assert_eq!(result.status, TaskStatus::Cancelled);
    assert_eq!(result.accounting.requests_without_usage, 1);
    assert!(result.accounting.unreported_cost_usd > 0.0);
    assert_eq!(
        evaluator
            .store
            .load_starts(&run_id, "task-a")
            .expect("starts")
            .len(),
        1
    );
}

// ------------------------------------------------------------ R2-P2-01

/// Tests 1, 2 and 8: two tasks run at once (concurrency 2); the third
/// waits for a reservation to settle instead of ending the run, and starts
/// only after one of the first two finished.
#[tokio::test]
async fn settled_reservations_admit_waiting_tasks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let model = answers(3);
    let evaluator = evaluator(dir.path(), priced(&model), capped(2.5, 2));
    let run_id = create(&evaluator.store, tasks(&["task-a", "task-b", "task-c"]));
    let (sink, events) = recorder();
    let manifest = evaluator
        .run(&run_id, RunControl::default(), Some(sink))
        .await
        .expect("runs");
    assert_eq!(manifest.status, RunStatus::Completed, "{:?}", manifest.note);
    assert_eq!(model.request_count(), 3);
    let events = events.lock().expect("lock").clone();
    assert_eq!(peak_running(&events), 2, "{events:?}");
    let third_start = events
        .iter()
        .position(|e| e == "start task-c")
        .expect("started");
    let first_finish = events
        .iter()
        .position(|e| e.starts_with("finish"))
        .expect("finished");
    assert!(first_finish < third_start, "{events:?}");
}

/// Test 3: genuine exhaustion still stops admissions.
#[tokio::test]
async fn genuine_exhaustion_stops_new_tasks() {
    let dir = tempfile::tempdir().expect("tempdir");
    // 300k input tokens: $0.61 per task.
    let model = MockCompletionModel::from_turns((0..3).map(|_| {
        MockTurn::text("FINAL ANSWER: x").with_usage(
            rig::completion::Usage::new()
                .input_tokens(300_000)
                .output_tokens(1_000),
        )
    }));
    let limits = Limits {
        max_tokens_per_task: 1_000_000,
        ..capped(1.7, 1)
    };
    let evaluator = evaluator(dir.path(), priced(&model), limits);
    let run_id = create(&evaluator.store, tasks(&["task-a", "task-b", "task-c"]));
    let manifest = evaluator
        .run(&run_id, RunControl::default(), None)
        .await
        .expect("runs");
    // $0.61 spent; $0.61 + $1 fits $1.7, $1.22 + $1 does not.
    assert_eq!(
        manifest.status,
        RunStatus::BudgetExhausted,
        "{:?}",
        manifest.note
    );
    assert_eq!(model.request_count(), 2);
}

/// Tests 4 and 5: stop and abort while a task waits for capacity.
#[tokio::test]
async fn stop_and_abort_end_a_wait_for_capacity() {
    for abort in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = anthropic_server(
            anthropic_text("FINAL ANSWER: x", 1_000, 100),
            Duration::from_millis(800),
        )
        .await;
        // $1.5 fits one $1 reservation: task-b waits while task-a runs.
        let evaluator = evaluator(dir.path(), anthropic_at(&server), capped(1.5, 2));
        let run_id = create(&evaluator.store, tasks(&["task-a", "task-b"]));
        let control = RunControl::default();
        let token = if abort {
            control.abort.clone()
        } else {
            control.stop.clone()
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            token.cancel();
        });
        let (sink, events) = recorder();
        let manifest = evaluator
            .run(&run_id, control, Some(sink))
            .await
            .expect("runs");
        let events = events.lock().expect("lock").clone();
        assert!(!events.contains(&"start task-b".to_owned()), "{events:?}");
        assert_eq!(
            server.received_requests().await.unwrap_or_default().len(),
            1
        );
        let first = evaluator
            .store
            .load_result(&run_id, "task-a")
            .expect("load")
            .expect("saved");
        if abort {
            assert_eq!(manifest.status, RunStatus::Aborted);
            assert_eq!(first.status, TaskStatus::Cancelled);
        } else {
            assert_eq!(manifest.status, RunStatus::Cancelled);
            assert_eq!(
                first.status,
                TaskStatus::Answered,
                "the running task finished"
            );
        }
    }
}

/// Test 6: a storage failure stops further admissions; the running task
/// still finishes and is saved.
#[tokio::test]
async fn a_storage_failure_stops_admissions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let model = answers(3);
    let evaluator = evaluator(dir.path(), priced(&model), capped(10.0, 1));
    let run_id = create(&evaluator.store, tasks(&["task-a", "task-b", "task-c"]));
    let faults = evaluator.store.faults().clone();
    let armed = Arc::new(AtomicUsize::new(0));
    let sink: ProgressSink = Arc::new(move |event| {
        if matches!(event, Progress::TaskStarted { .. })
            && armed.fetch_add(1, Ordering::SeqCst) == 0
        {
            faults.arm("attempt-start");
        }
    });
    let error = evaluator
        .run(&run_id, RunControl::default(), Some(sink))
        .await
        .expect_err("storage");
    assert!(matches!(error, EvalError::Storage { .. }));
    assert_eq!(model.request_count(), 1);
    evaluator.store.faults().disarm("attempt-start");
    let saved = evaluator
        .store
        .load_result(&run_id, "task-a")
        .expect("load");
    assert_eq!(
        saved.map(|result| result.status),
        Some(TaskStatus::Answered)
    );
}

// ------------------------------------------------------------ R2-P2-02

/// Tests 1, 2, 3, 4, 5, 6 and 8. A run written by the previous version
/// crashed (or failed) between its two writes: the history has the
/// successful attempt 2, the old effective-result file still holds the
/// failed attempt 1. Reproduced on the previous commit: the resume re-ran
/// (and re-billed) the task. Now the history decides.
#[tokio::test]
async fn the_history_decides_the_effective_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let model = answers(1);
    let evaluator = evaluator(dir.path(), priced(&model), capped(10.0, 1));
    let store = evaluator.store.clone();
    let run_id = create(&store, tasks(&["task-a"]));
    let solved = evaluator
        .solve(
            &question("task-a", "Synthetic question?"),
            Default::default(),
        )
        .await;
    let mut failed = solved.clone();
    failed.status = TaskStatus::Failed;
    failed.answer = None;
    failed.run_attempt = 1;
    let mut succeeded = solved;
    succeeded.run_attempt = 2;
    store.save_attempt(&run_id, &failed).expect("attempt 1");
    store.save_attempt(&run_id, &succeeded).expect("attempt 2");
    let legacy = store.root().join(&run_id).join("tasks");
    std::fs::create_dir_all(&legacy).expect("dir");
    std::fs::write(
        legacy.join("task-a.json"),
        serde_json::to_vec(&failed).expect("json"),
    )
    .expect("stale effective result");

    // The run was executed under this evaluator's identity.
    let experiment = evaluator.experiment.clone();
    store
        .update_manifest(&run_id, |manifest| manifest.experiment = Some(experiment))
        .expect("identity");
    let effective = store
        .load_result(&run_id, "task-a")
        .expect("load")
        .expect("result");
    assert_eq!(effective.run_attempt, 2);
    assert_eq!(effective.status, TaskStatus::Answered);
    let used = model.request_count();
    let manifest = evaluator
        .run(&run_id, RunControl::default(), None)
        .await
        .expect("runs");
    assert_eq!(manifest.status, RunStatus::Completed);
    assert_eq!(
        model.request_count(),
        used,
        "the answered task is not billed again"
    );
    let history = store.load_attempts(&run_id, "task-a").expect("history");
    assert_eq!(history.len(), 2, "the failure stays visible");
    assert_eq!(history[0].status, TaskStatus::Failed);
    // Every attempt counted once.
    let results = store.load_results(&run_id).expect("results");
    let all = store.load_all_attempts(&run_id).expect("all");
    let summary = summarize_with_attempts(1, None, &results, &all);
    let expected: f64 = history
        .iter()
        .map(|attempt| attempt.accounting.charged_usd())
        .sum();
    assert!((summary.estimated_cost_usd - expected).abs() < 1e-12);
    // Submission uses the derived result.
    let candidate =
        submission::prepare(&store, &run_id, "victornitu", CODE_URL).expect("candidate");
    assert_eq!(candidate.payload.answers.len(), 1);
    assert_eq!(candidate.payload.answers[0].submitted_answer, "x");
    // Reading again gives the same state.
    assert_eq!(
        store
            .load_result(&run_id, "task-a")
            .expect("load")
            .expect("result")
            .run_attempt,
        2
    );
}

/// Test 7: records that contradict each other are explicit errors.
#[tokio::test]
async fn conflicting_records_are_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let model = answers(1);
    let evaluator = evaluator(dir.path(), priced(&model), capped(10.0, 1));
    let store = evaluator.store.clone();
    let run_id = create(&store, tasks(&["task-a"]));
    let mut result = evaluator
        .solve(&question("task-a", "q"), Default::default())
        .await;
    result.run_attempt = 1;
    store.save_attempt(&run_id, &result).expect("attempt 1");
    // A record filed under the wrong attempt number.
    let attempts = store.root().join(&run_id).join("attempts");
    std::fs::copy(
        attempts.join("task-a.1.json"),
        attempts.join("task-a.3.json"),
    )
    .expect("copy");
    assert!(matches!(
        store.load_result(&run_id, "task-a"),
        Err(StoreError::Conflict { .. })
    ));
    std::fs::remove_file(attempts.join("task-a.3.json")).expect("rm");
    // A legacy effective result that claims a later attempt than the history.
    let legacy = store.root().join(&run_id).join("tasks");
    std::fs::create_dir_all(&legacy).expect("dir");
    result.run_attempt = 5;
    std::fs::write(
        legacy.join("task-a.json"),
        serde_json::to_vec(&result).expect("json"),
    )
    .expect("write");
    assert!(matches!(
        store.load_result(&run_id, "task-a"),
        Err(StoreError::Conflict { .. })
    ));
    let used = model.request_count();
    assert!(
        evaluator
            .run(&run_id, RunControl::default(), None)
            .await
            .is_err()
    );
    assert_eq!(model.request_count(), used);
}
