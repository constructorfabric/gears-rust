use std::time::{Duration, Instant, SystemTime};

use cf_system_sdks::directory::{
    DirectoryGrpcClient, MAX_EXCLUDED_ENDPOINTS, ScopedContract, ScopedTransport,
};
use tonic::transport::{Server, server::TcpIncoming};
use toolkit::runtime::{
    Endpoint, GearInstance, GearManager, ReportedState as RuntimeReportedState,
};
use uuid::Uuid;

use super::*;
use crate::directory_backend::MemoryDirectoryBackend;
use crate::directory_client::ReplicatedDirectoryClient;
use crate::local_directory_client::LocalDirectoryClient;
use crate::replica::DirectoryReplica;

const GEAR: &str = "worker";
const SERVICE: &str = "worker.Svc";

fn excluding(uris: &[&str]) -> EndpointExclusions {
    EndpointExclusions::new(uris.iter().copied()).unwrap()
}

fn local(manager: &Arc<GearManager>) -> Arc<dyn DirectoryClient> {
    Arc::new(LocalDirectoryClient::new(Arc::clone(manager)))
}

/// Serve `service` on a real socket and connect the production client to it.
async fn connect(service: impl DirectoryService) -> DirectoryGrpcClient {
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(DirectoryServiceServer::new(service))
            .serve_with_incoming(incoming),
    );
    DirectoryGrpcClient::connect(format!("http://{addr}"))
        .await
        .unwrap()
}

/// Register a replica with REST on 8080 and gRPC on 9000.
async fn register(client: &dyn DirectoryClient, host: &str, state: ReportedState) {
    client
        .register_instance(
            RegisterInstanceInfo::new(GEAR, Uuid::new_v4().to_string())
                .with_rest_endpoint(ServiceEndpoint::http(host, 8080))
                .with_grpc_services(vec![(
                    SERVICE.to_owned(),
                    ServiceEndpoint::http(host, 9000),
                )])
                .with_reported_state(state),
        )
        .await
        .unwrap();
}

/// A peer that cannot apply exclusions. It drops the field it does not know,
/// as a server built before the field existed does.
struct LegacyDirectory {
    inner: DirectoryServiceImpl,
    /// Claim that the dropped exclusions were applied.
    false_acknowledgement: bool,
}

#[tonic::async_trait]
impl DirectoryService for LegacyDirectory {
    async fn resolve_grpc_service(
        &self,
        mut request: Request<ResolveGrpcServiceRequest>,
    ) -> Result<Response<ResolveGrpcServiceResponse>, Status> {
        request.get_mut().exclude_uris.clear();
        let mut response = self.inner.resolve_grpc_service(request).await?;
        response.get_mut().exclusions_applied |= self.false_acknowledgement;
        Ok(response)
    }

    async fn resolve_rest_service(
        &self,
        mut request: Request<ResolveRestServiceRequest>,
    ) -> Result<Response<ResolveRestServiceResponse>, Status> {
        request.get_mut().exclude_uris.clear();
        let mut response = self.inner.resolve_rest_service(request).await?;
        response.get_mut().exclusions_applied |= self.false_acknowledgement;
        Ok(response)
    }

    async fn list_instances(
        &self,
        request: Request<ListInstancesRequest>,
    ) -> Result<Response<ListInstancesResponse>, Status> {
        self.inner.list_instances(request).await
    }

    async fn list_all_instances(
        &self,
        request: Request<ListAllInstancesRequest>,
    ) -> Result<Response<ListAllInstancesResponse>, Status> {
        self.inner.list_all_instances(request).await
    }

    async fn register_instance(
        &self,
        request: Request<RegisterInstanceRequest>,
    ) -> Result<Response<RegisterInstanceResponse>, Status> {
        self.inner.register_instance(request).await
    }

    async fn deregister_instance(
        &self,
        request: Request<DeregisterInstanceRequest>,
    ) -> Result<Response<()>, Status> {
        self.inner.deregister_instance(request).await
    }

    async fn heartbeat(&self, request: Request<HeartbeatRequest>) -> Result<Response<()>, Status> {
        self.inner.heartbeat(request).await
    }
}

/// The route is valid for the rest of the default 30 s lease plus 30 s grace.
fn assert_keeps_route_cutoff(endpoint: &ServiceEndpoint) {
    let remaining = endpoint
        .route_valid_until
        .expect("a filtered route keeps its cutoff")
        .saturating_duration_since(Instant::now());
    assert!(remaining > Duration::from_secs(30), "{remaining:?}");
    assert!(remaining <= Duration::from_mins(1), "{remaining:?}");
}

