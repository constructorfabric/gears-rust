//! [`DirectoryClient`] for replicas that share a [`DirectoryBackend`].

use crate::directory_backend::{DirectoryBackend, DirectoryBackendError, RegistrationRequest};
use crate::local_directory_client::{
    LocalDirectoryClient, not_found, parse_instance_id, registered_instance,
};
use crate::replica::DirectoryReplica;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use toolkit::directory::{
    DirectoryClient, DirectoryInvalidArgument, DirectoryLeaseConflict, EndpointExclusions,
    LabelSelector, RegisterAck, RegisterInstanceInfo, RegistrationLease, ReportedState,
    ServiceEndpoint, ServiceInstanceInfo,
};
use toolkit::runtime::GrpcServiceClaimError;
use uuid::Uuid;

/// [`DirectoryClient`] for a replica sharing a [`DirectoryBackend`]: writes go
/// through the backend and are then applied to the replica's read model;
/// reads are served from the read model.
pub struct ReplicatedDirectoryClient {
    local: LocalDirectoryClient,
    replica: Arc<DirectoryReplica>,
    backend: Arc<dyn DirectoryBackend>,
}

impl ReplicatedDirectoryClient {
    /// Create a client that writes through `backend` and serves reads from
    /// `replica`.
    pub fn new(replica: Arc<DirectoryReplica>, backend: Arc<dyn DirectoryBackend>) -> Self {
        let clock = Arc::clone(&backend);
        replica
            .manager()
            .set_directory_clock_check(Arc::new(move || clock.deadline_clock_trusted()));
        Self {
            local: LocalDirectoryClient::new(Arc::clone(replica.manager())),
            replica,
            backend,
        }
    }
}

fn backend_error(
    operation: &'static str,
    gear: &str,
    instance_id: Uuid,
    err: DirectoryBackendError,
) -> anyhow::Error {
    match err {
        DirectoryBackendError::InvalidSession(error) => error.into(),
        DirectoryBackendError::FreshLeaseContended => {
            anyhow::anyhow!("directory backend unavailable")
        }
        DirectoryBackendError::LeaseConflict => DirectoryLeaseConflict.into(),
        DirectoryBackendError::NotFound => not_found(gear, &instance_id.to_string()),
        DirectoryBackendError::Conflict(conflict) => {
            GrpcServiceClaimError::from(conflict).into_directory_error()
        }
        DirectoryBackendError::NotPublisher(denied) => {
            GrpcServiceClaimError::from(denied).into_directory_error()
        }
        DirectoryBackendError::Unavailable(err) => {
            tracing::error!(
                operation,
                gear,
                instance_id = %instance_id,
                error = format!("{err:#}"),
                "directory backend operation failed"
            );
            anyhow::anyhow!("directory backend unavailable")
        }
    }
}

fn validate_lease(lease: RegistrationLease) -> Result<()> {
    if lease.session_id.is_nil() || lease.generation == 0 || lease.lease_id.is_nil() {
        return Err(DirectoryInvalidArgument::new("invalid registration lease").into());
    }
    Ok(())
}

#[async_trait]
impl DirectoryClient for ReplicatedDirectoryClient {
    async fn resolve_grpc_service(&self, name: &str) -> Result<ServiceEndpoint> {
        self.local.resolve_grpc_service(name).await
    }

    async fn resolve_rest_service(&self, gear: &str) -> Result<ServiceEndpoint> {
        self.local.resolve_rest_service(gear).await
    }

    async fn resolve_grpc_service_excluding(
        &self,
        name: &str,
        excluded: &EndpointExclusions,
    ) -> Result<ServiceEndpoint> {
        self.local
            .resolve_grpc_service_excluding(name, excluded)
            .await
    }

    async fn resolve_rest_service_excluding(
        &self,
        gear: &str,
        excluded: &EndpointExclusions,
    ) -> Result<ServiceEndpoint> {
        self.local
            .resolve_rest_service_excluding(gear, excluded)
            .await
    }

    async fn list_instances(&self, gear: &str) -> Result<Vec<ServiceInstanceInfo>> {
        self.local.list_instances(gear).await
    }

    async fn resolve_by_labels(
        &self,
        gear: &str,
        selector: &LabelSelector,
    ) -> Result<Vec<ServiceInstanceInfo>> {
        self.local.resolve_by_labels(gear, selector).await
    }

