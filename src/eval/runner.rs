//! Batch evaluation: run the agent over a set of questions with bounded
//! concurrency, persisting each result as soon as it is known.
//!
//! The runner is deterministic orchestration around a probabilistic core:
//! which tasks run, in what order, how many at once, when to stop, and what
//! is saved are all decided here, never by the model.
//!
//! # Run-level guarantees
//!
//! * **One executor.** The run lock is held for the whole run.
//! * **One experiment.** A run executes only under the experiment identity
//!   it was started with (see [`super::experiment`]).
//! * **Cost admission.** With a run cap, a task starts only if
//!   `known spend + reservations of running tasks + this task's ceiling`
//!   fits. Known spend includes *every* persisted attempt, failed,
//!   cancelled and interrupted ones too, across resumes, each charged once:
//!   its reported spend plus the conservative projection of anything it
//!   could not report. The task ceiling is the task cost cap, which the
//!   task's own [`TaskLedger`](crate::agent::budget::TaskLedger) enforces
//!   over the model and every secondary service together (R2-P1-01).
//! * **Waiting is not exhaustion** (R2-P2-01). When the next task does not
//!   fit only because running tasks hold reservations, the runner waits for
//!   one of them to settle; it declares the budget exhausted only when the
//!   task would not fit even with no reservation outstanding (settled spend
//!   only grows). Waiting happens on task completions, so it neither spins
//!   nor queues without bound, and stop, abort and storage failures end it.
//! * **Durable start** (R2-P1-02). Before a task does any billable work, its
//!   attempt-start record, with the reservation, is persisted. If that write
//!   fails the task does not start. If the process dies, the next lock
//!   holder finds the start without a terminal record and charges the full
//!   reservation (see [`RunStore::reconcile`]).
//! * **No silent loss.** A result that cannot be saved stops the run: no
//!   new task starts, the status becomes `StorageFailed` (if that can still
//!   be written) and the error is returned to the operator.
//! * **Honest completion.** `Completed` means every selected question has a
//!   persisted, non-cancelled result; anything less is a resumable status.
//!
//! # Cancellation
//!
//! * **Stop** ([`RunControl::stop`]): no new task starts; running tasks
//!   finish within their own deadlines and are saved.
//! * **Abort** ([`RunControl::abort`]): running tasks are interrupted at
//!   their next await point and saved as `Cancelled`, with in-flight model
//!   requests counted as "usage unknown". Interrupting a request locally
//!   does not prove the provider stopped processing (or billing) it.

use std::collections::VecDeque;
use std::sync::Arc;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::experiment::{Compatibility, Experiment};
use super::store::{AttemptStart, ResumeRecord, RunManifest, RunStatus, RunStore, StoreError};
use crate::agent::{AttemptProvenance, GaiaAgent, TaskControl, TaskResult, TaskStatus};
use crate::config::UnknownCostPolicy;
use crate::gaia::{GaiaClient, Question};

/// Progress notifications, for the CLI and the web UI. They deliberately
/// carry no answers: progress may be logged or shown publicly.
#[derive(Clone, Debug)]
pub enum Progress {
    Started {
        run_id: String,
        total: usize,
        pending: usize,
    },
    TaskStarted {
        task_id: String,
    },
    TaskFinished {
        task_id: String,
        status: TaskStatus,
        has_answer: bool,
    },
    Finished {
        run_id: String,
        status: RunStatus,
    },
}

pub type ProgressSink = Arc<dyn Fn(Progress) + Send + Sync>;

/// Operator controls for a running evaluation.
#[derive(Clone, Debug, Default)]
pub struct RunControl {
    /// Graceful: start no new tasks; let running ones finish.
    pub stop: CancellationToken,
    /// Immediate: also interrupt running tasks.
    pub abort: CancellationToken,
}

