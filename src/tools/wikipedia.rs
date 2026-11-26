//! `wikipedia`: search and read Wikipedia through the MediaWiki Action API,
//! including the page as it was on a given date.

use std::sync::Arc;

use rig::tool::{Tool, ToolContext, ToolExecutionError, ToolOutput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use super::text::{CachedPage, PageView};
use super::web::html_to_text;
use super::{TaskContext, ToolError, schema};
use crate::net::SafeHttp;
use crate::services::strip_tags;

#[derive(Clone)]
pub struct Wikipedia {
    pub http: SafeHttp,
    pub pages: Arc<TaskContext>,
    pub max_chars: usize,
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WikiAction {
    /// Full-text search for article titles.
    Search,
    /// Read an article.
    Page,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WikipediaArgs {
    pub action: WikiAction,
    /// Search terms (action=search) or the exact article title (action=page).
    pub query: String,
    /// Read the article as it was at the end of this date, YYYY-MM-DD (action=page only).
    /// Use it when the question refers to a specific time or Wikipedia version.
    #[serde(default)]
    pub as_of: Option<String>,
    /// Wikipedia language code (default "en").
    #[serde(default)]
    pub lang: Option<String>,
    /// Character offset for paging through a long article.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Return matches of this text with context instead of a full window.
    #[serde(default)]
    pub find: Option<String>,
}

#[derive(Debug, Serialize)]
struct SearchResult {
    title: String,
    snippet: String,
}

impl Wikipedia {
    pub const NAME_STR: &'static str = "wikipedia";

    async fn api(
        &self,
        lang: &str,
        params: &[(&str, &str)],
    ) -> Result<serde_json::Value, ToolError> {
        let base = format!("https://{lang}.wikipedia.org/w/api.php");
        let mut all: Vec<(&str, &str)> = vec![("format", "json"), ("formatversion", "2")];
        all.extend_from_slice(params);
        let url = Url::parse_with_params(&base, &all)
            .map_err(|error| ToolError::InvalidArgs(error.to_string()))?;
        self.pages.record_source(Self::NAME_STR, url.as_str());
        let fetched = self.http.get_url(url, Default::default()).await?;
        let value: serde_json::Value = serde_json::from_slice(&fetched.body).map_err(|error| {
            ToolError::Upstream(format!("unexpected Wikipedia response: {error}"))
        })?;
        if let Some(error) = value.get("error") {
            let info = error
                .get("info")
                .and_then(|info| info.as_str())
                .unwrap_or("unknown error");
            return Err(ToolError::NotFound(format!("Wikipedia: {info}")));
        }
        Ok(value)
    }

    async fn search(&self, lang: &str, query: &str) -> Result<ToolOutput, ToolError> {
        let value = self
            .api(
                lang,
                &[
                    ("action", "query"),
                    ("list", "search"),
                    ("srsearch", query),
                    ("srlimit", "10"),
                ],
            )
            .await?;
        let results: Vec<SearchResult> = value["query"]["search"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| SearchResult {
                        title: item["title"].as_str().unwrap_or_default().to_owned(),
                        snippet: strip_tags(item["snippet"].as_str().unwrap_or_default()),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(ToolOutput::json(
            serde_json::json!({ "query": query, "results": results }),
        ))
    }

    /// Resolve the revision id in effect at the end of `date`.
    async fn revision_at(
        &self,
        lang: &str,
        title: &str,
        date: &str,
    ) -> Result<(u64, String), ToolError> {
        let parsed = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| {
            ToolError::InvalidArgs(format!("as_of must be YYYY-MM-DD, got `{date}`"))
        })?;
        let start = format!("{parsed}T23:59:59Z");
        let value = self
            .api(
                lang,
                &[
                    ("action", "query"),
                    ("prop", "revisions"),
                    ("titles", title),
                    ("redirects", "1"),
                    ("rvlimit", "1"),
                    ("rvdir", "older"),
                    ("rvstart", &start),
                    ("rvprop", "ids|timestamp"),
                ],
            )
            .await?;
        let page = &value["query"]["pages"][0];
        if page.get("missing").is_some() {
            return Err(ToolError::NotFound(format!(
                "no article titled `{title}`; search first"
            )));
        }
        let revision = &page["revisions"][0];
        let id = revision["revid"].as_u64().ok_or_else(|| {
            ToolError::NotFound(format!("`{title}` has no revision before {date}"))
        })?;
        Ok((
            id,
            revision["timestamp"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        ))
    }

    async fn page(&self, lang: &str, args: &WikipediaArgs) -> Result<ToolOutput, ToolError> {
        let title = args.query.trim();
        let key = format!(
            "wiki:{lang}:{title}:{}",
            args.as_of.as_deref().unwrap_or("latest")
        );
        let page = match self.pages.pages.get(&key) {
            Some(page) => page,
            None => {
                let (revision, value) = match args.as_of.as_deref() {
                    Some(date) => {
                        let (id, timestamp) = self.revision_at(lang, title, date).await?;
                        let id_text = id.to_string();
                        let value = self
                            .api(
                                lang,
                                &[
                                    ("action", "parse"),
                                    ("oldid", &id_text),
                                    ("prop", "text|revid"),
                                    ("disableeditsection", "1"),
                                ],
                            )
                            .await?;
                        (Some((id, timestamp)), value)
                    }
                    None => {
                        let value = self
                            .api(
                                lang,
                                &[
                                    ("action", "parse"),
                                    ("page", title),
                                    ("redirects", "1"),
                                    ("prop", "text|revid"),
                                    ("disableeditsection", "1"),
                                ],
                            )
                            .await?;
                        (None, value)
                    }
                };
                let parse = &value["parse"];
                let resolved_title = parse["title"].as_str().unwrap_or(title).to_owned();
                let html = parse["text"]
                    .as_str()
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec();
                let revid = parse["revid"]
                    .as_u64()
                    .or(revision.as_ref().map(|(id, _)| *id))
                    .unwrap_or(0);
                let text = tokio::task::spawn_blocking(move || html_to_text(&html))
                    .await
                    .map_err(|error| ToolError::Failed(error.to_string()))??;
                let source = format!("https://{lang}.wikipedia.org/w/index.php?oldid={revid}");
                let title = match &revision {
                    Some((_, timestamp)) => {
                        format!("{resolved_title} (revision {revid} of {timestamp})")
                    }
                    None => format!("{resolved_title} (current revision {revid})"),
                };
                self.pages.pages.insert(
                    key,
                    CachedPage {
                        source,
                        title: Some(title),
                        content_type: "text/wikipedia".to_owned(),
                        text,
                    },
                )
            }
        };
        let view = PageView::of(
            &page,
            args.offset.unwrap_or(0),
            self.max_chars,
            args.find.as_deref(),
        );
        serde_json::to_value(view)
            .map(ToolOutput::json)
            .map_err(|error| ToolError::Failed(error.to_string()))
    }
}

impl Tool for Wikipedia {
    const NAME: &'static str = Self::NAME_STR;
    type Args = WikipediaArgs;
    type Output = ToolOutput;
    type Error = ToolError;

    fn description(&self) -> String {
        "Search Wikipedia or read an article as text (tables included). action=search finds titles; \
         action=page reads one, optionally as it was on a date (as_of) — use that when a question \
         names a year or 'the 2022 version'. Long articles are paged: use offset or find."
            .to_owned()
    }

    fn parameters(&self) -> serde_json::Value {
        schema::<WikipediaArgs>()
    }

    fn map_error(&self, error: ToolError) -> ToolExecutionError {
        error.into_execution_error()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: WikipediaArgs,
    ) -> Result<ToolOutput, ToolError> {
        let lang = args.lang.clone().unwrap_or_else(|| "en".to_owned());
        // The language becomes part of the hostname: allow only language codes.
        if !(2..=12).contains(&lang.len())
            || !lang.chars().all(|c| c.is_ascii_lowercase() || c == '-')
        {
            return Err(ToolError::InvalidArgs(format!(
                "`{lang}` is not a Wikipedia language code"
            )));
        }
        if args.query.trim().is_empty() {
            return Err(ToolError::InvalidArgs("query must not be empty".to_owned()));
        }
        match args.action {
            WikiAction::Search => self.search(&lang, args.query.trim()).await,
            WikiAction::Page => self.page(&lang, &args).await,
        }
    }
}
