//! `OAuth2` client credentials token exchange client.
//!
//! Implements the `client_credentials` grant (RFC 6749 section 4.4) against an
//! `IdP` token endpoint and classifies the answer (RFC 6749 §5.1–5.2). It
//! caches nothing: the plugin's S2S token cache stores only tokens that passed
//! JWT validation and claim mapping.
//!
//! Client authentication is `client_secret_post` (the credentials travel in
//! the form body).

use std::sync::Arc;
use std::time::{Duration, Instant};

use authn_resolver_sdk::client_id::LoggedClientId;
use authn_resolver_sdk::{ClientCredentialsRequest, RejectionReason};
use http::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use tracing::{debug, warn};

use crate::config::{IssuerTrustConfig, RetryPolicyConfig, S2sConfig};
use crate::domain::error::AuthNError;
use crate::domain::ports::{ClientCredentialsExchanger, IssuedAccessToken, TokenEndpointAnswer};
use crate::infra::circuit_breaker::{HostCircuitBreakers, host_key};
use crate::infra::idp_http::{IdpResponse, ResponseBodyError};
use crate::infra::oidc::{OidcConfig, OidcDiscovery};
use crate::infra::retry::{is_local_client_failure, send_retrying_unsent};

/// A successful token endpoint response (the subset used). No `Debug`: it
/// holds the token.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: SecretString,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// An error response (RFC 6749 §5.2), the one field read. `error_description`
/// is never read, logged or forwarded.
#[derive(Deserialize)]
struct TokenErrorResponse {
    error: String,
}

/// HTTP client for the `OAuth2` `client_credentials` grant.
///
/// Created once during gear init and shared via `Arc`. Uses the same
/// `IdpHttpClient` and `OidcDiscovery` as the JWT validation path; token
/// POSTs do not follow redirects.
pub struct TokenClient {
    http_client: crate::infra::idp_http::IdpHttpClient,
    discovery: Arc<OidcDiscovery>,
    s2s_config: S2sConfig,
    retry_policy: RetryPolicyConfig,
    circuit_breakers: Option<Arc<HostCircuitBreakers>>,
}

impl std::fmt::Debug for TokenClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenClient").finish_non_exhaustive()
    }
}

impl TokenClient {
    /// Create a new `TokenClient`.
    ///
    /// `discovery` is shared with the JWT validation path so that OIDC
    /// discovery results (including `token_endpoint`) are fetched at most once.
    pub(crate) fn new(
        http_client: crate::infra::idp_http::IdpHttpClient,
        discovery: Arc<OidcDiscovery>,
        s2s_config: S2sConfig,
        retry_policy: RetryPolicyConfig,
    ) -> Self {
        Self {
            http_client,
            discovery,
            s2s_config,
            retry_policy,
            circuit_breakers: None,
        }
    }

    /// Attach host-scoped circuit breakers for token endpoint calls.
    #[must_use]
    pub(crate) fn with_circuit_breakers(
        mut self,
        circuit_breakers: Arc<HostCircuitBreakers>,
    ) -> Self {
        self.circuit_breakers = Some(circuit_breakers);
        self
    }

    /// Perform one `client_credentials` grant and classify the answer.
    pub(crate) async fn exchange(
        &self,
        request: &ClientCredentialsRequest,
        issuer_trust: &IssuerTrustConfig,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        debug!(
            client_id = %LoggedClientId(&request.client_id),
            "requesting an S2S token from the IdP"
        );
        let endpoint = self.resolve_token_endpoint(issuer_trust).await?;
        let scopes = request
            .scopes
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        self.post_client_credentials(&endpoint, request, &scopes)
            .await
    }

    /// Resolve the token endpoint URL from OIDC discovery metadata.
    async fn resolve_token_endpoint(
        &self,
        issuer_trust: &IssuerTrustConfig,
    ) -> Result<url::Url, AuthNError> {
        let oidc_config = self
            .discovery
            .get_config(&self.s2s_config.discovery_url)
            .await?;
        self.ensure_discovery_issuer_trusted(issuer_trust, &oidc_config.issuer)?;
        self.token_endpoint_from_config(&oidc_config)
    }

