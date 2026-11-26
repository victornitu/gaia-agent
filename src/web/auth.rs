//! Sign-in with Hugging Face (OpenID Connect) and authorization.
//!
//! A Space with `hf_oauth: true` receives `OAUTH_CLIENT_ID`,
//! `OAUTH_CLIENT_SECRET` and `OPENID_PROVIDER_URL`. The flow:
//!
//! 1. `/login` discovers the provider, creates a PKCE verifier, a CSRF
//!    `state` and a `nonce`, stores them in the server-side session and
//!    redirects to Hugging Face.
//! 2. `/oauth/callback` checks `state`, exchanges the code (with the PKCE
//!    verifier and client secret, server to server), and verifies the ID
//!    token's signature, issuer, audience, expiry and nonce.
//! 3. The verified `preferred_username` is stored in the session, whose id
//!    is rotated to prevent fixation.
//!
//! Identity comes only from the verified ID token, never from anything the
//! browser sends. Authorization is a separate, deterministic check: the
//! username must be in the administrator list.

use std::sync::Arc;

use openidconnect::core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointMaybeSet, EndpointNotSet,
    EndpointSet, IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
    TokenResponse,
};
use serde::{Deserialize, Serialize};
use tower_sessions::Session;

use crate::config::{AuthMode, OAuthConfig, WebConfig};

pub const USER_KEY: &str = "user";
const LOGIN_KEY: &str = "oidc_login";
const CSRF_KEY: &str = "csrf";

type DiscoveredClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct User {
    pub username: String,
    pub name: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct PendingLogin {
    state: String,
    nonce: String,
    verifier: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("sign-in is not configured")]
    NotConfigured,
    #[error("sign-in failed: {0}")]
    Failed(String),
}

/// The HTTP client openidconnect uses: our reqwest, without redirects (an
/// OAuth endpoint redirecting is a red flag, never something to follow).
#[derive(Clone)]
pub struct OidcHttp(reqwest::Client);

impl OidcHttp {
    pub fn new() -> Result<Self, AuthError> {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map(Self)
            .map_err(|error| AuthError::Failed(error.to_string()))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct HttpError(String);

impl<'c> openidconnect::AsyncHttpClient<'c> for OidcHttp {
    type Error = HttpError;
    type Future = std::pin::Pin<
        Box<dyn Future<Output = Result<openidconnect::HttpResponse, HttpError>> + Send + 'c>,
    >;

    fn call(&'c self, request: openidconnect::HttpRequest) -> Self::Future {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let response = self
                .0
                .request(parts.method, parts.uri.to_string())
                .headers(parts.headers)
                .body(body)
                .send()
                .await
                .map_err(|error| HttpError(error.to_string()))?;
            let mut builder = http::Response::builder().status(response.status());
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            let body = response
                .bytes()
                .await
                .map_err(|error| HttpError(error.to_string()))?;
            builder
                .body(body.to_vec())
                .map_err(|error| HttpError(error.to_string()))
        })
    }
}

/// OpenID Connect client for Hugging Face.
#[derive(Clone)]
pub struct Oidc {
    config: OAuthConfig,
    redirect_url: String,
    http: OidcHttp,
    client: Arc<tokio::sync::OnceCell<DiscoveredClient>>,
}

impl Oidc {
    pub fn new(web: &WebConfig) -> Result<Option<Self>, AuthError> {
        if web.auth != AuthMode::HuggingFace {
            return Ok(None);
        }
        let config = web.oauth.clone().ok_or(AuthError::NotConfigured)?;
        let base = web.public_url.clone().ok_or_else(|| {
            AuthError::Failed("PUBLIC_URL or SPACE_HOST is required for OAuth".to_owned())
        })?;
        Ok(Some(Self {
            config,
            redirect_url: format!("{}/oauth/callback", base.trim_end_matches('/')),
            http: OidcHttp::new()?,
            client: Arc::default(),
        }))
    }

    /// Discover the provider once and reuse the client.
    async fn client(&self) -> Result<&DiscoveredClient, AuthError> {
        self.client
            .get_or_try_init(|| async {
                let issuer = IssuerUrl::new(self.config.provider_url.clone())
                    .map_err(|error| AuthError::Failed(error.to_string()))?;
                let metadata = CoreProviderMetadata::discover_async(issuer, &self.http)
                    .await
                    .map_err(|error| AuthError::Failed(format!("provider discovery: {error}")))?;
                let redirect = RedirectUrl::new(self.redirect_url.clone())
                    .map_err(|error| AuthError::Failed(error.to_string()))?;
                Ok(CoreClient::from_provider_metadata(
                    metadata,
                    ClientId::new(self.config.client_id.clone()),
                    self.config
                        .client_secret
                        .as_ref()
                        .map(|secret| ClientSecret::new(secret.expose().to_owned())),
                )
                .set_redirect_uri(redirect))
            })
            .await
    }

