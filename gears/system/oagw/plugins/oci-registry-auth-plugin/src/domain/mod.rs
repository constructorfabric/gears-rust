//! The token exchange, free of HTTP client details.

pub mod cache;
pub mod endpoint;
pub mod plugin;
pub mod scope;

use async_trait::async_trait;
use oagw_sdk::plugin::PluginError;
use std::time::Duration;
use toolkit_macros::domain_model;
use url::Url;
use zeroize::Zeroizing;

/// One token request.
#[domain_model]
pub struct TokenRequest<'a> {
    /// The token endpoint, already checked against the allowlist.
    pub endpoint: &'a Url,
    /// The registry's service name, when configured.
    pub service: Option<&'a str>,
    /// The access asked for; `None` for the API version check.
    pub scope: Option<&'a str>,
    /// The `Authorization` header value with the user name and password.
    pub authorization: &'a str,
}

/// The endpoint's answer.
#[domain_model]
pub struct IssuedToken {
    /// The bearer token.
    pub token: Zeroizing<String>,
    /// How long it is valid, counted from some point of the exchange.
    pub lifetime: Duration,
}

/// Calls a token endpoint.
#[async_trait]
pub trait TokenClient: Send + Sync {
    /// Exchange the credentials for a token.
    async fn fetch(&self, request: TokenRequest<'_>) -> Result<IssuedToken, PluginError>;
}
