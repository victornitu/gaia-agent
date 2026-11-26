//! Outbound HTTP for model-directed tools, hardened against SSRF.
//!
//! The model chooses URLs, and web pages it reads can try to steer it, so a
//! URL from a tool argument is untrusted input. Three deterministic controls
//! apply to every request made through [`SafeHttp`]:
//!
//! 1. [`validate_url`] accepts only `http`/`https`, a short list of ports, no
//!    embedded credentials, and no IP literal outside the public internet.
//! 2. [`PublicOnlyResolver`] is installed as reqwest's DNS resolver, so the
//!    addresses actually connected to are the filtered ones. A hostname that
//!    resolves to `127.0.0.1` (or any private range) fails, and re-resolving
//!    between check and connect (DNS rebinding) cannot bypass the filter
//!    because there is no separate check.
//! 3. Redirects are followed manually by reqwest's policy hook, re-running
//!    [`validate_url`] and the [`IntegrityPolicy`] on every hop, with a hop
//!    limit.
//!
//! Response bodies are streamed and cut off at a byte limit.
//!
//! Credential-bearing API calls (search providers) use a *second* client,
//! [`SafeHttp::api_client`], that follows no redirects at all. reqwest strips
//! `Authorization` and cookies on a cross-origin redirect, but not custom
//! headers such as Brave's `X-Subscription-Token`, so following a redirect
//! could hand the key to another origin (review finding S-03).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use thiserror::Error;
use url::Url;

use crate::integrity::IntegrityPolicy;

pub const USER_AGENT: &str = concat!(
    "gaia-agent/",
    env!("CARGO_PKG_VERSION"),
    " (Hugging Face Agents Course; +https://huggingface.co/spaces/victornitu/Final_Assignment_Template)"
);

/// Hugging Face Spaces only allow outbound traffic to ports 80, 443 and 8080.
const ALLOWED_PORTS: [u16; 3] = [80, 443, 8080];
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("URL is not allowed: {0}")]
    Forbidden(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("response exceeds the {limit}-byte limit")]
    TooLarge { limit: u64 },
    #[error("HTTP status {status} from {url}")]
    Status { status: u16, url: String },
    #[error("request failed: {0}")]
    Transport(String),
}

impl NetError {
    /// Whether retrying the same request may succeed.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Status { status, .. } => *status == 429 || *status >= 500,
            Self::Transport(_) => true,
            _ => false,
        }
    }
}

