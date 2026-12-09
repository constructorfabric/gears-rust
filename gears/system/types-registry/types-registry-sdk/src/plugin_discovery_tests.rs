//! Tests for [`super::list_plugin_instances`] and [`super::plugin_client`]:
//! ordering, GTS matching of compatible minor versions, the retryable/terminal
//! split of every failure class, and a listing that does not depend on
//! resolving.

#![allow(clippy::expect_used, reason = "test helpers")]

use std::sync::Arc;
use std::time::Duration;

use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;
use toolkit_gts::gts_type_schema;

use super::{PluginDiscoveryError, list_plugin_instances, plugin_client};
use crate::testing_platform::{Call, Fault, MockTypesRegistry};

const BUDGET: Duration = Duration::from_secs(10);

#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.discovery_test.plugin.v1~"),
    description = "Discovery test plugin specification",
    properties = "",
)]
struct TestSpecV1;

trait TestClient: Send + Sync {
    fn name(&self) -> &'static str;
}

struct Client(&'static str);

impl TestClient for Client {
    fn name(&self) -> &'static str {
        self.0
    }
}

fn instance(segment: &str) -> (String, serde_json::Value) {
    let (id, payload) = PluginV1::<TestSpecV1>::build_registration(segment, "test", 0)
        .expect("build_registration succeeds for the marker spec");
    (id.as_ref().to_owned(), payload)
}

fn registry_with(instances: Vec<(String, serde_json::Value)>) -> MockTypesRegistry {
    let registry = MockTypesRegistry::new();
    for (gts_id, content) in instances {
        registry.seed(&gts_id, content);
    }
    registry
}

/// List, then resolve every instance, failing on the first that does not
/// resolve — the way the hosts use the two steps.
async fn discover(
    registry: &MockTypesRegistry,
    hub: &ClientHub,
) -> Result<Vec<(crate::GtsInstanceId, Arc<dyn TestClient>)>, PluginDiscoveryError> {
    list_plugin_instances::<TestSpecV1>(registry, BUDGET)
        .await?
        .iter()
        .map(|instance| {
            plugin_client::<TestSpecV1, dyn TestClient>(hub, instance)
                .map(|client| (instance.id.clone(), client))
        })
        .collect()
}

fn register(hub: &ClientHub, gts_id: &str, name: &'static str) {
    let client: Arc<dyn TestClient> = Arc::new(Client(name));
    hub.register_scoped::<dyn TestClient>(ClientScope::gts_id(gts_id), client);
}

#[tokio::test]
async fn nothing_registered_is_an_empty_list() {
    let found = discover(&MockTypesRegistry::new(), &ClientHub::new())
        .await
        .expect("nothing to resolve");

    assert!(found.is_empty());
}

#[tokio::test]
async fn clients_come_back_in_instance_id_order() {
    let hub = ClientHub::new();
    let mut instances = Vec::new();
    for name in ["zeta", "alpha", "mid"] {
        let (gts_id, content) = instance(&format!("test.pkg._.{name}.v1"));
        register(&hub, &gts_id, name);
        instances.push((gts_id, content));
    }

    let found = discover(&registry_with(instances), &hub)
        .await
        .expect("all resolve");

    let names: Vec<_> = found.iter().map(|(_, client)| client.name()).collect();
    assert_eq!(names, vec!["alpha", "mid", "zeta"]);
    assert!(
        found
            .windows(2)
            .all(|pair| pair[0].0.as_ref() < pair[1].0.as_ref())
    );
}

#[tokio::test]
async fn a_compatible_minor_version_instance_is_kept() {
    let minor_id =
        "gts.cf.toolkit.plugins.plugin.v1~cf.core.discovery_test.plugin.v1.0~test.pkg._.minor.v1";
    let (_, mut document) = instance("test.pkg._.minor.v1");
    document["id"] = serde_json::Value::String(minor_id.to_owned());
    let hub = ClientHub::new();
    register(&hub, minor_id, "minor");

    let found = discover(&registry_with(vec![(minor_id.to_owned(), document)]), &hub)
        .await
        .expect("the minor-version instance resolves");

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0, minor_id);
}

