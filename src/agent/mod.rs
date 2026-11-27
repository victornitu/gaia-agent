//! The GAIA agent: one Rig agent per task, equipped with the toolkit and
//! governed by deterministic budgets.
//!
//! Division of labour:
//!
//! * **Rig** runs the agent loop: it sends the preamble, history and tool
//!   definitions to the provider, decodes tool calls, validates and
//!   deserializes arguments into each tool's `Args` type, dispatches the
//!   tools, threads results back into the conversation and stops at
//!   `max_turns`.
//! * **This module** decides what goes in (prompt, attachment, tools),
//!   bounds the run (governor hook, wall-clock timeout, transient-error
//!   retries), and turns the model's free text into a validated answer.

pub mod answer;
pub mod budget;
pub mod governor;
pub mod model;
pub mod prompts;

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use rig::completion::{CacheRetention, GenerationOptions, PromptError, Usage};
use rig::message::ToolChoice;
use rig::message::{DocumentSourceKind, Image, ImageMediaType, Message, UserContent};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::attachments::{self, FileKind};
use crate::config::{Limits, ModelConfig};
use crate::gaia::{Attachment, Question};
use crate::redact::Redactor;
use crate::tools::attachment::LoadedAttachment;
use crate::tools::{Services, Source, TaskContext, Toolkit};
use budget::{Accounting, CostModel, TaskLedger};
use governor::{FALLBACK_OUTPUT_TOKENS, Governor, TraceEvent, total_tokens};
pub use model::ModelHandle;

/// How a task ended.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// The model produced an answer line.
    Answered,
    /// The run ended (budget, turns, timeout) and the answer came from the
    /// forced-answer fallback.
    AnsweredAfterLimit,
    /// No answer could be extracted, or the answer was quarantined.
    NoAnswer,
    /// The run failed (provider error, configuration problem).
    Failed,
    /// Cancelled by the operator.
    Cancelled,
    /// The process stopped during the attempt (found by recovery). Its
    /// spend is unknown and charged at its reservation.
    Interrupted,
}

impl TaskStatus {
    pub fn has_answer(self) -> bool {
        matches!(self, Self::Answered | Self::AnsweredAfterLimit)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AttachmentInfo {
    pub file_name: String,
    pub kind: FileKind,
    pub size_bytes: usize,
    pub sha256: String,
}

/// Everything recorded about one attempt at one task.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub question: String,
    pub attachment: Option<AttachmentInfo>,
    pub model: String,
    pub status: TaskStatus,
    /// The validated answer to submit.
    pub answer: Option<String>,
    /// The answer as the model wrote it, before normalisation. Withheld
    /// when the answer was quarantined.
    pub raw_answer: Option<String>,
    /// The model's final visible message, redacted.
    pub final_message: Option<String>,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Known estimated cost (model plus priced secondary services). See
    /// `accounting.complete` for whether anything is missing from it.
    pub estimated_cost_usd: Option<f64>,
    pub model_calls: u32,
    pub tool_calls: u32,
    pub skipped_tool_calls: u32,
    /// Conversations started for this task (1 + transient-error retries).
    pub attempts: u32,
    #[serde(default)]
    pub accounting: Accounting,
    /// External sources the tools consulted.
    #[serde(default)]
    pub sources: Vec<Source>,
    /// The run-level attempt number of this record (1 for the first time
    /// the runner executed the task, 2 after a resume re-ran it, ...).
    #[serde(default = "first_attempt")]
    pub run_attempt: u32,
    /// The experiment and the build that executed this attempt, set by the
    /// evaluation runner.
    #[serde(default)]
    pub provenance: Option<AttemptProvenance>,
    pub trace: Vec<TraceEvent>,
}

/// What executed one attempt. After a resume with an allowed source change,
/// attempts of one run can differ here, and submission candidates list
/// every build their answers came from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AttemptProvenance {
    pub experiment_fingerprint: String,
    pub source_commit: String,
    pub source_sha256: String,
}

fn first_attempt() -> u32 {
    1
}

/// The execution envelope of one task.
#[derive(Clone, Debug)]
pub struct TaskControl {
    /// Absolute deadline covering attachment preparation, every attempt,
    /// back-off and the forced answer.
    pub deadline: Instant,
    /// Immediate interruption requested by the operator.
    pub abort: CancellationToken,
}

