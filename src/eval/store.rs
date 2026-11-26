//! Evaluation persistence: one directory per run, one JSON file per task.
//!
//! ```text
//! data/runs/<run_id>/run.json              manifest: questions, model, limits, status
//! data/runs/<run_id>/tasks/<task_id>.json  one TaskResult per completed task
//! data/runs/<run_id>/submission.json       submission state machine (if submitted)
//! data/runs/<run_id>/submission-preview.json  validated payload from a dry run
//! ```
//!
//! Plain files keep results inspectable with `jq` and diffable, need no
//! database server, and make "resume" simple: a task is done when its file
//! exists. Every write goes to a temporary file that is then renamed, so a
//! crash never leaves a half-written record.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::agent::TaskResult;
use crate::gaia::{Question, ScoreResponse, Submission};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("run `{0}` does not exist")]
    NotFound(String),
    #[error("invalid identifier `{0}`")]
    InvalidId(String),
    #[error("storage I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt record {path}: {reason}")]
    Corrupt { path: String, reason: String },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Created,
    Running,
    Completed,
    /// Stopped by the operator; resumable.
    Cancelled,
    /// Stopped because the run's cost budget was reached; resumable.
    BudgetExhausted,
    /// The process stopped while running (found on load); resumable.
    Interrupted,
}

