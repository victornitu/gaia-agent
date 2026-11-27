//! Command-line interface.

use std::io::Write as _;
use std::sync::Arc;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};

use crate::agent::TaskResult;
use crate::agent::governor::TraceEvent;
use crate::app::App;
use crate::config::{AuthMode, Config};
use crate::eval::runner::{Progress, ProgressSink, RunControl};
use crate::eval::{score_report, submission, summarize_with_attempts};
use crate::gaia::Question;

#[derive(Parser)]
#[command(
    name = "gaia-agent",
    version,
    about = "A GAIA benchmark agent built with Rust and Rig",
    long_about = "A GAIA benchmark agent built with Rust and Rig.\n\nConfiguration is read from the environment and from a .env file in the working directory. Run `gaia-agent doctor` first."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Check configuration, credentials (presence only) and connectivity.
    Doctor,
    /// List the benchmark questions (or one random question).
    Questions {
        /// Fetch one random question instead of all of them.
        #[arg(long)]
        random: bool,
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Solve a single question and print the answer and trace.
    Solve {
        /// Task id from `gaia-agent questions`.
        #[arg(long, conflicts_with = "random")]
        task_id: Option<String>,
        /// Solve a random question.
        #[arg(long)]
        random: bool,
    },
    /// Run the agent over several questions and save the results as a run.
    Evaluate(EvaluateArgs),
    /// Continue an interrupted, cancelled or budget-stopped run. Refused if
    /// the configuration differs from the run's recorded experiment.
    Resume {
        #[arg(long)]
        run_id: String,
        /// Resume although this binary was built from a different (or
        /// uncommitted) source revision. Recorded in the manifest.
        #[arg(long)]
        allow_source_change: bool,
    },
    /// List saved runs.
    Runs,
    /// Show a run's results, or one task's full trace.
    Results {
        #[arg(long)]
        run_id: String,
        /// Show the execution trace of this task.
        #[arg(long)]
        task_id: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Submit a run's answers to the scoring API (dry run by default).
    Submit(SubmitArgs),
    /// Check live capabilities one by one with synthetic inputs (no GAIA
    /// questions). Offline checks are free; paid ones run only within
    /// --max-cost-usd.
    Smoke {
        /// calculator, chess, document, python, web-fetch, wikipedia,
        /// completion, tool-calling, vision, search, transcription, video,
        /// or all (every one except video). Repeatable.
        #[arg(long = "capability", required = true, value_name = "NAME")]
        capabilities: Vec<String>,
        /// Spending envelope in USD (estimated) for the paid checks. Without
        /// it, paid checks are skipped.
        #[arg(long, value_name = "USD")]
        max_cost_usd: Option<f64>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Exit non-zero unless every requested check passed: a missing
        /// credential, a skipped paid check or an unexpected answer fails.
        #[arg(long)]
        strict: bool,
    },
    /// Start the web application.
    Serve,
}

#[derive(Args)]
pub struct EvaluateArgs {
    /// Run every question.
    #[arg(long, conflicts_with_all = ["limit", "task_id"])]
    pub all: bool,
    /// Run the first N questions.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Run these task ids (repeatable).
    #[arg(long = "task-id")]
    pub task_id: Vec<String>,
    /// A label stored with the run.
    #[arg(long)]
    pub label: Option<String>,
}

#[derive(Args)]
pub struct SubmitArgs {
    #[arg(long)]
    pub run_id: String,
    /// Prepare and show the candidate without sending it (the default).
    #[arg(long, conflicts_with = "confirm")]
    pub dry_run: bool,
    /// Actually send the submission. Updates the public leaderboard.
    /// Requires --candidate.
    #[arg(long, requires = "candidate")]
    pub confirm: bool,
    /// The digest of the candidate you reviewed in the dry run (at least
    /// 12 characters). Sending is refused if the run has changed since.
    #[arg(long)]
    pub candidate: Option<String>,
    /// Hugging Face username (default: HF_USERNAME / SPACE_AUTHOR_NAME).
    #[arg(long)]
    pub username: Option<String>,
    /// Submit again despite previous attempt N, which is pending, uncertain
    /// or successful. Check the leaderboard first. Requires --attempt.
    #[arg(long, value_name = "N", requires = "attempt")]
    pub override_previous: Option<u32>,
    /// The attempt number this approval authorises, as the dry run shows
    /// it. Refused if the submission history has changed since.
    #[arg(long, value_name = "M")]
    pub attempt: Option<u32>,
}

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    let config = Config::from_env().context("invalid configuration")?;
    let app = App::new(config)?;
    match cli.command {
        Command::Doctor => doctor(&app).await,
        Command::Questions { random, json } => questions(&app, random, json).await,
        Command::Solve { task_id, random } => solve(&app, task_id, random).await,
        Command::Evaluate(args) => evaluate(&app, args).await,
        Command::Resume {
            run_id,
            allow_source_change,
        } => resume(&app, &run_id, allow_source_change).await,
        Command::Runs => runs(&app),
        Command::Results {
            run_id,
            task_id,
            json,
        } => results(&app, &run_id, task_id.as_deref(), json),
        Command::Submit(args) => submit(&app, args).await,
        Command::Smoke {
            capabilities,
            max_cost_usd,
            json,
            strict,
        } => {
            if max_cost_usd.is_some_and(|usd| !usd.is_finite() || usd <= 0.0) {
                bail!("--max-cost-usd must be a positive number");
            }
            let reports = crate::smoke::run(&app, &capabilities, max_cost_usd, json).await?;
            if strict {
                let failures = crate::smoke::strict_failures(&reports);
                if !failures.is_empty() {
                    bail!("strict mode: not passed: {}", failures.join(", "));
                }
            }
            if reports
                .iter()
                .any(|report| report.outcome == crate::smoke::Outcome::Failed)
            {
                bail!("at least one smoke check failed");
            }
            Ok(())
        }
        Command::Serve => crate::web::serve(app).await,
    }
}

