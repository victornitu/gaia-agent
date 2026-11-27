//! Preparing, approving and sending a submission.
//!
//! Submitting is consequential and public (it updates the course
//! leaderboard), so it is a deterministic, explicitly authorised operation:
//!
//! 1. [`prepare`] builds an immutable **candidate** from the persisted
//!    results of a run that is not executing, and computes its digest over
//!    the run id, username, code URL, every answer, the experiment
//!    fingerprint and the identity of every result it was built from;
//! 2. a human reviews that exact candidate and approves its digest
//!    ([`Approval`]);
//! 3. [`submit`] takes the run's exclusive lock, rebuilds the candidate and
//!    refuses if the digest differs (anything changed since review);
//! 4. it creates submission record *n* with `create`-exclusive semantics in
//!    state `Pending` **before** sending: two submitters, in one process or
//!    two, cannot both acquire the same attempt;
//! 5. it makes exactly one POST and records the outcome. Only outcomes that
//!    prove nothing was recorded (`NotSent`, and `Rejected`: the 400, 404
//!    and 422 responses the API documents for invalid input) allow another
//!    attempt without ceremony. After `Pending` (a crash mid-submission),
//!    `Uncertain` or `Succeeded`, another attempt requires the operator to
//!    acknowledge that specific attempt.
//!
//! The **whole** history decides (review finding R2-P2-04): the blocking
//! attempt is the latest one that may have been recorded, even when later,
//! rejected attempts followed it. An acknowledgement is part of one approval
//! for one request; it is recorded on the attempt it authorised and never
//! stored as standing permission. It names the attempt number it was
//! granted for (the next one in the history the operator reviewed), so it
//! cannot be replayed: once that attempt exists, even if it was rejected,
//! the same approval no longer matches, and another exceptional attempt
//! needs a fresh approval against the updated history (review finding
//! SUB-P2-01). Two submitters holding the same approval race for the same
//! create-exclusive record, so at most one of them sends.
//!
//! Every prerequisite is read fail-closed: if the submission history cannot
//! be read, or the `Pending` record cannot be made durable, nothing is sent.
//! If the outcome cannot be recorded after the POST, the error says what the
//! server answered and the `Pending` record keeps the attempt visible as
//! unknown.
//!
//! What this cannot guarantee: exactly-once delivery. The scoring API has
//! no idempotency key, so after a timeout nobody on this side can know
//! whether the leaderboard was updated. The application prevents duplicate
//! *acquisition* and never repeats an uncertain request on its own.

use std::collections::HashSet;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::experiment::digest_json;
use super::store::{RunStatus, RunStore, StoreError, SubmissionRecord, SubmissionState};
use crate::agent::TaskResult;
use crate::gaia::{AnswerItem, GaiaClient, GaiaError, Question, ScoreResponse, Submission};

#[derive(Debug, Error)]
pub enum SubmissionError {
    #[error("invalid submission: {0}")]
    Invalid(String),
    #[error("run {run_id} cannot be submitted while it is {status:?}")]
    NotSubmittable { run_id: String, status: RunStatus },
    #[error(
        "the reviewed candidate {approved} no longer matches the run (now {current}); review it again"
    )]
    StaleCandidate { approved: String, current: String },
    #[error(
        "run {run_id} already has submission attempt {sequence} in state {state:?}; inspect it, and repeat only by explicitly acknowledging attempt {sequence}"
    )]
    AlreadySubmitted {
        run_id: String,
        sequence: u32,
        state: SubmissionState,
    },
    #[error(
        "this acknowledgement was granted for attempt {granted}, but the next attempt is {next}: the submission history has changed since it was reviewed; review it again and approve attempt {next} explicitly"
    )]
    StaleAcknowledgement { granted: u32, next: u32 },
    #[error(
        "acknowledging attempt {of} needs the number of the attempt it authorises (the next one, {next}); review the history and approve again"
    )]
    UnscopedAcknowledgement { of: u32, next: u32 },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the scoring API did not record the submission: {0}")]
    Rejected(String),
    #[error(
        "submission outcome is UNKNOWN ({0}); check the leaderboard before doing anything else"
    )]
    Uncertain(String),
    #[error(
        "the submission was sent and ended as {state:?} ({outcome}), but recording that outcome failed ({error}); attempt {sequence} stays Pending (unknown) on disk"
    )]
    OutcomeNotRecorded {
        sequence: u32,
        state: SubmissionState,
        outcome: String,
        error: String,
    },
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

/// An immutable, reviewable submission candidate.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Candidate {
    pub run_id: String,
    pub payload: Submission,
    pub experiment_fingerprint: Option<String>,
    pub source_commit: Option<String>,
    /// Identity of every result the answers came from: task id, run
    /// attempt, finish time and answer.
    pub results_sha256: String,
    /// Build-content digests of the attempts the answers came from (one
    /// entry unless a source change was allowed on resume).
    #[serde(default)]
    pub source_sha256s: Vec<String>,
    /// Whether `agent_code` names the evaluated commit (`.../tree/<commit>`)
    /// rather than a branch that can move (`.../tree/main`).
    #[serde(default)]
    pub agent_code_pins_source: bool,
    pub questions_in_run: usize,
    pub benchmark_questions: Option<usize>,
    /// Digest over all of the above; what the human approves.
    pub sha256: String,
}

