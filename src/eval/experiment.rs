//! Experiment identity: what must stay the same for results to be
//! comparable, and the rule for resuming a run.
//!
//! A run's results are one experiment only if every task ran with the same
//! model, generation settings, prompts, tools, per-task limits and integrity
//! policy. Resuming under a different configuration would silently mix two
//! experiments under one manifest (review finding P2-01), so:
//!
//! * the identity is recorded in the manifest when a run first executes;
//! * a resume whose **fingerprint** differs is refused, with the list of
//!   differing components;
//! * a resume from different **build contents** with an identical
//!   fingerprint is refused unless the operator explicitly allows it; the
//!   allowance is recorded in the manifest, and every attempt records the
//!   build that executed it ([`crate::agent::AttemptProvenance`]).
//!
//! Build contents are identified by [`crate::provenance`]'s digest of the
//! source files, which works without `.git`; the Git revision is recorded
//! beside it when known, and the compiler version too.
//!
//! **Part of the fingerprint** (task-level experimental configuration):
//! model and generation settings, prompts, tools and their configuration,
//! per-task limits, the integrity policy, and every **price** that drives
//! admission: the model's catalog prices and the operator's secondary-service
//! prices (R2-P2-05). A price change changes which operations a task may
//! perform, so it is a different experiment.
//!
//! **Not part of it** (operational settings that do not change what a task
//! does): credentials, concurrency, the run-level cost cap, the data
//! directory. Rotating a key never invalidates a run, and no credential is
//! ever written into the manifest. Service endpoints are fixed per provider
//! in the code, so the provider name identifies them.
//!
//! **Inference configuration.** A model family (Claude Sonnet), a deployed
//! model identifier (`global.anthropic.claude-sonnet-5-5` on one gateway), a
//! transport protocol (Chat Completions, Responses, Messages) and an
//! endpoint are four different things, and changing any of them can change
//! behaviour even when the model is nominally the same. When the model is
//! reached through a custom endpoint, or carries operator metadata, the
//! identity records an `inference` block: canonical model, protocol,
//! normalized endpoint, exact remote model id, effective capabilities,
//! limits and pricing source (the prices themselves are under `prices`).
//! The credential, the auth header style and unrelated variables are not in
//! it. In plain catalog mode the block is absent, so identities of runs
//! recorded before it existed are unchanged.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::agent::{GaiaAgent, prompts};
use crate::gaia::Question;
use crate::sandbox::PYTHON_WASM_SHA256;

pub const RIG_VERSION: &str = "0.47.1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Experiment {
    pub fingerprint: String,
    pub app_version: String,
    pub source_commit: String,
    /// "true", "false" or "unknown" (see `build.rs`).
    pub source_dirty: String,
    /// Digest of the build inputs (see [`crate::provenance`]). Empty in
    /// records written before it existed.
    #[serde(default)]
    pub source_sha256: String,
    #[serde(default)]
    pub rustc_version: String,
    pub rig_version: String,
    pub model: String,
    pub generation: serde_json::Value,
    pub prompt_sha256: String,
    pub tools: Vec<String>,
    pub tool_config: serde_json::Value,
    pub task_limits: serde_json::Value,
    pub integrity_policy_sha256: String,
    /// Prices used for admission and accounting.
    #[serde(default)]
    pub prices: serde_json::Value,
    /// Custom endpoint and operator metadata (see the module docs); `None`
    /// in plain catalog mode and in records written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference: Option<serde_json::Value>,
}

/// The inference block of `agent`'s identity, or `None` in plain catalog
/// mode (the canonical reference then determines everything).
pub fn inference_identity(agent: &GaiaAgent) -> Option<serde_json::Value> {
    let handle = &agent.model;
    if !handle.connection.is_custom() && agent.model_config.metadata.is_empty() {
        return None;
    }
    let profile = &handle.profile;
    Some(serde_json::json!({
        "canonical_model": handle.reference,
        "protocol": handle.connection.protocol,
        "endpoint": handle.connection.endpoint,
        "remote_model_id": handle.connection.remote_model_id,
        "capabilities": {
            "tools": profile.tools,
            "images": profile.images,
        },
        "limits": {
            "max_input_tokens": profile.max_input_tokens,
            "max_output_tokens": profile.max_output_tokens,
            "context_window": profile.context_window,
        },
        "pricing_source": profile.pricing_source,
    }))
}