fn check(ok: bool, label: &str, detail: impl std::fmt::Display) -> bool {
    println!("{} {label:<22} {detail}", if ok { "✓" } else { "✗" });
    ok
}

fn note(label: &str, detail: impl std::fmt::Display) {
    println!("! {label:<22} {detail}");
}

/// The model part of `doctor`: identity, transport, credential source,
/// effective metadata and pricing. Contacts nothing.
fn model_section(app: &App) -> bool {
    let config = &app.config;
    let model = &config.model;
    let mut ready = true;
    println!("Model");
    check(true, "canonical model", &model.reference);
    match &model.endpoint {
        Some(endpoint) => {
            check(true, "protocol", endpoint.protocol);
            check(true, "endpoint", endpoint.root.endpoint(endpoint.protocol));
            check(true, "remote model id", &endpoint.remote_model_id);
            if !endpoint.root.is_loopback() && endpoint.root.as_str().starts_with("http://") {
                note(
                    "transport security",
                    "plaintext HTTP to a non-loopback host (AGENT_ALLOW_PLAINTEXT_HTTP)",
                );
            }
        }
        None => {
            check(
                true,
                "protocol",
                "catalog (the vendor's own API, chosen by Rig)",
            );
            check(true, "remote model id", model.catalog_model_id());
        }
    }
    ready &= check(
        model.has_credential(),
        "model credential",
        model.credential_source(),
    );
    note(
        "generation",
        format!(
            "max {} output tokens per request; temperature {}; reasoning effort {}; prompt cache {}",
            model.max_output_tokens,
            model
                .temperature
                .map_or("provider default".to_owned(), |t| t.to_string()),
            model
                .reasoning_effort
                .map_or("provider default".to_owned(), |e| format!("{e:?}")
                    .to_lowercase()),
            if model.prompt_cache { "on" } else { "off" },
        ),
    );
    match app.agent() {
        Ok(agent) => {
            let handle = &agent.model;
            let profile = &handle.profile;
            if handle.spec.is_none() {
                note(
                    "model catalog",
                    "not in Rig's catalog: metadata comes from AGENT_MODEL_* only",
                );
            }
            let capability = |fact: crate::agent::model::Fact<bool>| match fact.value {
                Some(true) => format!("supported ({}; not live-verified)", fact.source),
                Some(false) => format!("NOT supported ({})", fact.source),
                None => "unknown".to_owned(),
            };
            check(
                profile.tools.value == Some(true),
                "tool calling",
                capability(profile.tools),
            );
            check(
                profile.images.value == Some(true),
                "image input",
                format!(
                    "{}{}",
                    capability(profile.images),
                    if profile.images.value == Some(true) {
                        ""
                    } else {
                        "; images are withheld and the prompt says so"
                    }
                ),
            );
            let limit = |fact: crate::agent::model::Fact<u64>| {
                fact.value
                    .map_or("unknown".to_owned(), |v| format!("{v} ({})", fact.source))
            };
            note(
                "model limits",
                format!(
                    "input {}; output {}; context window {}{}",
                    limit(profile.max_input_tokens),
                    limit(profile.max_output_tokens),
                    limit(profile.context_window),
                    if profile.max_input_tokens.value.is_none()
                        && profile.context_window.value.is_none()
                    {
                        " (request size cannot be checked before sending)"
                    } else {
                        " (checked before each request, estimated)"
                    }
                ),
            );
            match handle.describe_pricing() {
                Some(pricing) => check(true, "model pricing", pricing),
                None => check(
                    false,
                    "model pricing",
                    if handle.connection.is_custom() {
                        "unknown: set AGENT_MODEL_INPUT_USD_PER_MTOK and \
                         AGENT_MODEL_OUTPUT_USD_PER_MTOK, or AGENT_MODEL_PRICING=catalog to assume \
                         catalog list prices"
                    } else {
                        "unknown: not in Rig's catalog; set AGENT_MODEL_*_USD_PER_MTOK"
                    },
                ),
            };
        }
        Err(error) => ready &= check(false, "model", app.redactor.redact(&format!("{error:#}"))),
    }
    println!();
    ready
}

