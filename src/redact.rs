//! Redaction of credentials from text that is stored or displayed.
//!
//! Applied to traces and errors before they are persisted or rendered. Two
//! layers: the exact values of configured secrets, and common credential
//! shapes (in case a page or tool echoes a key we do not know about).

use std::sync::{Arc, LazyLock};

use regex::Regex;

use crate::config::Config;

static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"sk-(?:ant-|proj-)?[A-Za-z0-9_\-]{16,}", // Anthropic / OpenAI
        r"tvly-[A-Za-z0-9_\-]{16,}",              // Tavily
        r"hf_[A-Za-z0-9]{20,}",                   // Hugging Face
        r"gsk_[A-Za-z0-9]{20,}",                  // Groq
        r"AIza[0-9A-Za-z_\-]{30,}",               // Google
        r"(?i)bearer\s+[A-Za-z0-9._\-]{20,}",
    ]
    .iter()
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});

#[derive(Clone, Default)]
pub struct Redactor {
    secrets: Arc<Vec<String>>,
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut secrets: Vec<String> = secrets
            .into_iter()
            .filter(|secret| secret.len() >= 8)
            .collect();
        // Longest first, so a secret containing another is replaced whole.
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        Self {
            secrets: Arc::new(secrets),
        }
    }

    /// Whether `text` contains a configured secret or a credential shape.
    /// Used to quarantine candidate answers instead of silently rewriting
    /// them: an answer must be submitted exactly or not at all.
    pub fn contains_protected(&self, text: &str) -> bool {
        self.redact(text) != text
    }

    /// Every credential the configuration holds, plus model keys from the
    /// environment (which Rig reads directly).
    pub fn from_config(config: &Config) -> Self {
        let mut secrets = Vec::new();
        if let Some(key) = &config.model.api_key {
            secrets.push(key.expose().to_owned());
        }
        if let Some(key) = config
            .model
            .endpoint
            .as_ref()
            .and_then(|endpoint| endpoint.api_key.as_ref())
        {
            secrets.push(key.expose().to_owned());
        }
        if let Some(search) = &config.search {
            secrets.push(search.api_key.expose().to_owned());
        }
        if let Some(transcription) = &config.transcription {
            secrets.push(transcription.api_key.expose().to_owned());
        }
        if let Some(video) = &config.video {
            secrets.push(video.api_key.expose().to_owned());
        }
        if let Some(secret) = config
            .web
            .oauth
            .as_ref()
            .and_then(|oauth| oauth.client_secret.as_ref())
        {
            secrets.push(secret.expose().to_owned());
        }
        for name in [
            "AGENT_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
            "GROQ_API_KEY",
            "HF_TOKEN",
            "SESSION_SECRET",
        ] {
            if let Ok(value) = std::env::var(name) {
                secrets.push(value);
            }
        }
        Self::new(secrets)
    }

    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in self.secrets.iter() {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "[REDACTED]");
            }
        }
        for pattern in PATTERNS.iter() {
            out = pattern.replace_all(&out, "[REDACTED]").into_owned();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_configured_secrets_and_known_shapes() {
        let redactor = Redactor::new(["my-very-secret-value".to_owned(), "short".to_owned()]);
        let text = "key=my-very-secret-value and sk-ant-api03-abcdefghijklmnopqrstuvwx and hf_abcdefghijklmnopqrstuvwxyz and short";
        let redacted = redactor.redact(text);
        assert!(!redacted.contains("my-very-secret-value"));
        assert!(!redacted.contains("sk-ant-api03"));
        assert!(!redacted.contains("hf_abcdefghij"));
        assert!(
            redacted.contains("short"),
            "values under 8 characters are not treated as secrets"
        );
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        let redactor = Redactor::default();
        assert_eq!(
            redactor.redact("The answer is sk-1 and task-id 123"),
            "The answer is sk-1 and task-id 123"
        );
    }
}
