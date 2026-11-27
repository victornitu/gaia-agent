//! Connecting the runtime model: canonical identity and metadata on one
//! side, transport on the other.
//!
//! * **Identity and metadata** come from `AGENT_MODEL` (a Rig catalog
//!   reference) and the operator's `AGENT_MODEL_*` overrides, resolved into
//!   a [`ModelProfile`]: tool and image support, token limits and prices,
//!   each with its source.
//! * **Transport** is either Rig's catalog connection (catalog mode: the
//!   vendor's own protocol and endpoint, via [`Catalog::connect_with`]) or an
//!   operator-configured endpoint (endpoint mode: an explicit protocol, API
//!   root, remote model id and credential, via Rig's
//!   [`ProviderConfig::completion_model`]).
//!
//! Either way the rest of the application receives a `DynModel<Completion>`
//! and never learns which wire is underneath.

use std::sync::Arc;

use rig::DynModel;
use rig::catalog::{Catalog, ModelFacts, ModelSpec, Pricing};
use rig::completion::Usage;
use rig::operation::Completion;
use rig::providers::registry::{ConnectOptions, ProviderConfig};
use rig::providers::{anthropic, openai};
use serde::Serialize;
use thiserror::Error;

use crate::config::ModelConfig;
use crate::inference::{AuthScheme, EndpointConfig, PricingMode, Protocol};

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("model `{reference}` could not be connected: {reason}")]
    Connect { reference: String, reason: String },
    #[error("model `{reference}` cannot call tools ({origin}), which this agent requires")]
    NoToolSupport {
        reference: String,
        origin: MetadataSource,
    },
    #[error(
        "tool support of model `{reference}` is unknown (it is not in Rig's catalog), and this \
         agent requires tools: once you know the model calls tools through this endpoint, set \
         AGENT_MODEL_SUPPORTS_TOOLS=true and confirm it with `gaia-agent smoke --strict \
         --capability tool-calling`"
    )]
    ToolSupportUnknown { reference: String },
    #[error("model `{reference}`: {reason}")]
    Metadata { reference: String, reason: String },
}

/// Where one piece of model metadata came from, in precedence order. There
/// is no automated "verified" source between the operator and the catalog:
/// discovery listings (`/v1/models`) are advertisements, and a passing
/// smoke check is evidence for the operator, who then asserts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataSource {
    /// An `AGENT_MODEL_*` variable.
    Operator,
    /// Rig's built-in model catalog, for the canonical reference.
    Catalog,
    /// Nobody said.
    Unknown,
}

impl std::fmt::Display for MetadataSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Operator => "operator",
            Self::Catalog => "Rig catalog",
            Self::Unknown => "unknown",
        })
    }
}

/// Where the model prices used for estimates and admission come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PricingSource {
    /// The catalog's list price, for the vendor's own API (catalog mode).
    CatalogList,
    /// The catalog's list price, assumed by the operator to be what a
    /// custom endpoint charges (`AGENT_MODEL_PRICING=catalog`).
    CatalogAssumed,
    /// `AGENT_MODEL_*_USD_PER_MTOK`, possibly an explicit zero.
    Operator,
    /// No price: refused under `UNKNOWN_COST_POLICY=refuse` with caps.
    Unknown,
}

impl std::fmt::Display for PricingSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::CatalogList => "Rig catalog list price",
            Self::CatalogAssumed => "Rig catalog list price, assumed for this endpoint",
            Self::Operator => "operator-configured",
            Self::Unknown => "unknown",
        })
    }
}

/// A value and where it came from.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Fact<T> {
    pub value: Option<T>,
    pub source: MetadataSource,
}

impl<T: Copy> Fact<T> {
    fn resolve(operator: Option<T>, catalog: Option<T>) -> Self {
        match (operator, catalog) {
            (Some(value), _) => Self {
                value: Some(value),
                source: MetadataSource::Operator,
            },
            (None, Some(value)) => Self {
                value: Some(value),
                source: MetadataSource::Catalog,
            },
            (None, None) => Self {
                value: None,
                source: MetadataSource::Unknown,
            },
        }
    }
}

/// The effective metadata of the configured model: operator overrides,
/// then the catalog entry of the canonical reference, then unknown.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelProfile {
    pub tools: Fact<bool>,
    pub images: Fact<bool>,
    /// Maximum input tokens per request. Not derived from the context
    /// window: providers define the two differently.
    pub max_input_tokens: Fact<u64>,
    pub max_output_tokens: Fact<u64>,
    /// Combined input + output capacity per request.
    pub context_window: Fact<u64>,
    #[serde(skip)]
    pub pricing: Option<Pricing>,
    pub pricing_source: PricingSource,
}