async fn doctor(app: &App) -> anyhow::Result<()> {
    let config = &app.config;
    println!("gaia-agent {} (Rig 0.47.1)", env!("CARGO_PKG_VERSION"));
    println!(
        "build: sources {} (commit {}, dirty: {}), {}\n",
        crate::eval::experiment::SOURCE_SHA256,
        env!("GAIA_SOURCE_COMMIT"),
        env!("GAIA_SOURCE_DIRTY"),
        env!("GAIA_RUSTC_VERSION")
    );
    let mut ready = true;

    ready &= model_section(app);

    match &config.search {
        Some(search) => check(true, "web search", search.provider),
        None => check(
            false,
            "web search",
            "not configured (TAVILY_API_KEY or BRAVE_SEARCH_API_KEY); the agent can still use Wikipedia and fetch_url",
        ),
    };
    match &app.services.transcriber {
        Some(transcriber) => check(true, "audio transcription", transcriber.describe()),
        None => check(
            false,
            "audio transcription",
            "not configured (OPENAI_API_KEY or GROQ_API_KEY)",
        ),
    };
    match &app.services.video {
        Some(video) => check(true, "video analysis", video.model()),
        None => check(false, "video analysis", "not configured (GEMINI_API_KEY)"),
    };
    match (&app.services.python, &config.python_wasm) {
        (Some(_), Some(path)) => check(true, "python sandbox", path.display()),
        (None, Some(path)) => check(
            false,
            "python sandbox",
            format!("{} failed to load", path.display()),
        ),
        _ => check(
            false,
            "python sandbox",
            "disabled (run scripts/fetch-python-wasm.sh or set PYTHON_SANDBOX)",
        ),
    };
    check(true, "tools", app.services.enabled_tools().join(", "));
    if let Ok(agent) = app.agent() {
        match agent.cost_refusal() {
            Some(refusal) => ready &= check(false, "cost accounting", refusal),
            None => {
                let model = agent.cost_model();
                let unpriced = model.unpriced(app.services.enabled_services());
                check(
                    true,
                    "cost accounting",
                    if unpriced.is_empty() {
                        "every enabled paid component has a price".to_owned()
                    } else {
                        format!(
                            "UNKNOWN_COST_POLICY=allow: estimates exclude {}",
                            unpriced.join(", ")
                        )
                    },
                );
                if let Some(ceiling) = agent.task_cost_ceiling() {
                    note(
                        "task cost ceiling",
                        format!("${ceiling:.2} reserved per running task"),
                    );
                }
            }
        }
    }

    match app.gaia.questions().await {
        Ok(questions) => {
            check(
                true,
                "scoring API",
                format!("{} questions at {}", questions.len(), app.gaia.base_url()),
            );
        }
        Err(error) => ready &= check(false, "scoring API", error),
    }
    let writable = std::fs::create_dir_all(app.store.root()).is_ok();
    ready &= check(writable, "data directory", app.store.root().display());

    match &config.gaia.username {
        Some(username) => check(true, "submission username", username),
        None => check(false, "submission username", "not set (HF_USERNAME)"),
    };
    match &config.gaia.agent_code_url {
        Some(url) => check(true, "agent code URL", url),
        None => check(false, "agent code URL", "not set (AGENT_CODE_URL)"),
    };
    let auth = match &config.web.auth {
        AuthMode::HuggingFace => "Hugging Face OAuth".to_owned(),
        AuthMode::LocalDev { user } => {
            format!("LOCAL DEVELOPMENT as `{user}` (never use in a deployment)")
        }
        AuthMode::Disabled => "disabled: the web UI is read-only".to_owned(),
    };
    note("web authentication", auth);
    note(
        "web administrators",
        if config.web.admins.is_empty() {
            "none".to_owned()
        } else {
            config.web.admins.join(", ")
        },
    );
    let limits = &config.limits;
    note(
        "limits",
        format!(
            "{} turns, {} tool calls, {} tokens and {}s per task; ${} per run; concurrency {}",
            limits.max_turns,
            limits.max_tool_calls,
            limits.max_tokens_per_task,
            limits.task_timeout.as_secs(),
            limits
                .max_cost_usd_per_run
                .map_or("unlimited".to_owned(), |cost| format!("{cost:.2}")),
            limits.concurrency
        ),
    );
    println!(
        "\n{}",
        if ready {
            "Ready."
        } else {
            "Not ready: fix the ✗ items marked above that you need."
        }
    );
    Ok(())
}