/// Whether `ip` is a globally routable unicast address. Anything that could
/// reach the host, its network, cloud metadata services or special-purpose
/// ranges is rejected.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // 169.254/16, including cloud metadata 169.254.169.254
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0 // "this network"
        || (a == 100 && (64..=127).contains(&b)) // carrier-grade NAT 100.64/10
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (18..=19).contains(&b)) // benchmarking 198.18/15
        || a >= 240) // reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // Addresses that embed an IPv4 address are judged by that address.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let segments = ip.segments();
    match segments[0] {
        // 6to4 embeds the IPv4 address in bits 16..48.
        0x2002 => {
            let v4 = Ipv4Addr::new(
                (segments[1] >> 8) as u8,
                segments[1] as u8,
                (segments[2] >> 8) as u8,
                segments[2] as u8,
            );
            return is_public_v4(v4);
        }
        // NAT64 64:ff9b::/96 embeds the IPv4 address in the low 32 bits.
        0x0064 if segments[1] == 0xff9b => {
            let v4 = Ipv4Addr::new(
                (segments[6] >> 8) as u8,
                segments[6] as u8,
                (segments[7] >> 8) as u8,
                segments[7] as u8,
            );
            return is_public_v4(v4);
        }
        _ => {}
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (segments[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
        || (segments[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (segments[0] & 0xffc0) == 0xfec0 // deprecated site-local
        || (segments[0] == 0x2001 && segments[1] == 0x0db8) // documentation
        || (segments[0] == 0x2001 && segments[1] == 0) // Teredo
        || (segments[0] == 0x0100 && segments[1..4] == [0, 0, 0]) // discard-only
        || segments[..6] == [0, 0, 0, 0, 0, 0]) // IPv4-compatible (deprecated)
}

/// Static checks on a URL before any network activity.
pub fn validate_url(url: &Url, allow_private: bool) -> Result<(), NetError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(NetError::Forbidden(format!(
            "scheme `{}` is not allowed",
            url.scheme()
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(NetError::Forbidden(
            "URLs with credentials are not allowed".to_owned(),
        ));
    }
    let host = url
        .host()
        .ok_or_else(|| NetError::InvalidUrl("URL has no host".to_owned()))?;
    if allow_private {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(0);
    if !ALLOWED_PORTS.contains(&port) {
        return Err(NetError::Forbidden(format!("port {port} is not allowed")));
    }
    match host {
        url::Host::Ipv4(ip) if !is_public_v4(ip) => {
            Err(NetError::Forbidden(format!("address {ip} is not public")))
        }
        url::Host::Ipv6(ip) if !is_public_v6(ip) => {
            Err(NetError::Forbidden(format!("address {ip} is not public")))
        }
        url::Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            if domain == "localhost"
                || domain.ends_with(".localhost")
                || domain.ends_with(".internal")
                || domain.ends_with(".local")
            {
                Err(NetError::Forbidden(format!(
                    "host `{domain}` is not public"
                )))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// A DNS resolver that only ever returns public addresses.
#[derive(Clone, Default)]
pub struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let public: Vec<SocketAddr> = resolved.filter(|addr| is_public_ip(addr.ip())).collect();
            if public.is_empty() {
                let error: Box<dyn std::error::Error + Send + Sync> =
                    format!("host `{host}` does not resolve to a public address").into();
                return Err(error);
            }
            let addrs: Addrs = Box::new(public.into_iter());
            Ok(addrs)
        })
    }
}

/// A fetched response body with the metadata tools need.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub final_url: Url,
    pub status: u16,
    pub content_type: Option<String>,
    pub body: bytes::Bytes,
}

/// The HTTP client every model-directed tool uses.
#[derive(Clone)]
pub struct SafeHttp {
    client: reqwest::Client,
    api: reqwest::Client,
    max_bytes: u64,
    allow_private: bool,
    policy: Arc<IntegrityPolicy>,
}

impl SafeHttp {
    /// The production client: public internet only, with the default
    /// integrity policy.
    pub fn new(timeout: Duration, max_bytes: u64) -> Result<Self, NetError> {
        Self::with_policy(timeout, max_bytes, Arc::new(IntegrityPolicy::default()))
    }

    pub fn with_policy(
        timeout: Duration,
        max_bytes: u64,
        policy: Arc<IntegrityPolicy>,
    ) -> Result<Self, NetError> {
        Self::build(timeout, max_bytes, false, policy)
    }

    /// A client that may reach private addresses, for tests against local
    /// mock servers. Never constructed from configuration. The integrity
    /// policy still applies.
    #[doc(hidden)]
    pub fn allowing_private_networks_for_tests(
        timeout: Duration,
        max_bytes: u64,
    ) -> Result<Self, NetError> {
        Self::build(
            timeout,
            max_bytes,
            true,
            Arc::new(IntegrityPolicy::default()),
        )
    }

    #[doc(hidden)]
    pub fn allowing_private_networks_with_policy_for_tests(
        timeout: Duration,
        max_bytes: u64,
        policy: Arc<IntegrityPolicy>,
    ) -> Result<Self, NetError> {
        Self::build(timeout, max_bytes, true, policy)
    }

    fn build(
        timeout: Duration,
        max_bytes: u64,
        allow_private: bool,
        policy: Arc<IntegrityPolicy>,
    ) -> Result<Self, NetError> {
        let hop_policy = policy.clone();
        let redirects = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error(NetError::Forbidden("too many redirects".to_owned()));
            }
            let checked = validate_url(attempt.url(), allow_private).and_then(|()| {
                hop_policy
                    .check_url(attempt.url())
                    .map_err(NetError::Forbidden)
            });
            match checked {
                Ok(()) => attempt.follow(),
                Err(error) => attempt.error(error),
            }
        });
        let builder = |redirect: reqwest::redirect::Policy| {
            let mut builder = reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(timeout)
                .connect_timeout(Duration::from_secs(10))
                .redirect(redirect)
                // A proxy would make the connection decision instead of our resolver.
                .no_proxy();
            if !allow_private {
                builder = builder.dns_resolver(Arc::new(PublicOnlyResolver));
            }
            builder
                .build()
                .map_err(|error| NetError::Transport(error.to_string()))
        };
        Ok(Self {
            client: builder(redirects)?,
            api: builder(reqwest::redirect::Policy::none())?,
            max_bytes,
            allow_private,
            policy,
        })
    }

    pub fn policy(&self) -> &IntegrityPolicy {
        &self.policy
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// GET `url` with bounded retries for transient failures.
    pub async fn get(&self, url: &str) -> Result<Fetched, NetError> {
        let url = Url::parse(url).map_err(|error| NetError::InvalidUrl(error.to_string()))?;
        self.get_url(url, HeaderMap::new()).await
    }

    pub async fn get_url(&self, url: Url, headers: HeaderMap) -> Result<Fetched, NetError> {
        validate_url(&url, self.allow_private)?;
        self.policy.check_url(&url).map_err(NetError::Forbidden)?;
        let mut attempt = 0;
        loop {
            match self.get_once(url.clone(), headers.clone()).await {
                Err((error, retry_after)) if error.is_transient() && attempt < 2 => {
                    attempt += 1;
                    let delay = retry_after
                        .unwrap_or_else(|| Duration::from_millis(500 * 2u64.pow(attempt)))
                        .min(Duration::from_secs(10));
                    tracing::debug!(%url, %error, attempt, "retrying transient HTTP failure");
                    tokio::time::sleep(delay).await;
                }
                Err((error, _)) => return Err(error),
                Ok(fetched) => return Ok(fetched),
            }
        }
    }

    async fn get_once(
        &self,
        url: Url,
        headers: HeaderMap,
    ) -> Result<Fetched, (NetError, Option<Duration>)> {
        let response = self
            .client
            .get(url.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|error| (classify(&error), None))?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .map(Duration::from_secs);
            return Err((
                NetError::Status {
                    status: status.as_u16(),
                    url: response.url().to_string(),
                },
                retry_after,
            ));
        }
        let final_url = response.url().clone();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = read_limited(response, self.max_bytes)
            .await
            .map_err(|error| (error, None))?;
        Ok(Fetched {
            final_url,
            status: status.as_u16(),
            content_type,
            body,
        })
    }

    /// A client for credential-bearing API calls to fixed hosts (search
    /// providers): same resolver and limits, but it follows no redirects, so
    /// a key in a custom header can never be forwarded to another origin.
    pub fn api_client(&self) -> &reqwest::Client {
        &self.api
    }
}