#[derive(Debug, Error)]
pub enum EvalError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("run {run_id} was recorded under a different configuration ({}); start a new run instead", differences.join(", "))]
    IncompatibleExperiment {
        run_id: String,
        differences: Vec<String>,
    },
    #[error(
        "run {run_id} was recorded from source {recorded} but this binary is {current}; pass --allow-source-change to resume anyway (recorded in the manifest)"
    )]
    SourceChanged {
        run_id: String,
        recorded: String,
        current: String,
    },
    #[error("run {0} has results but no recorded experiment identity; start a new run")]
    UnknownExperiment(String),
    #[error(
        "run {0} has a submission that may have been recorded; its results can no longer change"
    )]
    AlreadySubmitted(String),
    #[error("{0}")]
    CostPolicy(String),
    #[error("results of run {run_id} could not be saved; no new tasks were started: {errors:?}")]
    Storage { run_id: String, errors: Vec<String> },
}

pub struct Evaluator {
    pub agent: Arc<GaiaAgent>,
    pub gaia: GaiaClient,
    pub store: RunStore,
    /// The identity of this evaluator's configuration and binary.
    pub experiment: Experiment,
    /// Resume a run recorded from a different source revision.
    pub allow_source_change: bool,
}

/// Run-level spend: settled charges and reservations of running tasks.
#[derive(Debug, Default)]
struct Ledger {
    spent: f64,
    reserved: f64,
    incomplete: bool,
}

/// The admission decision for the next task.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Admission {
    /// Start it, holding this reservation (`None`: no ceiling is known).
    Admit(Option<f64>),
    /// It fits once running tasks settle their reservations.
    Wait,
    /// It does not fit even with nothing reserved: settled spend only grows.
    Unaffordable,
}

impl Ledger {
    fn admission(&self, budget: Option<f64>, ceiling: Option<f64>) -> Admission {
        match (budget, ceiling) {
            (Some(budget), Some(ceiling)) if self.spent + ceiling > budget => {
                Admission::Unaffordable
            }
            (Some(budget), Some(ceiling)) if self.spent + self.reserved + ceiling > budget => {
                Admission::Wait
            }
            (_, ceiling) => Admission::Admit(ceiling),
        }
    }

    fn settle(&mut self, reservation: Option<f64>, charge: f64, incomplete: bool) {
        self.reserved = (self.reserved - reservation.unwrap_or(0.0)).max(0.0);
        self.spent += charge;
        self.incomplete |= incomplete;
    }
}

/// Why the dispatcher stopped admitting tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Halt {
    Stop,
    Abort,
    Budget,
    Storage,
}

impl Evaluator {
    pub fn new(agent: Arc<GaiaAgent>, gaia: GaiaClient, store: RunStore) -> Self {
        let experiment = Experiment::of(&agent);
        Self {
            agent,
            gaia,
            store,
            experiment,
            allow_source_change: false,
        }
    }

    /// What the run ledger charges for an attempt: its known spend plus the
    /// projection of everything it could not report. Records written before
    /// the task ledger (no `unreported_cost_usd`) charge each unreported
    /// request at a conservative per-request projection instead.
    fn charge(&self, result: &TaskResult) -> f64 {
        let accounting = &result.accounting;
        let known = result
            .estimated_cost_usd
            .unwrap_or_else(|| accounting.known_cost_usd());
        if accounting.unreported_cost_usd > 0.0 || accounting.requests_without_usage == 0 {
            return known + accounting.unreported_cost_usd;
        }
        let per_unknown_request = match self.agent.limits().unknown_cost {
            UnknownCostPolicy::Allow => 0.0,
            UnknownCostPolicy::Refuse => self
                .agent
                .cost_model()
                .project(
                    self.agent.limits().max_tokens_per_task.min(200_000),
                    self.agent.model_config.max_output_tokens,
                )
                .unwrap_or(0.0),
        };
        known + f64::from(accounting.requests_without_usage) * per_unknown_request
    }

    fn incomplete(result: &TaskResult) -> bool {
        !result.accounting.complete
            && (result.accounting.model_requests > 0 || result.status == TaskStatus::Interrupted)
    }

    fn provenance(&self) -> AttemptProvenance {
        AttemptProvenance {
            experiment_fingerprint: self.experiment.fingerprint.clone(),
            source_commit: self.experiment.source_commit.clone(),
            source_sha256: self.experiment.source_sha256.clone(),
        }
    }

