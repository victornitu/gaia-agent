//! Evaluation: running the agent over the benchmark, persisting results,
//! summarising them and preparing submissions.

pub mod experiment;
pub mod runner;
pub mod store;
pub mod submission;

use std::collections::BTreeMap;

use serde::Serialize;

use crate::agent::governor::TraceEvent;
use crate::agent::{TaskResult, TaskStatus};
use crate::gaia::ScoreResponse;

/// Aggregate metrics for a run. None of them is accuracy: an answered task
/// may still be wrong, and only the scoring API knows which.
///
/// | Field | Meaning | Denominator |
/// | --- | --- | --- |
/// | `total_questions` | questions selected for this run | — |
/// | `finished` | selected questions with a persisted result | — |
/// | `answered` + `answered_after_limit` | results with an answer to submit | — |
/// | `completion_rate` | share of selected questions with an answer | `total_questions` |
/// | `benchmark_coverage` | share of the whole benchmark with an answer | `benchmark_questions`, from `GET /questions` when the run was created |
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct RunSummary {
    pub total_questions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark_questions: Option<usize>,
    pub finished: usize,
    pub answered: usize,
    pub answered_after_limit: usize,
    pub no_answer: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub completion_rate: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark_coverage: Option<f64>,
    /// Model requests whose cost is unknown (no usage reported).
    pub requests_without_usage: u32,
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

/// Summarise the effective results of a run. Spend figures cover these
/// results only; [`summarize_spend`] adds every attempt.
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
            TaskStatus::Failed | TaskStatus::Interrupted => summary.failed += 1,
            TaskStatus::Cancelled => summary.cancelled += 1,
        }
        summary.input_tokens += result.input_tokens;
        summary.output_tokens += result.output_tokens;
        summary.requests_without_usage += result.accounting.requests_without_usage;
        // Known spend plus the conservative charge for unreported usage:
        // the same figure the run ledger uses.
        summary.estimated_cost_usd += result
            .estimated_cost_usd
            .unwrap_or_else(|| result.accounting.known_cost_usd())
            + result.accounting.unreported_cost_usd;
        if result.estimated_cost_usd.is_none() && result.input_tokens > 0 {
            summary.cost_complete = false;
        }
        if (result.accounting.model_requests > 0 || result.status == TaskStatus::Interrupted)
            && !result.accounting.complete
        {
            summary.cost_complete = false;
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

/// Like [`summarize`], with spend (tokens, cost, requests) taken from every
/// recorded attempt rather than only the effective results: retried and
/// cancelled attempts cost money too.
pub fn summarize_with_attempts(
    total_questions: usize,
    benchmark_questions: Option<usize>,
    results: &[TaskResult],
    attempts: &[TaskResult],
) -> RunSummary {
    let mut summary = summarize(total_questions, results);
    let spend = summarize(total_questions, attempts);
    summary.input_tokens = spend.input_tokens;
    summary.output_tokens = spend.output_tokens;
    summary.estimated_cost_usd = spend.estimated_cost_usd;
    summary.cost_complete = spend.cost_complete;
    summary.requests_without_usage = spend.requests_without_usage;
    summary.model_calls = spend.model_calls;
    summary.benchmark_questions = benchmark_questions;
    summary.benchmark_coverage = benchmark_questions
        .filter(|count| *count > 0)
        .map(|count| (summary.answered + summary.answered_after_limit) as f64 / count as f64);
    summary
}

/// The scoring API's response, put in context. Field by field:
///
/// * `server_*` are copied verbatim. The meaning of `score` (percent or
///   fraction, and over which denominator) is not documented by the API
///   schema and the scoring source is not public, so it is shown as
///   reported, never relabelled.
/// * `correct_over_benchmark` = `correct_count / benchmark_questions`, where
///   `benchmark_questions` comes from `GET /questions`, not a constant.
/// * `correct_over_attempted` = `correct_count / total_attempted`, as the
///   server counts attempts.
/// * `coverage` = answers submitted / benchmark questions.
///
/// No per-question correctness can be derived from these aggregates, and
/// none is attempted.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ScoreReport {
    pub server_score: f64,
    pub server_correct: u32,
    pub server_total_attempted: u32,
    pub answers_submitted: usize,
    pub benchmark_questions: Option<usize>,
    pub correct_over_benchmark: Option<f64>,
    pub correct_over_attempted: Option<f64>,
    pub coverage: Option<f64>,
    /// Which derived ratio, as a percentage, matches `server_score`.
    pub score_interpretation: Option<String>,
    /// Internal contradictions in the response.
    pub warnings: Vec<String>,
}

