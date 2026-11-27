//! Application configuration, read once from the environment.
//!
//! Everything here is deterministic: configuration is parsed and validated
//! before any model is contacted, and an invalid value fails fast with the
//! name of the variable at fault. Secrets are wrapped in [`Secret`] so that
//! `Debug` output and logs never contain them.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use thiserror::Error;

/// The scoring API used by the course.
pub const DEFAULT_GAIA_API_URL: &str = "https://agents-course-unit4-scoring.hf.space";
/// The default runtime model, as a Rig catalog `vendor/model` reference.
pub const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5-5";

/// A credential. `Debug` and `Display` print a fixed placeholder.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The raw value. Call sites are deliberately easy to grep for.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("environment variable {name} has an invalid value: {reason}")]
    Invalid { name: &'static str, reason: String },
    #[error("environment variable {name} is required: {reason}")]
    Missing { name: &'static str, reason: String },
}

/// Where configuration values come from. Production reads the process
/// environment; tests pass a map.
pub trait Env {
    fn get(&self, name: &str) -> Option<String>;
}

pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    }
}

impl Env for std::collections::HashMap<String, String> {
    fn get(&self, name: &str) -> Option<String> {
        self.get(name)
            .cloned()
            .filter(|value| !value.trim().is_empty())
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub model: ModelConfig,
    pub limits: Limits,
    pub search: Option<SearchConfig>,
    pub transcription: Option<TranscriptionConfig>,
    pub video: Option<VideoConfig>,
    pub gaia: GaiaConfig,
    pub data_dir: PathBuf,
    pub python_wasm: Option<PathBuf>,
    pub web: WebConfig,
}

#[derive(Clone, Debug)]
pub struct ModelConfig {
    /// The canonical model identity: a Rig catalog reference, for example
    /// `anthropic/claude-sonnet-5-5`. Supplies metadata; in catalog mode it
    /// also selects the provider.
    pub reference: String,
    /// Per-request output limit (`AGENT_MAX_OUTPUT_TOKENS`), not the model's
    /// advertised capacity (`AGENT_MODEL_MAX_OUTPUT_TOKENS`).
    pub max_output_tokens: u64,
    pub temperature: Option<f64>,
    /// Reasoning effort (`low`, `medium`, `high`, ...); provider default if unset.
    pub reasoning_effort: Option<rig::completion::Effort>,
    /// Ask the provider to cache the repeated conversation prefix.
    pub prompt_cache: bool,
    /// Catalog mode only: the vendor key, read from the vendor's variable
    /// (for example `ANTHROPIC_API_KEY`). Passed to Rig explicitly, so the
    /// model only ever uses a key that went through this configuration.
    /// Always `None` in endpoint mode, whose key is the endpoint's own.
    pub api_key: Option<Secret>,
    /// The variable `api_key` was read from.
    pub api_key_env: Option<&'static str>,
    /// Endpoint mode (`AGENT_PROTOCOL` set): protocol, API root, remote
    /// model id and the endpoint's own credential. `None` in catalog mode.
    pub endpoint: Option<crate::inference::EndpointConfig>,
    /// Operator-supplied model metadata, overriding the catalog.
    pub metadata: crate::inference::ModelMetadataConfig,
}

impl ModelConfig {
    /// A catalog-mode configuration with default generation settings.
    pub fn new(reference: impl Into<String>) -> Self {
        Self {
            reference: reference.into(),
            max_output_tokens: 8_192,
            temperature: None,
            reasoning_effort: None,
            prompt_cache: true,
            api_key: None,
            api_key_env: None,
            endpoint: None,
            metadata: Default::default(),
        }
    }

    pub fn vendor(&self) -> &str {
        self.reference.split('/').next().unwrap_or_default()
    }

    /// The model part of the canonical reference.
    pub fn catalog_model_id(&self) -> &str {
        self.reference
            .split_once('/')
            .map(|(_, model)| model)
            .unwrap_or_default()
    }