impl Candidate {
    /// The first 12 hex characters, for display and typing.
    pub fn short_digest(&self) -> &str {
        &self.sha256[..12]
    }
}

/// What the human approved.
#[derive(Clone, Debug)]
pub struct Approval {
    /// The reviewed candidate's digest (full, or at least 12 hex characters).
    pub candidate_sha256: String,
    /// The username, typed by the operator as confirmation.
    pub typed_username: String,
    /// Acknowledges previous attempt *n* (pending, uncertain or successful)
    /// and asks to submit again anyway.
    pub override_of: Option<u32>,
    /// The attempt number this approval authorises: the next one in the
    /// history the operator reviewed. Required with `override_of`; when
    /// given, the history must still be at that point.
    pub attempt: Option<u32>,
}

/// The attempt that blocks an ordinary submission: the latest one that may
/// have been recorded (pending, uncertain or successful), even when later
/// attempts were definitely rejected. Shared by `submit`, the CLI and the
/// web page, so they agree.
pub fn blocking_attempt(history: &[SubmissionRecord]) -> Option<&SubmissionRecord> {
    history
        .iter()
        .rev()
        .find(|record| !record.state.is_definitely_unrecorded())
}

/// The number the next attempt will have.
pub fn next_attempt(history: &[SubmissionRecord]) -> u32 {
    history.last().map_or(1, |last| last.sequence + 1)
}

fn matches_digest(approved: &str, current: &str) -> bool {
    approved.len() >= 12 && current.starts_with(&approved.to_ascii_lowercase())
}

/// Whether `agent_code` is `https://huggingface.co/spaces/<user>/<space>/tree/<commit>`
/// for the known commit (full hash, or a prefix of at least 7 characters).
pub fn pins_commit(agent_code: &str, commit: &str) -> bool {
    let Some((_, revision)) = agent_code.trim_end_matches('/').rsplit_once("/tree/") else {
        return false;
    };
    commit != "unknown"
        && revision.len() >= 7
        && revision.chars().all(|c| c.is_ascii_hexdigit())
        && commit.starts_with(&revision.to_ascii_lowercase())
}

/// Build the candidate for a run that is not executing.
pub fn prepare(
    store: &RunStore,
    run_id: &str,
    username: &str,
    agent_code: &str,
) -> Result<Candidate, SubmissionError> {
    let manifest = store.load_manifest(run_id)?;
    if matches!(manifest.status, RunStatus::Created | RunStatus::Running) {
        return Err(SubmissionError::NotSubmittable {
            run_id: run_id.to_owned(),
            status: manifest.status,
        });
    }
    let results = store.load_results(run_id)?;
    let payload = build(&manifest.questions, &results, username, agent_code)?;
    let identities: Vec<_> = results
        .iter()
        .map(|result| {
            (
                &result.task_id,
                result.run_attempt,
                result.finished_at,
                &result.answer,
                &result.provenance,
            )
        })
        .collect();
    let mut source_sha256s: Vec<String> = results
        .iter()
        .filter(|result| result.answer.is_some())
        .map(|result| {
            result
                .provenance
                .as_ref()
                .map_or_else(|| "unrecorded".to_owned(), |p| p.source_sha256.clone())
        })
        .collect();
    source_sha256s.sort();
    source_sha256s.dedup();
    let experiment = manifest.experiment.as_ref();
    let mut candidate = Candidate {
        run_id: run_id.to_owned(),
        payload,
        experiment_fingerprint: experiment.map(|experiment| experiment.fingerprint.clone()),
        source_commit: experiment.map(|experiment| experiment.source_commit.clone()),
        results_sha256: digest_json(&identities),
        source_sha256s,
        agent_code_pins_source: experiment
            .is_some_and(|experiment| pins_commit(agent_code, &experiment.source_commit)),
        questions_in_run: manifest.questions.len(),
        benchmark_questions: manifest
            .benchmark
            .as_ref()
            .map(|benchmark| benchmark.question_count),
        sha256: String::new(),
    };
    candidate.sha256 = digest_json(&candidate);
    Ok(candidate)
}

