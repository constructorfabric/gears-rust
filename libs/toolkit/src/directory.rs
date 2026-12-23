//! Directory API contract re-exports, conversions to and from the runtime
//! read model, and `OpenAPI` hashing.

/// Compute the lowercase-hex SHA-256 of an `OpenAPI` document.
///
/// This is the stable content hash the worker advertises and the edge verifies
/// (ADR-0011, "`OpenAPI` document"). Unlike the former `DefaultHasher` token, it
/// is stable across binaries, so a worker and the edge compute the same value
/// for the same document.
#[must_use]
pub fn openapi_spec_hash(spec: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = toolkit_security::crypto::hash::Sha256::digest(spec);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    hex
}

pub use cf_system_sdks::directory::{
    DirectoryAmbiguousTarget, DirectoryClient, DirectoryExclusionsUnsupported,
    DirectoryInvalidArgument, DirectoryLeaseConflict, DirectoryNotFound, DirectoryPermissionDenied,
    DirectoryScopeRequired, DirectoryServiceNameConflict, DirectoryUnavailable,
    DirectoryUnsupported, EndpointExclusions, GrpcServiceInfo, InstanceState, LabelSelector,
    RegisterAck, RegisterInstanceInfo, RegistrationLease, ReportedState, SCOPED_CONTRACT_LABEL,
    SCOPED_SCOPE_LABEL, ScopedContract, ScopedTarget, ScopedTransport, ServiceEndpoint,
    ServiceInstanceInfo, encode_scope,
};
// Used by the directory implementations; not part of the supported surface.
#[doc(hidden)]
pub use cf_system_sdks::directory::{validate_cross_gear_selector, validate_grpc_services};

use crate::runtime::{
    Endpoint, GearInstance, GrpcServiceNameConflict, InstanceState as RuntimeInstanceState,
    ReportedState as RuntimeReportedState,
};
use uuid::Uuid;

impl From<ReportedState> for RuntimeReportedState {
    fn from(state: ReportedState) -> Self {
        match state {
            ReportedState::Starting => Self::Starting,
            ReportedState::Serving => Self::Serving,
            ReportedState::Draining => Self::Draining,
        }
    }
}

impl From<RuntimeInstanceState> for InstanceState {
    fn from(state: RuntimeInstanceState) -> Self {
        match state {
            RuntimeInstanceState::Registered => Self::Registered,
            RuntimeInstanceState::Ready => Self::Ready,
            RuntimeInstanceState::Healthy => Self::Healthy,
            RuntimeInstanceState::Quarantined => Self::Quarantined,
            RuntimeInstanceState::Draining => Self::Draining,
        }
    }
}

impl From<GrpcServiceNameConflict> for DirectoryServiceNameConflict {
    fn from(conflict: GrpcServiceNameConflict) -> Self {
        Self {
            service_name: conflict.service_name,
            owner: conflict.owner,
            recoverable: conflict.recoverable,
        }
    }
}

/// Build the [`GearInstance`] a `RegisterInstance` request describes, with
/// `instance_id` already parsed from `info.instance_id`.
pub fn instance_from_registration(info: RegisterInstanceInfo, instance_id: Uuid) -> GearInstance {
    let mut instance = GearInstance::new(info.gear, instance_id);
    if let Some(version) = info.version {
        instance = instance.with_version(version);
    }
    for (service_name, endpoint) in info.grpc_services {
        instance = instance.with_grpc_service(service_name, Endpoint::from_uri(endpoint.uri));
    }
    if let Some(endpoint) = info.rest_endpoint {
        instance = instance.with_rest_endpoint(Endpoint::from_uri(endpoint.uri));
    }
    if let Some(hash) = info.openapi_spec_hash {
        instance = instance.with_openapi_spec_hash(hash);
    }
    if !info.labels.is_empty() {
        instance = instance.with_labels(info.labels);
    }
    if let Some(reported) = info.reported_state {
        instance = instance.with_reported_state(reported.into());
    }
    instance
}

