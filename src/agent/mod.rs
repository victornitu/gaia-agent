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

use crate::attachments::{self, FileKind};
use crate::config::{Limits, ModelConfig};
use crate::gaia::{Attachment, Question};
use crate::redact::Redactor;
use crate::tools::attachment::LoadedAttachment;
use crate::tools::text::PageCache;
use crate::tools::{Services, TaskContext, Toolkit};
use governor::{Governor, TraceEvent, total_tokens};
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
    /// No answer could be extracted.
    NoAnswer,
    /// The run failed (provider error, configuration problem).
    Failed,
    /// Cancelled by the operator.
    Cancelled,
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
    /// The answer as the model wrote it, before normalisation.
    pub raw_answer: Option<String>,
    /// The model's final visible message.
    pub final_message: Option<String>,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub model_calls: u32,
    pub tool_calls: u32,
    pub skipped_tool_calls: u32,
    pub attempts: u32,
    pub trace: Vec<TraceEvent>,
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
    },
    Failed(Box<PromptError>),
    TimedOut,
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

    /// Solve one task. Never returns an error: failures are recorded in the
    /// result so batch evaluation continues.
    pub async fn solve(&self, question: &Question, attachment: Option<Attachment>) -> TaskResult {
        let started_at = Utc::now();
        let clock = Instant::now();
        let loaded = attachment.map(LoadedAttachment::prepare);
        let attachment_info = loaded.as_ref().map(|loaded| AttachmentInfo {
            file_name: loaded.file_name.clone(),
            kind: loaded.kind,
            size_bytes: loaded.bytes.len(),
            sha256: loaded.sha256.clone(),
        });
        let task = Arc::new(TaskContext {
            attachment: loaded,
            pages: PageCache::default(),
        });

        let mut attempts = 0;
        let mut usage = Usage::new();
        let mut trace = Vec::new();
        let mut counters = (0u32, 0u32, 0u32);
        let (status, final_message, error) = loop {
            attempts += 1;
            let governor = Governor::new(self.services.limits.clone(), self.redactor.clone());
            let outcome = self
                .run_once(question, task.clone(), governor.clone())
                .await;
            let (state_usage, events, calls) = {
                let state = governor.state();
                let state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (
                    state.usage,
                    state.events.clone(),
                    (
                        state.model_calls,
                        state.tool_calls,
                        state.skipped_tool_calls,
                    ),
                )
            };
            usage += state_usage;
            trace.extend(events);
            counters = (
                counters.0 + calls.0,
                counters.1 + calls.1,
                counters.2 + calls.2,
            );

            match outcome {
                RunOutcome::Finished(text) => break (TaskStatus::Answered, Some(text), None),
                RunOutcome::Limited { history, reason } => {
                    trace.push(TraceEvent::BudgetStop {
                        at_ms: elapsed_ms(clock),
                        reason: reason.clone(),
                    });
                    let (text, extra) = self.force_answer(history).await;
                    usage += extra;
                    counters.0 += 1;
                    break match text {
                        Ok(text) => (TaskStatus::AnsweredAfterLimit, Some(text), Some(reason)),
                        Err(error) => (
                            TaskStatus::NoAnswer,
                            None,
                            Some(format!("{reason}; fallback failed: {error}")),
                        ),
                    };
                }
                RunOutcome::TimedOut => {
                    let reason = format!(
                        "task timed out after {:?}",
                        self.services.limits.task_timeout
                    );
                    break (TaskStatus::NoAnswer, None, Some(reason));
                }
                RunOutcome::Failed(error) => {
                    let transient = is_transient(&error);
                    let message = self.redactor.redact(&error.to_string());
                    if transient && attempts <= self.services.limits.task_retries {
                        tracing::warn!(task_id = %question.task_id, attempt = attempts, error = %message, "transient failure; retrying task");
                        tokio::time::sleep(Duration::from_secs(5 * u64::from(attempts))).await;
                        continue;
                    }
                    break (TaskStatus::Failed, None, Some(message));
                }
            }
        };

        let raw_answer = final_message
            .as_deref()
            .and_then(answer::extract_final_answer);
        let answer = raw_answer
            .as_deref()
            .map(answer::normalize)
            .filter(|answer| !answer.is_empty());
        let status = if status.has_answer() && answer.is_none() {
            TaskStatus::NoAnswer
        } else {
            status
        };

        TaskResult {
            task_id: question.task_id.clone(),
            question: question.question.clone(),
            attachment: attachment_info,
            model: self.model.reference.clone(),
            status,
            answer,
            raw_answer,
            final_message: final_message.map(|text| self.redactor.redact(&text)),
            error,
            started_at,
            finished_at: Utc::now(),
            duration_ms: elapsed_ms(clock),
            input_tokens: usage.input_tokens.unwrap_or(0),
            output_tokens: usage.output_tokens.unwrap_or(0),
            estimated_cost_usd: self.model.estimate_cost(&usage),
            model_calls: counters.0,
            tool_calls: counters.1,
            skipped_tool_calls: counters.2,
            attempts,
            trace,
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
        let mut content = vec![UserContent::text(prompts::task_prompt(
            question, attachment, &tools,
        ))];
        if let Some(loaded) = &task.attachment
            && loaded.kind == FileKind::Image
            && self.model.accepts_images()
            && let Some(image) = image_content(&loaded.bytes)
        {
            content.push(image);
        }
        Message::User { content }
    }

    /// Provider options: prompt caching (the conversation prefix is re-sent
    /// every turn, so caching cuts input cost) and optional reasoning effort.
    fn generation_options(&self) -> GenerationOptions {
        let mut options = GenerationOptions::default();
        if self.model_config.prompt_cache {
            options = options.cache(CacheRetention::Short);
        }
        if let Some(effort) = self.model_config.reasoning_effort {
            options = options.reasoning(effort);
        }
        options
    }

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
        match tokio::time::timeout(self.services.limits.task_timeout, run).await {
            Err(_) => RunOutcome::TimedOut,
            Ok(Ok(response)) => RunOutcome::Finished(response.output()),
            Ok(Err(PromptError::MaxTurns {
                chat_history,
                max_turns,
                ..
            })) => RunOutcome::Limited {
                history: chat_history,
                reason: format!("reached the limit of {max_turns} turns"),
            },
            Ok(Err(PromptError::Cancelled {
                chat_history,
                reason,
            })) => RunOutcome::Limited {
                history: chat_history,
                reason,
            },
            Ok(Err(error)) => RunOutcome::Failed(Box::new(error)),
        }
    }

    /// One tool-free model call asking for the best answer from the evidence
    /// already in the conversation.
    async fn force_answer(&self, history: Vec<Message>) -> (Result<String, String>, Usage) {
        let agent = rig::AgentBuilder::new(self.model.model.clone())
            .preamble(prompts::PREAMBLE)
            .max_tokens(self.model_config.max_output_tokens.min(2_048))
            .build();
        let run = agent
            .prompt(prompts::FORCE_ANSWER)
            .history(history)
            .max_turns(1)
            .tool_choice(ToolChoice::None);
        match tokio::time::timeout(Duration::from_secs(120), run).await {
            Ok(Ok(response)) => {
                let usage = response.usage();
                (Ok(response.output()), usage)
            }
            Ok(Err(error)) => (Err(self.redactor.redact(&error.to_string())), Usage::new()),
            Err(_) => (Err("forced-answer call timed out".to_owned()), Usage::new()),
        }
    }
}

fn is_transient(error: &PromptError) -> bool {
    match error {
        PromptError::Provider(provider) => provider.is_retryable(),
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
