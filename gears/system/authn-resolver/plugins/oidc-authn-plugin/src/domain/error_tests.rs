use authn_resolver_sdk::RejectionReason;
use toolkit_canonical_errors::CanonicalError;

use super::*;

/// Every way a presented token can be wrong.
fn token_faults() -> Vec<AuthNError> {
    vec![
        AuthNError::SignatureInvalid,
        AuthNError::UnsupportedTokenFormat,
        AuthNError::UntrustedIssuer,
        AuthNError::MissingClaim("tenant_id".to_owned()),
        AuthNError::InvalidSubject,
        AuthNError::InvalidTenant,
        AuthNError::KidNotFound,
        AuthNError::UnsupportedAlgorithm,
        AuthNError::InvalidAudience,
        AuthNError::InvalidTokenType,
        AuthNError::UnrepresentableExpiry,
    ]
}

fn outages() -> Vec<AuthNError> {
    vec![
        AuthNError::IdpUnreachable,
        AuthNError::CryptoUnavailable("backend failed".to_owned()),
        AuthNError::HttpClientUnavailable("overloaded".to_owned()),
    ]
}

fn endpoint_faults() -> Vec<AuthNError> {
    vec![
        AuthNError::TokenEndpointUnsuccessfulStatus(302),
        AuthNError::TokenResponseParseFailed,
        AuthNError::TokenResponseUnusable,
        AuthNError::TokenEndpointRefused,
        AuthNError::TokenEndpointNotConfigured,
    ]
}

#[test]
fn an_invalid_presented_token_is_rejected_as_invalid() {
    for error in token_faults() {
        let label = error.to_string();
        assert_eq!(
            error.inbound().unwrap(),
            RejectionReason::Invalid,
            "{label}"
        );
    }
}

#[test]
fn an_expired_presented_token_is_rejected_as_expired() {
    assert_eq!(
        AuthNError::TokenExpired.inbound().unwrap(),
        RejectionReason::Expired
    );
}

#[test]
fn an_outage_is_service_unavailable_on_both_operations() {
    for error in outages() {
        assert!(!matches!(error, AuthNError::IdpUnreachable) || error.is_idp_failure());
        let label = error.to_string();
        assert!(
            matches!(
                error.inbound(),
                Err(CanonicalError::ServiceUnavailable { .. })
            ),
            "{label}"
        );
    }
    for error in outages() {
        assert!(matches!(
            error.exchange(),
            CanonicalError::ServiceUnavailable { .. }
        ));
    }
}

#[test]
fn local_failures_are_not_idp_failures() {
    assert!(!AuthNError::CryptoUnavailable("x".to_owned()).is_idp_failure());
    assert!(!AuthNError::HttpClientUnavailable("x".to_owned()).is_idp_failure());
    assert!(!AuthNError::TokenResponseParseFailed.is_idp_failure());
    assert!(!AuthNError::TokenEndpointNotConfigured.is_idp_failure());
    assert!(AuthNError::IdpUnreachable.is_idp_failure());
}

#[test]
fn an_unusable_issued_token_or_endpoint_answer_is_internal() {
    // The same invalid JWT that is a rejection inbound is the IdP's fault
    // when it was just issued.
    for error in token_faults()
        .into_iter()
        .chain(std::iter::once(AuthNError::TokenExpired))
        .chain(endpoint_faults())
    {
        let label = error.to_string();
        assert!(
            matches!(error.exchange(), CanonicalError::Internal { .. }),
            "{label}"
        );
    }
    for error in endpoint_faults() {
        assert!(matches!(
            error.inbound(),
            Err(CanonicalError::Internal { .. })
        ));
    }
}

/// Claims that passed validation but cannot form a security context are the
/// plugin's failure on both operations, never a rejection of the token.
#[test]
fn an_unbuildable_security_context_is_internal_on_both_operations() {
    assert!(matches!(
        AuthNError::SecurityContextBuild.inbound(),
        Err(CanonicalError::Internal { .. })
    ));
    assert!(matches!(
        AuthNError::SecurityContextBuild.exchange(),
        CanonicalError::Internal { .. }
    ));
}

#[test]
fn canonical_errors_carry_fixed_text() {
    let detail = "secret-SENTINEL";
    let errors = [
        AuthNError::CryptoUnavailable(detail.to_owned()).exchange(),
        AuthNError::HttpClientUnavailable(detail.to_owned()).exchange(),
        AuthNError::MissingClaim(detail.to_owned()).exchange(),
    ];
    for error in errors {
        assert!(!format!("{error:?} {error}").contains("SENTINEL"));
    }
}

#[test]
fn metric_labels_are_stable() {
    for error in token_faults()
        .into_iter()
        .chain(std::iter::once(AuthNError::TokenExpired))
    {
        assert_eq!(error.metric_label(), "unauthorized", "{error}");
    }
    for error in outages() {
        assert_eq!(error.metric_label(), "service_unavailable", "{error}");
    }
    for error in endpoint_faults() {
        assert_eq!(error.metric_label(), "token_acquisition_failed", "{error}");
    }
    assert_eq!(AuthNError::SecurityContextBuild.metric_label(), "internal");
}