    /// Allocate the next attempt of a task and persist its start record.
    /// Nothing billable may happen before this returns `Ok`.
    fn start_attempt(
        &self,
        run_id: &str,
        question: &Question,
        reservation: Option<f64>,
    ) -> Result<u32, StoreError> {
        let run_attempt = self.store.next_attempt_number(run_id, &question.task_id)?;
        self.store.begin_attempt(&AttemptStart {
            run_id: run_id.to_owned(),
            task_id: question.task_id.clone(),
            run_attempt,
            started_at: chrono::Utc::now(),
            experiment_fingerprint: Some(self.experiment.fingerprint.clone()),
            source_sha256: Some(self.experiment.source_sha256.clone()),
            reserved_usd: reservation,
            pid: std::process::id(),
        })?;
        Ok(run_attempt)
    }

    /// Check (and on first execution, record) the experiment identity.
    fn admit_experiment(&self, manifest: &RunManifest) -> Result<(), EvalError> {
        let run_id = &manifest.id;
        let has_results = !self.store.load_all_attempts(run_id)?.is_empty();
        match &manifest.experiment {
            None if has_results => Err(EvalError::UnknownExperiment(run_id.clone())),
            None => {
                self.store.update_manifest(run_id, |manifest| {
                    manifest.experiment = Some(self.experiment.clone());
                })?;
                Ok(())
            }
            Some(recorded) => match recorded.compare(&self.experiment) {
                Compatibility::Same => Ok(()),
                Compatibility::Incompatible(differences) => {
                    Err(EvalError::IncompatibleExperiment {
                        run_id: run_id.clone(),
                        differences,
                    })
                }
                Compatibility::SourceChanged { recorded, current } => {
                    if !has_results {
                        return Ok(());
                    }
                    if !self.allow_source_change {
                        return Err(EvalError::SourceChanged {
                            run_id: run_id.clone(),
                            recorded,
                            current,
                        });
                    }
                    self.store.update_manifest(run_id, |manifest| {
                        manifest.resumes.push(ResumeRecord {
                            at: chrono::Utc::now(),
                            source_commit: self.experiment.source_commit.clone(),
                            source_dirty: self.experiment.source_dirty.clone(),
                            source_sha256: self.experiment.source_sha256.clone(),
                            source_change_allowed: true,
                        });
                    })?;
                    Ok(())
                }
            },
        }
    }

