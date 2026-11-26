//! Page handlers. Templates live in `templates/` and are compiled by Askama,
//! which HTML-escapes every interpolated value: untrusted text (questions,
//! model output, tool output) cannot inject markup.

use std::sync::{Arc, Mutex};

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::{Form, Json};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use tower_sessions::Session;

use super::auth::{self, User};
use super::{AppError, Job, JobProgress, SharedState, index_questions};
use crate::agent::governor::TraceEvent;
use crate::agent::{TaskResult, TaskStatus};
use crate::config::AuthMode;
use crate::eval::runner::{Progress, ProgressSink};
use crate::eval::store::{RunManifest, RunStatus};
use crate::eval::{submission, summarize};
use crate::gaia::Question;

/// Values every page needs.
pub struct Layout {
    pub user: Option<String>,
    pub is_admin: bool,
    pub csrf: String,
    pub login_available: bool,
    pub local_dev: bool,
}

async fn layout(state: &SharedState, session: &Session) -> (Layout, Option<User>) {
    let config = &state.app.config.web;
    let user = auth::current_user(&config.auth, session).await;
    let is_admin = user
        .as_ref()
        .is_some_and(|user| auth::is_admin(config, user));
    let layout = Layout {
        user: user.as_ref().map(|user| user.username.clone()),
        is_admin,
        csrf: auth::csrf_token(session).await,
        login_available: state.oidc.is_some(),
        local_dev: matches!(config.auth, AuthMode::LocalDev { .. }),
    };
    (layout, user)
}

/// Require a signed-in administrator; for POSTs also a valid CSRF token.
async fn require_admin(
    state: &SharedState,
    session: &Session,
    csrf: Option<&str>,
) -> Result<User, AppError> {
    let config = &state.app.config.web;
    let user = auth::current_user(&config.auth, session)
        .await
        .ok_or(AppError::Unauthenticated)?;
    if !auth::is_admin(config, &user) {
        return Err(AppError::Forbidden);
    }
    if let Some(token) = csrf
        && !auth::verify_csrf(session, token).await
    {
        return Err(AppError::Csrf);
    }
    Ok(user)
}

fn render(template: impl Template) -> Result<Html<String>, AppError> {
    template
        .render()
        .map(Html)
        .map_err(|error| AppError::Internal(error.to_string()))
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage<'a> {
    status: String,
    message: &'a str,
}

pub fn error_page(status: StatusCode, message: &str) -> String {
    ErrorPage {
        status: status.to_string(),
        message,
    }
    .render()
    .unwrap_or_else(|_| "error".to_owned())
}

pub async fn stylesheet() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        include_str!("../../templates/app.css"),
    )
}

// ---------------------------------------------------------------- dashboard