impl TaskControl {
    pub fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            abort: CancellationToken::new(),
        }
    }
}

pub struct GaiaAgent {
    pub model: ModelHandle,
    pub model_config: ModelConfig,
    pub services: Services,
    pub redactor: Redactor,
}

/// Outcome of one Rig run, before fallbacks.
enum RunOutcome {
    Finished(String),
    Limited {
        history: Vec<Message>,
        reason: String,
        /// The governor stopped the run and already traced why.
        traced: bool,
    },
    Failed(Box<PromptError>),
    TimedOut,
    Aborted,
}

/// Time kept back from research for the forced answer.
pub fn fallback_time_reserve(task_timeout: Duration) -> Duration {
    (task_timeout / 5).min(Duration::from_secs(60))
}

impl GaiaAgent {
    pub fn new(
        model: ModelHandle,
        model_config: ModelConfig,
        services: Services,
        redactor: Redactor,
    ) -> Self {
        Self {
            model,
            model_config,
            services,
            redactor,
        }
    }

    pub fn limits(&self) -> &Limits {
        &self.services.limits
    }

    /// The prices known for this agent's configuration.
    pub fn cost_model(&self) -> CostModel {
        CostModel::new(self.model.pricing(), self.limits())
    }

    /// Why this configuration may not spend money, under the unknown-cost
    /// policy; `None` if it may.
    pub fn cost_refusal(&self) -> Option<String> {
        self.cost_model()
            .refusal(self.limits(), self.services.enabled_services())
    }

    /// The most one task may cost, for run-level reservations.
    pub fn task_cost_ceiling(&self) -> Option<f64> {
        self.cost_model()
            .task_ceiling(self.limits(), self.model_config.max_output_tokens)
    }

    /// Solve one task with a fresh deadline of `task_timeout`.
    pub async fn solve(&self, question: &Question, attachment: Option<Attachment>) -> TaskResult {
        let control = TaskControl::new(self.services.limits.task_timeout);
        self.solve_with(question, attachment, control).await
    }

