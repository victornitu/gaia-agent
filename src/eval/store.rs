//! Evaluation persistence: one directory per run.
//!
//! ```text
//! data/runs/<run_id>/run.json                     manifest: questions, experiment, status
//! data/runs/<run_id>/run.lock                     advisory lock held by the process executing or submitting the run
//! data/runs/<run_id>/tasks/<task_id>.json         the effective (latest) result of each task
//! data/runs/<run_id>/attempts/<task_id>.<n>.json  every executed attempt, never overwritten
//! data/runs/<run_id>/submissions/<n>.json         every submission attempt, never overwritten
//! data/runs/<run_id>/submission-preview.json      the last reviewed candidate (dry run)
//! ```
//!
//! # Guarantees and their limits
//!
//! * **Atomic replacement.** Mutable records (`run.json`, `tasks/*.json`)
//!   are written to a uniquely named temporary file, flushed with `fsync`,
//!   renamed over the target, and the directory is flushed. A reader sees
//!   the old or the new record, never a mix. Durability after a power loss
//!   depends on the filesystem honouring `fsync`.
//! * **Exclusive creation.** Append-only records (attempts, submissions) are
//!   written to a temporary file and published with `hard_link`, which fails
//!   if the target exists. Two writers, in one process or in two, cannot
//!   both create the same record, and a published record is always
//!   complete.
//! * **One executor per run.** `run.lock` is an OS advisory lock
//!   (`flock`), released automatically if the holder dies. The evaluator
//!   holds it for the whole run and submission holds it while acquiring and
//!   sending, so a CLI process and the web server cannot execute or submit
//!   the same run at once. It assumes a local filesystem: advisory locks on
//!   network filesystems may not be enforced.
//! * **No silent corruption.** A record that fails to parse is an error, not
//!   a missing result; listing reports unreadable runs instead of skipping
//!   them.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::experiment::{BenchmarkInfo, Experiment};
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
    #[error("run `{0}` is being executed or submitted by another process")]
    Busy(String),
    #[error("record {0} already exists")]
    Exists(String),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Created,
    Running,
    /// Every selected question has a persisted, terminal result.
    Completed,
    /// Stopped gracefully by the operator (running tasks finished); resumable.
    Cancelled,
    /// Interrupted immediately by the operator; resumable. Requests that
    /// were in flight may still have been billed.
    Aborted,
    /// No further task fits the run's cost cap; resumable with a larger cap.
    BudgetExhausted,
    /// The process stopped while running (found on startup); resumable.
    Interrupted,
    /// Ended without every task having a result (for example, a task could
    /// not be started); resumable.
    Incomplete,
    /// A result could not be saved. No new tasks were started; inspect the
    /// storage problem before resuming.
    StorageFailed,
}

/// One resume of a run, recorded so mixed provenance is visible.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ResumeRecord {
    pub at: DateTime<Utc>,
    pub source_commit: String,
    pub source_dirty: String,
    /// The operator allowed a different source revision.
    pub source_change_allowed: bool,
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
    /// Fixed when the run first executes.
    #[serde(default)]
    pub experiment: Option<Experiment>,
    /// The full question set the selection was drawn from.
    #[serde(default)]
    pub benchmark: Option<BenchmarkInfo>,
    #[serde(default)]
    pub resumes: Vec<ResumeRecord>,
    /// Why the run last stopped, when not obvious from the status.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionState {
    /// Written before the request is sent. Finding it later means the
    /// process stopped mid-submission: the outcome is unknown.
    Pending,
    Succeeded,
    /// The request never reached the server (connection refused, DNS):
    /// nothing can have been recorded.
    NotSent,
    /// The server rejected the request as invalid (4xx): nothing was
    /// recorded, per the API contract.
    #[serde(alias = "failed")]
    Rejected,
    /// The request may have been recorded (timeout, lost connection,
    /// server error, unreadable success response).
    Uncertain,
}