    fn ensure_discovery_issuer_trusted(
        &self,
        issuer_trust: &IssuerTrustConfig,
        discovery_issuer: &str,
    ) -> Result<(), AuthNError> {
        if issuer_trust.is_trusted(discovery_issuer) {
            return Ok(());
        }

        warn!(
            discovery_url = %self.s2s_config.discovery_url,
            discovery_issuer, "OIDC discovery issuer is not trusted for S2S token exchange"
        );
        Err(AuthNError::UntrustedIssuer)
    }

    fn token_endpoint_from_config(&self, oidc_config: &OidcConfig) -> Result<url::Url, AuthNError> {
        if let Some(endpoint) = oidc_config.token_endpoint_url() {
            let token_endpoint_host = host_key(endpoint);
            debug!(
                %token_endpoint_host,
                discovery_url = %self.s2s_config.discovery_url,
                "Discovered S2S token endpoint via OIDC"
            );
            return Ok(endpoint.clone());
        }

        warn!(
            discovery_url = %self.s2s_config.discovery_url,
            "OIDC discovery document missing token_endpoint"
        );
        Err(AuthNError::TokenEndpointNotConfigured)
    }

    /// POST `grant_type=client_credentials` through the host's circuit
    /// breaker, if any.
    async fn post_client_credentials(
        &self,
        endpoint: &url::Url,
        request: &ClientCredentialsRequest,
        scopes: &str,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        if let Some(circuit_breakers) = &self.circuit_breakers {
            let host = host_key(endpoint);
            return circuit_breakers
                .call(&host, || self.post_once(endpoint, request, scopes))
                .await;
        }
        self.post_once(endpoint, request, scopes).await
    }

    /// POST `grant_type=client_credentials` once (retried only when the
    /// request was certainly not sent) and classify the answer.
    async fn post_once(
        &self,
        endpoint: &url::Url,
        request: &ClientCredentialsRequest,
        scopes: &str,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        let mut form = vec![
            ("grant_type", "client_credentials"),
            ("client_id", request.client_id.as_str()),
            ("client_secret", request.client_secret.expose_secret()),
        ];
        if !scopes.is_empty() {
            form.push(("scope", scopes));
        }
        let token_endpoint_host = host_key(endpoint);
        let requested_at = Instant::now();

        let response = send_retrying_unsent(&self.retry_policy, || {
            self.http_client.post_form(endpoint, &form)
        })
        .await
        .map_err(|e| {
            if is_local_client_failure(&e) {
                warn!(
                    %token_endpoint_host,
                    error = %e,
                    "S2S token request not sent by the local HTTP client"
                );
                AuthNError::HttpClientUnavailable(e.to_string())
            } else {
                warn!(
                    %token_endpoint_host,
                    error = %e,
                    "S2S token endpoint unreachable"
                );
                AuthNError::IdpUnreachable
            }
        })?;
        self.classify(response, &token_endpoint_host, requested_at)
            .await
    }

    /// Classify a token endpoint response (RFC 6749 §5.1–5.2).
    async fn classify(
        &self,
        response: IdpResponse,
        token_endpoint_host: &str,
        requested_at: Instant,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        let status = response.status();
        Self::check_status(status, token_endpoint_host)?;
        let body = self
            .http_client
            .read_body(response)
            .await
            .map_err(|error| match error {
                // The body stalled or the connection dropped: the endpoint
                // failed, as when the headers do not arrive.
                ResponseBodyError::Timeout(_) | ResponseBodyError::Read(_) => {
                    warn!(
                        %token_endpoint_host,
                        "S2S token endpoint failed while sending the response body"
                    );
                    AuthNError::IdpUnreachable
                }
                ResponseBodyError::TooLarge { .. } | ResponseBodyError::Json(_) => {
                    warn!(%token_endpoint_host, "S2S token endpoint response is too large");
                    AuthNError::TokenResponseParseFailed
                }
            })?;

        if status.is_success() {
            return Self::issued(&body, token_endpoint_host, requested_at);
        }
        Self::refused(status, &body, token_endpoint_host)
    }

