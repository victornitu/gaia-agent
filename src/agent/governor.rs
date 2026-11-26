//! The governor: one Rig [`AgentHook`] that enforces execution budgets and
//! records an execution trace.
//!
//! Rig calls the hook at fixed points of its agent loop:
//!
//! | Rig event | What the governor does |
//! | --- | --- |
//! | `on_completion_call` (before each model call) | stop if the token budget is spent |
//! | `on_dispatch` (before each tool call) | count calls; skip duplicates and calls over budget |
//! | `on_outcome` (after a model response or tool result) | record usage, visible text, tool results |
//! | `on_model_turn_finished` (a turn is complete) | reject a final turn without `FINAL ANSWER:` |
//!
//! All of these are deterministic checks on data; the model cannot change
//! them. A skipped tool call is answered with a message the model can read,
//! so it adapts instead of failing.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rig::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, ModelTurnAction, ModelTurnFinished, OutcomeAction, OutcomeEvent,
};
use rig::completion::Usage;
use rig::effect::EffectKind;
use rig::message::AssistantContent;
use serde::{Deserialize, Serialize};

use super::answer::extract_final_answer;
use super::prompts::MISSING_ANSWER_LINE;
use crate::config::Limits;
use crate::redact::Redactor;
use crate::tools::text::truncate;

const MAX_FORMAT_RETRIES: u32 = 2;
const TRACE_TEXT_CHARS: usize = 2_000;

/// One observable step of a run. Visible model text is recorded; private
/// reasoning is not requested or reconstructed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TraceEvent {
    ModelCall {
        at_ms: u64,
        turn: usize,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        tool_calls: Vec<String>,
    },
    ToolCall {
        at_ms: u64,
        turn: usize,
        name: String,
        args: String,
    },
    ToolResult {
        at_ms: u64,
        turn: usize,
        name: String,
        ok: bool,
        output: String,
    },
    ToolSkipped {
        at_ms: u64,
        turn: usize,
        name: String,
        reason: String,
    },
    FormatRetry {
        at_ms: u64,
        turn: usize,
    },
    BudgetStop {
        at_ms: u64,
        reason: String,
    },
}

/// Counters and the trace for one task.
#[derive(Debug, Default)]
pub struct RunState {
    pub events: Vec<TraceEvent>,
    pub usage: Usage,
    pub model_calls: u32,
    pub tool_calls: u32,
    pub skipped_tool_calls: u32,
    identical_calls: HashMap<String, u32>,
    format_retries: u32,
}

#[derive(Clone)]
pub struct Governor {
    limits: Limits,
    state: Arc<Mutex<RunState>>,
    started: Instant,
    redactor: Redactor,
}

impl Governor {
    pub fn new(limits: Limits, redactor: Redactor) -> Self {
        Self {
            limits,
            state: Arc::default(),
            started: Instant::now(),
            redactor,
        }
    }

    pub fn state(&self) -> Arc<Mutex<RunState>> {
        self.state.clone()
    }

    fn at_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn with_state<R>(&self, update: impl FnOnce(&mut RunState) -> R) -> R {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        update(&mut state)
    }

    fn clean(&self, text: &str) -> String {
        truncate(&self.redactor.redact(text), TRACE_TEXT_CHARS)
    }

    pub fn tokens_used(&self) -> u64 {
        self.with_state(|state| total_tokens(&state.usage))
    }
}

pub fn total_tokens(usage: &Usage) -> u64 {
    usage
        .total_tokens
        .unwrap_or(usage.input_tokens.unwrap_or(0) + usage.output_tokens.unwrap_or(0))
}

