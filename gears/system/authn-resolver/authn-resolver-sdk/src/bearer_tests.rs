use std::sync::Arc;

use secrecy::ExposeSecret;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{AuthNError, BearerAuthenticator, DynBearerAuthenticator, SecurityContext};
use uuid::Uuid;

use super::*;
use crate::error::RejectionReason;
use crate::models::{AuthenticationResult, CachePolicy, WireSecurityContext};
use crate::testing::MockAuthNResolver;

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec!["*".to_owned()])
}

fn adapter(mock: &Arc<MockAuthNResolver>) -> AuthNResolverBearerAuthenticator {
    AuthNResolverBearerAuthenticator::new(Arc::clone(mock) as Arc<dyn AuthNResolverApi>)
}

#[tokio::test]
async fn a_success_carries_the_presented_bearer() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    let ctx = adapter(&mock).authenticate("presented").await.unwrap();
    assert_eq!(ctx.subject_id(), Uuid::from_u128(1));
    assert!(
        ctx.bearer_token().unwrap().expose_secret() == "presented",
        "the credential is the expected one"
    );
    let calls = mock.authenticate_calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].bearer_token.expose_secret() == "presented",
        "the credential is the expected one"
    );
    assert!(!calls[0].fresh);
}

#[tokio::test]
async fn an_exchanged_access_token_replaces_the_presented_bearer() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity(), CachePolicy::NoStore).with_access_token("exchanged"),
    )));
    let ctx = adapter(&mock).authenticate("presented").await.unwrap();
    assert!(
        ctx.bearer_token().unwrap().expose_secret() == "exchanged",
        "the credential is the expected one"
    );
}

#[tokio::test]
async fn a_rejection_is_an_invalid_token() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Expired)));
    assert!(matches!(
        adapter(&mock).authenticate("t").await,
        Err(AuthNError::InvalidToken)
    ));
}

#[tokio::test]
async fn an_unusable_success_is_other_not_anonymous() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::authenticated(
        WireSecurityContext::new(Uuid::nil(), Uuid::nil(), vec![]),
    )));
    let err = adapter(&mock).authenticate("t").await.unwrap_err();
    assert!(
        matches!(err, AuthNError::Other(ref m) if m == OTHER_FAILURE),
        "{err:?}"
    );
}

#[test]
fn errors_map_by_category_with_fixed_text() {
    let sentinel = "detail-SENTINEL-77";
    let unavailable = CanonicalError::service_unavailable()
        .with_detail(sentinel)
        .create();
    assert_eq!(
        map_error(&unavailable),
        BearerFailure::Unavailable(unavailable.title())
    );
    let internal = CanonicalError::internal(sentinel).create();
    let workload = CanonicalError::unauthenticated()
        .with_reason("MIXED_CREDENTIALS")
        .create();
    for (error, reason) in [
        (internal, "resolver_call_failed"),
        (workload, "workload_authentication_failed"),
    ] {
        let failure = map_error(&error);
        assert_eq!(
            failure,
            BearerFailure::CallFailed {
                category: error.title(),
                reason
            }
        );
        assert!(
            matches!(AuthNError::from(failure), AuthNError::Other(ref m) if m == OTHER_FAILURE)
        );
    }
}

#[test]
fn deadline_exceeded_is_unavailable() {
    #[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.core.authn_resolver.bearer_test.v1~"))]
    struct Resolver;

    let deadline = Resolver::deadline_exceeded("resolver deadline elapsed").create();
    assert!(matches!(
        AuthNError::from(map_error(&deadline)),
        AuthNError::Unavailable
    ));
}

#[test]
fn publishing_registers_once_and_keeps_an_explicit_authenticator() {
    let hub = ClientHub::new();
    let mock = Arc::new(MockAuthNResolver::new());
    hub.register::<dyn AuthNResolverApi>(mock);
    assert!(publish_bearer_authenticator(&hub).unwrap());
    let first = hub.get::<DynBearerAuthenticator>().unwrap();
    assert!(!publish_bearer_authenticator(&hub).unwrap());
    assert!(Arc::ptr_eq(
        &first,
        &hub.get::<DynBearerAuthenticator>().unwrap()
    ));
}

#[test]
fn publishing_without_a_resolver_fails() {
    let hub = ClientHub::new();
    assert!(publish_bearer_authenticator(&hub).is_err());
}

#[tokio::test]
async fn publishing_from_a_gear_view_into_the_process_hub() {
    let process = ClientHub::new();
    let view = ClientHub::new();
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    view.register::<dyn AuthNResolverApi>(mock.clone());
    assert!(publish_bearer_authenticator_from(&view, &process).unwrap());
    let ctx: SecurityContext = process
        .get::<DynBearerAuthenticator>()
        .unwrap()
        .authenticate("t")
        .await
        .unwrap();
    assert_eq!(ctx.subject_tenant_id(), Uuid::from_u128(2));
    assert_eq!(mock.authenticate_call_count(), 1);
}

#[test]
fn debug_hides_the_inner_client() {
    let mock = Arc::new(MockAuthNResolver::new());
    assert!(
        format!("{:?}", adapter(&mock)) == "AuthNResolverBearerAuthenticator { .. }",
        "the credential is the expected one"
    );
}
