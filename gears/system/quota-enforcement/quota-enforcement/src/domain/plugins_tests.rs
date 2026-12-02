use std::sync::Arc;

use quota_enforcement_sdk::testing::InMemoryStorage;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;

use super::PluginBinding;
use crate::domain::error::{DomainError, PluginKind};
use crate::test_support::{PluginFixture, hub_with, register_storage, storage_instance};

fn binding(hub: Arc<ClientHub>) -> PluginBinding {
    PluginBinding::new(hub, "acme".to_owned())
}

#[tokio::test]
async fn resolves_the_lowest_priority_instance_of_the_configured_vendor() {
    let storage_hi = storage_instance("cf.core._.qe_hi.v1", "acme", 50);
    let storage_lo = storage_instance("cf.core._.qe_lo.v1", "acme", 10);
    let other_vendor = storage_instance("cf.core._.qe_other.v1", "globex", 1);
    let hub = hub_with(&[&storage_hi, &storage_lo, &other_vendor]);
    let lo = Arc::new(InMemoryStorage::new());
    register_storage(&hub, &storage_hi, Arc::new(InMemoryStorage::new()));
    register_storage(&hub, &storage_lo, lo.clone());

    let binding = binding(hub);
    let storage = binding.resolve_storage().await.expect("storage resolved");
    storage
        .bootstrap(&quota_enforcement_sdk::BootstrapBundle::foundation())
        .await
        .expect("the resolved handle is the lowest-priority instance");
    assert_eq!(
        lo.bootstrap_calls(),
        1,
        "the priority-10 instance was chosen"
    );
}

#[tokio::test]
async fn a_better_ranked_instance_without_a_local_client_is_skipped() {
    // In a shared registry another host's instance can outrank this host's own.
    // It has no client here, so selection must rank only the bound instances.
    let foreign = storage_instance("cf.core._.qe_foreign.v1", "acme", 1);
    let local = storage_instance("cf.core._.qe_local.v1", "acme", 50);
    let hub = hub_with(&[&foreign, &local]);
    let storage = Arc::new(InMemoryStorage::new());
    register_storage(&hub, &local, storage.clone());

    let resolved = binding(hub)
        .resolve_storage()
        .await
        .expect("the locally bound instance is selected");
    resolved
        .bootstrap(&quota_enforcement_sdk::BootstrapBundle::foundation())
        .await
        .expect("the resolved handle is the local instance");
    assert_eq!(
        storage.bootstrap_calls(),
        1,
        "the local instance was chosen"
    );
}

#[tokio::test]
async fn a_malformed_instance_from_another_host_does_not_hide_a_missing_binding() {
    // Neither is bound here. The diagnostic must name this vendor's valid
    // instance, not fail on another host's malformed one.
    let foreign = PluginFixture::malformed_storage("cf.core._.qe_a_foreign.v1");
    let ours = storage_instance("cf.core._.qe_db_storage.v1", "acme", 100);
    let hub = hub_with(&[&foreign, &ours]);
    let err = binding(hub)
        .resolve_storage()
        .await
        .err()
        .expect("no instance is bound");
    assert_eq!(
        err,
        DomainError::PluginClientNotRegistered {
            kind: PluginKind::Storage,
            gts_id: ours.instance_id.clone(),
        }
    );
}

#[tokio::test]
async fn a_foreign_instance_whose_document_names_another_id_does_not_hide_a_missing_binding() {
    // Listed under one id, its document names another: invalid, and not this
    // host's to report. Neither instance is bound here.
    let ours = storage_instance("cf.core._.qe_db_storage.v1", "acme", 100);
    let other = storage_instance("cf.core._.qe_other.v1", "acme", 1);
    let foreign_id = storage_instance("cf.core._.qe_a_foreign.v1", "acme", 1).instance_id;
    let registry = crate::test_support::platform_registry();
    registry.seed(&foreign_id, other.document.clone());
    registry.seed(&ours.instance_id, ours.document.clone());
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);

    let err = binding(hub)
        .resolve_storage()
        .await
        .err()
        .expect("no instance is bound");
    assert_eq!(
        err,
        DomainError::PluginClientNotRegistered {
            kind: PluginKind::Storage,
            gts_id: ours.instance_id.clone(),
        }
    );
}

#[tokio::test]
async fn a_vendor_without_instances_is_plugin_not_found() {
    let other_vendor = storage_instance("cf.core._.qe_other.v1", "globex", 1);
    let hub = hub_with(&[&other_vendor]);
    let err = binding(hub)
        .resolve_storage()
        .await
        .err()
        .expect("no acme instance");
    assert_eq!(
        err,
        DomainError::PluginNotFound {
            kind: PluginKind::Storage,
            vendor: "acme".to_owned(),
        }
    );
}

#[tokio::test]
async fn an_instance_without_a_scoped_client_is_reported_as_unregistered() {
    let storage = storage_instance("cf.core._.qe_db_storage.v1", "acme", 100);
    let hub = hub_with(&[&storage]);
    let err = binding(hub)
        .resolve_storage()
        .await
        .err()
        .expect("client missing");
    assert_eq!(
        err,
        DomainError::PluginClientNotRegistered {
            kind: PluginKind::Storage,
            gts_id: storage.instance_id.clone(),
        }
    );
}

#[tokio::test]
async fn a_malformed_instance_is_reported_with_its_id() {
    // Bound here, so it is a candidate and its content is checked.
    let broken = PluginFixture::malformed_storage("cf.core._.qe_broken.v1");
    let hub = hub_with(&[&broken]);
    register_storage(&hub, &broken, Arc::new(InMemoryStorage::new()));
    let err = binding(hub)
        .resolve_storage()
        .await
        .err()
        .expect("malformed");
    assert!(
        matches!(
            &err,
            DomainError::InvalidPluginInstance { kind: PluginKind::Storage, gts_id, .. }
                if gts_id == &broken.instance_id
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn registry_failures_and_a_missing_registry_are_unavailability() {
    let no_registry = Arc::new(ClientHub::new());
    let err = binding(no_registry)
        .resolve_storage()
        .await
        .err()
        .expect("no registry");
    assert!(
        matches!(err, DomainError::TypesRegistryUnavailable(_)),
        "{err:?}"
    );

    let hub = crate::test_support::hub_with_failing_registry(
        CanonicalError::service_unavailable()
            .with_detail("registry down")
            .create(),
    );
    let err = binding(hub)
        .resolve_storage()
        .await
        .err()
        .expect("registry error");
    assert!(
        matches!(err, DomainError::TypesRegistryUnavailable(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_registry_call_that_never_answers_is_an_unavailable_registry() {
    let hanging = std::future::pending::<Result<(), CanonicalError>>();
    let err = super::bounded(std::time::Duration::from_millis(20), hanging)
        .await
        .expect_err("the deadline elapses");
    assert!(
        matches!(&err, DomainError::TypesRegistryUnavailable(detail) if detail.contains("no answer")),
        "{err:?}"
    );
}

#[tokio::test]
async fn the_selection_deadline_defaults_to_ten_seconds_and_can_be_tightened() {
    let hub = hub_with(&[]);
    assert_eq!(
        binding(hub.clone()).deadline,
        super::DEFAULT_SELECTION_DEADLINE
    );
    assert_eq!(
        super::DEFAULT_SELECTION_DEADLINE,
        std::time::Duration::from_secs(10)
    );
    let tightened = binding(hub).with_deadline(std::time::Duration::from_millis(5));
    assert_eq!(tightened.deadline, std::time::Duration::from_millis(5));
}