    async fn resolve_instances(
        &self,
        selector: &LabelSelector,
    ) -> Result<Vec<ServiceInstanceInfo>> {
        self.local.resolve_instances(selector).await
    }

    async fn list_all_instances(&self) -> Result<Vec<ServiceInstanceInfo>> {
        self.local.list_all_instances().await
    }

    async fn register_with_lease(&self, info: RegisterInstanceInfo) -> Result<RegisterAck> {
        let request = RegistrationRequest {
            session_id: info.session_id,
            lease: info.lease,
        };
        if request.session_id.is_nil()
            || request.lease.is_some_and(|lease| {
                lease.session_id != request.session_id
                    || lease.generation == 0
                    || lease.lease_id.is_nil()
            })
        {
            return Err(DirectoryInvalidArgument::new("invalid registration lease").into());
        }
        let instance = Arc::new(registered_instance(info)?);
        let manager = self.replica.manager();
        manager
            .scoped_contracts()
            .check_claim(&instance.gear, &instance.labels)
            .map_err(|error| error.into_directory_error(&instance.labels))?;
        manager
            .check_configured_grpc_service_ownership(&instance)
            .map_err(GrpcServiceClaimError::into_directory_error)?;
        let (gear, id) = (instance.gear.clone(), instance.instance_id);
        let record = self
            .backend
            .register(
                instance,
                request,
                manager.lease_ttl(),
                manager.lease_grace(),
            )
            .await
            .map_err(|error| backend_error("register", &gear, id, error))?;
        let lease = record.owner();
        self.replica
            .apply_write(record)
            .map_err(GrpcServiceClaimError::into_directory_error)?;
        Ok(RegisterAck {
            lease,
            lease_ttl: Some(manager.lease_ttl()),
        })
    }

    async fn deregister_instance(
        &self,
        gear: &str,
        instance_id: &str,
        lease: RegistrationLease,
    ) -> Result<()> {
        validate_lease(lease)?;
        let id = parse_instance_id(instance_id)?;
        if let Some(record) = self
            .backend
            .deregister(gear, id, lease)
            .await
            .map_err(|error| backend_error("deregister", gear, id, error))?
        {
            self.replica.apply_removal(gear, id, record.generation);
        }
        Ok(())
    }