/// The behavior every supporting client shares, in process or over the wire.
async fn exercise_filtered_lookups(client: &dyn DirectoryClient) {
    register(client, "a", ReportedState::Serving).await;
    register(client, "b", ReportedState::Serving).await;
    register(client, "starting", ReportedState::Starting).await;
    register(client, "draining", ReportedState::Draining).await;

    let a_failed = excluding(&["http://a:8080", "http://a:9000"]);
    for _ in 0..3 {
        let rest = client
            .resolve_rest_service_excluding(GEAR, &a_failed)
            .await
            .unwrap();
        let grpc = client
            .resolve_grpc_service_excluding(SERVICE, &a_failed)
            .await
            .unwrap();
        assert_eq!(rest.uri, "http://b:8080");
        assert_eq!(grpc.uri, "http://b:9000");
        assert_keeps_route_cutoff(&rest);
        assert_keeps_route_cutoff(&grpc);
    }

    // No alternative: the starting and draining replicas do not qualify.
    let all_failed = excluding(&[
        "http://a:8080",
        "http://a:9000",
        "http://b:8080",
        "http://b:9000",
    ]);
    for result in [
        client
            .resolve_rest_service_excluding(GEAR, &all_failed)
            .await,
        client
            .resolve_grpc_service_excluding(SERVICE, &all_failed)
            .await,
        client
            .resolve_rest_service_excluding("unknown", &a_failed)
            .await,
    ] {
        let error = result.unwrap_err();
        assert!(error.is::<DirectoryNotFound>(), "{error:?}");
    }

    // Exclusions belong to one lookup. Ordinary discovery still uses both.
    let mut ordinary = Vec::new();
    for _ in 0..2 {
        ordinary.push(client.resolve_rest_service(GEAR).await.unwrap().uri);
    }
    ordinary.sort();
    assert_eq!(ordinary, ["http://a:8080", "http://b:8080"]);
}

#[tokio::test]
async fn filtered_lookups_return_a_serving_alternative_in_process() {
    exercise_filtered_lookups(local(&Arc::new(GearManager::new())).as_ref()).await;

    let replicated = ReplicatedDirectoryClient::new(
        Arc::new(DirectoryReplica::new(Arc::new(GearManager::new()))),
        Arc::new(MemoryDirectoryBackend::default()),
    );
    exercise_filtered_lookups(&replicated).await;
}

#[tokio::test]
async fn filtered_lookups_return_a_serving_alternative_over_the_wire() {
    let service = DirectoryServiceImpl::new(local(&Arc::new(GearManager::new())));
    exercise_filtered_lookups(&connect(service).await).await;
}

/// A service shared between gears is refused by name on the ordinary and the
/// filtered path with the same typed error, and still resolves by scope.
#[tokio::test]
async fn a_scoped_service_needs_a_scope_on_every_path() {
    const CONTRACT: &str = "worker.Svc.v1";
    let claim = |gear: &str| ScopedContract::new(CONTRACT, &format!("gts:{gear}")).unwrap();
    let publishers = ["ecb", "bank"]
        .map(|gear| (gear.to_owned(), vec![format!("gts:{gear}")]))
        .into();
    let policy = Arc::new(
        ScopedContractPolicy::default()
            .with_contract(CONTRACT, Some(SERVICE), &publishers)
            .unwrap(),
    );
    let manager = || {
        let manager = Arc::new(GearManager::new());
        manager.set_scoped_contracts(Arc::clone(&policy));
        manager
    };

    let in_process = local(&manager());
    let replicated: Arc<dyn DirectoryClient> = Arc::new(ReplicatedDirectoryClient::new(
        Arc::new(DirectoryReplica::new(manager())),
        Arc::new(MemoryDirectoryBackend::default().with_scoped_contracts(Arc::clone(&policy))),
    ));
    // The wire client only reads: publishing a scope needs an authenticated peer.
    for store in [&in_process, &replicated] {
        for gear in ["ecb", "bank"] {
            store
                .register_instance(
                    RegisterInstanceInfo::new(gear, Uuid::new_v4().to_string())
                        .with_grpc_services(vec![(
                            SERVICE.to_owned(),
                            ServiceEndpoint::http(gear, 9000),
                        )])
                        .with_labels(claim(gear).labels())
                        .with_reported_state(ReportedState::Serving),
                )
                .await
                .unwrap();
        }
    }
    let service = DirectoryServiceImpl::new(Arc::clone(&in_process)).with_scoped_contracts(policy);
    let remote = connect(service).await;

    let ecb_failed = excluding(&["http://ecb:9000"]);
    let transport = ScopedTransport::Grpc {
        service_name: SERVICE,
    };
    for client in [
        in_process.as_ref(),
        replicated.as_ref(),
        &remote as &dyn DirectoryClient,
    ] {
        for result in [
            client.resolve_grpc_service(SERVICE).await,
            client
                .resolve_grpc_service_excluding(SERVICE, &ecb_failed)
                .await,
        ] {
            let error = result.unwrap_err();
            assert!(error.is::<DirectoryScopeRequired>(), "{error:?}");
        }
        for gear in ["ecb", "bank"] {
            let target = claim(gear).resolve(client, transport).await.unwrap();
            assert_eq!(target.gear, gear);
            assert_eq!(target.endpoint.uri, format!("http://{gear}:9000"));
            assert_keeps_route_cutoff(&target.endpoint);
        }
    }
}