struct Check {
    ok: bool,
    label: &'static str,
    detail: String,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct Dashboard {
    layout: Layout,
    model: String,
    pricing: String,
    tools: Vec<&'static str>,
    checks: Vec<Check>,
    limits: Vec<(&'static str, String)>,
    active: Option<(String, String)>,
    latest_score: Option<String>,
    run_count: usize,
}

pub async fn dashboard(
    State(state): State<SharedState>,
    session: Session,
) -> Result<Html<String>, AppError> {
    let (layout, _) = layout(&state, &session).await;
    let app = &state.app;
    let config = &app.config;
    let key_env = config.model_key_env();
    let key_present = config.model.api_key.is_some();
    let spec = rig::catalog::Catalog::builtin()
        .resolve(config.model.reference.as_str())
        .ok()
        .map(|resolved| resolved.shared());
    let pricing = spec
        .as_ref()
        .and_then(|spec| spec.pricing.as_ref())
        .map(|pricing| {
            format!(
                "${}/M input, ${}/M output (Rig catalog list price)",
                pricing.input, pricing.output
            )
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let checks = vec![
        Check {
            ok: key_present,
            label: "Model credentials",
            detail: key_env.map_or("unknown vendor".to_owned(), |name| {
                format!("{name} {}", if key_present { "set" } else { "missing" })
            }),
        },
        Check {
            ok: config.search.is_some(),
            label: "Web search",
            detail: config
                .search
                .as_ref()
                .map_or("not configured".to_owned(), |search| {
                    search.provider.to_string()
                }),
        },
        Check {
            ok: app.services.transcriber.is_some(),
            label: "Audio transcription",
            detail: app
                .services
                .transcriber
                .as_ref()
                .map_or("not configured".to_owned(), |transcriber| {
                    transcriber.describe()
                }),
        },
        Check {
            ok: app.services.video.is_some(),
            label: "Video analysis",
            detail: app
                .services
                .video
                .as_ref()
                .map_or("not configured".to_owned(), |video| {
                    video.model().to_owned()
                }),
        },
        Check {
            ok: app.services.python.is_some(),
            label: "Python sandbox",
            detail: if app.services.python.is_some() {
                "WASI CPython 3.12".to_owned()
            } else {
                "disabled".to_owned()
            },
        },
        Check {
            ok: state.oidc.is_some() || matches!(config.web.auth, AuthMode::LocalDev { .. }),
            label: "Sign-in",
            detail: match &config.web.auth {
                AuthMode::HuggingFace => format!(
                    "Hugging Face OAuth; administrators: {}",
                    config.web.admins.join(", ")
                ),
                AuthMode::LocalDev { user } => format!("local development as {user}"),
                AuthMode::Disabled => "disabled (read-only)".to_owned(),
            },
        },
    ];
    let limits = &config.limits;
    let limits = vec![
        ("Turns per task", limits.max_turns.to_string()),
        ("Tool calls per task", limits.max_tool_calls.to_string()),
        ("Tokens per task", limits.max_tokens_per_task.to_string()),
        (
            "Timeout per task",
            format!("{} s", limits.task_timeout.as_secs()),
        ),
        (
            "Cost budget per run",
            limits
                .max_cost_usd_per_run
                .map_or("unlimited".to_owned(), |cost| format!("${cost:.2}")),
        ),
        ("Concurrency", limits.concurrency.to_string()),
    ];
    let runs = app.store.list().unwrap_or_default();
    // Scores are shown to administrators only, like the rest of run data.
    let latest_score = if layout.is_admin {
        runs.iter().find_map(|run| {
            let record = app.store.load_submission(&run.id).ok()??;
            let response = record.response?;
            Some(format!(
                "{:.0}% ({} of {} correct), run {}, {}",
                response.score,
                response.correct_count,
                response.total_attempted,
                run.id,
                response.timestamp
            ))
        })
    } else {
        None
    };
    let active = state.active_run().map(|(id, progress)| {
        (
            id,
            format!(
                "{} of {} tasks finished",
                progress.finished, progress.pending_at_start
            ),
        )
    });
    render(Dashboard {
        layout,
        model: config.model.reference.clone(),
        pricing,
        tools: app.services.enabled_tools(),
        checks,
        limits,
        active,
        latest_score,
        run_count: runs.len(),
    })
}

// ---------------------------------------------------------------- questions

struct QuestionRow {
    task_id: String,
    level: String,
    text: String,
    file_name: Option<String>,
    file_url: String,
}

#[derive(Template)]
#[template(path = "questions.html")]
struct QuestionsPage {
    layout: Layout,
    rows: Vec<QuestionRow>,
}

pub async fn questions(
    State(state): State<SharedState>,
    session: Session,
) -> Result<Html<String>, AppError> {
    let (layout, _) = layout(&state, &session).await;
    let base = state.app.gaia.base_url().to_owned();
    let rows = state
        .questions()
        .await?
        .into_iter()
        .map(|question| QuestionRow {
            file_url: format!("{base}/files/{}", question.task_id),
            file_name: question.attachment_name().map(str::to_owned),
            level: question.level.clone().unwrap_or_default(),
            text: question.question,
            task_id: question.task_id,
        })
        .collect();
    render(QuestionsPage { layout, rows })
}

#[derive(Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

pub async fn solve_question(
    State(state): State<SharedState>,
    session: Session,
    Path(task_id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, AppError> {
    require_admin(&state, &session, Some(&form.csrf)).await?;
    let question = state
        .questions()
        .await?
        .into_iter()
        .find(|question| question.task_id == task_id)
        .ok_or_else(|| AppError::NotFound(task_id.clone()))?;
    let run_id = start_job(&state, vec![question], Some("single question".to_owned())).await?;
    Ok(Redirect::to(&format!("/runs/{run_id}")))
}

// ---------------------------------------------------------------- runs

struct RunRow {
    id: String,
    status: String,
    model: String,
    progress: String,
    label: String,
    submission: String,
}

#[derive(Template)]
#[template(path = "runs.html")]
struct RunsPage {
    layout: Layout,
    rows: Vec<RunRow>,
    active: Option<String>,
}

pub async fn runs(
    State(state): State<SharedState>,
    session: Session,
) -> Result<Html<String>, AppError> {
    let (layout, _) = layout(&state, &session).await;
    require_admin(&state, &session, None).await?;
    let store = &state.app.store;
    let rows = store
        .list()?
        .into_iter()
        .map(|manifest| RunRow {
            progress: format!(
                "{}/{}",
                store
                    .load_results(&manifest.id)
                    .map(|results| results.len())
                    .unwrap_or(0),
                manifest.questions.len()
            ),
            submission: store
                .load_submission(&manifest.id)
                .ok()
                .flatten()
                .map(|record| format!("{:?}", record.state))
                .unwrap_or_default(),
            status: format!("{:?}", manifest.status),
            label: manifest.label.unwrap_or_default(),
            model: manifest.model,
            id: manifest.id,
        })
        .collect();
    render(RunsPage {
        layout,
        rows,
        active: state.active_run().map(|(id, _)| id),
    })
}

#[derive(Deserialize)]
pub struct StartRunForm {
    csrf: String,
    /// "all" or "limit".
    scope: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    label: Option<String>,
}

pub async fn start_run(
    State(state): State<SharedState>,
    session: Session,
    Form(form): Form<StartRunForm>,
) -> Result<Redirect, AppError> {
    require_admin(&state, &session, Some(&form.csrf)).await?;
    let questions = state.questions().await?;
    let selected: Vec<Question> = match form.scope.as_str() {
        "all" => questions,
        "limit" => {
            let limit = form
                .limit
                .filter(|limit| (1..=questions.len()).contains(limit))
                .ok_or_else(|| AppError::BadRequest("choose a number of questions".to_owned()))?;
            questions.into_iter().take(limit).collect()
        }
        _ => return Err(AppError::BadRequest("unknown scope".to_owned())),
    };
    let label = form
        .label
        .map(|label| label.chars().take(80).collect::<String>())
        .filter(|label| !label.trim().is_empty());
    let run_id = start_job(&state, selected, label).await?;
    Ok(Redirect::to(&format!("/runs/{run_id}")))
}

/// Create a run and execute it in the background.
async fn start_job(
    state: &SharedState,
    questions: Vec<Question>,
    label: Option<String>,
) -> Result<String, AppError> {
    let evaluator = state.evaluator().await?;
    let manifest = state.app.store.create(
        &state.app.config.model.reference,
        state.app.settings(),
        questions,
        label,
    )?;
    spawn_job(state, evaluator, manifest.id.clone())?;
    Ok(manifest.id)
}

fn spawn_job(
    state: &SharedState,
    evaluator: Arc<crate::eval::runner::Evaluator>,
    run_id: String,
) -> Result<(), AppError> {
    let mut slot = state
        .job
        .lock()
        .map_err(|_| AppError::Internal("job lock poisoned".to_owned()))?;
    if let Some(job) = slot.as_ref()
        && !job
            .progress
            .lock()
            .map(|progress| progress.done)
            .unwrap_or(true)
    {
        return Err(AppError::Conflict(format!(
            "run {} is still in progress; wait for it or cancel it first",
            job.run_id
        )));
    }
    let cancel = CancellationToken::new();
    let progress = Arc::new(Mutex::new(JobProgress::default()));
    let sink_progress = progress.clone();
    let sink: ProgressSink = Arc::new(move |event| {
        let Ok(mut progress) = sink_progress.lock() else {
            return;
        };
        match event {
            Progress::Started { total, pending, .. } => {
                progress.total = total;
                progress.pending_at_start = pending;
            }
            Progress::TaskStarted { task_id } => {
                progress.running.insert(task_id);
            }
            Progress::TaskFinished { task_id, .. } => {
                progress.running.remove(&task_id);
                progress.finished += 1;
            }
            Progress::Finished { .. } => progress.done = true,
        }
    });
    *slot = Some(Job {
        run_id: run_id.clone(),
        cancel: cancel.clone(),
        progress: progress.clone(),
    });
    tokio::spawn(async move {
        if let Err(error) = evaluator.run(&run_id, cancel, Some(sink)).await {
            tracing::error!(%error, %run_id, "evaluation failed");
        }
        if let Ok(mut progress) = progress.lock() {
            progress.done = true;
        }
    });
    Ok(())
}

struct ResultRow {
    task_id: String,
    question: String,
    status: String,
    status_class: &'static str,
    answer: String,
    duration: String,
    tools: u32,
    tokens: String,
    cost: String,
}

#[derive(Template)]
#[template(path = "run.html")]
struct RunPage {
    layout: Layout,
    manifest: RunManifest,
    status: String,
    rows: Vec<ResultRow>,
    pending: Vec<(String, String)>,
    running: bool,
    resumable: bool,
    summary_lines: Vec<String>,
    tool_lines: Vec<String>,
    submission: Option<String>,
}

fn status_class(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Answered => "ok",
        TaskStatus::AnsweredAfterLimit => "warn",
        _ => "bad",
    }
}

pub async fn run(
    State(state): State<SharedState>,
    session: Session,
    Path(run_id): Path<String>,
) -> Result<Html<String>, AppError> {
    let (layout, _) = layout(&state, &session).await;
    require_admin(&state, &session, None).await?;
    let store = &state.app.store;
    let manifest = store.load_manifest(&run_id)?;
    let results = store.load_results(&run_id)?;
    let questions = index_questions(&manifest.questions);
    let rows = results
        .iter()
        .map(|result| ResultRow {
            task_id: result.task_id.clone(),
            question: questions
                .get(result.task_id.as_str())
                .map(|question| shorten(&question.question, 140))
                .unwrap_or_default(),
            status: format!("{:?}", result.status),
            status_class: status_class(result.status),
            answer: result.answer.clone().unwrap_or_else(|| "—".to_owned()),
            duration: format!("{:.1} s", result.duration_ms as f64 / 1000.0),
            tools: result.tool_calls,
            tokens: format!("{} / {}", result.input_tokens, result.output_tokens),
            cost: result
                .estimated_cost_usd
                .map_or("—".to_owned(), |cost| format!("${cost:.4}")),
        })
        .collect();
    let done: std::collections::HashSet<&str> = results
        .iter()
        .map(|result| result.task_id.as_str())
        .collect();
    let pending = manifest
        .questions
        .iter()
        .filter(|question| !done.contains(question.task_id.as_str()))
        .map(|question| (question.task_id.clone(), shorten(&question.question, 140)))
        .collect();
    let active = state.active_run().is_some_and(|(id, _)| id == run_id);
    let summary = summarize(manifest.questions.len(), &results);
    let summary_lines = vec![
        format!(
            "{} of {} finished — {} answered, {} answered after a limit, {} without answer, {} failed",
            summary.finished,
            summary.total_questions,
            summary.answered,
            summary.answered_after_limit,
            summary.no_answer,
            summary.failed
        ),
        format!(
            "Completion rate {:.0}% (completion is not accuracy)",
            summary.completion_rate * 100.0
        ),
        format!(
            "{} input / {} output tokens; estimated ${:.4}{}",
            summary.input_tokens,
            summary.output_tokens,
            summary.estimated_cost_usd,
            if summary.cost_complete {
                ""
            } else {
                " (incomplete)"
            }
        ),
        format!(
            "Mean {:.1} s per task; {} model calls; {} tool calls ({} skipped)",
            summary.mean_duration_ms as f64 / 1000.0,
            summary.model_calls,
            summary.tool_calls,
            summary.skipped_tool_calls
        ),
    ];
    let tool_lines = summary
        .tool_reliability
        .iter()
        .map(|(tool, (calls, failures))| format!("{tool}: {calls} calls, {failures} failed"))
        .collect();
    let submission = store
        .load_submission(&run_id)?
        .map(|record| match record.response {
            Some(response) => format!(
                "{:?}: {:.0}% ({} of {} correct) — {}",
                record.state,
                response.score,
                response.correct_count,
                response.total_attempted,
                response.message
            ),
            None => format!(
                "{:?}{}",
                record.state,
                record
                    .error
                    .map(|error| format!(": {error}"))
                    .unwrap_or_default()
            ),
        });
    render(RunPage {
        layout,
        status: format!("{:?}", manifest.status),
        resumable: !active
            && matches!(
                manifest.status,
                RunStatus::Cancelled
                    | RunStatus::Interrupted
                    | RunStatus::BudgetExhausted
                    | RunStatus::Created
            )
            || (!active
                && results
                    .iter()
                    .any(|result| result.status == TaskStatus::Failed)),
        manifest,
        rows,
        pending,
        running: active,
        summary_lines,
        tool_lines,
        submission,
    })
}

pub async fn cancel_run(
    State(state): State<SharedState>,
    session: Session,
    Path(run_id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, AppError> {
    require_admin(&state, &session, Some(&form.csrf)).await?;
    if let Ok(job) = state.job.lock()
        && let Some(job) = job.as_ref()
        && job.run_id == run_id
    {
        job.cancel.cancel();
    }
    Ok(Redirect::to(&format!("/runs/{run_id}")))
}

pub async fn resume_run(
    State(state): State<SharedState>,
    session: Session,
    Path(run_id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, AppError> {
    require_admin(&state, &session, Some(&form.csrf)).await?;
    state.app.store.load_manifest(&run_id)?;
    let evaluator = state.evaluator().await?;
    spawn_job(&state, evaluator, run_id.clone())?;
    Ok(Redirect::to(&format!("/runs/{run_id}")))
}

pub async fn export_run(
    State(state): State<SharedState>,
    session: Session,
    Path(run_id): Path<String>,
) -> Result<Response, AppError> {
    require_admin(&state, &session, None).await?;
    let manifest = state.app.store.load_manifest(&run_id)?;
    let results = state.app.store.load_results(&run_id)?;
    let body = serde_json::json!({
        "manifest": manifest,
        "summary": summarize(manifest.questions.len(), &results),
        "results": results,
        "submission": state.app.store.load_submission(&run_id)?,
    });
    let disposition = format!("attachment; filename=\"gaia-run-{run_id}.json\"");
    Ok(([(header::CONTENT_DISPOSITION, disposition)], Json(body)).into_response())
}

// ---------------------------------------------------------------- inspector

struct TraceRow {
    at: String,
    kind: &'static str,
    css: &'static str,
    title: String,
    body: String,
}

#[derive(Template)]
#[template(path = "task.html")]
struct TaskPage {
    layout: Layout,
    run_id: String,
    result: TaskResult,
    status: String,
    attachment: Option<String>,
    trace: Vec<TraceRow>,
    stats: Vec<(&'static str, String)>,
}

pub async fn task(
    State(state): State<SharedState>,
    session: Session,
    Path((run_id, task_id)): Path<(String, String)>,
) -> Result<Html<String>, AppError> {
    let (layout, _) = layout(&state, &session).await;
    require_admin(&state, &session, None).await?;
    let result = state
        .app
        .store
        .load_result(&run_id, &task_id)?
        .ok_or_else(|| AppError::NotFound(task_id.clone()))?;
    let seconds = |ms: u64| format!("{:.1}s", ms as f64 / 1000.0);
    let trace = result
        .trace
        .iter()
        .map(|event| match event {
            TraceEvent::ModelCall {
                at_ms,
                turn,
                input_tokens,
                output_tokens,
                text,
                tool_calls,
            } => TraceRow {
                at: seconds(*at_ms),
                kind: "model",
                css: "model",
                title: format!(
                    "Model turn {turn} — {} in / {} out tokens{}",
                    input_tokens.unwrap_or(0),
                    output_tokens.unwrap_or(0),
                    if tool_calls.is_empty() {
                        String::new()
                    } else {
                        format!(" — requests {}", tool_calls.join(", "))
                    }
                ),
                body: text.clone().unwrap_or_default(),
            },
            TraceEvent::ToolCall {
                at_ms, name, args, ..
            } => TraceRow {
                at: seconds(*at_ms),
                kind: "call",
                css: "call",
                title: format!("→ {name}"),
                body: pretty_json(args),
            },
            TraceEvent::ToolResult {
                at_ms,
                name,
                ok,
                output,
                ..
            } => TraceRow {
                at: seconds(*at_ms),
                kind: if *ok { "result" } else { "error" },
                css: if *ok { "result" } else { "error" },
                title: format!("← {name}{}", if *ok { "" } else { " (error)" }),
                body: output.clone(),
            },
            TraceEvent::ToolSkipped {
                at_ms,
                name,
                reason,
                ..
            } => TraceRow {
                at: seconds(*at_ms),
                kind: "skipped",
                css: "error",
                title: format!("⊘ {name} skipped"),
                body: reason.clone(),
            },
            TraceEvent::FormatRetry { at_ms, turn } => TraceRow {
                at: seconds(*at_ms),
                kind: "retry",
                css: "error",
                title: format!("↺ Turn {turn} had no FINAL ANSWER line; the model was asked again"),
                body: String::new(),
            },
            TraceEvent::BudgetStop { at_ms, reason } => TraceRow {
                at: seconds(*at_ms),
                kind: "stop",
                css: "error",
                title: "■ Run stopped".to_owned(),
                body: reason.clone(),
            },
        })
        .collect();
    let stats = vec![
        (
            "Answer",
            result.answer.clone().unwrap_or_else(|| "—".to_owned()),
        ),
        (
            "Raw answer",
            result.raw_answer.clone().unwrap_or_else(|| "—".to_owned()),
        ),
        ("Duration", seconds(result.duration_ms)),
        ("Model calls", result.model_calls.to_string()),
        (
            "Tool calls",
            format!(
                "{} ({} skipped)",
                result.tool_calls, result.skipped_tool_calls
            ),
        ),
        (
            "Tokens",
            format!("{} in / {} out", result.input_tokens, result.output_tokens),
        ),
        (
            "Estimated cost",
            result
                .estimated_cost_usd
                .map_or("—".to_owned(), |cost| format!("${cost:.4}")),
        ),
        ("Attempts", result.attempts.to_string()),
        ("Model", result.model.clone()),
        ("Started", result.started_at.to_rfc3339()),
    ];
    render(TaskPage {
        layout,
        run_id,
        status: format!("{:?}", result.status),
        attachment: result.attachment.as_ref().map(|attachment| {
            format!(
                "{} ({:?}, {} bytes, sha256 {})",
                attachment.file_name,
                attachment.kind,
                attachment.size_bytes,
                &attachment.sha256[..12]
            )
        }),
        result,
        trace,
        stats,
    })
}

fn pretty_json(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .unwrap_or_else(|_| text.to_owned())
}

fn shorten(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        format!("{}…", flat.chars().take(max).collect::<String>())
    } else {
        flat
    }
}

// ---------------------------------------------------------------- submission

#[derive(Template)]
#[template(path = "submit.html")]
struct SubmitPage {
    layout: Layout,
    run_id: String,
    username: String,
    agent_code: String,
    answers: Vec<(String, String, String)>,
    unanswered: usize,
    problem: Option<String>,
    existing: Option<String>,
    result: Option<String>,
}

fn submission_identity(state: &SharedState, user: &User) -> (String, Option<String>) {
    // The scoring username is the signed-in, verified Hugging Face identity.
    let username = match &state.app.config.web.auth {
        AuthMode::HuggingFace => user.username.clone(),
        _ => state
            .app
            .config
            .gaia
            .username
            .clone()
            .unwrap_or_else(|| user.username.clone()),
    };
    (username, state.app.config.gaia.agent_code_url.clone())
}

pub async fn submit_review(
    State(state): State<SharedState>,
    session: Session,
    Path(run_id): Path<String>,
) -> Result<Html<String>, AppError> {
    let (layout, _) = layout(&state, &session).await;
    let user = require_admin(&state, &session, None).await?;
    review_page(&state, layout, &user, &run_id, None)
}

fn review_page(
    state: &SharedState,
    layout: Layout,
    user: &User,
    run_id: &str,
    result: Option<String>,
) -> Result<Html<String>, AppError> {
    let store = &state.app.store;
    let manifest = store.load_manifest(run_id)?;
    let results = store.load_results(run_id)?;
    let (username, agent_code) = submission_identity(state, user);
    let questions = index_questions(&manifest.questions);
    let (answers, problem) = match agent_code
        .as_deref()
        .map(|code| submission::build(&manifest.questions, &results, &username, code))
    {
        Some(Ok(payload)) => (
            payload
                .answers
                .into_iter()
                .map(|answer| {
                    let question = questions
                        .get(answer.task_id.as_str())
                        .map(|question| shorten(&question.question, 120))
                        .unwrap_or_default();
                    (answer.task_id, question, answer.submitted_answer)
                })
                .collect::<Vec<_>>(),
            None,
        ),
        Some(Err(error)) => (Vec::new(), Some(error.to_string())),
        None => (
            Vec::new(),
            Some("AGENT_CODE_URL is not configured".to_owned()),
        ),
    };
    let existing = store.load_submission(run_id)?.map(|record| {
        format!(
            "{:?} at {} by {}",
            record.state,
            record.attempted_at.to_rfc3339(),
            record.submitted_by
        )
    });
    render(SubmitPage {
        layout,
        run_id: run_id.to_owned(),
        unanswered: manifest.questions.len().saturating_sub(answers.len()),
        username,
        agent_code: agent_code.unwrap_or_default(),
        answers,
        problem,
        existing,
        result,
    })
}

#[derive(Deserialize)]
pub struct SubmitForm {
    csrf: String,
    confirm_username: String,
    #[serde(default)]
    acknowledge: Option<String>,
    #[serde(default)]
    force_resubmit: Option<String>,
}

pub async fn submit(
    State(state): State<SharedState>,
    session: Session,
    Path(run_id): Path<String>,
    Form(form): Form<SubmitForm>,
) -> Result<Html<String>, AppError> {
    let user = require_admin(&state, &session, Some(&form.csrf)).await?;
    let (layout, _) = layout(&state, &session).await;
    let (username, agent_code) = submission_identity(&state, &user);
    if form.acknowledge.is_none() || form.confirm_username.trim() != username {
        return Err(AppError::BadRequest(
            "tick the confirmation box and type the username exactly".to_owned(),
        ));
    }
    if state.active_run().is_some_and(|(id, _)| id == run_id) {
        return Err(AppError::Conflict(
            "the run is still in progress".to_owned(),
        ));
    }
    let agent_code = agent_code
        .ok_or_else(|| AppError::BadRequest("AGENT_CODE_URL is not configured".to_owned()))?;
    let store = &state.app.store;
    let manifest = store.load_manifest(&run_id)?;
    let results = store.load_results(&run_id)?;
    let payload = submission::build(&manifest.questions, &results, &username, &agent_code)
        .map_err(|error| AppError::BadRequest(error.to_string()))?;
    tracing::info!(%run_id, operator = %user.username, answers = payload.answers.len(), "submitting to the scoring API");
    let outcome = submission::submit(
        store,
        &state.app.gaia,
        &run_id,
        payload,
        &format!("web:{}", user.username),
        form.force_resubmit.is_some(),
    )
    .await;
    let message = match outcome {
        Ok(response) => format!(
            "Official score: {:.0}% ({} of {} correct). {}",
            response.score, response.correct_count, response.total_attempted, response.message
        ),
        Err(error) => format!("Submission not completed: {error}"),
    };
    review_page(&state, layout, &user, &run_id, Some(message))
}

// ---------------------------------------------------------------- sign-in

pub async fn login(
    State(state): State<SharedState>,
    session: Session,
) -> Result<Redirect, AppError> {
    let oidc = state
        .oidc
        .as_ref()
        .ok_or_else(|| AppError::Unavailable("sign-in is not configured".to_owned()))?;
    let url = oidc
        .begin(&session)
        .await
        .map_err(|error| AppError::Upstream(error.to_string()))?;
    Ok(Redirect::to(&url))
}

#[derive(Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn oauth_callback(
    State(state): State<SharedState>,
    session: Session,
    Query(callback): Query<Callback>,
) -> Result<Redirect, AppError> {
    let oidc = state
        .oidc
        .as_ref()
        .ok_or_else(|| AppError::Unavailable("sign-in is not configured".to_owned()))?;
    if let Some(error) = callback.error {
        return Err(AppError::BadRequest(format!(
            "sign-in was not completed: {error}"
        )));
    }
    let (Some(code), Some(returned_state)) = (callback.code, callback.state) else {
        return Err(AppError::BadRequest("missing code or state".to_owned()));
    };
    let user = oidc
        .finish(&session, &code, &returned_state)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "sign-in failed");
            AppError::Unauthenticated
        })?;
    tracing::info!(username = %user.username, "signed in");
    Ok(Redirect::to("/"))
}

pub async fn logout(session: Session, Form(form): Form<CsrfForm>) -> Result<Redirect, AppError> {
    if !auth::verify_csrf(&session, &form.csrf).await {
        return Err(AppError::Csrf);
    }
    session
        .flush()
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?;
    Ok(Redirect::to("/"))
}
