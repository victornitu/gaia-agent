//! How the runtime model is reached, kept apart from what the model is.
//!
//! `AGENT_MODEL` names the model's **canonical identity** (a Rig catalog
//! reference such as `anthropic/claude-sonnet-5-5`), which supplies its
//! metadata: capabilities, limits and list prices. Everything in this module
//! is about **transport**: which standard API protocol is spoken, to which
//! server, under which remote model identifier, with which credential. The
//! two vary independently: Claude Sonnet reached through an OpenAI Chat
//! Completions gateway is still Claude Sonnet.
//!
//! Two modes:
//!
//! * **Catalog mode** (`AGENT_PROTOCOL` unset or `auto`): the existing
//!   behaviour. Rig's catalog picks the vendor's own protocol and public
//!   endpoint, and the key comes from the vendor's variable
//!   (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ...).
//! * **Endpoint mode** (`AGENT_PROTOCOL` is one of [`Protocol`]): the
//!   operator names the protocol, the API root (`AGENT_BASE_URL`), the
//!   remote model id (`AGENT_REMOTE_MODEL_ID`) and a dedicated credential
//!   (`AGENT_API_KEY`). Vendor keys are never read in this mode, so a public
//!   provider's key cannot reach a gateway, and a gateway's key cannot reach
//!   a public provider.
//!
//! Nothing here knows what implements the endpoint (LiteLLM, vLLM, Ollama,
//! an enterprise gateway, the vendor itself). There is no fallback between
//! protocols or endpoints: a failure is reported, never routed around.

use std::fmt;
use std::str::FromStr;

use serde::Serialize;
use url::Url;

use crate::config::{ConfigError, Env, Secret};

/// A standard inference API, as Rig implements it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    /// OpenAI Chat Completions: `POST {root}/v1/chat/completions`.
    OpenAiChat,
    /// OpenAI Responses: `POST {root}/v1/responses`.
    OpenAiResponses,
    /// Anthropic Messages: `POST {root}/v1/messages`.
    AnthropicMessages,
}

impl Protocol {
    pub const ALL: [Protocol; 3] = [
        Protocol::OpenAiChat,
        Protocol::OpenAiResponses,
        Protocol::AnthropicMessages,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::AnthropicMessages => "anthropic-messages",
        }
    }

    /// The request path, relative to the API root.
    pub fn path(self) -> &'static str {
        match self {
            Self::OpenAiChat => "/v1/chat/completions",
            Self::OpenAiResponses => "/v1/responses",
            Self::AnthropicMessages => "/v1/messages",
        }
    }

    /// How the protocol's specification sends a credential.
    pub fn standard_auth(self) -> AuthScheme {
        match self {
            Self::OpenAiChat | Self::OpenAiResponses => AuthScheme::Bearer,
            Self::AnthropicMessages => AuthScheme::XApiKey,
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Protocol {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|protocol| protocol.as_str() == value)
            .ok_or_else(|| {
                format!(
                    "unknown protocol `{value}` (expected auto, {})",
                    Self::ALL.map(Protocol::as_str).join(", ")
                )
            })
    }
}

/// How the credential is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthScheme {
    /// `Authorization: Bearer <key>`.
    Bearer,
    /// `x-api-key: <key>` (Anthropic Messages only).
    XApiKey,
    /// No credential header at all, for a local server that needs none.
    None,
}

impl AuthScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::XApiKey => "x-api-key",
            Self::None => "none",
        }
    }
}

impl fmt::Display for AuthScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AuthScheme {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "bearer" => Ok(Self::Bearer),
            "x-api-key" => Ok(Self::XApiKey),
            "none" => Ok(Self::None),
            other => Err(format!(
                "unknown auth scheme `{other}` (expected bearer, x-api-key or none)"
            )),
        }
    }
}

/// A normalized API root: `scheme://host[:port][/prefix]`, without a
/// trailing slash or `/v1`. Every protocol's path ([`Protocol::path`]) is
/// appended to it, so one value serves all three protocols.
///
/// Accepted: `http://127.0.0.1:4000`, `http://127.0.0.1:4000/`,
/// `http://127.0.0.1:4000/v1`, `https://gw.example.com/inference`,
/// `https://gw.example.com/inference/v1/`.
///
/// Refused: other schemes, credentials in the URL, a query or fragment, a
/// path naming an endpoint (`.../chat/completions`, `.../responses`,
/// `.../messages`), a doubled `/v1/v1`, and plaintext HTTP to a host that
/// is not loopback unless explicitly allowed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ApiRoot(String);

