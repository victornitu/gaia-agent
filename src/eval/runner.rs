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
//!   fits. Known spend includes *every* persisted attempt, failed or
//!   cancelled ones too, across resumes. A request that never reported usage
//!   is charged at a conservative per-request estimate under the `refuse`
//!   policy (and at zero, flagged incomplete, under `allow`). At most
//!   `concurrency` model requests are outstanding at any time.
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

use std::sync::{Arc, Mutex};

use futures::StreamExt;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::experiment::{Compatibility, Experiment};
use super::store::{ResumeRecord, RunManifest, RunStatus, RunStore, StoreError};
use crate::agent::{GaiaAgent, TaskControl, TaskResult, TaskStatus};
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

/// Run-level spend: known estimates and reservations of running tasks.
#[derive(Debug, Default)]
struct Ledger {
    spent: f64,
    reserved: f64,
    incomplete: bool,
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

    /// Known spend of an attempt, charging unreported requests per policy.
    fn charge(&self, result: &TaskResult) -> f64 {
        let accounting = &result.accounting;
        let unknown = f64::from(accounting.requests_without_usage);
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
        result
            .estimated_cost_usd
            .unwrap_or_else(|| accounting.known_cost_usd())
            + unknown * per_unknown_request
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
        if let Some(record) = self.store.load_submission(run_id)?
            && !record.state.is_definitely_unrecorded()
        {
            return Err(EvalError::AlreadySubmitted(run_id.to_owned()));
        }
        if let Some(refusal) = self.agent.cost_refusal() {
            return Err(EvalError::CostPolicy(refusal));
        }
        self.admit_experiment(&manifest)?;
        let manifest = self.store.set_status(run_id, RunStatus::Running)?;
        let notify = |event: Progress| {
            if let Some(sink) = &progress {
                sink(event);
            }
        };

        let mut ledger = Ledger::default();
        for attempt in self.store.load_all_attempts(run_id)? {
            ledger.spent += self.charge(&attempt);
            ledger.incomplete |=
                !attempt.accounting.complete && attempt.accounting.model_requests > 0;
        }
        let mut pending = Vec::new();
        for question in &manifest.questions {
            match self.store.load_result(run_id, &question.task_id)? {
                Some(result)
                    if !matches!(result.status, TaskStatus::Failed | TaskStatus::Cancelled) => {}
                _ => pending.push(question.clone()),
            }
        }
        notify(Progress::Started {
            run_id: run_id.to_owned(),
            total: manifest.questions.len(),
            pending: pending.len(),
        });

        let budget = self.agent.limits().max_cost_usd_per_run;
        let ceiling = self.agent.task_cost_ceiling();
        let ledger = Arc::new(Mutex::new(ledger));
        let budget_hit = CancellationToken::new();
        let storage_failed = CancellationToken::new();
        let concurrency = self.agent.limits().concurrency.max(1);

        let mut results = futures::stream::iter(pending.into_iter().map(|question| {
            let control = control.clone();
            let ledger = ledger.clone();
            let budget_hit = budget_hit.clone();
            let storage_failed = storage_failed.clone();
            let notify = &notify;
            async move {
                if control.stop.is_cancelled()
                    || control.abort.is_cancelled()
                    || budget_hit.is_cancelled()
                    || storage_failed.is_cancelled()
                {
                    return None;
                }
                let reservation = match (budget, ceiling) {
                    (Some(budget), Some(ceiling)) => {
                        let mut ledger = lock_ledger(&ledger);
                        if ledger.spent + ledger.reserved + ceiling > budget {
                            tracing::warn!(
                                spent = ledger.spent,
                                reserved = ledger.reserved,
                                ceiling,
                                budget,
                                "run cost cap: not starting another task"
                            );
                            budget_hit.cancel();
                            return None;
                        }
                        ledger.reserved += ceiling;
                        ceiling
                    }
                    _ => 0.0,
                };
                notify(Progress::TaskStarted {
                    task_id: question.task_id.clone(),
                });
                let result = self.solve(&question, control.abort.clone()).await;
                let mut ledger = lock_ledger(&ledger);
                ledger.reserved -= reservation;
                ledger.spent += self.charge(&result);
                ledger.incomplete |=
                    !result.accounting.complete && result.accounting.model_requests > 0;
                Some(result)
            }
        }))
        .buffer_unordered(concurrency);

        let mut storage_errors = Vec::new();
        while let Some(result) = results.next().await {
            let Some(mut result) = result else { continue };
            let saved = self
                .store
                .load_attempts(run_id, &result.task_id)
                .map(|attempts| {
                    result.run_attempt = attempts
                        .iter()
                        .map(|attempt| attempt.run_attempt)
                        .max()
                        .unwrap_or(0)
                        + 1;
                })
                .and_then(|()| self.store.save_attempt(run_id, &result));
            if let Err(error) = saved {
                tracing::error!(%error, task_id = %result.task_id, "could not save task result; stopping the run");
                storage_errors.push(format!("{}: {error}", result.task_id));
                storage_failed.cancel();
                continue;
            }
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
                    all && result.is_some_and(|result| result.status != TaskStatus::Cancelled)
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
        } else if budget_hit.is_cancelled() {
            (
                RunStatus::BudgetExhausted,
                Some(format!(
                    "the next task's cost ceiling (${:.2}) would exceed the run cap",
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
        let incomplete_costs = lock_ledger(&ledger).incomplete;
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

fn lock_ledger(ledger: &Mutex<Ledger>) -> std::sync::MutexGuard<'_, Ledger> {
    ledger
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        trace: Vec::new(),
    }
}
