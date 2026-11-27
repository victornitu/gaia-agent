//! Synthetic live-provider smoke checks: does each capability work at all,
//! before any money is spent on benchmark questions?
//!
//! Every check uses a synthetic, public or locally generated input that has
//! nothing to do with GAIA, and goes through the **production path**: the
//! same agent, governor, task ledger, tools and service clients an
//! evaluation uses, not a second implementation. Offline checks (document,
//! Python, calculator, chess) cost nothing. Paid checks run only within an
//! explicit `--max-cost-usd` envelope, each one admitted by a task ledger
//! capped at what is left of it; without the envelope they are reported as
//! skipped, never run. A check whose provider is not configured is reported
//! as unverified. Secrets are never printed.
//!
//! This is a CLI-only facility: the web application does not expose it.

use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rig::tool::{Tool, ToolContext};
use serde::Serialize;

use crate::agent::budget::{Service, TaskLedger};
use crate::agent::governor::TraceEvent;
use crate::agent::{GaiaAgent, ModelHandle, TaskResult};
use crate::app::App;
use crate::attachments::{self, FileKind};
use crate::config::Limits;
use crate::gaia::{Attachment, Question};
use crate::tools::{self, TaskContext};

/// The capabilities, in the order `all` runs them.
pub const CAPABILITIES: [&str; 11] = [
    "calculator",
    "chess",
    "document",
    "python",
    "web-fetch",
    "wikipedia",
    "completion",
    "tool-calling",
    "vision",
    "search",
    "transcription",
];
/// Listed separately: it is the most expensive and the slowest.
pub const VIDEO: &str = "video";

/// Deadline for a direct secondary-service call (transcription, video).
/// Model checks run under the agent's own task deadline instead. These
/// clients have no request timeout of their own, so without it a stalled
/// provider would hang the command.
const SERVICE_DEADLINE: Duration = Duration::from_secs(120);

/// A short, public, non-GAIA video: "Me at the zoo", the first YouTube
/// upload (2005), 19 seconds.
const PUBLIC_VIDEO: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw";

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The provider answered with the expected shape and content.
    Passed,
    /// The provider answered, but the content did not match the expectation.
    Responded,
    Failed,
    /// Not run: the provider is not configured (unverified).
    NotConfigured,
    /// Not run: a paid check without a spending envelope, or the envelope
    /// is used up.
    SkippedNoBudget,
}

#[derive(Clone, Debug, Serialize)]
pub struct SmokeReport {
    pub capability: String,
    pub provider: String,
    pub required_configuration: String,
    pub credentials_present: bool,
    pub paid: bool,
    pub expected: String,
    pub outcome: Outcome,
    pub detail: String,
    pub duration_ms: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Estimated USD (list prices or configured per-call estimates).
    pub estimated_cost_usd: Option<f64>,
    pub limitations: String,
    /// Model checks: the protocol, normalized endpoint and remote model id
    /// that were exercised (never a credential).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_model_id: Option<String>,
    /// The tool round-trip check's step-by-step evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<RoundTrip>,
}

/// The attachment the tool round-trip check reads.
const CHALLENGE_FILE: &str = "smoke-challenge.txt";

/// A random, non-secret verification code, e.g. `SMK-7Q2X9LP4DK`.
fn challenge_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let random: [u8; 10] = rand::random();
    let suffix: String = random
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(*byte) % ALPHABET.len()]))
        .collect();
    format!("SMK-{suffix}")
}

fn challenge_text(code: &str) -> String {
    format!(
        "Synthetic file generated for a gaia-agent smoke check. It is not a credential.\n\
         Verification code: {code}\n"
    )
}

/// Codes compare without case or separators, so `smk-7q2x...` matches.
fn same_code(answer: &str, code: &str) -> bool {
    let normalize = |text: &str| -> String {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_uppercase())
            .collect()
    };
    !answer.trim().is_empty() && normalize(answer) == normalize(code)
}

/// Evidence that a tool round trip really happened, read from the trace
/// the governor records: every step must be present, in order.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RoundTrip {
    /// The model's response contained a typed call to the tool.
    pub tool_call_received: bool,
    /// The call was dispatched and the tool succeeded.
    pub tool_execution_succeeded: bool,
    /// The successful result carried the challenge value.
    pub tool_result_returned: bool,
    /// The model answered again after that result (a further request with
    /// the result in its conversation).
    pub subsequent_model_request: bool,
    pub expected_answer_matched: bool,
    pub usage_complete: bool,
}