impl SubmissionState {
    /// Whether this outcome proves nothing was recorded by the server.
    pub fn is_definitely_unrecorded(self) -> bool {
        matches!(self, Self::NotSent | Self::Rejected)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubmissionRecord {
    /// 1 for the first submission attempt of the run, 2 for the next, ...
    #[serde(default = "one")]
    pub sequence: u32,
    pub state: SubmissionState,
    pub submitted_by: String,
    pub attempted_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Digest of the reviewed candidate this attempt sent.
    #[serde(default)]
    pub candidate_sha256: String,
    pub payload: Submission,
    pub response: Option<ScoreResponse>,
    pub error: Option<String>,
    /// For a repeat after an uncertain or successful attempt: the operator's
    /// explicit acknowledgement of the previous attempt.
    #[serde(default)]
    pub override_of: Option<u32>,
}

fn one() -> u32 {
    1
}

/// An exclusive hold on a run, released on drop (or when the process dies).
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

#[derive(Clone)]
pub struct RunStore {
    root: PathBuf,
}

/// A run directory that could not be read.
#[derive(Clone, Debug)]
pub struct UnreadableRun {
    pub id: String,
    pub reason: String,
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
        self.create_with(model, settings, questions, label, None, None)
    }

    pub fn create_with(
        &self,
        model: &str,
        settings: serde_json::Value,
        questions: Vec<Question>,
        label: Option<String>,
        experiment: Option<Experiment>,
        benchmark: Option<BenchmarkInfo>,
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
            experiment,
            benchmark,
            resumes: Vec::new(),
            note: None,
        };
        let dir = self.run_dir(&manifest.id)?;
        std::fs::create_dir_all(dir.join("tasks"))?;
        std::fs::create_dir_all(dir.join("attempts"))?;
        self.save_manifest(&manifest)?;
        Ok(manifest)
    }

    fn run_dir(&self, run_id: &str) -> Result<PathBuf, StoreError> {
        if !is_valid_run_id(run_id) {
            return Err(StoreError::InvalidId(run_id.to_owned()));
        }
        Ok(self.root.join(run_id))
    }

