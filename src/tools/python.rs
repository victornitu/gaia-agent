//! `run_python`: bounded computation in the WebAssembly sandbox.

use std::sync::Arc;

use rig::tool::{Tool, ToolContext, ToolExecutionError};
use schemars::JsonSchema;
use serde::Deserialize;

use super::text::truncate;
use super::{TaskContext, ToolError, schema};
use crate::sandbox::{PythonOutcome, PythonSandbox};

#[derive(Clone)]
pub struct RunPython {
    pub sandbox: PythonSandbox,
    pub task: Arc<TaskContext>,
    pub max_chars: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunPythonArgs {
    /// A complete Python 3.12 program. Print the values you need.
    pub code: String,
}

impl RunPython {
    pub const NAME_STR: &'static str = "run_python";
}

impl Tool for RunPython {
    const NAME: &'static str = Self::NAME_STR;
    type Args = RunPythonArgs;
    type Output = PythonOutcome;
    type Error = ToolError;

    fn description(&self) -> String {
        "Run a Python 3.12 program in an isolated sandbox and return stdout/stderr. Standard library \
         only (csv, json, re, math, statistics, datetime, itertools, collections, fractions, \
         decimal); no pip packages, no network, no subprocesses. The task attachment, if any, is \
         readable under /data (spreadsheets also as one CSV per sheet; read_attachment lists the \
         paths). CPU, memory and time are limited. Use it for data processing, counting, sorting, \
         string manipulation and for running code supplied with a question."
            .to_owned()
    }

    fn parameters(&self) -> serde_json::Value {
        schema::<RunPythonArgs>()
    }

    fn map_error(&self, error: ToolError) -> ToolExecutionError {
        error.into_execution_error()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: RunPythonArgs,
    ) -> Result<PythonOutcome, ToolError> {
        if args.code.len() > 100_000 {
            return Err(ToolError::InvalidArgs(
                "program is longer than 100 kB".to_owned(),
            ));
        }
        let data_dir = self
            .task
            .attachment
            .as_ref()
            .and_then(|attachment| attachment.sandbox_path());
        let mut outcome = self
            .sandbox
            .run_until(&args.code, data_dir, self.task.deadline)
            .await
            .map_err(|error| ToolError::Unavailable(error.to_string()))?;
        outcome.stdout = truncate(&outcome.stdout, self.max_chars);
        outcome.stderr = truncate(&outcome.stderr, 4_000);
        Ok(outcome)
    }
}
