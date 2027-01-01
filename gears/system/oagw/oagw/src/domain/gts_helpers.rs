//! OAGW-specific GTS identifier helpers.
//!
//! Thin wrappers around the external `gts` crate for formatting and parsing
//! resource GTS identifiers of the form `gts.cf.core.oagw.<type>.v1~<uuid>`.

use crate::domain::error::DomainError;
use oagw_sdk::field;
use toolkit_gts::gts_id;
use uuid::Uuid;

// -- Schema GTS identifiers --
//
// The error-bearing scopes are re-exported from `oagw-sdk` so the SDK and
// impl crate share a single source of truth for the wire `resource_type`
// strings. `PROTOCOL_SCHEMA` stays local because it identifies a config
// type, not an error scope, and never appears in the SDK error surface.
//
// `domain::type_catalog` declares every built-in entity with literal
// identifiers (the declaration macros need literals); its tests pin them to
// these constants. A constant no runtime path names is `cfg(test)`.
#[cfg(test)]
pub use oagw_sdk::gts::PROXY_SCHEMA;
pub use oagw_sdk::gts::{
    AUTH_PLUGIN_SCHEMA, GUARD_PLUGIN_SCHEMA, ROUTE_SCHEMA, TRANSFORM_PLUGIN_SCHEMA, UPSTREAM_SCHEMA,
};

/// GTS schema identifier of the protocol config type (not an error scope, so it is not re-exported from the SDK).
#[cfg(test)]
pub const PROTOCOL_SCHEMA: &str = gts_id!("cf.core.oagw.protocol.v1~");

// -- Builtin protocol instances --
/// GTS instance ID of the built-in HTTP protocol.
#[cfg(test)]
pub const HTTP_PROTOCOL_ID: &str = gts_id!("cf.core.oagw.protocol.v1~cf.core.oagw.http.v1");
/// GTS instance ID of the built-in gRPC protocol.
#[cfg(test)]
pub const GRPC_PROTOCOL_ID: &str = gts_id!("cf.core.oagw.protocol.v1~cf.core.oagw.grpc.v1");

// -- Builtin auth plugin instances --
/// GTS instance ID of the built-in no-op auth plugin (no credentials injected).
pub const NOOP_AUTH_PLUGIN_ID: &str = gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.noop.v1");
/// GTS instance ID of the built-in API-key auth plugin.
pub const APIKEY_AUTH_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.apikey.v1");
/// GTS instance ID of the built-in HTTP Basic auth plugin.
pub const BASIC_AUTH_PLUGIN_ID: &str = gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.basic.v1");
/// GTS instance ID of the built-in Bearer-token auth plugin.
pub const BEARER_AUTH_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.bearer.v1");
/// GTS instance ID of the built-in OAuth2 client-credentials auth plugin (credentials in the request body).
pub const OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.oauth2_client_cred.v1");
/// GTS instance ID of the OAuth2 client-credentials auth plugin variant using HTTP Basic client authentication.
pub const OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.oauth2_client_cred_basic.v1");
/// GTS instance ID of the built-in AWS Signature Version 4 auth plugin.
pub use oagw_sdk::gts::AWS_SIGV4_AUTH_PLUGIN_ID;
/// GTS instance ID of the OAuth2 client-credentials auth plugin variant
/// authenticating the client with a signed JWT (`private_key_jwt`, RFC 7523).
pub const OAUTH2_CLIENT_CRED_PRIVATE_KEY_JWT_AUTH_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.auth_plugin.v1~cf.core.oagw.oauth2_client_cred_private_key_jwt.v1");

/// The OAuth2 client credentials auth plugins, one per client authentication
/// method. All take `token_endpoint` or `issuer_url`.
pub const OAUTH2_CLIENT_CRED_AUTH_PLUGIN_IDS: [&str; 3] = [
    OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_PRIVATE_KEY_JWT_AUTH_PLUGIN_ID,
];

