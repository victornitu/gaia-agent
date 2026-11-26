//! The governor: one Rig [`AgentHook`] per *task* that enforces the task's
//! execution budget and records its execution trace.
//!
//! Rig calls the hook at fixed points of its agent loop:
//!
//! | Rig event | What the governor does |
//! | --- | --- |
//! | `on_completion_call` (before each model request) | admit or refuse the request: model-call count, projected tokens and cost, with a reserve for the forced answer |
//! | `on_dispatch` (before each tool call) | count calls; skip duplicates and calls over budget |
//! | `on_outcome` (after a model response or tool result) | record usage, visible text, tool results, policy denials |
//! | `on_model_turn_finished` (a turn is complete) | reject a final turn without exactly one `FINAL ANSWER:` |
//!
//! The same governor (and so the same counters) serves every attempt of a
//! task and its forced-answer call: a transient error that restarts the
//! conversation cannot reset the budget (review finding P1-01). Only the
//! per-conversation heuristics, duplicate-call detection and format
//! retries, start over with each attempt. See [`super::budget`] for what
//! each limit guarantees and what it cannot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rig::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, ModelTurnAction, ModelTurnFinished, OutcomeAction, OutcomeEvent,
};
use rig::completion::Usage;
use rig::effect::EffectKind;
use rig::message::{AssistantContent, Message};
use serde::{Deserialize, Serialize};

use super::answer::{Extraction, extract};
use super::budget::{CostModel, tokens_for_chars};
use super::prompts::{AMBIGUOUS_ANSWER_LINES, MISSING_ANSWER_LINE};
use crate::config::{Limits, UnknownCostPolicy};
use crate::redact::Redactor;
use crate::tools::text::truncate;

const MAX_FORMAT_RETRIES: u32 = 2;
const TRACE_TEXT_CHARS: usize = 2_000;
/// Output tokens allowed for the forced-answer call.
pub const FALLBACK_OUTPUT_TOKENS: u64 = 2_048;
/// Allowance for the preamble and tool schemas in a first request.
const PREAMBLE_AND_TOOLS_TOKENS: u64 = 4_000;
/// Cap on characters counted for a projection (base64 images would
/// otherwise dominate an estimate meant for text).
const MAX_PROJECTED_CHARS: usize = 400_000;

/// One observable step of a task. Visible model text is recorded; private
/// reasoning is not requested or reconstructed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TraceEvent {
    AttemptStarted {
        at_ms: u64,
        attempt: u32,
    },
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
    /// A tool refused the action: SSRF protection, the benchmark-integrity
    /// policy, or a spent secondary-service budget.
    PolicyDenied {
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
    /// An admitted model request ended without a usage report; it may or
    /// may not have been billed.
    UsageUnknown {
        at_ms: u64,
        reason: String,
    },
    /// The task was cancelled by the operator.
    Cancelled {
        at_ms: u64,
        reason: String,
    },
}

impl TraceEvent {
    /// A headline and detail for events without a dedicated rendering.
    pub fn describe(&self) -> (String, String) {
        match self {
            Self::AttemptStarted { attempt, .. } => {
                (format!("▶ Attempt {attempt} started"), String::new())
            }
            Self::PolicyDenied { name, reason, .. } => {
                (format!("⛔ {name} denied"), reason.clone())
            }
            Self::UsageUnknown { reason, .. } => ("? Usage unknown".to_owned(), reason.clone()),
            Self::Cancelled { reason, .. } => ("✕ Cancelled".to_owned(), reason.clone()),
            Self::FormatRetry { turn, .. } => (
                format!("↺ Turn {turn} had no single FINAL ANSWER line; the model was asked again"),
                String::new(),
            ),
            Self::BudgetStop { reason, .. } => ("■ Stopped".to_owned(), reason.clone()),
            Self::ModelCall { turn, .. } => (format!("Model turn {turn}"), String::new()),
            Self::ToolCall { name, args, .. } => (format!("→ {name}"), args.clone()),
            Self::ToolResult { name, output, .. } => (format!("← {name}"), output.clone()),
            Self::ToolSkipped { name, reason, .. } => (format!("⊘ {name} skipped"), reason.clone()),
        }
    }