async fn questions(app: &App, random: bool, json: bool) -> anyhow::Result<()> {
    let questions = if random {
        vec![app.gaia.random_question().await?]
    } else {
        app.gaia.questions().await?
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&questions)?);
        return Ok(());
    }
    for question in &questions {
        let file = question
            .attachment_name()
            .map(|name| format!(" [{name}]"))
            .unwrap_or_default();
        println!(
            "{}  L{}{file}\n    {}\n",
            question.task_id,
            question.level.as_deref().unwrap_or("?"),
            one_line(&question.question, 160)
        );
    }
    println!("{} question(s)", questions.len());
    Ok(())
}

async fn solve(app: &App, task_id: Option<String>, random: bool) -> anyhow::Result<()> {
    let question = if random {
        app.gaia.random_question().await?
    } else {
        let task_id = task_id.context("pass --task-id or --random")?;
        find_question(app, &task_id).await?
    };
    let evaluator = app.evaluator()?;
    let benchmark = app.gaia.questions().await?;
    let manifest = app.create_run(
        &evaluator,
        &benchmark,
        vec![question.clone()],
        Some("solve".to_owned()),
    )?;
    println!(
        "Solving {} (run {})\n{}\n",
        question.task_id, manifest.id, question.question
    );
    evaluator
        .run(&manifest.id, RunControl::default(), None)
        .await?;
    let result = app
        .store
        .load_result(&manifest.id, &question.task_id)?
        .context("no result was saved")?;
    print_trace(&result);
    Ok(())
}