    /// Run (or resume) every task of `run_id` that has no result, or whose
    /// latest result failed or was cancelled.
    pub async fn run(
        &self,
        run_id: &str,
        control: RunControl,
        progress: Option<ProgressSink>,
    ) -> Result<RunManifest, EvalError> {
        let _lock = self.store.lock_run(run_id)?;
        let manifest = self.store.load_manifest(run_id)?;
        // Every submission attempt counts, not only the latest: a rejected
        // retry does not hide an earlier uncertain or successful one.
        if self
            .store
            .load_submissions(run_id)?
            .iter()
            .any(|record| !record.state.is_definitely_unrecorded())
        {
            return Err(EvalError::AlreadySubmitted(run_id.to_owned()));
        }
        if let Some(refusal) = self.agent.cost_refusal() {
            return Err(EvalError::CostPolicy(refusal));
        }
        self.admit_experiment(&manifest)?;
        let budget = self.agent.limits().max_cost_usd_per_run;
        let ceiling = self.agent.task_cost_ceiling();
        // We hold the lock, so no live process owns an unfinished attempt:
        // any start without a terminal record belongs to a dead process.
        let reconciled = self.store.reconcile(run_id, ceiling)?;
        if !reconciled.is_empty() {
            tracing::warn!(run_id, attempts = ?reconciled, "recorded interrupted attempts at their reservation");
        }
        let manifest = self.store.set_status(run_id, RunStatus::Running)?;
        let notify = |event: Progress| {
            if let Some(sink) = &progress {
                sink(event);
            }
        };

        let mut ledger = Ledger::default();
        for attempt in self.store.load_all_attempts(run_id)? {
            ledger.spent += self.charge(&attempt);
            ledger.incomplete |= Self::incomplete(&attempt);
        }
        let mut queue = VecDeque::new();
        for question in &manifest.questions {
            match self.store.load_result(run_id, &question.task_id)? {
                Some(result)
                    if !matches!(
                        result.status,
                        TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Interrupted
                    ) => {}
                _ => queue.push_back(question.clone()),
            }
        }
        notify(Progress::Started {
            run_id: run_id.to_owned(),
            total: manifest.questions.len(),
            pending: queue.len(),
        });

        let concurrency = self.agent.limits().concurrency.max(1);
        let mut running = FuturesUnordered::new();
        let mut halt: Option<Halt> = None;
        let mut storage_errors = Vec::new();
        loop {
            if running.is_empty() {
                ledger.reserved = 0.0;
            }
            while halt.is_none() && running.len() < concurrency {
                if control.abort.is_cancelled() {
                    halt = Some(Halt::Abort);
                    break;
                }
                if control.stop.is_cancelled() {
                    halt = Some(Halt::Stop);
                    break;
                }
                if queue.is_empty() {
                    break;
                }
                let reservation = match ledger.admission(budget, ceiling) {
                    Admission::Admit(reservation) => reservation,
                    Admission::Wait => break,
                    Admission::Unaffordable => {
                        tracing::warn!(
                            spent = ledger.spent,
                            ceiling,
                            budget,
                            "run cost cap: the next task cannot fit; no further tasks start"
                        );
                        halt = Some(Halt::Budget);
                        break;
                    }
                };
                let Some(question) = queue.pop_front() else {
                    break;
                };
                let run_attempt = match self.start_attempt(run_id, &question, reservation) {
                    Ok(run_attempt) => run_attempt,
                    Err(error) => {
                        tracing::error!(%error, task_id = %question.task_id, "could not persist the attempt start; no task starts");
                        storage_errors.push(format!("{}: {error}", question.task_id));
                        halt = Some(Halt::Storage);
                        break;
                    }
                };
                ledger.reserved += reservation.unwrap_or(0.0);
                notify(Progress::TaskStarted {
                    task_id: question.task_id.clone(),
                });
                let abort = control.abort.clone();
                running.push(async move {
                    let result = self.solve(&question, abort).await;
                    (run_attempt, reservation, result)
                });
            }
            if running.is_empty() {
                break;
            }
            tokio::select! {
                Some((run_attempt, reservation, mut result)) = running.next() => {
                    result.run_attempt = run_attempt;
                    result.provenance = Some(self.provenance());
                    if let Err(error) = self.store.save_attempt(run_id, &result) {
                        // The work happened but its record is lost: charge
                        // the whole reservation rather than nothing.
                        ledger.settle(reservation, reservation.unwrap_or(0.0).max(self.charge(&result)), true);
                        tracing::error!(%error, task_id = %result.task_id, "could not save task result; stopping the run");
                        storage_errors.push(format!("{}: {error}", result.task_id));
                        halt = Some(Halt::Storage);
                        continue;
                    }
                    ledger.settle(reservation, self.charge(&result), Self::incomplete(&result));
                    // Answers are evaluation evidence, not operational log content.
                    tracing::info!(
                        task_id = %result.task_id,
                        status = ?result.status,
                        has_answer = result.answer.is_some(),
                        duration_ms = result.duration_ms,
                        tool_calls = result.tool_calls,
                        "task finished"
                    );
                    notify(Progress::TaskFinished {
                        task_id: result.task_id.clone(),
                        status: result.status,
                        has_answer: result.answer.is_some(),
                    });
                }
                () = control.stop.cancelled(), if halt.is_none() => {
                    halt = Some(Halt::Stop);
                }
                () = control.abort.cancelled(), if halt != Some(Halt::Abort) && halt != Some(Halt::Storage) => {
                    halt = Some(Halt::Abort);
                }
            }
        }

        if !storage_errors.is_empty() {
            let _ = self.store.update_manifest(run_id, |manifest| {
                manifest.status = RunStatus::StorageFailed;
                manifest.note = Some(storage_errors.join("; "));
            });
            notify(Progress::Finished {
                run_id: run_id.to_owned(),
                status: RunStatus::StorageFailed,
            });
            return Err(EvalError::Storage {
                run_id: run_id.to_owned(),
                errors: storage_errors,
            });
        }

        let complete = manifest.questions.iter().try_fold(true, |all, question| {
            self.store
                .load_result(run_id, &question.task_id)
                .map(|result| {
                    all && result.is_some_and(|result| {
                        !matches!(
                            result.status,
                            TaskStatus::Cancelled | TaskStatus::Interrupted
                        )
                    })
                })
        })?;
        let (status, note) = if control.abort.is_cancelled() {
            (
                RunStatus::Aborted,
                Some("aborted by the operator".to_owned()),
            )
        } else if control.stop.is_cancelled() {
            (
                RunStatus::Cancelled,
                Some("stopped by the operator".to_owned()),
            )
        } else if halt == Some(Halt::Budget) {
            (
                RunStatus::BudgetExhausted,
                Some(format!(
                    "${:.2} charged; the next task's cost ceiling (${:.2}) would exceed the run cap even with nothing reserved",
                    ledger.spent,
                    ceiling.unwrap_or(0.0)
                )),
            )
        } else if complete {
            (RunStatus::Completed, None)
        } else {
            (
                RunStatus::Incomplete,
                Some("some tasks have no result".to_owned()),
            )
        };
        let incomplete_costs = ledger.incomplete;
        let manifest = self.store.update_manifest(run_id, |manifest| {
            manifest.status = status;
            manifest.note = match (note, incomplete_costs) {
                (Some(note), true) => Some(format!("{note}; cost estimate incomplete")),
                (None, true) => Some("cost estimate incomplete".to_owned()),
                (note, false) => note,
            };
        })?;
        notify(Progress::Finished {
            run_id: run_id.to_owned(),
            status,
        });
        Ok(manifest)
    }