impl ModelProfile {
    /// Nothing known (scripted test models).
    pub fn unknown() -> Self {
        Self {
            tools: Fact::resolve(None, None),
            images: Fact::resolve(None, None),
            max_input_tokens: Fact::resolve(None, None),
            max_output_tokens: Fact::resolve(None, None),
            context_window: Fact::resolve(None, None),
            pricing: None,
            pricing_source: PricingSource::Unknown,
        }
    }

    /// Resolve the profile of `config`'s model from `spec` (its catalog
    /// entry, if any) and the operator's overrides.
    pub fn resolve(config: &ModelConfig, spec: Option<&ModelSpec>) -> Result<Self, ModelError> {
        let metadata = &config.metadata;
        let custom = config.endpoint.is_some();
        let (pricing, pricing_source) = match (metadata.pricing, metadata.pricing_mode) {
            (Some(operator), _) => (Some(operator.to_rig()), PricingSource::Operator),
            (None, PricingMode::Catalog) => match spec.and_then(|spec| spec.pricing) {
                Some(pricing) if custom => (Some(pricing), PricingSource::CatalogAssumed),
                Some(pricing) => (Some(pricing), PricingSource::CatalogList),
                None => {
                    return Err(ModelError::Metadata {
                        reference: config.reference.clone(),
                        reason: "AGENT_MODEL_PRICING=catalog, but Rig's catalog has no price \
                                     for it; set AGENT_MODEL_INPUT_USD_PER_MTOK and \
                                     AGENT_MODEL_OUTPUT_USD_PER_MTOK"
                            .to_owned(),
                    });
                }
            },
            // A custom endpoint's charges are not the catalog's business.
            (None, PricingMode::Auto) if custom => (None, PricingSource::Unknown),
            (None, PricingMode::Auto) => match spec.and_then(|spec| spec.pricing) {
                Some(pricing) => (Some(pricing), PricingSource::CatalogList),
                None => (None, PricingSource::Unknown),
            },
        };
        Ok(Self {
            tools: Fact::resolve(metadata.supports_tools, spec.map(|spec| spec.tools)),
            images: Fact::resolve(metadata.supports_images, spec.map(|spec| spec.input.image)),
            max_input_tokens: Fact::resolve(
                metadata.max_input_tokens,
                spec.and_then(|spec| spec.max_input_tokens).map(u64::from),
            ),
            max_output_tokens: Fact::resolve(
                metadata.max_output_tokens,
                spec.and_then(|spec| spec.max_output_tokens).map(u64::from),
            ),
            context_window: Fact::resolve(
                metadata.context_window,
                spec.and_then(|spec| spec.context_window).map(u64::from),
            ),
            pricing,
            pricing_source,
        })
    }

    /// Refuse a profile this agent cannot run with: no (or unknown) tool
    /// support, or a per-request output limit above the model's capacity.
    pub fn validate(&self, config: &ModelConfig) -> Result<(), ModelError> {
        match self.tools.value {
            Some(true) => {}
            Some(false) => {
                return Err(ModelError::NoToolSupport {
                    reference: config.reference.clone(),
                    origin: self.tools.source,
                });
            }
            None => {
                return Err(ModelError::ToolSupportUnknown {
                    reference: config.reference.clone(),
                });
            }
        }
        if let Some(capacity) = self.max_output_tokens.value
            && config.max_output_tokens > capacity
        {
            return Err(ModelError::Metadata {
                reference: config.reference.clone(),
                reason: format!(
                    "AGENT_MAX_OUTPUT_TOKENS={} exceeds the model's output capacity of {capacity} \
                     tokens ({})",
                    config.max_output_tokens, self.max_output_tokens.source
                ),
            });
        }
        Ok(())
    }

    /// The non-secret description recorded in experiment identities.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

/// How the model is reached, without secrets.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Connection {
    /// `catalog` or a [`Protocol`] name.
    pub protocol: String,
    /// The normalized API root in endpoint mode; `None` for the catalog
    /// provider's default endpoint.
    pub endpoint: Option<String>,
    /// The model id sent on the wire.
    pub remote_model_id: String,
}

impl Connection {
    fn catalog(config: &ModelConfig) -> Self {
        Self {
            protocol: "catalog".to_owned(),
            endpoint: None,
            remote_model_id: config.catalog_model_id().to_owned(),
        }
    }