impl RoundTrip {
    pub fn of(
        trace: &[TraceEvent],
        tool: &str,
        challenge: &str,
        answer: Option<&str>,
        usage_complete: bool,
    ) -> Self {
        let call_received = trace.iter().position(|event| {
            matches!(event, TraceEvent::ModelCall { tool_calls, .. } if tool_calls.iter().any(|name| name == tool))
        });
        let dispatched = call_received.and_then(|start| {
            trace[start..]
                .iter()
                .position(
                    |event| matches!(event, TraceEvent::ToolCall { name, .. } if name == tool),
                )
                .map(|offset| start + offset)
        });
        let succeeded = dispatched.and_then(|start| {
            trace[start..]
                .iter()
                .position(|event| {
                    matches!(event, TraceEvent::ToolResult { name, ok: true, .. } if name == tool)
                })
                .map(|offset| start + offset)
        });
        let returned = succeeded.filter(|index| {
            matches!(&trace[*index], TraceEvent::ToolResult { output, .. } if output.contains(challenge))
        });
        let subsequent = returned.is_some_and(|index| {
            trace[index + 1..]
                .iter()
                .any(|event| matches!(event, TraceEvent::ModelCall { .. }))
        });
        Self {
            tool_call_received: call_received.is_some(),
            tool_execution_succeeded: succeeded.is_some(),
            tool_result_returned: returned.is_some(),
            subsequent_model_request: subsequent,
            expected_answer_matched: answer.is_some_and(|answer| same_code(answer, challenge)),
            usage_complete,
        }
    }

    pub fn passed(&self) -> bool {
        self.missing().is_empty()
    }

    /// The steps that were not observed.
    pub fn missing(&self) -> Vec<&'static str> {
        [
            (self.tool_call_received, "no typed tool call"),
            (self.tool_execution_succeeded, "the tool did not succeed"),
            (
                self.tool_result_returned,
                "no tool result with the challenge",
            ),
            (
                self.subsequent_model_request,
                "no model request after the tool result",
            ),
            (self.expected_answer_matched, "wrong answer"),
            (self.usage_complete, "usage incomplete"),
        ]
        .into_iter()
        .filter_map(|(seen, label)| (!seen).then_some(label))
        .collect()
    }
}

struct Check<'a> {
    app: &'a App,
    budget_left: Option<f64>,
}

fn report(
    capability: &str,
    provider: String,
    configuration: &str,
    paid: bool,
    expected: &str,
) -> SmokeReport {
    SmokeReport {
        capability: capability.to_owned(),
        provider,
        required_configuration: configuration.to_owned(),
        credentials_present: true,
        paid,
        expected: expected.to_owned(),
        outcome: Outcome::Failed,
        detail: String::new(),
        duration_ms: 0,
        input_tokens: None,
        output_tokens: None,
        estimated_cost_usd: Some(0.0),
        limitations: String::new(),
        evidence: None,
        protocol: None,
        endpoint: None,
        remote_model_id: None,
    }
}

fn clip(text: &str) -> String {
    tools::text::truncate(text, 300)
}