/// This binary's build-content digest.
pub const SOURCE_SHA256: &str = env!("GAIA_SOURCE_SHA256");

/// The benchmark a run was drawn from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkInfo {
    /// Questions served by `GET /questions` when the run was created.
    pub question_count: usize,
    pub question_set_sha256: String,
}

impl BenchmarkInfo {
    pub fn of(questions: &[Question]) -> Self {
        Self {
            question_count: questions.len(),
            question_set_sha256: digest_json(&questions),
        }
    }
}

/// Result of comparing a run's recorded identity with the current one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Compatibility {
    Same,
    /// Same configuration, different or uncertain source revision.
    SourceChanged {
        recorded: String,
        current: String,
    },
    /// Components whose configuration differs.
    Incompatible(Vec<String>),
}

pub fn digest_json<T: Serialize + ?Sized>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

impl Experiment {
    /// The identity of `agent`'s configuration and of this binary.
    pub fn of(agent: &GaiaAgent) -> Self {
        let config = &agent.model_config;
        let services = &agent.services;
        let limits = &services.limits;
        let generation = serde_json::json!({
            "max_output_tokens": config.max_output_tokens,
            "temperature": config.temperature,
            "reasoning_effort": config.reasoning_effort.map(|effort| format!("{effort:?}")),
            "prompt_cache": config.prompt_cache,
        });
        let prompt_sha256 = digest_json(&[
            prompts::PREAMBLE,
            prompts::FORCE_ANSWER,
            prompts::MISSING_ANSWER_LINE,
            prompts::AMBIGUOUS_ANSWER_LINES,
            prompts::TASK_TEMPLATE_VERSION,
        ]);
        let tools: Vec<String> = services
            .enabled_tools()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let tool_config = serde_json::json!({
            "search": services.search.as_ref().map(|search| search.provider().to_string()),
            "transcription": services.transcriber.as_ref().map(|transcriber| transcriber.describe()),
            "video": services.video.as_ref().map(|video| video.model().to_owned()),
            "python": services.python.as_ref().map(|python| serde_json::json!({
                "interpreter_sha256": PYTHON_WASM_SHA256,
                "fuel": python.limits().fuel,
                "max_memory_bytes": python.limits().max_memory_bytes,
                "max_output_bytes": python.limits().max_output_bytes,
                "wall_time_secs": python.limits().wall_time.as_secs(),
            })),
        });
        let task_limits = serde_json::json!({
            "max_turns": limits.max_turns,
            "max_tool_calls": limits.max_tool_calls,
            "max_identical_tool_calls": limits.max_identical_tool_calls,
            "max_tokens_per_task": limits.max_tokens_per_task,
            "max_model_calls": limits.max_model_calls,
            "max_search_calls": limits.max_search_calls,
            "max_transcriptions": limits.max_transcriptions,
            "max_video_calls": limits.max_video_calls,
            "max_cost_usd_per_task": limits.max_cost_usd_per_task,
            "unknown_cost": limits.unknown_cost,
            "task_timeout_secs": limits.task_timeout.as_secs(),
            "http_timeout_secs": limits.http_timeout.as_secs(),
            "max_download_bytes": limits.max_download_bytes,
            "max_tool_output_chars": limits.max_tool_output_chars,
            "task_retries": limits.task_retries,
        });
        let integrity_policy_sha256 = digest_json(&services.http.policy().describe());
        let prices = serde_json::json!({
            "model": agent.model.pricing().map(|pricing| serde_json::json!({
                "input": pricing.input,
                "output": pricing.output,
                "cache_read": pricing.cache_read,
                "cache_write": pricing.cache_write,
            })),
            "services": limits.service_prices,
        });
        let app_version = env!("CARGO_PKG_VERSION").to_owned();
        let inference = inference_identity(agent);
        let mut identity = serde_json::json!({
            "app_version": app_version,
            "rig_version": RIG_VERSION,
            "model": agent.model.reference,
            "generation": generation,
            "prompt_sha256": prompt_sha256,
            "tools": tools,
            "tool_config": tool_config,
            "task_limits": task_limits,
            "integrity_policy_sha256": integrity_policy_sha256,
            "prices": prices,
        });
        if let (Some(inference), Some(identity)) = (&inference, identity.as_object_mut()) {
            identity.insert("inference".to_owned(), inference.clone());
        }
        let fingerprint = digest_json(&identity);
        Self {
            fingerprint,
            app_version,
            source_commit: env!("GAIA_SOURCE_COMMIT").to_owned(),
            source_dirty: env!("GAIA_SOURCE_DIRTY").to_owned(),
            source_sha256: SOURCE_SHA256.to_owned(),
            rustc_version: env!("GAIA_RUSTC_VERSION").to_owned(),
            rig_version: RIG_VERSION.to_owned(),
            model: agent.model.reference.clone(),
            generation,
            prompt_sha256,
            tools,
            tool_config,
            task_limits,
            integrity_policy_sha256,
            prices,
            inference,
        }
    }