#[tokio::test]
async fn an_instance_without_a_client_is_unavailable() {
    let registry = registry_with(vec![instance("test.pkg._.missing.v1")]);

    let err = discover(&registry, &ClientHub::new())
        .await
        .err()
        .expect("a missing client fails discovery");

    assert!(
        matches!(err, PluginDiscoveryError::Unavailable(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_registry_error_is_unavailable() {
    let registry = registry_with(vec![instance("test.pkg._.alpha.v1")]);
    registry.inject(Fault::on(Call::List).fail(CanonicalError::service_unavailable().create()));

    let err = discover(&registry, &ClientHub::new())
        .await
        .err()
        .expect("discovery failure surfaces");

    assert!(
        matches!(err, PluginDiscoveryError::Unavailable(_)),
        "{err:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_registry_that_gives_no_answer_is_unavailable() {
    let registry = registry_with(vec![instance("test.pkg._.alpha.v1")]);
    registry.inject(Fault::on(Call::List).delay(BUDGET * 2));

    let err = discover(&registry, &ClientHub::new())
        .await
        .err()
        .expect("the slow registry fails discovery");

    assert!(
        matches!(err, PluginDiscoveryError::Unavailable(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_unparsable_instance_is_malformed() {
    let (gts_id, _) = instance("test.pkg._.broken.v1");
    let registry = registry_with(vec![(gts_id.clone(), serde_json::json!({ "id": gts_id }))]);

    let err = discover(&registry, &ClientHub::new())
        .await
        .err()
        .expect("a malformed instance fails discovery");

    assert!(matches!(err, PluginDiscoveryError::Malformed(_)), "{err:?}");
}

#[tokio::test]
async fn a_mismatched_content_id_is_malformed() {
    let (listed_id, _) = instance("test.pkg._.listed.v1");
    let (_, other) = instance("test.pkg._.other.v1");
    let registry = registry_with(vec![(listed_id, other)]);

    let err = discover(&registry, &ClientHub::new())
        .await
        .err()
        .expect("a mismatched instance fails discovery");

    assert!(matches!(err, PluginDiscoveryError::Malformed(_)), "{err:?}");
}

/// The listing reports every instance whether or not it resolves: one with no
/// client and one whose document names another id are listed all the same,
/// and only resolving them fails.
#[tokio::test]
async fn the_listing_does_not_depend_on_resolving() {
    let (good, good_doc) = instance("test.pkg._.alpha.v1");
    let (unbound, unbound_doc) = instance("test.pkg._.beta.v1");
    let (bad, mut bad_doc) = instance("test.pkg._.gamma.v1");
    bad_doc["id"] = serde_json::Value::String(good.clone());
    let registry = registry_with(vec![
        (bad.clone(), bad_doc),
        (unbound.clone(), unbound_doc),
        (good.clone(), good_doc),
    ]);
    let hub = ClientHub::new();
    register(&hub, &good, "alpha");
    register(&hub, &bad, "gamma");

    let listed = list_plugin_instances::<TestSpecV1>(&registry, BUDGET)
        .await
        .expect("the listing succeeds");
    let ids: Vec<&str> = listed.iter().map(|instance| instance.id.as_ref()).collect();
    assert_eq!(ids, vec![good.as_str(), unbound.as_str(), bad.as_str()]);

    let resolve = |instance| plugin_client::<TestSpecV1, dyn TestClient>(&hub, instance);
    assert!(resolve(&listed[0]).is_ok());
    assert!(matches!(
        resolve(&listed[1]),
        Err(PluginDiscoveryError::Unavailable(_))
    ));
    assert!(matches!(
        resolve(&listed[2]),
        Err(PluginDiscoveryError::Malformed(_))
    ));
}