// -- Builtin guard plugin instances --
/// GTS instance ID of the built-in request-timeout guard plugin.
#[cfg(test)]
pub const TIMEOUT_GUARD_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.guard_plugin.v1~cf.core.oagw.timeout.v1");
/// GTS instance ID of the built-in CORS guard plugin.
#[cfg(test)]
pub const CORS_GUARD_PLUGIN_ID: &str = gts_id!("cf.core.oagw.guard_plugin.v1~cf.core.oagw.cors.v1");
/// GTS instance ID of the built-in required-headers guard plugin.
pub const REQUIRED_HEADERS_GUARD_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.guard_plugin.v1~cf.core.oagw.required_headers.v1");

// -- Builtin transform plugin instances --
/// GTS instance ID of the built-in logging transform plugin.
#[cfg(test)]
pub const LOGGING_TRANSFORM_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.transform_plugin.v1~cf.core.oagw.logging.v1");
/// GTS instance ID of the built-in metrics transform plugin.
#[cfg(test)]
pub const METRICS_TRANSFORM_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.transform_plugin.v1~cf.core.oagw.metrics.v1");
/// GTS instance ID of the built-in request-ID transform plugin.
pub const REQUEST_ID_TRANSFORM_PLUGIN_ID: &str =
    gts_id!("cf.core.oagw.transform_plugin.v1~cf.core.oagw.request_id.v1");

/// Auth plugins the gateway runs. The other auth plugin IDs are registered
/// in the types registry only (catalog-only) and cannot be bound yet.
pub const IMPLEMENTED_AUTH_PLUGIN_IDS: &[&str] = &[
    NOOP_AUTH_PLUGIN_ID,
    APIKEY_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
    AWS_SIGV4_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_PRIVATE_KEY_JWT_AUTH_PLUGIN_ID,
    BASIC_AUTH_PLUGIN_ID,
];
/// Auth plugin IDs the gateway catalogs without running them.
pub const CATALOG_ONLY_AUTH_PLUGIN_IDS: &[&str] = &[BEARER_AUTH_PLUGIN_ID];
/// Guard plugins the gateway runs.
pub const IMPLEMENTED_GUARD_PLUGIN_IDS: &[&str] = &[REQUIRED_HEADERS_GUARD_PLUGIN_ID];
/// Transform plugins the gateway runs.
pub const IMPLEMENTED_TRANSFORM_PLUGIN_IDS: &[&str] = &[REQUEST_ID_TRANSFORM_PLUGIN_ID];

/// Format an upstream resource as a GTS identifier.
#[must_use]
pub fn format_upstream_gts(id: Uuid) -> String {
    format!("{UPSTREAM_SCHEMA}{}", id.hyphenated())
}

/// Format a route resource as a GTS identifier.
#[must_use]
pub fn format_route_gts(id: Uuid) -> String {
    format!("{ROUTE_SCHEMA}{}", id.hyphenated())
}

/// Parse a resource GTS identifier, extracting the schema and UUID instance.
///
/// Validates and decomposes the full identifier through the `gts` crate.
pub fn parse_resource_gts(s: &str) -> Result<(String, Uuid), DomainError> {
    let parsed = gts::GtsId::try_new(s).map_err(|e| DomainError::Validation {
        field: "gts_id",
        reason: field::INVALID_GTS_FORMAT,
        detail: format!("invalid GTS identifier: {e}"),
        instance: s.to_string(),
    })?;

    let uuid = parsed
        .segments()
        .last()
        .and_then(gts::GtsIdSegment::uuid)
        .ok_or_else(|| DomainError::Validation {
            field: "gts_id",
            reason: field::INVALID_GTS_UUID,
            detail: "GTS identifier must end with an anonymous UUID instance segment".into(),
            instance: s.to_string(),
        })?;
    let schema = parsed
        .get_type_id()
        .ok_or_else(|| DomainError::Validation {
            field: "gts_id",
            reason: field::MISSING_GTS_TILDE,
            detail: "missing type-schema segment in GTS identifier".into(),
            instance: s.to_string(),
        })?;
    Ok((schema, uuid))
}
