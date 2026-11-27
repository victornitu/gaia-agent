//! Evaluation persistence: one directory per run.
//!
//! ```text
//! data/runs/<run_id>/run.json                     manifest: questions, experiment, status
//! data/runs/<run_id>/run.lock                     advisory lock held by the process executing or submitting the run
//! data/runs/<run_id>/starts/<task_id>.<n>.json    attempt n was admitted: written before any billable work
//! data/runs/<run_id>/attempts/<task_id>.<n>.json  attempt n's terminal result, never overwritten
//! data/runs/<run_id>/submissions/<n>.json         every submission attempt
//! data/runs/<run_id>/submission-preview.json      the last reviewed candidate (dry run)
//! data/runs/<run_id>/tasks/<task_id>.json         legacy only: effective results of runs written before attempt history
//! ```
//!
//! # Authoritative state
//!
//! The **attempt history is the only authority** for task execution
//! (review finding R2-P2-02). A task's effective result is *derived*: the
//! terminal record with the highest attempt number. There is no second
//! "effective result" file that could disagree with the history after a
//! crash between two writes. An attempt has two records:
//!
//! 1. its **start** record, created exclusively *before* any billable work,
//!    with the reservation the run ledger holds for it (R2-P1-02);
//! 2. its **terminal** record, created exclusively when it ends.
//!
//! A start without a terminal record is an attempt whose process died. The
//! run's lock holder reconciles it ([`RunStore::reconcile`]) into a terminal
//! `Interrupted` record charged at its full reservation: nothing it might
//! have spent becomes invisible, and reconciliation is idempotent.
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
//! * **Fail closed** (R2-P2-04). Only `NotFound` means "no records"; any
//!   other error reading a directory is returned, never treated as empty.
//!   Directory `fsync` failures after creating or replacing a record are
//!   errors, because a rename that is not yet durable proves nothing after a
//!   crash. This assumes a local POSIX filesystem whose `fsync` is honest.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::experiment::{BenchmarkInfo, Experiment};
use crate::agent::budget::Accounting;
use crate::agent::{TaskResult, TaskStatus};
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
    #[error("conflicting records for {path}: {reason}")]
    Conflict { path: String, reason: String },
    #[error(
        "run `{run_id}` has interrupted attempts whose spend cannot be estimated ({attempts}); start a new run, or remove the run cost cap to resume"
    )]
    UncertainExpenditure { run_id: String, attempts: String },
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
    #[serde(default)]
    pub source_sha256: String,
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

/// The durable evidence that an attempt was admitted, written before the
/// attempt does any billable work.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AttemptStart {
    pub run_id: String,
    pub task_id: String,
    pub run_attempt: u32,
    pub started_at: DateTime<Utc>,
    pub experiment_fingerprint: Option<String>,
    pub source_sha256: Option<String>,
    /// The run-level reservation held for this attempt (estimated USD);
    /// `None` when no task cost ceiling could be computed.
    pub reserved_usd: Option<f64>,
    pub pid: u32,
}

/// An exclusive hold on a run, released on drop (or when the process dies).
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