async fn find_question(app: &App, task_id: &str) -> anyhow::Result<Question> {
    app.gaia
        .questions()
        .await?
        .into_iter()
        .find(|question| question.task_id == task_id)
        .with_context(|| format!("task {task_id} is not in the question set"))
}

async fn evaluate(app: &App, args: EvaluateArgs) -> anyhow::Result<()> {
    let all = app.gaia.questions().await?;
    let benchmark = all.clone();
    let selected: Vec<Question> = if !args.task_id.is_empty() {
        let missing: Vec<_> = args
            .task_id
            .iter()
            .filter(|id| !all.iter().any(|q| &q.task_id == *id))
            .collect();
        if !missing.is_empty() {
            bail!("unknown task ids: {missing:?}");
        }
        all.into_iter()
            .filter(|question| args.task_id.contains(&question.task_id))
            .collect()
    } else if let Some(limit) = args.limit {
        all.into_iter().take(limit).collect()
    } else if args.all {
        all
    } else {
        bail!("choose --all, --limit N or --task-id ID");
    };
    let evaluator = app.evaluator()?;
    let manifest = app.create_run(&evaluator, &benchmark, selected, args.label)?;
    println!(
        "Run {} with {} question(s), model {}, experiment {}",
        manifest.id,
        manifest.questions.len(),
        manifest.model,
        &evaluator.experiment.fingerprint[..12]
    );
    execute(app, evaluator, &manifest.id).await
}

async fn resume(app: &App, run_id: &str, allow_source_change: bool) -> anyhow::Result<()> {
    let manifest = app.store.load_manifest(run_id)?;
    println!("Resuming run {} ({:?})", manifest.id, manifest.status);
    let mut evaluator = app.evaluator()?;
    evaluator.allow_source_change = allow_source_change;
    execute(app, evaluator, run_id).await
}

async fn execute(
    app: &App,
    evaluator: crate::eval::runner::Evaluator,
    run_id: &str,
) -> anyhow::Result<()> {
    let control = RunControl::default();
    let on_signal = control.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!(
                "\nStopping: no new tasks start; running tasks finish and are saved. Press Ctrl-C again to abort them."
            );
            on_signal.stop.cancel();
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!(
                    "\nAborting: running tasks are interrupted and saved as cancelled. Requests already sent may still be billed. Press Ctrl-C a third time to exit without saving."
                );
                on_signal.abort.cancel();
                if tokio::signal::ctrl_c().await.is_ok() {
                    std::process::exit(130);
                }
            }
        }
    });
    let sink: ProgressSink = Arc::new(|event| match event {
        Progress::Started { total, pending, .. } => println!("{pending} of {total} task(s) to run"),
        Progress::TaskStarted { task_id } => println!("→ {task_id}"),
        Progress::TaskFinished {
            task_id,
            status,
            has_answer,
        } => {
            println!(
                "← {task_id} {status:?}{}",
                if has_answer { " (answer recorded)" } else { "" }
            );
        }
        Progress::Finished { status, .. } => println!("Run finished: {status:?}"),
    });
    let manifest = evaluator.run(run_id, control, Some(sink)).await?;
    print_summary(app, &manifest)?;
    println!(
        "\nInspect: gaia-agent results --run-id {run_id}\nPrepare: gaia-agent submit --run-id {run_id} --dry-run"
    );
    Ok(())
}