    /// Whether a model credential is configured (or explicitly not needed).
    pub fn has_credential(&self) -> bool {
        match &self.endpoint {
            Some(endpoint) => {
                endpoint.api_key.is_some() || endpoint.auth == crate::inference::AuthScheme::None
            }
            None => self.api_key.is_some(),
        }
    }

    /// Where the model credential comes from, for diagnostics. Never the
    /// value.
    pub fn credential_source(&self) -> String {
        match &self.endpoint {
            Some(endpoint) if endpoint.auth == crate::inference::AuthScheme::None => {
                "none (AGENT_AUTH=none: no credential is sent)".to_owned()
            }
            Some(endpoint) => format!(
                "AGENT_API_KEY ({}), sent as {}",
                if endpoint.api_key.is_some() {
                    "set"
                } else {
                    "not set"
                },
                endpoint.auth
            ),
            None => {
                let names = model_key_envs(self.vendor());
                match (self.api_key_env, names.is_empty()) {
                    (Some(name), _) => format!("{name} (set)"),
                    (None, false) => format!("{} (not set)", names.join(" or ")),
                    (None, true) => format!("unknown vendor `{}`", self.vendor()),
                }
            }
        }
    }
}

/// Execution budgets. Every limit is enforced by Rust code, never by asking
/// the model to restrain itself.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Rig `max_turns`: model round trips per task.
    pub max_turns: usize,
    /// Tool calls per task. Calls beyond this are skipped with feedback.
    pub max_tool_calls: u32,
    /// Identical (name, arguments) tool calls allowed per task.
    pub max_identical_tool_calls: u32,
    /// Total tokens (input + output) per task before the run is stopped.
    pub max_tokens_per_task: u64,
    /// Wall-clock limit per task.
    pub task_timeout: Duration,
    /// Per-request timeout for outbound HTTP.
    pub http_timeout: Duration,
    /// Largest response body or attachment read into memory.
    pub max_download_bytes: u64,
    /// Characters of a single tool result shown to the model.
    pub max_tool_output_chars: usize,
    /// Estimated USD per evaluation run. A task starts only if the run's
    /// known spend, plus the reservations of running tasks, plus this task's
    /// own ceiling stays within it (see `agent::budget`).
    pub max_cost_usd_per_run: Option<f64>,
    /// Estimated USD per task (all attempts and the forced answer). The
    /// governor refuses a model call whose projected cost would exceed it.
    pub max_cost_usd_per_task: Option<f64>,
    /// Model requests per task, across retries and the forced answer.
    pub max_model_calls: u32,
    /// Secondary-service calls per task.
    pub max_search_calls: u32,
    pub max_transcriptions: u32,
    pub max_video_calls: u32,
    /// What to do when a cost cap is set but a cost cannot be estimated.
    pub unknown_cost: UnknownCostPolicy,
    /// Operator-supplied per-call estimates for secondary services, in USD.
    /// Without one, a service's spend is counted but not priced.
    pub service_prices: ServicePrices,
    /// Tasks executed concurrently by the evaluation runner.
    pub concurrency: usize,
    /// Additional attempts for a task that failed with a transient error.
    pub task_retries: u32,
}

/// Policy for spend that cannot be estimated while a cost cap is active:
/// a model without catalog prices, a provider response without usage, or a
/// secondary service without a configured per-call price.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnknownCostPolicy {
    /// Do not start (or continue) work whose cost cannot be accounted for.
    Refuse,
    /// Proceed, count the unpriced calls, and mark the estimate incomplete.
    Allow,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct ServicePrices {
    pub search: Option<f64>,
    pub transcription: Option<f64>,
    pub video: Option<f64>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_turns: 24,
            max_tool_calls: 30,
            max_identical_tool_calls: 2,
            max_tokens_per_task: 600_000,
            task_timeout: Duration::from_secs(600),
            http_timeout: Duration::from_secs(30),
            max_download_bytes: 25 * 1024 * 1024,
            max_tool_output_chars: 12_000,
            max_cost_usd_per_run: Some(10.0),
            max_cost_usd_per_task: Some(1.0),
            max_model_calls: 32,
            max_search_calls: 15,
            max_transcriptions: 3,
            max_video_calls: 4,
            unknown_cost: UnknownCostPolicy::Refuse,
            service_prices: ServicePrices::default(),
            concurrency: 2,
            task_retries: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchProvider {
    Tavily,
    Brave,
}

impl FromStr for SearchProvider {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "tavily" => Ok(Self::Tavily),
            "brave" => Ok(Self::Brave),
            other => Err(format!(
                "unknown search provider `{other}` (expected tavily or brave)"
            )),
        }
    }
}

