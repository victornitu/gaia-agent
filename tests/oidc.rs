//! Sign-in with a mock OpenID Connect provider (review finding S-04).
//!
//! The provider is a local mock server with a signing key generated for
//! this test run. These tests exercise our side of the protocol: discovery,
//! PKCE, state, nonce, issuer, audience, expiry, signature, one-time use of
//! the callback, session rotation and administrator authorisation. They do
//! not prove that huggingface.co behaves like the mock; only a deployed
//! Space can show that.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration, Utc};
use gaia_agent::app::App;
use gaia_agent::config::Config;
use gaia_agent::web::{WebState, router};
use openidconnect::core::{
    CoreIdToken, CoreIdTokenClaims, CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey,
};
use openidconnect::{
    Audience, EmptyAdditionalClaims, EndUserUsername, IssuerUrl, JsonWebKeyId, Nonce,
    PrivateSigningKey, StandardClaims, SubjectIdentifier,
};
use rsa::pkcs1::EncodeRsaPrivateKey;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLIENT_ID: &str = "synthetic-client";

fn key_pem() -> &'static str {
    static PEM: OnceLock<String> = OnceLock::new();
    PEM.get_or_init(|| {
        let key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).expect("key");
        key.to_pkcs1_pem(rsa::pkcs1::LineEnding::LF)
            .expect("pem")
            .to_string()
    })
}

fn signing_key() -> CoreRsaPrivateSigningKey {
    CoreRsaPrivateSigningKey::from_pem(key_pem(), Some(JsonWebKeyId::new("k1".into())))
        .expect("key")
}

struct Provider {
    server: MockServer,
}

impl Provider {
    async fn start() -> Self {
        let server = MockServer::start().await;
        Self::mount_metadata(&server).await;
        Self { server }
    }

    /// Discovery document and signing keys.
    async fn mount_metadata(server: &MockServer) {
        let issuer = server.uri();
        Mock::given(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/oauth/authorize"),
                "token_endpoint": format!("{issuer}/oauth/token"),
                "jwks_uri": format!("{issuer}/oauth/jwks"),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["RS256"],
            })))
            .mount(server)
            .await;
        let jwk = serde_json::to_value(signing_key().as_verification_key()).expect("jwk");
        Mock::given(path("/oauth/jwks"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"keys": [jwk]})),
            )
            .mount(server)
            .await;
    }

    /// Answer the next code exchange with `id_token`.
    async fn token(&self, id_token: String) {
        self.server.reset().await;
        Self::mount_metadata(&self.server).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "synthetic-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "id_token": id_token,
            })))
            .mount(&self.server)
            .await;
    }

    async fn code_exchanges(&self) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path() == "/oauth/token")
            .count()
    }
}

struct Claims<'a> {
    issuer: String,
    audience: &'a str,
    nonce: String,
    username: &'a str,
    expires_in: Duration,
}

fn id_token(claims: Claims<'_>) -> String {
    let now = Utc::now();
    let standard = StandardClaims::new(SubjectIdentifier::new("synthetic-subject".into()))
        .set_preferred_username(Some(EndUserUsername::new(claims.username.into())));
    let claims = CoreIdTokenClaims::new(
        IssuerUrl::new(claims.issuer).expect("issuer"),
        vec![Audience::new(claims.audience.into())],
        now + claims.expires_in,
        now - Duration::seconds(5),
        standard,
        EmptyAdditionalClaims {},
    )
    .set_nonce(Some(Nonce::new(claims.nonce)));
    let token = CoreIdToken::new(
        claims,
        &signing_key(),
        CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
        None,
        None,
    )
    .expect("signed");
    serde_json::to_value(&token)
        .expect("json")
        .as_str()
        .expect("compact")
        .to_owned()
}

struct Site {
    app: axum::Router,
    _dir: tempfile::TempDir,
    _api: MockServer,
}