/// Path endings that name an endpoint rather than an API root.
const ENDPOINT_SUFFIXES: [&str; 5] = [
    "/chat/completions",
    "/completions",
    "/responses",
    "/messages",
    "/models",
];

impl ApiRoot {
    /// Parse and normalize `raw`. `allow_plaintext` permits `http://` to a
    /// host that is not loopback.
    pub fn parse(raw: &str, allow_plaintext: bool) -> Result<Self, String> {
        if raw != raw.trim() {
            return Err("remove the surrounding whitespace".to_owned());
        }
        let mut url = Url::parse(raw).map_err(|error| {
            format!(
                "not a valid URL ({error}); write it with its scheme, such as http://127.0.0.1:4000"
            )
        })?;
        match url.scheme() {
            "https" => {}
            "http" if allow_plaintext || is_loopback(&url) => {}
            "http" => {
                return Err(format!(
                    "plaintext http:// to the non-loopback host `{}` would expose the credential \
                     and the prompts on the network; use https://, or set \
                     AGENT_ALLOW_PLAINTEXT_HTTP=true if this network is trusted",
                    url.host_str().unwrap_or_default()
                ));
            }
            other => {
                return Err(format!(
                    "unsupported scheme `{other}` (expected https, or http for loopback)"
                ));
            }
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err("the URL names no host".to_owned());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(
                "credentials in the URL are refused; supply the key through AGENT_API_KEY"
                    .to_owned(),
            );
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err("a query string or fragment is not allowed in the API root".to_owned());
        }
        let path = url.path().trim_end_matches('/');
        if path.split('/').skip(1).any(str::is_empty) {
            return Err("the path contains an empty segment (`//`)".to_owned());
        }
        if let Some(suffix) = ENDPOINT_SUFFIXES
            .iter()
            .find(|suffix| path.ends_with(*suffix))
        {
            return Err(format!(
                "the URL names an endpoint (`{suffix}`); give the API root instead, such as \
                 `http://127.0.0.1:4000`: the protocol's path is appended to it"
            ));
        }
        let path = path.strip_suffix("/v1").unwrap_or(path).to_owned();
        if path.ends_with("/v1") {
            return Err("the path ends with `/v1/v1`; give the API root once".to_owned());
        }
        url.set_path(&path);
        Ok(Self(url.as_str().trim_end_matches('/').to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The full URL `protocol` requests go to.
    pub fn endpoint(&self, protocol: Protocol) -> String {
        format!("{}{}", self.0, protocol.path())
    }

    /// The base URL Rig's OpenAI configuration expects: it appends
    /// `/chat/completions` or `/responses` to it.
    pub fn openai_base_url(&self) -> String {
        format!("{}/v1", self.0)
    }

    /// The base URL Rig's Anthropic configuration expects: it appends
    /// `/v1/messages` to it.
    pub fn anthropic_base_url(&self) -> String {
        self.0.clone()
    }

    /// Whether the host is a loopback address or `localhost`.
    pub fn is_loopback(&self) -> bool {
        Url::parse(&self.0).is_ok_and(|url| is_loopback(&url))
    }
}

impl fmt::Display for ApiRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// An operator-configured inference endpoint (endpoint mode).
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub protocol: Protocol,
    pub root: ApiRoot,
    /// Sent verbatim as the request's `model`. Never parsed or rewritten.
    pub remote_model_id: String,
    pub auth: AuthScheme,
    /// `AGENT_API_KEY`; `None` exactly when `auth` is [`AuthScheme::None`].
    pub api_key: Option<Secret>,
}

impl EndpointConfig {
    /// The non-secret identity of this endpoint, for experiment
    /// fingerprints, run settings and diagnostics.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "protocol": self.protocol,
            "endpoint": self.root,
            "remote_model_id": self.remote_model_id,
        })
    }
}