impl fmt::Display for SearchProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tavily => "tavily",
            Self::Brave => "brave",
        })
    }
}

#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub provider: SearchProvider,
    pub api_key: Secret,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptionProvider {
    OpenAi,
    Groq,
}

#[derive(Clone, Debug)]
pub struct TranscriptionConfig {
    pub provider: TranscriptionProvider,
    pub model: String,
    pub api_key: Secret,
}

/// Video understanding is delegated to Gemini, whose API accepts public
/// YouTube URLs as video input.
#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub model: String,
    pub api_key: Secret,
}

#[derive(Clone, Debug)]
pub struct GaiaConfig {
    pub api_url: String,
    /// Hugging Face username used for submissions.
    pub username: Option<String>,
    /// Public link to this code, required by the submission API.
    pub agent_code_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthMode {
    /// Hugging Face OAuth (OpenID Connect). The default on a Space.
    HuggingFace,
    /// Every request is treated as the configured local user. Refused on a
    /// Space and on non-loopback addresses.
    LocalDev { user: String },
    /// No sign-in: read-only pages work, every privileged action is refused.
    Disabled,
}

#[derive(Clone, Debug)]
pub struct WebConfig {
    pub bind: SocketAddr,
    pub auth: AuthMode,
    /// Hugging Face usernames allowed to start runs and submit.
    pub admins: Vec<String>,
    /// Public base URL of the deployed app (for the OAuth redirect URI).
    pub public_url: Option<String>,
    pub oauth: Option<OAuthConfig>,
    /// Set when running inside a Hugging Face Space.
    pub space_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct OAuthConfig {
    pub client_id: String,
    pub client_secret: Option<Secret>,
    pub scopes: Vec<String>,
    pub provider_url: String,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from(&ProcessEnv)
    }