fn runs(app: &App) -> anyhow::Result<()> {
    let (manifests, unreadable) = app.store.list_report();
    if manifests.is_empty() {
        println!("No runs yet. Start one with `gaia-agent evaluate --limit 3`.");
    }
    for run in &unreadable {
        println!("{}  UNREADABLE: {}", run.id, run.reason);
    }
    for manifest in manifests {
        let done = app.store.load_results(&manifest.id)?.len();
        let submitted = app
            .store
            .load_submission(&manifest.id)?
            .map(|record| format!(" submission:{:?}", record.state))
            .unwrap_or_default();
        println!(
            "{}  {:<16} {}/{} tasks  {}{}{}",
            manifest.id,
            format!("{:?}", manifest.status),
            done,
            manifest.questions.len(),
            manifest.model,
            manifest
                .label
                .map(|label| format!("  [{label}]"))
                .unwrap_or_default(),
            submitted
        );
    }
    Ok(())
}

fn results(app: &App, run_id: &str, task_id: Option<&str>, json: bool) -> anyhow::Result<()> {
    let manifest = app.store.load_manifest(run_id)?;
    if let Some(task_id) = task_id {
        let result = app
            .store
            .load_result(run_id, task_id)?
            .context("no result for that task in this run")?;
        if json {
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            print_trace(&result);
        }
        return Ok(());
    }
    let results = app.store.load_results(run_id)?;
    if json {
        let attempts = app.store.load_all_attempts(run_id)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "manifest": manifest,
                "summary": summarize_with_attempts(
                    manifest.questions.len(),
                    manifest.benchmark.as_ref().map(|benchmark| benchmark.question_count),
                    &results,
                    &attempts,
                ),
                "results": results,
                "attempts": attempts,
                "submissions": app.store.load_submissions(run_id)?,
            }))?
        );
        return Ok(());
    }
    println!(
        "Run {} — {:?} — {}",
        manifest.id, manifest.status, manifest.model
    );
    for result in &results {
        println!(
            "{}  {:<20} {:>6.1}s {:>3} tools  {}",
            result.task_id,
            format!("{:?}", result.status),
            result.duration_ms as f64 / 1000.0,
            result.tool_calls,
            result.answer.as_deref().unwrap_or("-")
        );
    }
    print_summary(app, &manifest)?;
    Ok(())
}

fn print_summary(app: &App, manifest: &crate::eval::store::RunManifest) -> anyhow::Result<()> {
    let results = app.store.load_results(&manifest.id)?;
    let attempts = app.store.load_all_attempts(&manifest.id)?;
    let summary = summarize_with_attempts(
        manifest.questions.len(),
        manifest
            .benchmark
            .as_ref()
            .map(|benchmark| benchmark.question_count),
        &results,
        &attempts,
    );
    println!(
        "\n{:?}{}",
        manifest.status,
        manifest
            .note
            .as_ref()
            .map(|note| format!(": {note}"))
            .unwrap_or_default()
    );
    println!(
        "{} of {} selected questions finished: {} answered, {} answered after a limit, {} without answer, {} failed, {} cancelled",
        summary.finished,
        summary.total_questions,
        summary.answered,
        summary.answered_after_limit,
        summary.no_answer,
        summary.failed,
        summary.cancelled
    );
    println!(
        "Answered {:.0}% of the selected questions{} (an answer is not necessarily correct)",
        summary.completion_rate * 100.0,
        summary
            .benchmark_coverage
            .map(|coverage| format!(", {:.0}% of the benchmark", coverage * 100.0))
            .unwrap_or_default()
    );
    println!(
        "All {} attempts: {} in / {} out tokens; estimated cost ${:.4}{}; mean {:.1}s per task; {} model calls, {} tool calls ({} skipped)",
        attempts.len(),
        summary.input_tokens,
        summary.output_tokens,
        summary.estimated_cost_usd,
        if summary.cost_complete {
            String::new()
        } else {
            format!(
                " (incomplete: {} request(s) without usage, or unpriced services)",
                summary.requests_without_usage
            )
        },
        summary.mean_duration_ms as f64 / 1000.0,
        summary.model_calls,
        summary.tool_calls,
        summary.skipped_tool_calls
    );
    for (tool, (calls, failures)) in &summary.tool_reliability {
        println!("  {tool:<16} {calls:>3} calls, {failures} failed");
    }
    Ok(())
}