/// Named storage operations that tests can make fail (fault injection).
/// Permission-based tests are unreliable (root ignores them), so the
/// fail-closed paths are exercised through these points instead. Empty, and
/// so inert, unless a test arms a point.
#[derive(Clone, Debug, Default)]
pub struct Faults(Arc<Mutex<HashSet<&'static str>>>);

impl Faults {
    /// Make every later `point` operation fail with an I/O error.
    pub fn arm(&self, point: &'static str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(point);
    }

    pub fn disarm(&self, point: &'static str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(point);
    }

    fn check(&self, point: &'static str) -> Result<(), StoreError> {
        let armed = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(point);
        if armed {
            return Err(StoreError::Io(std::io::Error::other(format!(
                "injected fault: {point}"
            ))));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct RunStore {
    root: PathBuf,
    faults: Faults,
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
            faults: Faults::default(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Fault-injection points: `attempt-start`, `attempt-record`,
    /// `list-attempts`, `list-submissions`, `submission-create`,
    /// `submission-update`, `manifest-write`.
    pub fn faults(&self) -> &Faults {
        &self.faults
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
        std::fs::create_dir_all(dir.join("starts"))?;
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
        self.faults.check("manifest-write")?;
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

    fn numbered_records(
        &self,
        dir: &Path,
        prefix: &str,
        point: &'static str,
    ) -> Result<Vec<(u32, PathBuf)>, StoreError> {
        self.faults.check(point)?;
        let mut numbered = Vec::new();
        for name in list_dir(dir)? {
            if let Some(number) = name
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(".json"))
                .and_then(|number| number.parse::<u32>().ok())
            {
                numbered.push((number, dir.join(&name)));
            }
        }
        numbered.sort_by_key(|(number, _)| *number);
        Ok(numbered)
    }

    /// The next attempt number of a task: one past every start and terminal
    /// record (and the legacy effective result).
    pub fn next_attempt_number(&self, run_id: &str, task_id: &str) -> Result<u32, StoreError> {
        let task_id = Self::checked_task_id(task_id)?;
        let dir = self.run_dir(run_id)?;
        let prefix = format!("{task_id}.");
        let starts = self.numbered_records(&dir.join("starts"), &prefix, "list-attempts")?;
        let terminals = self.numbered_records(&dir.join("attempts"), &prefix, "list-attempts")?;
        let legacy = self.load_legacy_result(run_id, task_id)?;
        let highest = starts
            .iter()
            .chain(terminals.iter())
            .map(|(number, _)| *number)
            .chain(legacy.map(|result| result.run_attempt))
            .max()
            .unwrap_or(0);
        Ok(highest + 1)
    }

    /// Durably record that an attempt was admitted, before it does any
    /// billable work. Exclusive: a second writer of the same attempt fails
    /// with [`StoreError::Exists`].
    pub fn begin_attempt(&self, start: &AttemptStart) -> Result<(), StoreError> {
        self.faults.check("attempt-start")?;
        let task_id = Self::checked_task_id(&start.task_id)?;
        let path = self
            .run_dir(&start.run_id)?
            .join("starts")
            .join(format!("{task_id}.{}.json", start.run_attempt));
        create_json(&path, start)
    }

    /// Every start record of a task, oldest first.
    pub fn load_starts(
        &self,
        run_id: &str,
        task_id: &str,
    ) -> Result<Vec<AttemptStart>, StoreError> {
        let task_id = Self::checked_task_id(task_id)?;
        let dir = self.run_dir(run_id)?.join("starts");
        self.numbered_records(&dir, &format!("{task_id}."), "list-attempts")?
            .into_iter()
            .map(|(_, path)| read_json(&path))
            .collect()
    }

    /// Record an attempt's terminal result (append-only, exclusive). This is
    /// the task's only execution record: the effective result is derived
    /// from the history, so there is no second write to fall out of step.
    pub fn save_attempt(&self, run_id: &str, result: &TaskResult) -> Result<(), StoreError> {
        self.faults.check("attempt-record")?;
        let task_id = Self::checked_task_id(&result.task_id)?;
        let path = self
            .run_dir(run_id)?
            .join("attempts")
            .join(format!("{task_id}.{}.json", result.run_attempt));
        create_json(&path, result)
    }

    /// The effective result of a run written before attempt history.
    fn load_legacy_result(
        &self,
        run_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskResult>, StoreError> {
        let path = self.task_path(run_id, task_id)?;
        match read_json(&path) {
            Ok(result) => Ok(Some(result)),
            Err(StoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A task's effective result: its latest terminal attempt. Derived from
    /// the history on every read.
    pub fn load_result(
        &self,
        run_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskResult>, StoreError> {
        Ok(self.load_attempts(run_id, task_id)?.pop())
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

    /// Every terminal attempt of a task, oldest first. A record whose task
    /// or attempt number disagrees with its file name is a conflict, not a
    /// result. Runs written before attempt history fall back to their
    /// legacy effective result.
    pub fn load_attempts(
        &self,
        run_id: &str,
        task_id: &str,
    ) -> Result<Vec<TaskResult>, StoreError> {
        let task_id = Self::checked_task_id(task_id)?;
        let dir = self.run_dir(run_id)?.join("attempts");
        let mut attempts = Vec::new();
        for (number, path) in
            self.numbered_records(&dir, &format!("{task_id}."), "list-attempts")?
        {
            let result: TaskResult = read_json(&path)?;
            if result.task_id != task_id || result.run_attempt != number {
                return Err(StoreError::Conflict {
                    path: path.display().to_string(),
                    reason: format!(
                        "the record is for task {} attempt {}",
                        result.task_id, result.run_attempt
                    ),
                });
            }
            attempts.push(result);
        }
        let legacy = self.load_legacy_result(run_id, task_id)?;
        match (attempts.last(), legacy) {
            (None, Some(legacy)) => attempts.push(legacy),
            (Some(latest), Some(legacy)) if legacy.run_attempt > latest.run_attempt => {
                return Err(StoreError::Conflict {
                    path: self.task_path(run_id, task_id)?.display().to_string(),
                    reason: format!(
                        "the legacy result claims attempt {} but the history ends at {}",
                        legacy.run_attempt, latest.run_attempt
                    ),
                });
            }
            _ => {}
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

    /// Turn every started-but-unfinished attempt into a terminal
    /// `Interrupted` record, charged at its full reservation (or, when it
    /// had none, at `fallback_charge`). The caller must hold the run lock:
    /// then no live process owns an unfinished attempt. Idempotent: an
    /// attempt that already has a terminal record is left alone. Returns the
    /// reconciled `(task, attempt)` pairs.
    pub fn reconcile(
        &self,
        run_id: &str,
        fallback_charge: Option<f64>,
    ) -> Result<Vec<(String, u32)>, StoreError> {
        let manifest = self.load_manifest(run_id)?;
        let mut orphans = Vec::new();
        for question in &manifest.questions {
            let finished: HashSet<u32> = self
                .load_attempts(run_id, &question.task_id)?
                .iter()
                .map(|attempt| attempt.run_attempt)
                .collect();
            for start in self.load_starts(run_id, &question.task_id)? {
                if !finished.contains(&start.run_attempt) {
                    orphans.push((question.clone(), start));
                }
            }
        }
        let unpriced: Vec<String> = orphans
            .iter()
            .filter(|(_, start)| start.reserved_usd.or(fallback_charge).is_none())
            .map(|(_, start)| format!("{}#{}", start.task_id, start.run_attempt))
            .collect();
        if !unpriced.is_empty() {
            return Err(StoreError::UncertainExpenditure {
                run_id: run_id.to_owned(),
                attempts: unpriced.join(", "),
            });
        }
        let mut reconciled = Vec::new();
        for (question, start) in orphans {
            let charge = start.reserved_usd.or(fallback_charge).unwrap_or(0.0);
            let result = interrupted_result(&question, &manifest.model, &start, charge);
            match self.save_attempt(run_id, &result) {
                Ok(()) | Err(StoreError::Exists(_)) => {}
                Err(error) => return Err(error),
            }
            reconciled.push((start.task_id, start.run_attempt));
        }
        Ok(reconciled)
    }

    /// Readable runs (newest first) and the run directories that could not
    /// be read.
    pub fn list_report(&self) -> (Vec<RunManifest>, Vec<UnreadableRun>) {
        let mut manifests = Vec::new();
        let mut unreadable = Vec::new();
        let names = match list_dir(&self.root) {
            Ok(names) => names,
            Err(error) => {
                unreadable.push(UnreadableRun {
                    id: "(runs directory)".to_owned(),
                    reason: error.to_string(),
                });
                return (manifests, unreadable);
            }
        };
        for name in names {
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
    /// lock as interrupted, reconciling their unfinished attempts. A run
    /// another live process is executing (its lock is held) is left alone.
    pub fn recover_interrupted(&self) -> Result<Vec<String>, StoreError> {
        let mut recovered = Vec::new();
        for manifest in self.list()? {
            if manifest.status == RunStatus::Running && self.recover_run(&manifest.id)? {
                recovered.push(manifest.id);
            }
        }
        Ok(recovered)
    }

    /// Recover one run if, *under its lock*, it is still `Running` (review
    /// finding R2-P2-03). The status seen before taking the lock is only a
    /// hint: the executor may have finished and released the lock in
    /// between, so the manifest is re-read once the lock is held. Returns
    /// whether the run was marked interrupted.
    pub fn recover_run(&self, run_id: &str) -> Result<bool, StoreError> {
        let _lock = match self.lock_run(run_id) {
            Ok(lock) => lock,
            Err(StoreError::Busy(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        if self.load_manifest(run_id)?.status != RunStatus::Running {
            return Ok(false);
        }
        let reconciled = match self.reconcile(run_id, None) {
            Ok(reconciled) => reconciled,
            Err(StoreError::UncertainExpenditure { attempts, .. }) => {
                self.update_manifest(run_id, |manifest| {
                    manifest.status = RunStatus::Interrupted;
                    manifest.note = Some(format!(
                        "interrupted; attempts {attempts} have no recorded reservation and need review"
                    ));
                })?;
                return Ok(true);
            }
            Err(error) => return Err(error),
        };
        self.update_manifest(run_id, |manifest| {
            manifest.status = RunStatus::Interrupted;
            if !reconciled.is_empty() {
                manifest.note = Some(format!(
                    "interrupted; {} unfinished attempt(s) recorded as interrupted and charged at their reservation",
                    reconciled.len()
                ));
            }
        })?;
        Ok(true)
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
        for (number, path) in
            self.numbered_records(&dir.join("submissions"), "", "list-submissions")?
        {
            let record: SubmissionRecord = read_json(&path)?;
            if record.sequence != number {
                return Err(StoreError::Conflict {
                    path: path.display().to_string(),
                    reason: format!("the record claims sequence {}", record.sequence),
                });
            }
            records.push(record);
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
        self.faults.check("submission-create")?;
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
        self.faults.check("submission-update")?;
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

/// Flush a directory so a rename or link in it survives a crash. Errors
/// are returned: without this flush, a published record may vanish after a
/// power loss, so the write is not yet durable (R2-P2-04).
fn sync_dir(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// File names in `dir`; an absent directory has none. Any other error (an
/// unreadable directory, a failing entry) is returned: unreadable is not
/// empty.
fn list_dir(dir: &Path) -> Result<Vec<String>, StoreError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// The terminal record of an attempt whose process died: no answer, and
/// charged at its reservation because whatever it spent is unknown.
fn interrupted_result(
    question: &Question,
    model: &str,
    start: &AttemptStart,
    charge: f64,
) -> TaskResult {
    let now = Utc::now();
    TaskResult {
        task_id: start.task_id.clone(),
        question: question.question.clone(),
        attachment: None,
        model: model.to_owned(),
        status: TaskStatus::Interrupted,
        answer: None,
        raw_answer: None,
        final_message: None,
        error: Some(format!(
            "the process stopped during this attempt (started {}, pid {}); its spend is unknown and is charged at its reservation",
            start.started_at, start.pid
        )),
        started_at: start.started_at,
        finished_at: now,
        duration_ms: 0,
        input_tokens: 0,
        output_tokens: 0,
        estimated_cost_usd: None,
        model_calls: 0,
        tool_calls: 0,
        skipped_tool_calls: 0,
        attempts: 0,
        accounting: Accounting {
            unreported_cost_usd: charge,
            complete: false,
            ..Accounting::default()
        },
        sources: Vec::new(),
        run_attempt: start.run_attempt,
        provenance: None,
        trace: Vec::new(),
    }
}

/// Atomically replace `path` with `value`.
fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), StoreError> {
    let temporary = write_temporary(path, value)?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    sync_dir(path)
}

/// Atomically create `path` with `value`; fail if it already exists.
fn create_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), StoreError> {
    let temporary = write_temporary(path, value)?;
    let linked = std::fs::hard_link(&temporary, path);
    let _ = std::fs::remove_file(&temporary);
    match linked {
        Ok(()) => sync_dir(path),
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

    /// R2-P2-03, controlled interleaving: recovery sees `Running`, the
    /// executor then completes and releases its lock, and only then does
    /// recovery take the lock. The previous code changed the run to
    /// `Interrupted` from the stale observation; the status is now re-read
    /// under the lock and the completed run is left alone.
    #[test]
    fn recovery_revalidates_the_status_under_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RunStore::new(dir.path());
        let manifest = store
            .create("m", serde_json::json!({}), vec![question("t1")], None)
            .expect("created");
        let executor = RunStore::new(dir.path());
        let lock = executor.lock_run(&manifest.id).expect("executor lock");
        executor
            .set_status(&manifest.id, RunStatus::Running)
            .expect("running");
        // 1. Recovery observes a running run (and cannot lock it yet).
        let observed: Vec<String> = store
            .list()
            .expect("list")
            .into_iter()
            .filter(|run| run.status == RunStatus::Running)
            .map(|run| run.id)
            .collect();
        assert_eq!(observed, vec![manifest.id.clone()]);
        assert!(
            !store
                .recover_run(&manifest.id)
                .expect("busy is not an error")
        );
        // 2. The executor completes and releases the lock.
        executor
            .set_status(&manifest.id, RunStatus::Completed)
            .expect("completed");
        drop(lock);
        // 3. Recovery acts on its stale observation.
        assert!(!store.recover_run(&manifest.id).expect("recovery"));
        assert_eq!(
            store.load_manifest(&manifest.id).expect("loaded").status,
            RunStatus::Completed
        );
        // A genuinely abandoned run is still recovered.
        store
            .set_status(&manifest.id, RunStatus::Running)
            .expect("running");
        assert!(store.recover_run(&manifest.id).expect("recovery"));
        assert_eq!(
            store.load_manifest(&manifest.id).expect("loaded").status,
            RunStatus::Interrupted
        );
    }

    fn start(run_id: &str, attempt: u32, reserved: Option<f64>) -> AttemptStart {
        AttemptStart {
            run_id: run_id.to_owned(),
            task_id: "t1".to_owned(),
            run_attempt: attempt,
            started_at: Utc::now(),
            experiment_fingerprint: None,
            source_sha256: None,
            reserved_usd: reserved,
            pid: 1,
        }
    }

    #[test]
    fn reconciliation_charges_reservations_and_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RunStore::new(dir.path());
        let id = store
            .create("m", serde_json::json!({}), vec![question("t1")], None)
            .expect("created")
            .id;
        store
            .begin_attempt(&start(&id, 1, Some(0.75)))
            .expect("start");
        assert_eq!(
            store.reconcile(&id, None).expect("reconciled"),
            vec![("t1".to_owned(), 1)]
        );
        let interrupted = store
            .load_result(&id, "t1")
            .expect("load")
            .expect("recorded");
        assert_eq!(interrupted.status, TaskStatus::Interrupted);
        assert_eq!(interrupted.accounting.charged_usd(), 0.75);
        assert!(store.reconcile(&id, None).expect("again").is_empty());
        assert_eq!(store.load_attempts(&id, "t1").expect("history").len(), 1);
        assert_eq!(store.next_attempt_number(&id, "t1").expect("next"), 2);
    }

    /// An unfinished attempt with no recorded reservation and no fallback
    /// ceiling cannot be charged safely: the operator has to decide.
    #[test]
    fn an_unpriceable_interrupted_attempt_needs_the_operator() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RunStore::new(dir.path());
        let id = store
            .create("m", serde_json::json!({}), vec![question("t1")], None)
            .expect("created")
            .id;
        store.begin_attempt(&start(&id, 1, None)).expect("start");
        assert!(matches!(
            store.reconcile(&id, None),
            Err(StoreError::UncertainExpenditure { .. })
        ));
        assert!(store.load_attempts(&id, "t1").expect("history").is_empty());
        // With a ceiling to charge (the run's task cap), it is reconciled.
        assert_eq!(store.reconcile(&id, Some(1.0)).expect("ok").len(), 1);
    }

    /// Recovery under a storage fault fails without marking anything.
    #[test]
    fn recovery_under_a_storage_fault_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RunStore::new(dir.path());
        let id = store
            .create("m", serde_json::json!({}), vec![question("t1")], None)
            .expect("created")
            .id;
        store.set_status(&id, RunStatus::Running).expect("running");
        store
            .begin_attempt(&start(&id, 1, Some(1.0)))
            .expect("start");
        store.faults().arm("list-attempts");
        assert!(store.recover_interrupted().is_err());
        store.faults().disarm("list-attempts");
        assert_eq!(
            store.load_manifest(&id).expect("loaded").status,
            RunStatus::Running
        );
        assert_eq!(store.recover_interrupted().expect("ok"), vec![id]);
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
        let attempt = store
            .root()
            .join(&manifest.id)
            .join("attempts")
            .join("t1.1.json");
        std::fs::write(&attempt, b"{ not json").expect("write");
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
