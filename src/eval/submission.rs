//! Building, validating and sending a submission.
//!
//! Submitting is consequential and public (it updates the course
//! leaderboard), so it is a deterministic, explicitly authorised operation:
//!
//! 1. the payload is built only from saved results of one run;
//! 2. it is validated against the API schema and the run's question set;
//! 3. a `Pending` record is written *before* the request is sent;
//! 4. exactly one POST is made — a timeout is recorded as `Uncertain` and
//!    never retried automatically;
//! 5. a run whose submission succeeded, is pending or is uncertain refuses
//!    to submit again unless the operator explicitly forces it.

use std::collections::HashSet;

use chrono::Utc;
use thiserror::Error;

use super::store::{RunStore, StoreError, SubmissionRecord, SubmissionState};
use crate::agent::TaskResult;
use crate::gaia::{AnswerItem, GaiaClient, GaiaError, Question, ScoreResponse, Submission};

#[derive(Debug, Error)]
pub enum SubmissionError {
    #[error("invalid submission: {0}")]
    Invalid(String),
    #[error(
        "run {run_id} already has a submission in state {state:?}; inspect it, and pass --force-resubmit only if you are sure"
    )]
    AlreadySubmitted {
        run_id: String,
        state: SubmissionState,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the scoring API rejected the submission: {0}")]
    Rejected(String),
    #[error("submission outcome is UNKNOWN ({0}); check the leaderboard before trying again")]
    Uncertain(String),
}

/// Hugging Face usernames: letters, digits, `-`, `_`, `.`; 1-96 characters.
pub fn validate_username(username: &str) -> Result<(), SubmissionError> {
    let valid = !username.is_empty()
        && username.len() <= 96
        && username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(SubmissionError::Invalid(format!(
            "`{username}` is not a valid Hugging Face username"
        )))
    }
}

pub fn validate_agent_code(url: &str) -> Result<(), SubmissionError> {
    let parsed = url::Url::parse(url)
        .map_err(|error| SubmissionError::Invalid(format!("agent_code: {error}")))?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("huggingface.co")
        || !parsed.path().starts_with("/spaces/")
    {
        return Err(SubmissionError::Invalid(
            "agent_code must be the public Space URL, https://huggingface.co/spaces/<user>/<space>/tree/main".to_owned(),
        ));
    }
    Ok(())
}

/// The payload for the answered tasks of a run.
pub fn build(
    questions: &[Question],
    results: &[TaskResult],
    username: &str,
    agent_code: &str,
) -> Result<Submission, SubmissionError> {
    validate_username(username)?;
    validate_agent_code(agent_code)?;
    let known: HashSet<&str> = questions
        .iter()
        .map(|question| question.task_id.as_str())
        .collect();
    let mut seen = HashSet::new();
    let mut answers = Vec::new();
    for result in results {
        if !known.contains(result.task_id.as_str()) {
            return Err(SubmissionError::Invalid(format!(
                "task {} is not part of this run",
                result.task_id
            )));
        }
        if !seen.insert(result.task_id.as_str()) {
            return Err(SubmissionError::Invalid(format!(
                "task {} appears twice",
                result.task_id
            )));
        }
        if let Some(answer) = result
            .answer
            .as_deref()
            .map(str::trim)
            .filter(|answer| !answer.is_empty())
        {
            answers.push(AnswerItem {
                task_id: result.task_id.clone(),
                submitted_answer: answer.to_owned(),
            });
        }
    }
    if answers.is_empty() {
        return Err(SubmissionError::Invalid(
            "the run has no answers to submit".to_owned(),
        ));
    }
    Ok(Submission {
        username: username.to_owned(),
        agent_code: agent_code.to_owned(),
        answers,
    })
}

/// Validate, record and send. `submitted_by` is the authenticated operator.
pub async fn submit(
    store: &RunStore,
    gaia: &GaiaClient,
    run_id: &str,
    payload: Submission,
    submitted_by: &str,
    force_resubmit: bool,
) -> Result<ScoreResponse, SubmissionError> {
    if let Some(existing) = store.load_submission(run_id)?
        && existing.state != SubmissionState::Failed
        && !force_resubmit
    {
        return Err(SubmissionError::AlreadySubmitted {
            run_id: run_id.to_owned(),
            state: existing.state,
        });
    }
    let mut record = SubmissionRecord {
        state: SubmissionState::Pending,
        submitted_by: submitted_by.to_owned(),
        attempted_at: Utc::now(),
        completed_at: None,
        payload: payload.clone(),
        response: None,
        error: None,
    };
    store.save_submission(run_id, &record)?;

    let outcome = gaia.submit(&payload).await;
    record.completed_at = Some(Utc::now());
    let result = match outcome {
        Ok(response) => {
            record.state = SubmissionState::Succeeded;
            record.response = Some(response.clone());
            Ok(response)
        }
        Err(GaiaError::Uncertain(reason)) => {
            record.state = SubmissionState::Uncertain;
            record.error = Some(reason.clone());
            Err(SubmissionError::Uncertain(reason))
        }
        Err(error) => {
            record.state = SubmissionState::Failed;
            record.error = Some(error.to_string());
            Err(SubmissionError::Rejected(error.to_string()))
        }
    };
    store.save_submission(run_id, &record)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames_and_code_urls_are_validated() {
        assert!(validate_username("victornitu").is_ok());
        assert!(validate_username("").is_err());
        assert!(validate_username("a b").is_err());
        assert!(validate_username("<script>").is_err());
        assert!(
            validate_agent_code(
                "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main"
            )
            .is_ok()
        );
        assert!(validate_agent_code("http://huggingface.co/spaces/x/y").is_err());
        assert!(validate_agent_code("https://evil.example/spaces/x").is_err());
        assert!(validate_agent_code("short").is_err());
    }
}