fn classify(error: &reqwest::Error) -> NetError {
    // Our redirect policy and resolver errors surface as reqwest errors; keep
    // their message so the model sees why a URL was refused.
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        message = format!("{message}: {inner}");
        source = inner.source();
    }
    if message.contains("not allowed")
        || message.contains("not available to research tools")
        || message.contains("not public")
        || message.contains("too many redirects")
    {
        NetError::Forbidden(message)
    } else {
        NetError::Transport(message)
    }
}

/// Read a response body, failing as soon as it exceeds `limit` bytes.
pub async fn read_limited(
    response: reqwest::Response,
    limit: u64,
) -> Result<bytes::Bytes, NetError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(NetError::TooLarge { limit });
    }
    let mut body = bytes::BytesMut::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| NetError::Transport(error.to_string()))?;
        if body.len() as u64 + chunk.len() as u64 > limit {
            return Err(NetError::TooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("valid IP")
    }

    #[test]
    fn private_and_special_addresses_are_not_public() {
        for addr in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "192.0.0.8",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "2002:7f00:0001::",
            "64:ff9b::a00:1",
            "2001:db8::1",
            "2001:0::1",
            "::127.0.0.1",
        ] {
            assert!(!is_public_ip(ip(addr)), "{addr} must not be public");
        }
    }

    #[test]
    fn public_addresses_are_public() {
        for addr in [
            "8.8.8.8",
            "1.1.1.1",
            "208.80.154.224",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "2002:0808:0808::",
        ] {
            assert!(is_public_ip(ip(addr)), "{addr} is public");
        }
    }

    fn check(url: &str) -> Result<(), NetError> {
        validate_url(&Url::parse(url).expect("parses"), false)
    }

    #[test]
    fn url_validation_rejects_dangerous_urls() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/",
            "gopher://example.com/",
            "http://localhost/",
            "http://LOCALHOST./admin",
            "http://api.localhost/",
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://0x7f000001/",
            "http://2130706433/",
            "http://user:pass@example.com/",
            "http://example.com:22/",
            "http://metadata.google.internal/",
        ] {
            assert!(check(url).is_err(), "{url} must be rejected");
        }
    }

    #[test]
    fn url_validation_accepts_ordinary_urls() {
        for url in [
            "https://en.wikipedia.org/wiki/Rust",
            "http://example.com:8080/x",
            "https://8.8.8.8/",
        ] {
            assert!(check(url).is_ok(), "{url} is allowed");
        }
    }

    #[tokio::test]
    async fn resolver_refuses_hosts_that_resolve_to_loopback() {
        let resolver = PublicOnlyResolver;
        let name: Name = "localhost".parse().expect("valid name");
        let result = resolver.resolve(name).await;
        assert!(result.is_err());
    }
}
