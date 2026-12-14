//! Plugin selection over the platform catalogue.
//!
//! Each mock plugin accepts every token as a subject typed with its own name, so
//! the answer says which plugin the service selected.

use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthNResolverPluginSpecV1, AuthenticationOutcome,
    AuthenticationRequest, WireSecurityContext,
};
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

use super::{DISCOVERY_BUDGET, Service};
use crate::domain::DomainError;

/// An error scope for the failures the fake registry answers with.
#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.core.types_registry.entity.v1~"))]
struct Catalogue;

/// A plugin that accepts every token as a subject of type `name`.
fn named(name: &'static str) -> Arc<MockAuthNResolver> {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::authenticated(
        WireSecurityContext::new(uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2), vec![])
            .with_subject_type(name),
    )));
    mock
}

/// Publishes `segment` under `vendor`/`priority` in `registry`, and returns its id.
fn publish(registry: &MockTypesRegistry, segment: &str, vendor: &str, priority: i16) -> String {
    let (id, content) =
        PluginV1::<AuthNResolverPluginSpecV1>::build_registration(segment, vendor, priority)
            .expect("a valid registration");
    registry.seed(id.as_ref(), content);
    id.as_ref().to_owned()
}

/// Binds a running plugin named `name` under the scope of `id`.
fn run(hub: &ClientHub, id: &str, name: &'static str) {
    hub.register_scoped::<dyn AuthNResolverPluginBackend>(ClientScope::gts_id(id), named(name));
}

fn hub_with(registry: &Arc<MockTypesRegistry>) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    hub
}

/// The plugin `service` selected, by the name it refused the token with.
async fn selected(service: &Service) -> Result<String, DomainError> {
    let plugin = service.get_plugin().await?;
    match plugin
        .authenticate(
            PlatformSecurityContext::outbound_marker(),
            AuthenticationRequest::new("token"),
        )
        .await
    {
        Ok(AuthenticationOutcome::Authenticated(result)) => Ok(result
            .security_context
            .subject_type
            .expect("a named plugin types its subject")),
        other => panic!("a named plugin always authenticates: {other:?}"),
    }
}

#[tokio::test]
async fn the_lowest_priority_running_plugin_of_the_vendor_is_selected() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    let low = publish(&registry, "cf.builtin.low.plugin.v1", "cf", 10);
    let high = publish(&registry, "cf.builtin.high.plugin.v1", "cf", 50);
    let other = publish(&registry, "cf.builtin.other.plugin.v1", "acme", 0);
    run(&hub, &low, "low");
    run(&hub, &high, "high");
    run(&hub, &other, "other");

    let service = Service::new(hub, "cf".to_owned());
    assert_eq!(selected(&service).await.unwrap(), "low");
}

/// The catalogue is durable: an instance a previous boot published stays listed after
/// its plugin is no longer linked. A better-ranked stale instance must not win.
#[tokio::test]
async fn an_instance_without_a_running_plugin_is_never_selected() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    publish(&registry, "cf.builtin.stale.plugin.v1", "cf", 0);
    let oidc = publish(&registry, "cf.builtin.oidc.plugin.v1", "cf", 100);
    run(&hub, &oidc, "oidc");

    let service = Service::new(hub, "cf".to_owned());
    assert_eq!(selected(&service).await.unwrap(), "oidc");
}

#[tokio::test]
async fn no_running_plugin_is_not_found_and_is_retried_once_one_runs() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    let id = publish(&registry, "cf.builtin.late.plugin.v1", "cf", 0);

    let service = Service::new(Arc::clone(&hub), "cf".to_owned());
    assert!(matches!(
        selected(&service).await,
        Err(DomainError::PluginNotFound { .. })
    ));

    run(&hub, &id, "late");
    assert_eq!(selected(&service).await.unwrap(), "late");
}

/// Every page is read: a selection over the first page alone would miss the winner.
#[tokio::test]
async fn a_failed_page_fails_the_selection_and_is_not_cached() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    for n in 0..60 {
        let id = publish(
            &registry,
            &format!("cf.builtin.a{n:02}.plugin.v1"),
            "cf",
            100,
        );
        run(&hub, &id, "loser");
    }
    let winner = publish(&registry, "cf.builtin.zz.plugin.v1", "cf", 1);
    run(&hub, &winner, "winner");
    registry.inject(
        Fault::on(Call::List)
            .nth(2)
            .fail(CanonicalError::service_unavailable().create()),
    );

    let service = Service::new(hub, "cf".to_owned());
    assert!(matches!(
        selected(&service).await,
        Err(DomainError::TypesRegistryUnavailable(_))
    ));
    assert_eq!(selected(&service).await.unwrap(), "winner");
    let lists = registry.calls(Call::List);
    assert_eq!(selected(&service).await.unwrap(), "winner");
    assert_eq!(registry.calls(Call::List), lists, "a selection is cached");
}

#[tokio::test]
async fn without_the_platform_api_the_selection_fails_closed() {
    let hub = Arc::new(ClientHub::new());
    let id = PluginV1::<AuthNResolverPluginSpecV1>::build_registration(
        "cf.builtin.orphan.plugin.v1",
        "cf",
        0,
    )
    .unwrap()
    .0;
    run(&hub, id.as_ref(), "orphan");

    let service = Service::new(hub, "cf".to_owned());
    assert!(matches!(
        selected(&service).await,
        Err(DomainError::TypesRegistryUnavailable(_))
    ));
}

