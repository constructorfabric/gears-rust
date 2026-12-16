//! Tests for [`super::RegistryMembershipGuardDispatcher`]: guard discovery
//! through the types registry and scoped `ClientHub`, ordering, and the
//! fail-closed mapping of every failure class.

#![allow(clippy::expect_used, reason = "test helpers")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use resource_group_sdk::{
    MembershipChange, MembershipGuardError, MembershipGuardSpecV1, MembershipGuardV1,
};
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::RegistryMembershipGuardDispatcher;
use crate::domain::error::DomainError;
use crate::domain::membership_guard::MembershipGuardDispatcher;

type CallLog = Arc<Mutex<Vec<&'static str>>>;

#[derive(Clone)]
enum Behaviour {
    Admit,
    Refuse(&'static str),
    Unavailable,
    Panic,
    /// Never answers; sets the flag when its future is dropped.
    Hang(Arc<AtomicBool>),
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct TestGuard {
    name: &'static str,
    behaviour: Behaviour,
    log: CallLog,
}

#[async_trait]
impl MembershipGuardV1 for TestGuard {
    async fn check(
        &self,
        _ctx: &SecurityContext,
        _change: &MembershipChange,
    ) -> Result<(), MembershipGuardError> {
        self.log.lock().expect("log lock").push(self.name);
        match &self.behaviour {
            Behaviour::Admit => Ok(()),
            Behaviour::Refuse(reason) => Err(MembershipGuardError::Refused {
                reason: (*reason).to_owned(),
                detail: "secret detail".to_owned(),
            }),
            Behaviour::Unavailable => Err(MembershipGuardError::Unavailable {
                detail: "pdp down".to_owned(),
            }),
            Behaviour::Panic => panic!("test guard panics on purpose"),
            Behaviour::Hang(dropped) => {
                let _guard = SetOnDrop(Arc::clone(dropped));
                std::future::pending().await
            }
        }
    }
}

fn instance(segment: &str) -> (String, serde_json::Value) {
    let (id, payload) = PluginV1::<MembershipGuardSpecV1>::build_registration(segment, "test", 0)
        .expect("build_registration succeeds for the marker spec");
    (id.as_ref().to_owned(), payload)
}

/// `gts_id` as the typed instance id the dispatcher expects.
fn typed(gts_id: &str) -> types_registry_sdk::GtsInstanceId {
    types_registry_sdk::GtsInstanceId::try_new(gts_id).expect("a valid instance id")
}

fn registry_with(instances: Vec<(String, serde_json::Value)>) -> Arc<MockTypesRegistry> {
    let registry = Arc::new(MockTypesRegistry::new());
    for (gts_id, content) in instances {
        registry.seed(&gts_id, content);
    }
    registry
}

/// Guards are given in an order that differs from their instance-id order.
fn dispatcher_with(
    guards: Vec<(&'static str, Behaviour)>,
) -> (RegistryMembershipGuardDispatcher, CallLog) {
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let hub = Arc::new(ClientHub::new());
    let mut instances = Vec::new();
    for (name, behaviour) in guards {
        let (gts_id, content) = instance(&format!("test.pkg._.{name}.v1"));
        let guard: Arc<dyn MembershipGuardV1> = Arc::new(TestGuard {
            name,
            behaviour,
            log: Arc::clone(&log),
        });
        hub.register_scoped::<dyn MembershipGuardV1>(ClientScope::gts_id(&gts_id), guard);
        instances.push((gts_id, content));
    }
    (
        RegistryMembershipGuardDispatcher::new(hub, registry_with(instances)),
        log,
    )
}

fn add_change() -> MembershipChange {
    MembershipChange::Add {
        tenant_id: Uuid::now_v7(),
        group_id: Uuid::now_v7(),
        group_type: "gts.cf.core.rg.group.v1~x.test.grp.v1~".to_owned(),
        resource_type: "gts.cf.core.am.user.v1~".to_owned(),
        resource_id: Uuid::now_v7().to_string(),
    }
}

fn names(log: &CallLog) -> Vec<&'static str> {
    log.lock().expect("log lock").clone()
}

#[tokio::test]
async fn no_registered_guard_admits() {
    let (dispatcher, _) = dispatcher_with(Vec::new());

    dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect("nobody to ask");
}

#[tokio::test]
async fn every_guard_is_consulted_in_instance_id_order() {
    let (dispatcher, log) = dispatcher_with(vec![
        ("zeta", Behaviour::Admit),
        ("alpha", Behaviour::Admit),
    ]);

    dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect("both admit");

    assert_eq!(names(&log), vec!["alpha", "zeta"]);
}

#[tokio::test]
async fn a_refusal_carries_the_reason_and_stops_the_check() {
    let (dispatcher, log) = dispatcher_with(vec![
        ("alpha", Behaviour::Admit),
        ("beta", Behaviour::Refuse("PERMISSION_ESCALATION")),
        ("gamma", Behaviour::Refuse("OTHER")),
    ]);

    let err = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect_err("a guard refuses");

    match err {
        DomainError::MembershipRefused { reason, detail } => {
            assert_eq!(reason, "PERMISSION_ESCALATION", "first refusal wins");
            assert_eq!(detail, "secret detail");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(names(&log), vec!["alpha", "beta"], "gamma is never asked");
}

#[tokio::test]
async fn an_unavailable_guard_fails_closed_as_unavailable() {
    let (dispatcher, _) = dispatcher_with(vec![("alpha", Behaviour::Unavailable)]);

    let err = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect_err("fails closed");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_panicking_guard_is_contained_as_internal() {
    let (dispatcher, _) = dispatcher_with(vec![("alpha", Behaviour::Panic)]);

    let err = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect_err("the panic surfaces as a failure");

    assert!(matches!(err, DomainError::InternalError), "{err:?}");
}

#[tokio::test]
async fn an_advertised_guard_without_a_client_fails_unavailable() {
    let registry = registry_with(vec![instance("test.pkg._.missing.v1")]);
    let dispatcher = RegistryMembershipGuardDispatcher::new(Arc::new(ClientHub::new()), registry);

    let err = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect_err("a missing client fails the check");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_unavailable_registry_fails_unavailable() {
    let registry = registry_with(vec![instance("test.pkg._.alpha.v1")]);
    registry.inject(Fault::on(Call::List).fail(CanonicalError::service_unavailable().create()));
    let dispatcher = RegistryMembershipGuardDispatcher::new(Arc::new(ClientHub::new()), registry);

    let err = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect_err("discovery failure surfaces");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_malformed_guard_instance_fails_internal() {
    let (gts_id, _) = instance("test.pkg._.broken.v1");
    let registry = registry_with(vec![(gts_id.clone(), serde_json::json!({ "id": gts_id }))]);
    let dispatcher = RegistryMembershipGuardDispatcher::new(Arc::new(ClientHub::new()), registry);

    let err = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect_err("a malformed instance fails the check");

    assert!(matches!(err, DomainError::InternalError), "{err:?}");
}

#[tokio::test(start_paused = true)]
async fn a_guard_that_outlives_its_budget_is_cancelled_and_unavailable() {
    let dropped = Arc::new(AtomicBool::new(false));
    let (dispatcher, _) = dispatcher_with(vec![("alpha", Behaviour::Hang(Arc::clone(&dropped)))]);

    let err = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect_err("the hung guard fails the check");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "the hung guard's future must be dropped, i.e. cancelled"
    );
}

/// A guard that has been consulted keeps its say: when its registry entry
/// disappears while its gear still serves the guard (another internal
/// publisher deleted the entry), the next addition must not be admitted
/// silently.
#[tokio::test]
async fn a_guard_whose_registry_entry_is_deleted_does_not_admit_silently() {
    use toolkit_security::PlatformSecurityContext;
    use types_registry_sdk::{
        DeleteEntitiesRequest, DeleteItem, EntityKey, IdempotencyKey, PlatformTypesRegistryApi,
        PublisherContext,
    };

    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let hub = Arc::new(ClientHub::new());
    let (gts_id, content) = instance("test.pkg._.rbac.v1");
    hub.register_scoped::<dyn MembershipGuardV1>(
        ClientScope::gts_id(&gts_id),
        Arc::new(TestGuard {
            name: "rbac",
            behaviour: Behaviour::Refuse("PERMISSION_ESCALATION"),
            log: Arc::clone(&log),
        }) as Arc<dyn MembershipGuardV1>,
    );
    let registry = registry_with(vec![(gts_id.clone(), content)]);
    let dispatcher = RegistryMembershipGuardDispatcher::new(Arc::clone(&hub), registry.clone());

    // The guard is registered and refuses the change.
    let first = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await;
    assert!(
        matches!(first, Err(DomainError::MembershipRefused { .. })),
        "the registered guard refuses: {first:?}"
    );

    // A second internal caller deletes the guard's registry entry; the guard
    // gear is unchanged and its scoped client is still registered.
    let platform = PlatformSecurityContext::outbound_marker();
    let op = registry
        .delete_entities(
            &platform,
            IdempotencyKey::new("delete-guard").expect("key"),
            DeleteEntitiesRequest {
                items: vec![DeleteItem {
                    key: EntityKey::GtsId(
                        types_registry_sdk::GtsId::try_new(&gts_id).expect("valid id"),
                    ),
                    expected_resource_version: 1,
                }],
                dry_run: false,
                publisher: PublisherContext {
                    name: "another-gear".to_owned(),
                    version: "1.0.0".parse().expect("version"),
                },
            },
        )
        .await
        .expect("deletion accepted");
    // Settle the asynchronous delete before checking again.
    registry
        .get_operation(&platform, op.operation_id)
        .await
        .expect("the delete operation is readable");
    assert!(
        hub.try_get_scoped::<dyn MembershipGuardV1>(&ClientScope::gts_id(&gts_id))
            .is_some(),
        "the guard is still served in-process"
    );

    // The same change must not now pass unchecked.
    let second = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await;
    assert!(
        second.is_err(),
        "membership guard bypassed: its registry entry was deleted and the change was admitted \
         without consulting it (guard calls: {:?})",
        names(&log)
    );
}

/// A guard whose instance is deleted after this process published it but
/// before the first addition resolved it must not be skipped silently either;
/// its gear still serves it in-process. RG's `init` seeds the guards its
/// process published, so the dispatcher expects this one from the start.
#[tokio::test]
async fn a_guard_deleted_before_the_first_addition_does_not_admit_silently() {
    use toolkit_security::PlatformSecurityContext;
    use types_registry_sdk::{
        DeleteEntitiesRequest, DeleteItem, EntityKey, IdempotencyKey, PlatformTypesRegistryApi,
        PublisherContext,
    };

    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let hub = Arc::new(ClientHub::new());
    let (gts_id, content) = instance("test.pkg._.rbac.v1");
    hub.register_scoped::<dyn MembershipGuardV1>(
        ClientScope::gts_id(&gts_id),
        Arc::new(TestGuard {
            name: "rbac",
            behaviour: Behaviour::Refuse("PERMISSION_ESCALATION"),
            log: Arc::clone(&log),
        }) as Arc<dyn MembershipGuardV1>,
    );
    let registry = registry_with(vec![(gts_id.clone(), content)]);
    let dispatcher = RegistryMembershipGuardDispatcher::new(Arc::clone(&hub), registry.clone())
        .expecting([typed(&gts_id)]);

    let platform = PlatformSecurityContext::outbound_marker();
    let op = registry
        .delete_entities(
            &platform,
            IdempotencyKey::new("delete-guard").expect("key"),
            DeleteEntitiesRequest {
                items: vec![DeleteItem {
                    key: EntityKey::GtsId(
                        types_registry_sdk::GtsId::try_new(&gts_id).expect("valid id"),
                    ),
                    expected_resource_version: 1,
                }],
                dry_run: false,
                publisher: PublisherContext {
                    name: "another-gear".to_owned(),
                    version: "1.0.0".parse().expect("version"),
                },
            },
        )
        .await
        .expect("deletion accepted");
    registry
        .get_operation(&platform, op.operation_id)
        .await
        .expect("the delete operation is readable");
    assert!(
        hub.try_get_scoped::<dyn MembershipGuardV1>(&ClientScope::gts_id(&gts_id))
            .is_some(),
        "the guard is still served in-process"
    );

    let first = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await;
    assert!(
        first.is_err(),
        "membership guard bypassed: its entry was deleted before the first addition and the change \
         was admitted without consulting it (guard calls: {:?})",
        names(&log)
    );
}

/// An expected guard that is listed is consulted like any other: seeding
/// changes nothing while the registry agrees.
#[tokio::test]
async fn an_expected_guard_that_is_listed_is_consulted() {
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let hub = Arc::new(ClientHub::new());
    let (gts_id, content) = instance("test.pkg._.rbac.v1");
    hub.register_scoped::<dyn MembershipGuardV1>(
        ClientScope::gts_id(&gts_id),
        Arc::new(TestGuard {
            name: "rbac",
            behaviour: Behaviour::Admit,
            log: Arc::clone(&log),
        }) as Arc<dyn MembershipGuardV1>,
    );
    let registry = registry_with(vec![(gts_id.clone(), content)]);
    let dispatcher =
        RegistryMembershipGuardDispatcher::new(hub, registry).expecting([typed(&gts_id)]);
    dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await
        .expect("the listed guard admits");
    assert_eq!(names(&log), vec!["rbac"]);
}

/// Delete `gts_id` from `registry` as another platform caller would, and wait
/// for the operation to settle.
async fn delete_instance(registry: &Arc<MockTypesRegistry>, gts_id: &str, key: &str) {
    use toolkit_security::PlatformSecurityContext;
    use types_registry_sdk::{
        DeleteEntitiesRequest, DeleteItem, EntityKey, IdempotencyKey, PlatformTypesRegistryApi,
        PublisherContext,
    };

    let platform = PlatformSecurityContext::outbound_marker();
    let op = registry
        .delete_entities(
            &platform,
            IdempotencyKey::new(key).expect("key"),
            DeleteEntitiesRequest {
                items: vec![DeleteItem {
                    key: EntityKey::GtsId(
                        types_registry_sdk::GtsId::try_new(gts_id).expect("valid id"),
                    ),
                    expected_resource_version: 1,
                }],
                dry_run: false,
                publisher: PublisherContext {
                    name: "another-gear".to_owned(),
                    version: "1.0.0".parse().expect("version"),
                },
            },
        )
        .await
        .expect("deletion accepted");
    registry
        .get_operation(&platform, op.operation_id)
        .await
        .expect("the delete operation is readable");
}

/// A guard resolved while another expected guard was missing is remembered
/// all the same: when the missing guard returns and the newly resolved one
/// disappears, the addition is still refused instead of being admitted after
/// consulting only the returned guard.
#[tokio::test]
async fn a_guard_seen_while_another_is_missing_stays_expected() {
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let hub = Arc::new(ClientHub::new());
    let (expected_id, expected_content) = instance("test.pkg._.alpha.v1");
    let (seen_id, seen_content) = instance("test.pkg._.beta.v1");
    for (gts_id, name) in [(&expected_id, "alpha"), (&seen_id, "beta")] {
        hub.register_scoped::<dyn MembershipGuardV1>(
            ClientScope::gts_id(gts_id),
            Arc::new(TestGuard {
                name,
                behaviour: Behaviour::Admit,
                log: Arc::clone(&log),
            }) as Arc<dyn MembershipGuardV1>,
        );
    }
    // Only `beta` is listed; `alpha` is expected (published by this process)
    // but missing from the registry.
    let registry = registry_with(vec![(seen_id.clone(), seen_content)]);
    let dispatcher = RegistryMembershipGuardDispatcher::new(Arc::clone(&hub), registry.clone())
        .expecting([typed(&expected_id)]);

    let first = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await;
    assert!(
        matches!(first, Err(DomainError::ServiceUnavailable { .. })),
        "the missing expected guard fails the check: {first:?}"
    );

    // `alpha` returns and `beta` disappears.
    registry.seed(&expected_id, expected_content);
    delete_instance(&registry, &seen_id, "delete-beta").await;

    let second = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await;
    assert!(
        matches!(second, Err(DomainError::ServiceUnavailable { .. })),
        "membership guard bypassed: the guard seen during the earlier failure was forgotten and \
         the change was admitted after consulting only {:?}",
        names(&log)
    );
}

/// A guard resolved during a check that failed on a later guard without a
/// client is remembered all the same: once its registry entry is deleted and
/// the later guard gains its client, the addition is still refused instead
/// of being admitted after consulting only the later guard.
#[tokio::test]
async fn a_guard_resolved_before_a_later_discovery_failure_stays_expected() {
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let hub = Arc::new(ClientHub::new());
    let (resolved_id, resolved_content) = instance("test.pkg._.beta.v1");
    let (unbound_id, unbound_content) = instance("test.pkg._.gamma.v1");
    // `beta` has a client and refuses; `gamma`, later in instance-id order, is
    // listed but has no client yet, so discovery fails after resolving `beta`.
    hub.register_scoped::<dyn MembershipGuardV1>(
        ClientScope::gts_id(&resolved_id),
        Arc::new(TestGuard {
            name: "beta",
            behaviour: Behaviour::Refuse("PERMISSION_ESCALATION"),
            log: Arc::clone(&log),
        }) as Arc<dyn MembershipGuardV1>,
    );
    let registry = registry_with(vec![
        (resolved_id.clone(), resolved_content),
        (unbound_id.clone(), unbound_content),
    ]);
    let dispatcher = RegistryMembershipGuardDispatcher::new(Arc::clone(&hub), registry.clone());

    let first = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await;
    assert!(
        matches!(first, Err(DomainError::ServiceUnavailable { .. })),
        "the guard without a client fails the check: {first:?}"
    );

    // `beta`'s entry is deleted while its gear still serves it; `gamma` gains
    // its client.
    delete_instance(&registry, &resolved_id, "delete-beta").await;
    hub.register_scoped::<dyn MembershipGuardV1>(
        ClientScope::gts_id(&unbound_id),
        Arc::new(TestGuard {
            name: "gamma",
            behaviour: Behaviour::Admit,
            log: Arc::clone(&log),
        }) as Arc<dyn MembershipGuardV1>,
    );

    let second = dispatcher
        .check(&SecurityContext::anonymous(), &add_change())
        .await;
    assert!(
        matches!(second, Err(DomainError::ServiceUnavailable { .. })),
        "membership guard bypassed: the guard resolved before the discovery failure was \
         forgotten and the change was admitted after consulting only {:?}",
        names(&log)
    );
}
