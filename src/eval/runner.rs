//! Batch evaluation: run the agent over a set of questions with bounded
//! concurrency, persisting each result as soon as it is known.
//!
//! The runner is deterministic orchestration around a probabilistic core:
//! which tasks run, in what order, how many at once, when to stop, and what
//! is saved are all decided here, never by the model.

use std::sync::Arc;

use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::store::{RunManifest, RunStatus, RunStore, StoreError};
use crate::agent::{GaiaAgent, TaskResult, TaskStatus};
use crate::gaia::{GaiaClient, Question};

/// Progress notifications, for the CLI and the web UI.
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
        answer: Option<String>,
    },
    Finished {
        run_id: String,
        status: RunStatus,
    },
}

pub type ProgressSink = Arc<dyn Fn(Progress) + Send + Sync>;

pub struct Evaluator {
    pub agent: Arc<GaiaAgent>,
    pub gaia: GaiaClient,
    pub store: RunStore,
}

impl Evaluator {
    /// Run (or resume) every task of `run_id` that has no saved result or
    /// whose saved result failed.
    pub async fn run(
        &self,
        run_id: &str,
        cancel: CancellationToken,
        progress: Option<ProgressSink>,
    ) -> Result<RunManifest, StoreError> {
        let manifest = self.store.set_status(run_id, RunStatus::Running)?;
        let notify = |event: Progress| {
            if let Some(sink) = &progress {
                sink(event);
            }
        };

        let mut pending = Vec::new();
        let mut spent = 0.0;
        for question in &manifest.questions {
            match self.store.load_result(run_id, &question.task_id)? {
                Some(result) if result.status != TaskStatus::Failed => {
                    spent += result.estimated_cost_usd.unwrap_or(0.0);
                }
                _ => pending.push(question.clone()),
            }
        }
        notify(Progress::Started {
            run_id: run_id.to_owned(),
            total: manifest.questions.len(),
            pending: pending.len(),
        });

        let budget = self.agent.limits().max_cost_usd_per_run;
        let spent = Arc::new(std::sync::Mutex::new(spent));
        let budget_hit = CancellationToken::new();
        let concurrency = self.agent.limits().concurrency.max(1);

        let mut results = futures::stream::iter(pending.into_iter().map(|question| {
            let cancel = cancel.clone();
            let spent = spent.clone();
            let budget_hit = budget_hit.clone();
            let notify = &notify;
            async move {
                // Checked when a task would start, so running tasks finish.
                if cancel.is_cancelled() || budget_hit.is_cancelled() {
                    return None;
                }
                if let Some(budget) = budget {
                    let so_far = *spent
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if so_far >= budget {
                        tracing::warn!(
                            so_far,
                            budget,
                            "run cost budget reached; not starting more tasks"
                        );
                        budget_hit.cancel();
                        return None;
                    }
                }
                notify(Progress::TaskStarted {
                    task_id: question.task_id.clone(),
                });
                let result = tokio::select! {
                    result = self.solve(&question) => result,
                    () = cancel.cancelled() => return None,
                };
                *spent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) +=
                    result.estimated_cost_usd.unwrap_or(0.0);
                Some(result)
            }
        }))
        .buffer_unordered(concurrency);

        while let Some(result) = results.next().await {
            let Some(result) = result else { continue };
            if let Err(error) = self.store.save_result(run_id, &result) {
                tracing::error!(%error, task_id = %result.task_id, "could not save task result");
            }
            tracing::info!(
                task_id = %result.task_id,
                status = ?result.status,
                answer = result.answer.as_deref().unwrap_or("-"),
                duration_ms = result.duration_ms,
                tool_calls = result.tool_calls,
                "task finished"
            );
            notify(Progress::TaskFinished {
                task_id: result.task_id.clone(),
                status: result.status,
                answer: result.answer.clone(),
            });
        }

        let status = if cancel.is_cancelled() {
            RunStatus::Cancelled
        } else if budget_hit.is_cancelled() {
            RunStatus::BudgetExhausted
        } else {
            RunStatus::Completed
        };
        let manifest = self.store.set_status(run_id, status)?;
        notify(Progress::Finished {
            run_id: run_id.to_owned(),
            status,
        });
        Ok(manifest)
    }

    /// Download the attachment (if any) and solve one task.
    pub async fn solve(&self, question: &Question) -> TaskResult {
        match self.gaia.attachment(question).await {
            Ok(attachment) => self.agent.solve(question, attachment).await,
            Err(error) => failed(
                question,
                &self.agent.model.reference,
                format!("attachment download failed: {error}"),
            ),
        }
    }
}

fn failed(question: &Question, model: &str, error: String) -> TaskResult {
    let now = chrono::Utc::now();
    TaskResult {
        task_id: question.task_id.clone(),
        question: question.question.clone(),
        attachment: None,
        model: model.to_owned(),
        status: TaskStatus::Failed,
        answer: None,
        raw_answer: None,
        final_message: None,
        error: Some(error),
        started_at: now,
        finished_at: now,
        duration_ms: 0,
        input_tokens: 0,
        output_tokens: 0,
        estimated_cost_usd: None,
        model_calls: 0,
        tool_calls: 0,
        skipped_tool_calls: 0,
        attempts: 1,
        trace: Vec::new(),
    }
}