impl Check<'_> {
    /// Limits for one model-driven check: small, and capped at what is left
    /// of the envelope.
    fn model_limits(&self, cap: f64) -> Limits {
        Limits {
            max_turns: 4,
            max_model_calls: 4,
            max_tool_calls: 3,
            max_tokens_per_task: 40_000,
            max_search_calls: 0,
            max_transcriptions: 0,
            max_video_calls: 0,
            max_cost_usd_per_task: Some(cap),
            max_cost_usd_per_run: None,
            task_timeout: Duration::from_secs(120),
            task_retries: 0,
            ..self.app.config.limits.clone()
        }
    }

    fn agent(&self, cap: f64) -> anyhow::Result<GaiaAgent> {
        let model = ModelHandle::connect(&self.app.config.model)?;
        let mut services = self.app.services.clone();
        services.limits = self.model_limits(cap);
        Ok(GaiaAgent::new(
            model,
            self.app.config.model.clone(),
            services,
            self.app.redactor.clone(),
        ))
    }

    fn charge(&mut self, cost: Option<f64>) {
        if let (Some(left), Some(cost)) = (self.budget_left.as_mut(), cost) {
            *left -= cost;
        }
    }

    /// The envelope left for a paid check, or why it cannot run.
    fn envelope(&self, out: &mut SmokeReport) -> Option<f64> {
        match self.budget_left {
            Some(left) if left > 0.0 => Some(left),
            Some(_) => {
                out.outcome = Outcome::SkippedNoBudget;
                out.detail = "the --max-cost-usd envelope is used up".to_owned();
                None
            }
            None => {
                out.outcome = Outcome::SkippedNoBudget;
                out.detail =
                    "paid check: pass --max-cost-usd to authorise a spending envelope".to_owned();
                None
            }
        }
    }

    fn model_provider(&self) -> String {
        self.app.config.model.reference.clone()
    }

    fn model_key(&self) -> (bool, String) {
        let model = &self.app.config.model;
        (model.has_credential(), model.credential_source())
    }

    /// Record which protocol, endpoint and remote model a model check uses.
    fn transport(&self, out: &mut SmokeReport) {
        let model = &self.app.config.model;
        match &model.endpoint {
            Some(endpoint) => {
                out.protocol = Some(endpoint.protocol.to_string());
                out.endpoint = Some(endpoint.root.endpoint(endpoint.protocol));
                out.remote_model_id = Some(endpoint.remote_model_id.clone());
            }
            None => {
                out.protocol = Some("catalog".to_owned());
                out.remote_model_id = Some(model.catalog_model_id().to_owned());
            }
        }
    }

    fn from_task(out: &mut SmokeReport, result: &TaskResult, pass: impl Fn(&str) -> bool) {
        out.input_tokens = Some(result.input_tokens);
        out.output_tokens = Some(result.output_tokens);
        out.estimated_cost_usd = Some(result.accounting.charged_usd());
        out.duration_ms = result.duration_ms;
        let answer = result.answer.clone().unwrap_or_default();
        out.outcome = match (&result.answer, &result.error) {
            (Some(answer), _) if pass(answer) => Outcome::Passed,
            (Some(_), _) => Outcome::Responded,
            (None, _) => Outcome::Failed,
        };
        // Usage drives every estimate and budget: a provider that answers
        // without reporting it has not passed.
        if out.outcome == Outcome::Passed && !result.accounting.complete {
            out.outcome = Outcome::Responded;
        }
        out.detail = format!(
            "status {:?}; answer `{}`; {} model request(s){}{}",
            result.status,
            clip(&answer),
            result.accounting.model_requests,
            if result.accounting.complete {
                ""
            } else {
                "; usage incomplete"
            },
            result
                .error
                .as_deref()
                .map(|error| format!("; {}", clip(error)))
                .unwrap_or_default()
        );
    }

    async fn model_check(
        &mut self,
        capability: &str,
        expected: &str,
        question: &str,
        attachment: Option<Attachment>,
        pass: impl Fn(&str) -> bool,
        inspect: impl FnOnce(&TaskResult, &mut SmokeReport),
    ) -> SmokeReport {
        let (present, key) = self.model_key();
        let mut out = report(capability, self.model_provider(), &key, true, expected);
        self.transport(&mut out);
        out.credentials_present = present;
        if !present {
            out.outcome = Outcome::NotConfigured;
            out.detail = format!("no model credential: {key}");
            out.estimated_cost_usd = None;
            return out;
        }
        let Some(cap) = self.envelope(&mut out) else {
            return out;
        };
        let agent = match self.agent(cap) {
            Ok(agent) => agent,
            Err(error) => {
                out.detail = format!("{error:#}");
                return out;
            }
        };
        let question = Question {
            task_id: format!("smoke-{capability}"),
            question: question.to_owned(),
            level: None,
            file_name: attachment
                .as_ref()
                .map(|attachment| attachment.file_name.clone())
                .unwrap_or_default(),
        };
        let result = agent.solve(&question, attachment).await;
        Self::from_task(&mut out, &result, pass);
        inspect(&result, &mut out);
        self.charge(out.estimated_cost_usd);
        out
    }

    async fn run(&mut self, capability: &str) -> SmokeReport {
        let started = Instant::now();
        let mut out = match capability {
            "calculator" => offline_calculator(),
            "chess" => offline_chess(),
            "document" => offline_document().await,
            "python" => self.python().await,
            "web-fetch" => self.web_fetch().await,
            "wikipedia" => self.wikipedia().await,
            "completion" => {
                self.model_check(
                    "completion",
                    "a final answer line `FINAL ANSWER: ready`",
                    "This is a connectivity check. Do not use any tool. Reply with the single word ready.",
                    None,
                    |answer| answer.eq_ignore_ascii_case("ready"),
                    |_, _| {},
                )
                .await
            }
            "tool-calling" => {
                // A fresh, unpredictable, non-secret code the model can only
                // learn through a tool round trip (GW-P2-02).
                let code = challenge_code();
                let attachment = Attachment {
                    file_name: CHALLENGE_FILE.to_owned(),
                    content_type: Some("text/plain".to_owned()),
                    bytes: bytes::Bytes::from(challenge_text(&code)),
                };
                let expected = code.clone();
                self.model_check(
                    "tool-calling",
                    "a typed read_attachment call, its successful result returned to the model, a further model request, then the file's random verification code as the answer, with usage reported",
                    "This is a tool round-trip check. The attached file contains a randomly generated verification code that you cannot know without reading the file. Use the read_attachment tool to read it, then give the verification code, exactly as written, as your final answer.",
                    Some(attachment),
                    move |answer| same_code(answer, &expected),
                    move |result, out| {
                        let evidence = RoundTrip::of(
                            &result.trace,
                            "read_attachment",
                            &code,
                            result.answer.as_deref(),
                            result.accounting.complete,
                        );
                        if out.outcome == Outcome::Passed && !evidence.passed() {
                            out.outcome = Outcome::Responded;
                        }
                        if !evidence.passed() {
                            out.detail.push_str(&format!("; round trip incomplete: {}", evidence.missing().join(", ")));
                        }
                        out.evidence = Some(evidence);
                    },
                )
                .await
            }
            "vision" => {
                let images = ModelHandle::connect(&self.app.config.model)
                    .map(|model| model.profile.images);
                if !images.as_ref().is_ok_and(|images| images.value == Some(true)) {
                    let mut out = report("vision", self.model_provider(), "an image-capable model (AGENT_MODEL_SUPPORTS_IMAGES)", true, "the colour of a square");
                    self.transport(&mut out);
                    out.outcome = Outcome::NotConfigured;
                    out.estimated_cost_usd = None;
                    out.detail = match images {
                        Ok(images) if images.value == Some(false) => format!("the model does not accept images ({})", images.source),
                        Ok(_) => "image support is unknown: images are never sent on a guess; set AGENT_MODEL_SUPPORTS_IMAGES=true to test it".to_owned(),
                        Err(error) => format!("{error:#}"),
                    };
                    return out;
                }
                let image = Attachment {
                    file_name: "smoke-square.png".to_owned(),
                    content_type: Some("image/png".to_owned()),
                    bytes: bytes::Bytes::from(red_square_png()),
                };
                self.model_check(
                    "vision",
                    "`FINAL ANSWER: red` for a generated image of a red square",
                    "This is an image check. The attached image shows one large coloured square on a white background. What colour is the square? Answer with one lowercase word.",
                    Some(image),
                    |answer| answer.eq_ignore_ascii_case("red"),
                    |_, _| {},
                )
                .await
            }
            "search" => self.search().await,
            "transcription" => self.transcription().await,
            VIDEO => self.video().await,
            other => {
                let mut out = report(other, String::new(), "", false, "");
                out.detail = format!(
                    "unknown capability; choose from {}, {VIDEO} or all",
                    CAPABILITIES.join(", ")
                );
                out
            }
        };
        if out.duration_ms == 0 {
            out.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        }
        out
    }

    async fn python(&self) -> SmokeReport {
        let mut out = report(
            "python",
            "CPython 3.12 (WASI) in wasmtime".to_owned(),
            "vendor/python-3.12.0.wasm (scripts/fetch-python-wasm.sh)",
            false,
            "stdout `5050`",
        );
        out.limitations = "local sandbox; no network".to_owned();
        let Some(sandbox) = &self.app.services.python else {
            out.outcome = Outcome::NotConfigured;
            out.credentials_present = false;
            out.detail = "the Python sandbox is not loaded".to_owned();
            return out;
        };
        match sandbox.run("print(sum(range(101)))", None).await {
            Ok(outcome) if outcome.stdout.trim() == "5050" => {
                out.outcome = Outcome::Passed;
                out.detail = "printed 5050".to_owned();
            }
            Ok(outcome) => {
                out.outcome = Outcome::Responded;
                out.detail = format!(
                    "stdout `{}` stderr `{}`",
                    clip(&outcome.stdout),
                    clip(&outcome.stderr)
                );
            }
            Err(error) => out.detail = error.to_string(),
        }
        out
    }

    fn task(&self) -> Arc<TaskContext> {
        let ledger = TaskLedger::new(
            crate::agent::budget::CostModel::new(None, &self.app.config.limits),
            &self.app.config.limits,
        );
        Arc::new(TaskContext::new(
            "smoke check",
            None,
            Arc::new(ledger),
            None,
        ))
    }

    async fn web_fetch(&self) -> SmokeReport {
        let mut out = report(
            "web-fetch",
            "SafeHttp (public internet)".to_owned(),
            "none",
            false,
            "the text of https://example.com/ containing `Example Domain`",
        );
        out.limitations = "network access only; no provider cost".to_owned();
        let tool = tools::web::FetchUrl {
            http: self.app.services.http.clone(),
            pages: self.task(),
            max_chars: 2_000,
        };
        let args = tools::web::FetchUrlArgs {
            url: "https://example.com/".to_owned(),
            offset: None,
            find: None,
        };
        match tool.call(&mut ToolContext::new(), args).await {
            Ok(output) => {
                let text = output.render();
                out.outcome = if text.contains("Example Domain") {
                    Outcome::Passed
                } else {
                    Outcome::Responded
                };
                out.detail = clip(&text);
            }
            Err(error) => out.detail = error.to_string(),
        }
        out
    }

    async fn wikipedia(&self) -> SmokeReport {
        let mut out = report(
            "wikipedia",
            "Wikipedia (MediaWiki API, public)".to_owned(),
            "none",
            false,
            "the `Rust (programming language)` article as of 2020-01-01, a historical revision",
        );
        out.limitations = "network access only; no provider cost".to_owned();
        let tool = tools::wikipedia::Wikipedia {
            http: self.app.services.http.clone(),
            pages: self.task(),
            max_chars: 2_000,
        };
        let args = tools::wikipedia::WikipediaArgs {
            action: tools::wikipedia::WikiAction::Page,
            query: "Rust (programming language)".to_owned(),
            as_of: Some("2020-01-01".to_owned()),
            lang: None,
            offset: None,
            find: None,
        };
        match tool.call(&mut ToolContext::new(), args).await {
            Ok(output) => {
                let text = output.render();
                out.outcome = if text.contains("2019") || text.contains("revision") {
                    Outcome::Passed
                } else {
                    Outcome::Responded
                };
                out.detail = clip(&text);
            }
            Err(error) => out.detail = error.to_string(),
        }
        out
    }

    /// A secondary paid service: priced per call by the operator.
    fn secondary(&self, out: &mut SmokeReport, service: Service) -> Option<f64> {
        let limits = &self.app.config.limits;
        let price = match service {
            Service::Search => limits.service_prices.search,
            Service::Transcription => limits.service_prices.transcription,
            Service::Video => limits.service_prices.video,
        };
        let left = self.envelope(out)?;
        match price {
            Some(price) if price > left => {
                out.outcome = Outcome::SkippedNoBudget;
                out.detail = format!(
                    "the configured per-call estimate (${price}) exceeds the envelope left (${left:.3})"
                );
                None
            }
            Some(price) => Some(price),
            None => {
                out.outcome = Outcome::SkippedNoBudget;
                out.detail = "no per-call price is configured for this service; set it (your estimate) before a paid check".to_owned();
                None
            }
        }
    }

    async fn search(&mut self) -> SmokeReport {
        let Some(search) = self.app.services.search.clone() else {
            let mut out = report(
                "search",
                "none".to_owned(),
                "TAVILY_API_KEY or BRAVE_SEARCH_API_KEY",
                true,
                "results for `Rust programming language`",
            );
            out.outcome = Outcome::NotConfigured;
            out.credentials_present = false;
            out.estimated_cost_usd = None;
            out.detail = "web search is not configured".to_owned();
            return out;
        };
        let mut out = report(
            "search",
            search.provider().to_string(),
            "TAVILY_API_KEY or BRAVE_SEARCH_API_KEY, SEARCH_COST_USD_PER_CALL",
            true,
            "results for `Rust programming language`, filtered by the integrity policy",
        );
        let Some(price) = self.secondary(&mut out, Service::Search) else {
            out.estimated_cost_usd = None;
            return out;
        };
        let tool = tools::web::WebSearch {
            search,
            policy: self.app.services.http.policy().clone(),
            task: {
                let limits = Limits {
                    max_cost_usd_per_task: None,
                    max_search_calls: 1,
                    ..self.app.config.limits.clone()
                };
                let ledger =
                    TaskLedger::new(crate::agent::budget::CostModel::new(None, &limits), &limits);
                Arc::new(TaskContext::new(
                    "smoke check",
                    None,
                    Arc::new(ledger),
                    None,
                ))
            },
        };
        let args = tools::web::WebSearchArgs {
            query: "Rust programming language".to_owned(),
            max_results: Some(3),
        };
        out.estimated_cost_usd = Some(price);
        self.charge(Some(price));
        match tool.call(&mut ToolContext::new(), args).await {
            Ok(output) => {
                out.outcome = if output.results.is_empty() {
                    Outcome::Responded
                } else {
                    Outcome::Passed
                };
                out.detail = format!(
                    "{} result(s), {} withheld by policy; first: {}",
                    output.results.len(),
                    output.withheld_by_policy,
                    output
                        .results
                        .first()
                        .map(|hit| hit.url.clone())
                        .unwrap_or_default()
                );
            }
            Err(error) => out.detail = error.to_string(),
        }
        out.limitations = "cost is your per-call estimate, not an invoice".to_owned();
        out
    }

    async fn transcription(&mut self) -> SmokeReport {
        let Some(transcriber) = self.app.services.transcriber.clone() else {
            let mut out = report(
                "transcription",
                "none".to_owned(),
                "OPENAI_API_KEY or GROQ_API_KEY",
                true,
                "a transcription response",
            );
            out.outcome = Outcome::NotConfigured;
            out.credentials_present = false;
            out.estimated_cost_usd = None;
            out.detail = "audio transcription is not configured".to_owned();
            return out;
        };
        let mut out = report(
            "transcription",
            transcriber.describe(),
            "OPENAI_API_KEY or GROQ_API_KEY, TRANSCRIPTION_COST_USD_PER_CALL",
            true,
            "a successful transcription response for a generated one-second tone",
        );
        out.limitations = "a tone has no speech: this verifies authentication, upload and the response shape, not transcription accuracy".to_owned();
        let Some(price) = self.secondary(&mut out, Service::Transcription) else {
            out.estimated_cost_usd = None;
            return out;
        };
        out.estimated_cost_usd = Some(price);
        self.charge(Some(price));
        match tokio::time::timeout(
            SERVICE_DEADLINE,
            transcriber.transcribe(tone_wav(), "smoke-tone.wav"),
        )
        .await
        .unwrap_or_else(|_| Err(deadline_exceeded()))
        {
            Ok(text) => {
                out.outcome = Outcome::Passed;
                out.detail = format!("response text: `{}`", clip(&text));
            }
            Err(error) => out.detail = error.to_string(),
        }
        out
    }

    async fn video(&mut self) -> SmokeReport {
        let Some(analyzer) = self.app.services.video.clone() else {
            let mut out = report(
                VIDEO,
                "none".to_owned(),
                "GEMINI_API_KEY",
                true,
                "an answer about a public video",
            );
            out.outcome = Outcome::NotConfigured;
            out.credentials_present = false;
            out.estimated_cost_usd = None;
            out.detail = "video analysis is not configured".to_owned();
            return out;
        };
        let mut out = report(
            VIDEO,
            format!("gemini/{}", analyzer.model()),
            "GEMINI_API_KEY, VIDEO_COST_USD_PER_CALL",
            true,
            "an answer mentioning elephants for the public 2005 video `Me at the zoo`",
        );
        out.limitations =
            "content check is a keyword match; the answer is a model's description".to_owned();
        let Some(price) = self.secondary(&mut out, Service::Video) else {
            out.estimated_cost_usd = None;
            return out;
        };
        out.estimated_cost_usd = Some(price);
        self.charge(Some(price));
        match tokio::time::timeout(
            SERVICE_DEADLINE,
            analyzer.ask(
                PUBLIC_VIDEO,
                "Which animals can be seen in this video? Answer in one short sentence.",
            ),
        )
        .await
        .unwrap_or_else(|_| Err(deadline_exceeded()))
        {
            Ok(answer) => {
                out.outcome = if answer.to_lowercase().contains("elephant") {
                    Outcome::Passed
                } else {
                    Outcome::Responded
                };
                out.detail = clip(&answer);
            }
            Err(error) => out.detail = error.to_string(),
        }
        out
    }
}

