//! Tests of [`normalize`]: every category keeps its category (or becomes the
//! one tenant-resolver DESIGN §3.3 names) and loses the peer's text.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use toolkit_canonical_errors::{CanonicalError, resource_error};
use uuid::Uuid;

use super::*;
use crate::error::{TENANT_RESOURCE_TYPE, is_tenant_not_found};

/// Text a peer might put in an error: must never survive normalization.
const SECRET: &str = "peer-secret-detail";

#[resource_error("gts.cf.core.am.tenant.v1~")]
struct ForgedTenant;

#[resource_error("gts.cf.core.other.thing.v1~")]
struct Other;

fn rendered(err: &CanonicalError) -> String {
    format!("{err:?} {err}")
}

fn assert_clean(err: &CanonicalError) {
    assert!(
        !rendered(err).contains(SECRET),
        "peer text survived: {err:?}"
    );
}

#[test]
fn a_tenant_not_found_stays_the_tenant_not_found_of_that_id() {
    let id = TenantId(Uuid::from_u128(7));
    let peer = ForgedTenant::not_found(SECRET)
        .with_resource(id.to_string())
        .create();

    let normalized = normalize(&peer);

    assert!(is_tenant_not_found(&normalized));
    assert_eq!(normalized.resource_type(), Some(TENANT_RESOURCE_TYPE));
    assert_eq!(normalized.resource_name(), Some(id.to_string().as_str()));
    assert_clean(&normalized);
}

#[test]
fn a_not_found_without_a_tenant_id_is_unavailable_not_absence() {
    let cases = [
        // A proxy's or a missing route's 404.
        Other::not_found(SECRET).with_resource("x").create(),
        // The tenant type with a name that is not a tenant id.
        ForgedTenant::not_found(SECRET)
            .with_resource(SECRET)
            .create(),
    ];
    for peer in cases {
        let normalized = normalize(&peer);
        assert!(
            matches!(normalized, CanonicalError::ServiceUnavailable { .. }),
            "{normalized:?}"
        );
        assert!(!is_tenant_not_found(&normalized));
        assert_clean(&normalized);
    }
}

#[test]
fn every_category_keeps_its_category_with_a_fixed_text() {
    let cases: Vec<(CanonicalError, &str)> = vec![
        (Other::cancelled().create(), "Cancelled"),
        (
            Other::invalid_argument()
                .with_field_violation("limit", SECRET, "INVALID_LIMIT")
                .create(),
            "InvalidArgument",
        ),
        (
            Other::deadline_exceeded(SECRET).create(),
            "DeadlineExceeded",
        ),
        (
            Other::already_exists(SECRET).with_resource(SECRET).create(),
            "AlreadyExists",
        ),
        (
            Other::permission_denied().with_reason(SECRET).create(),
            "PermissionDenied",
        ),
        (
            Other::resource_exhausted(SECRET)
                .with_quota_violation(SECRET, SECRET)
                .create(),
            "ResourceExhausted",
        ),
        (
            Other::failed_precondition()
                .with_precondition_violation(SECRET, SECRET, "STATE")
                .create(),
            "FailedPrecondition",
        ),
        (
            Other::aborted(SECRET)
                .with_resource(SECRET)
                .with_reason(SECRET)
                .create(),
            "Aborted",
        ),
        (
            Other::out_of_range(SECRET)
                .with_field_violation(SECRET, SECRET, "OUT_OF_RANGE")
                .create(),
            "OutOfRange",
        ),
        (Other::unimplemented(SECRET).create(), "Unimplemented"),
        (
            Other::data_loss(SECRET).with_resource(SECRET).create(),
            "DataLoss",
        ),
        (
            CanonicalError::unauthenticated()
                .with_reason(SECRET)
                .create(),
            "Unauthenticated",
        ),
        (Other::unknown(SECRET).create(), "Unknown"),
        (CanonicalError::internal(SECRET).create(), "Internal"),
        (
            CanonicalError::service_unavailable()
                .with_detail(SECRET)
                .create(),
            "ServiceUnavailable",
        ),
    ];
    for (peer, category) in cases {
        let normalized = normalize(&peer);
        assert!(
            format!("{normalized:?}").starts_with(category),
            "{category}: {normalized:?}"
        );
        assert_clean(&normalized);
    }
}

#[test]
fn the_retry_hint_survives() {
    let unavailable = CanonicalError::service_unavailable()
        .with_detail(SECRET)
        .with_retry_after_seconds(7)
        .create();
    assert_eq!(normalize(&unavailable).retry_after_seconds(), Some(7));

    let exhausted = Other::resource_exhausted(SECRET)
        .with_quota_violation(SECRET, SECRET)
        .with_quota_violation_retry_after_seconds(9)
        .create();
    assert_eq!(normalize(&exhausted).retry_after_seconds(), Some(9));
}

#[test]
fn the_denials_carry_fixed_reasons() {
    let denied = normalize(&Other::permission_denied().with_reason(SECRET).create());
    assert!(rendered(&denied).contains("TENANT_RESOLVER_CALL_DENIED"));

    let unauthenticated = normalize(
        &CanonicalError::unauthenticated()
            .with_reason(SECRET)
            .create(),
    );
    assert!(rendered(&unauthenticated).contains("TENANT_RESOLVER_CALL_UNAUTHENTICATED"));
}

/// The calls carry no end user, so a refused credential is this workload's
/// own: every consumer gets that diagnostic here, without the peer's text.
#[test]
#[tracing_test::traced_test]
fn a_refused_credential_is_logged_as_this_workloads_own() {
    let refused = sanitized(
        "get_tenant",
        &CanonicalError::unauthenticated()
            .with_reason(SECRET)
            .create(),
        &[],
    );
    assert!(matches!(refused, CanonicalError::Unauthenticated { .. }));
    assert!(logs_contain("ERROR"));
    assert!(logs_contain("this workload's internal credential"));
    assert!(logs_contain("get_tenant"));
    assert!(!logs_contain(SECRET));
}

/// A refusal by the backend is no credential problem.
#[test]
#[tracing_test::traced_test]
fn a_denial_is_not_logged_as_a_credential_problem() {
    let denied = sanitized(
        "get_tenant",
        &Other::permission_denied().with_reason(SECRET).create(),
        &[],
    );
    assert!(matches!(denied, CanonicalError::PermissionDenied { .. }));
    assert!(!logs_contain("credential"));
}
