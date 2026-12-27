//! Boundary mapping from AM's internal [`DomainError`] to the AIP-193
//! [`toolkit_canonical_errors::CanonicalError`] envelope.
//!
//! Per [ADR 0005] this is the **single** authoritative classification
//! ladder for Account Management. Both surfaces consume it:
//!
//! * REST handlers convert `DomainError` to `CanonicalError` via `?`
//!   (and then to an RFC-9457 `Problem` via the platform-wide
//!   `From<CanonicalError> for Problem`).
//! * The in-process [`account_management_sdk::AccountManagementClient`]
//!   facade calls `.map_err(CanonicalError::from)`; consumers may opt
//!   into the typed `AccountManagementError` projection
//!   (`From<CanonicalError>`) at their call site.
//!
//! There is no parallel `From<DomainError> for AccountManagementError`
//! ladder — the projection is driven from `CanonicalError`, so this file
//! is the only place a domain variant is assigned a canonical category.
//!
//! # Wire vocabulary
//!
//! Every wire-string discriminator this ladder emits
//! (`field_violations[].field`/`.reason`, `violations[].subject`/`.type`,
//! `Aborted`/`PermissionDenied` `reason`, the quota `subject`) is
//! referenced from the SDK constant gears
//! ([`account_management_sdk::field`], [`account_management_sdk::precondition`],
//! [`account_management_sdk::reason`], [`account_management_sdk::quota`])
//! so the impl and the SDK projection cannot drift; the SDK's round-trip
//! `Problem` tests pin each constant to its JSON path. The
//! `#[resource_error("…")]` literals below are the one exception (proc
//! macros cannot resolve constants) and stay literals, pinned by the
//! `sdk_error_mapping_tests` canonical-envelope assertions.
//!
//! # Resource markers
//!
//! [`TenantResource`], [`UserResource`], [`TenantMetadataResource`], and
//! [`ConversionRequestResource`] are unit structs whose
//! `#[resource_error]`-generated impls produce
//! [`toolkit_canonical_errors::ResourceErrorBuilder`]s tagged with the
//! AM GTS resource types. The literal strings below MUST match the
//! corresponding `account_management_sdk::gts` constants.
//!
//! [ADR 0005]: ../../../../../../docs/arch/errors/ADR/0005-cpt-cf-adr-sdk-canonical-projection.md

use std::time::Duration;

use account_management_sdk::{field, precondition, quota, reason};
use toolkit_canonical_errors::{CanonicalError, Http, ServiceUnavailableBuilder, resource_error};
use tracing::warn;

use crate::domain::error::{DomainError, UnsupportedResource};
use crate::domain::metrics::{AM_CROSS_TENANT_DENIAL, MetricKind, emit_metric};

// ---------------------------------------------------------------------------
// Resource markers — kept in sync with account_management_sdk::gts.
// ---------------------------------------------------------------------------

#[resource_error(gts_id!("cf.core.am.tenant.v1~"))]
/// Resource marker for tenant errors.
pub(crate) struct TenantResource;

#[resource_error(gts_id!("cf.core.am.user.v1~"))]
/// Resource marker for user errors.
pub(crate) struct UserResource;

// `TenantMetadataResource` carries the unified 404 for the metadata
// surface — both "schema unknown to the registry" and "entry missing
// for this tenant" resolve to this `resource_type`. The chained
// `type_id` the caller supplied is surfaced through `resource_name`,
// so consumers still see *which* schema was involved without a separate
// type-level discriminator.
#[resource_error(gts_id!("cf.core.am.tenant_metadata.v1~"))]
/// Resource marker for tenant-metadata errors (unified 404).
pub(crate) struct TenantMetadataResource;

#[resource_error(gts_id!("cf.core.am.conversion_request.v1~"))]
/// Resource marker for conversion-request errors.
pub(crate) struct ConversionRequestResource;

// Machine identities carry their own resource type rather than riding
// `UserResource`: a grant over users must not imply the power to mint
// machine credentials, and the envelope's `resource_type` is what a
// client keys that distinction off. Pinned against the SDK constant by
// `sdk_error_mapping_tests`.
#[resource_error(gts_id!("cf.core.am.service_account.v1~"))]
/// Resource marker for service-account errors (`resource_type` in the canonical envelope).
pub(crate) struct ServiceAccountResource;

// Pinned against the SDK constant by `sdk_error_mapping_tests`.
#[resource_error(gts_id!("cf.core.am.user_group.v1~"))]
/// Resource marker for user-group errors.
pub(crate) struct UserGroupResource;