    fn endpoint(endpoint: &EndpointConfig) -> Self {
        Self {
            protocol: endpoint.protocol.to_string(),
            endpoint: Some(endpoint.root.to_string()),
            remote_model_id: endpoint.remote_model_id.clone(),
        }
    }

    pub fn is_custom(&self) -> bool {
        self.endpoint.is_some()
    }
}

/// A connected completion model plus what is known about it.
#[derive(Clone)]
pub struct ModelHandle {
    pub model: DynModel<Completion>,
    /// The canonical reference (`AGENT_MODEL`).
    pub reference: String,
    /// The catalog entry of the canonical reference, if listed.
    pub spec: Option<Arc<ModelSpec>>,
    pub profile: ModelProfile,
    pub connection: Connection,
}

impl ModelHandle {
    /// Connect as `config` says: through the catalog, or to the configured
    /// endpoint. Never falls back from one to the other.
    pub fn connect(config: &ModelConfig) -> Result<Self, ModelError> {
        Self::connect_with(config, None)
    }

    /// Catalog mode against a mock provider at `base_url` (tests): the real
    /// wire format, catalog prices and usage, without a real provider.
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
        let profile = ModelProfile::resolve(config, spec.as_deref())?;
        profile.validate(config)?;
        let (model, connection) = match &config.endpoint {
            Some(endpoint) => (
                connect_endpoint(endpoint, spec.as_ref())?,
                Connection::endpoint(endpoint),
            ),
            None => (
                connect_catalog(config, catalog, base_url)?,
                Connection::catalog(config),
            ),
        };
        Ok(Self {
            model,
            reference: config.reference.clone(),
            spec,
            profile,
            connection,
        })
    }

    /// A handle around an arbitrary model (tests use Rig's mock model).
    /// Nothing is known about it: no prices, no image input.
    pub fn custom(model: impl Into<DynModel<Completion>>, reference: impl Into<String>) -> Self {
        let reference = reference.into();
        Self {
            model: model.into(),
            connection: Connection {
                protocol: "custom".to_owned(),
                endpoint: None,
                remote_model_id: reference.clone(),
            },
            reference,
            spec: None,
            profile: ModelProfile::unknown(),
        }
    }

    /// The same handle with `spec`'s catalog facts (tests).
    pub fn with_spec(mut self, spec: Arc<ModelSpec>) -> Self {
        let config = ModelConfig::new(self.reference.clone());
        if let Ok(profile) = ModelProfile::resolve(&config, Some(&spec)) {
            self.profile = profile;
        }
        self.spec = Some(spec);
        self
    }

    /// What every request to this model may contain, for the governor.
    pub fn request_limits(&self) -> crate::agent::governor::RequestLimits {
        crate::agent::governor::RequestLimits {
            images: self.accepts_images(),
            max_input_tokens: self.profile.max_input_tokens.value,
            context_window: self.profile.context_window.value,
        }
    }

    /// Whether images are sent to the model. Unknown means no: an image
    /// is never sent on a guess, and the task prompt says it was withheld.
    pub fn accepts_images(&self) -> bool {
        self.profile.images.value == Some(true)
    }

    /// Estimated cost in USD at the effective prices, if known.
    pub fn estimate_cost(&self, usage: &Usage) -> Option<f64> {
        self.pricing()?.cost(usage).map(|cost| cost.total)
    }

    /// The effective prices (see [`ModelProfile::pricing_source`]).
    pub fn pricing(&self) -> Option<&Pricing> {
        self.profile.pricing.as_ref()
    }

    pub fn describe_pricing(&self) -> Option<String> {
        let pricing = self.pricing()?;
        let cache = |price: Option<f64>| price.map_or("unknown".to_owned(), |p| format!("${p}/M"));
        Some(format!(
            "${}/M input, ${}/M output, cache read {}, cache write {} ({})",
            pricing.input,
            pricing.output,
            cache(pricing.cache_read),
            cache(pricing.cache_write),
            self.profile.pricing_source
        ))
    }
}