    /// Download the attachment (if any) and solve one task, all within the
    /// task's deadline.
    pub async fn solve(&self, question: &Question, abort: CancellationToken) -> TaskResult {
        let control = TaskControl {
            deadline: std::time::Instant::now() + self.agent.limits().task_timeout,
            abort,
        };
        let download =
            tokio::time::timeout_at(control.deadline.into(), self.gaia.attachment(question));
        let attachment = tokio::select! {
            () = control.abort.cancelled() => {
                return failed(question, &self.agent.model.reference, TaskStatus::Cancelled, "aborted during the attachment download".to_owned());
            }
            download = download => download,
        };
        match attachment {
            Ok(Ok(attachment)) => self.agent.solve_with(question, attachment, control).await,
            Ok(Err(error)) => failed(
                question,
                &self.agent.model.reference,
                TaskStatus::Failed,
                format!("attachment download failed: {error}"),
            ),
            Err(_) => failed(
                question,
                &self.agent.model.reference,
                TaskStatus::Failed,
                "the attachment download exceeded the task deadline".to_owned(),
            ),
        }
    }
}

fn failed(question: &Question, model: &str, status: TaskStatus, error: String) -> TaskResult {
    let now = chrono::Utc::now();
    TaskResult {
        task_id: question.task_id.clone(),
        question: question.question.clone(),
        attachment: None,
        model: model.to_owned(),
        status,
        answer: None,
        raw_answer: None,
        final_message: None,
        error: Some(error),
        started_at: now,
        finished_at: now,
        duration_ms: 0,
        input_tokens: 0,
        output_tokens: 0,
        estimated_cost_usd: Some(0.0),
        model_calls: 0,
        tool_calls: 0,
        skipped_tool_calls: 0,
        attempts: 0,
        accounting: crate::agent::budget::Accounting {
            complete: true,
            ..Default::default()
        },
        sources: Vec::new(),
        run_attempt: 1,
        provenance: None,
        trace: Vec::new(),
    }
}
