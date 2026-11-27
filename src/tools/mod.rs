//! The agent's tools.
//!
//! Each tool is a Rust type implementing Rig's [`rig::tool::Tool`] trait:
//! typed `Args` (deserialized and validated by Rig from the model's JSON),
//! a JSON Schema shown to the model, and an async `call`. Rig owns dispatch,
//! argument decoding and feeding results back into the conversation; the
//! tools own every side effect and enforce their own resource limits.
//!
//! Tools are built per task by [`Toolkit`], so per-task state (the
//! attachment, fetched-page cache) can never leak between tasks.

pub mod attachment;
pub mod calculator;
pub mod chess;
pub mod python;
pub mod text;
pub mod video;
pub mod web;
pub mod wikipedia;

use std::sync::Arc;

use rig::tool::{ToolErrorKind, ToolExecutionError};
use thiserror::Error;

use crate::config::{Config, Limits};
use crate::net::{NetError, SafeHttp};
use crate::sandbox::PythonSandbox;
use crate::services::{SearchClient, Transcriber, VideoAnalyzer};

/// Errors a tool reports to the model. Every variant's message is written
/// for the model: it explains what went wrong and, where useful, what to try
/// instead. Messages never include credentials or local paths.
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("upstream service error: {0}")]
    Upstream(String),
    #[error("{0}")]
    Failed(String),
}

impl From<NetError> for ToolError {
    fn from(error: NetError) -> Self {
        match error {
            NetError::Forbidden(reason) => Self::Refused(reason),
            NetError::InvalidUrl(reason) => Self::InvalidArgs(reason),
            NetError::Status { status: 404, url } => Self::NotFound(format!("{url} returned 404")),
            other => Self::Network(other.to_string()),
        }
    }
}

impl ToolError {
    /// Convert to Rig's error with the message visible to the model, so it
    /// can correct its arguments or choose another approach.
    pub fn into_execution_error(self) -> ToolExecutionError {
        let kind = match &self {
            Self::InvalidArgs(_) => ToolErrorKind::InvalidArgs,
            Self::NotFound(_) => ToolErrorKind::NotFound,
            Self::Refused(_) => return ToolExecutionError::refused(self.to_string()),
            Self::Unavailable(_) | Self::Upstream(_) => ToolErrorKind::Provider,
            Self::Network(_) => ToolErrorKind::Network,
            Self::Failed(_) => ToolErrorKind::Other,
        };
        ToolExecutionError::new(kind, self.to_string())
    }
}

/// The JSON Schema of a tool's arguments, derived from the Rust type so the
/// schema the model sees and the type Rig deserializes into cannot drift.
pub fn schema<T: schemars::JsonSchema>() -> serde_json::Value {
    let mut value = serde_json::to_value(schemars::schema_for!(T)).unwrap_or_default();
    if let Some(object) = value.as_object_mut() {
        // Metadata keys some providers reject in tool input schemas.
        object.remove("$schema");
        object.remove("title");
    }
    value
}

/// Process-wide services shared by every task's tools.
#[derive(Clone)]
pub struct Services {
    pub http: SafeHttp,
    pub search: Option<SearchClient>,
    pub transcriber: Option<Transcriber>,
    pub video: Option<VideoAnalyzer>,
    pub python: Option<PythonSandbox>,
    pub limits: Limits,
}

impl Services {
    pub fn from_config(config: &Config, python: Option<PythonSandbox>) -> Result<Self, NetError> {
        let http = SafeHttp::with_policy(
            config.limits.http_timeout,
            config.limits.max_download_bytes,
            std::sync::Arc::new(crate::integrity::IntegrityPolicy::new(&config.gaia.api_url)),
        )?;
        Ok(Self {
            search: config
                .search
                .clone()
                .map(|search| SearchClient::new(search, http.clone())),
            transcriber: config.transcription.clone().map(Transcriber::new),
            video: config.video.clone().map(VideoAnalyzer::new),
            http,
            python,
            limits: config.limits.clone(),
        })
    }

    /// Names of the tools that will be registered, for display.
    /// Which paid secondary services are configured.
    pub fn enabled_services(&self) -> crate::agent::budget::EnabledServices {
        crate::agent::budget::EnabledServices {
            search: self.search.is_some(),
            transcription: self.transcriber.is_some(),
            video: self.video.is_some(),
        }
    }