/// Catalog mode: Rig picks the vendor's protocol and endpoint from the
/// catalog row; the key is the vendor's, passed explicitly.
fn connect_catalog(
    config: &ModelConfig,
    catalog: &Catalog,
    base_url: Option<&str>,
) -> Result<DynModel<Completion>, ModelError> {
    let api_key = config.api_key.as_ref().ok_or_else(|| ModelError::Connect {
        reference: config.reference.clone(),
        reason: format!("no API key: set {}", config.credential_source()),
    })?;
    let mut options = ConnectOptions::new()
        .api_key(api_key.expose().to_owned())
        .http(inference_client(&config.reference)?);
    if let Some(base_url) = base_url {
        options = options.base_url(base_url);
    }
    catalog
        .connect_with(config.reference.as_str(), options)
        .map_err(|error| ModelError::Connect {
            reference: config.reference.clone(),
            reason: error.to_string(),
        })
}

/// Endpoint mode: Rig's own OpenAI or Anthropic client, configured with the
/// operator's protocol, API root and credential, addressing the remote model
/// id verbatim.
///
/// The canonical spec is handed to the wire as its facts. Rig consults
/// bound facts only for the wire's own vendor and the id it addresses, so
/// Claude's facts never shape an OpenAI-protocol request, and they shape an
/// Anthropic-protocol request only when the remote id is the catalog id.
/// The application prices usage itself, from [`ModelProfile`].
///
/// Requests go through [`inference_client`], which follows no redirect.
fn connect_endpoint(
    endpoint: &EndpointConfig,
    spec: Option<&Arc<ModelSpec>>,
) -> Result<DynModel<Completion>, ModelError> {
    let key = endpoint
        .api_key
        .as_ref()
        .map(|key| key.expose().to_owned())
        .unwrap_or_default();
    let config = match endpoint.protocol {
        Protocol::OpenAiChat | Protocol::OpenAiResponses => {
            let route = match endpoint.protocol {
                Protocol::OpenAiResponses => openai::Route::Responses,
                _ => openai::Route::Chat,
            };
            let mut config = openai::OpenAIConfig::new(key)
                .with_base_url(endpoint.root.openai_base_url())
                .with_route(route);
            config.auth = match endpoint.auth {
                // An empty key sends no header at all.
                AuthScheme::None => openai::wire::Auth::OptionalBearer,
                AuthScheme::Bearer | AuthScheme::XApiKey => openai::wire::Auth::Bearer,
            };
            ProviderConfig::OpenAi(config)
        }
        Protocol::AnthropicMessages => {
            // Rig's documented defaults for Messages-format gateways, sending
            // the credential as configured. Tool input streaming is off: this
            // agent does not stream, and `eager_input_streaming` is a field a
            // strict translator may reject.
            let mut dialect = anthropic::wire::ANTHROPIC;
            dialect.quirks = anthropic::wire::Quirks::gateway();
            dialect.quirks.tool_input_streaming = anthropic::wire::ToolInputStreaming::Off;
            dialect.quirks.auth = match endpoint.auth {
                AuthScheme::XApiKey => anthropic::wire::Auth::ApiKey,
                AuthScheme::Bearer | AuthScheme::None => anthropic::wire::Auth::OptionalBearer,
            };
            ProviderConfig::Anthropic(
                anthropic::wire::AnthropicConfig::with_key(&dialect, key)
                    .with_base_url(endpoint.root.anthropic_base_url()),
            )
        }
    };
    let http = rig::http_client::DynHttpClient::new(inference_client(&endpoint.remote_model_id)?);
    let facts = spec.map_or_else(ModelFacts::default, |spec| ModelFacts::new(spec.clone()));
    Ok(config.completion_model(&endpoint.remote_model_id, http, facts))
}

/// The HTTP client every inference request goes through: Rig's own reqwest
/// adapter around a client that **follows no redirect**.
///
/// The configured endpoint is the only destination a request may reach. A
/// 307 or 308 redirect re-sends the method *and body* (system prompt,
/// conversation, tool results, images) to wherever `Location` points. Rig's
/// shared client strips credential headers on a cross-origin hop, but still
/// re-sends the body, so header stripping protects the key and not the data
/// (review finding GW-P1-01). Here a 3xx reply is simply a failed request:
/// rig-reqwest keeps a caller's client's redirect policy, reports the
/// non-success status, and does not classify 3xx as retryable, so nothing
/// is re-sent anywhere. Point `AGENT_BASE_URL` at the final API root.
fn inference_client(reference: &str) -> Result<rig::http_client::ReqwestClient, ModelError> {
    use rig::rig_reqwest::reqwest;
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()
        .map(rig::http_client::ReqwestClient::from)
        .map_err(|error| ModelError::Connect {
            reference: reference.to_owned(),
            reason: format!("could not build the HTTP client: {error}"),
        })
}
