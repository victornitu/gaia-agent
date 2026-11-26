//! Evaluation: running the agent over the benchmark, persisting results,
//! summarising them and preparing submissions.

pub mod runner;
pub mod store;
pub mod submission;

use std::collections::BTreeMap;

use serde::Serialize;

use crate::agent::governor::TraceEvent;
use crate::agent::{TaskResult, TaskStatus};

/// Aggregate metrics for a run. Completion is not accuracy: an answered task
/// may still be wrong, and only the scoring API knows which.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct RunSummary {
    pub total_questions: usize,
    pub finished: usize,
    pub answered: usize,
    pub answered_after_limit: usize,
    pub no_answer: usize,
    pub failed: usize,
    pub completion_rate: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: f64,
    pub cost_complete: bool,
    pub total_duration_ms: u64,
    pub mean_duration_ms: u64,
    pub model_calls: u32,
    pub tool_calls: u32,
    pub skipped_tool_calls: u32,
    /// Per tool: (calls, failures).
    pub tool_reliability: BTreeMap<String, (u32, u32)>,
}

pub fn summarize(total_questions: usize, results: &[TaskResult]) -> RunSummary {
    let mut summary = RunSummary {
        total_questions,
        finished: results.len(),
        cost_complete: true,
        ..Default::default()
    };
    for result in results {
        match result.status {
            TaskStatus::Answered => summary.answered += 1,
            TaskStatus::AnsweredAfterLimit => summary.answered_after_limit += 1,
            TaskStatus::NoAnswer => summary.no_answer += 1,
            TaskStatus::Failed | TaskStatus::Cancelled => summary.failed += 1,
        }
        summary.input_tokens += result.input_tokens;
        summary.output_tokens += result.output_tokens;
        match result.estimated_cost_usd {
            Some(cost) => summary.estimated_cost_usd += cost,
            None if result.input_tokens > 0 => summary.cost_complete = false,
            None => {}
        }
        summary.total_duration_ms += result.duration_ms;
        summary.model_calls += result.model_calls;
        summary.tool_calls += result.tool_calls;
        summary.skipped_tool_calls += result.skipped_tool_calls;
        for event in &result.trace {
            if let TraceEvent::ToolResult { name, ok, .. } = event {
                let entry = summary.tool_reliability.entry(name.clone()).or_default();
                entry.0 += 1;
                if !ok {
                    entry.1 += 1;
                }
            }
        }
    }
    if total_questions > 0 {
        summary.completion_rate =
            (summary.answered + summary.answered_after_limit) as f64 / total_questions as f64;
    }
    if !results.is_empty() {
        summary.mean_duration_ms = summary.total_duration_ms / results.len() as u64;
    }
    summary
}
