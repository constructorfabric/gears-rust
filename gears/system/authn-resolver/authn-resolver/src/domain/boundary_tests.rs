//! The resolver boundary (authn-resolver DESIGN §3.3): validation, error normalisation, unusable
//! successes and the rejection event, on the path both bindings share.

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthNResolverPluginSpecV1, AuthenticationOutcome,
    AuthenticationRequest, ClientCredentialsOutcome, ClientCredentialsRequest, RejectionReason,
    TokenSha256, WireSecurityContext,
};
use secrecy::SecretString;
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::Service;

const SENTINEL: &str = "tok-SENTINEL-c0de";

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.authn.backend.v1~"))]
struct Backend;

/// A service whose only plugin is `plugin`.
fn service_over(plugin: &Arc<MockAuthNResolver>) -> Service {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    let (id, content) = PluginV1::<AuthNResolverPluginSpecV1>::build_registration(
        "cf.builtin.mock.plugin.v1",
        "cf",
        0,
    )
    .unwrap();
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn AuthNResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        Arc::clone(plugin) as Arc<dyn AuthNResolverPluginBackend>,
    );
    Service::new(hub, "cf".to_owned())
}

fn marker() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec!["*".to_owned()])
}

async fn authenticate(
    service: &Service,
    token: &str,
) -> Result<AuthenticationOutcome, CanonicalError> {
    service
        .authenticate(marker(), AuthenticationRequest::new(token))
        .await
}

async fn exchange(service: &Service) -> Result<ClientCredentialsOutcome, CanonicalError> {
    service
        .exchange_client_credentials(marker(), ClientCredentialsRequest::new("svc", "secret"))
        .await
}

#[tokio::test]
async fn empty_fields_are_invalid_arguments_and_never_reach_the_plugin() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let service = service_over(&plugin);
    for result in [
        authenticate(&service, "").await.map(|_| ()),
        service
            .exchange_client_credentials(marker(), ClientCredentialsRequest::new(" ", "s"))
            .await
            .map(|_| ()),
        service
            .exchange_client_credentials(marker(), ClientCredentialsRequest::new("c", ""))
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(CanonicalError::InvalidArgument { .. })),
            "{result:?}"
        );
    }
    plugin.assert_authenticate_not_called();
    plugin.assert_exchange_not_called();
}

#[tokio::test]
async fn fresh_and_the_replaced_token_digest_reach_the_plugin() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    plugin.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "B")));
    let service = service_over(&plugin);
    service
        .authenticate(marker(), AuthenticationRequest::new("t").with_fresh(true))
        .await
        .unwrap();
    service
        .exchange_client_credentials(
            marker(),
            ClientCredentialsRequest::new("svc", "s").replacing(&SecretString::from("A")),
        )
        .await
        .unwrap();
    assert!(plugin.authenticate_calls()[0].fresh);
    assert!(
        plugin.exchange_calls()[0].replace_if_token_sha256 == Some(TokenSha256::of("A")),
        "the plugin did not get the digest of the replaced token"
    );
}

#[tokio::test]
async fn a_repeated_authenticate_reaches_the_plugin_every_time() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    let service = service_over(&plugin);
    for _ in 0..3 {
        authenticate(&service, "t").await.unwrap();
    }
    assert_eq!(plugin.authenticate_call_count(), 3);
}

#[traced_test]
#[tokio::test]
async fn a_backend_unauthenticated_becomes_a_neutral_internal() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Err(CanonicalError::unauthenticated()
        .with_reason("SENTINEL_REASON")
        .create()));
    plugin.exchange_returns(Err(CanonicalError::internal(SENTINEL).create()));
    let service = service_over(&plugin);

    let err = authenticate(&service, SENTINEL).await.unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    let err2 = exchange(&service).await.unwrap_err();
    assert!(matches!(err2, CanonicalError::Internal { .. }), "{err2:?}");
    for text in [format!("{err:?} {err}"), format!("{err2:?} {err2}")] {
        assert!(
            !text.contains("SENTINEL"),
            "the error text does not carry backend text"
        );
    }
    assert!(logs_contain("authn_resolver call failed"));
    assert!(!logs_contain("SENTINEL"));
}

#[tokio::test]
async fn documented_backend_categories_pass_with_a_neutral_message() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let service = service_over(&plugin);

    plugin.exchange_returns(Err(Backend::unimplemented(SENTINEL).create()));
    let err = exchange(&service).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unimplemented { .. }),
        "{err:?}"
    );
    assert!(!format!("{err:?}").contains("SENTINEL"));

    plugin.exchange_returns(Err(CanonicalError::service_unavailable()
        .with_detail(SENTINEL)
        .with_retry_after_seconds(7)
        .create()));
    let err = exchange(&service).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert_eq!(err.retry_after_seconds(), Some(7));
    assert!(!format!("{err:?}").contains("SENTINEL"));

    plugin.exchange_returns(Err(Backend::invalid_argument()
        .with_constraint(SENTINEL)
        .create()));
    let err = exchange(&service).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
    assert!(!format!("{err:?}").contains("SENTINEL"));
}

#[tokio::test]
async fn a_backend_deadline_is_service_unavailable() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Err(Backend::deadline_exceeded(SENTINEL).create()));
    let err = authenticate(&service_over(&plugin), "t").await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_nil_subject_or_tenant_success_is_internal() {
    for wire in [
        WireSecurityContext::new(Uuid::nil(), Uuid::from_u128(2), vec![]),
        WireSecurityContext::new(Uuid::from_u128(1), Uuid::nil(), vec![]),
    ] {
        let plugin = Arc::new(MockAuthNResolver::new());
        plugin.authenticate_returns(Ok(MockAuthNResolver::authenticated(wire.clone())));
        plugin.exchange_returns(Ok(MockAuthNResolver::issued(wire, "at")));
        let service = service_over(&plugin);
        let err = authenticate(&service, "t").await.unwrap_err();
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        let err = exchange(&service).await.unwrap_err();
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    }
}

#[traced_test]
#[tokio::test]
async fn a_rejection_is_an_answer_logged_without_the_credential() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Expired)));
    plugin.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::InvalidClient,
    )));
    let service = service_over(&plugin);

    assert!(matches!(
        authenticate(&service, SENTINEL).await.unwrap(),
        AuthenticationOutcome::Rejected(_)
    ));
    assert!(matches!(
        service
            .exchange_client_credentials(
                marker(),
                ClientCredentialsRequest::new("svc", SENTINEL)
                    .replacing(&SecretString::from(SENTINEL))
            )
            .await
            .unwrap(),
        ClientCredentialsOutcome::Rejected(_)
    ));
    assert!(logs_contain("authn_resolver rejected the credential"));
    assert!(logs_contain("reason=\"expired\""));
    assert!(logs_contain("reason=\"invalid_client\""));
    assert!(!logs_contain("SENTINEL"));
    let digest = serde_json::to_value(TokenSha256::of(SENTINEL)).unwrap();
    assert!(
        !logs_contain(digest.as_str().unwrap()),
        "the digest of the replaced token is logged"
    );
    assert!(!logs_contain("authn_resolver call failed"));
}

#[tokio::test]
async fn no_plugin_is_service_unavailable() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    let service = Service::new(hub, "cf".to_owned());
    let err = authenticate(&service, "t").await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}
