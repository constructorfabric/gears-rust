//! Sanitized REST clients for [`TenantResolverApi`] (tenant-resolver DESIGN §3.3).
//!
//! A peer's error text never reaches the caller: [`normalize`] keeps only the
//! category and `retry_after` and gives every error a fixed text. On top of
//! that:
//!
//! - a tenant `NotFound` (tenant resource type, a tenant id as the resource
//!   name) stays a tenant `NotFound` of that id;
//! - any other `NotFound` (a proxy's `404`, a missing route) is
//!   `ServiceUnavailable`, never absence;
//! - `Unauthenticated` and `PermissionDenied` keep their category with a fixed
//!   reason;
//! - an undecodable answer is `Internal`.
//!
//! A request out of bounds (`get_tenants` ids or statuses, a `get_descendants`
//! limit or cursor) is refused before it is sent, with the same
//! `InvalidArgument` and reason the resolver gives in process.
//!
//! An error from the resolver is an answer, not a transport failure: the
//! generated client counts only transport failures against its circuit
//! breaker.

use std::sync::Arc;

use async_trait::async_trait;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::EndpointResolver;
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::PlatformSecurityContext;

use crate::contract::TenantResolverApi;
use crate::error::{not_found_tenant_id, tenant_not_found};
use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
};
use crate::paging::validate_descendants_options;
use crate::rest;

/// Error scope of a failed call to the tenant resolver, as a consumer sees it.
#[resource_error(toolkit_gts::gts_id!("cf.core.tenant_resolver.request.v1~"))]
struct TenantResolverCall;

/// The fixed text of every normalized error.
const CALL_FAILED: &str = "the tenant resolver call failed";

/// The fixed text of a normalized `ServiceUnavailable`.
const UNAVAILABLE: &str = "the tenant resolver is unavailable";

/// Log target of the clients' own diagnostics.
const LOG_TARGET: &str = "tenant_resolver_sdk::rest_client";

/// `err` rebuilt with a fixed text: only its category, `retry_after` and, for a
/// tenant `NotFound`, the tenant id survive.
#[must_use]
pub fn normalize(err: &CanonicalError) -> CanonicalError {
    if let Some(id) = not_found_tenant_id(err) {
        return tenant_not_found(id);
    }
    let retry_after = err.retry_after_seconds();
    match err {
        CanonicalError::Cancelled { .. } => TenantResolverCall::cancelled().create(),
        CanonicalError::InvalidArgument { .. } => TenantResolverCall::invalid_argument()
            .with_constraint("the tenant resolver refused the request as invalid")
            .create(),
        CanonicalError::DeadlineExceeded { .. } => {
            TenantResolverCall::deadline_exceeded("the tenant resolver did not answer in time")
                .create()
        }
        // Not a tenant's absence: a proxy, a missing route or another resource.
        CanonicalError::NotFound { .. } | CanonicalError::ServiceUnavailable { .. } => {
            let unavailable = CanonicalError::service_unavailable().with_detail(UNAVAILABLE);
            match retry_after {
                Some(seconds) => unavailable.with_retry_after_seconds(seconds).create(),
                None => unavailable.create(),
            }
        }
        CanonicalError::AlreadyExists { .. } => TenantResolverCall::already_exists(CALL_FAILED)
            .with_resource("tenant-resolver")
            .create(),
        CanonicalError::PermissionDenied { .. } => TenantResolverCall::permission_denied()
            .with_reason("TENANT_RESOLVER_CALL_DENIED")
            .create(),
        CanonicalError::ResourceExhausted { .. } => {
            let exhausted = TenantResolverCall::resource_exhausted(CALL_FAILED)
                .with_quota_violation("tenant-resolver", CALL_FAILED);
            match retry_after {
                Some(seconds) => exhausted
                    .with_quota_violation_retry_after_seconds(seconds)
                    .create(),
                None => exhausted.create(),
            }
        }
        CanonicalError::FailedPrecondition { .. } => TenantResolverCall::failed_precondition()
            .with_precondition_violation("tenant-resolver", CALL_FAILED, "STATE")
            .create(),
        CanonicalError::Aborted { .. } => TenantResolverCall::aborted(CALL_FAILED)
            .with_resource("tenant-resolver")
            .with_reason("TENANT_RESOLVER_CALL_ABORTED")
            .create(),
        CanonicalError::OutOfRange { .. } => TenantResolverCall::out_of_range(CALL_FAILED)
            .with_field_violation("body", CALL_FAILED, "OUT_OF_RANGE")
            .create(),
        CanonicalError::Unimplemented { .. } => {
            TenantResolverCall::unimplemented("the tenant resolver does not support this operation")
                .create()
        }
        CanonicalError::DataLoss { .. } => TenantResolverCall::data_loss(CALL_FAILED)
            .with_resource("tenant-resolver")
            .create(),
        CanonicalError::Unauthenticated { .. } => CanonicalError::unauthenticated()
            .with_reason("TENANT_RESOLVER_CALL_UNAUTHENTICATED")
            .create(),
        CanonicalError::Unknown { .. } => TenantResolverCall::unknown(CALL_FAILED).create(),
        // `Internal`, an undecodable answer and anything newer.
        _ => CanonicalError::internal(CALL_FAILED).create(),
    }
}

