//! `youtube_video`: metadata for a public YouTube video and, when a Gemini
//! key is configured, answers to questions about its content.
//!
//! Metadata comes from YouTube's public oEmbed endpoint. Content analysis is
//! delegated to Gemini, which accepts YouTube URLs as video input; the video
//! is never downloaded by this application.

use rig::tool::{Tool, ToolContext, ToolExecutionError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use std::sync::Arc;

use super::{TaskContext, ToolError, schema};
use crate::agent::budget::Service;
use crate::net::SafeHttp;
use crate::services::VideoAnalyzer;

#[derive(Clone)]
pub struct YoutubeVideo {
    pub http: SafeHttp,
    pub analyzer: Option<VideoAnalyzer>,
    pub task: Arc<TaskContext>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct YoutubeVideoArgs {
    /// A youtube.com or youtu.be video URL.
    pub url: String,
    /// A focused question about what is seen or heard in the video.
    pub question: String,
}

#[derive(Debug, Serialize)]
pub struct YoutubeVideoOutput {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Gemini's answer to the question, when video analysis is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analysis: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl YoutubeVideo {
    pub const NAME_STR: &'static str = "youtube_video";
}

/// Canonical watch URL for a YouTube link, or `None` if it is not one.
pub fn canonical_youtube_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let host = url
        .host_str()?
        .trim_start_matches("www.")
        .trim_start_matches("m.");
    let id = match host {
        "youtube.com" if url.path() == "/watch" => {
            url.query_pairs().find(|(k, _)| k == "v")?.1.into_owned()
        }
        "youtube.com" if url.path().starts_with("/shorts/") => {
            url.path().trim_start_matches("/shorts/").to_owned()
        }
        "youtu.be" => url.path().trim_start_matches('/').to_owned(),
        _ => return None,
    };
    let valid = id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then(|| format!("https://www.youtube.com/watch?v={id}"))
}

impl Tool for YoutubeVideo {
    const NAME: &'static str = Self::NAME_STR;
    type Args = YoutubeVideoArgs;
    type Output = YoutubeVideoOutput;
    type Error = ToolError;

    fn description(&self) -> String {
        let analysis = if self.analyzer.is_some() {
            "and asks a video-capable model (Gemini) your question about what is shown or said. \
             Ask one precise question per call; treat the answer as evidence that may contain errors"
        } else {
            "(video content analysis is not configured, so search the web for transcripts or \
             descriptions of the video instead)"
        };
        format!("Get the title and channel of a public YouTube video {analysis}.")
    }

    fn parameters(&self) -> serde_json::Value {
        schema::<YoutubeVideoArgs>()
    }

    fn map_error(&self, error: ToolError) -> ToolExecutionError {
        error.into_execution_error()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: YoutubeVideoArgs,
    ) -> Result<YoutubeVideoOutput, ToolError> {
        let url = canonical_youtube_url(&args.url).ok_or_else(|| {
            ToolError::InvalidArgs(format!("`{}` is not a YouTube video URL", args.url))
        })?;
        let oembed = Url::parse_with_params(
            "https://www.youtube.com/oembed",
            &[("url", url.as_str()), ("format", "json")],
        )
        .map_err(|error| ToolError::Failed(error.to_string()))?;
        let metadata: Option<serde_json::Value> =
            match self.http.get_url(oembed, Default::default()).await {
                Ok(fetched) => serde_json::from_slice(&fetched.body).ok(),
                Err(error) => {
                    tracing::debug!(%error, "oEmbed lookup failed");
                    None
                }
            };
        let field = |name: &str| {
            metadata
                .as_ref()
                .and_then(|value| value.get(name))
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        self.task.record_source(Self::NAME_STR, url.as_str());
        let (analysis, note) = match &self.analyzer {
            Some(analyzer) => match self.task.ledger.acquire(Service::Video) {
                Err(error) => (None, Some(error.to_string())),
                Ok(()) => match analyzer.ask(&url, &args.question).await {
                    Ok(answer) => (Some(answer), None),
                    Err(error) => (None, Some(error.to_string())),
                },
            },
            None => (
                None,
                Some(
                    "video analysis is not configured; search for a transcript or description"
                        .to_owned(),
                ),
            ),
        };
        Ok(YoutubeVideoOutput {
            url,
            title: field("title"),
            channel: field("author_name"),
            analysis,
            note,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_youtube_urls() {
        let expected = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_owned());
        assert_eq!(
            canonical_youtube_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            expected
        );
        assert_eq!(
            canonical_youtube_url("https://youtu.be/dQw4w9WgXcQ"),
            expected
        );
        assert_eq!(
            canonical_youtube_url("https://m.youtube.com/watch?v=dQw4w9WgXcQ&t=10"),
            expected
        );
        assert_eq!(
            canonical_youtube_url("https://www.youtube.com/shorts/dQw4w9WgXcQ"),
            expected
        );
    }

    #[test]
    fn rejects_other_urls() {
        assert_eq!(
            canonical_youtube_url("https://evil.example/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            canonical_youtube_url("https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            canonical_youtube_url("https://www.youtube.com/watch?v=../../x"),
            None
        );
        assert_eq!(canonical_youtube_url("not a url"), None);
    }
}
