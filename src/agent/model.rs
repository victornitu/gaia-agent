//! Connecting the runtime model through Rig's model catalog.
//!
//! The model is configuration, not code: `AGENT_MODEL=anthropic/claude-sonnet-5-5`
//! or `openai/gpt-5.5` selects the provider and model, and Rig's catalog
//! supplies the wire protocol, the capability facts (vision, tool use,
//! context window) and list prices used for cost estimates.

use std::sync::Arc;

use rig::DynModel;
use rig::catalog::{Catalog, ModelSpec};
use rig::completion::Usage;
use rig::operation::Completion;
use rig::providers::registry::ConnectOptions;
use thiserror::Error;

use crate::config::ModelConfig;

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("model `{reference}` could not be connected: {reason}")]
    Connect { reference: String, reason: String },
    #[error("model `{reference}` cannot call tools, which this agent requires")]
    NoToolSupport { reference: String },
}

/// A connected completion model plus the catalog facts about it.
#[derive(Clone)]
pub struct ModelHandle {
    pub model: DynModel<Completion>,
    pub reference: String,
    pub spec: Option<Arc<ModelSpec>>,
}

impl ModelHandle {
    /// Connect with the key from the configuration. Rig would otherwise read
    /// the process environment itself; passing the key explicitly keeps one
    /// source of truth (and lets tests guarantee that no real key is used).
    pub fn connect(config: &ModelConfig) -> Result<Self, ModelError> {
        Self::connect_with(config, None)
    }

    /// Connect to a mock provider at `base_url` (tests): the real wire
    /// format, catalog prices and usage, without a real provider.
    #[doc(hidden)]
    pub fn connect_at(config: &ModelConfig, base_url: &str) -> Result<Self, ModelError> {
        Self::connect_with(config, Some(base_url))
    }

    fn connect_with(config: &ModelConfig, base_url: Option<&str>) -> Result<Self, ModelError> {
        let catalog = Catalog::builtin();
        let spec = catalog
            .resolve(config.reference.as_str())
            .ok()
            .map(|resolved| resolved.shared());
        if let Some(spec) = &spec
            && !spec.tools
        {
            return Err(ModelError::NoToolSupport {
                reference: config.reference.clone(),
            });
        }
        let api_key = config.api_key.as_ref().ok_or_else(|| ModelError::Connect {
            reference: config.reference.clone(),
            reason: format!(
                "no API key: set {}",
                crate::config::model_key_env(config.vendor())
                    .unwrap_or("the vendor's API key variable")
            ),
        })?;
        let mut options = ConnectOptions::new().api_key(api_key.expose().to_owned());
        if let Some(base_url) = base_url {
            options = options.base_url(base_url);
        }
        let model = catalog
            .connect_with(config.reference.as_str(), options)
            .map_err(|error| ModelError::Connect {
                reference: config.reference.clone(),
                reason: error.to_string(),
            })?;
        Ok(Self {
            model,
            reference: config.reference.clone(),
            spec,
        })
    }

    /// A handle around an arbitrary model (tests use Rig's mock model).
    pub fn custom(model: impl Into<DynModel<Completion>>, reference: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            reference: reference.into(),
            spec: None,
        }
    }

    pub fn accepts_images(&self) -> bool {
        self.spec.as_ref().is_none_or(|spec| spec.input.image)
    }

    /// Estimated cost in USD at the catalog's list prices, if known.
    pub fn estimate_cost(&self, usage: &Usage) -> Option<f64> {
        self.pricing()?.cost(usage).map(|cost| cost.total)
    }

    /// The catalog's list prices for this model, if known.
    pub fn pricing(&self) -> Option<&rig::catalog::Pricing> {
        self.spec.as_ref()?.pricing.as_ref()
    }

    pub fn describe_pricing(&self) -> Option<String> {
        let pricing = self.spec.as_ref()?.pricing.as_ref()?;
        Some(format!(
            "${}/M input, ${}/M output",
            pricing.input, pricing.output
        ))
    }
}