fn print_trace(result: &TaskResult) {
    println!(
        "Task {}  status {:?}  model {}",
        result.task_id, result.status, result.model
    );
    if let Some(attachment) = &result.attachment {
        println!(
            "Attachment: {} ({:?}, {} bytes)",
            attachment.file_name, attachment.kind, attachment.size_bytes
        );
    }
    println!("{}\n", result.question);
    for event in &result.trace {
        match event {
            TraceEvent::ModelCall {
                at_ms,
                turn,
                input_tokens,
                output_tokens,
                text,
                tool_calls,
            } => {
                println!(
                    "[{:>6.1}s] model turn {turn}: {} in / {} out tokens{}",
                    *at_ms as f64 / 1000.0,
                    input_tokens.unwrap_or(0),
                    output_tokens.unwrap_or(0),
                    if tool_calls.is_empty() {
                        String::new()
                    } else {
                        format!(", calls {}", tool_calls.join(", "))
                    }
                );
                if let Some(text) = text {
                    println!("           says: {}", one_line(text, 300));
                }
            }
            TraceEvent::ToolCall {
                at_ms, name, args, ..
            } => {
                println!(
                    "[{:>6.1}s] → {name} {}",
                    *at_ms as f64 / 1000.0,
                    one_line(args, 200)
                );
            }
            TraceEvent::ToolResult {
                at_ms,
                name,
                ok,
                output,
                ..
            } => {
                println!(
                    "[{:>6.1}s] ← {name} {}: {}",
                    *at_ms as f64 / 1000.0,
                    if *ok { "ok" } else { "ERROR" },
                    one_line(output, 240)
                );
            }
            TraceEvent::ToolSkipped {
                at_ms,
                name,
                reason,
                ..
            } => {
                println!(
                    "[{:>6.1}s] ⊘ {name} skipped: {reason}",
                    *at_ms as f64 / 1000.0
                );
            }
            TraceEvent::FormatRetry { at_ms, turn } => {
                println!(
                    "[{:>6.1}s] ↺ turn {turn} lacked FINAL ANSWER; asked again",
                    *at_ms as f64 / 1000.0
                );
            }
            TraceEvent::BudgetStop { at_ms, reason } => {
                println!("[{:>6.1}s] ■ stopped: {reason}", *at_ms as f64 / 1000.0)
            }
            other => {
                let (title, detail) = other.describe();
                println!(
                    "[{:>6.1}s] {title}{}",
                    other.at_ms() as f64 / 1000.0,
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", one_line(&detail, 240))
                    }
                );
            }
        }
    }
    println!(
        "\nAnswer: {}   (raw: {})\n{:.1}s, {} model calls, {} tool calls, {} in / {} out tokens, est. ${:.4}",
        result.answer.as_deref().unwrap_or("-"),
        result.raw_answer.as_deref().unwrap_or("-"),
        result.duration_ms as f64 / 1000.0,
        result.model_calls,
        result.tool_calls,
        result.input_tokens,
        result.output_tokens,
        result.estimated_cost_usd.unwrap_or(0.0)
    );
    if let Some(error) = &result.error {
        println!("Note: {error}");
    }
}