/// Project a stored [`GearInstance`] onto the SDK's [`ServiceInstanceInfo`],
/// with its current observable state.
#[must_use]
pub fn project_instance(
    manager: &crate::runtime::GearManager,
    instance: &GearInstance,
) -> Option<ServiceInstanceInfo> {
    let cutoff = Some(manager.confirmed_route_cutoff(instance)?);
    let endpoint = instance
        .grpc_services
        .values()
        .next()
        .or(instance.rest_endpoint.as_ref())
        .map(|endpoint| ServiceEndpoint::new(endpoint.uri.clone()).with_route_cutoff(cutoff));

    Some(
        ServiceInstanceInfo::new(&instance.gear, instance.instance_id.to_string())
            .with_endpoint(endpoint)
            .with_version(instance.version.clone())
            .with_rest_endpoint(instance.rest_endpoint.as_ref().map(|endpoint| {
                ServiceEndpoint::new(endpoint.uri.clone()).with_route_cutoff(cutoff)
            }))
            .with_openapi_spec_hash(instance.openapi_spec_hash.clone())
            .with_grpc_services(
                instance
                    .grpc_services
                    .iter()
                    .map(|(name, endpoint)| {
                        (
                            name.clone(),
                            ServiceEndpoint::new(endpoint.uri.clone()).with_route_cutoff(cutoff),
                        )
                    })
                    .collect(),
            )
            .with_labels(instance.labels.clone())
            .with_state(instance.state().into()),
    )
}