    /// Solve one task within `control`'s envelope. Never returns an error:
    /// failures are recorded in the result so batch evaluation continues.
    pub async fn solve_with(
        &self,
        question: &Question,
        attachment: Option<Attachment>,
        control: TaskControl,
    ) -> TaskResult {
        let started_at = Utc::now();
        let clock = Instant::now();
        let limits = &self.services.limits;
        // One spend authority per task, shared by the governor (model
        // requests) and the tools (secondary services).
        let ledger = Arc::new(TaskLedger::new(self.cost_model(), limits));
        let governor = Governor::new(
            limits.clone(),
            self.model.pricing().cloned(),
            self.model_config.max_output_tokens,
            self.redactor.clone(),
            ledger.clone(),
        )
        .with_request_limits(self.model.request_limits());
        let research_deadline = control
            .deadline
            .checked_sub(fallback_time_reserve(limits.task_timeout))
            .unwrap_or(clock);

        if let Some(refusal) = self.cost_refusal() {
            let task = TaskContext::new(
                &question.question,
                None,
                ledger.clone(),
                Some(control.deadline),
            );
            return self.finish(
                question,
                None,
                &task,
                &governor,
                started_at,
                clock,
                0,
                (TaskStatus::Failed, None, Some(refusal)),
            );
        }

        // Parsing and copying the attachment is blocking work; it counts
        // against the task deadline like everything else.
        let prepared = match attachment {
            None => Ok(None),
            Some(attachment) => {
                let preparing =
                    tokio::task::spawn_blocking(move || LoadedAttachment::prepare(attachment));
                match tokio::time::timeout_at(control.deadline.into(), preparing).await {
                    Ok(Ok(loaded)) => Ok(Some(loaded)),
                    Ok(Err(error)) => Err(format!("attachment preparation failed: {error}")),
                    Err(_) => Err("attachment preparation exceeded the task deadline".to_owned()),
                }
            }
        };
        let loaded = match prepared {
            Ok(loaded) => loaded,
            Err(error) => {
                let task = TaskContext::new(
                    &question.question,
                    None,
                    ledger.clone(),
                    Some(control.deadline),
                );
                return self.finish(
                    question,
                    None,
                    &task,
                    &governor,
                    started_at,
                    clock,
                    0,
                    (TaskStatus::Failed, None, Some(error)),
                );
            }
        };
        let attachment_info = loaded.as_ref().map(|loaded| AttachmentInfo {
            file_name: loaded.file_name.clone(),
            kind: loaded.kind,
            size_bytes: loaded.bytes.len(),
            sha256: loaded.sha256.clone(),
        });
        let task = Arc::new(
            TaskContext::new(
                &question.question,
                loaded,
                ledger.clone(),
                Some(control.deadline),
            )
            .with_images(self.model.accepts_images()),
        );

        let mut attempts = 0;
        let outcome = loop {
            attempts += 1;
            governor.begin_attempt(attempts);
            let run = self.run_once(question, task.clone(), governor.clone());
            let outcome = tokio::select! {
                () = control.abort.cancelled() => RunOutcome::Aborted,
                outcome = tokio::time::timeout_at(research_deadline.into(), run) => {
                    outcome.unwrap_or(RunOutcome::TimedOut)
                }
            };
            match outcome {
                RunOutcome::Finished(text) => break (TaskStatus::Answered, Some(text), None),
                RunOutcome::Limited {
                    history,
                    reason,
                    traced,
                } => {
                    if !traced {
                        governor.push(TraceEvent::BudgetStop {
                            at_ms: governor.at_ms(),
                            reason: reason.clone(),
                        });
                    }
                    break self.fallback(&governor, &control, history, reason).await;
                }
                RunOutcome::TimedOut => {
                    governor.settle_in_flight("the request was abandoned at the research deadline");
                    let reason = format!(
                        "research time ran out (task limit {:?})",
                        limits.task_timeout
                    );
                    governor.push(TraceEvent::BudgetStop {
                        at_ms: governor.at_ms(),
                        reason: reason.clone(),
                    });
                    let history = governor.with_state(|state| state.snapshot.clone());
                    match history {
                        Some(history) => {
                            break self.fallback(&governor, &control, history, reason).await;
                        }
                        None => break (TaskStatus::NoAnswer, None, Some(reason)),
                    }
                }
                RunOutcome::Aborted => {
                    break self.aborted(&governor);
                }
                RunOutcome::Failed(error) => {
                    let message = self.redactor.redact(&error.to_string());
                    governor.settle_in_flight(&format!("the request failed: {message}"));
                    let backoff = Duration::from_secs(5 * u64::from(attempts));
                    let retryable = is_transient(&error) && attempts <= limits.task_retries;
                    if !retryable {
                        break (TaskStatus::Failed, None, Some(message));
                    }
                    if Instant::now() + backoff >= research_deadline {
                        break (
                            TaskStatus::Failed,
                            None,
                            Some(format!(
                                "{message}; no time left before the deadline to retry"
                            )),
                        );
                    }
                    tracing::warn!(task_id = %question.task_id, attempt = attempts, error = %message, "transient failure; retrying task");
                    tokio::select! {
                        () = control.abort.cancelled() => break self.aborted(&governor),
                        () = tokio::time::sleep(backoff) => continue,
                    }
                }
            }
        };
        self.finish(
            question,
            attachment_info,
            &task,
            &governor,
            started_at,
            clock,
            attempts,
            outcome,
        )
    }

    fn aborted(&self, governor: &Governor) -> (TaskStatus, Option<String>, Option<String>) {
        governor.settle_in_flight("the request was abandoned when the operator aborted the run");
        governor.push(TraceEvent::Cancelled {
            at_ms: governor.at_ms(),
            reason: "aborted by the operator".to_owned(),
        });
        (
            TaskStatus::Cancelled,
            None,
            Some("aborted by the operator; requests already sent may still be billed".to_owned()),
        )
    }

    /// The forced answer, if the remaining budget allows one.
    async fn fallback(
        &self,
        governor: &Governor,
        control: &TaskControl,
        history: Vec<Message>,
        reason: String,
    ) -> (TaskStatus, Option<String>, Option<String>) {
        if let Err(why) = governor.enter_fallback() {
            return (TaskStatus::NoAnswer, None, Some(format!("{reason}; {why}")));
        }
        let run = self.force_answer(history, governor.clone());
        let outcome = tokio::select! {
            () = control.abort.cancelled() => return self.aborted(governor),
            outcome = tokio::time::timeout_at(control.deadline.into(), run) => outcome,
        };
        match outcome {
            Ok(Ok(text)) => (TaskStatus::AnsweredAfterLimit, Some(text), Some(reason)),
            Ok(Err(error)) => {
                governor.settle_in_flight("the forced-answer request failed");
                (
                    TaskStatus::NoAnswer,
                    None,
                    Some(format!("{reason}; fallback failed: {error}")),
                )
            }
            Err(_) => {
                governor
                    .settle_in_flight("the forced-answer request was abandoned at the deadline");
                (
                    TaskStatus::NoAnswer,
                    None,
                    Some(format!(
                        "{reason}; the forced answer did not finish before the deadline"
                    )),
                )
            }
        }
    }