    /// Compare a recorded identity (`self`) with the current one.
    pub fn compare(&self, current: &Experiment) -> Compatibility {
        if self.fingerprint != current.fingerprint {
            let mut differences = Vec::new();
            let mut differs = |name: &str, same: bool| {
                if !same {
                    differences.push(name.to_owned());
                }
            };
            differs("app version", self.app_version == current.app_version);
            differs("Rig version", self.rig_version == current.rig_version);
            differs("model", self.model == current.model);
            differs("generation settings", self.generation == current.generation);
            differs("prompts", self.prompt_sha256 == current.prompt_sha256);
            differs("tools", self.tools == current.tools);
            differs(
                "tool configuration",
                self.tool_config == current.tool_config,
            );
            differs("task limits", self.task_limits == current.task_limits);
            differs(
                "integrity policy",
                self.integrity_policy_sha256 == current.integrity_policy_sha256,
            );
            differs("prices", self.prices == current.prices);
            let part = |experiment: &Experiment, key: &str| {
                experiment
                    .inference
                    .as_ref()
                    .and_then(|inference| inference.get(key))
                    .cloned()
            };
            for (key, name) in [
                ("protocol", "API protocol"),
                ("endpoint", "inference endpoint"),
                ("remote_model_id", "remote model id"),
                ("capabilities", "model capabilities"),
                ("limits", "model limits"),
                ("pricing_source", "pricing source"),
            ] {
                differs(name, part(self, key) == part(current, key));
            }
            if differences.is_empty() {
                differences.push("fingerprint".to_owned());
            }
            return Compatibility::Incompatible(differences);
        }
        // The content digest decides when both sides have one; records
        // written before it existed fall back to a clean, known commit.
        let same_source = if !self.source_sha256.is_empty() && !current.source_sha256.is_empty() {
            self.source_sha256 == current.source_sha256
        } else {
            let known_clean = |experiment: &Experiment| {
                experiment.source_commit != "unknown" && experiment.source_dirty == "false"
            };
            self.source_commit == current.source_commit && known_clean(self) && known_clean(current)
        };
        if same_source {
            Compatibility::Same
        } else {
            let describe = |experiment: &Experiment| {
                let digest = if experiment.source_sha256.is_empty() {
                    "no content digest"
                } else {
                    &experiment.source_sha256[..12]
                };
                format!(
                    "{digest} (commit {}, dirty: {})",
                    experiment.source_commit, experiment.source_dirty
                )
            };
            Compatibility::SourceChanged {
                recorded: describe(self),
                current: describe(current),
            }
        }
    }
}