#[tokio::test]
async fn a_stale_registration_is_not_a_filtered_alternative() {
    let manager = Arc::new(GearManager::new());
    manager
        .upsert_record(
            Arc::new(
                GearInstance::new(GEAR, Uuid::new_v4())
                    .with_rest_endpoint(Endpoint::http("stale", 8080))
                    .with_grpc_service(SERVICE, Endpoint::http("stale", 9000))
                    .with_reported_state(RuntimeReportedState::Serving),
            ),
            SystemTime::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
        )
        .unwrap();
    let in_process = local(&manager);
    let remote = connect(DirectoryServiceImpl::new(Arc::clone(&in_process))).await;
    let failed = excluding(&["http://failed:8080", "http://failed:9000"]);

    for client in [in_process.as_ref(), &remote as &dyn DirectoryClient] {
        assert_eq!(
            client.resolve_rest_service(GEAR).await.unwrap().uri,
            "http://stale:8080",
            "an ordinary lookup may still fall back during grace"
        );
        for result in [
            client.resolve_rest_service_excluding(GEAR, &failed).await,
            client
                .resolve_grpc_service_excluding(SERVICE, &failed)
                .await,
        ] {
            assert!(result.unwrap_err().is::<DirectoryNotFound>());
        }
    }
}

#[tokio::test]
async fn a_legacy_server_cannot_satisfy_a_filtered_lookup() {
    let client = connect(LegacyDirectory {
        inner: DirectoryServiceImpl::new(local(&Arc::new(GearManager::new()))),
        false_acknowledgement: false,
    })
    .await;
    register(&client, "a", ReportedState::Serving).await;

    // Even an endpoint that happens to differ is not an acknowledged result.
    for failed in ["http://a:8080", "http://other:8080"] {
        let failed = excluding(&[failed]);
        for result in [
            client.resolve_rest_service_excluding(GEAR, &failed).await,
            client
                .resolve_grpc_service_excluding(SERVICE, &failed)
                .await,
        ] {
            let error = result.unwrap_err();
            assert!(error.is::<DirectoryExclusionsUnsupported>(), "{error:?}");
        }
    }

    // Ordinary discovery against the old server is unaffected.
    assert_eq!(
        client.resolve_rest_service(GEAR).await.unwrap().uri,
        "http://a:8080"
    );
    assert_eq!(
        client.resolve_grpc_service(SERVICE).await.unwrap().uri,
        "http://a:9000"
    );
}

#[tokio::test]
async fn an_acknowledged_but_excluded_endpoint_is_rejected() {
    let client = connect(LegacyDirectory {
        inner: DirectoryServiceImpl::new(local(&Arc::new(GearManager::new()))),
        false_acknowledgement: true,
    })
    .await;
    register(&client, "a", ReportedState::Serving).await;

    let failed = excluding(&["http://a:8080", "http://a:9000"]);
    for (result, resource) in [
        (
            client.resolve_rest_service_excluding(GEAR, &failed).await,
            GEAR,
        ),
        (
            client
                .resolve_grpc_service_excluding(SERVICE, &failed)
                .await,
            SERVICE,
        ),
    ] {
        // Neither "nothing is left" nor "not supported": the server misbehaved.
        let error = result.unwrap_err();
        assert!(!error.is::<DirectoryNotFound>(), "{error:?}");
        assert!(!error.is::<DirectoryExclusionsUnsupported>(), "{error:?}");
        let message = error.to_string();
        assert!(message.contains(resource), "{message}");
        assert!(message.ends_with("is excluded"), "{message}");
    }
}

