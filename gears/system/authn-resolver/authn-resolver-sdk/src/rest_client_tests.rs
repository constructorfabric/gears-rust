#![allow(clippy::expect_used)]

use toolkit_canonical_errors::{CanonicalError, resource_error};

use super::normalize;

/// Stands in for a credential a peer echoed into its error text.
const SENTINEL: &str = "sentinel-secret-8f3a";

#[resource_error(toolkit_gts::gts_id!("cf.core.authn_resolver.peer_test.v1~"))]
struct Peer;

/// One error of every category, each carrying [`SENTINEL`] wherever the
/// category takes text.
fn every_category() -> Vec<CanonicalError> {
    vec![
        Peer::cancelled().create(),
        Peer::unknown(SENTINEL).create(),
        Peer::invalid_argument().with_constraint(SENTINEL).create(),
        Peer::deadline_exceeded(SENTINEL).create(),
        Peer::not_found(SENTINEL).with_resource(SENTINEL).create(),
        Peer::already_exists(SENTINEL)
            .with_resource(SENTINEL)
            .create(),
        Peer::permission_denied().with_reason(SENTINEL).create(),
        Peer::resource_exhausted(SENTINEL)
            .with_quota_violation(SENTINEL, SENTINEL)
            .create(),
        Peer::failed_precondition()
            .with_precondition_violation(SENTINEL, SENTINEL, SENTINEL)
            .create(),
        Peer::aborted(SENTINEL)
            .with_resource(SENTINEL)
            .with_reason(SENTINEL)
            .create(),
        Peer::out_of_range(SENTINEL)
            .with_field_violation(SENTINEL, SENTINEL, SENTINEL)
            .create(),
        Peer::unimplemented(SENTINEL).create(),
        CanonicalError::internal(SENTINEL).create(),
        CanonicalError::service_unavailable()
            .with_detail(SENTINEL)
            .create(),
        Peer::data_loss(SENTINEL).with_resource(SENTINEL).create(),
        CanonicalError::unauthenticated()
            .with_reason(SENTINEL)
            .create(),
    ]
}

/// Every category survives normalisation; nothing the peer wrote does.
#[test]
fn normalisation_keeps_only_the_category() {
    let errors = every_category();
    assert_eq!(errors.len(), 16, "every canonical category");
    for err in errors {
        let normalised = normalize(&err);
        assert_eq!(normalised.title(), err.title());
        assert!(
            !format!("{normalised:?}").contains(SENTINEL),
            "{} keeps peer text",
            err.title()
        );
        assert!(
            !normalised.detail().contains(SENTINEL),
            "{} keeps peer detail",
            err.title()
        );
    }
}

/// The retry hint survives where the category carries one.
#[test]
fn normalisation_keeps_the_retry_hint() {
    let unavailable = CanonicalError::service_unavailable()
        .with_detail(SENTINEL)
        .with_retry_after_seconds(7)
        .create();
    let exhausted = Peer::resource_exhausted(SENTINEL)
        .with_quota_violation(SENTINEL, SENTINEL)
        .with_quota_violation_retry_after_seconds(9)
        .create();
    let bare = CanonicalError::service_unavailable().create();

    assert_eq!(normalize(&unavailable).retry_after_seconds(), Some(7));
    assert_eq!(normalize(&exhausted).retry_after_seconds(), Some(9));
    assert_eq!(normalize(&bare).retry_after_seconds(), None);
}

/// A plaintext `401` from a proxy keeps its category: it says the calling
/// workload failed authentication, never that a token was rejected.
#[test]
fn an_unauthenticated_call_stays_unauthenticated() {
    let err = CanonicalError::unauthenticated()
        .with_reason(SENTINEL)
        .create();

    let normalised = normalize(&err);

    assert!(matches!(normalised, CanonicalError::Unauthenticated { .. }));
}