pub fn score_report(
    response: &ScoreResponse,
    answers_submitted: usize,
    benchmark_questions: Option<usize>,
) -> ScoreReport {
    let ratio = |numerator: u32, denominator: usize| {
        (denominator > 0).then(|| f64::from(numerator) / denominator as f64)
    };
    let benchmark = benchmark_questions.filter(|count| *count > 0);
    let correct_over_benchmark = benchmark.and_then(|count| ratio(response.correct_count, count));
    let correct_over_attempted = ratio(response.correct_count, response.total_attempted as usize);
    let coverage = benchmark.map(|count| answers_submitted as f64 / count as f64);
    let close = |value: Option<f64>, scale: f64| {
        value.is_some_and(|value| (value * scale - response.score).abs() < 0.01)
    };
    let score_interpretation = if close(correct_over_benchmark, 100.0) {
        Some("percent of all benchmark questions".to_owned())
    } else if close(correct_over_attempted, 100.0) {
        Some("percent of attempted questions".to_owned())
    } else if close(correct_over_benchmark, 1.0) {
        Some("fraction of all benchmark questions".to_owned())
    } else if close(correct_over_attempted, 1.0) {
        Some("fraction of attempted questions".to_owned())
    } else {
        None
    };
    let mut warnings = Vec::new();
    if response.correct_count > response.total_attempted {
        warnings.push("correct_count exceeds total_attempted".to_owned());
    }
    if response.total_attempted as usize > answers_submitted {
        warnings.push("the server counts more attempts than answers were submitted".to_owned());
    }
    if benchmark.is_some_and(|count| response.total_attempted as usize > count) {
        warnings
            .push("the server counts more attempts than the benchmark has questions".to_owned());
    }
    if !response.score.is_finite() || response.score < 0.0 || response.score > 100.0 {
        warnings.push(format!("score {} is outside 0-100", response.score));
    }
    if score_interpretation.is_none() && response.total_attempted > 0 {
        warnings.push("score matches neither correct/benchmark nor correct/attempted".to_owned());
    }
    ScoreReport {
        server_score: response.score,
        server_correct: response.correct_count,
        server_total_attempted: response.total_attempted,
        answers_submitted,
        benchmark_questions,
        correct_over_benchmark,
        correct_over_attempted,
        coverage,
        score_interpretation,
        warnings,
    }
}

impl ScoreReport {
    /// One line for the CLI and the web page.
    pub fn describe(&self) -> String {
        let percent = |value: Option<f64>| {
            value.map_or("unknown".to_owned(), |value| {
                format!("{:.1}%", value * 100.0)
            })
        };
        let mut text = format!(
            "Server-reported score: {} ({}). Server counts {} correct of {} attempted. Correct over all {} benchmark questions: {}. Answers submitted: {} (coverage {}).",
            self.server_score,
            self.score_interpretation
                .as_deref()
                .unwrap_or("unit not determined"),
            self.server_correct,
            self.server_total_attempted,
            self.benchmark_questions
                .map_or("?".to_owned(), |count| count.to_string()),
            percent(self.correct_over_benchmark),
            self.answers_submitted,
            percent(self.coverage),
        );
        for warning in &self.warnings {
            text.push_str(&format!(" Warning: {warning}."));
        }
        text
    }
}
