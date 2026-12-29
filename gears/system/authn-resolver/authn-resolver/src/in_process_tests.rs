//! Exercise `AuthNResolverApi` and the published `DynBearerAuthenticator` on
//! one hub with the static plugin or, for call tracking, the SDK mock.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverApi, AuthNResolverPluginBackend, AuthNResolverPluginSpecV1, AuthenticationOutcome,
    AuthenticationRequest, AuthenticationResult, CachePolicy, ClientCredentialsOutcome,
    ClientCredentialsRequest, RejectionReason, WireSecurityContext,
};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use static_authn_plugin::StaticAuthNPlugin;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::contracts::Gear as _;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ConfigProvider, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{
    AuthNError, BearerAuthenticator as _, DynBearerAuthenticator, PlatformSecurityContext,
};
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::AuthNResolver;

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.authn.backend.v1~"))]
struct Backend;

struct FixedConfig(Value);

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

fn config_of(config: &Value) -> Arc<FixedConfig> {
    Arc::new(FixedConfig(json!({ "config": config })))
}

fn ctx(gear: &str, config: &Value, hub: &Arc<ClientHub>) -> GearCtx {
    GearCtx::new(
        gear,
        Uuid::new_v4(),
        config_of(config),
        Arc::clone(hub),
        CancellationToken::new(),
    )
}

fn marker() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

/// A Hub with the types registry fake installed.
fn hub_with_registry() -> (Arc<ClientHub>, Arc<MockTypesRegistry>) {
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    (hub, registry)
}

/// Initialise the resolver gear for vendor `cf` on `hub`.
async fn init_resolver(hub: &Arc<ClientHub>) {
    AuthNResolver::default()
        .init(&ctx("authn-resolver", &json!({ "vendor": "cf" }), hub))
        .await
        .expect("resolver init");
}

/// The static plugin's configuration: one user token, one S2S client that issues a bearer.
fn static_config() -> Value {
    json!({
        "vendor": "cf",
        "priority": 1,
        "mode": "static_tokens",
        "tokens": [{
            "token": "user-token",
            "identity": {
                "subject_id": Uuid::from_u128(11),
                "subject_tenant_id": Uuid::from_u128(12),
                "token_scopes": ["read"],
            }
        }],
        "s2s_credentials": [{
            "client_id": "svc",
            "client_secret": "svc-secret",
            "bearer_token": "svc-access-token",
            "identity": {
                "subject_id": Uuid::from_u128(21),
                "subject_tenant_id": Uuid::from_u128(22),
            }
        }]
    })
}

/// The static plugin gear and the resolver gear on one Hub, the plugin's instance published
/// and admitted as the runtime does before `init`.
async fn static_platform() -> Arc<ClientHub> {
    let (hub, registry) = hub_with_registry();
    let config = static_config();
    let manifest = StaticAuthNPlugin::default()
        .descriptor()
        .build_gts_manifest(&FixedConfig(json!({ "config": config.clone() })))
        .expect("manifest");
    for (id, content) in manifest.documents() {
        registry.seed(id.id(), content.clone());
    }
    let plugin_ctx = ctx("static-authn-plugin", &config, &hub)
        .with_gts_publication_manifest_for_test(Arc::new(manifest));
    StaticAuthNPlugin::default()
        .init(&plugin_ctx)
        .await
        .expect("plugin init");
    init_resolver(&hub).await;
    hub
}

/// A registry and a single bound SDK mock for vendor `cf`.
fn mock_backend(plugin: &Arc<MockAuthNResolver>) -> (Arc<ClientHub>, Arc<MockTypesRegistry>) {
    let (hub, registry) = hub_with_registry();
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
    (hub, registry)
}

/// The resolver gear over the SDK mock as the only (selected) plugin.
async fn mock_platform(plugin: &Arc<MockAuthNResolver>) -> Arc<ClientHub> {
    let (hub, _) = mock_backend(plugin);
    init_resolver(&hub).await;
    hub
}

/// Enabling REST must not move selection into startup. A failed selection
/// ends that call, and the next operation can recover without a restart.
#[tokio::test(start_paused = true)]
async fn both_roles_select_on_demand_and_share_only_a_successful_selection() {
    for enabled in [false, true] {
        let plugin = Arc::new(MockAuthNResolver::new());
        plugin.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
        plugin.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "service-token")));
        let (hub, registry) = mock_backend(&plugin);
        registry.inject(
            Fault::on(Call::List)
                .first(1)
                .fail(CanonicalError::service_unavailable().create()),
        );
        let config = json!({"vendor": "cf", "rest": {"enabled": enabled}});
        let ctx = ctx("authn-resolver", &config, &hub);
        let gear = AuthNResolver::default();
        gear.init(&ctx).await.unwrap();
        gear.post_init(&ctx).await.unwrap();
        assert_eq!(registry.calls(Call::List), 0, "selection must stay lazy");

        let api = api(&hub);
        let first = api
            .authenticate(marker(), AuthenticationRequest::new("token"))
            .await;
        assert!(matches!(
            first,
            Err(CanonicalError::ServiceUnavailable { .. })
        ));
        assert_eq!(registry.calls(Call::List), 1, "no retry loop");
        plugin.assert_authenticate_not_called();

        let issued = api
            .exchange_client_credentials(marker(), ClientCredentialsRequest::new("svc", "secret"))
            .await;
        assert!(matches!(issued, Ok(ClientCredentialsOutcome::Issued(_))));
        assert_eq!(registry.calls(Call::List), 2, "retry on the next call");

        let next = api
            .authenticate(marker(), AuthenticationRequest::new("token"))
            .await;
        assert!(matches!(next, Ok(AuthenticationOutcome::Authenticated(_))));
        assert_eq!(registry.calls(Call::List), 2, "reuse the selected plugin");
    }
}