    /// Turn the outcome and the governor's records into a result.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        question: &Question,
        attachment: Option<AttachmentInfo>,
        task: &TaskContext,
        governor: &Governor,
        started_at: DateTime<Utc>,
        clock: Instant,
        attempts: u32,
        (status, final_message, mut error): (TaskStatus, Option<String>, Option<String>),
    ) -> TaskResult {
        let mut raw_answer = final_message
            .as_deref()
            .and_then(answer::extract_final_answer);
        let mut answer = raw_answer
            .as_deref()
            .map(answer::normalize)
            .filter(|answer| !answer.is_empty());
        // An answer that contains a credential is never rewritten into
        // something else and submitted: it is withheld.
        if raw_answer
            .as_deref()
            .is_some_and(|raw| self.redactor.contains_protected(raw))
        {
            raw_answer = None;
            answer = None;
            error = Some("the answer was quarantined: it contains a protected value".to_owned());
        }
        let status = if status.has_answer() && answer.is_none() {
            TaskStatus::NoAnswer
        } else {
            status
        };
        let state = governor.state();
        let state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The same ledger that admitted every operation produces the totals.
        let accounting = task.ledger.accounting(state.model_requests);
        let model_cost_usd = accounting.model_cost_usd;
        let service_cost_usd = accounting.service_cost_usd;
        TaskResult {
            task_id: question.task_id.clone(),
            question: question.question.clone(),
            attachment,
            model: self.model.reference.clone(),
            status,
            answer,
            raw_answer,
            final_message: final_message.map(|text| self.redactor.redact(&text)),
            error: error.map(|error| self.redactor.redact(&error)),
            started_at,
            finished_at: Utc::now(),
            duration_ms: elapsed_ms(clock),
            input_tokens: state.usage.input_tokens.unwrap_or(0),
            output_tokens: state.usage.output_tokens.unwrap_or(0),
            estimated_cost_usd: model_cost_usd.map(|cost| cost + service_cost_usd.unwrap_or(0.0)),
            model_calls: state.model_calls,
            tool_calls: state.tool_calls,
            skipped_tool_calls: state.skipped_tool_calls,
            attempts,
            accounting,
            // Queries and URLs come from the model; redact them like the trace.
            sources: task
                .sources()
                .into_iter()
                .map(|source| Source {
                    reference: self.redactor.redact(&source.reference),
                    ..source
                })
                .collect(),
            run_attempt: 1,
            provenance: None,
            trace: state.events.clone(),
        }
    }

    fn build_agent(&self, task: Arc<TaskContext>, governor: Governor) -> rig::Agent {
        let mut builder = rig::AgentBuilder::new(self.model.model.clone())
            .preamble(prompts::PREAMBLE)
            .max_tokens(self.model_config.max_output_tokens)
            .add_hook(governor);
        if let Some(temperature) = self.model_config.temperature {
            builder = builder.temperature(temperature);
        }
        Toolkit {
            services: self.services.clone(),
            task,
        }
        .register(builder)
        .build()
    }

    fn prompt_message(&self, question: &Question, task: &TaskContext) -> Message {
        let tools = self.services.enabled_tools();
        let attachment = task
            .attachment
            .as_ref()
            .map(|loaded| (loaded.file_name.as_str(), loaded.kind));
        let image = task
            .attachment
            .as_ref()
            .filter(|loaded| loaded.kind == FileKind::Image && self.model.accepts_images())
            .and_then(|loaded| image_content(&loaded.bytes));
        let mut content = vec![UserContent::text(prompts::task_prompt(
            question,
            attachment,
            &tools,
            image.is_some(),
        ))];
        content.extend(image);
        Message::User { content }
    }

    /// Provider options: prompt caching (the conversation prefix is re-sent
    /// every turn, so caching cuts input cost) and optional reasoning effort.
    fn generation_options(&self) -> GenerationOptions {
        let mut options = GenerationOptions::default();
        if self.model_config.prompt_cache {
            options = options.cache(self.cache_retention());
        }
        if let Some(effort) = self.model_config.reasoning_effort {
            options = options.reasoning(effort);
        }
        options
    }

    /// The shortest cache retention the model honours: `Short` unless the
    /// catalog lists only longer ones. Rig refuses a retention the catalog
    /// says a model does not keep (GPT-5.5 keeps 24 hours only), which made
    /// every request of the default configuration fail for such a model.
    fn cache_retention(&self) -> CacheRetention {
        let listed = self
            .model
            .spec
            .as_ref()
            .filter(|_| !self.model.connection.is_custom())
            .map(|spec| spec.caching.retention.as_slice())
            .unwrap_or_default();
        if listed.is_empty() || listed.contains(&CacheRetention::Short) {
            CacheRetention::Short
        } else if listed.contains(&CacheRetention::Long) {
            CacheRetention::Long
        } else {
            CacheRetention::Short
        }
    }

    /// One conversation. Deadlines and abort are applied by the caller.
    async fn run_once(
        &self,
        question: &Question,
        task: Arc<TaskContext>,
        governor: Governor,
    ) -> RunOutcome {
        let agent = self.build_agent(task.clone(), governor);
        let prompt = self.prompt_message(question, &task);
        let run = agent
            .prompt(prompt)
            .max_turns(self.services.limits.max_turns)
            .options(self.generation_options());
        match run.await {
            Ok(response) => RunOutcome::Finished(response.output()),
            Err(PromptError::MaxTurns {
                chat_history,
                max_turns,
                ..
            }) => RunOutcome::Limited {
                history: chat_history,
                reason: format!("reached the limit of {max_turns} turns"),
                traced: false,
            },
            Err(PromptError::Cancelled {
                chat_history,
                reason,
            }) => RunOutcome::Limited {
                history: chat_history,
                reason,
                traced: true,
            },
            Err(error) => RunOutcome::Failed(Box::new(error)),
        }
    }

    /// One tool-free model call asking for the best answer from the evidence
    /// already in the conversation. Governed by the same task budget.
    async fn force_answer(
        &self,
        history: Vec<Message>,
        governor: Governor,
    ) -> Result<String, String> {
        let agent = rig::AgentBuilder::new(self.model.model.clone())
            .preamble(prompts::PREAMBLE)
            .max_tokens(FALLBACK_OUTPUT_TOKENS.min(self.model_config.max_output_tokens))
            .add_hook(governor)
            .build();
        agent
            .prompt(prompts::FORCE_ANSWER)
            .history(history)
            .max_turns(1)
            .tool_choice(ToolChoice::None)
            .await
            .map(|response| response.output())
            .map_err(|error| self.redactor.redact(&error.to_string()))
    }
}