/// A timed-out paid call: its estimated cost stays charged (it may have
/// been billed).
fn deadline_exceeded() -> crate::tools::ToolError {
    crate::tools::ToolError::Unavailable(format!(
        "no response within {}s; the call may still have been billed",
        SERVICE_DEADLINE.as_secs()
    ))
}

fn offline_calculator() -> SmokeReport {
    let mut out = report(
        "calculator",
        "local".to_owned(),
        "none",
        false,
        "`391` and `3.5`",
    );
    match (
        tools::calculator::evaluate("17 * 23"),
        tools::calculator::evaluate("7 / 2"),
    ) {
        (Ok(product), Ok(quotient)) if product == "391" && quotient == "3.5" => {
            out.outcome = Outcome::Passed;
            out.detail = format!("17 * 23 = {product}; 7 / 2 = {quotient}");
        }
        other => out.detail = format!("{other:?}"),
    }
    out
}

fn offline_chess() -> SmokeReport {
    let mut out = report(
        "chess",
        "local (cozy-chess)".to_owned(),
        "none",
        false,
        "`Qh4#` as the only mate in one",
    );
    match tools::chess::analyse("rnbqkbnr/pppp1ppp/8/4p3/6P1/5P2/PPPPP2P/RNBQKBNR b KQkq - 0 2") {
        Ok(output) if output.mate_in_1 == ["Qh4#"] => {
            out.outcome = Outcome::Passed;
            out.detail = format!(
                "{} legal moves; mate in one: Qh4#",
                output.legal_moves.len()
            );
        }
        other => out.detail = format!("{other:?}"),
    }
    out
}