/// Answer [`DirectoryClient::resolve_instances`] from the runtime read model.
///
/// A record whose scoped claim the current policy does not allow is omitted. A
/// shared store can hold one written by a replica without this policy.
///
/// # Errors
/// Returns [`DirectoryInvalidArgument`] for an empty or malformed selector and
/// [`DirectoryUnavailable`] when the directory cannot evaluate its leases.
pub fn resolve_instances(
    manager: &crate::runtime::GearManager,
    selector: &LabelSelector,
) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
    validate_cross_gear_selector(selector)?;
    let policy = manager.scoped_contracts();
    let mut found = Vec::new();
    for instance in manager.snapshot_matching(selector)? {
        if let Err(error) = policy.check_claim(&instance.gear, &instance.labels) {
            // Labels come from the publisher, so the log leaves them out.
            tracing::debug!(
                gear = %instance.gear,
                instance_id = %instance.instance_id,
                %error,
                "omitting instance whose scoped claim is not allowed from cross-gear lookup"
            );
            continue;
        }
        match project_instance(manager, &instance) {
            Some(info) => found.push(info),
            // Either the lease just ran out, or the clock lost its trust after
            // the snapshot. Only the first means that the instance is gone.
            None => manager.require_usable_directory_clock()?,
        }
    }
    Ok(found)
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use anyhow::Result;
    use async_trait::async_trait;
    use std::sync::Arc;
    use uuid::Uuid;

    use super::{
        DirectoryClient, DirectoryInvalidArgument, DirectoryNotFound, DirectoryScopeRequired,
        EndpointExclusions, LabelSelector, RegisterAck, RegisterInstanceInfo, RegistrationLease,
        ReportedState, ServiceEndpoint, ServiceInstanceInfo, instance_from_registration,
        project_instance, validate_grpc_services,
    };
    use crate::runtime::GearManager;

    /// Test-only in-process `DirectoryClient` backed by a `GearManager`.
    ///
    /// Runtime code should use the adapter owned by the service-discovery gear.
    pub struct ManagerDirectoryClient(Arc<GearManager>);

    impl ManagerDirectoryClient {
        /// Create a test client backed by `manager`.
        #[must_use]
        pub fn new(manager: Arc<GearManager>) -> Self {
            Self(manager)
        }
    }

    fn registration_id(instance_id: &str) -> Result<Uuid> {
        Uuid::parse_str(instance_id).map_err(|error| {
            anyhow::Error::from(DirectoryInvalidArgument::new(format!(
                "invalid instance_id '{instance_id}': {error}"
            )))
        })
    }

    #[async_trait]
    impl DirectoryClient for ManagerDirectoryClient {
        async fn resolve_grpc_service(&self, service_name: &str) -> Result<ServiceEndpoint> {
            if self.0.scoped_contracts().is_scoped_service(service_name) {
                return Err(DirectoryScopeRequired::new(service_name).into());
            }
            self.0
                .pick_service_round_robin(service_name)
                .and_then(|(_, instance, endpoint)| {
                    let cutoff = self.0.confirmed_route_cutoff(&instance)?;
                    Some(ServiceEndpoint::new(endpoint.uri).with_route_cutoff(Some(cutoff)))
                })
                .ok_or_else(|| DirectoryNotFound::new(format!("service {service_name}")).into())
        }

        async fn resolve_rest_service(&self, gear_name: &str) -> Result<ServiceEndpoint> {
            self.0
                .pick_rest_route_round_robin(gear_name)
                .and_then(|(instance, endpoint)| {
                    let cutoff = self.0.confirmed_route_cutoff(&instance)?;
                    Some(ServiceEndpoint::new(endpoint.uri).with_route_cutoff(Some(cutoff)))
                })
                .ok_or_else(|| DirectoryNotFound::new(format!("gear {gear_name}")).into())
        }

        async fn resolve_grpc_service_excluding(
            &self,
            service_name: &str,
            excluded: &EndpointExclusions,
        ) -> Result<ServiceEndpoint> {
            if self.0.scoped_contracts().is_scoped_service(service_name) {
                return Err(DirectoryScopeRequired::new(service_name).into());
            }
            self.0
                .resolve_service_excluding(service_name, excluded)?
                .map(|(endpoint, cutoff)| {
                    ServiceEndpoint::new(endpoint.uri).with_route_cutoff(Some(cutoff))
                })
                .ok_or_else(|| {
                    DirectoryNotFound::new(format!(
                        "alternative endpoint for service {service_name}"
                    ))
                    .into()
                })
        }

        async fn resolve_rest_service_excluding(
            &self,
            gear_name: &str,
            excluded: &EndpointExclusions,
        ) -> Result<ServiceEndpoint> {
            self.0
                .resolve_rest_route_excluding(gear_name, excluded)?
                .map(|(endpoint, cutoff)| {
                    ServiceEndpoint::new(endpoint.uri).with_route_cutoff(Some(cutoff))
                })
                .ok_or_else(|| {
                    DirectoryNotFound::new(format!("alternative endpoint for gear {gear_name}"))
                        .into()
                })
        }

        async fn list_instances(&self, gear: &str) -> Result<Vec<ServiceInstanceInfo>> {
            Ok(self
                .0
                .instances_of(gear)
                .iter()
                .filter_map(|instance| project_instance(&self.0, instance))
                .collect())
        }

        async fn resolve_by_labels(
            &self,
            gear: &str,
            selector: &LabelSelector,
        ) -> Result<Vec<ServiceInstanceInfo>> {
            Ok(self
                .0
                .instances_of(gear)
                .iter()
                .filter_map(|instance| project_instance(&self.0, instance))
                .filter(|instance| selector.matches(&instance.labels))
                .collect())
        }

        async fn resolve_instances(
            &self,
            selector: &LabelSelector,
        ) -> Result<Vec<ServiceInstanceInfo>> {
            super::resolve_instances(&self.0, selector)
        }

        async fn list_all_instances(&self) -> Result<Vec<ServiceInstanceInfo>> {
            Ok(self
                .0
                .all_instances()
                .iter()
                .filter_map(|instance| {
                    let info = project_instance(&self.0, instance)?;
                    info.endpoint.is_some().then(|| info.without_labels())
                })
                .collect())
        }

        async fn register_with_lease(&self, info: RegisterInstanceInfo) -> Result<RegisterAck> {
            cf_system_sdks::directory::validate_labels(&info.labels).map_err(|error| {
                anyhow::Error::from(DirectoryInvalidArgument::new(error.to_string()))
            })?;
            validate_grpc_services(&info.grpc_services)?;
            let id = registration_id(&info.instance_id)?;
            let session_id = info.session_id;
            let lease = info.lease;
            self.0.register_leased(
                Arc::new(instance_from_registration(info, id)),
                session_id,
                lease,
            )
        }

        async fn deregister_instance(
            &self,
            gear: &str,
            instance_id: &str,
            lease: RegistrationLease,
        ) -> Result<()> {
            self.0
                .deregister_leased(gear, registration_id(instance_id)?, lease)
        }

        async fn heartbeat(
            &self,
            gear: &str,
            instance_id: &str,
            lease: RegistrationLease,
            reported: Option<ReportedState>,
        ) -> Result<()> {
            self.0.heartbeat_leased(
                gear,
                registration_id(instance_id)?,
                lease,
                reported.map(Into::into),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DirectoryClient, DirectoryInvalidArgument, RegistrationLease, openapi_spec_hash};
    use crate::directory::test_support::ManagerDirectoryClient;
    use crate::runtime::GearManager;
    use std::sync::Arc;

    #[test]
    fn openapi_hash_is_sha256_hex() {
        assert_eq!(
            openapi_spec_hash(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[tokio::test]
    async fn clock_loss_after_selection_prevents_export_of_endpoint_validity() {
        use crate::runtime::{Endpoint, GearInstance};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, SystemTime};

        let manager = Arc::new(GearManager::new());
        let client = ManagerDirectoryClient::new(Arc::clone(&manager));
        manager
            .upsert_record(
                Arc::new(
                    GearInstance::new("worker", uuid::Uuid::now_v7())
                        .with_rest_endpoint(Endpoint::http("worker", 8080))
                        .with_grpc_service("worker.Svc", Endpoint::http("worker", 8081)),
                ),
                SystemTime::now() + Duration::from_secs(10),
            )
            .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let check = Arc::clone(&calls);
        manager
            .set_directory_clock_check(Arc::new(move || check.fetch_add(1, Ordering::SeqCst) == 0));
        assert!(client.resolve_rest_service("worker").await.is_err());
        calls.store(0, Ordering::SeqCst);
        assert!(client.resolve_grpc_service("worker.Svc").await.is_err());
        calls.store(0, Ordering::SeqCst);
        assert!(client.list_all_instances().await.unwrap().is_empty());
    }

    /// A lookup that cannot evaluate leases must not look like a missing
    /// provider, whether the clock fails before the snapshot or after it.
    #[tokio::test]
    async fn cross_gear_lookup_reports_an_untrusted_clock_as_unavailable() {
        use super::{DirectoryNotFound, DirectoryUnavailable, ScopedContract, ScopedTransport};
        use crate::runtime::{Endpoint, GearInstance, ReportedState, ScopedContractPolicy};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let manager = Arc::new(GearManager::new());
        let publishers = [("ecb".to_owned(), vec!["gts:ecb".to_owned()])].into();
        manager.set_scoped_contracts(Arc::new(
            ScopedContractPolicy::default()
                .with_contract("billing.Rates.v1", None, &publishers)
                .unwrap(),
        ));
        let claim = ScopedContract::new("billing.Rates.v1", "gts:ecb").unwrap();
        manager
            .register_instance(Arc::new(
                GearInstance::new("ecb", uuid::Uuid::now_v7())
                    .with_rest_endpoint(Endpoint::http("ecb", 8080))
                    .with_labels(claim.labels())
                    .with_reported_state(ReportedState::Serving),
            ))
            .unwrap();
        let client = ManagerDirectoryClient::new(Arc::clone(&manager));

        let checks = Arc::new(AtomicUsize::new(0));
        for trusted_checks in [0, 1] {
            checks.store(0, Ordering::SeqCst);
            let made = Arc::clone(&checks);
            manager.set_directory_clock_check(Arc::new(move || {
                made.fetch_add(1, Ordering::SeqCst) < trusted_checks
            }));
            let error = claim
                .resolve(&client, ScopedTransport::Rest)
                .await
                .unwrap_err();
            assert!(error.is::<DirectoryUnavailable>(), "{error:#}");
        }

        manager.set_directory_clock_check(Arc::new(|| true));
        claim.resolve(&client, ScopedTransport::Rest).await.unwrap();
        let absent = ScopedContract::new("billing.Rates.v1", "gts:bank").unwrap();
        let error = absent
            .resolve(&client, ScopedTransport::Rest)
            .await
            .unwrap_err();
        assert!(error.is::<DirectoryNotFound>(), "{error:#}");
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn cross_gear_lookup_returns_authorized_claims_only() {
        use super::{
            DirectoryScopeRequired, LabelSelector, RegisterInstanceInfo, ReportedState,
            ScopedContract, ScopedTransport, ServiceEndpoint,
        };
        use crate::runtime::{Endpoint, GearInstance, ScopedContractPolicy};
        use std::time::{Duration, SystemTime};

        const SERVICE: &str = "billing.v1.Rates";
        let manager = Arc::new(GearManager::new());
        let publishers = [("ecb".to_owned(), vec!["gts:ecb".to_owned()])].into();
        manager.set_scoped_contracts(Arc::new(
            ScopedContractPolicy::default()
                .with_contract("billing.Rates.v1", Some(SERVICE), &publishers)
                .unwrap(),
        ));
        let client = ManagerDirectoryClient::new(Arc::clone(&manager));
        let claim = ScopedContract::new("billing.Rates.v1", "gts:ecb").unwrap();
        client
            .register_instance(
                RegisterInstanceInfo::new("ecb", uuid::Uuid::now_v7().to_string())
                    .with_rest_endpoint(ServiceEndpoint::new("http://ecb:8080"))
                    .with_grpc_services(vec![(
                        SERVICE.to_owned(),
                        ServiceEndpoint::new("http://ecb:9000"),
                    )])
                    .with_labels(claim.labels())
                    .with_reported_state(ReportedState::Serving),
            )
            .await
            .unwrap();
        // A store shared with a replica that lacks the policy can deliver a
        // record claiming a scope its gear may not publish.
        let intruder = uuid::Uuid::now_v7();
        manager
            .upsert_record(
                Arc::new(
                    GearInstance::new("intruder", intruder)
                        .with_rest_endpoint(Endpoint::http("intruder", 8080))
                        .with_labels(claim.labels())
                        .with_reported_state(crate::runtime::ReportedState::Serving),
                ),
                SystemTime::now() + Duration::from_secs(60),
            )
            .unwrap();

        let rest = claim.resolve(&client, ScopedTransport::Rest).await.unwrap();
        assert_eq!(rest.endpoint.uri, "http://ecb:8080");
        assert!(rest.endpoint.route_valid_until.is_some());
        let grpc = ScopedTransport::Grpc {
            service_name: SERVICE,
        };
        let grpc = claim.resolve(&client, grpc).await.unwrap();
        assert_eq!(grpc.endpoint.uri, "http://ecb:9000");

        // The omission is visible to an operator, without the published labels.
        logs_assert(|lines: &[&str]| {
            lines
                .iter()
                .any(|line| {
                    line.contains("DEBUG") && line.contains("omitting instance whose scoped claim")
                })
                .then_some(())
                .ok_or_else(|| "the omission is not logged at debug level".to_owned())
        });
        assert!(logs_contain("gear=intruder"));
        assert!(logs_contain(&intruder.to_string()));
        assert!(logs_contain(
            "not a configured publisher of the claimed scope"
        ));
        assert!(!logs_contain(&claim.labels()[super::SCOPED_SCOPE_LABEL]));

        let empty = client.resolve_instances(&LabelSelector::new()).await;
        assert!(empty.unwrap_err().is::<DirectoryInvalidArgument>());
        let unqualified = client.resolve_grpc_service(SERVICE).await;
        assert!(unqualified.unwrap_err().is::<DirectoryScopeRequired>());
    }

    /// The clock check runs between the snapshot and the projection of the
    /// second record. Here it moves that record to another scope, so it also
    /// deadlocks if the lookup still holds a guard on the records.
    #[test]
    fn cross_gear_lookup_never_pairs_an_old_scope_with_a_renewed_lease() {
        use super::{InstanceState, ScopedContract, ScopedTransport, resolve_instances};
        use crate::runtime::{Endpoint, GearInstance, ReportedState, ScopedContractPolicy};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let grace = Duration::from_secs(10);
        let manager = Arc::new(GearManager::new().with_lease_policy(grace, grace));
        let scopes = ["gts:old", "gts:new"].map(str::to_owned).to_vec();
        manager.set_scoped_contracts(Arc::new(
            ScopedContractPolicy::default()
                .with_contract(
                    "billing.Rates.v1",
                    None,
                    &[("ecb".to_owned(), scopes)].into(),
                )
                .unwrap(),
        ));
        let [old, new] = ["gts:old", "gts:new"]
            .map(|scope| ScopedContract::new("billing.Rates.v1", scope).unwrap());
        let record = |id, host: &str, claim: &ScopedContract, state| {
            Arc::new(
                GearInstance::new("ecb", id)
                    .with_rest_endpoint(Endpoint::http(host, 8080))
                    .with_labels(claim.labels())
                    .with_reported_state(state),
            )
        };
        let [first, moved] = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        for id in [first, moved] {
            manager
                .register_instance(record(id, "old", &old, ReportedState::Starting))
                .unwrap();
        }
        let old_cutoff = manager.instances_of("ecb")[1].route_cutoff();

        manager.set_lease_policy(Duration::from_mins(5), grace);
        let update = record(moved, "new", &new, ReportedState::Serving);
        let calls = AtomicUsize::new(0);
        let weak = Arc::downgrade(&manager);
        manager.set_directory_clock_check(Arc::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                let manager = weak.upgrade().unwrap();
                manager.register_instance(Arc::clone(&update)).unwrap();
            }
            true
        }));

        let found = resolve_instances(&manager, &old.selector()).unwrap();
        let stale = found
            .iter()
            .find(|instance| instance.instance_id == moved.to_string())
            .unwrap();
        assert_eq!(stale.state, InstanceState::Registered);
        let endpoint = stale.rest_endpoint.as_ref().unwrap();
        assert_eq!(endpoint.uri, "http://old:8080");
        assert_eq!(endpoint.route_valid_until, Some(old_cutoff));
        assert!(old.select(found, ScopedTransport::Rest).is_err());

        // The next lookup sees the complete update.
        let left = resolve_instances(&manager, &old.selector()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].instance_id, first.to_string());
        let found = resolve_instances(&manager, &new.selector()).unwrap();
        let target = new.select(found, ScopedTransport::Rest).unwrap();
        assert_eq!(target.endpoint.uri, "http://new:8080");
        assert!(target.endpoint.route_valid_until > Some(old_cutoff));
    }

    #[tokio::test]
    async fn manager_directory_client_uses_directory_invalid_argument_for_bad_request_ids() {
        let client = ManagerDirectoryClient::new(Arc::new(GearManager::new()));

        let lease = RegistrationLease {
            session_id: uuid::Uuid::new_v4(),
            lease_id: uuid::Uuid::new_v4(),
            generation: 1,
        };
        assert!(matches!(
            client.deregister_instance("gear", "not-a-uuid", lease).await,
            Err(error) if error.is::<DirectoryInvalidArgument>()
        ));
        assert!(matches!(
            client.heartbeat("gear", "not-a-uuid", lease, None).await,
            Err(error) if error.is::<DirectoryInvalidArgument>()
        ));
    }
    #[tokio::test]
    async fn direct_directory_rejects_all_stale_actions_after_replacement() {
        use super::{DirectoryLeaseConflict, RegisterInstanceInfo, ReportedState, ServiceEndpoint};

        let directory = ManagerDirectoryClient::new(Arc::new(GearManager::new()));
        let id = uuid::Uuid::now_v7().to_string();
        let initial = RegisterInstanceInfo::new("worker", &id)
            .with_rest_endpoint(ServiceEndpoint::new("http://old"));
        let old = directory
            .register_with_lease(initial.clone())
            .await
            .unwrap()
            .lease;
        assert_eq!(
            directory
                .register_with_lease(initial.clone())
                .await
                .unwrap()
                .lease,
            old
        );

        directory
            .deregister_instance("worker", &id, old)
            .await
            .unwrap();
        let successor = RegisterInstanceInfo::new("worker", &id)
            .with_rest_endpoint(ServiceEndpoint::new("http://new"))
            .with_reported_state(ReportedState::Serving);
        let current = directory
            .register_with_lease(successor)
            .await
            .unwrap()
            .lease;
        assert!(current.generation > old.generation);
        for result in [
            directory
                .register_with_lease(initial.clone())
                .await
                .map(|_| ()),
            directory
                .register_with_lease(initial.with_lease(old))
                .await
                .map(|_| ()),
            directory.heartbeat("worker", &id, old, None).await,
            directory
                .heartbeat("worker", &id, old, Some(ReportedState::Draining))
                .await,
            directory.deregister_instance("worker", &id, old).await,
        ] {
            assert!(result.unwrap_err().is::<DirectoryLeaseConflict>());
        }
        assert_eq!(
            directory.resolve_rest_service("worker").await.unwrap().uri,
            "http://new"
        );
        let records = directory.list_instances("worker").await.unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].state.is_serving());
    }

    #[tokio::test]
    async fn direct_directory_restart_does_not_reissue_the_same_lease() {
        use super::{DirectoryLeaseConflict, RegisterInstanceInfo};
        let initial = RegisterInstanceInfo::new("worker", uuid::Uuid::now_v7().to_string());
        let client = ManagerDirectoryClient::new(Arc::new(GearManager::new()));
        let old = client
            .register_with_lease(initial.clone())
            .await
            .unwrap()
            .lease;
        let restarted = ManagerDirectoryClient::new(Arc::new(GearManager::new()));
        let replayed = restarted
            .register_with_lease(initial.clone())
            .await
            .unwrap()
            .lease;
        assert_eq!(old.generation, replayed.generation);
        assert_ne!(old.lease_id, replayed.lease_id);
        assert!(
            restarted
                .heartbeat("worker", &initial.instance_id, old, None)
                .await
                .unwrap_err()
                .is::<DirectoryLeaseConflict>()
        );
    }
}