/// Whether `context` carries `expected` as its bearer; a boolean, so a failure never prints a
/// credential.
fn bearer_is(context: &toolkit_security::SecurityContext, expected: &str) -> bool {
    context
        .bearer_token()
        .is_some_and(|bearer| bearer.expose_secret() == expected)
}

fn api(hub: &ClientHub) -> Arc<dyn AuthNResolverApi> {
    hub.get::<dyn AuthNResolverApi>()
        .expect("the resolver provides its API")
}

fn bearer(hub: &ClientHub) -> Arc<DynBearerAuthenticator> {
    hub.get::<DynBearerAuthenticator>()
        .expect("the resolver publishes a bearer authenticator")
}

#[tokio::test]
async fn authenticate_reaches_the_static_plugin_through_the_hub() {
    let hub = static_platform().await;
    let api = api(&hub);

    let request = AuthenticationRequest::new("user-token");
    let presented = request.bearer_token.clone();
    let Ok(AuthenticationOutcome::Authenticated(result)) =
        api.authenticate(marker(), request).await
    else {
        panic!("the configured token authenticates");
    };
    let context = result.security_context(presented.as_secret()).unwrap();
    assert_eq!(context.subject_id(), Uuid::from_u128(11));
    assert_eq!(context.subject_tenant_id(), Uuid::from_u128(12));
    assert_eq!(context.token_scopes(), ["read".to_owned()]);
    assert!(
        bearer_is(&context, "user-token"),
        "no access token: the presented token is the bearer"
    );

    let unknown = api
        .authenticate(marker(), AuthenticationRequest::new("unknown"))
        .await
        .unwrap();
    assert!(
        matches!(&unknown, AuthenticationOutcome::Rejected(r) if r.reason == RejectionReason::Invalid),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn exchange_reaches_the_static_plugin_through_the_hub() {
    let hub = static_platform().await;
    let api = api(&hub);

    let Ok(ClientCredentialsOutcome::Issued(result)) = api
        .exchange_client_credentials(marker(), ClientCredentialsRequest::new("svc", "svc-secret"))
        .await
    else {
        panic!("the configured client is issued a token");
    };
    let context = result.security_context().unwrap();
    assert_eq!(context.subject_id(), Uuid::from_u128(21));
    assert!(
        bearer_is(&context, "svc-access-token"),
        "the issued token is the bearer"
    );

    let wrong = api
        .exchange_client_credentials(marker(), ClientCredentialsRequest::new("svc", "wrong"))
        .await
        .unwrap();
    assert!(
        matches!(&wrong, ClientCredentialsOutcome::Rejected(r) if r.reason == RejectionReason::InvalidClient),
        "{wrong:?}"
    );
}

#[tokio::test]
async fn the_published_bearer_authenticator_maps_the_static_plugin_answers() {
    let hub = static_platform().await;
    let bearer = bearer(&hub);

    let context = bearer.authenticate("user-token").await.unwrap();
    assert_eq!(context.subject_id(), Uuid::from_u128(11));
    assert!(matches!(
        bearer.authenticate("unknown").await,
        Err(AuthNError::InvalidToken)
    ));
}

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec!["*".to_owned()])
}

/// Every local call must reach the backend even if it allows reuse.
/// Step-up's `fresh` flag must pass through unchanged.
#[tokio::test]
async fn every_authenticate_and_fresh_reach_the_selected_backend() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let expires_at = time::UtcDateTime::now() + time::Duration::hours(1);
    plugin.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(
            identity().with_expires_at(expires_at),
            CachePolicy::MaxAge(std::time::Duration::from_secs(600)),
        ),
    )));
    let hub = mock_platform(&plugin).await;
    let api = api(&hub);

    for _ in 0..2 {
        api.authenticate(marker(), AuthenticationRequest::new("t"))
            .await
            .unwrap();
    }
    api.authenticate(marker(), AuthenticationRequest::new("t").with_fresh(true))
        .await
        .unwrap();

    let calls = plugin.authenticate_calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls.iter().map(|c| c.fresh).collect::<Vec<_>>(),
        [false, false, true]
    );
}

/// Both the API's and the bearer adapter's context carry the backend's access token, not the
/// presented one.
#[tokio::test]
async fn an_access_token_is_the_effective_bearer_on_both_paths() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity(), CachePolicy::NoStore)
            .with_access_token("exchanged-access-token"),
    )));
    let hub = mock_platform(&plugin).await;

    let request = AuthenticationRequest::new("presented-key");
    let presented = request.bearer_token.clone();
    let Ok(AuthenticationOutcome::Authenticated(result)) =
        api(&hub).authenticate(marker(), request).await
    else {
        panic!("authenticated");
    };
    let from_api = result.security_context(presented.as_secret()).unwrap();
    let from_bearer = bearer(&hub).authenticate("presented-key").await.unwrap();

    for context in [from_api, from_bearer] {
        assert!(
            bearer_is(&context, "exchanged-access-token"),
            "the access token is the bearer"
        );
    }
}

/// A backend deadline comes out of the resolver as `ServiceUnavailable`, which the bearer
/// adapter maps to `Unavailable`; a rejection is `InvalidToken`.
#[tokio::test]
async fn the_bearer_adapter_maps_backend_failures() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Err(Backend::deadline_exceeded("slow").create()));
    let hub = mock_platform(&plugin).await;
    assert!(matches!(
        bearer(&hub).authenticate("t").await,
        Err(AuthNError::Unavailable)
    ));

    let rejecting = Arc::new(MockAuthNResolver::new());
    rejecting.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Expired)));
    let hub = mock_platform(&rejecting).await;
    assert!(matches!(
        bearer(&hub).authenticate("t").await,
        Err(AuthNError::InvalidToken)
    ));
}