/// Variables that only mean something in endpoint mode.
pub const ENDPOINT_VARIABLES: [&str; 5] = [
    "AGENT_BASE_URL",
    "AGENT_REMOTE_MODEL_ID",
    "AGENT_API_KEY",
    "AGENT_AUTH",
    "AGENT_ALLOW_PLAINTEXT_HTTP",
];

/// Read endpoint mode from the environment: `None` in catalog mode.
/// `catalog_model_id` is the model part of `AGENT_MODEL`, the default
/// remote id.
pub fn endpoint_from_env(
    env: &dyn Env,
    catalog_model_id: &str,
) -> Result<Option<EndpointConfig>, ConfigError> {
    let protocol = match env.get("AGENT_PROTOCOL").as_deref() {
        None | Some("auto") => None,
        Some(value) => Some(
            value
                .parse::<Protocol>()
                .map_err(|reason| invalid("AGENT_PROTOCOL", reason))?,
        ),
    };
    let Some(protocol) = protocol else {
        // Catalog mode: an endpoint setting without a protocol is ambiguous
        // (which protocol? would a vendor key go to that URL?), so refuse it.
        if let Some(name) = ENDPOINT_VARIABLES
            .into_iter()
            .find(|name| env.get(name).is_some())
        {
            return Err(invalid(
                name,
                format!(
                    "{name} configures a custom inference endpoint, which needs an explicit \
                     AGENT_PROTOCOL ({}); unset {name} to use the catalog's own provider",
                    Protocol::ALL.map(Protocol::as_str).join(", ")
                ),
            ));
        }
        return Ok(None);
    };

    let allow_plaintext = parse_bool(env, "AGENT_ALLOW_PLAINTEXT_HTTP")?.unwrap_or(false);
    let root = env.get("AGENT_BASE_URL").ok_or(ConfigError::Missing {
        name: "AGENT_BASE_URL",
        reason: format!(
            "AGENT_PROTOCOL is {protocol}; name the API root, such as http://127.0.0.1:4000"
        ),
    })?;
    let root = ApiRoot::parse(&root, allow_plaintext)
        .map_err(|reason| invalid("AGENT_BASE_URL", reason))?;

    let remote_model_id = match env.get("AGENT_REMOTE_MODEL_ID") {
        Some(id) => {
            if id != id.trim() || id.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(invalid(
                    "AGENT_REMOTE_MODEL_ID",
                    "must not contain whitespace or control characters".to_owned(),
                ));
            }
            id
        }
        None => catalog_model_id.to_owned(),
    };

    let auth = match env.get("AGENT_AUTH") {
        Some(value) => value
            .parse::<AuthScheme>()
            .map_err(|reason| invalid("AGENT_AUTH", reason))?,
        None => protocol.standard_auth(),
    };
    if auth == AuthScheme::XApiKey && protocol != Protocol::AnthropicMessages {
        return Err(invalid(
            "AGENT_AUTH",
            format!("x-api-key is an Anthropic Messages header; {protocol} sends bearer"),
        ));
    }
    let api_key = env.get("AGENT_API_KEY").map(Secret::new);
    let api_key = match (auth, api_key) {
        (AuthScheme::None, None) => None,
        (AuthScheme::None, Some(_)) => {
            return Err(invalid(
                "AGENT_API_KEY",
                "is set while AGENT_AUTH=none; unset one of them".to_owned(),
            ));
        }
        (_, Some(key)) => Some(key),
        (_, None) => {
            return Err(ConfigError::Missing {
                name: "AGENT_API_KEY",
                reason: format!(
                    "the {protocol} endpoint needs its own credential (vendor keys such as \
                     ANTHROPIC_API_KEY are never sent to a custom endpoint); for a local server \
                     without authentication set AGENT_AUTH=none"
                ),
            });
        }
    };
    Ok(Some(EndpointConfig {
        protocol,
        root,
        remote_model_id,
        auth,
        api_key,
    }))
}

/// Operator-supplied facts about the model, overriding Rig's catalog.
/// An assertion here is not a verification: `smoke --strict` verifies.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelMetadataConfig {
    pub supports_tools: Option<bool>,
    pub supports_images: Option<bool>,
    /// The model's advertised input capacity (context), in tokens.
    pub max_input_tokens: Option<u64>,
    /// The model's advertised output capacity per response, in tokens. Not
    /// the per-request limit, which is `AGENT_MAX_OUTPUT_TOKENS`.
    pub max_output_tokens: Option<u64>,
    /// The model's combined input + output capacity (context window), when
    /// the provider defines one separately from the input limit.
    pub context_window: Option<u64>,
    pub pricing: Option<OperatorPricing>,
    pub pricing_mode: PricingMode,
}

