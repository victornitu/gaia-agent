//! Application wiring shared by the CLI and the web server.

use std::sync::Arc;

use anyhow::Context;

use crate::agent::{GaiaAgent, ModelHandle};
use crate::config::Config;
use crate::eval::experiment::BenchmarkInfo;
use crate::eval::runner::Evaluator;
use crate::eval::store::{RunManifest, RunStore};
use crate::gaia::{GaiaClient, Question};
use crate::redact::Redactor;
use crate::sandbox::{PythonSandbox, SandboxLimits};
use crate::tools::Services;

#[derive(Clone)]
pub struct App {
    pub config: Config,
    pub gaia: GaiaClient,
    pub store: RunStore,
    pub services: Services,
    pub redactor: Redactor,
}

impl App {
    pub fn new(config: Config) -> anyhow::Result<Self> {
        let gaia = GaiaClient::new(
            &config.gaia.api_url,
            config.limits.http_timeout,
            config.limits.max_download_bytes,
        )
        .context("creating the scoring API client")?;
        let python = match &config.python_wasm {
            Some(path) => match PythonSandbox::load(path, SandboxLimits::default()) {
                Ok(sandbox) => Some(sandbox),
                Err(error) => {
                    tracing::warn!(%error, "Python sandbox disabled");
                    None
                }
            },
            None => None,
        };
        let services = Services::from_config(&config, python).context("creating tool services")?;
        let store = RunStore::new(&config.data_dir);
        let redactor = Redactor::from_config(&config);
        Ok(Self {
            config,
            gaia,
            store,
            services,
            redactor,
        })
    }

    /// Connect the configured model and assemble the agent.
    pub fn agent(&self) -> anyhow::Result<Arc<GaiaAgent>> {
        let model = ModelHandle::connect(&self.config.model)?;
        Ok(Arc::new(GaiaAgent::new(
            model,
            self.config.model.clone(),
            self.services.clone(),
            self.redactor.clone(),
        )))
    }

    pub fn evaluator(&self) -> anyhow::Result<Evaluator> {
        Ok(Evaluator::new(
            self.agent()?,
            self.gaia.clone(),
            self.store.clone(),
        ))
    }

    /// Create a run of `selected`, drawn from the full question set
    /// `benchmark`, under `evaluator`'s experiment identity.
    pub fn create_run(
        &self,
        evaluator: &Evaluator,
        benchmark: &[Question],
        selected: Vec<Question>,
        label: Option<String>,
    ) -> anyhow::Result<RunManifest> {
        Ok(self.store.create_with(
            &self.config.model.reference,
            self.settings(),
            selected,
            label,
            Some(evaluator.experiment.clone()),
            Some(BenchmarkInfo::of(benchmark)),
        )?)
    }

    /// Non-secret settings recorded with each run for reproducibility.
    pub fn settings(&self) -> serde_json::Value {
        let limits = &self.config.limits;
        serde_json::json!({
            "model": self.config.model.reference,
            "max_output_tokens": self.config.model.max_output_tokens,
            "temperature": self.config.model.temperature,
            "max_turns": limits.max_turns,
            "max_tool_calls": limits.max_tool_calls,
            "max_identical_tool_calls": limits.max_identical_tool_calls,
            "max_tokens_per_task": limits.max_tokens_per_task,
            "task_timeout_secs": limits.task_timeout.as_secs(),
            "max_cost_usd_per_run": limits.max_cost_usd_per_run,
            "max_cost_usd_per_task": limits.max_cost_usd_per_task,
            "max_model_calls": limits.max_model_calls,
            "unknown_cost": limits.unknown_cost,
            "service_prices": limits.service_prices,
            "concurrency": limits.concurrency,
            "task_retries": limits.task_retries,
            "tools": self.services.enabled_tools(),
            "search_provider": self.config.search.as_ref().map(|search| search.provider.to_string()),
            "transcription": self.services.transcriber.as_ref().map(|transcriber| transcriber.describe()),
            "video_model": self.services.video.as_ref().map(|video| video.model().to_owned()),
            "inference": self.config.model.endpoint.as_ref().map(|endpoint| endpoint.describe()),
            "agent_version": env!("CARGO_PKG_VERSION"),
        })
    }
}
