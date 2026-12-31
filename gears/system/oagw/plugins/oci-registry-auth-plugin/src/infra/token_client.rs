//! Token requests over HTTPS.

use std::time::Duration;

use async_trait::async_trait;
use http::StatusCode;
use http::header::AUTHORIZATION;
use oagw_sdk::plugin::PluginError;
use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use toolkit_http::{HttpClient, HttpClientBuilder, HttpClientConfig, HttpError};
use tower::ServiceExt;
use tower::util::BoxCloneService;
use url::Url;
use zeroize::Zeroizing;

use crate::domain::{IssuedToken, TokenClient, TokenRequest};

/// The most the client reads of a token response.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// How long a token lives when the endpoint does not say, by the token
/// specification of the distribution project.
const DEFAULT_LIFETIME_SECS: u64 = 60;

/// Calls token endpoints over HTTPS only and follows no redirect: either
/// would let someone other than the allowed host receive the password.
pub struct HttpTokenClient {
    http: HttpClient,
    /// For the whole exchange: the limits of `http` end at the response head.
    timeout: Duration,
}

impl HttpTokenClient {
    /// `ca_pem` holds certificate authorities to trust besides the default
    /// ones; `timeout` limits an exchange with its retries.
    ///
    /// # Errors
    /// An unusable `ca_pem`.
    pub fn new(timeout: Duration, ca_pem: Option<&[u8]>) -> Result<Self, HttpError> {
        let mut builder = HttpClientBuilder::with_config(HttpClientConfig::token_endpoint())
            .deny_insecure_http()
            .no_redirects()
            .timeout(timeout)
            .total_timeout(timeout)
            .max_body_size(MAX_RESPONSE_BYTES)
            // OAGW limits the requests; one more limit here would fail a
            // burst of cold repositories.
            .concurrency_limit(None)
            // Sensitive: no layer below prints it, and HTTP/2 does not index it.
            .with_auth_layer(|service| {
                BoxCloneService::new(service.map_request(|mut request: http::Request<_>| {
                    if let Some(value) = request.headers_mut().get_mut(AUTHORIZATION) {
                        value.set_sensitive(true);
                    }
                    request
                }))
            });
        if let Some(pem) = ca_pem {
            builder = builder.add_root_certificates_pem(pem)?;
        }
        Ok(Self {
            http: builder.build()?,
            timeout,
        })
    }
}

/// The response of a token endpoint. A `Debug` would show the token.
#[derive(Deserialize)]
struct TokenResponse {
    token: Option<Zeroizing<String>>,
    access_token: Option<Zeroizing<String>>,
    expires_in: Option<u64>,
    /// RFC 3339; `expires_in` counts from here when it is set.
    issued_at: Option<String>,
}

impl TokenResponse {
    /// How long the token lives from `now`. An endpoint may hand out a token
    /// it issued earlier. A clock behind the endpoint's does not make a
    /// token live longer, and an unreadable `issued_at` counts as now.
    fn lifetime(&self, now: OffsetDateTime) -> Duration {
        let lifetime = Duration::from_secs(self.expires_in.unwrap_or(DEFAULT_LIFETIME_SECS));
        let age = self
            .issued_at
            .as_deref()
            .and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok())
            .and_then(|at| Duration::try_from(now - at).ok())
            .unwrap_or_default();
        lifetime.saturating_sub(age)
    }
}

#[async_trait]
impl TokenClient for HttpTokenClient {
    async fn fetch(&self, request: TokenRequest<'_>) -> Result<IssuedToken, PluginError> {
        let mut url = request.endpoint.clone();
        {
            let mut query = url.query_pairs_mut();
            if let Some(service) = request.service {
                query.append_pair("service", service);
            }
            if let Some(scope) = request.scope {
                query.append_pair("scope", scope);
            }
        }
        let host = request.endpoint.host_str().unwrap_or_default();
        // cancel-safe: the exchange changes nothing here.
        tokio::time::timeout(
            self.timeout,
            self.exchange(host, &url, request.authorization),
        )
        .await
        .map_err(|_| {
            tracing::warn!(host, "token request timed out");
            PluginError::TokenEndpointUnavailable("the token request timed out")
        })?
    }
}

impl HttpTokenClient {
    async fn exchange(
        &self,
        host: &str,
        url: &Url,
        authorization: &str,
    ) -> Result<IssuedToken, PluginError> {
        let response = self
            .http
            .get(url.as_str())
            .header(AUTHORIZATION.as_str(), authorization)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|error| failed(host, &error))?;
        let status = response.status();
        if status != StatusCode::OK {
            // The body is not logged: it is the endpoint's own text.
            tracing::warn!(host, status = status.as_u16(), "token request refused");
            return Err(refused(status));
        }
        let body = response
            .bytes()
            .await
            .map_err(|error| failed(host, &error))?;
        parse(&body)
    }
}

fn failed(host: &str, error: &HttpError) -> PluginError {
    tracing::warn!(host, %error, "token request failed");
    match error {
        HttpError::BodyTooLarge { .. } => {
            PluginError::InvalidTokenResponse("the response is too large")
        }
        _ => PluginError::TokenEndpointUnavailable("the token request failed"),
    }
}

/// The error for a response other than 200.
fn refused(status: StatusCode) -> PluginError {
    match status {
        StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            PluginError::Rejected("the token endpoint refused the user name, password or scope")
        }
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => {
            PluginError::TokenEndpointUnavailable("the token endpoint is overloaded")
        }
        s if s.is_server_error() => {
            PluginError::TokenEndpointUnavailable("the token endpoint failed")
        }
        s if s.is_redirection() => {
            PluginError::InvalidTokenResponse("the token endpoint redirects, which is not followed")
        }
        _ => PluginError::InvalidTokenResponse("the token endpoint sent an unexpected status"),
    }
}

/// A JSON error is not passed on: it may quote the token.
fn parse(body: &[u8]) -> Result<IssuedToken, PluginError> {
    let response: TokenResponse = serde_json::from_slice(body)
        .map_err(|_| PluginError::InvalidTokenResponse("the response is not a token response"))?;
    let lifetime = response.lifetime(OffsetDateTime::now_utc());
    let token = response
        .token
        .filter(|t| !t.is_empty())
        .or(response.access_token)
        .ok_or(PluginError::InvalidTokenResponse(
            "the response has no token",
        ))?;
    Ok(IssuedToken { token, lifetime })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "token_client_tests.rs"]
mod tests;
