//! Outbound `OAuth2` client credentials flow.
//!
//! This gear implements token acquisition, caching, and automatic injection
//! for outbound HTTP requests to vendor services secured with `OAuth2`.

pub mod auto_refresh;
pub mod builder_ext;
pub mod config;
pub mod credentials;
/// OIDC discovery: resolves the token endpoint from an issuer URL.
///
/// Public so a caller that must validate the token endpoint before dialing it
/// (e.g. an SSRF guard keyed on tenant-supplied config) can run discovery
/// itself and pass [`TokenEndpoint::Direct`] with the validated URL instead
/// of [`TokenEndpoint::Issuer`] — [`fetch_token`] does not re-validate a
/// discovered endpoint, and a second, independent discovery call would let a
/// malicious issuer answer differently to the validation and the real call.
pub mod discovery;
pub mod error;
pub mod fetch;
pub mod layer;
/// Token source implementations that perform the actual token requests.
pub(crate) mod source;
pub mod token;
pub(crate) mod token_watcher;
pub mod types;

pub use auto_refresh::{
    BearerAuthAutoRefreshLayer, BearerAuthAutoRefreshOpts, BearerAuthAutoRefreshService,
    DEFAULT_MIN_INVALIDATION_INTERVAL, ShouldRefreshFn,
};
pub use builder_ext::HttpClientBuilderExt;
pub use config::{OAuthClientConfig, TokenEndpoint};
pub use credentials::{ClientCredentials, PrivateKeyJwt, RsaJwsAlg};
pub use discovery::discover_token_endpoint;
pub use error::{HttpOperation, TokenError};
pub use fetch::{FetchedToken, fetch_token};
pub use layer::BearerAuthLayer;
pub use token::TokenProvider;
pub use types::SecretString;
