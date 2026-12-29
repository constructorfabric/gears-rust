use std::sync::Arc;

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use super::*;

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec![])
}

fn marker() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

#[tokio::test]
async fn an_unconfigured_operation_is_an_explicit_error() {
    let mock = MockAuthNResolver::new();
    let err = AuthNResolverApi::authenticate(&mock, marker(), AuthenticationRequest::new("t"))
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }));
    assert!(format!("{err:?}").contains("not configured"));
    assert_eq!(mock.authenticate_call_count(), 1);
    mock.assert_exchange_not_called();
}

#[tokio::test]
async fn operations_are_configured_independently_and_by_request() {
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(|req| {
        Ok(if req.bearer_token.expose_secret() == "good" {
            MockAuthNResolver::authenticated(identity())
        } else {
            MockAuthNResolver::rejected(RejectionReason::Invalid)
        })
    });
    mock.exchange_returns(Err(CanonicalError::service_unavailable().create()));

    let good = AuthNResolverApi::authenticate(&mock, marker(), AuthenticationRequest::new("good"))
        .await
        .unwrap();
    assert!(matches!(good, AuthenticationOutcome::Authenticated(_)));
    let bad = AuthNResolverApi::authenticate(&mock, marker(), AuthenticationRequest::new("bad"))
        .await
        .unwrap();
    assert!(matches!(bad, AuthenticationOutcome::Rejected(_)));
    let err = AuthNResolverApi::exchange_client_credentials(
        &mock,
        marker(),
        ClientCredentialsRequest::new("c", "s"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CanonicalError::ServiceUnavailable { .. }));

    assert_eq!(mock.authenticate_call_count(), 2);
    assert_eq!(mock.exchange_call_count(), 1);
    let seen: Vec<String> = mock
        .authenticate_calls()
        .iter()
        .map(|r| r.bearer_token.expose_secret().to_owned())
        .collect();
    assert_eq!(seen, ["good", "bad"]);
}

#[tokio::test]
async fn the_backend_trait_shares_the_configuration() {
    let mock = MockAuthNResolver::new();
    mock.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "at")));
    let out = AuthNResolverPluginBackend::exchange_client_credentials(
        &mock,
        marker(),
        ClientCredentialsRequest::new("c", "s"),
    )
    .await
    .unwrap();
    assert!(matches!(out, ClientCredentialsOutcome::Issued(_)));
    assert_eq!(mock.exchange_call_count(), 1);
}

#[tokio::test]
async fn instances_are_isolated_and_concurrency_safe() {
    let a = Arc::new(MockAuthNResolver::new());
    let b = MockAuthNResolver::new();
    a.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    let tasks: Vec<_> = (0..16)
        .map(|_| {
            let a = Arc::clone(&a);
            tokio::spawn(async move {
                AuthNResolverApi::authenticate(&*a, marker(), AuthenticationRequest::new("t"))
                    .await
                    .unwrap();
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(a.authenticate_call_count(), 16);
    b.assert_authenticate_not_called();
}

#[test]
fn assertion_messages_and_debug_carry_counts_only() {
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(|_| Ok(MockAuthNResolver::rejected(RejectionReason::Invalid)));
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(AuthNResolverApi::authenticate(
        &mock,
        marker(),
        AuthenticationRequest::new("tok-SENTINEL"),
    ))
    .unwrap();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        mock.assert_authenticate_not_called();
    }))
    .unwrap_err();
    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(message.contains("got 1"), "{message}");
    assert!(!message.contains("SENTINEL"));
    let debug = format!("{mock:?}");
    assert_eq!(
        debug,
        "MockAuthNResolver { authenticate_calls: 1, exchange_calls: 0 }"
    );
}