    fn checked_task_id(task_id: &str) -> Result<&str, StoreError> {
        if task_id.is_empty()
            || task_id.len() > 128
            || !task_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(StoreError::InvalidId(task_id.to_owned()));
        }
        Ok(task_id)
    }

    fn task_path(&self, run_id: &str, task_id: &str) -> Result<PathBuf, StoreError> {
        let task_id = Self::checked_task_id(task_id)?;
        Ok(self
            .run_dir(run_id)?
            .join("tasks")
            .join(format!("{task_id}.json")))
    }

    /// Take the run's exclusive lock, or fail with [`StoreError::Busy`].
    pub fn lock_run(&self, run_id: &str) -> Result<RunLock, StoreError> {
        let dir = self.run_dir(run_id)?;
        if !dir.join("run.json").exists() {
            return Err(StoreError::NotFound(run_id.to_owned()));
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("run.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(RunLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(StoreError::Busy(run_id.to_owned())),
            Err(std::fs::TryLockError::Error(error)) => Err(StoreError::Io(error)),
        }
    }

    /// Whether some process currently holds the run's lock.
    pub fn is_locked(&self, run_id: &str) -> Result<bool, StoreError> {
        match self.lock_run(run_id) {
            Ok(_) => Ok(false),
            Err(StoreError::Busy(_)) => Ok(true),
            Err(error) => Err(error),
        }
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

    /// Update the manifest. Callers that are not the run's executor must
    /// hold the run lock.
    pub fn update_manifest(
        &self,
        run_id: &str,
        change: impl FnOnce(&mut RunManifest),
    ) -> Result<RunManifest, StoreError> {
        let mut manifest = self.load_manifest(run_id)?;
        change(&mut manifest);
        manifest.updated_at = Utc::now();
        self.save_manifest(&manifest)?;
        Ok(manifest)
    }

    pub fn set_status(&self, run_id: &str, status: RunStatus) -> Result<RunManifest, StoreError> {
        self.update_manifest(run_id, |manifest| manifest.status = status)
    }

    /// Record an executed attempt (append-only) and make it the task's
    /// effective result. The attempt record is written first: if the second
    /// write fails, the attempt and its spend are still on record.
    pub fn save_attempt(&self, run_id: &str, result: &TaskResult) -> Result<(), StoreError> {
        let task_id = Self::checked_task_id(&result.task_id)?;
        let path = self
            .run_dir(run_id)?
            .join("attempts")
            .join(format!("{task_id}.{}.json", result.run_attempt));
        create_json(&path, result)?;
        self.save_result(run_id, result)
    }

    /// Replace a task's effective result.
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

    /// Effective results in question order.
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

    /// Every recorded attempt of a task, oldest first. Runs written before
    /// attempt history existed fall back to the effective result.
    pub fn load_attempts(
        &self,
        run_id: &str,
        task_id: &str,
    ) -> Result<Vec<TaskResult>, StoreError> {
        let task_id = Self::checked_task_id(task_id)?;
        let dir = self.run_dir(run_id)?.join("attempts");
        let prefix = format!("{task_id}.");
        let mut numbered = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if let Some(number) = name
                    .strip_prefix(&prefix)
                    .and_then(|rest| rest.strip_suffix(".json"))
                    .and_then(|number| number.parse::<u32>().ok())
                {
                    numbered.push((number, dir.join(&name)));
                }
            }
        }
        numbered.sort_by_key(|(number, _)| *number);
        let mut attempts = Vec::new();
        for (_, path) in numbered {
            attempts.push(read_json(&path)?);
        }
        if attempts.is_empty()
            && let Some(result) = self.load_result(run_id, task_id)?
        {
            attempts.push(result);
        }
        Ok(attempts)
    }

    /// Every recorded attempt of every task of the run.
    pub fn load_all_attempts(&self, run_id: &str) -> Result<Vec<TaskResult>, StoreError> {
        let manifest = self.load_manifest(run_id)?;
        let mut attempts = Vec::new();
        for question in &manifest.questions {
            attempts.extend(self.load_attempts(run_id, &question.task_id)?);
        }
        Ok(attempts)
    }

    /// Readable runs (newest first) and the run directories that could not
    /// be read.
    pub fn list_report(&self) -> (Vec<RunManifest>, Vec<UnreadableRun>) {
        let mut manifests = Vec::new();
        let mut unreadable = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return (manifests, unreadable);
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_valid_run_id(&name) {
                continue;
            }
            match self.load_manifest(&name) {
                Ok(manifest) => manifests.push(manifest),
                Err(error) => unreadable.push(UnreadableRun {
                    id: name,
                    reason: error.to_string(),
                }),
            }
        }
        manifests.sort_by_key(|manifest| std::cmp::Reverse(manifest.created_at));
        (manifests, unreadable)
    }

    /// Readable runs, newest first; unreadable ones are logged.
    pub fn list(&self) -> Result<Vec<RunManifest>, StoreError> {
        let (manifests, unreadable) = self.list_report();
        for run in unreadable {
            tracing::warn!(run_id = %run.id, reason = %run.reason, "unreadable run record");
        }
        Ok(manifests)
    }

    /// Mark runs left in `Running` by a process that no longer holds their
    /// lock as interrupted. A run another live process is executing (its
    /// lock is held) is left alone.
    pub fn recover_interrupted(&self) -> Result<Vec<String>, StoreError> {
        let mut recovered = Vec::new();
        for manifest in self.list()? {
            if manifest.status == RunStatus::Running
                && let Ok(_lock) = self.lock_run(&manifest.id)
            {
                self.set_status(&manifest.id, RunStatus::Interrupted)?;
                recovered.push(manifest.id);
            }
        }
        Ok(recovered)
    }

    /// All submission attempts of a run, oldest first.
    pub fn load_submissions(&self, run_id: &str) -> Result<Vec<SubmissionRecord>, StoreError> {
        let dir = self.run_dir(run_id)?;
        let mut records = Vec::new();
        // Records written before attempt history existed.
        let legacy = dir.join("submission.json");
        if legacy.exists() {
            records.push(read_json::<SubmissionRecord>(&legacy)?);
        }
        let mut numbered = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir.join("submissions")) {
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(number) = name
                    .strip_suffix(".json")
                    .and_then(|number| number.parse::<u32>().ok())
                {
                    numbered.push((number, entry.path()));
                }
            }
        }
        numbered.sort_by_key(|(number, _)| *number);
        for (_, path) in numbered {
            records.push(read_json(&path)?);
        }
        Ok(records)
    }

    /// The latest submission attempt.
    pub fn load_submission(&self, run_id: &str) -> Result<Option<SubmissionRecord>, StoreError> {
        Ok(self.load_submissions(run_id)?.pop())
    }

    /// Create submission record `record.sequence`, failing with
    /// [`StoreError::Exists`] if another writer created it first.
    pub fn create_submission(
        &self,
        run_id: &str,
        record: &SubmissionRecord,
    ) -> Result<(), StoreError> {
        let path = self
            .run_dir(run_id)?
            .join("submissions")
            .join(format!("{}.json", record.sequence));
        create_json(&path, record)
    }

    /// Record the outcome of submission `record.sequence`.
    pub fn update_submission(
        &self,
        run_id: &str,
        record: &SubmissionRecord,
    ) -> Result<(), StoreError> {
        let path = self
            .run_dir(run_id)?
            .join("submissions")
            .join(format!("{}.json", record.sequence));
        write_json(&path, record)
    }

    pub fn save_preview(
        &self,
        run_id: &str,
        preview: &impl Serialize,
    ) -> Result<PathBuf, StoreError> {
        let path = self.run_dir(run_id)?.join("submission-preview.json");
        write_json(&path, preview)?;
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

/// A temporary path next to `path`, unique across processes and threads.
fn temporary_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = format!(
        "tmp-{}-{}-{:08x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        rand::random::<u32>()
    );
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.{unique}"))
}

