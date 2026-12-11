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

mod delivery {
    use time::UtcDateTime;
    use uuid::Uuid;

    use super::super::{CallTime, delivered_authentication, delivered_issuance, usable_issuance};
    use crate::error::RejectionReason;
    use crate::models::{
        AuthenticationOutcome, AuthenticationResult, CachePolicy, ClientCredentialsOutcome,
        ClientCredentialsResult, WireSecurityContext,
    };

    fn identity(expires_at: UtcDateTime) -> WireSecurityContext {
        WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), Vec::new())
            .with_expires_at(expires_at)
    }

    fn now() -> UtcDateTime {
        UtcDateTime::from_unix_timestamp(1_000_000).expect("a timestamp")
    }

    /// An instant call answered at `now()`.
    fn at_once() -> CallTime {
        CallTime {
            started: now(),
            elapsed: std::time::Duration::ZERO,
            now: now(),
        }
    }

    /// C-3: a call that took 3s while the wall clock was set back 10s.
    fn rewound() -> CallTime {
        CallTime {
            started: now(),
            elapsed: std::time::Duration::from_secs(3),
            now: now() - time::Duration::seconds(7),
        }
    }

    /// C-4: the uncached client never delivers a credential that expired in
    /// transit; a live one passes unchanged.
    #[test]
    fn an_authentication_expired_in_transit_is_rejected_as_expired() {
        let outcome = |expires_at| {
            AuthenticationOutcome::Authenticated(AuthenticationResult::new(
                identity(expires_at),
                CachePolicy::NoStore,
            ))
        };
        assert!(matches!(
            delivered_authentication(outcome(now()), at_once()),
            AuthenticationOutcome::Rejected(r) if r.reason == RejectionReason::Expired
        ));
        assert!(matches!(
            delivered_authentication(outcome(now() + time::Duration::seconds(1)), at_once()),
            AuthenticationOutcome::Authenticated(_)
        ));
    }

    #[test]
    fn a_token_expired_in_transit_is_not_delivered() {
        let outcome = |expires_at| {
            ClientCredentialsOutcome::Issued(
                ClientCredentialsResult::new(identity(expires_at), CachePolicy::NoStore)
                    .with_access_token("tok"),
            )
        };
        assert!(matches!(
            delivered_issuance(outcome(now()), at_once()),
            Err(toolkit_canonical_errors::CanonicalError::ServiceUnavailable { .. })
        ));
        assert!(matches!(
            delivered_issuance(outcome(now() + time::Duration::seconds(1)), at_once()),
            Ok(ClientCredentialsOutcome::Issued(_))
        ));
    }

    /// C-3: a credential with 2s left at the start of a 3s call is expired,
    /// even though the wall clock, set back meanwhile, says otherwise.
    #[test]
    fn a_wall_rewind_during_the_call_does_not_revive_a_credential() {
        let expires_at = now() + time::Duration::seconds(2);
        assert!(matches!(
            delivered_authentication(
                AuthenticationOutcome::Authenticated(AuthenticationResult::new(
                    identity(expires_at),
                    CachePolicy::NoStore,
                )),
                rewound(),
            ),
            AuthenticationOutcome::Rejected(r) if r.reason == RejectionReason::Expired
        ));
        assert!(matches!(
            delivered_issuance(
                ClientCredentialsOutcome::Issued(
                    ClientCredentialsResult::new(identity(expires_at), CachePolicy::NoStore)
                        .with_access_token("tok"),
                ),
                rewound(),
            ),
            Err(toolkit_canonical_errors::CanonicalError::ServiceUnavailable { .. })
        ));
    }

    /// C-16: an issued but empty token is no credential; an absent one is a
    /// supported outcome.
    #[test]
    fn an_empty_issued_token_is_not_usable() {
        let issued = |token: Option<&str>| {
            let result = ClientCredentialsResult::new(
                identity(now() + time::Duration::hours(1)),
                CachePolicy::NoStore,
            );
            ClientCredentialsOutcome::Issued(match token {
                Some(token) => result.with_access_token(token),
                None => result,
            })
        };
        assert!(matches!(
            usable_issuance(issued(Some(""))),
            Err(toolkit_canonical_errors::CanonicalError::Internal { .. })
        ));
        assert!(usable_issuance(issued(None)).is_ok());
        assert!(usable_issuance(issued(Some("tok"))).is_ok());
    }
}