/// Curated public `field_violations[].description` for one
/// [`DomainError::IdpFieldNotWritable`] attribute. Derived from the typed
/// attribute so the wording lives in exactly one place no matter how many
/// attributes a single refusal carries, and no vendor text is echoed.
fn idp_managed_field_description(attribute: account_management_sdk::IdpUserAttribute) -> String {
    format!(
        "the {} is managed by the identity provider and cannot be changed through this API",
        attribute.as_human_phrase()
    )
}

/// What the client hears after the identity provider has deleted a user and before
/// everything else is done.
const USER_CLEANUP_PENDING: &str = "the identity provider has deleted the user, and the cleanup \
     that follows in the platform is not finished. It goes on by itself, and the same request \
     can be repeated";

fn with_retry_after(
    builder: ServiceUnavailableBuilder,
    retry_after: Option<Duration>,
) -> ServiceUnavailableBuilder {
    let Some(after) = retry_after else {
        return builder;
    };
    let secs = u32::try_from(after.as_secs()).unwrap_or(u32::MAX);
    builder.with_retry_after_seconds(u64::from(secs))
}

fn unsupported_operation_error(detail: &str, resource: UnsupportedResource) -> CanonicalError {
    const UNSUPPORTED_DETAIL: &str = "operation not supported by the IdP provider";

    // The service-account boundary has already discarded adapter text and
    // substituted its fixed AM-owned message. Preserve that single source of
    // truth on the wire and do not compute a provider-detail digest over our
    // own constant. Tenant/user failures still carry provider text and retain
    // the existing digest-only diagnostic path.
    if resource == UnsupportedResource::ServiceAccount {
        warn!(
            target: "am.domain",
            resource = ?resource,
            "UnsupportedOperation surfaced with fixed service-account detail"
        );
    } else {
        let (digest, len) = crate::domain::idp::redact_provider_detail(detail);
        warn!(
            target: "am.domain",
            detail_digest = digest,
            detail_len_chars = len,
            resource = ?resource,
            "UnsupportedOperation surfaced; provider detail redacted for log/envelope safety"
        );
    }

    // The `resource_type` must name the surface the caller actually addressed.
    match resource {
        UnsupportedResource::Tenant => TenantResource::unimplemented(UNSUPPORTED_DETAIL).create(),
        UnsupportedResource::User => UserResource::unimplemented(UNSUPPORTED_DETAIL).create(),
        UnsupportedResource::ServiceAccount => {
            ServiceAccountResource::unimplemented(crate::domain::idp::SA_UNSUPPORTED_MESSAGE)
                .create()
        }
    }
}

// ---------------------------------------------------------------------------
// DomainError → CanonicalError (the single AIP-193 ladder).
// ---------------------------------------------------------------------------
//
// One arm per `DomainError` variant, each assigned exactly one of the
// 16 canonical categories. Provider-detail redaction for `IdpUnavailable`
// / `UnsupportedOperation` happens here so the public envelope never
// carries vendor SDK text; the raw detail is logged via the `am.domain`
// `tracing` target with a digest + length only (mirrors
// [`crate::domain::idp::redact_provider_detail`]).