/// Write `value` to a new temporary file next to `path` and flush it.
fn write_temporary<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<PathBuf, StoreError> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(|error| StoreError::Corrupt {
        path: path.display().to_string(),
        reason: error.to_string(),
    })?;
    let temporary = temporary_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let written = file.write_all(&json).and_then(|()| file.sync_all());
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(temporary)
}

/// Flush a directory so a rename or link in it survives a crash (Unix).
fn sync_dir(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

/// Atomically replace `path` with `value`.
fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), StoreError> {
    let temporary = write_temporary(path, value)?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    sync_dir(path);
    Ok(())
}

/// Atomically create `path` with `value`; fail if it already exists.
fn create_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), StoreError> {
    let temporary = write_temporary(path, value)?;
    let linked = std::fs::hard_link(&temporary, path);
    let _ = std::fs::remove_file(&temporary);
    match linked {
        Ok(()) => {
            sync_dir(path);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(StoreError::Exists(path.display().to_string()))
        }
        Err(error) => Err(error.into()),
    }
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

    fn question(task_id: &str) -> Question {
        Question {
            task_id: task_id.into(),
            question: "q".into(),
            level: None,
            file_name: String::new(),
        }
    }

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
        let manifest = store
            .create(
                "mock/model",
                serde_json::json!({}),
                vec![question("t1")],
                None,
            )
            .expect("created");
        assert_eq!(store.list().expect("listed").len(), 1);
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

    #[test]
    fn a_running_run_held_by_a_live_process_is_not_marked_interrupted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RunStore::new(dir.path());
        let manifest = store
            .create("m", serde_json::json!({}), vec![question("t1")], None)
            .expect("created");
        store
            .set_status(&manifest.id, RunStatus::Running)
            .expect("set");
        // A second store instance stands in for another process.
        let other_process = RunStore::new(dir.path());
        let _held = other_process.lock_run(&manifest.id).expect("locked");
        assert!(matches!(
            store.lock_run(&manifest.id),
            Err(StoreError::Busy(_))
        ));
        assert!(store.recover_interrupted().expect("ok").is_empty());
        assert_eq!(
            store.load_manifest(&manifest.id).expect("loaded").status,
            RunStatus::Running
        );
    }

    #[test]
    fn exclusive_records_cannot_be_created_twice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.json");
        create_json(&path, &1).expect("created");
        assert!(matches!(create_json(&path, &2), Err(StoreError::Exists(_))));
        assert_eq!(read_json::<i32>(&path).expect("read"), 1);
        let leftovers = std::fs::read_dir(dir.path()).expect("dir").count();
        assert_eq!(leftovers, 1, "no temporary files are left behind");
    }

    /// Regression for P2-02: the temporary file name used to be
    /// `<name>.json.tmp-<pid>`, shared by every thread of a process, so
    /// concurrent writers of one record could clobber each other's
    /// temporary file and fail the rename.
    #[test]
    fn concurrent_writers_never_produce_an_invalid_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("record.json");
        let threads: Vec<_> = (0..8)
            .map(|writer| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for round in 0..50 {
                        write_json(&path, &serde_json::json!({"writer": writer, "round": round, "pad": "x".repeat(4096)}))
                            .expect("every write succeeds");
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("joins");
        }
        let value: serde_json::Value = read_json(&path).expect("valid JSON");
        assert!(value["writer"].is_number());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("dir")
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    }

    #[test]
    fn corrupt_records_are_errors_and_unreadable_runs_are_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RunStore::new(dir.path());
        let manifest = store
            .create("m", serde_json::json!({}), vec![question("t1")], None)
            .expect("created");
        let task = store.task_path(&manifest.id, "t1").expect("path");
        std::fs::write(&task, b"{ not json").expect("write");
        assert!(matches!(
            store.load_result(&manifest.id, "t1"),
            Err(StoreError::Corrupt { .. })
        ));
        assert!(store.load_results(&manifest.id).is_err());
        let broken = RunStore::new_run_id();
        std::fs::create_dir_all(store.root().join(&broken)).expect("dir");
        std::fs::write(store.root().join(&broken).join("run.json"), b"[").expect("write");
        let (readable, unreadable) = store.list_report();
        assert_eq!(readable.len(), 1);
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].id, broken);
    }
}