    /// Refuse a status whose body is not read: `429`/`5xx` (unavailable),
    /// `3xx` (not followed) and any `4xx` other than `400`/`401`.
    fn check_status(status: StatusCode, token_endpoint_host: &str) -> Result<(), AuthNError> {
        let unsuccessful = AuthNError::TokenEndpointUnsuccessfulStatus(status.as_u16());
        let (error, problem) =
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                (AuthNError::IdpUnreachable, "unavailable")
            } else if status.is_redirection() {
                (
                    unsuccessful,
                    "answered with a redirect, which is not followed",
                )
            } else if status.is_success()
                || status == StatusCode::BAD_REQUEST
                || status == StatusCode::UNAUTHORIZED
            {
                return Ok(());
            } else {
                (
                    unsuccessful,
                    "refused the request with an unexpected status",
                )
            };
        warn!(%token_endpoint_host, %status, "S2S token endpoint {problem}");
        Err(error)
    }

    /// A `2xx` answer: a non-empty bearer token, or `Internal`.
    fn issued(
        body: &[u8],
        token_endpoint_host: &str,
        requested_at: Instant,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        // The parse error is not logged: it can quote the body.
        let Ok(response) = serde_json::from_slice::<TokenResponse>(body) else {
            warn!(%token_endpoint_host, "S2S token endpoint returned a malformed response");
            return Err(AuthNError::TokenResponseParseFailed);
        };
        let bearer = response
            .token_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("bearer"));
        if response.access_token.expose_secret().is_empty() || !bearer {
            warn!(
                %token_endpoint_host,
                "S2S token endpoint returned an empty or non-Bearer token"
            );
            return Err(AuthNError::TokenResponseUnusable);
        }
        Ok(TokenEndpointAnswer::Issued(IssuedAccessToken {
            access_token: response.access_token,
            expires_in: response.expires_in.map(Duration::from_secs),
            requested_at,
        }))
    }

    /// A `400` / `401` answer: a rejection for the known pairs, `Internal`
    /// otherwise.
    fn refused(
        status: StatusCode,
        body: &[u8],
        token_endpoint_host: &str,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        let error = serde_json::from_slice::<TokenErrorResponse>(body)
            .ok()
            .map(|e| e.error);
        let reason = match (status, error.as_deref()) {
            (StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED, Some("invalid_client")) => {
                Some(RejectionReason::InvalidClient)
            }
            (StatusCode::BAD_REQUEST, Some("invalid_scope")) => Some(RejectionReason::InvalidScope),
            (StatusCode::BAD_REQUEST, Some("unauthorized_client")) => {
                Some(RejectionReason::UnauthorizedClient)
            }
            _ => None,
        };
        if let Some(reason) = reason {
            debug!(
                %token_endpoint_host,
                %status,
                reason = reason.as_str(),
                "S2S token endpoint rejected the client credentials"
            );
            return Ok(TokenEndpointAnswer::Rejected(reason));
        }
        // `invalid_request`, `unsupported_grant_type` or an unknown error: a
        // plugin request or configuration problem. Only known codes are logged.
        let known = matches!(
            error.as_deref(),
            Some("invalid_request" | "unsupported_grant_type" | "invalid_grant")
        );
        warn!(
            %token_endpoint_host,
            %status,
            error = if known { error.as_deref().unwrap_or("") } else { "unrecognized" },
            "S2S token endpoint refused the request"
        );
        Err(AuthNError::TokenEndpointRefused)
    }
}

#[async_trait::async_trait]
impl ClientCredentialsExchanger for TokenClient {
    async fn exchange(
        &self,
        request: &ClientCredentialsRequest,
        issuer_trust: &IssuerTrustConfig,
    ) -> Result<TokenEndpointAnswer, AuthNError> {
        TokenClient::exchange(self, request, issuer_trust).await
    }
}

#[cfg(test)]
#[path = "token_client_tests.rs"]
mod token_client_tests;