    pub fn at_ms(&self) -> u64 {
        match self {
            Self::AttemptStarted { at_ms, .. }
            | Self::ModelCall { at_ms, .. }
            | Self::ToolCall { at_ms, .. }
            | Self::ToolResult { at_ms, .. }
            | Self::ToolSkipped { at_ms, .. }
            | Self::PolicyDenied { at_ms, .. }
            | Self::FormatRetry { at_ms, .. }
            | Self::BudgetStop { at_ms, .. }
            | Self::UsageUnknown { at_ms, .. }
            | Self::Cancelled { at_ms, .. } => *at_ms,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Research,
    Fallback,
}

/// Counters and the trace for one task.
#[derive(Debug)]
pub struct TaskState {
    pub events: Vec<TraceEvent>,
    pub usage: Usage,
    /// Responses received.
    pub model_calls: u32,
    /// Requests admitted (sent or about to be sent).
    pub model_requests: u32,
    pub requests_without_usage: u32,
    pub tool_calls: u32,
    pub skipped_tool_calls: u32,
    /// Estimated model cost of reported usage; `None` once any reported
    /// usage could not be priced.
    pub model_cost_usd: Option<f64>,
    identical_calls: HashMap<String, u32>,
    format_retries: u32,
    in_flight: bool,
    /// Size of the previous request of this attempt: (input, output).
    last_request: Option<(u64, u64)>,
    /// Characters of tool output added since the previous request.
    pending_chars: usize,
    phase: Phase,
    /// The conversation as of the latest admitted request, so a forced
    /// answer is possible even when the attempt was abandoned (timeout).
    pub snapshot: Option<Vec<Message>>,
    /// Set when the governor refused a request; the next one is refused too.
    pub stopped: Option<String>,
}

impl Default for TaskState {
    fn default() -> Self {
        Self {
            events: Vec::new(),
            usage: Usage::new(),
            model_calls: 0,
            model_requests: 0,
            requests_without_usage: 0,
            tool_calls: 0,
            skipped_tool_calls: 0,
            model_cost_usd: Some(0.0),
            identical_calls: HashMap::new(),
            format_retries: 0,
            in_flight: false,
            last_request: None,
            pending_chars: 0,
            phase: Phase::Research,
            snapshot: None,
            stopped: None,
        }
    }
}

#[derive(Clone)]
pub struct Governor {
    limits: Limits,
    cost: CostModel,
    pricing: Option<rig::catalog::Pricing>,
    max_output_tokens: u64,
    state: Arc<Mutex<TaskState>>,
    started: Instant,
    redactor: Redactor,
}

impl Governor {
    pub fn new(
        limits: Limits,
        pricing: Option<rig::catalog::Pricing>,
        max_output_tokens: u64,
        redactor: Redactor,
    ) -> Self {
        Self {
            cost: CostModel::new(pricing.as_ref(), &limits),
            limits,
            pricing,
            max_output_tokens,
            state: Arc::default(),
            started: Instant::now(),
            redactor,
        }
    }

    pub fn state(&self) -> Arc<Mutex<TaskState>> {
        self.state.clone()
    }

    pub fn at_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn with_state<R>(&self, update: impl FnOnce(&mut TaskState) -> R) -> R {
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

    pub fn push(&self, event: TraceEvent) {
        self.with_state(|state| state.events.push(event));
    }

    /// Start a new conversation: per-attempt heuristics start over, the task
    /// budget does not.
    pub fn begin_attempt(&self, attempt: u32) {
        let at_ms = self.at_ms();
        self.with_state(|state| {
            state.identical_calls.clear();
            state.format_retries = 0;
            state.last_request = None;
            state.pending_chars = 0;
            state
                .events
                .push(TraceEvent::AttemptStarted { at_ms, attempt });
        });
    }

    /// Account for a request that was admitted but produced no response
    /// (error, timeout, cancellation). Its cost is unknown.
    pub fn settle_in_flight(&self, reason: &str) {
        let at_ms = self.at_ms();
        self.with_state(|state| {
            if state.in_flight {
                state.in_flight = false;
                state.requests_without_usage += 1;
                state.events.push(TraceEvent::UsageUnknown {
                    at_ms,
                    reason: reason.to_owned(),
                });
            }
        });
    }

    /// Projected input tokens of the next request: from the previous
    /// request's reported size when there is one, otherwise from the
    /// serialized conversation plus an allowance for the preamble and tool
    /// definitions. Admission and the forced-answer check use the same rule.
    fn next_input(state: &TaskState, conversation_chars: usize) -> u64 {
        match state.last_request {
            Some((input, output)) => input + output + tokens_for_chars(state.pending_chars),
            None => tokens_for_chars(conversation_chars) + PREAMBLE_AND_TOOLS_TOKENS,
        }
    }

    /// Whether a forced answer fits the remaining budget; if so, switch to
    /// the fallback phase. Otherwise the reason it does not.
    pub fn enter_fallback(&self) -> Result<(), String> {
        let decision = self.with_state(|state| {
            if state.model_requests >= self.limits.max_model_calls {
                return Err(format!(
                    "the model-call budget of {} is spent",
                    self.limits.max_model_calls
                ));
            }
            if state.requests_without_usage > 0 && self.refuses_unknown_cost() {
                return Err("earlier requests have unknown cost and the cost policy is refuse".to_owned());
            }
            let snapshot_chars = state
                .snapshot
                .as_ref()
                .and_then(|snapshot| serde_json::to_string(snapshot).ok())
                .map_or(0, |json| json.len().min(MAX_PROJECTED_CHARS));
            let input = Self::next_input(state, snapshot_chars);
            let used = total_tokens(&state.usage);
            if used + input + FALLBACK_OUTPUT_TOKENS > self.limits.max_tokens_per_task {
                return Err(format!(
                    "a forced answer (~{} tokens) would exceed the task token budget ({used} of {} used)",
                    input + FALLBACK_OUTPUT_TOKENS,
                    self.limits.max_tokens_per_task
                ));
            }
            if let (Some(cap), Some(spent), Some(next)) = (
                self.limits.max_cost_usd_per_task,
                state.model_cost_usd,
                self.cost.project(input, FALLBACK_OUTPUT_TOKENS),
            ) && spent + next > cap
            {
                return Err(format!(
                    "a forced answer (~${next:.3}) would exceed the task cost cap (${spent:.3} of ${cap:.2} spent)"
                ));
            }
            state.phase = Phase::Fallback;
            state.stopped = None;
            Ok(())
        });
        if let Err(reason) = &decision {
            self.push(TraceEvent::BudgetStop {
                at_ms: self.at_ms(),
                reason: format!("no forced answer: {reason}"),
            });
        }
        decision
    }

    fn refuses_unknown_cost(&self) -> bool {
        self.limits.unknown_cost == UnknownCostPolicy::Refuse
            && (self.limits.max_cost_usd_per_task.is_some()
                || self.limits.max_cost_usd_per_run.is_some())
    }

    /// Admission decision for the next model request.
    fn admit(&self, state: &TaskState, conversation_chars: usize) -> Result<(), String> {
        if let Some(reason) = &state.stopped {
            return Err(reason.clone());
        }
        let fallback = state.phase == Phase::Fallback;
        // Keep one request for the forced answer while researching.
        let reserve_calls = if fallback { 0 } else { 1 };
        if state.model_requests + reserve_calls >= self.limits.max_model_calls {
            return Err(format!(
                "model-call budget reached: {} of {} requests used",
                state.model_requests, self.limits.max_model_calls
            ));
        }
        if state.requests_without_usage > 0 && self.refuses_unknown_cost() {
            return Err(
                "a previous request reported no usage, so further cost cannot be estimated"
                    .to_owned(),
            );
        }
        let next_input = Self::next_input(state, conversation_chars);
        let next_output = if fallback {
            FALLBACK_OUTPUT_TOKENS
        } else {
            self.max_output_tokens
        };
        // The forced answer after this request re-sends everything.
        let reserve_input = next_input + next_output;
        let (reserve_input, reserve_output) = if fallback {
            (0, 0)
        } else {
            (reserve_input, FALLBACK_OUTPUT_TOKENS)
        };
        let used = total_tokens(&state.usage);
        let projected = used + next_input + next_output + reserve_input + reserve_output;
        if projected > self.limits.max_tokens_per_task {
            return Err(format!(
                "token budget: {used} used, the next request is projected at ~{} tokens and ~{} are reserved for a forced answer, over the limit of {}",
                next_input + next_output,
                reserve_input + reserve_output,
                self.limits.max_tokens_per_task
            ));
        }
        if let Some(cap) = self.limits.max_cost_usd_per_task {
            match (
                state.model_cost_usd,
                self.cost.project(next_input, next_output),
                self.cost.project(reserve_input, reserve_output),
            ) {
                (Some(spent), Some(next), Some(reserve)) if spent + next + reserve > cap => {
                    return Err(format!(
                        "task cost cap: ${spent:.3} spent, next request ~${next:.3}, forced-answer reserve ~${reserve:.3}, cap ${cap:.2}"
                    ));
                }
                (Some(_), Some(_), Some(_)) => {}
                _ if self.refuses_unknown_cost() => {
                    return Err("the task cost cannot be estimated (no prices)".to_owned());
                }
                _ => {}
            }
        }
        Ok(())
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
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // The whole conversation of a first request (a fresh attempt has a
        // short one; the forced answer after a timeout has a long one).
        let conversation_chars = event
            .history
            .iter()
            .map(|message| message.as_ref())
            .chain(std::iter::once(event.prompt))
            .map(|message| serde_json::to_string(message).map_or(0, |json| json.len()))
            .sum::<usize>()
            .min(MAX_PROJECTED_CHARS);
        let at_ms = self.at_ms();
        let decision = self.with_state(|state| match self.admit(state, conversation_chars) {
            Ok(()) => {
                state.model_requests += 1;
                state.in_flight = true;
                let mut snapshot: Vec<Message> = event
                    .history
                    .iter()
                    .map(|message| (**message).clone())
                    .collect();
                snapshot.push(event.prompt.clone());
                state.snapshot = Some(snapshot);
                Ok(())
            }
            Err(reason) => {
                state.stopped = Some(reason.clone());
                state.events.push(TraceEvent::BudgetStop {
                    at_ms,
                    reason: reason.clone(),
                });
                Err(reason)
            }
        });
        match decision {
            Ok(()) => CompletionCallAction::continue_run(),
            Err(reason) => CompletionCallAction::stop(reason),
        }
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
            let reason = if state.phase == Phase::Fallback {
                Some("no tools may be called for the forced answer".to_owned())
            } else if state.tool_calls >= self.limits.max_tool_calls {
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
                    state.pending_chars += reason.len();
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
            let reported = usage.input_tokens.is_some() || usage.output_tokens.is_some();
            let cost = self
                .pricing
                .as_ref()
                .and_then(|pricing| pricing.cost(&usage))
                .map(|cost| cost.total);
            let refuses = self.refuses_unknown_cost();
            self.with_state(|state| {
                state.in_flight = false;
                state.model_calls += 1;
                state.usage += usage;
                state.pending_chars = 0;
                state.last_request = Some((
                    usage.input_tokens.unwrap_or(0),
                    usage.output_tokens.unwrap_or(0),
                ));
                state.model_cost_usd = match (state.model_cost_usd, cost) {
                    (Some(spent), Some(cost)) => Some(spent + cost),
                    _ => None,
                };
                if !reported {
                    state.requests_without_usage += 1;
                    state.events.push(TraceEvent::UsageUnknown {
                        at_ms,
                        reason: "the provider response carried no usage".to_owned(),
                    });
                    if refuses {
                        state.stopped = Some(
                            "a response reported no usage, so further cost cannot be estimated"
                                .to_owned(),
                        );
                    }
                }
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
            let status = result.status_name();
            let output = match result.error() {
                Some(error) => error.message().to_owned(),
                None => result.output().render(),
            };
            self.with_state(|state| {
                state.pending_chars += output.len();
                state.events.push(if status == "denied" {
                    TraceEvent::PolicyDenied {
                        at_ms,
                        turn: event.turn,
                        name,
                        reason: self.clean(&output),
                    }
                } else {
                    TraceEvent::ToolResult {
                        at_ms,
                        turn: event.turn,
                        name,
                        ok: status == "success",
                        output: self.clean(&output),
                    }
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
        let feedback = match extract(&text) {
            Extraction::Answer(_) => return ModelTurnAction::continue_run(),
            Extraction::Ambiguous(_) => AMBIGUOUS_ANSWER_LINES,
            Extraction::Missing | Extraction::Empty => MISSING_ANSWER_LINE,
        };
        let retry = self.with_state(|state| {
            if state.phase == Phase::Research && state.format_retries < MAX_FORMAT_RETRIES {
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
            ModelTurnAction::retry_with_feedback(feedback)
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