    pub fn from(env: &dyn Env) -> Result<Self, ConfigError> {
        let defaults = Limits::default();
        let limits = Limits {
            max_turns: parse(env, "AGENT_MAX_TURNS", defaults.max_turns, 1..=100)?,
            max_tool_calls: parse(
                env,
                "AGENT_MAX_TOOL_CALLS",
                defaults.max_tool_calls,
                0..=200,
            )?,
            max_identical_tool_calls: parse(
                env,
                "AGENT_MAX_IDENTICAL_TOOL_CALLS",
                defaults.max_identical_tool_calls,
                1..=10,
            )?,
            max_tokens_per_task: parse(
                env,
                "AGENT_MAX_TOKENS_PER_TASK",
                defaults.max_tokens_per_task,
                1_000..=10_000_000,
            )?,
            task_timeout: Duration::from_secs(parse(
                env,
                "AGENT_TASK_TIMEOUT_SECS",
                defaults.task_timeout.as_secs(),
                10..=7_200,
            )?),
            http_timeout: Duration::from_secs(parse(
                env,
                "HTTP_TIMEOUT_SECS",
                defaults.http_timeout.as_secs(),
                1..=600,
            )?),
            max_download_bytes: parse(
                env,
                "MAX_DOWNLOAD_BYTES",
                defaults.max_download_bytes,
                1_024..=500 * 1024 * 1024,
            )?,
            max_tool_output_chars: parse(
                env,
                "MAX_TOOL_OUTPUT_CHARS",
                defaults.max_tool_output_chars,
                500..=200_000,
            )?,
            max_cost_usd_per_run: optional_cost(
                env,
                "MAX_COST_USD_PER_RUN",
                defaults.max_cost_usd_per_run,
            )?,
            max_cost_usd_per_task: optional_cost(
                env,
                "MAX_COST_USD_PER_TASK",
                defaults.max_cost_usd_per_task,
            )?,
            max_model_calls: parse(
                env,
                "AGENT_MAX_MODEL_CALLS",
                defaults.max_model_calls,
                1..=500,
            )?,
            max_search_calls: parse(
                env,
                "AGENT_MAX_SEARCH_CALLS",
                defaults.max_search_calls,
                0..=200,
            )?,
            max_transcriptions: parse(
                env,
                "AGENT_MAX_TRANSCRIPTIONS",
                defaults.max_transcriptions,
                0..=50,
            )?,
            max_video_calls: parse(
                env,
                "AGENT_MAX_VIDEO_CALLS",
                defaults.max_video_calls,
                0..=50,
            )?,
            unknown_cost: match env.get("UNKNOWN_COST_POLICY").as_deref() {
                None | Some("refuse") => UnknownCostPolicy::Refuse,
                Some("allow") => UnknownCostPolicy::Allow,
                Some(other) => {
                    return Err(invalid_owned(
                        "UNKNOWN_COST_POLICY",
                        format!("unknown policy `{other}` (expected refuse or allow)"),
                    ));
                }
            },
            service_prices: ServicePrices {
                search: optional_cost(env, "SEARCH_COST_USD_PER_CALL", None)?,
                transcription: optional_cost(env, "TRANSCRIPTION_COST_USD_PER_CALL", None)?,
                video: optional_cost(env, "VIDEO_COST_USD_PER_CALL", None)?,
            },
            concurrency: parse(env, "EVAL_CONCURRENCY", defaults.concurrency, 1..=16)?,
            task_retries: parse(env, "EVAL_TASK_RETRIES", defaults.task_retries, 0..=5)?,
        };

        let reference = env
            .get("AGENT_MODEL")
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let Some((vendor, catalog_model_id)) = reference
            .split_once('/')
            .filter(|(vendor, model)| !vendor.is_empty() && !model.is_empty())
        else {
            return Err(invalid(
                "AGENT_MODEL",
                "expected a `vendor/model` reference",
            ));
        };
        let endpoint = crate::inference::endpoint_from_env(env, catalog_model_id)?;
        // Catalog mode reads the vendor's own key variable (the first set of
        // those Rig names for it). Endpoint mode never reads vendor keys.
        let (api_key, api_key_env) = match &endpoint {
            Some(_) => (None, None),
            None => model_key_envs(vendor)
                .into_iter()
                .find_map(|name| {
                    env.get(name)
                        .map(|key| (Some(Secret::new(key)), Some(name)))
                })
                .unwrap_or((None, None)),
        };
        let prompt_cache = match crate::inference::parse_bool(env, "AGENT_PROMPT_CACHE")? {
            Some(cache) => cache,
            // Caching parameters are optional protocol features a gateway
            // may reject: off unless asked for on a custom endpoint.
            None => endpoint.is_none(),
        };
        let model = ModelConfig {
            max_output_tokens: parse(env, "AGENT_MAX_OUTPUT_TOKENS", 8_192, 256..=128_000)?,
            temperature: env
                .get("AGENT_TEMPERATURE")
                .map(|value| parse_value::<f64>("AGENT_TEMPERATURE", &value))
                .transpose()?,
            reasoning_effort: env
                .get("AGENT_REASONING_EFFORT")
                .map(|value| parse_effort(&value))
                .transpose()?,
            api_key,
            api_key_env,
            prompt_cache,
            endpoint,
            metadata: crate::inference::metadata_from_env(env)?,
            reference,
        };

        let search = match env.get("SEARCH_PROVIDER") {
            Some(name) => {
                let provider: SearchProvider = name
                    .parse()
                    .map_err(|reason| invalid_owned("SEARCH_PROVIDER", reason))?;
                let key_name = match provider {
                    SearchProvider::Tavily => "TAVILY_API_KEY",
                    SearchProvider::Brave => "BRAVE_SEARCH_API_KEY",
                };
                let api_key = env.get(key_name).ok_or(ConfigError::Missing {
                    name: key_name,
                    reason: format!("SEARCH_PROVIDER is {provider}"),
                })?;
                Some(SearchConfig {
                    provider,
                    api_key: Secret::new(api_key),
                })
            }
            // Pick whichever key is present so a `.env` with a key just works.
            None => env
                .get("TAVILY_API_KEY")
                .map(|key| SearchConfig {
                    provider: SearchProvider::Tavily,
                    api_key: Secret::new(key),
                })
                .or_else(|| {
                    env.get("BRAVE_SEARCH_API_KEY").map(|key| SearchConfig {
                        provider: SearchProvider::Brave,
                        api_key: Secret::new(key),
                    })
                }),
        };

        let transcription = match env.get("TRANSCRIPTION_PROVIDER").as_deref() {
            Some("none") => None,
            Some("groq") => Some(transcription(env, TranscriptionProvider::Groq)?),
            Some("openai") => Some(transcription(env, TranscriptionProvider::OpenAi)?),
            Some(other) => {
                return Err(invalid_owned(
                    "TRANSCRIPTION_PROVIDER",
                    format!("unknown provider `{other}` (expected openai, groq or none)"),
                ));
            }
            None if env.get("OPENAI_API_KEY").is_some() => {
                Some(transcription(env, TranscriptionProvider::OpenAi)?)
            }
            None if env.get("GROQ_API_KEY").is_some() => {
                Some(transcription(env, TranscriptionProvider::Groq)?)
            }
            None => None,
        };

        let video = env.get("GEMINI_API_KEY").map(|key| VideoConfig {
            model: env
                .get("VIDEO_MODEL")
                .unwrap_or_else(|| "gemini-3.8-flash".to_owned()),
            api_key: Secret::new(key),
        });

        let space_id = env.get("SPACE_ID");
        let gaia = GaiaConfig {
            api_url: env
                .get("GAIA_API_URL")
                .unwrap_or_else(|| DEFAULT_GAIA_API_URL.to_owned())
                .trim_end_matches('/')
                .to_owned(),
            username: env
                .get("HF_USERNAME")
                .or_else(|| env.get("SPACE_AUTHOR_NAME")),
            agent_code_url: env.get("AGENT_CODE_URL").or_else(|| {
                space_id
                    .as_ref()
                    .map(|id| format!("https://huggingface.co/spaces/{id}/tree/main"))
            }),
        };

        let web = web_config(env, space_id)?;

        Ok(Self {
            model,
            limits,
            search,
            transcription,
            video,
            gaia,
            data_dir: env
                .get("DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("data")),
            // PYTHON_SANDBOX=off disables run_python even when the runtime is present.
            python_wasm: match env.get("PYTHON_SANDBOX").as_deref() {
                Some("off" | "disabled" | "false") => None,
                _ => env
                    .get("PYTHON_WASM_PATH")
                    .map(PathBuf::from)
                    .or_else(|| Some(PathBuf::from("vendor/python-3.12.0.wasm")))
                    .filter(|path| path.exists()),
            },
            web,
        })
    }
}

/// The environment variables a catalog vendor's key is read from, in
/// order, as Rig's provider registry names them (`ANTHROPIC_API_KEY`,
/// `OPENAI_API_KEY`, ...). Empty for a vendor the registry cannot connect.
pub fn model_key_envs(vendor: &str) -> Vec<&'static str> {
    rig::providers::registry::ProviderId::catalog(vendor)
        .map(|provider| provider.api_key_envs())
        .unwrap_or_default()
}

fn parse_effort(value: &str) -> Result<rig::completion::Effort, ConfigError> {
    use rig::completion::Effort;
    Ok(match value.to_ascii_lowercase().as_str() {
        "minimal" => Effort::Minimal,
        "low" => Effort::Low,
        "medium" => Effort::Medium,
        "high" => Effort::High,
        "xhigh" => Effort::XHigh,
        "max" => Effort::Max,
        other => {
            return Err(invalid_owned(
                "AGENT_REASONING_EFFORT",
                format!("unknown effort `{other}` (minimal, low, medium, high, xhigh, max)"),
            ));
        }
    })
}

fn transcription(
    env: &dyn Env,
    provider: TranscriptionProvider,
) -> Result<TranscriptionConfig, ConfigError> {
    let (key_name, default_model) = match provider {
        TranscriptionProvider::OpenAi => ("OPENAI_API_KEY", "whisper-1"),
        TranscriptionProvider::Groq => ("GROQ_API_KEY", "whisper-large-v3"),
    };
    let api_key = env.get(key_name).ok_or(ConfigError::Missing {
        name: key_name,
        reason: "needed for audio transcription".to_owned(),
    })?;
    Ok(TranscriptionConfig {
        provider,
        model: env
            .get("TRANSCRIPTION_MODEL")
            .unwrap_or_else(|| default_model.to_owned()),
        api_key: Secret::new(api_key),
    })
}

fn web_config(env: &dyn Env, space_id: Option<String>) -> Result<WebConfig, ConfigError> {
    let bind: SocketAddr = parse_value(
        "BIND_ADDR",
        &env.get("BIND_ADDR")
            .unwrap_or_else(|| "127.0.0.1:7860".to_owned()),
    )?;
    let oauth = env
        .get("OAUTH_CLIENT_ID")
        .map(|client_id| -> Result<_, ConfigError> {
            Ok(OAuthConfig {
                client_id,
                // Hugging Face marks the secret as deprecated in favour of
                // PKCE; it is used when present, PKCE is always used.
                client_secret: env.get("OAUTH_CLIENT_SECRET").map(Secret::new),
                // Only identity is needed: never request write or inference scopes.
                scopes: vec!["openid".to_owned(), "profile".to_owned()],
                provider_url: env
                    .get("OPENID_PROVIDER_URL")
                    .unwrap_or_else(|| "https://huggingface.co".to_owned()),
            })
        });
    let oauth = oauth.transpose()?;

    let auth = match env.get("AUTH_MODE").as_deref() {
        Some("local-dev") => {
            if space_id.is_some() {
                return Err(invalid(
                    "AUTH_MODE",
                    "local-dev is refused inside a Hugging Face Space",
                ));
            }
            if !bind.ip().is_loopback() {
                return Err(invalid(
                    "AUTH_MODE",
                    "local-dev requires a loopback BIND_ADDR",
                ));
            }
            AuthMode::LocalDev {
                user: env
                    .get("LOCAL_DEV_USER")
                    .unwrap_or_else(|| "local-dev".to_owned()),
            }
        }
        Some("disabled") => AuthMode::Disabled,
        Some("huggingface") | None if oauth.is_some() => AuthMode::HuggingFace,
        Some("huggingface") => {
            return Err(ConfigError::Missing {
                name: "OAUTH_CLIENT_ID",
                reason: "AUTH_MODE is huggingface; set `hf_oauth: true` in the Space metadata"
                    .to_owned(),
            });
        }
        None => AuthMode::Disabled,
        Some(other) => {
            return Err(invalid_owned(
                "AUTH_MODE",
                format!("unknown mode `{other}` (expected huggingface, local-dev or disabled)"),
            ));
        }
    };

    // The Space owner is the default administrator.
    let admins = env
        .get("ADMIN_USERS")
        .or_else(|| env.get("SPACE_AUTHOR_NAME"))
        .or_else(|| env.get("HF_USERNAME"))
        .map(|list| {
            list.split(',')
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default();

    Ok(WebConfig {
        bind,
        auth,
        admins,
        public_url: env
            .get("PUBLIC_URL")
            .or_else(|| env.get("SPACE_HOST").map(|host| format!("https://{host}"))),
        oauth,
        space_id,
    })
}

fn parse<T>(
    env: &dyn Env,
    name: &'static str,
    default: T,
    range: std::ops::RangeInclusive<T>,
) -> Result<T, ConfigError>
where
    T: FromStr + PartialOrd + fmt::Display + Copy,
    T::Err: fmt::Display,
{
    let Some(raw) = env.get(name) else {
        return Ok(default);
    };
    let value = parse_value::<T>(name, &raw)?;
    if !range.contains(&value) {
        return Err(invalid_owned(
            name,
            format!("{value} is outside {}..={}", range.start(), range.end()),
        ));
    }
    Ok(value)
}

fn parse_value<T>(name: &'static str, raw: &str) -> Result<T, ConfigError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    raw.trim()
        .parse()
        .map_err(|error: T::Err| invalid_owned(name, error.to_string()))
}

/// A positive USD amount, `none` to disable, or the default when unset.
fn optional_cost(
    env: &dyn Env,
    name: &'static str,
    default: Option<f64>,
) -> Result<Option<f64>, ConfigError> {
    match env.get(name) {
        None => Ok(default),
        Some(value) if value.eq_ignore_ascii_case("none") => Ok(None),
        Some(value) => parse_value::<f64>(name, &value).and_then(|cost| {
            if cost.is_finite() && cost >= 0.0 {
                Ok(Some(cost))
            } else {
                Err(invalid(name, "must be a non-negative number or `none`"))
            }
        }),
    }
}

fn invalid(name: &'static str, reason: &str) -> ConfigError {
    invalid_owned(name, reason.to_owned())
}

fn invalid_owned(name: &'static str, reason: String) -> ConfigError {
    ConfigError::Invalid { name, reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn defaults_are_valid_and_safe() {
        let config = Config::from(&env(&[])).expect("defaults parse");
        assert_eq!(config.model.reference, DEFAULT_MODEL);
        assert_eq!(config.web.auth, AuthMode::Disabled);
        assert!(config.web.bind.ip().is_loopback());
        assert!(config.search.is_none());
        assert_eq!(config.gaia.api_url, DEFAULT_GAIA_API_URL);
    }

    #[test]
    fn secrets_never_appear_in_debug_output() {
        let config =
            Config::from(&env(&[("TAVILY_API_KEY", "tvly-super-secret")])).expect("parses");
        let debug = format!("{config:?}");
        assert!(!debug.contains("tvly-super-secret"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn out_of_range_limits_are_rejected() {
        let error =
            Config::from(&env(&[("AGENT_MAX_TURNS", "0")])).expect_err("0 turns is invalid");
        assert!(error.to_string().contains("AGENT_MAX_TURNS"));
        let error = Config::from(&env(&[("EVAL_CONCURRENCY", "abc")])).expect_err("not a number");
        assert!(error.to_string().contains("EVAL_CONCURRENCY"));
    }

    #[test]
    fn local_dev_auth_is_refused_on_a_space() {
        let error = Config::from(&env(&[
            ("AUTH_MODE", "local-dev"),
            ("SPACE_ID", "user/space"),
        ]))
        .expect_err("refused");
        assert!(
            error
                .to_string()
                .contains("refused inside a Hugging Face Space")
        );
    }

    #[test]
    fn local_dev_auth_requires_loopback() {
        let error = Config::from(&env(&[
            ("AUTH_MODE", "local-dev"),
            ("BIND_ADDR", "0.0.0.0:7860"),
        ]))
        .expect_err("refused");
        assert!(error.to_string().contains("loopback"));
        let config = Config::from(&env(&[("AUTH_MODE", "local-dev")])).expect("loopback is fine");
        assert!(matches!(config.web.auth, AuthMode::LocalDev { .. }));
    }

    #[test]
    fn space_metadata_drives_identity_defaults() {
        let config = Config::from(&env(&[
            ("SPACE_ID", "victornitu/Final_Assignment_Template"),
            ("SPACE_AUTHOR_NAME", "victornitu"),
            (
                "SPACE_HOST",
                "victornitu-final-assignment-template.hf.space",
            ),
            ("OAUTH_CLIENT_ID", "id"),
            ("OAUTH_CLIENT_SECRET", "secret"),
            ("BIND_ADDR", "0.0.0.0:7860"),
        ]))
        .expect("parses");
        assert_eq!(config.web.auth, AuthMode::HuggingFace);
        assert_eq!(config.web.admins, vec!["victornitu".to_owned()]);
        assert_eq!(config.gaia.username.as_deref(), Some("victornitu"));
        assert_eq!(
            config.gaia.agent_code_url.as_deref(),
            Some("https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main")
        );
        assert_eq!(
            config.web.public_url.as_deref(),
            Some("https://victornitu-final-assignment-template.hf.space")
        );
    }

    #[test]
    fn explicit_search_provider_requires_its_key() {
        let error = Config::from(&env(&[("SEARCH_PROVIDER", "brave")])).expect_err("no key");
        assert!(error.to_string().contains("BRAVE_SEARCH_API_KEY"));
    }

    #[test]
    fn model_reference_must_name_a_vendor() {
        assert!(Config::from(&env(&[("AGENT_MODEL", "claude")])).is_err());
        assert!(Config::from(&env(&[("AGENT_MODEL", "anthropic/")])).is_err());
    }

    #[test]
    fn catalog_mode_reads_the_vendor_key() {
        // Regression: the vendor key used to be left unset, so the model
        // never connected outside the tests.
        let config = Config::from(&env(&[("ANTHROPIC_API_KEY", "sk-ant-synthetic-000000")]))
            .expect("parses");
        assert_eq!(
            config.model.api_key.as_ref().map(Secret::expose),
            Some("sk-ant-synthetic-000000")
        );
        assert_eq!(config.model.api_key_env, Some("ANTHROPIC_API_KEY"));
        assert!(config.model.has_credential());
        let config = Config::from(&env(&[
            ("AGENT_MODEL", "openai/gpt-5.5"),
            ("ANTHROPIC_API_KEY", "sk-ant-synthetic-000000"),
            ("TRANSCRIPTION_PROVIDER", "none"),
        ]))
        .expect("parses");
        assert!(
            config.model.api_key.is_none(),
            "another vendor's key is not used"
        );
        assert!(config.model.credential_source().contains("OPENAI_API_KEY"));
    }

    #[test]
    fn prompt_cache_defaults_depend_on_the_mode() {
        assert!(Config::from(&env(&[])).expect("parses").model.prompt_cache);
        let endpoint = [
            ("AGENT_PROTOCOL", "openai-chat"),
            ("AGENT_BASE_URL", "http://127.0.0.1:4000"),
            ("AGENT_API_KEY", "gateway-key-000000"),
        ];
        assert!(
            !Config::from(&env(&endpoint))
                .expect("parses")
                .model
                .prompt_cache
        );
        let mut on = endpoint.to_vec();
        on.push(("AGENT_PROMPT_CACHE", "on"));
        assert!(Config::from(&env(&on)).expect("parses").model.prompt_cache);
        let error =
            Config::from(&env(&[("AGENT_PROMPT_CACHE", "sometimes")])).expect_err("invalid");
        assert!(error.to_string().contains("AGENT_PROMPT_CACHE"));
    }

    #[test]
    fn invalid_protocols_are_configuration_errors() {
        let error = Config::from(&env(&[("AGENT_PROTOCOL", "bedrock")])).expect_err("invalid");
        assert!(error.to_string().contains("AGENT_PROTOCOL"));
        let error = Config::from(&env(&[("AGENT_PROTOCOL", "openai-chat")])).expect_err("no URL");
        assert!(error.to_string().contains("AGENT_BASE_URL"));
    }
}