async fn offline_document() -> SmokeReport {
    let mut out = report(
        "document",
        "local attachment pipeline".to_owned(),
        "none",
        false,
        "a generated CSV read as text with all rows",
    );
    out.limitations = "CSV and plain text only; spreadsheets, PDF and Office files are covered by the offline test suite".to_owned();
    let csv = "item,quantity,price\napple,3,0.50\nbread,1,2.25\ncheese,2,4.10\n";
    let kind = attachments::detect("smoke.csv", Some("text/csv"), csv.as_bytes());
    match attachments::extract_text(kind, bytes::Bytes::from_static(csv.as_bytes())).await {
        Ok(text) if kind == FileKind::Csv && text.contains("cheese") && text.contains("4.10") => {
            out.outcome = Outcome::Passed;
            out.detail = format!("detected {kind:?}; {} characters of text", text.len());
        }
        Ok(text) => {
            out.outcome = Outcome::Responded;
            out.detail = format!("detected {kind:?}: {}", clip(&text));
        }
        Err(error) => out.detail = error.to_string(),
    }
    out
}

/// A 64x64 RGB PNG: a red square on white. Uncompressed (stored deflate
/// blocks), so no image or compression crate is needed.
pub fn red_square_png() -> Vec<u8> {
    const SIZE: usize = 64;
    let mut raw = Vec::with_capacity(SIZE * (1 + SIZE * 3));
    for y in 0..SIZE {
        raw.push(0); // filter: none
        for x in 0..SIZE {
            let inside = (16..48).contains(&x) && (16..48).contains(&y);
            raw.extend_from_slice(if inside {
                &[220, 20, 20]
            } else {
                &[255, 255, 255]
            });
        }
    }
    let mut zlib = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (index, chunk) in chunks.iter().enumerate() {
        zlib.push(u8::from(index + 1 == chunks.len()));
        let length = u16::try_from(chunk.len()).unwrap_or(u16::MAX);
        zlib.extend_from_slice(&length.to_le_bytes());
        zlib.extend_from_slice(&(!length).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &raw {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        png.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        png.extend_from_slice(&body);
        png.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut header = Vec::new();
    header.extend_from_slice(&(SIZE as u32).to_be_bytes());
    header.extend_from_slice(&(SIZE as u32).to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &zlib);
    chunk(b"IEND", &[]);
    png
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// One second of a 440 Hz tone, 16 kHz mono 16-bit PCM WAV.
pub fn tone_wav() -> Vec<u8> {
    const RATE: u32 = 16_000;
    let samples: Vec<i16> = (0..RATE)
        .map(|n| {
            let phase = 2.0 * std::f64::consts::PI * 440.0 * f64::from(n) / f64::from(RATE);
            (phase.sin() * 8_000.0) as i16
        })
        .collect();
    let data_len = u32::try_from(samples.len() * 2).unwrap_or(0);
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

/// Run the requested checks, print a report, and save it under
/// `DATA_DIR/smoke/`. `capabilities` may contain `all` (every capability
/// except video, which must be named).
pub async fn run(
    app: &App,
    capabilities: &[String],
    max_cost_usd: Option<f64>,
    json: bool,
) -> anyhow::Result<Vec<SmokeReport>> {
    let mut check = Check {
        app,
        budget_left: max_cost_usd,
    };
    let reports = check_all(&mut check, capabilities, json).await;
    persist(app, &reports, max_cost_usd, json)?;
    Ok(reports)
}

/// Whether `reports` satisfy strict mode: every requested check passed. A
/// missing credential, a skipped paid check and an unexpected answer all
/// fail it.
pub fn strict_failures(reports: &[SmokeReport]) -> Vec<String> {
    reports
        .iter()
        .filter(|report| report.outcome != Outcome::Passed)
        .map(|report| format!("{} ({:?})", report.capability, report.outcome))
        .collect()
}

async fn check_all(check: &mut Check<'_>, capabilities: &[String], json: bool) -> Vec<SmokeReport> {
    let mut selected: Vec<String> = Vec::new();
    for capability in capabilities {
        if capability == "all" {
            selected.extend(CAPABILITIES.iter().map(|name| (*name).to_owned()));
        } else {
            selected.push(capability.clone());
        }
    }
    let mut seen = std::collections::HashSet::new();
    selected.retain(|capability| seen.insert(capability.clone()));
    let mut reports = Vec::new();
    for capability in &selected {
        let report = redacted(&check.app.redactor, check.run(capability).await);
        if !json {
            print_report(&report);
        }
        reports.push(report);
    }
    reports
}

/// Every free-text field passed through the redactor, so no report printed
/// or saved can carry a credential an error message echoed.
fn redacted(redactor: &crate::redact::Redactor, mut report: SmokeReport) -> SmokeReport {
    for field in [
        &mut report.provider,
        &mut report.required_configuration,
        &mut report.expected,
        &mut report.detail,
        &mut report.limitations,
    ] {
        *field = redactor.redact(field);
    }
    for field in [&mut report.endpoint, &mut report.remote_model_id] {
        if let Some(value) = field.as_mut() {
            *value = redactor.redact(value);
        }
    }
    report
}

fn persist(
    app: &App,
    reports: &[SmokeReport],
    max_cost_usd: Option<f64>,
    json: bool,
) -> anyhow::Result<()> {
    let total: f64 = reports
        .iter()
        .filter_map(|report| report.estimated_cost_usd)
        .sum();
    let directory = app.config.data_dir.join("smoke");
    std::fs::create_dir_all(&directory)?;
    // Millisecond time plus a random suffix, created exclusively: rapid
    // consecutive runs (one per protocol) never overwrite each other.
    let path = directory.join(format!(
        "{}-{:08x}.json",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ"),
        rand::random::<u32>()
    ));
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(&serde_json::to_vec_pretty(reports)?)?;
        file.sync_all()?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(reports)?);
    } else {
        println!(
            "\nEstimated spend: ${total:.4} (list prices and your per-call estimates; not an invoice)"
        );
        if let Some(envelope) = max_cost_usd {
            println!("Envelope: ${envelope:.2}");
        }
        println!("Report saved to {}", path.display());
    }
    std::io::stdout().flush().ok();
    Ok(())
}

fn print_report(report: &SmokeReport) {
    let mark = match report.outcome {
        Outcome::Passed => "✓",
        Outcome::Responded => "~",
        Outcome::Failed => "✗",
        Outcome::NotConfigured => "-",
        Outcome::SkippedNoBudget => "$",
    };
    println!("{mark} {:<14} {:?}", report.capability, report.outcome);
    println!("    provider:      {}", report.provider);
    if let Some(protocol) = &report.protocol {
        println!(
            "    transport:     {protocol}{}{}",
            report
                .endpoint
                .as_deref()
                .map(|endpoint| format!(" at {endpoint}"))
                .unwrap_or_default(),
            report
                .remote_model_id
                .as_deref()
                .map(|id| format!(", model `{id}`"))
                .unwrap_or_default()
        );
    }
    println!(
        "    configuration: {} (credentials present: {})",
        report.required_configuration, report.credentials_present
    );
    println!("    expected:      {}", report.expected);
    println!("    result:        {}", report.detail);
    let tokens = match (report.input_tokens, report.output_tokens) {
        (Some(input), Some(output)) => format!("{input} in / {output} out"),
        _ => "n/a".to_owned(),
    };
    let cost = report
        .estimated_cost_usd
        .map_or_else(|| "unknown".to_owned(), |cost| format!("${cost:.4}"));
    println!(
        "    duration:      {} ms; tokens: {tokens}; estimated cost: {cost}",
        report.duration_ms
    );
    if let Some(evidence) = &report.evidence {
        let yes = |seen: bool| if seen { "yes" } else { "NO" };
        println!(
            "    tool call received:        {}",
            yes(evidence.tool_call_received)
        );
        println!(
            "    tool execution successful: {}",
            yes(evidence.tool_execution_succeeded)
        );
        println!(
            "    tool result returned:      {}",
            yes(evidence.tool_result_returned)
        );
        println!(
            "    subsequent model request:  {}",
            yes(evidence.subsequent_model_request)
        );
        println!(
            "    expected answer matched:   {}",
            yes(evidence.expected_answer_matched)
        );
        println!(
            "    usage complete:            {}",
            yes(evidence.usage_complete)
        );
    }
    if !report.limitations.is_empty() {
        println!("    limitations:   {}", report.limitations);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generated_png_is_detected_as_an_image() {
        let png = red_square_png();
        assert_eq!(attachments::image_media_type(&png), Some("image/png"));
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(crc32(b"IEND"), 0xae42_6082, "the standard IEND chunk CRC");
    }

    #[test]
    fn the_generated_wav_is_detected_as_audio() {
        let wav = tone_wav();
        assert_eq!(wav.len(), 44 + 32_000);
        assert_eq!(attachments::detect("x.wav", None, &wav), FileKind::Audio);
    }

    const CODE: &str = "SMK-7Q2X9LP4DK";

    fn model_call(tool_calls: &[&str]) -> TraceEvent {
        TraceEvent::ModelCall {
            at_ms: 0,
            turn: 0,
            input_tokens: Some(10),
            output_tokens: Some(5),
            text: None,
            tool_calls: tool_calls.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn tool_call() -> TraceEvent {
        TraceEvent::ToolCall {
            at_ms: 0,
            turn: 0,
            name: "read_attachment".to_owned(),
            args: "{}".to_owned(),
        }
    }

    fn tool_result(ok: bool, output: &str) -> TraceEvent {
        TraceEvent::ToolResult {
            at_ms: 0,
            turn: 0,
            name: "read_attachment".to_owned(),
            ok,
            output: output.to_owned(),
        }
    }

    fn evidence(trace: &[TraceEvent], answer: Option<&str>, usage: bool) -> RoundTrip {
        RoundTrip::of(trace, "read_attachment", CODE, answer, usage)
    }

    fn full_trace() -> Vec<TraceEvent> {
        vec![
            model_call(&["read_attachment"]),
            tool_call(),
            tool_result(true, &format!("Verification code: {CODE}")),
            model_call(&[]),
        ]
    }

    #[test]
    fn a_complete_round_trip_passes() {
        let round_trip = evidence(&full_trace(), Some("smk-7q2x9lp4dk"), true);
        assert!(round_trip.passed(), "{:?}", round_trip.missing());
    }

    #[test]
    fn superficial_successes_do_not_pass() {
        // The right answer without any tool call.
        let none = evidence(&[model_call(&[])], Some(CODE), true);
        assert!(!none.tool_call_received && !none.passed());
        // A call whose execution failed.
        let failed = evidence(
            &[
                model_call(&["read_attachment"]),
                tool_call(),
                tool_result(false, "invalid arguments"),
                model_call(&[]),
            ],
            Some(CODE),
            true,
        );
        assert!(!failed.tool_execution_succeeded && !failed.passed());
        // A call denied by policy (recorded as PolicyDenied, not a result).
        let denied = evidence(
            &[
                model_call(&["read_attachment"]),
                tool_call(),
                TraceEvent::PolicyDenied {
                    at_ms: 0,
                    turn: 0,
                    name: "read_attachment".to_owned(),
                    reason: "refused".to_owned(),
                },
                model_call(&[]),
            ],
            Some(CODE),
            true,
        );
        assert!(!denied.passed());
        // A result, but no model request after it.
        let mut trace = full_trace();
        trace.pop();
        let unanswered = evidence(&trace, Some(CODE), true);
        assert!(!unanswered.subsequent_model_request && !unanswered.passed());
        // A result that did not carry the challenge.
        let mut trace = full_trace();
        trace[2] = tool_result(true, "an unrelated file");
        assert!(!evidence(&trace, Some(CODE), true).tool_result_returned);
        // A wrong answer.
        let wrong = evidence(&full_trace(), Some("SMK-AAAAAAAAAA"), true);
        assert!(!wrong.expected_answer_matched && !wrong.passed());
        assert!(!evidence(&full_trace(), Some(""), true).passed());
        // Usage incomplete.
        let usage = evidence(&full_trace(), Some(CODE), false);
        assert_eq!(usage.missing(), ["usage incomplete"]);
    }

    #[test]
    fn challenge_codes_are_fresh_and_readable() {
        let (a, b) = (challenge_code(), challenge_code());
        assert_ne!(a, b);
        assert!(a.starts_with("SMK-") && a.len() == 14);
        assert!(challenge_text(&a).contains(&a));
        assert!(!crate::redact::Redactor::default().contains_protected(&challenge_text(&a)));
    }

    #[tokio::test]
    async fn offline_checks_pass_without_credentials() {
        assert_eq!(offline_calculator().outcome, Outcome::Passed);
        assert_eq!(offline_chess().outcome, Outcome::Passed);
        assert_eq!(offline_document().await.outcome, Outcome::Passed);
    }
}