    async fn heartbeat(
        &self,
        gear: &str,
        instance_id: &str,
        lease: RegistrationLease,
        reported: Option<ReportedState>,
    ) -> Result<()> {
        validate_lease(lease)?;
        let id = parse_instance_id(instance_id)?;
        let reported = reported.unwrap_or(ReportedState::Serving).into();
        let manager = self.replica.manager();
        let Some(record) = self
            .backend
            .heartbeat(
                gear,
                id,
                lease,
                reported,
                manager.lease_ttl(),
                manager.lease_grace(),
            )
            .await
            .map_err(|error| backend_error("heartbeat", gear, id, error))?
        else {
            return Err(not_found(gear, instance_id));
        };
        let project = async {
            if !self
                .replica
                .apply_renewal(record.clone())
                .map_err(GrpcServiceClaimError::into_directory_error)?
                && let Some(recovered) = self
                    .backend
                    .recover_renewal(record)
                    .await
                    .map_err(|error| backend_error("recover heartbeat", gear, id, error))?
            {
                self.replica
                    .apply_write(recovered)
                    .map_err(GrpcServiceClaimError::into_directory_error)?;
            }
            Ok::<_, anyhow::Error>(())
        };
        if let Err(error) = project.await {
            // The heartbeat is already committed. The feed and periodic
            // resync can repair this replica without asking the worker to retry.
            tracing::warn!(%error, %gear, %id, "failed to update local view after directory heartbeat");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory_backend::{
        DirectoryChangeStream, DirectoryRecord, MemoryDirectoryBackend,
    };
    use std::time::Duration;
    use toolkit::directory::DirectoryServiceNameConflict;
    use toolkit::runtime::{
        Endpoint, GearInstance, GearManager, ReportedState as RuntimeReportedState,
    };

    fn failure() -> DirectoryBackendError {
        DirectoryBackendError::Unavailable(anyhow::anyhow!("distinctive secret backend failure"))
    }

    fn client(
        manager: Arc<GearManager>,
        backend: Arc<dyn DirectoryBackend>,
    ) -> ReplicatedDirectoryClient {
        ReplicatedDirectoryClient::new(Arc::new(DirectoryReplica::new(manager)), backend)
    }

    struct FailingBackend;

    #[async_trait]
    impl DirectoryBackend for FailingBackend {
        async fn register(
            &self,
            _instance: Arc<GearInstance>,
            _request: RegistrationRequest,
            _ttl: Duration,
            _grace: Duration,
        ) -> Result<DirectoryRecord, DirectoryBackendError> {
            Err(failure())
        }

        async fn heartbeat(
            &self,
            _gear: &str,
            _instance_id: Uuid,
            _lease: RegistrationLease,
            _reported: RuntimeReportedState,
            _ttl: Duration,
            _grace: Duration,
        ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
            Err(failure())
        }

        async fn deregister(
            &self,
            _gear: &str,
            _instance_id: Uuid,
            _lease: RegistrationLease,
        ) -> Result<Option<DirectoryRecord>, DirectoryBackendError> {
            Err(failure())
        }

        async fn load_all(
            &self,
            _grace: Duration,
        ) -> Result<Vec<DirectoryRecord>, DirectoryBackendError> {
            Ok(Vec::new())
        }

        async fn changes(&self) -> Result<DirectoryChangeStream, DirectoryBackendError> {
            Ok(Box::pin(futures_util::stream::pending()))
        }
    }

    #[tokio::test]
    async fn heartbeat_before_feed_and_stale_state_are_applied_atomically() {
        let backend = Arc::new(MemoryDirectoryBackend::default());
        let manager_a = Arc::new(GearManager::new());
        let manager_b = Arc::new(GearManager::new());
        let client_a = client(manager_a, backend.clone());
        let client_b = client(Arc::clone(&manager_b), backend.clone());
        let id = Uuid::new_v4();

        let lease = client_a
            .register_with_lease(
                RegisterInstanceInfo::new("shared", id.to_string())
                    .with_reported_state(ReportedState::Starting),
            )
            .await
            .unwrap()
            .lease;
        assert!(manager_b.instances_of("shared").is_empty());

        // The registration has not reached this replica's read model yet.
        // Heartbeat must consult the backend rather than return NOT_FOUND.
        client_b
            .heartbeat(
                "shared",
                &id.to_string(),
                lease,
                Some(ReportedState::Starting),
            )
            .await
            .unwrap();
        assert_eq!(
            manager_b.instances_of("shared")[0].state(),
            toolkit::runtime::InstanceState::Registered
        );

        client_a
            .heartbeat(
                "shared",
                &id.to_string(),
                lease,
                Some(ReportedState::Serving),
            )
            .await
            .unwrap();
        let authoritative = backend.load_all(Duration::from_secs(30)).await.unwrap();
        assert_eq!(
            authoritative[0].instance.reported_state,
            Some(RuntimeReportedState::Serving)
        );

        // This replica has not received the Serving feed event. Its stale
        // reported state must be applied atomically with the renewed lease.
        client_b
            .heartbeat(
                "shared",
                &id.to_string(),
                lease,
                Some(ReportedState::Starting),
            )
            .await
            .unwrap();
        let authoritative = backend.load_all(Duration::from_secs(30)).await.unwrap();
        assert_eq!(
            authoritative[0].instance.reported_state,
            Some(RuntimeReportedState::Starting)
        );
        assert_eq!(
            manager_b.instances_of("shared")[0].state(),
            toolkit::runtime::InstanceState::Registered
        );
    }

    /// A Profile 2 host deregisters a crashed child, and the restarted child
    /// registers again under the same instance id: the second registration
    /// starts a new generation and is not dropped by the removal's tombstone.
    #[tokio::test]
    async fn reregistering_a_deregistered_instance_id_is_visible() {
        let backend = Arc::new(MemoryDirectoryBackend::default());
        let manager = Arc::new(GearManager::new());
        let client = client(Arc::clone(&manager), backend.clone());
        let id = Uuid::new_v4().to_string();
        let registration = || {
            RegisterInstanceInfo::new("restarted", id.clone())
                .with_reported_state(ReportedState::Serving)
        };

        let lease = client
            .register_with_lease(registration())
            .await
            .unwrap()
            .lease;
        let first = backend.load_all(Duration::from_secs(30)).await.unwrap()[0].generation;
        client
            .deregister_instance("restarted", &id, lease)
            .await
            .unwrap();
        assert!(manager.instances_of("restarted").is_empty());

        client.register_instance(registration()).await.unwrap();

        let records = backend.load_all(Duration::from_secs(30)).await.unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].generation > first, "a new registration lifetime");
        let visible = manager.instances_of("restarted");
        assert_eq!(visible.len(), 1, "the replica applied the new generation");
        assert_eq!(visible[0].instance_id.to_string(), id);
    }