impl ModelMetadataConfig {
    /// Whether any operator metadata is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Operator prices in USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct OperatorPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl OperatorPricing {
    pub fn to_rig(self) -> rig::catalog::Pricing {
        let mut pricing = rig::catalog::Pricing::new(self.input, self.output);
        if let Some(price) = self.cache_read {
            pricing = pricing.with_cache_read(price);
        }
        if let Some(price) = self.cache_write {
            pricing = pricing.with_cache_write(price);
        }
        pricing
    }
}

/// Where model prices come from when the operator sets none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PricingMode {
    /// Catalog list prices in catalog mode; unknown on a custom endpoint,
    /// whose charges the catalog does not describe.
    #[default]
    Auto,
    /// Use the canonical model's catalog list prices even on a custom
    /// endpoint: an explicit assumption that the gateway charges them.
    Catalog,
}

/// Largest plausible price per million tokens; a larger value is a typo.
const MAX_USD_PER_MTOK: f64 = 10_000.0;
/// Largest plausible token limit.
const MAX_TOKENS: u64 = 100_000_000;

pub fn metadata_from_env(env: &dyn Env) -> Result<ModelMetadataConfig, ConfigError> {
    let price = |name: &'static str| -> Result<Option<f64>, ConfigError> {
        let Some(raw) = env.get(name) else {
            return Ok(None);
        };
        let value: f64 = raw
            .trim()
            .parse()
            .map_err(|error: std::num::ParseFloatError| invalid(name, error.to_string()))?;
        if !value.is_finite() || !(0.0..=MAX_USD_PER_MTOK).contains(&value) {
            return Err(invalid(
                name,
                format!("must be a number of USD per million tokens in 0..={MAX_USD_PER_MTOK}"),
            ));
        }
        Ok(Some(value))
    };
    let tokens = |name: &'static str| -> Result<Option<u64>, ConfigError> {
        let Some(raw) = env.get(name) else {
            return Ok(None);
        };
        match raw.trim().parse::<u64>() {
            Ok(value) if (1..=MAX_TOKENS).contains(&value) => Ok(Some(value)),
            _ => Err(invalid(
                name,
                format!("must be a whole number of tokens in 1..={MAX_TOKENS}"),
            )),
        }
    };
    let input = price("AGENT_MODEL_INPUT_USD_PER_MTOK")?;
    let output = price("AGENT_MODEL_OUTPUT_USD_PER_MTOK")?;
    let cache_read = price("AGENT_MODEL_CACHE_READ_USD_PER_MTOK")?;
    let cache_write = price("AGENT_MODEL_CACHE_WRITE_USD_PER_MTOK")?;
    let pricing = match (input, output) {
        (Some(input), Some(output)) => Some(OperatorPricing {
            input,
            output,
            cache_read,
            cache_write,
        }),
        (None, None) if cache_read.is_none() && cache_write.is_none() => None,
        (None, None) => {
            return Err(invalid(
                "AGENT_MODEL_INPUT_USD_PER_MTOK",
                "cache prices need the input and output prices too".to_owned(),
            ));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(invalid(
                "AGENT_MODEL_OUTPUT_USD_PER_MTOK",
                "set both AGENT_MODEL_INPUT_USD_PER_MTOK and AGENT_MODEL_OUTPUT_USD_PER_MTOK, or \
                 neither"
                    .to_owned(),
            ));
        }
    };
    let pricing_mode = match env.get("AGENT_MODEL_PRICING").as_deref() {
        None | Some("auto") => PricingMode::Auto,
        Some("catalog") => PricingMode::Catalog,
        Some(other) => {
            return Err(invalid(
                "AGENT_MODEL_PRICING",
                format!("unknown pricing mode `{other}` (expected auto or catalog)"),
            ));
        }
    };
    if pricing_mode == PricingMode::Catalog && pricing.is_some() {
        return Err(invalid(
            "AGENT_MODEL_PRICING",
            "is `catalog` while explicit AGENT_MODEL_*_USD_PER_MTOK prices are set; keep one"
                .to_owned(),
        ));
    }
    Ok(ModelMetadataConfig {
        supports_tools: parse_bool(env, "AGENT_MODEL_SUPPORTS_TOOLS")?,
        supports_images: parse_bool(env, "AGENT_MODEL_SUPPORTS_IMAGES")?,
        max_input_tokens: tokens("AGENT_MODEL_MAX_INPUT_TOKENS")?,
        max_output_tokens: tokens("AGENT_MODEL_MAX_OUTPUT_TOKENS")?,
        context_window: tokens("AGENT_MODEL_CONTEXT_WINDOW_TOKENS")?,
        pricing,
        pricing_mode,
    })
}