/// Whether a failed attempt may succeed if repeated. Rig 0.47 reports most
/// provider failures as a relayed [`PromptError::Report`]; an earlier
/// version of this function only looked at `Provider`, so transient errors
/// were never retried (found while verifying review finding P1-01).
fn is_transient(error: &PromptError) -> bool {
    match error {
        PromptError::Provider(provider) => provider.is_retryable(),
        PromptError::Report(report) => report.is_retryable(),
        _ => false,
    }
}

fn elapsed_ms(clock: Instant) -> u64 {
    u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn image_content(bytes: &[u8]) -> Option<UserContent> {
    let media_type = match attachments::image_media_type(bytes)? {
        "image/png" => ImageMediaType::PNG,
        "image/jpeg" => ImageMediaType::JPEG,
        "image/gif" => ImageMediaType::GIF,
        "image/webp" => ImageMediaType::WEBP,
        _ => return None,
    };
    Some(UserContent::Image(Image {
        data: DocumentSourceKind::base64(base64::engine::general_purpose::STANDARD.encode(bytes)),
        media_type: Some(media_type),
        detail: None,
        native: None,
    }))
}

/// Tokens of a result, for budget displays.
pub fn result_tokens(result: &TaskResult) -> u64 {
    total_tokens(
        &Usage::new()
            .input_tokens(result.input_tokens)
            .output_tokens(result.output_tokens),
    )
}