    #[tokio::test]
    async fn backend_diagnostics_are_logged_but_not_returned_to_callers() {
        let client = client(Arc::new(GearManager::new()), Arc::new(FailingBackend));
        let id = Uuid::new_v4().to_string();

        let lease = RegistrationLease {
            session_id: Uuid::now_v7(),
            lease_id: Uuid::new_v4(),
            generation: 1,
        };
        let failures = [
            client
                .register_instance(RegisterInstanceInfo::new("gear", id.clone()))
                .await
                .unwrap_err(),
            client
                .heartbeat("gear", &id, lease, Some(ReportedState::Serving))
                .await
                .unwrap_err(),
            client
                .deregister_instance("gear", &id, lease)
                .await
                .unwrap_err(),
        ];
        for error in failures {
            assert_eq!(error.to_string(), "directory backend unavailable");
            assert!(!format!("{error:#}").contains("distinctive secret"));
        }
    }

    #[expect(
        clippy::cognitive_complexity,
        reason = "asserts the full registration lifecycle on each backend"
    )]
    async fn exercise_registration_ownership(client: &dyn DirectoryClient) {
        let gear = "lease-owner";
        let id = Uuid::new_v4().to_string();
        let initial = RegisterInstanceInfo::new(gear, &id)
            .with_rest_endpoint(ServiceEndpoint::new("http://old:8080"));
        let old = client
            .register_with_lease(initial.clone())
            .await
            .unwrap()
            .lease;
        let mut replay = RegisterInstanceInfo::new(gear, &id)
            .with_rest_endpoint(ServiceEndpoint::new("http://replay:8080"));
        replay.session_id = initial.session_id;
        assert_eq!(client.register_with_lease(replay).await.unwrap().lease, old);
        assert_eq!(
            client.list_instances(gear).await.unwrap()[0]
                .rest_endpoint
                .as_ref()
                .unwrap()
                .uri,
            "http://old:8080"
        );

        let successor = RegisterInstanceInfo::new(gear, &id)
            .with_rest_endpoint(ServiceEndpoint::new("http://current:8080"))
            .with_reported_state(ReportedState::Serving);
        assert!(
            client
                .register_with_lease(successor.clone())
                .await
                .unwrap_err()
                .is::<DirectoryLeaseConflict>()
        );
        client.deregister_instance(gear, &id, old).await.unwrap();
        assert!(
            client
                .register_with_lease(initial.clone())
                .await
                .unwrap_err()
                .is::<toolkit::directory::DirectoryNotFound>()
        );
        let current = client.register_with_lease(successor).await.unwrap().lease;
        assert!(current.generation > old.generation);
        assert_ne!(current.lease_id, old.lease_id);

        let mut partial = RegisterInstanceInfo::new(gear, &id).with_grpc_services(vec![(
            "current.Service".to_owned(),
            ServiceEndpoint::new("http://current:9000"),
        )]);
        partial.session_id = current.session_id;
        partial.lease = Some(current);
        assert_eq!(
            client.register_with_lease(partial).await.unwrap().lease,
            current
        );

        let mut stale_update = initial.clone().with_grpc_services(vec![(
            "stale.Service".to_owned(),
            ServiceEndpoint::new("http://old:9000"),
        )]);
        stale_update.lease = Some(old);
        for error in [
            client.register_with_lease(initial).await.unwrap_err(),
            client.register_with_lease(stale_update).await.unwrap_err(),
            client
                .heartbeat(gear, &id, old, Some(ReportedState::Serving))
                .await
                .unwrap_err(),
            client
                .heartbeat(gear, &id, old, Some(ReportedState::Draining))
                .await
                .unwrap_err(),
            client
                .deregister_instance(gear, &id, old)
                .await
                .unwrap_err(),
        ] {
            assert!(error.is::<DirectoryLeaseConflict>(), "{error:?}");
        }
        let visible = client.list_instances(gear).await.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(
            visible[0].rest_endpoint.as_ref().unwrap().uri,
            "http://current:8080"
        );
        assert_eq!(visible[0].grpc_services[0].0, "current.Service");
        assert_eq!(visible[0].state, toolkit::directory::InstanceState::Healthy);
    }

    #[tokio::test]
    async fn mutations_are_bound_to_the_registration_in_direct_and_shared_memory_storage() {
        let direct = LocalDirectoryClient::new(Arc::new(GearManager::new()));
        exercise_registration_ownership(&direct).await;
        let replicated_memory = client(
            Arc::new(GearManager::new()),
            Arc::new(MemoryDirectoryBackend::default()),
        );
        exercise_registration_ownership(&replicated_memory).await;
    }

    #[tokio::test]
    async fn mutations_are_bound_to_the_registration_in_standalone_storage() {
        let plugin = standalone_cluster_plugin::StandaloneClusterPlugin::builder()
            .build_and_start()
            .unwrap();
        let standalone = client(
            Arc::new(GearManager::new()),
            Arc::new(
                crate::cache_directory_backend::CacheDirectoryBackend::new(
                    plugin.cache(),
                    Duration::from_secs(30),
                )
                .unwrap(),
            ),
        );
        exercise_registration_ownership(&standalone).await;
        plugin.stop().await;
    }

    #[tokio::test]
    async fn restarted_standalone_cannot_reissue_the_same_lease_token() {
        let gear = "lease-owner";
        let id = Uuid::new_v4().to_string();
        let initial = RegisterInstanceInfo::new(gear, &id);
        let mut first = None;
        for _ in 0..2 {
            let plugin = standalone_cluster_plugin::StandaloneClusterPlugin::builder()
                .build_and_start()
                .unwrap();
            let standalone = client(
                Arc::new(GearManager::new()),
                Arc::new(
                    crate::cache_directory_backend::CacheDirectoryBackend::new(
                        plugin.cache(),
                        Duration::from_secs(30),
                    )
                    .unwrap(),
                ),
            );
            let current = standalone
                .register_with_lease(initial.clone())
                .await
                .unwrap()
                .lease;
            if let Some(old) = first {
                assert_ne!(current, old);
                assert!(
                    standalone
                        .heartbeat(gear, &id, old, None)
                        .await
                        .unwrap_err()
                        .is::<DirectoryLeaseConflict>()
                );
            } else {
                first = Some(current);
            }
            plugin.stop().await;
        }
    }

    #[tokio::test]
    async fn backend_claim_conflict_is_returned_as_a_typed_conflict() {
        let backend = Arc::new(MemoryDirectoryBackend::default());
        backend
            .test_register(
                Arc::new(
                    GearInstance::new("owner", Uuid::new_v4())
                        .with_grpc_service("claimed.Service", Endpoint::http("127.0.0.1", 9000)),
                ),
                Duration::from_secs(30),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let client = client(Arc::new(GearManager::new()), backend);

        let error = client
            .register_instance(
                RegisterInstanceInfo::new("squatter", Uuid::new_v4().to_string())
                    .with_grpc_services(vec![(
                        "claimed.Service".to_owned(),
                        ServiceEndpoint::new("http://127.0.0.1:9001"),
                    )]),
            )
            .await
            .unwrap_err();

        let conflict = error
            .downcast_ref::<DirectoryServiceNameConflict>()
            .expect("a backend claim conflict must surface as DirectoryServiceNameConflict");
        assert_eq!(conflict.owner, "owner");
        assert!(conflict.recoverable);
    }

    /// The replica may not know the policy that the backend enforces.
    #[tokio::test]
    async fn backend_publisher_refusal_is_returned_as_a_permanent_denial() {
        use toolkit::directory::DirectoryPermissionDenied;
        use toolkit::runtime::ScopedContractPolicy;

        const SERVICE: &str = "billing.v1.Rates";
        let publishers = [("ecb".to_owned(), vec!["gts:ecb".to_owned()])].into();
        let policy = ScopedContractPolicy::default()
            .with_contract("billing.Rates.v1", Some(SERVICE), &publishers)
            .unwrap();
        let backend = MemoryDirectoryBackend::default().with_scoped_contracts(Arc::new(policy));
        let client = client(Arc::new(GearManager::new()), Arc::new(backend));

        let error = client
            .register_instance(
                RegisterInstanceInfo::new("intruder", Uuid::new_v4().to_string())
                    .with_grpc_services(vec![(
                        SERVICE.to_owned(),
                        ServiceEndpoint::new("http://127.0.0.1:9001"),
                    )]),
            )
            .await
            .unwrap_err();
        let denied = error.downcast_ref::<DirectoryPermissionDenied>().unwrap();
        assert!(denied.message.contains("'intruder'"), "{denied}");
        assert!(denied.message.contains("ecb"), "{denied}");
    }
}