/// Canonical key for duplicate detection: tool name plus arguments with
/// object keys sorted and whitespace removed.
fn call_key(name: &str, args: &str) -> String {
    let canonical = serde_json::from_str::<serde_json::Value>(args)
        .map(|value| canonical_json(&value))
        .unwrap_or_else(|_| args.trim().to_owned());
    format!("{name}:{canonical}")
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner: Vec<String> = entries
                .into_iter()
                .map(|(key, value)| format!("{key:?}:{}", canonical_json(value)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        serde_json::Value::Array(items) => {
            format!(
                "[{}]",
                items
                    .iter()
                    .map(canonical_json)
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        serde_json::Value::String(text) => format!("{:?}", text.trim()),
        other => other.to_string(),
    }
}

impl AgentHook for Governor {
    fn name(&self) -> Option<String> {
        Some("gaia-governor".to_owned())
    }

    async fn on_completion_call(
        &self,
        _: &HookContext,
        _: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        let used = self.tokens_used();
        if used >= self.limits.max_tokens_per_task {
            let reason = format!(
                "token budget exhausted: {used} of {} used",
                self.limits.max_tokens_per_task
            );
            self.with_state(|state| {
                state.events.push(TraceEvent::BudgetStop {
                    at_ms: self.at_ms(),
                    reason: reason.clone(),
                })
            });
            return CompletionCallAction::stop(reason);
        }
        CompletionCallAction::continue_run()
    }

    async fn on_dispatch(&self, _: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        let EffectKind::ToolCall { name, args } = event.kind else {
            return DispatchAction::proceed();
        };
        let at_ms = self.at_ms();
        let decision = self.with_state(|state| {
            let key = call_key(name, args);
            let seen = state.identical_calls.entry(key).or_insert(0);
            *seen += 1;
            let reason = if state.tool_calls >= self.limits.max_tool_calls {
                Some(format!(
                    "tool-call budget of {} reached; answer with the evidence you have",
                    self.limits.max_tool_calls
                ))
            } else if *seen > self.limits.max_identical_tool_calls {
                Some(
                    "this exact call was already made; reuse its result or change the arguments"
                        .to_owned(),
                )
            } else {
                None
            };
            match &reason {
                Some(reason) => {
                    state.skipped_tool_calls += 1;
                    state.events.push(TraceEvent::ToolSkipped {
                        at_ms,
                        turn: event.turn,
                        name: name.clone(),
                        reason: reason.clone(),
                    });
                }
                None => {
                    state.tool_calls += 1;
                    state.events.push(TraceEvent::ToolCall {
                        at_ms,
                        turn: event.turn,
                        name: name.clone(),
                        args: self.clean(args),
                    });
                }
            }
            reason
        });
        match decision {
            Some(reason) => DispatchAction::skip(reason),
            None => DispatchAction::proceed(),
        }
    }

    async fn on_outcome(&self, _: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        let at_ms = self.at_ms();
        if let Some(response) = event.completion() {
            let mut text = String::new();
            let mut tool_calls = Vec::new();
            for content in response.choice.iter() {
                match content {
                    AssistantContent::Text(part) => text.push_str(part.text()),
                    AssistantContent::ToolCall(call) => {
                        tool_calls.push(call.function.name.to_string())
                    }
                    _ => {}
                }
            }
            let usage = response.usage;
            self.with_state(|state| {
                state.model_calls += 1;
                state.usage += usage;
                state.events.push(TraceEvent::ModelCall {
                    at_ms,
                    turn: event.turn,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    text: (!text.trim().is_empty()).then(|| self.clean(&text)),
                    tool_calls,
                });
            });
        } else if let Some(result) = event.tool_result() {
            let name = event.tool_name().unwrap_or_default().to_owned();
            // Rig distinguishes success, error, denied (refusal) and skipped.
            let ok = result.status_name() == "success";
            let output = match result.error() {
                Some(error) => self.clean(error.message()),
                None => self.clean(&result.output().render()),
            };
            self.with_state(|state| {
                state.events.push(TraceEvent::ToolResult {
                    at_ms,
                    turn: event.turn,
                    name,
                    ok,
                    output,
                });
            });
        }
        OutcomeAction::proceed()
    }

    async fn on_model_turn_finished(
        &self,
        _: &HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        let has_tool_calls = event
            .content
            .iter()
            .any(|content| matches!(content, AssistantContent::ToolCall(_)));
        if has_tool_calls {
            return ModelTurnAction::continue_run();
        }
        let text: String = event
            .content
            .iter()
            .filter_map(|content| match content {
                AssistantContent::Text(part) => Some(part.text().to_owned()),
                _ => None,
            })
            .collect();
        if extract_final_answer(&text).is_some() {
            return ModelTurnAction::continue_run();
        }
        let retry = self.with_state(|state| {
            if state.format_retries < MAX_FORMAT_RETRIES {
                state.format_retries += 1;
                state.events.push(TraceEvent::FormatRetry {
                    at_ms: self.at_ms(),
                    turn: event.turn,
                });
                true
            } else {
                false
            }
        });
        if retry {
            ModelTurnAction::retry_with_feedback(MISSING_ANSWER_LINE)
        } else {
            ModelTurnAction::continue_run()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_calls_share_a_key_regardless_of_formatting() {
        assert_eq!(
            call_key("t", r#"{"a":1,"b":"x"}"#),
            call_key("t", r#"{ "b": "x ", "a": 1 }"#)
        );
        assert_ne!(call_key("t", r#"{"a":1}"#), call_key("t", r#"{"a":2}"#));
        assert_ne!(call_key("t", r#"{"a":1}"#), call_key("u", r#"{"a":1}"#));
    }
}