/// `err` normalized, an `Internal` outcome logged with the operation and the
/// category only (never the peer's text).
fn sanitized(op: &'static str, err: &CanonicalError) -> CanonicalError {
    let normalized = normalize(err);
    if matches!(normalized, CanonicalError::Internal { .. }) {
        tracing::warn!(
            target: LOG_TARGET,
            op,
            category = err.title(),
            "tenant resolver call failed"
        );
    }
    normalized
}

/// The operations shared by both clients over an inner generated client.
macro_rules! sanitized_api {
    ($client:ty) => {
        #[async_trait]
        impl TenantResolverApi for $client {
            async fn get_tenant(
                &self,
                ctx: PlatformSecurityContext,
                id: TenantId,
                options: GetTenantOptions,
            ) -> Result<GetTenantResponse, CanonicalError> {
                self.inner
                    .get_tenant(ctx, id, options)
                    .await
                    .map_err(|e| sanitized("get_tenant", &e))
            }

            async fn get_root_tenant(
                &self,
                ctx: PlatformSecurityContext,
                options: GetRootTenantOptions,
            ) -> Result<GetRootTenantResponse, CanonicalError> {
                self.inner
                    .get_root_tenant(ctx, options)
                    .await
                    .map_err(|e| sanitized("get_root_tenant", &e))
            }

            async fn get_tenants(
                &self,
                ctx: PlatformSecurityContext,
                req: GetTenantsRequest,
            ) -> Result<GetTenantsResponse, CanonicalError> {
                // The resolver's own check, before the call: the caller gets
                // the same reason as in process, and nothing is sent.
                req.validate()?;
                self.inner
                    .get_tenants(ctx, req)
                    .await
                    .map_err(|e| sanitized("get_tenants", &e))
            }

            async fn get_ancestors(
                &self,
                ctx: PlatformSecurityContext,
                id: TenantId,
                options: GetAncestorsOptions,
            ) -> Result<GetAncestorsResponse, CanonicalError> {
                self.inner
                    .get_ancestors(ctx, id, options)
                    .await
                    .map_err(|e| sanitized("get_ancestors", &e))
            }

            async fn get_descendants(
                &self,
                ctx: PlatformSecurityContext,
                id: TenantId,
                options: GetDescendantsOptions,
            ) -> Result<GetDescendantsPage, CanonicalError> {
                validate_descendants_options(id, &options)?;
                self.inner
                    .get_descendants(ctx, id, options)
                    .await
                    .map_err(|e| sanitized("get_descendants", &e))
            }

            async fn is_ancestor(
                &self,
                ctx: PlatformSecurityContext,
                ancestor_id: TenantId,
                descendant_id: TenantId,
                options: IsAncestorOptions,
            ) -> Result<IsAncestorResponse, CanonicalError> {
                self.inner
                    .is_ancestor(ctx, ancestor_id, descendant_id, options)
                    .await
                    .map_err(|e| sanitized("is_ancestor", &e))
            }
        }
    };
}

/// [`TenantResolverApi`] over REST at a fixed endpoint, every error
/// normalized. Built by `#[toolkit::provides]` for a REST wiring.
pub struct TenantResolverApiRestClient {
    inner: rest::TenantResolverApiRestClient,
}

impl TenantResolverApiRestClient {
    /// A client for the endpoint in `config`.
    ///
    /// # Errors
    ///
    /// Whatever building the `toolkit-http` client returns.
    pub fn new(config: ClientConfig) -> Result<Self, toolkit_http::HttpError> {
        Ok(Self {
            inner: rest::TenantResolverApiRestClient::new(config)?,
        })
    }
}

sanitized_api!(TenantResolverApiRestClient);

/// Directory-resolved [`TenantResolverApi`], every error normalized: the
/// client `#[toolkit::consumes]` builds for a consumer of a remote resolver.
pub struct TenantResolverApiRestResolvingClient {
    inner: rest::TenantResolverApiRestResolvingClient,
}

impl TenantResolverApiRestResolvingClient {
    /// A client resolving `from_gear` through `resolver`, as
    /// `#[toolkit::consumes]` builds it.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        Self {
            inner: rest::TenantResolverApiRestResolvingClient::new(resolver, from_gear, tuning),
        }
    }
}

sanitized_api!(TenantResolverApiRestResolvingClient);

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_client_tests.rs"]
mod rest_client_tests;