    pub fn enabled_tools(&self) -> Vec<&'static str> {
        let mut tools = vec![
            web::FetchUrl::NAME_STR,
            wikipedia::Wikipedia::NAME_STR,
            calculator::Calculator::NAME_STR,
            chess::ChessAnalysis::NAME_STR,
            attachment::ReadAttachment::NAME_STR,
            video::YoutubeVideo::NAME_STR,
        ];
        if self.search.is_some() {
            tools.insert(0, web::WebSearch::NAME_STR);
        }
        if self.python.is_some() {
            tools.push(python::RunPython::NAME_STR);
        }
        tools
    }
}

/// Per-task tool state.
pub struct TaskContext {
    pub attachment: Option<attachment::LoadedAttachment>,
    pub pages: text::PageCache,
    /// The question text, for the verbatim-search check.
    pub question: String,
    /// The task's absolute deadline; long-running tools stop by it.
    pub deadline: Option<std::time::Instant>,
    /// The task's spend authority: every secondary-service call is admitted
    /// here, against the same ledger as the model requests.
    pub ledger: Arc<crate::agent::budget::TaskLedger>,
    /// Every external source the tools read, for contamination review.
    pub sources: std::sync::Mutex<Vec<Source>>,
    /// Whether tools may return image content: the configured model is known
    /// to accept images. `false` (the default) for unsupported and unknown.
    pub images: bool,
}

/// One external source consulted by a tool.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Source {
    pub tool: String,
    /// A URL, `search:<query>`, or `attachment:<name>`.
    pub reference: String,
}

impl TaskContext {
    pub fn new(
        question: &str,
        attachment: Option<attachment::LoadedAttachment>,
        ledger: Arc<crate::agent::budget::TaskLedger>,
        deadline: Option<std::time::Instant>,
    ) -> Self {
        Self {
            attachment,
            pages: text::PageCache::default(),
            question: question.to_owned(),
            deadline,
            ledger,
            sources: std::sync::Mutex::default(),
            images: false,
        }
    }

    /// The same context with image output allowed or not.
    pub fn with_images(mut self, allowed: bool) -> Self {
        self.images = allowed;
        self
    }

    pub fn record_source(&self, tool: &str, reference: impl Into<String>) {
        let reference = reference.into();
        if let Ok(mut sources) = self.sources.lock()
            && sources.len() < 500
            && !sources
                .iter()
                .any(|source| source.tool == tool && source.reference == reference)
        {
            sources.push(Source {
                tool: tool.to_owned(),
                reference,
            });
        }
    }

    pub fn sources(&self) -> Vec<Source> {
        self.sources
            .lock()
            .map(|sources| sources.clone())
            .unwrap_or_default()
    }
}

/// Registers this task's tools on a Rig agent builder.
pub struct Toolkit {
    pub services: Services,
    pub task: Arc<TaskContext>,
}

impl Toolkit {
    pub fn register(self, builder: rig::AgentBuilder) -> rig::AgentBuilder {
        let Self { services, task } = self;
        let max_chars = services.limits.max_tool_output_chars;
        let mut builder = builder
            .tool(web::FetchUrl {
                http: services.http.clone(),
                pages: task.clone(),
                max_chars,
            })
            .tool(wikipedia::Wikipedia {
                http: services.http.clone(),
                pages: task.clone(),
                max_chars,
            })
            .tool(calculator::Calculator)
            .tool(chess::ChessAnalysis)
            .tool(attachment::ReadAttachment {
                task: task.clone(),
                transcriber: services.transcriber.clone(),
                max_chars,
            })
            .tool(video::YoutubeVideo {
                http: services.http.clone(),
                analyzer: services.video.clone(),
                task: task.clone(),
            });
        if let Some(search) = services.search.clone() {
            builder = builder.tool(web::WebSearch {
                search,
                policy: services.http.policy().clone(),
                task: task.clone(),
            });
        }
        if let Some(python) = services.python.clone() {
            builder = builder.tool(python::RunPython {
                sandbox: python,
                task: task.clone(),
                max_chars,
            });
        }
        builder
    }
}