/// The service applies its discovery budget and maps expiry to its domain error.
#[tokio::test(start_paused = true)]
async fn a_stalled_registry_fails_the_selection_at_the_discovery_budget() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    registry.inject(Fault::on(Call::List).delay(Duration::from_secs(3600)));
    let service = Service::new(hub, "cf".to_owned());
    let started = tokio::time::Instant::now();

    let result = service.get_plugin().await;

    assert_eq!(started.elapsed(), DISCOVERY_BUDGET);
    assert!(matches!(
        result,
        Err(DomainError::TypesRegistryUnavailable(_))
    ));
}

/// Only an availability failure of the registry is an outage, retryable at the contract;
/// anything else it answers stays internal.
#[tokio::test]
async fn registry_failures_are_outages_only_when_retryable() {
    let refused = Catalogue::permission_denied()
        .with_reason("PLATFORM_CREDENTIAL_REFUSED")
        .create();
    for (error, outage) in [
        (CanonicalError::service_unavailable().create(), true),
        (refused, false),
        (CanonicalError::internal("corrupt page").create(), false),
    ] {
        let registry = Arc::new(MockTypesRegistry::new());
        let hub = hub_with(&registry);
        let id = publish(&registry, "cf.builtin.any.plugin.v1", "cf", 0);
        run(&hub, &id, "any");
        registry.inject(Fault::on(Call::List).fail(error.clone()));

        let result = selected(&Service::new(hub, "cf".to_owned())).await;
        let summary = format!("{error:?} -> {result:?}");
        let domain_outage = matches!(result, Err(DomainError::TypesRegistryUnavailable(_)));
        let domain_internal = matches!(result, Err(DomainError::Internal(_)));
        let contract = result.err().map(DomainError::into_canonical);
        if outage {
            assert!(domain_outage, "{summary}");
            assert!(
                matches!(contract, Some(CanonicalError::ServiceUnavailable { .. })),
                "{summary} -> {contract:?}"
            );
        } else {
            assert!(domain_internal, "{summary}");
            assert!(
                matches!(contract, Some(CanonicalError::Internal { .. })),
                "{summary} -> {contract:?}"
            );
        }
    }
}

/// A failed selection is logged by reason code and vendor, never with the
/// registry's or the parser's text.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_failed_selection_is_logged_by_reason_without_the_registry_text() {
    for (fault, reason) in [
        (
            Some(
                CanonicalError::service_unavailable()
                    .with_detail("registry-sentinel-91d0")
                    .create(),
            ),
            "reason=\"registry_unavailable\"",
        ),
        (None, "reason=\"plugin_not_found\""),
    ] {
        let registry = Arc::new(MockTypesRegistry::new());
        let hub = hub_with(&registry);
        publish(&registry, "cf.builtin.idle.plugin.v1", "cf", 0);
        if let Some(error) = fault {
            registry.inject(Fault::on(Call::List).fail(error));
        }
        let service = Service::new(hub, "cf".to_owned());

        let outcome = service
            .authenticate(
                PlatformSecurityContext::outbound_marker(),
                AuthenticationRequest::new("token"),
            )
            .await;

        assert!(matches!(
            outcome,
            Err(CanonicalError::ServiceUnavailable { .. })
        ));
        assert!(logs_contain(reason), "{reason}");
    }
    assert!(logs_contain("vendor=cf"));
    assert!(!logs_contain("registry-sentinel-91d0"));
}

/// The dedicated role's start-up check: a configuration mismatch fails at
/// once, by reason code and vendor.
#[tokio::test]
async fn the_start_up_check_fails_on_a_missing_plugin() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    // Bound and running, but of another vendor.
    let other = publish(&registry, "cf.builtin.other.plugin.v1", "acme", 0);
    run(&hub, &other, "other");
    let service = Service::new(hub, "cf".to_owned());

    let err = service
        .await_selection(&tokio_util::sync::CancellationToken::new())
        .await
        .expect_err("no plugin of the vendor");

    let text = err.to_string();
    assert!(
        text.contains("plugin_not_found") && text.contains("'cf'"),
        "{text}"
    );
}

/// A registry outage is retried until a plugin can be selected.
#[tokio::test(start_paused = true)]
async fn the_start_up_check_waits_out_a_registry_outage() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    let id = publish(&registry, "cf.builtin.late.plugin.v1", "cf", 0);
    run(&hub, &id, "late");
    registry.inject(
        Fault::on(Call::List)
            .first(2)
            .fail(CanonicalError::service_unavailable().create()),
    );
    let service = Service::new(hub, "cf".to_owned());

    service
        .await_selection(&tokio_util::sync::CancellationToken::new())
        .await
        .expect("selected after the outage");

    assert_eq!(selected(&service).await.unwrap(), "late");
}

/// Cancellation ends the wait with an error, also while a discovery is
/// stalled: start-up never goes on as if a plugin had been selected.
#[tokio::test(start_paused = true)]
async fn the_start_up_check_ends_on_cancellation() {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = hub_with(&registry);
    registry.inject(Fault::on(Call::List).delay(Duration::from_secs(3600)));
    let service = Service::new(hub, "cf".to_owned());
    let cancel = tokio_util::sync::CancellationToken::new();
    let started = tokio::time::Instant::now();

    let wait = service.await_selection(&cancel);
    let cancelled = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        cancel.cancel();
    };
    let (outcome, ()) = tokio::join!(wait, cancelled);

    let err = outcome.expect_err("cancellation is not a selection");
    assert!(
        err.to_string()
            .contains("stopped before a plugin was selected")
    );
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(5),
        "not the discovery budget"
    );
}