/// Validate the approval, acquire the submission atomically, send once and
/// record the outcome. `submitted_by` is the authenticated operator.
pub async fn submit(
    store: &RunStore,
    gaia: &GaiaClient,
    run_id: &str,
    username: &str,
    agent_code: &str,
    approval: &Approval,
    submitted_by: &str,
) -> Result<ScoreResponse, SubmissionError> {
    // Held until the outcome is recorded: no evaluation and no other
    // submission of this run can proceed meanwhile, in any process.
    let _lock = store.lock_run(run_id)?;
    let candidate = prepare(store, run_id, username, agent_code)?;
    if !matches_digest(&approval.candidate_sha256, &candidate.sha256) {
        return Err(SubmissionError::StaleCandidate {
            approved: approval.candidate_sha256.clone(),
            current: candidate.short_digest().to_owned(),
        });
    }
    if approval.typed_username.trim() != candidate.payload.username {
        return Err(SubmissionError::Invalid(
            "the typed confirmation does not match the username".to_owned(),
        ));
    }
    // Fail closed: an unreadable history is an error, never "no attempts".
    let history = store.load_submissions(run_id)?;
    let sequence = next_attempt(&history);
    // The approval is scoped to the history it was granted against.
    if let Some(granted) = approval.attempt
        && granted != sequence
    {
        return Err(SubmissionError::StaleAcknowledgement {
            granted,
            next: sequence,
        });
    }
    let override_of = match blocking_attempt(&history) {
        None => None,
        Some(blocking) if approval.override_of == Some(blocking.sequence) => {
            if approval.attempt.is_none() {
                return Err(SubmissionError::UnscopedAcknowledgement {
                    of: blocking.sequence,
                    next: sequence,
                });
            }
            Some(blocking.sequence)
        }
        Some(blocking) => {
            return Err(SubmissionError::AlreadySubmitted {
                run_id: run_id.to_owned(),
                sequence: blocking.sequence,
                state: blocking.state,
            });
        }
    };
    let mut record = SubmissionRecord {
        sequence,
        state: SubmissionState::Pending,
        submitted_by: submitted_by.to_owned(),
        attempted_at: Utc::now(),
        completed_at: None,
        candidate_sha256: candidate.sha256.clone(),
        payload: candidate.payload.clone(),
        response: None,
        error: None,
        override_of,
    };
    match store.create_submission(run_id, &record) {
        Ok(()) => {}
        Err(StoreError::Exists(_)) => {
            let existing = store.load_submission(run_id)?;
            return Err(SubmissionError::AlreadySubmitted {
                run_id: run_id.to_owned(),
                sequence,
                state: existing.map_or(SubmissionState::Pending, |record| record.state),
            });
        }
        Err(error) => return Err(error.into()),
    }

    let outcome = gaia.submit(&candidate.payload).await;
    record.completed_at = Some(Utc::now());
    let result = match outcome {
        Ok(response) => {
            record.state = SubmissionState::Succeeded;
            record.response = Some(response.clone());
            Ok(response)
        }
        Err(GaiaError::NotSent(reason)) => {
            record.state = SubmissionState::NotSent;
            record.error = Some(reason.clone());
            Err(SubmissionError::Rejected(format!("not sent: {reason}")))
        }
        Err(GaiaError::Status { status, detail }) if DEFINITE_REJECTIONS.contains(&status) => {
            record.state = SubmissionState::Rejected;
            record.error = Some(format!("{status}: {detail}"));
            Err(SubmissionError::Rejected(format!("{status}: {detail}")))
        }
        Err(error) => {
            record.state = SubmissionState::Uncertain;
            record.error = Some(error.to_string());
            Err(SubmissionError::Uncertain(error.to_string()))
        }
    };
    // If this write fails, the durable Pending record remains: the attempt
    // stays visible and is read as unknown, the safe reading. The operator
    // is still told what the server answered.
    if let Err(error) = store.update_submission(run_id, &record) {
        let outcome = match &result {
            Ok(response) => format!(
                "score {} ({} of {} correct)",
                response.score, response.correct_count, response.total_attempted
            ),
            Err(error) => error.to_string(),
        };
        return Err(SubmissionError::OutcomeNotRecorded {
            sequence,
            state: record.state,
            outcome,
            error: error.to_string(),
        });
    }
    result
}

/// Responses that prove the scoring API recorded nothing. The API's OpenAPI
/// schema (checked 2026-11-27) documents exactly these for `POST /submit`:
/// 400 invalid input, 404 unknown task id, 422 validation error. Any other
/// status (401/403 from a proxy, 408, 409, 429, 5xx, ...) is uncertain.
pub const DEFINITE_REJECTIONS: [u16; 3] = [400, 404, 422];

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

    #[test]
    fn code_urls_pin_a_commit_only_when_they_name_it() {
        let commit = "e6287bd029dcc34db8e836432aceb57479e9867f";
        let base = "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree";
        assert!(pins_commit(&format!("{base}/{commit}"), commit));
        assert!(pins_commit(&format!("{base}/e6287bd"), commit));
        assert!(!pins_commit(&format!("{base}/main"), commit));
        assert!(!pins_commit(&format!("{base}/e628"), commit));
        assert!(!pins_commit(&format!("{base}/0000000"), commit));
        assert!(!pins_commit(&format!("{base}/{commit}"), "unknown"));
    }

    #[test]
    fn digests_must_be_long_enough_and_match() {
        let digest = "0123456789abcdef0123";
        assert!(matches_digest("0123456789ab", digest));
        assert!(matches_digest("0123456789AB", digest));
        assert!(!matches_digest("0123", digest));
        assert!(!matches_digest("0123456789ac", digest));
    }
}