/// "Could not evaluate" must not read as "there is no alternative": the caller
/// decides on the answer whether its failed request has anywhere else to go.
#[tokio::test]
async fn an_untrusted_clock_is_not_a_missing_alternative() {
    let manager = Arc::new(GearManager::new());
    let in_process = local(&manager);
    register(in_process.as_ref(), "a", ReportedState::Serving).await;
    let remote = connect(DirectoryServiceImpl::new(Arc::clone(&in_process))).await;
    let failed = excluding(&["http://failed:8080", "http://failed:9000"]);

    for client in [in_process.as_ref(), &remote as &dyn DirectoryClient] {
        manager.set_directory_clock_check(Arc::new(|| false));
        for result in [
            client.resolve_rest_service_excluding(GEAR, &failed).await,
            client
                .resolve_grpc_service_excluding(SERVICE, &failed)
                .await,
        ] {
            let error = result.unwrap_err();
            assert!(error.is::<DirectoryUnavailable>(), "{error:?}");
        }
        // By-name lookups keep reporting the hidden instances as not found.
        let ordinary = client.resolve_rest_service(GEAR).await.unwrap_err();
        assert!(ordinary.is::<DirectoryNotFound>(), "{ordinary:?}");

        manager.set_directory_clock_check(Arc::new(|| true));
        let endpoint = client
            .resolve_rest_service_excluding(GEAR, &failed)
            .await
            .unwrap();
        assert_eq!(endpoint.uri, "http://a:8080");
    }
}

#[tokio::test]
async fn only_a_filtered_response_carries_the_acknowledgement() {
    let api = local(&Arc::new(GearManager::new()));
    register(api.as_ref(), "a", ReportedState::Serving).await;
    let service = DirectoryServiceImpl::new(api);

    for (exclude_uris, applied) in [
        (vec![], false),
        (vec!["http://failed:8080".to_owned()], true),
    ] {
        let rest = service
            .resolve_rest_service(Request::new(ResolveRestServiceRequest {
                gear_name: GEAR.to_owned(),
                exclude_uris: exclude_uris.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let grpc = service
            .resolve_grpc_service(Request::new(ResolveGrpcServiceRequest {
                service_name: SERVICE.to_owned(),
                exclude_uris,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(rest.exclusions_applied, applied);
        assert_eq!(grpc.exclusions_applied, applied);
        assert!(rest.route_valid_for_ms.is_some_and(|ms| ms > 0));
        assert!(grpc.route_valid_for_ms.is_some_and(|ms| ms > 0));
    }
}

#[tokio::test]
async fn invalid_exclusions_are_rejected_without_reflecting_them() {
    let service = DirectoryServiceImpl::new(local(&Arc::new(GearManager::new())));
    for exclude_uris in [
        vec!["http://secret-host\r\n".to_owned()],
        vec!["secret-host".to_owned()],
        vec!["http://secret-host:8080".to_owned(); MAX_EXCLUDED_ENDPOINTS + 1],
    ] {
        let rest = service
            .resolve_rest_service(Request::new(ResolveRestServiceRequest {
                gear_name: GEAR.to_owned(),
                exclude_uris: exclude_uris.clone(),
            }))
            .await
            .unwrap_err();
        let grpc = service
            .resolve_grpc_service(Request::new(ResolveGrpcServiceRequest {
                service_name: SERVICE.to_owned(),
                exclude_uris,
            }))
            .await
            .unwrap_err();
        for status in [rest, grpc] {
            assert_eq!(status.code(), tonic::Code::InvalidArgument);
            assert!(!status.message().contains("secret-host"));
        }
    }
}

#[test]
fn a_directory_without_exclusion_support_is_reported_as_unimplemented() {
    let status = lookup_status(&DirectoryExclusionsUnsupported.into());
    assert_eq!(status.code(), tonic::Code::Unimplemented);
}

/// The directory cannot evaluate leases, so the consumer must not conclude that
/// no provider exists. `UNAVAILABLE` is what an older client already treats as
/// a failed lookup.
#[tokio::test]
async fn an_untrusted_clock_reaches_a_scoped_consumer_as_unavailable() {
    let manager = Arc::new(GearManager::new());
    manager.set_directory_clock_check(Arc::new(|| false));
    let service = DirectoryServiceImpl::new(local(&manager));
    let scope = ScopedContract::new("billing.Rates.v1", "gts:ecb").unwrap();

    let status = service
        .list_instances(Request::new(ListInstancesRequest {
            gear_name: String::new(),
            match_labels: scope.labels().into_iter().collect(),
            all_gears: true,
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable);

    let client = connect(service).await;
    let error = scope
        .resolve(&client, ScopedTransport::Rest)
        .await
        .unwrap_err();
    assert!(error.is::<DirectoryUnavailable>(), "{error:#}");

    manager.set_directory_clock_check(Arc::new(|| true));
    let error = scope
        .resolve(&client, ScopedTransport::Rest)
        .await
        .unwrap_err();
    assert!(error.is::<DirectoryNotFound>(), "{error:#}");
}