async fn submit(app: &App, args: SubmitArgs) -> anyhow::Result<()> {
    let manifest = app.store.load_manifest(&args.run_id)?;
    let username = args
        .username
        .or_else(|| app.config.gaia.username.clone())
        .context("set --username or HF_USERNAME")?;
    let agent_code = app
        .config
        .gaia
        .agent_code_url
        .clone()
        .context("set AGENT_CODE_URL")?;
    let candidate = submission::prepare(&app.store, &args.run_id, &username, &agent_code)?;
    let path = app.store.save_preview(&args.run_id, &candidate)?;
    println!(
        "Username:   {}\nAgent code: {}\nAnswers:    {} of {} questions in the run{}",
        candidate.payload.username,
        candidate.payload.agent_code,
        candidate.payload.answers.len(),
        manifest.questions.len(),
        candidate
            .benchmark_questions
            .map(|count| format!(" ({count} in the benchmark)"))
            .unwrap_or_default()
    );
    for answer in &candidate.payload.answers {
        println!("  {}  {}", answer.task_id, answer.submitted_answer);
    }
    let commit = candidate.source_commit.as_deref().unwrap_or("unknown");
    println!(
        "Evaluated:  commit {commit}; build contents {}",
        candidate.source_sha256s.join(", ")
    );
    if !candidate.agent_code_pins_source {
        println!(
            "! The agent code URL does not name the evaluated commit. Push the evaluated code to the \
             Space and set AGENT_CODE_URL=https://huggingface.co/spaces/<user>/<space>/tree/{commit}, \
             so the link shows exactly what produced these answers."
        );
    }
    let history = app.store.load_submissions(&args.run_id)?;
    for record in &history {
        println!(
            "Previous attempt {}: {:?} by {} at {}{}",
            record.sequence,
            record.state,
            record.submitted_by,
            record.attempted_at.to_rfc3339(),
            record
                .error
                .as_ref()
                .map(|error| format!(" ({error})"))
                .unwrap_or_default()
        );
    }
    let next = submission::next_attempt(&history);
    let blocking = submission::blocking_attempt(&history).map(|record| record.sequence);
    println!(
        "Candidate:  {}\nCandidate saved to {}\nNext attempt: {next}",
        candidate.sha256,
        path.display()
    );
    if !args.confirm {
        match blocking {
            None => println!(
                "\nDry run: nothing was sent. To send exactly this candidate once, as attempt {next}:\n  gaia-agent submit --run-id {} --confirm --candidate {} --attempt {next}",
                args.run_id,
                candidate.short_digest()
            ),
            Some(blocking) => println!(
                "\nDry run: nothing was sent. Attempt {blocking} may already be on the leaderboard: check it first. \
                 Only if you decide to submit again anyway, this approves exactly one attempt ({next}):\n  \
                 gaia-agent submit --run-id {} --confirm --candidate {} --override-previous {blocking} --attempt {next}",
                args.run_id,
                candidate.short_digest()
            ),
        }
        return Ok(());
    }
    print!(
        "\nThis sends candidate {} to {}/submit once and updates the public leaderboard for `{username}`.\nType the username to confirm: ",
        candidate.short_digest(),
        app.gaia.base_url()
    );
    std::io::stdout().flush()?;
    let mut typed = String::new();
    std::io::stdin().read_line(&mut typed)?;
    let approval = submission::Approval {
        candidate_sha256: args.candidate.unwrap_or_default(),
        typed_username: typed.trim().to_owned(),
        override_of: args.override_previous,
        attempt: args.attempt,
    };
    let operator = format!("cli:{username}");
    let response = submission::submit(
        &app.store,
        &app.gaia,
        &args.run_id,
        &username,
        &agent_code,
        &approval,
        &operator,
    )
    .await?;
    let report = score_report(
        &response,
        candidate.payload.answers.len(),
        candidate.benchmark_questions,
    );
    println!(
        "\nOfficial response for {}: {}\nServer message: {}\n{}",
        response.username,
        report.describe(),
        response.message,
        response.timestamp
    );
    Ok(())
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        format!("{}…", flat.chars().take(max).collect::<String>())
    } else {
        flat
    }
}