    /// Start a login: remember state, nonce and PKCE verifier; return the
    /// provider URL to redirect to.
    pub async fn begin(&self, session: &Session) -> Result<String, AuthError> {
        let client = self.client().await?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = client.authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        );
        for scope in self.config.scopes.iter().filter(|scope| *scope != "openid") {
            request = request.add_scope(Scope::new(scope.clone()));
        }
        let (url, state, nonce) = request.set_pkce_challenge(challenge).url();
        let pending = PendingLogin {
            state: state.secret().clone(),
            nonce: nonce.secret().clone(),
            verifier: verifier.secret().clone(),
        };
        session
            .insert(LOGIN_KEY, pending)
            .await
            .map_err(|error| AuthError::Failed(error.to_string()))?;
        Ok(url.to_string())
    }

    /// Finish a login. The pending login is removed first so a callback can
    /// be used at most once.
    pub async fn finish(
        &self,
        session: &Session,
        code: &str,
        state: &str,
    ) -> Result<User, AuthError> {
        let pending: PendingLogin = session
            .remove(LOGIN_KEY)
            .await
            .map_err(|error| AuthError::Failed(error.to_string()))?
            .ok_or_else(|| {
                AuthError::Failed("no sign-in in progress (cookies blocked?)".to_owned())
            })?;
        if !constant_time_eq(pending.state.as_bytes(), state.as_bytes()) {
            return Err(AuthError::Failed("state mismatch".to_owned()));
        }
        let client = self.client().await?;
        let token = client
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .map_err(|error| AuthError::Failed(error.to_string()))?
            .set_pkce_verifier(PkceCodeVerifier::new(pending.verifier))
            .request_async(&self.http)
            .await
            .map_err(|error| AuthError::Failed(format!("code exchange: {error}")))?;
        let id_token = token
            .id_token()
            .ok_or_else(|| AuthError::Failed("no ID token in response".to_owned()))?;
        let claims = id_token
            .claims(&client.id_token_verifier(), &Nonce::new(pending.nonce))
            .map_err(|error| AuthError::Failed(format!("ID token rejected: {error}")))?;
        let username = claims
            .preferred_username()
            .map(|name| name.as_str().to_owned())
            .ok_or_else(|| AuthError::Failed("ID token has no preferred_username".to_owned()))?;
        let name = claims
            .name()
            .and_then(|name| name.get(None))
            .map(|name| name.as_str().to_owned());
        let user = User { username, name };
        // Rotate the session id at the privilege change.
        session
            .cycle_id()
            .await
            .map_err(|error| AuthError::Failed(error.to_string()))?;
        session
            .insert(USER_KEY, &user)
            .await
            .map_err(|error| AuthError::Failed(error.to_string()))?;
        Ok(user)
    }
}

/// The signed-in user, if any.
pub async fn current_user(auth: &AuthMode, session: &Session) -> Option<User> {
    match auth {
        AuthMode::LocalDev { user } => Some(User {
            username: user.clone(),
            name: Some("local development".to_owned()),
        }),
        AuthMode::Disabled => None,
        AuthMode::HuggingFace => session.get::<User>(USER_KEY).await.ok().flatten(),
    }
}

/// Whether `user` may start billable runs and submit.
pub fn is_admin(web: &WebConfig, user: &User) -> bool {
    match &web.auth {
        AuthMode::LocalDev { user: local } => &user.username == local,
        AuthMode::HuggingFace => web
            .admins
            .iter()
            .any(|admin| admin.eq_ignore_ascii_case(&user.username)),
        AuthMode::Disabled => false,
    }
}

/// The session's CSRF token, created on first use.
pub async fn csrf_token(session: &Session) -> String {
    if let Ok(Some(token)) = session.get::<String>(CSRF_KEY).await {
        return token;
    }
    let token = hex::encode(rand::random::<[u8; 32]>());
    let _ = session.insert(CSRF_KEY, &token).await;
    token
}

pub async fn verify_csrf(session: &Session, submitted: &str) -> bool {
    match session.get::<String>(CSRF_KEY).await {
        Ok(Some(expected)) => constant_time_eq(expected.as_bytes(), submitted.as_bytes()),
        _ => false,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn web(auth: AuthMode, admins: &[&str]) -> WebConfig {
        WebConfig {
            bind: "127.0.0.1:7860".parse().expect("addr"),
            auth,
            admins: admins.iter().map(|name| (*name).to_owned()).collect(),
            public_url: None,
            oauth: None,
            space_id: None,
        }
    }

    #[test]
    fn only_listed_users_are_admins() {
        let config = web(AuthMode::HuggingFace, &["victornitu"]);
        assert!(is_admin(
            &config,
            &User {
                username: "victornitu".into(),
                name: None
            }
        ));
        assert!(is_admin(
            &config,
            &User {
                username: "VictorNitu".into(),
                name: None
            }
        ));
        assert!(!is_admin(
            &config,
            &User {
                username: "someone-else".into(),
                name: None
            }
        ));
        let disabled = web(AuthMode::Disabled, &["victornitu"]);
        assert!(!is_admin(
            &disabled,
            &User {
                username: "victornitu".into(),
                name: None
            }
        ));
    }

    #[test]
    fn constant_time_comparison() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
