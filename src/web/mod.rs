//! The web application: a small server-rendered Axum app for a Hugging Face
//! Docker Space.
//!
//! Access model:
//! * anyone may view the dashboard and the (public) question list;
//! * run results, traces, exports, starting runs and submitting require a
//!   signed-in administrator, because they expose generated answers or
//!   spend the operator's API budget;
//! * every state-changing request is a POST carrying a per-session CSRF
//!   token.

pub mod auth;
mod pages;

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_sessions::cookie::SameSite;
use tower_sessions::{Expiry, MemoryStore, SessionManagerLayer};

use crate::app::App;
use crate::config::AuthMode;
use crate::eval::runner::{Evaluator, RunControl};
use crate::gaia::Question;

/// Progress of a background evaluation, for the run page.
#[derive(Clone, Debug, Default)]
pub struct JobProgress {
    pub total: usize,
    pub pending_at_start: usize,
    pub finished: usize,
    pub running: BTreeSet<String>,
    pub done: bool,
    pub error: Option<String>,
}

pub struct Job {
    pub run_id: String,
    pub control: RunControl,
    pub progress: Arc<Mutex<JobProgress>>,
}

pub struct WebState {
    pub app: App,
    pub oidc: Option<auth::Oidc>,
    /// At most one evaluation runs at a time: a cost and rate-limit guard.
    pub job: Mutex<Option<Job>>,
    questions: tokio::sync::Mutex<Option<(Instant, Vec<Question>)>>,
    evaluator: tokio::sync::OnceCell<Arc<Evaluator>>,
}

pub type SharedState = Arc<WebState>;

impl WebState {
    pub fn new(app: App) -> anyhow::Result<Self> {
        let oidc = auth::Oidc::new(&app.config.web)?;
        Ok(Self {
            app,
            oidc,
            job: Mutex::new(None),
            questions: Default::default(),
            evaluator: Default::default(),
        })
    }

    /// Questions, cached for ten minutes.
    pub async fn questions(&self) -> Result<Vec<Question>, AppError> {
        let mut cache = self.questions.lock().await;
        if let Some((fetched, questions)) = cache.as_ref()
            && fetched.elapsed() < Duration::from_secs(600)
        {
            return Ok(questions.clone());
        }
        let questions = self
            .app
            .gaia
            .questions()
            .await
            .map_err(|error| AppError::Upstream(error.to_string()))?;
        *cache = Some((Instant::now(), questions.clone()));
        Ok(questions)
    }

    /// The evaluator, connecting the model on first use.
    pub async fn evaluator(&self) -> Result<Arc<Evaluator>, AppError> {
        self.evaluator
            .get_or_try_init(|| async {
                self.app
                    .evaluator()
                    .map(Arc::new)
                    .map_err(|error| AppError::Unavailable(format!("{error:#}")))
            })
            .await
            .cloned()
    }

    pub fn active_run(&self) -> Option<(String, JobProgress)> {
        let job = self.job.lock().ok()?;
        let job = job.as_ref()?;
        let progress = job.progress.lock().ok()?.clone();
        (!progress.done).then(|| (job.run_id.clone(), progress))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("sign in to continue")]
    Unauthenticated,
    #[error("this action is restricted to the Space administrators")]
    Forbidden,
    #[error("the form expired or was not submitted from this site; reload the page and try again")]
    Csrf,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Conflict(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("upstream error: {0}")]
    Upstream(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<crate::eval::store::StoreError> for AppError {
    fn from(error: crate::eval::store::StoreError) -> Self {
        match error {
            crate::eval::store::StoreError::NotFound(id)
            | crate::eval::store::StoreError::InvalidId(id) => Self::NotFound(id),
            busy @ crate::eval::store::StoreError::Busy(_) => Self::Conflict(busy.to_string()),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::Forbidden | Self::Csrf => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status.is_server_error() {
            tracing::error!(error = %self, "request failed");
        }
        let body = pages::error_page(status, &self.to_string());
        (status, Html(body)).into_response()
    }
}

/// Security headers on every response. The CSP allows only our own
/// stylesheet and no scripts; `frame-ancestors` permits the Hugging Face
/// Space page to embed the app.
fn security_headers(router: Router) -> Router {
    let header = |name: header::HeaderName, value: &'static str| {
        SetResponseHeaderLayer::overriding(name, HeaderValue::from_static(value))
    };
    router
        .layer(header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'self'; img-src 'self' data:; form-action 'self' https://huggingface.co; base-uri 'none'; frame-ancestors 'self' https://huggingface.co",
        ))
        .layer(header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(header(header::REFERRER_POLICY, "same-origin"))
        .layer(header(header::CACHE_CONTROL, "no-store"))
}

pub fn router(state: SharedState) -> Router {
    let config = &state.app.config.web;
    // Inside the Space iframe the cookie is third-party: it must be
    // `SameSite=None; Secure`. Local development over plain HTTP uses Lax.
    let local = matches!(config.auth, AuthMode::LocalDev { .. } | AuthMode::Disabled)
        && config.space_id.is_none();
    let sessions = SessionManagerLayer::new(MemoryStore::default())
        .with_name("gaia_session")
        .with_http_only(true)
        .with_secure(!local)
        .with_same_site(if local { SameSite::Lax } else { SameSite::None })
        .with_expiry(Expiry::OnInactivity(
            tower_sessions::cookie::time::Duration::hours(8),
        ));

    let routes = Router::new()
        .route("/", get(pages::dashboard))
        .route("/healthz", get(|| async { "ok" }))
        .route("/static/app.css", get(pages::stylesheet))
        .route("/questions", get(pages::questions))
        .route("/questions/{task_id}/solve", post(pages::solve_question))
        .route("/runs", get(pages::runs).post(pages::start_run))
        .route("/runs/{run_id}", get(pages::run))
        .route("/runs/{run_id}/cancel", post(pages::cancel_run))
        .route("/runs/{run_id}/abort", post(pages::abort_run))
        .route("/runs/{run_id}/resume", post(pages::resume_run))
        .route("/runs/{run_id}/export", get(pages::export_run))
        .route("/runs/{run_id}/tasks/{task_id}", get(pages::task))
        .route(
            "/runs/{run_id}/submit",
            get(pages::submit_review).post(pages::submit),
        )
        .route("/login", get(pages::login))
        .route("/oauth/callback", get(pages::oauth_callback))
        .route("/logout", post(pages::logout))
        .layer(sessions)
        .layer(RequestBodyLimitLayer::new(64 * 1024))
        .with_state(state);
    security_headers(routes)
}

pub async fn serve(app: App) -> anyhow::Result<()> {
    let recovered = app.store.recover_interrupted()?;
    if !recovered.is_empty() {
        tracing::warn!(
            ?recovered,
            "runs interrupted by a restart are marked resumable"
        );
    }
    let bind = app.config.web.bind;
    if let AuthMode::LocalDev { user } = &app.config.web.auth {
        tracing::warn!(%user, "LOCAL DEVELOPMENT authentication: every request is treated as this user");
    }
    let state = Arc::new(WebState::new(app)?);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, "listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

/// Map of task id to question, for templates.
pub fn index_questions(questions: &[Question]) -> HashMap<&str, &Question> {
    questions
        .iter()
        .map(|question| (question.task_id.as_str(), question))
        .collect()
}