/// Everything needed to reproduce or resume a run, minus credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunManifest {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub status: RunStatus,
    pub model: String,
    pub settings: serde_json::Value,
    pub questions: Vec<Question>,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionState {
    /// Written before the request is sent. Finding it later means the
    /// outcome is unknown.
    Pending,
    Succeeded,
    /// The server rejected the request; nothing was recorded.
    Failed,
    /// The request may have been recorded (timeout, lost connection).
    Uncertain,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubmissionRecord {
    pub state: SubmissionState,
    pub submitted_by: String,
    pub attempted_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub payload: Submission,
    pub response: Option<ScoreResponse>,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct RunStore {
    root: PathBuf,
}

impl RunStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            root: data_dir.as_ref().join("runs"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A new, sortable, collision-resistant run id: `20261126T193000Z-a1b2c3`.
    pub fn new_run_id() -> String {
        format!(
            "{}-{:06x}",
            Utc::now().format("%Y%m%dT%H%M%SZ"),
            rand::random::<u32>() & 0xff_ffff
        )
    }

    pub fn create(
        &self,
        model: &str,
        settings: serde_json::Value,
        questions: Vec<Question>,
        label: Option<String>,
    ) -> Result<RunManifest, StoreError> {
        let now = Utc::now();
        let manifest = RunManifest {
            id: Self::new_run_id(),
            created_at: now,
            updated_at: now,
            status: RunStatus::Created,
            model: model.to_owned(),
            settings,
            questions,
            label,
        };
        std::fs::create_dir_all(self.run_dir(&manifest.id)?.join("tasks"))?;
        self.save_manifest(&manifest)?;
        Ok(manifest)
    }

    fn run_dir(&self, run_id: &str) -> Result<PathBuf, StoreError> {
        if !is_valid_run_id(run_id) {
            return Err(StoreError::InvalidId(run_id.to_owned()));
        }
        Ok(self.root.join(run_id))
    }

    fn task_path(&self, run_id: &str, task_id: &str) -> Result<PathBuf, StoreError> {
        if task_id.is_empty()
            || !task_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(StoreError::InvalidId(task_id.to_owned()));
        }
        Ok(self
            .run_dir(run_id)?
            .join("tasks")
            .join(format!("{task_id}.json")))
    }

    pub fn save_manifest(&self, manifest: &RunManifest) -> Result<(), StoreError> {
        write_json(&self.run_dir(&manifest.id)?.join("run.json"), manifest)
    }

    pub fn load_manifest(&self, run_id: &str) -> Result<RunManifest, StoreError> {
        let path = self.run_dir(run_id)?.join("run.json");
        if !path.exists() {
            return Err(StoreError::NotFound(run_id.to_owned()));
        }
        read_json(&path)
    }

    pub fn set_status(&self, run_id: &str, status: RunStatus) -> Result<RunManifest, StoreError> {
        let mut manifest = self.load_manifest(run_id)?;
        manifest.status = status;
        manifest.updated_at = Utc::now();
        self.save_manifest(&manifest)?;
        Ok(manifest)
    }

    pub fn save_result(&self, run_id: &str, result: &TaskResult) -> Result<(), StoreError> {
        write_json(&self.task_path(run_id, &result.task_id)?, result)
    }

    pub fn load_result(
        &self,
        run_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskResult>, StoreError> {
        let path = self.task_path(run_id, task_id)?;
        if !path.exists() {
            return Ok(None);
        }
        read_json(&path).map(Some)
    }

    /// Results in question order.
    pub fn load_results(&self, run_id: &str) -> Result<Vec<TaskResult>, StoreError> {
        let manifest = self.load_manifest(run_id)?;
        let mut results = Vec::new();
        for question in &manifest.questions {
            if let Some(result) = self.load_result(run_id, &question.task_id)? {
                results.push(result);
            }
        }
        Ok(results)
    }

    /// Newest first.
    pub fn list(&self) -> Result<Vec<RunManifest>, StoreError> {
        let mut manifests = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Ok(manifests);
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_valid_run_id(&name)
                && let Ok(manifest) = self.load_manifest(&name)
            {
                manifests.push(manifest);
            }
        }
        manifests.sort_by_key(|manifest| std::cmp::Reverse(manifest.created_at));
        Ok(manifests)
    }

    /// Mark runs left in `Running` by a previous process as interrupted.
    pub fn recover_interrupted(&self) -> Result<Vec<String>, StoreError> {
        let mut recovered = Vec::new();
        for manifest in self.list()? {
            if manifest.status == RunStatus::Running {
                self.set_status(&manifest.id, RunStatus::Interrupted)?;
                recovered.push(manifest.id);
            }
        }
        Ok(recovered)
    }

    pub fn load_submission(&self, run_id: &str) -> Result<Option<SubmissionRecord>, StoreError> {
        let path = self.run_dir(run_id)?.join("submission.json");
        if !path.exists() {
            return Ok(None);
        }
        read_json(&path).map(Some)
    }

    pub fn save_submission(
        &self,
        run_id: &str,
        record: &SubmissionRecord,
    ) -> Result<(), StoreError> {
        write_json(&self.run_dir(run_id)?.join("submission.json"), record)
    }

    pub fn save_preview(
        &self,
        run_id: &str,
        submission: &Submission,
    ) -> Result<PathBuf, StoreError> {
        let path = self.run_dir(run_id)?.join("submission-preview.json");
        write_json(&path, submission)?;
        Ok(path)
    }
}

pub fn is_valid_run_id(run_id: &str) -> bool {
    let bytes = run_id.as_bytes();
    bytes.len() == 23
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'T'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'Z'
        && bytes[16] == b'-'
        && bytes[17..]
            .iter()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(|error| StoreError::Corrupt {
        path: path.display().to_string(),
        reason: error.to_string(),
    })?;
    let temporary = path.with_extension(format!("json.tmp-{}", std::process::id()));
    std::fs::write(&temporary, json)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, StoreError> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|error| StoreError::Corrupt {
        path: path.display().to_string(),
        reason: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_ids_are_validated() {
        let id = RunStore::new_run_id();
        assert!(is_valid_run_id(&id), "{id}");
        for bad in [
            "",
            "../etc",
            "20261126T193000Z-zzzzzz",
            "20261126T193000Z-ABCDEF",
            "20261126T193000Z-a1b2c3/../x",
        ] {
            assert!(!is_valid_run_id(bad), "{bad}");
        }
    }

    #[test]
    fn create_list_and_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RunStore::new(dir.path());
        let question = Question {
            task_id: "t1".into(),
            question: "q".into(),
            level: None,
            file_name: String::new(),
        };
        let manifest = store
            .create("mock/model", serde_json::json!({}), vec![question], None)
            .expect("created");
        assert_eq!(store.list().expect("listed").len(), 1);
        assert_eq!(
            store
                .load_manifest(&manifest.id)
                .expect("loaded")
                .questions
                .len(),
            1
        );
        assert!(store.load_result(&manifest.id, "t1").expect("ok").is_none());
        assert!(store.load_result(&manifest.id, "../run").is_err());
        store
            .set_status(&manifest.id, RunStatus::Running)
            .expect("set");
        assert_eq!(
            store.recover_interrupted().expect("recovered"),
            vec![manifest.id.clone()]
        );
        assert_eq!(
            store.load_manifest(&manifest.id).expect("loaded").status,
            RunStatus::Interrupted
        );
    }
}
