//! HTTP boundary tests: who may see and do what.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gaia_agent::app::App;
use gaia_agent::config::Config;
use gaia_agent::web::{WebState, router};
use http_body_util::BodyExt;
use tower::ServiceExt;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Site {
    app: axum::Router,
    store: gaia_agent::eval::store::RunStore,
    _dir: tempfile::TempDir,
    _api: MockServer,
    run_id: String,
}

async fn site(extra: &[(&str, &str)]) -> Site {
    let api = MockServer::start().await;
    let questions = serde_json::json!([
        {"task_id": "t1", "question": "<script>alert('xss')</script> What is 2+2?", "Level": "1", "file_name": ""}
    ]);
    Mock::given(path("/questions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(questions))
        .mount(&api)
        .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut env: HashMap<String, String> = [
        ("GAIA_API_URL", api.uri()),
        ("DATA_DIR", dir.path().display().to_string()),
        ("PYTHON_SANDBOX", "off".to_owned()),
        ("ANTHROPIC_API_KEY", String::new()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    for (key, value) in extra {
        env.insert((*key).to_owned(), (*value).to_owned());
    }
    let config = Config::from(&env).expect("config");
    let app = App::new(config).expect("app");
    // A finished run with an answer, which must not be visible publicly.
    let question = gaia_agent::gaia::Question {
        task_id: "t1".into(),
        question: "q".into(),
        level: None,
        file_name: String::new(),
    };
    let manifest = app
        .store
        .create("mock", serde_json::json!({}), vec![question], None)
        .expect("run");
    let store = app.store.clone();
    let state = Arc::new(WebState::new(app).expect("state"));
    Site {
        app: router(state),
        store,
        _dir: dir,
        _api: api,
        run_id: manifest.id,
    }
}

async fn get(site: &Site, uri: &str, cookie: Option<&str>) -> (StatusCode, String, Option<String>) {
    let mut request = Request::get(uri);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(site, request.body(Body::empty()).expect("request")).await
}

async fn post(
    site: &Site,
    uri: &str,
    form: &str,
    cookie: Option<&str>,
) -> (StatusCode, String, Option<String>) {
    let mut request =
        Request::post(uri).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(
        site,
        request.body(Body::from(form.to_owned())).expect("request"),
    )
    .await
}

async fn send(site: &Site, request: Request<Body>) -> (StatusCode, String, Option<String>) {
    let response = site.app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::to_owned);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned(), cookie)
}

#[tokio::test]
async fn public_pages_are_readable_and_escaped() {
    let site = site(&[]).await;
    let (status, body, _) = get(&site, "/", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("GAIA benchmark agent"));
    let (status, body, _) = get(&site, "/questions", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("<script>alert"),
        "question text must be escaped"
    );
    assert!(
        body.contains("&lt;script&gt;") || body.contains("&#60;script&#62;"),
        "{body}"
    );
    let (status, _, _) = get(&site, "/healthz", None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn security_headers_are_set() {
    let site = site(&[]).await;
    let response = site
        .app
        .clone()
        .oneshot(Request::get("/").body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let headers = response.headers();
    let csp = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(csp.contains("default-src 'none'"));
    assert!(!csp.contains("script-src"), "no scripts are allowed at all");
    assert_eq!(
        headers
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
}

#[tokio::test]
async fn run_data_and_actions_require_an_administrator() {
    let site = site(&[]).await;
    let run = format!("/runs/{}", site.run_id);
    for uri in [
        "/runs",
        run.as_str(),
        &format!("{run}/export"),
        &format!("{run}/tasks/t1"),
        &format!("{run}/submit"),
    ] {
        let (status, body, _) = get(&site, uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
    }
    for (uri, form) in [
        ("/runs".to_owned(), "csrf=x&scope=all"),
        (
            format!("{run}/submit"),
            "csrf=x&confirm_username=victornitu&acknowledge=yes",
        ),
        (format!("{run}/resume"), "csrf=x"),
        ("/questions/t1/solve".to_owned(), "csrf=x"),
    ] {
        let (status, _, _) = post(&site, &uri, form, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
}

#[tokio::test]
async fn huggingface_mode_does_not_trust_client_supplied_identity() {
    let site = site(&[
        ("OAUTH_CLIENT_ID", "client"),
        ("OAUTH_CLIENT_SECRET", "secret-value-123"),
        ("PUBLIC_URL", "https://example.hf.space"),
        ("ADMIN_USERS", "victornitu"),
    ])
    .await;
    let request = Request::get("/runs")
        .header("X-Forwarded-User", "victornitu")
        .header("X-Hf-Username", "victornitu")
        .header(header::COOKIE, "user=victornitu; gaia_session=forged")
        .body(Body::empty())
        .expect("request");
    let (status, _, _) = send(&site, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body, _) = get(&site, "/", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Sign in with Hugging Face"));
}

#[tokio::test]
async fn local_dev_admin_still_needs_a_csrf_token() {
    let site = site(&[("AUTH_MODE", "local-dev")]).await;
    let (status, body, cookie) = get(&site, "/runs", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cookie = cookie.expect("session cookie");
    let token = body
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("token")
        .to_owned();

    let (status, _, _) = post(&site, "/runs", "csrf=forged&scope=all", Some(&cookie)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = post(&site, "/runs", &format!("csrf={token}&scope=all"), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a token without its session is useless"
    );
    // With both, the request is authorised; it then fails only because no
    // model key is configured in this test, and no run is created.
    let (status, body, _) = post(
        &site,
        "/runs",
        &format!("csrf={token}&scope=all"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");

    let (status, body, _) = get(
        &site,
        &format!("/runs/{}/submit", site.run_id),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Cannot submit"),
        "an empty run cannot be submitted: {body}"
    );
    let (status, _, _) = post(
        &site,
        &format!("/runs/{}/submit", site.run_id),
        &format!("csrf={token}&confirm_username=wrong&acknowledge=yes"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the typed username must match"
    );
}

#[tokio::test]
async fn invalid_run_ids_are_not_found() {
    let site = site(&[("AUTH_MODE", "local-dev")]).await;
    let (_, _, cookie) = get(&site, "/", None).await;
    for uri in [
        "/runs/..%2F..%2Fetc",
        "/runs/20261126T193000Z-zzzzzz",
        "/runs/does-not-exist/export",
    ] {
        let (status, _, _) = get(&site, uri, cookie.as_deref()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
}

/// SUB-P2-01 through the web form: the page computes the blocking attempt
/// from the whole history (the latest record alone used to hide it), scopes
/// the acknowledgement to the next attempt, and a form reviewed against an
/// older history sends nothing.
#[tokio::test]
async fn the_web_form_scopes_an_acknowledgement_to_one_attempt() {
    use gaia_agent::eval::store::{RunStatus, SubmissionRecord, SubmissionState};
    let site = site(&[
        ("AUTH_MODE", "local-dev"),
        (
            "AGENT_CODE_URL",
            "https://huggingface.co/spaces/someone/space/tree/main",
        ),
    ])
    .await;
    let result: gaia_agent::agent::TaskResult = serde_json::from_value(serde_json::json!({
        "task_id": "t1", "question": "q", "attachment": null, "model": "mock",
        "status": "answered", "answer": "4", "raw_answer": "4", "final_message": null,
        "error": null, "started_at": "2026-11-27T00:00:00Z", "finished_at": "2026-11-27T00:00:01Z",
        "duration_ms": 1000, "input_tokens": 1, "output_tokens": 1, "estimated_cost_usd": null,
        "model_calls": 1, "tool_calls": 0, "skipped_tool_calls": 0, "attempts": 1, "trace": []
    }))
    .expect("result");
    site.store
        .save_attempt(&site.run_id, &result)
        .expect("saved");
    site.store
        .set_status(&site.run_id, RunStatus::Completed)
        .expect("status");
    for (sequence, state) in [
        (1, SubmissionState::Uncertain),
        (2, SubmissionState::Rejected),
    ] {
        site.store
            .create_submission(
                &site.run_id,
                &SubmissionRecord {
                    sequence,
                    state,
                    submitted_by: "test".into(),
                    attempted_at: chrono::Utc::now(),
                    completed_at: None,
                    candidate_sha256: String::new(),
                    payload: gaia_agent::gaia::Submission {
                        username: "local-dev".into(),
                        agent_code: String::new(),
                        answers: vec![],
                    },
                    response: None,
                    error: None,
                    override_of: None,
                },
            )
            .expect("record");
    }
    let (_, home, cookie) = get(&site, "/runs", None).await;
    let cookie = cookie.expect("session");
    let token = home
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("token")
        .to_owned();
    let (status, page, _) = get(
        &site,
        &format!("/runs/{}/submit", site.run_id),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("name=\"override_of\" value=\"1\""), "{page}");
    assert!(page.contains("name=\"attempt\" value=\"3\""));
    assert!(page.contains("approves attempt 3 only"));
    let candidate = page
        .split("name=\"candidate\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("candidate")
        .to_owned();
    // A form reviewed when attempt 2 was next: refused, nothing sent.
    let (_, body, _) = post(
        &site,
        &format!("/runs/{}/submit", site.run_id),
        &format!(
            "csrf={token}&candidate={candidate}&confirm_username=local-dev&acknowledge=yes&override_of=1&attempt=2"
        ),
        Some(&cookie),
    )
    .await;
    assert!(body.contains("history has changed"), "{body}");
    let posts = site
        ._api
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .count();
    assert_eq!(posts, 0);
    assert_eq!(
        site.store
            .load_submissions(&site.run_id)
            .expect("history")
            .len(),
        2
    );
}