/// `true`/`false` (also `on`/`off`, `yes`/`no`, `1`/`0`), or unset.
pub fn parse_bool(env: &dyn Env, name: &'static str) -> Result<Option<bool>, ConfigError> {
    match env.get(name).map(|value| value.trim().to_ascii_lowercase()) {
        None => Ok(None),
        Some(value) => match value.as_str() {
            "true" | "on" | "yes" | "1" => Ok(Some(true)),
            "false" | "off" | "no" | "0" => Ok(Some(false)),
            other => Err(invalid(name, format!("`{other}` is not true or false"))),
        },
    }
}

fn invalid(name: &'static str, reason: String) -> ConfigError {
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

    fn root(raw: &str) -> Result<String, String> {
        ApiRoot::parse(raw, false).map(|root| root.as_str().to_owned())
    }

    #[test]
    fn api_roots_normalize_to_one_form() {
        for raw in [
            "http://127.0.0.1:4000",
            "http://127.0.0.1:4000/",
            "http://127.0.0.1:4000/v1",
            "http://127.0.0.1:4000/v1/",
        ] {
            assert_eq!(root(raw).as_deref(), Ok("http://127.0.0.1:4000"), "{raw}");
        }
        assert_eq!(
            root("https://GW.Example.com:443/inference/v1").as_deref(),
            Ok("https://gw.example.com/inference")
        );
        assert_eq!(
            root("http://localhost:11434").as_deref(),
            Ok("http://localhost:11434")
        );
        assert_eq!(
            root("http://[::1]:8000/").as_deref(),
            Ok("http://[::1]:8000")
        );
    }

    #[test]
    fn every_protocol_path_is_appended_once() {
        let root = ApiRoot::parse("https://gw.example.com/inference/v1/", false).expect("valid");
        assert_eq!(
            root.endpoint(Protocol::OpenAiChat),
            "https://gw.example.com/inference/v1/chat/completions"
        );
        assert_eq!(
            root.endpoint(Protocol::OpenAiResponses),
            "https://gw.example.com/inference/v1/responses"
        );
        assert_eq!(
            root.endpoint(Protocol::AnthropicMessages),
            "https://gw.example.com/inference/v1/messages"
        );
        assert_eq!(
            root.openai_base_url(),
            "https://gw.example.com/inference/v1"
        );
        assert_eq!(
            root.anthropic_base_url(),
            "https://gw.example.com/inference"
        );
    }

    #[test]
    fn invalid_api_roots_are_refused_with_a_reason() {
        let cases = [
            ("ftp://127.0.0.1", "unsupported scheme"),
            ("127.0.0.1:4000", "with its scheme"),
            ("not a url", "not a valid URL"),
            ("http://user:pw@127.0.0.1:4000", "credentials in the URL"),
            ("https://key@gw.example.com", "credentials in the URL"),
            ("http://127.0.0.1:4000?key=1", "query string"),
            ("http://127.0.0.1:4000/#frag", "fragment"),
            (
                "http://127.0.0.1:4000/v1/chat/completions",
                "names an endpoint",
            ),
            ("http://127.0.0.1:4000/v1/messages", "names an endpoint"),
            ("http://127.0.0.1:4000/v1/responses", "names an endpoint"),
            ("http://127.0.0.1:4000/v1/v1", "/v1/v1"),
            ("http://127.0.0.1:4000//v1", "empty segment"),
            ("http://gw.example.com", "plaintext"),
            (" http://127.0.0.1:4000", "whitespace"),
        ];
        for (raw, expected) in cases {
            let error = root(raw).expect_err(raw);
            assert!(error.contains(expected), "{raw}: {error}");
        }
    }

    #[test]
    fn plaintext_to_a_remote_host_needs_an_explicit_decision() {
        assert!(ApiRoot::parse("http://gw.internal:4000", false).is_err());
        let root = ApiRoot::parse("http://gw.internal:4000", true).expect("allowed");
        assert!(!root.is_loopback());
        assert!(
            ApiRoot::parse("http://127.0.0.1:4000", false)
                .expect("loopback")
                .is_loopback()
        );
    }

    #[test]
    fn protocols_parse_strictly() {
        for protocol in Protocol::ALL {
            assert_eq!(protocol.as_str().parse::<Protocol>(), Ok(protocol));
        }
        for bad in ["openai", "OpenAI-Chat", "chat", "anthropic", ""] {
            assert!(bad.parse::<Protocol>().is_err(), "{bad}");
        }
    }

    #[test]
    fn catalog_mode_refuses_endpoint_settings_without_a_protocol() {
        assert!(
            endpoint_from_env(&env(&[]), "claude-sonnet-5-5")
                .expect("catalog mode")
                .is_none()
        );
        assert!(
            endpoint_from_env(&env(&[("AGENT_PROTOCOL", "auto")]), "m")
                .expect("auto")
                .is_none()
        );
        for name in ENDPOINT_VARIABLES {
            let error = endpoint_from_env(&env(&[(name, "x")]), "m").expect_err(name);
            assert!(error.to_string().contains("AGENT_PROTOCOL"), "{error}");
        }
        let error =
            endpoint_from_env(&env(&[("AGENT_PROTOCOL", "openai")]), "m").expect_err("invalid");
        assert!(error.to_string().contains("openai-chat"), "{error}");
    }

    #[test]
    fn endpoint_mode_reads_only_its_own_credential() {
        // A vendor key in the environment is ignored, never forwarded.
        let base = [
            ("AGENT_PROTOCOL", "openai-chat"),
            ("AGENT_BASE_URL", "http://127.0.0.1:4000"),
            ("ANTHROPIC_API_KEY", "sk-ant-vendor-key-000000000000"),
            ("OPENAI_API_KEY", "sk-vendor-key-0000000000000000"),
        ];
        let error = endpoint_from_env(&env(&base), "claude-sonnet-5-5").expect_err("no key");
        assert!(error.to_string().contains("AGENT_API_KEY"), "{error}");

        let mut with_key = base.to_vec();
        with_key.push(("AGENT_API_KEY", "gateway-key-000000"));
        let endpoint = endpoint_from_env(&env(&with_key), "claude-sonnet-5-5")
            .expect("valid")
            .expect("endpoint mode");
        assert_eq!(
            endpoint.api_key.as_ref().map(Secret::expose),
            Some("gateway-key-000000")
        );
        assert_eq!(endpoint.auth, AuthScheme::Bearer);
        assert_eq!(endpoint.remote_model_id, "claude-sonnet-5-5");
    }

    #[test]
    fn remote_model_ids_are_opaque() {
        for id in [
            "global.anthropic.claude-sonnet-5-5",
            "openai.gpt-oss-120b-1:0",
            "us.deepseek.r1-v1:0",
            "org/team/model:latest",
            "qwen3.8-27B",
        ] {
            let endpoint = endpoint_from_env(
                &env(&[
                    ("AGENT_PROTOCOL", "anthropic-messages"),
                    ("AGENT_BASE_URL", "http://127.0.0.1:4000"),
                    ("AGENT_REMOTE_MODEL_ID", id),
                    ("AGENT_API_KEY", "gateway-key-000000"),
                ]),
                "ignored",
            )
            .expect("valid")
            .expect("endpoint");
            assert_eq!(endpoint.remote_model_id, id);
            assert_eq!(endpoint.auth, AuthScheme::XApiKey);
        }
        let error = endpoint_from_env(
            &env(&[
                ("AGENT_PROTOCOL", "openai-chat"),
                ("AGENT_BASE_URL", "http://127.0.0.1:4000"),
                ("AGENT_REMOTE_MODEL_ID", "two words"),
                ("AGENT_API_KEY", "k"),
            ]),
            "m",
        )
        .expect_err("whitespace");
        assert!(error.to_string().contains("AGENT_REMOTE_MODEL_ID"));
    }

    #[test]
    fn unauthenticated_mode_is_explicit() {
        let base = [
            ("AGENT_PROTOCOL", "openai-chat"),
            ("AGENT_BASE_URL", "http://127.0.0.1:11434"),
            ("AGENT_AUTH", "none"),
        ];
        let endpoint = endpoint_from_env(&env(&base), "m")
            .expect("valid")
            .expect("endpoint");
        assert_eq!(endpoint.auth, AuthScheme::None);
        assert!(endpoint.api_key.is_none());
        let mut both = base.to_vec();
        both.push(("AGENT_API_KEY", "k"));
        assert!(endpoint_from_env(&env(&both), "m").is_err());
        let error = endpoint_from_env(
            &env(&[
                ("AGENT_PROTOCOL", "openai-chat"),
                ("AGENT_BASE_URL", "http://127.0.0.1:4000"),
                ("AGENT_AUTH", "x-api-key"),
                ("AGENT_API_KEY", "k"),
            ]),
            "m",
        )
        .expect_err("x-api-key is Anthropic-only");
        assert!(error.to_string().contains("AGENT_AUTH"));
    }

    #[test]
    fn operator_metadata_is_validated() {
        let metadata = metadata_from_env(&env(&[])).expect("empty");
        assert!(metadata.is_empty());

        let metadata = metadata_from_env(&env(&[
            ("AGENT_MODEL_SUPPORTS_TOOLS", "true"),
            ("AGENT_MODEL_SUPPORTS_IMAGES", "false"),
            ("AGENT_MODEL_MAX_INPUT_TOKENS", "98304"),
            ("AGENT_MODEL_MAX_OUTPUT_TOKENS", "32768"),
            ("AGENT_MODEL_INPUT_USD_PER_MTOK", "0"),
            ("AGENT_MODEL_OUTPUT_USD_PER_MTOK", "0"),
        ]))
        .expect("valid");
        assert_eq!(metadata.supports_tools, Some(true));
        assert_eq!(metadata.supports_images, Some(false));
        assert_eq!(metadata.max_input_tokens, Some(98_304));
        assert_eq!(
            metadata.pricing,
            Some(OperatorPricing {
                input: 0.0,
                output: 0.0,
                cache_read: None,
                cache_write: None
            }),
            "an explicit zero price is a declaration, not a missing price"
        );

        for (pairs, variable) in [
            (
                vec![("AGENT_MODEL_INPUT_USD_PER_MTOK", "3")],
                "AGENT_MODEL_OUTPUT_USD_PER_MTOK",
            ),
            (
                vec![("AGENT_MODEL_CACHE_READ_USD_PER_MTOK", "0.3")],
                "AGENT_MODEL_INPUT_USD_PER_MTOK",
            ),
            (
                vec![("AGENT_MODEL_INPUT_USD_PER_MTOK", "-1")],
                "AGENT_MODEL_INPUT_USD_PER_MTOK",
            ),
            (
                vec![("AGENT_MODEL_INPUT_USD_PER_MTOK", "NaN")],
                "AGENT_MODEL_INPUT_USD_PER_MTOK",
            ),
            (
                vec![("AGENT_MODEL_SUPPORTS_TOOLS", "maybe")],
                "AGENT_MODEL_SUPPORTS_TOOLS",
            ),
            (
                vec![("AGENT_MODEL_MAX_OUTPUT_TOKENS", "0")],
                "AGENT_MODEL_MAX_OUTPUT_TOKENS",
            ),
            (vec![("AGENT_MODEL_PRICING", "free")], "AGENT_MODEL_PRICING"),
            (
                vec![
                    ("AGENT_MODEL_PRICING", "catalog"),
                    ("AGENT_MODEL_INPUT_USD_PER_MTOK", "1"),
                    ("AGENT_MODEL_OUTPUT_USD_PER_MTOK", "2"),
                ],
                "AGENT_MODEL_PRICING",
            ),
        ] {
            let error = metadata_from_env(&env(&pairs)).expect_err(variable);
            assert!(error.to_string().contains(variable), "{error}");
        }
    }
}
