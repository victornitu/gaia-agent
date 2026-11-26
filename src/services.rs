//! Clients for external services that tools depend on: web search, speech
//! transcription and video understanding.
//!
//! Search is a plain HTTP API. Transcription and video understanding go
//! through Rig provider clients, because Rig already implements those wire
//! formats (OpenAI-compatible `/audio/transcriptions`, Gemini
//! `generateContent` with video parts).

use serde::{Deserialize, Serialize};

use crate::config::{
    SearchConfig, SearchProvider, TranscriptionConfig, TranscriptionProvider, VideoConfig,
};
use crate::net::{self, SafeHttp};
use crate::tools::ToolError;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Clone)]
pub struct SearchClient {
    config: SearchConfig,
    http: SafeHttp,
    base_url: Option<String>,
}

impl SearchClient {
    pub fn new(config: SearchConfig, http: SafeHttp) -> Self {
        Self {
            config,
            http,
            base_url: None,
        }
    }

    /// Point the client at a mock server (tests).
    #[doc(hidden)]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn provider(&self) -> SearchProvider {
        self.config.provider
    }

    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, ToolError> {
        match self.config.provider {
            SearchProvider::Tavily => self.tavily(query, max_results).await,
            SearchProvider::Brave => self.brave(query, max_results).await,
        }
    }

    async fn tavily(&self, query: &str, max_results: usize) -> Result<Vec<SearchHit>, ToolError> {
        #[derive(Deserialize)]
        struct Response {
            results: Vec<Item>,
        }
        #[derive(Deserialize)]
        struct Item {
            title: String,
            url: String,
            #[serde(default)]
            content: String,
        }
        let base = self.base_url.as_deref().unwrap_or("https://api.tavily.com");
        let response = self
            .http
            .api_client()
            .post(format!("{base}/search"))
            .bearer_auth(self.config.api_key.expose())
            .json(&serde_json::json!({
                "query": query,
                "max_results": max_results,
                "search_depth": "basic",
                "include_answer": false,
            }))
            .send()
            .await
            .map_err(|error| ToolError::Network(redact_error(&error)))?;
        let body: Response = decode(response, self.http.max_bytes()).await?;
        Ok(body
            .results
            .into_iter()
            .map(|item| SearchHit {
                title: item.title,
                url: item.url,
                snippet: item.content,
            })
            .collect())
    }

    async fn brave(&self, query: &str, max_results: usize) -> Result<Vec<SearchHit>, ToolError> {
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            web: Option<Web>,
        }
        #[derive(Deserialize)]
        struct Web {
            results: Vec<Item>,
        }
        #[derive(Deserialize)]
        struct Item {
            title: String,
            url: String,
            #[serde(default)]
            description: String,
        }
        let base = self
            .base_url
            .as_deref()
            .unwrap_or("https://api.search.brave.com");
        let response = self
            .http
            .api_client()
            .get(format!("{base}/res/v1/web/search"))
            .header("X-Subscription-Token", self.config.api_key.expose())
            .header("Accept", "application/json")
            .query(&[("q", query), ("count", &max_results.to_string())])
            .send()
            .await
            .map_err(|error| ToolError::Network(redact_error(&error)))?;
        let body: Response = decode(response, self.http.max_bytes()).await?;
        Ok(body
            .web
            .map(|web| web.results)
            .unwrap_or_default()
            .into_iter()
            .map(|item| SearchHit {
                title: strip_tags(&item.title),
                url: item.url,
                snippet: strip_tags(&item.description),
            })
            .collect())
    }
}

/// reqwest errors can echo the request URL; search URLs carry the query but
/// no key (keys travel in headers), so the message is safe, but keep it short.
fn redact_error(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    message.truncate(300);
    message
}

async fn decode<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    limit: u64,
) -> Result<T, ToolError> {
    let status = response.status();
    let body = net::read_limited(response, limit).await?;
    if !status.is_success() {
        let detail: String = String::from_utf8_lossy(&body).chars().take(300).collect();
        return Err(ToolError::Upstream(format!(
            "search provider returned {status}: {detail}"
        )));
    }
    serde_json::from_slice(&body)
        .map_err(|error| ToolError::Upstream(format!("unexpected search response: {error}")))
}

/// Remove HTML tags (search snippets highlight matches with `<strong>`).
pub fn strip_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

/// Speech-to-text through Rig's OpenAI-compatible transcription wire.
#[derive(Clone)]
pub struct Transcriber {
    config: TranscriptionConfig,
}

impl Transcriber {
    pub fn new(config: TranscriptionConfig) -> Self {
        Self { config }
    }

    pub fn describe(&self) -> String {
        let provider = match self.config.provider {
            TranscriptionProvider::OpenAi => "openai",
            TranscriptionProvider::Groq => "groq",
        };
        format!("{provider}/{}", self.config.model)
    }

    pub async fn transcribe(&self, audio: Vec<u8>, file_name: &str) -> Result<String, ToolError> {
        use rig::transcription::TranscriptionRequestBuilder;
        let key = self.config.api_key.expose().to_owned();
        let client = match self.config.provider {
            TranscriptionProvider::OpenAi => rig::providers::openai::OpenAI::new(key),
            TranscriptionProvider::Groq => rig::providers::groq::new(key),
        };
        let model = client.transcription(self.config.model.clone());
        let request = TranscriptionRequestBuilder::new(audio)
            .filename(Some(file_name.to_owned()))
            .build();
        let response = model
            .call(request)
            .await
            .map_err(|error| ToolError::Upstream(format!("transcription failed: {error}")))?;
        Ok(response.text)
    }
}

/// Video question answering through Gemini, which accepts public YouTube
/// URLs as video input. This is a *probabilistic* sub-call: a second model
/// watches the video and answers a focused question; the main agent treats
/// its answer as evidence, not as ground truth.
#[derive(Clone)]
pub struct VideoAnalyzer {
    config: VideoConfig,
}

impl VideoAnalyzer {
    pub fn new(config: VideoConfig) -> Self {
        Self { config }
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    pub async fn ask(&self, video_url: &str, question: &str) -> Result<String, ToolError> {
        use rig::completion::CompletionRequest;
        use rig::message::{DocumentSourceKind, Message, UserContent, Video};
        let client = rig::providers::gemini::Gemini::new(self.config.api_key.expose().to_owned());
        let model = client.completion(self.config.model.clone());
        let message = Message::User {
            content: vec![
                UserContent::Video(Video {
                    data: DocumentSourceKind::Url(video_url.to_owned()),
                    media_type: None,
                    additional_params: None,
                }),
                UserContent::text(format!(
                    "Watch this video carefully and answer the question below using only what is seen \
                     or heard in the video. Quote speech verbatim when asked about what someone says. \
                     Describe uncertainty explicitly.\n\nQuestion: {question}"
                )),
            ],
        };
        let response = model
            .call(CompletionRequest::new(message))
            .await
            .map_err(|error| ToolError::Upstream(format!("video analysis failed: {error}")))?;
        Ok(response.text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_highlight_markup() {
        assert_eq!(
            strip_tags("The <strong>Rust</strong> &amp; Rig"),
            "The Rust & Rig"
        );
    }
}