async fn site(provider: &Provider) -> Site {
    let api = MockServer::start().await;
    Mock::given(path("/questions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&api)
        .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let env: HashMap<String, String> = [
        ("GAIA_API_URL", api.uri()),
        ("DATA_DIR", dir.path().display().to_string()),
        ("PYTHON_SANDBOX", "off".to_owned()),
        ("OAUTH_CLIENT_ID", CLIENT_ID.to_owned()),
        ("OPENID_PROVIDER_URL", provider.server.uri()),
        ("PUBLIC_URL", "https://example.hf.space".to_owned()),
        ("ADMIN_USERS", "victornitu".to_owned()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    let app = App::new(Config::from(&env).expect("config")).expect("app");
    Site {
        app: router(Arc::new(WebState::new(app).expect("state"))),
        _dir: dir,
        _api: api,
    }
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    cookie: Option<String>,
}

async fn get(site: &Site, uri: &str, cookie: Option<&str>) -> Reply {
    let mut request = Request::get(uri);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = site
        .app
        .clone()
        .oneshot(request.body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let header_text = |name| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    Reply {
        status: response.status(),
        location: header_text(header::LOCATION),
        cookie: header_text(header::SET_COOKIE)
            .and_then(|value| value.split(';').next().map(str::to_owned)),
    }
}

/// Start a login; return the session cookie and the state and nonce sent to
/// the provider.
async fn begin(site: &Site) -> (String, String, String, url::Url) {
    let reply = get(site, "/login", None).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let location = url::Url::parse(&reply.location.expect("redirect")).expect("url");
    let param = |name: &str| {
        location
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .unwrap_or_else(|| panic!("{name} missing from {location}"))
    };
    (
        reply.cookie.expect("session"),
        param("state"),
        param("nonce"),
        location,
    )
}

fn good<'a>(provider: &Provider, nonce: &str) -> Claims<'a> {
    Claims {
        issuer: provider.server.uri(),
        audience: CLIENT_ID,
        nonce: nonce.to_owned(),
        username: "victornitu",
        expires_in: Duration::minutes(5),
    }
}

#[tokio::test]
async fn a_valid_sign_in_grants_the_administrator_access() {
    let provider = Provider::start().await;
    let site = site(&provider).await;
    let (cookie, state, nonce, location) = begin(&site).await;
    assert!(
        location
            .as_str()
            .starts_with(&format!("{}/oauth/authorize", provider.server.uri()))
    );
    assert!(
        location
            .query_pairs()
            .any(|(key, value)| key == "code_challenge_method" && value == "S256")
    );
    assert!(
        location
            .query_pairs()
            .any(|(key, _)| key == "code_challenge")
    );

    assert_eq!(
        get(&site, "/runs", Some(&cookie)).await.status,
        StatusCode::UNAUTHORIZED
    );
    provider.token(id_token(good(&provider, &nonce))).await;
    let reply = get(
        &site,
        &format!("/oauth/callback?code=c1&state={state}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "signed in");
    let rotated = reply.cookie.expect("the session id is rotated at sign-in");
    assert_ne!(rotated, cookie);
    assert_eq!(
        get(&site, "/runs", Some(&rotated)).await.status,
        StatusCode::OK
    );
    // The pre-login session id no longer carries any privilege.
    assert_eq!(
        get(&site, "/runs", Some(&cookie)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_signed_in_non_administrator_cannot_see_runs() {
    let provider = Provider::start().await;
    let site = site(&provider).await;
    let (cookie, state, nonce, _) = begin(&site).await;
    provider
        .token(id_token(Claims {
            username: "someone-else",
            ..good(&provider, &nonce)
        }))
        .await;
    let reply = get(
        &site,
        &format!("/oauth/callback?code=c1&state={state}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let session = reply.cookie.expect("session");
    assert_eq!(
        get(&site, "/runs", Some(&session)).await.status,
        StatusCode::FORBIDDEN
    );
}

/// Builds the claims of a test case from the provider and the login nonce.
type ClaimsFor = Box<dyn Fn(&Provider, &str) -> Claims<'static>>;

#[tokio::test]
async fn forged_or_mismatched_tokens_are_rejected() {
    let provider = Provider::start().await;
    let site = site(&provider).await;
    let cases: Vec<(&str, ClaimsFor)> = vec![
        (
            "wrong nonce",
            Box::new(|p: &Provider, _: &str| Claims {
                nonce: "replayed".into(),
                ..good(p, "x")
            }),
        ),
        (
            "wrong audience",
            Box::new(|p: &Provider, n: &str| Claims {
                audience: "another-client",
                ..good(p, n)
            }),
        ),
        (
            "wrong issuer",
            Box::new(|p: &Provider, n: &str| Claims {
                issuer: "https://evil.example".into(),
                ..good(p, n)
            }),
        ),
        (
            "expired",
            Box::new(|p: &Provider, n: &str| Claims {
                expires_in: Duration::minutes(-10),
                ..good(p, n)
            }),
        ),
    ];
    for (label, make) in cases {
        let (cookie, state, nonce, _) = begin(&site).await;
        provider.token(id_token(make(&provider, &nonce))).await;
        let reply = get(
            &site,
            &format!("/oauth/callback?code=c1&state={state}"),
            Some(&cookie),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{label}");
    }
    // A token signed by a different key.
    let (cookie, state, nonce, _) = begin(&site).await;
    let other = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).expect("key");
    let other = CoreRsaPrivateSigningKey::from_pem(
        &other.to_pkcs1_pem(rsa::pkcs1::LineEnding::LF).expect("pem"),
        Some(JsonWebKeyId::new("k1".into())),
    )
    .expect("key");
    let now = Utc::now();
    let forged = CoreIdToken::new(
        CoreIdTokenClaims::new(
            IssuerUrl::new(provider.server.uri()).expect("issuer"),
            vec![Audience::new(CLIENT_ID.into())],
            now + Duration::minutes(5),
            now,
            StandardClaims::new(SubjectIdentifier::new("s".into()))
                .set_preferred_username(Some(EndUserUsername::new("victornitu".into()))),
            EmptyAdditionalClaims {},
        )
        .set_nonce(Some(Nonce::new(nonce))),
        &other,
        CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
        None,
        None,
    )
    .expect("signed");
    let compact = serde_json::to_value(&forged)
        .expect("json")
        .as_str()
        .expect("str")
        .to_owned();
    provider.token(compact).await;
    let reply = get(
        &site,
        &format!("/oauth/callback?code=c1&state={state}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "foreign signature");
}

#[tokio::test]
async fn state_mismatch_and_replayed_callbacks_are_rejected_before_any_exchange() {
    let provider = Provider::start().await;
    let site = site(&provider).await;
    let (cookie, _state, nonce, _) = begin(&site).await;
    provider.token(id_token(good(&provider, &nonce))).await;
    let reply = get(&site, "/oauth/callback?code=c1&state=forged", Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        provider.code_exchanges().await,
        0,
        "no code exchange on a state mismatch"
    );

    // A completed callback cannot be replayed: the pending login is gone.
    let (cookie, state, nonce, _) = begin(&site).await;
    provider.token(id_token(good(&provider, &nonce))).await;
    let first = get(
        &site,
        &format!("/oauth/callback?code=c1&state={state}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(first.status, StatusCode::SEE_OTHER);
    let session = first.cookie.expect("session");
    let replay = get(
        &site,
        &format!("/oauth/callback?code=c1&state={state}"),
        Some(&session),
    )
    .await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
    // A callback without any login in progress.
    let stray = get(
        &site,
        &format!("/oauth/callback?code=c1&state={state}"),
        None,
    )
    .await;
    assert_eq!(stray.status, StatusCode::UNAUTHORIZED);
}
