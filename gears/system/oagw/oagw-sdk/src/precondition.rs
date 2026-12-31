//! Wire `type` / `subject` vocabulary for precondition violations under
//! [`CanonicalError::FailedPrecondition`].
//!
//! Each violation lands in
//! `CanonicalError::FailedPrecondition.ctx.violations[]` and reaches SDK
//! consumers as [`ServiceGatewayError::FailedPrecondition`]: its `type` as
//! `precondition_type`, its `subject` as `subject`. Dispatch on
//! `precondition_type`; the `subject` names what failed the precondition.
//!
//! [`CanonicalError::FailedPrecondition`]: toolkit_canonical_errors::CanonicalError::FailedPrecondition
//! [`ServiceGatewayError::FailedPrecondition`]: crate::ServiceGatewayError::FailedPrecondition

// ---------------------------------------------------------------------------
// `violations[].type`
// ---------------------------------------------------------------------------

/// A state precondition that may clear without changing the request. Two
/// sources:
///
/// * a guard plugin rejected the call (status 404) without naming a
///   resource; the `subject` is the plugin's `error_code`;
/// * an upstream's credential reference is not provisioned yet or not
///   shared with the tenant; the `subject` is the auth config key holding
///   it: [`SECRET_REF`], [`CLIENT_ID_REF`], [`CLIENT_SECRET_REF`],
///   [`ACCESS_KEY_ID_REF`], [`SECRET_ACCESS_KEY_REF`], [`SESSION_TOKEN_REF`],
///   [`PRIVATE_KEY_REF`], [`USERNAME_REF`] or [`PASSWORD_REF`].
pub const STATE: &str = "STATE";

/// The upstream or route is managed by the types registry, so the
/// Management API and the SDK cannot update or delete it. The `subject` is
/// [`MANAGED_BY`]. Retrying cannot help: the row changes only with its
/// types-registry instance, at the next OAGW boot. The canonical error's
/// `resource_type` tells an upstream ([`crate::gts::UPSTREAM_SCHEMA`]) from a
/// route ([`crate::gts::ROUTE_SCHEMA`]).
pub const REGISTRY_MANAGED: &str = "REGISTRY_MANAGED";

/// What the caller expected is not current any more. Repeating the same call
/// cannot help. Two sources, told apart by the `subject`:
///
/// * a conditional update or delete: the upstream or route is not at the
///   revision the write expected, because another write came first; this one
///   changed nothing. The `subject` is [`REVISION`]. Read the row again and
///   decide from what it holds now. Over REST the status is 412. The
///   canonical error's `resource_type` tells an upstream from a route, as for
///   [`REGISTRY_MANAGED`];
/// * a proxy call: the configuration it would use is not the one its
///   [`ExpectedRevision`](crate::ExpectedRevision) names. The `subject` is
///   the upstream alias of the call and the status is 400. The gateway
///   charged no rate limit, read no credential and sent nothing. Resolve the
///   target again and use the new revision.
pub const VERSION: &str = "VERSION";

// ---------------------------------------------------------------------------
// `violations[].subject`
// ---------------------------------------------------------------------------

/// The `subject` of a [`REGISTRY_MANAGED`] violation: the row's owner.
pub const MANAGED_BY: &str = "managed_by";

/// The `subject` of a [`VERSION`] violation of a conditional update or delete:
/// the row's revision.
pub const REVISION: &str = "revision";

/// The `subject` of a [`STATE`] violation for the `apikey` plugin's secret.
pub const SECRET_REF: &str = "auth.config.secret_ref";

/// The `subject` of a [`STATE`] violation for an OAuth2 client id.
pub const CLIENT_ID_REF: &str = "auth.config.client_id_ref";

/// The `subject` of a [`STATE`] violation for an OAuth2 client secret.
pub const CLIENT_SECRET_REF: &str = "auth.config.client_secret_ref";

/// The `subject` of a [`STATE`] violation for an AWS access key id.
pub const ACCESS_KEY_ID_REF: &str = "auth.config.access_key_id_ref";

/// The `subject` of a [`STATE`] violation for an AWS secret access key.
pub const SECRET_ACCESS_KEY_REF: &str = "auth.config.secret_access_key_ref";

/// The `subject` of a [`STATE`] violation for an AWS session token.
pub const SESSION_TOKEN_REF: &str = "auth.config.session_token_ref";
/// The `subject` of a [`STATE`] violation for an OAuth2 `private_key_jwt`
/// signing key.
pub const PRIVATE_KEY_REF: &str = "auth.config.private_key_ref";

/// The `subject` of a [`STATE`] violation for an HTTP Basic user name.
pub const USERNAME_REF: &str = "auth.config.username_ref";

/// The `subject` of a [`STATE`] violation for an HTTP Basic password.
pub const PASSWORD_REF: &str = "auth.config.password_ref";