// @cpt-begin:cpt-cf-account-management-algo-errors-observability-error-to-problem-mapping:p1:inst-algo-etp-domain-to-canonical
impl From<DomainError> for CanonicalError {
    #[allow(
        clippy::too_many_lines,
        reason = "flat one-arm-per-variant AIP-193 ladder; splitting it would obscure the 1:1 mapping reviewers eyeball-check against the DomainError enum"
    )]
    fn from(err: DomainError) -> Self {
        match err {
            // ---- InvalidArgument (HTTP 400) ----
            DomainError::InvalidTenantType { detail } => TenantResource::invalid_argument()
                .with_field_violation(field::TENANT_TYPE_FIELD, detail, field::INVALID_TENANT_TYPE)
                .create(),
            DomainError::Validation { detail } => TenantResource::invalid_argument()
                .with_field_violation(field::REQUEST_FIELD, detail, field::VALIDATION)
                .create(),
            // For a client this is a request that is not valid now.
            DomainError::TenantNotActive { tenant_id, status } => {
                let status = status.as_str();
                let detail = format!("tenant {tenant_id} is not active (status={status})");
                TenantResource::invalid_argument()
                    .with_field_violation(field::REQUEST_FIELD, detail, field::VALIDATION)
                    .create()
            }
            // Metadata-payload validation rejects (malformed chained
            // schema id, GTS body validation failure, etc.) carry the
            // metadata resource type instead of the tenant default; both
            // are HTTP 400 `invalid_argument`.
            DomainError::MetadataValidation { detail } => {
                TenantMetadataResource::invalid_argument()
                    .with_field_violation(field::METADATA_FIELD, detail, field::VALIDATION)
                    .create()
            }
            DomainError::RootTenantCannotDelete => TenantResource::invalid_argument()
                .with_field_violation(
                    field::TENANT_ID_FIELD,
                    "root tenant cannot be deleted",
                    field::ROOT_TENANT_CANNOT_DELETE,
                )
                .create(),
            DomainError::RootTenantCannotConvert => TenantResource::invalid_argument()
                .with_field_violation(
                    field::TENANT_ID_FIELD,
                    "root tenant cannot be converted",
                    field::ROOT_TENANT_CANNOT_CONVERT,
                )
                .create(),
            DomainError::RootTenantCannotChangeStatus => TenantResource::invalid_argument()
                .with_field_violation(
                    field::TENANT_ID_FIELD,
                    "root tenant status cannot be changed",
                    field::ROOT_TENANT_CANNOT_CHANGE_STATUS,
                )
                .create(),
            // `field` is the dotted-path the IdP plugin localised the
            // violation to (e.g. `provisioning_metadata.realm_name`).
            // When the plugin can't localise (`None`) we fall back to the
            // shared `provisioning_metadata` field key — the public
            // surface every IdP plugin shares. Stays on `TenantResource`
            // (the operation being rejected is tenant provisioning).
            DomainError::IdpInvalidInput { detail, field } => TenantResource::invalid_argument()
                .with_field_violation(
                    field.unwrap_or_else(|| {
                        account_management_sdk::field::PROVISIONING_METADATA_FIELD.to_owned()
                    }),
                    detail,
                    account_management_sdk::field::IDP_INVALID_INPUT,
                )
                .create(),
            // IdP password-policy reject: structured
            // `password` / `PASSWORD_POLICY` tokens on the `user`
            // resource, so clients attribute the 400 to the password
            // input instead of the generic `request` / `VALIDATION`.
            // Provider-sourced service-account rejection. `detail` is
            // one of the fixed messages in `domain::idp`; the violation
            // is attributed to `request` because the adapter's own field
            // attribution is untrusted text and was discarded at the
            // domain boundary. Reuses the `IDP_INVALID_INPUT` reason
            // token — it IS an IdP-sourced input rejection — so clients
            // learn one vocabulary for both surfaces.
            DomainError::ServiceAccountInvalidInput { detail } => {
                ServiceAccountResource::invalid_argument()
                    .with_field_violation(
                        field::REQUEST_FIELD,
                        detail,
                        account_management_sdk::field::IDP_INVALID_INPUT,
                    )
                    .create()
            }
            DomainError::IdpPasswordPolicy { detail } => UserResource::invalid_argument()
                .with_field_violation(
                    account_management_sdk::field::PASSWORD_FIELD,
                    detail,
                    account_management_sdk::field::PASSWORD_POLICY,
                )
                .create(),
            // IdP-managed attribute reject: each `field` token is the
            // exact `UserUpdateRequest` property name, so a client keys
            // form-field attribution off it and disables those inputs.
            // One violation per refused attribute — a merge patch can
            // touch several locked attributes at once and the client
            // learns the whole refused set from this one response.
            // The public description is derived from the typed attribute
            // here (single source of wording — the variant carries no
            // caller- or vendor-supplied string to echo). Duplicates a
            // provider may repeat collapse to one violation each.
            DomainError::IdpFieldNotWritable { fields } => {
                let mut seen = std::collections::HashSet::new();
                let mut refused = fields.into_iter().filter(|a| seen.insert(*a));
                match refused.next() {
                    Some(first) => {
                        let mut builder = UserResource::invalid_argument().with_field_violation(
                            first.as_field_token(),
                            idp_managed_field_description(first),
                            account_management_sdk::field::IDP_MANAGED_FIELD,
                        );
                        for attribute in refused {
                            builder = builder.with_field_violation(
                                attribute.as_field_token(),
                                idp_managed_field_description(attribute),
                                account_management_sdk::field::IDP_MANAGED_FIELD,
                            );
                        }
                        builder.create()
                    }
                    // Contract violation — the variant documents a
                    // non-empty set. A 400 whose `field_violations[]` is
                    // empty attributes the refusal to nothing, so degrade
                    // to the generic `request` / `VALIDATION` pair.
                    None => UserResource::invalid_argument()
                        .with_field_violation(
                            field::REQUEST_FIELD,
                            "the identity provider refused the update",
                            field::VALIDATION,
                        )
                        .create(),
                }
            }

            // ---- NotFound (HTTP 404) — one resource per variant ----
            DomainError::NotFound { detail, resource } => TenantResource::not_found(detail)
                .with_resource(resource)
                .create(),
            DomainError::UserNotFound { detail, resource } => UserResource::not_found(detail)
                .with_resource(resource)
                .create(),
            DomainError::ServiceAccountNotFound { detail, resource } => {
                ServiceAccountResource::not_found(detail)
                    .with_resource(resource)
                    .create()
            }
            DomainError::ConversionRequestNotFound { detail, resource } => {
                ConversionRequestResource::not_found(detail)
                    .with_resource(resource)
                    .create()
            }
            // Both "schema unknown to registry" and "entry missing for
            // tenant" resolve to the same `TenantMetadataResource` 404;
            // `entry` carries the chained `schema_id` the caller supplied.
            DomainError::MetadataEntryNotFound { detail, entry } => {
                TenantMetadataResource::not_found(detail)
                    .with_resource(entry)
                    .create()
            }

            DomainError::UserGroupNotFound { detail, resource } => {
                UserGroupResource::not_found(detail)
                    .with_resource(resource)
                    .create()
            }

            // ---- FailedPrecondition / conditional request (HTTP 412) ----
            // The category defaults to 400, which a client cannot tell from a
            // malformed request. RFC 9110 answers a stale `If-Match` with 412.
            DomainError::UserGroupPreconditionFailed { detail } => {
                UserGroupResource::failed_precondition()
                    .with_precondition_violation(
                        precondition::REQUEST_SUBJECT,
                        detail,
                        precondition::PRECONDITION_FAILED_TYPE,
                    )
                    .with_override(Http::status_code(412))
                    .create()
            }

            // ---- Aborted (HTTP 409 with reason) ----
            DomainError::UserGroupConflict { reason, detail } => UserGroupResource::aborted(detail)
                .with_reason(reason.as_wire())
                .create(),
            DomainError::MetadataVersionMismatch {
                entry,
                expected,
                current,
            } => TenantMetadataResource::aborted(format!(
                "metadata version mismatch for {entry}: expected v{expected}, stored v{current}"
            ))
            .with_resource(entry)
            .with_reason(reason::aborted::METADATA_VERSION_MISMATCH)
            .create(),
            // The domain `reason` is curated upstream but the wire token
            // is the fixed `SERIALIZATION_CONFLICT` discriminator.
            DomainError::Aborted { reason: _, detail } => TenantResource::aborted(detail)
                .with_reason(reason::aborted::SERIALIZATION_CONFLICT)
                .create(),
            // 409, not 503: an ambiguous provision may have half-applied
            // upstream, so "retry the same request" — what a 503 signals
            // — would come back as a 400 ("name already live"). The
            // `AMBIGUOUS_OUTCOME` reason plus the curated detail steer
            // the caller into reconciliation instead. Every `detail`
            // arriving here is AM-owned fixed text (see `domain::idp`),
            // so interpolating it cannot relay adapter input.
            DomainError::ServiceAccountAmbiguous { detail } => ServiceAccountResource::aborted(
                format!("upstream outcome uncertain, state may have been retained: {detail}"),
            )
            .with_reason(reason::aborted::AMBIGUOUS_OUTCOME)
            .create(),

            // ---- AlreadyExists (HTTP 409) ----
            DomainError::AlreadyExists { detail } => TenantResource::already_exists(detail)
                .with_resource("tenant")
                .create(),
            // IdP-reported user uniqueness collision: both
            // the curated public detail and the stable `resource_name`
            // token derive from the typed field here — the single
            // source of the wording; the caller-supplied value is
            // never echoed.
            DomainError::UserAlreadyExists { field } => UserResource::already_exists(format!(
                "a user with this {} already exists",
                field.as_human_phrase()
            ))
            .with_resource(field.as_field_token())
            .create(),
            // Duplicate-on-create per AIP-193: the at-most-one-pending
            // invariant surfaces as HTTP 409 with the existing
            // `request_id` as the structural resource identifier.
            DomainError::PendingExists { request_id } => ConversionRequestResource::already_exists(
                format!("a pending conversion request already exists: {request_id}"),
            )
            .with_resource(request_id)
            .create(),

            // ---- FailedPrecondition (HTTP 400) ----
            DomainError::TypeNotAllowed { detail } => TenantResource::failed_precondition()
                .with_precondition_violation(
                    precondition::TENANT_TYPE_SUBJECT,
                    detail,
                    precondition::TYPE_NOT_ALLOWED_TYPE,
                )
                .create(),
            DomainError::TenantDepthExceeded { detail } => TenantResource::failed_precondition()
                .with_precondition_violation(
                    precondition::DEPTH_SUBJECT,
                    detail,
                    precondition::TENANT_DEPTH_EXCEEDED_TYPE,
                )
                .create(),
            DomainError::TenantHasChildren => TenantResource::failed_precondition()
                .with_precondition_violation(
                    precondition::TENANT_SUBJECT,
                    "tenant has child tenants",
                    precondition::TENANT_HAS_CHILDREN_TYPE,
                )
                .create(),
            DomainError::TenantHasResources { blocker } => TenantResource::failed_precondition()
                .with_precondition_violation(
                    precondition::TENANT_SUBJECT,
                    format!("tenant still owns resources: {blocker}"),
                    precondition::TENANT_HAS_RESOURCES_TYPE,
                )
                .create(),
            DomainError::InvalidActorForTransition {
                attempted_status,
                caller_side,
            } => ConversionRequestResource::failed_precondition()
                .with_precondition_violation(
                    precondition::CONVERSION_REQUEST_SUBJECT,
                    format!(
                        "invalid actor for conversion transition: \
                         attempted={attempted_status} caller_side={caller_side}"
                    ),
                    precondition::INVALID_ACTOR_FOR_TRANSITION_TYPE,
                )
                .create(),
            DomainError::AlreadyResolved => ConversionRequestResource::failed_precondition()
                .with_precondition_violation(
                    precondition::CONVERSION_REQUEST_SUBJECT,
                    "conversion request already resolved",
                    precondition::ALREADY_RESOLVED_TYPE,
                )
                .create(),
            DomainError::Conflict { detail } => TenantResource::failed_precondition()
                .with_precondition_violation(
                    precondition::REQUEST_SUBJECT,
                    detail,
                    precondition::PRECONDITION_FAILED_TYPE,
                )
                .create(),
            DomainError::UserGroupsDisabled => UserGroupResource::failed_precondition()
                .with_precondition_violation(
                    precondition::CONFIGURATION_SUBJECT,
                    "user groups are not enabled in this deployment",
                    precondition::USER_GROUPS_DISABLED_TYPE,
                )
                .create(),
            DomainError::FeatureDisabled { detail } => TenantResource::failed_precondition()
                .with_precondition_violation(
                    precondition::CONFIGURATION_SUBJECT,
                    detail,
                    precondition::FEATURE_DISABLED_TYPE,
                )
                .create(),

            // ---- Unauthenticated (HTTP 401) / PermissionDenied (HTTP 403) ----
            //
            // The registry's own refusal of the request's caller, as it
            // answered it: `caller_registry_failure` builds this variant
            // from those two categories only.
            DomainError::RegistryRefusedCaller(refusal) => refusal,

            // ---- PermissionDenied (HTTP 403) ----
            //
            // Counts the cross-tenant denials of the routes and of the SDK
            // client (PDP enforcer + storage scope-clamp). Two callers bypass
            // this mapping, so they are correctly not counted: the metadata
            // visibility probe, which swallows the denial into `Ok(false)`, and
            // the plugin of the identity directory, where a viewer without a
            // right is normal use. Macro-supplied default detail
            // ("You do not have permission to perform this operation")
            // matches the pre-migration wire shape.
            DomainError::CrossTenantDenied { cause: _ } => {
                emit_metric(AM_CROSS_TENANT_DENIAL, MetricKind::Counter, &[]);
                TenantResource::permission_denied()
                    .with_reason(reason::permission::CROSS_TENANT_DENIED)
                    .create()
            }

            // The reason is the one of the grant authority. Its detail can name
            // roles that the caller may not see, so it stays in the log.
            DomainError::UserGroupGrantRefused { reason, detail: _ } => {
                UserGroupResource::permission_denied()
                    .with_reason(reason)
                    .create()
            }

            // ---- ResourceExhausted (HTTP 429) ----
            //
            // Not part of the inter-gear SDK contract (no
            // `AccountManagementClient` method surfaces it); routed
            // directly to the canonical 429 quota envelope.
            DomainError::IntegrityCheckInProgress => {
                TenantResource::resource_exhausted("integrity check already in progress")
                    .with_quota_violation(
                        quota::INTEGRITY_CHECK,
                        "another integrity check is already in progress",
                    )
                    .create()
            }
            // `IntegrityCheckLeaseLost` shares the public retry contract
            // with `IntegrityCheckInProgress` — both surface as the same
            // canonical 429 envelope. The metric-label split
            // (`AbortedLeaseLost` vs `SkippedInProgress`) is observed at
            // the loop-driver layer, not the REST boundary, so collapsing
            // them here keeps the public contract stable.
            DomainError::IntegrityCheckLeaseLost => {
                TenantResource::resource_exhausted("integrity repair aborted: lease lost to a peer")
                    .with_quota_violation(
                        quota::INTEGRITY_CHECK,
                        "integrity repair aborted; another worker took the lease",
                    )
                    .create()
            }
            // Source-independent quota refusal on a service-account create.
            // Unlike the integrity gate this one IS part of the inter-gear
            // contract: a caller provisioning machine identities learns from
            // the 429 and the `service_accounts` subject that the tenant is
            // full, distinct from a 400 that no retry will fix. `detail` is
            // the fixed message from `domain::service_account`.
            DomainError::ServiceAccountQuotaExceeded { detail } => {
                ServiceAccountResource::resource_exhausted("service-account quota reached")
                    .with_quota_violation(quota::SERVICE_ACCOUNTS, detail)
                    .create()
            }

            DomainError::UserGroupMembershipQuotaExceeded { max } => {
                UserGroupResource::resource_exhausted("the user is in too many user groups")
                    .with_quota_violation(
                        quota::USER_GROUP_MEMBERSHIPS,
                        format!("a user can be a member of at most {max} user groups of a tenant"),
                    )
                    .create()
            }

            // ---- ServiceUnavailable (HTTP 503) ----
            //
            // `IdpUnavailable` collapses to the same 503 shape as generic
            // `ServiceUnavailable` (no `retry_after_seconds` — IdP retry
            // budgets are governed by the bootstrap saga, not the wire
            // hint). Provider `detail` can carry vendor SDK strings:
            // log a digest through `am.domain` and emit a fixed envelope
            // detail.
            DomainError::IdpUnavailable { detail } => {
                let (digest, len) = crate::domain::idp::redact_provider_detail(&detail);
                warn!(
                    target: "am.domain",
                    detail_digest = digest,
                    detail_len_chars = len,
                    "IdpUnavailable surfaced; provider detail redacted for log/envelope safety"
                );
                CanonicalError::service_unavailable()
                    .with_detail("IdP plugin unavailable")
                    .create()
            }
            // `detail` is curated upstream by the adapter that produced
            // the variant (DB classifier redaction, PDP wrapper, …) and
            // is forwarded so callers see the specific outage cause.
            DomainError::ServiceUnavailable {
                detail,
                retry_after,
                cause: _,
            } => with_retry_after(
                CanonicalError::service_unavailable().with_detail(detail),
                retry_after,
            )
            .create(),
            // The cause can name hosts, groups and the user. It is in the log.
            DomainError::UserCleanupPending {
                retry_after,
                cause: _,
            } => with_retry_after(
                CanonicalError::service_unavailable()
                    .with_reason(reason::unavailable::USER_DELETED_CLEANUP_PENDING)
                    .with_detail(USER_CLEANUP_PENDING),
                retry_after,
            )
            .create(),

            // ---- Unimplemented (HTTP 501) ----
            DomainError::UnsupportedOperation { detail, resource } => {
                unsupported_operation_error(&detail, resource)
            }

            // ---- Internal (HTTP 500) ----
            // Startup wiring handles this variant specially so it can never be
            // downgraded by `bootstrap.strict`. Keep the canonical mapping
            // complete for direct domain-service callers.
            DomainError::RootBindingMismatch { detail } => {
                CanonicalError::internal(detail).create()
            }
            DomainError::Internal {
                diagnostic,
                cause: _,
            } => CanonicalError::internal(diagnostic).create(),
        }
    }
}
// @cpt-end:cpt-cf-account-management-algo-errors-observability-error-to-problem-mapping:p1:inst-algo-etp-domain-to-canonical

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "sdk_error_mapping_tests.rs"]
mod sdk_error_mapping_tests;
