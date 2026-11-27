//! Client for the course's scoring API.
//!
//! Contract verified against `GET /openapi.json` on 2026-11-26:
//!
//! | Endpoint | Response |
//! | --- | --- |
//! | `GET /questions` | `[{task_id, question, Level, file_name}]` |
//! | `GET /random-question` | one question object |
//! | `GET /files/{task_id}` | the attachment bytes |
//! | `POST /submit` | `Submission` → `ScoreResponse` |
//!
//! This client is used only by deterministic application code (the CLI, the
//! evaluation runner and the web app). It is never exposed to the model:
//! the model cannot list questions, fetch other tasks' files, or submit.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::net::{self, NetError};

/// One benchmark question as served by `GET /questions`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Question {
    pub task_id: String,
    pub question: String,
    #[serde(rename = "Level", default, deserialize_with = "level")]
    pub level: Option<String>,
    /// Empty when the task has no attachment.
    #[serde(default)]
    pub file_name: String,
}

impl Question {
    pub fn attachment_name(&self) -> Option<&str> {
        let name = self.file_name.trim();
        (!name.is_empty()).then_some(name)
    }
}

/// `Level` is served as a string, but accept a number too.
fn level<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::String(text) => Some(text),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct AnswerItem {
    pub task_id: String,
    pub submitted_answer: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Submission {
    pub username: String,
    pub agent_code: String,
    pub answers: Vec<AnswerItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ScoreResponse {
    pub username: String,
    pub score: f64,
    pub correct_count: u32,
    pub total_attempted: u32,
    pub message: String,
    pub timestamp: String,
}

/// An attachment downloaded from `GET /files/{task_id}`.
#[derive(Clone, Debug)]
pub struct Attachment {
    pub file_name: String,
    pub content_type: Option<String>,
    pub bytes: bytes::Bytes,
}

#[derive(Debug, Error)]
pub enum GaiaError {
    #[error("scoring API request failed: {0}")]
    Transport(String),
    #[error("scoring API returned {status}: {detail}")]
    Status { status: u16, detail: String },
    #[error("scoring API returned an unexpected body: {0}")]
    Decode(String),
    #[error("attachment exceeds the {limit}-byte limit")]
    TooLarge { limit: u64 },
    /// The request may or may not have been processed. Never retried
    /// automatically for submissions.
    #[error("submission outcome is unknown: {0}")]
    Uncertain(String),
    /// The connection was never established, so the server cannot have
    /// processed the request.
    #[error("the request was not sent: {0}")]
    NotSent(String),
}

impl GaiaError {
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Status { status, .. } => *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

#[derive(Clone)]
pub struct GaiaClient {
    base_url: String,
    client: reqwest::Client,
    max_download_bytes: u64,
    submit_timeout: Duration,
}

impl GaiaClient {
    pub fn new(
        base_url: impl Into<String>,
        timeout: Duration,
        max_download_bytes: u64,
    ) -> Result<Self, GaiaError> {
        let client = reqwest::Client::builder()
            .user_agent(net::USER_AGENT)
            .timeout(timeout)
            // The scoring host is fixed; nothing should redirect us elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| GaiaError::Transport(error.to_string()))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client,
            max_download_bytes,
            submit_timeout: Duration::from_secs(120),
        })
    }

    /// How long to wait for `POST /submit` before declaring the outcome unknown.
    pub fn with_submit_timeout(mut self, timeout: Duration) -> Self {
        self.submit_timeout = timeout;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn questions(&self) -> Result<Vec<Question>, GaiaError> {
        self.get_json("/questions").await
    }

    pub async fn random_question(&self) -> Result<Question, GaiaError> {
        self.get_json("/random-question").await
    }

    /// Download a task's attachment. Retries transient failures.
    pub async fn attachment(&self, question: &Question) -> Result<Option<Attachment>, GaiaError> {
        let Some(file_name) = question.attachment_name() else {
            return Ok(None);
        };
        let task_id = url_segment(&question.task_id)?;
        let url = format!("{}/files/{task_id}", self.base_url);
        let mut attempt = 0;
        loop {
            match self.download(&url).await {
                Ok((content_type, bytes)) => {
                    return Ok(Some(Attachment {
                        file_name: file_name.to_owned(),
                        content_type,
                        bytes,
                    }));
                }
                Err(error) if error.is_transient() && attempt < 2 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn download(&self, url: &str) -> Result<(Option<String>, bytes::Bytes), GaiaError> {
        let response = self.client.get(url).send().await.map_err(transport)?;
        let response = check_status(response).await?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = net::read_limited(response, self.max_download_bytes)
            .await
            .map_err(|error| match error {
                NetError::TooLarge { limit } => GaiaError::TooLarge { limit },
                other => GaiaError::Transport(other.to_string()),
            })?;
        Ok((content_type, bytes))
    }

    /// Submit answers. Exactly one HTTP attempt, never retried, and the
    /// failure is classified by what it proves:
    ///
    /// | Outcome | Error | Could the leaderboard have changed? |
    /// | --- | --- | --- |
    /// | connection never established | [`GaiaError::NotSent`] | no |
    /// | 400, 404, 422 (documented for invalid input) | [`GaiaError::Status`] | no, per the API contract |
    /// | other 4xx (proxy 401/403, 408, 429, ...) | [`GaiaError::Status`], treated as uncertain by `submission` | maybe |
    /// | timeout, connection lost after sending | [`GaiaError::Uncertain`] | maybe |
    /// | 5xx (the API documents 500 for "failed to update dataset") | [`GaiaError::Uncertain`] | maybe |
    /// | 2xx with an unreadable body, or 3xx | [`GaiaError::Uncertain`] | maybe |
    pub async fn submit(&self, submission: &Submission) -> Result<ScoreResponse, GaiaError> {
        let response = self
            .client
            .post(format!("{}/submit", self.base_url))
            .timeout(self.submit_timeout)
            .json(submission)
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() && !error.is_timeout() {
                    GaiaError::NotSent(error.to_string())
                } else {
                    GaiaError::Uncertain(error.to_string())
                }
            })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) && !(400..500).contains(&status) {
            let body = response.text().await.unwrap_or_default();
            return Err(GaiaError::Uncertain(format!(
                "HTTP {status}: {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        let response = check_status(response).await?;
        response
            .json::<ScoreResponse>()
            .await
            .map_err(|error| GaiaError::Uncertain(format!("response could not be read: {error}")))
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, GaiaError> {
        let mut attempt = 0;
        loop {
            let result = async {
                let response = self
                    .client
                    .get(format!("{}{path}", self.base_url))
                    .send()
                    .await
                    .map_err(transport)?;
                let response = check_status(response).await?;
                response
                    .json::<T>()
                    .await
                    .map_err(|error| GaiaError::Decode(error.to_string()))
            }
            .await;
            match result {
                Err(error) if error.is_transient() && attempt < 2 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
                }
                other => return other,
            }
        }
    }
}

fn transport(error: reqwest::Error) -> GaiaError {
    GaiaError::Transport(error.to_string())
}

async fn check_status(response: reqwest::Response) -> Result<reqwest::Response, GaiaError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| value.get("detail").map(|detail| detail.to_string()))
        .unwrap_or(body);
    Err(GaiaError::Status {
        status: status.as_u16(),
        detail: detail.chars().take(500).collect(),
    })
}

/// Task ids are UUIDs; refuse anything that could alter the request path.
fn url_segment(task_id: &str) -> Result<&str, GaiaError> {
    if !task_id.is_empty()
        && task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(task_id)
    } else {
        Err(GaiaError::Decode(format!("unsafe task id `{task_id}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_deserialize_from_the_live_shape() {
        let json = r#"[{"task_id":"abc-1","question":"Q?","Level":"1","file_name":""},
                       {"task_id":"abc-2","question":"Q2","Level":1,"file_name":"x.xlsx"}]"#;
        let questions: Vec<Question> = serde_json::from_str(json).expect("parses");
        assert_eq!(questions[0].attachment_name(), None);
        assert_eq!(questions[1].attachment_name(), Some("x.xlsx"));
        assert_eq!(questions[1].level.as_deref(), Some("1"));
    }

    #[test]
    fn task_ids_cannot_traverse_paths() {
        assert!(url_segment("../submit").is_err());
        assert!(url_segment("a/b").is_err());
        assert!(url_segment("").is_err());
        assert!(url_segment("8e867cd7-cff9-4e6c-867a-ff5ddc2550be").is_ok());
    }

    #[test]
    fn submission_serializes_to_the_api_schema() {
        let submission = Submission {
            username: "victornitu".to_owned(),
            agent_code:
                "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main"
                    .to_owned(),
            answers: vec![AnswerItem {
                task_id: "t1".to_owned(),
                submitted_answer: "42".to_owned(),
            }],
        };
        let value = serde_json::to_value(&submission).expect("serializes");
        assert_eq!(
            value,
            serde_json::json!({
                "username": "victornitu",
                "agent_code": "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main",
                "answers": [{"task_id": "t1", "submitted_answer": "42"}]
            })
        );
    }
}
