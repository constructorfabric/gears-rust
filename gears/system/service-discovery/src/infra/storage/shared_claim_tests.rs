//! Shared claims of scoped gRPC services, over one cache and several replicas.

use super::tests::{CountingCache, MutationGate};
use super::*;
use crate::replica::DirectoryReplica;
use standalone_cluster_plugin::{StandaloneClusterHandle, StandaloneClusterPlugin};
use toolkit::runtime::GearManager;

const SERVICE: &str = "bss.ledger.v1.RateProvider";
const ECB: &str = "ecb";
const BANK: &str = "bank";
const TTL: Duration = Duration::from_secs(30);
const GRACE: Duration = Duration::from_secs(2);

fn start_cache() -> StandaloneClusterHandle {
    StandaloneClusterPlugin::builder()
        .build_and_start()
        .expect("start standalone cache")
}

/// A replica without a scoped-contract policy.
fn plain(cache: Arc<dyn ClusterCacheBackend>) -> CacheDirectoryBackend {
    CacheDirectoryBackend::new(cache, GRACE).expect("linearizable cache")
}

/// A replica that shares [`SERVICE`] between [`ECB`] and [`BANK`].
fn scoped(cache: Arc<dyn ClusterCacheBackend>) -> CacheDirectoryBackend {
    let publishers = [ECB, BANK]
        .map(|gear| (gear.to_owned(), vec![format!("gts:{gear}")]))
        .into();
    let policy = ScopedContractPolicy::default()
        .with_contract("bss.ledger.RateProvider.v1", Some(SERVICE), &publishers)
        .expect("valid policy");
    plain(cache).with_scoped_contracts(Arc::new(policy))
}

async fn register(
    backend: &CacheDirectoryBackend,
    gear: &str,
    id: Uuid,
) -> Result<DirectoryRecord, DirectoryBackendError> {
    let instance = GearInstance::new(gear, id)
        .with_grpc_service(SERVICE, Endpoint::http(gear, 9000))
        .with_rest_endpoint(Endpoint::http(gear, 8080))
        .with_reported_state(ReportedState::Serving);
    backend.test_register(Arc::new(instance), TTL, GRACE).await
}

/// The publishers of [`SERVICE`] that a replica over `backend` lists.
async fn visible(backend: &CacheDirectoryBackend) -> BTreeSet<String> {
    let manager = Arc::new(GearManager::new());
    manager.set_scoped_contracts(Arc::clone(&backend.scoped));
    let started = std::time::Instant::now();
    let records = backend.load_all(GRACE).await.expect("load records");
    DirectoryReplica::new(Arc::clone(&manager)).replace_snapshot(records, started);
    manager
        .all_instances()
        .into_iter()
        .filter(|instance| instance.grpc_services.contains_key(SERVICE))
        .map(|instance| instance.gear.clone())
        .collect()
}

async fn settled(backend: &CacheDirectoryBackend) -> ClaimOwner {
    backend.observe_claim(SERVICE).await.expect("read claim").1
}

fn gears(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn conflict_of(result: Result<DirectoryRecord, DirectoryBackendError>) -> GrpcServiceNameConflict {
    match result {
        Err(DirectoryBackendError::Conflict(conflict)) => conflict,
        Err(error) => panic!("expected an ownership conflict, got {error}"),
        Ok(record) => panic!("{} must not register", record.instance.gear),
    }
}

#[tokio::test]
async fn concurrent_publishers_share_the_service_across_replicas() {
    let plugin = start_cache();
    let (a, b) = (scoped(plugin.cache()), scoped(plugin.cache()));
    let (ecb, bank) = tokio::join!(
        register(&a, ECB, Uuid::new_v4()),
        register(&b, BANK, Uuid::new_v4()),
    );
    ecb.expect("the first publisher registers");
    bank.expect("the second publisher registers");
    for replica in [&a, &b] {
        assert_eq!(visible(replica).await, gears(&[ECB, BANK]));
    }

    // Sharing is limited to the listed gears, and no retry can succeed.
    let denied = register(&a, "other", Uuid::new_v4()).await.unwrap_err();
    let DirectoryBackendError::NotPublisher(denied) = denied else {
        panic!("expected a publisher refusal, got {denied}");
    };
    assert_eq!(
        (denied.service_name.as_str(), denied.gear.as_str()),
        (SERVICE, "other")
    );
    assert_eq!(denied.publishers, [BANK, ECB]);

    // Every other service keeps one owner.
    let ordinary = |gear: &str| {
        Arc::new(
            GearInstance::new(gear, Uuid::new_v4())
                .with_grpc_service("example.Service", Endpoint::http(gear, 9000)),
        )
    };
    a.test_register(ordinary(ECB), TTL, GRACE)
        .await
        .expect("claim an ordinary service");
    let taken = b.test_register(ordinary(BANK), TTL, GRACE).await;
    assert_eq!(conflict_of(taken).owner, ECB);
    plugin.stop().await;
}

#[tokio::test]
async fn publishers_are_removed_and_replaced_independently() {
    let plugin = start_cache();
    let (a, b) = (scoped(plugin.cache()), scoped(plugin.cache()));
    let old = Uuid::new_v4();
    register(&a, ECB, old).await.expect("register ecb");
    register(&b, BANK, Uuid::new_v4())
        .await
        .expect("register bank");

    // A heartbeat on the other replica keeps both endpoints.
    b.test_heartbeat(ECB, old, ReportedState::Serving, TTL, GRACE)
        .await
        .expect("heartbeat")
        .expect("registered lease");
    let records = b.load_all(GRACE).await.expect("load records");
    let ecb = records
        .iter()
        .find(|record| record.instance.gear == ECB)
        .expect("ecb is listed");
    assert_eq!(
        (
            &ecb.instance.grpc_services[SERVICE],
            ecb.instance.rest_endpoint.as_ref(),
        ),
        (&Endpoint::http(ECB, 9000), Some(&Endpoint::http(ECB, 8080))),
    );

    a.test_deregister(ECB, old)
        .await
        .expect("deregister")
        .expect("record existed");
    b.janitor(GRACE).await.expect("run the janitor");
    assert_eq!(visible(&a).await, gears(&[BANK]));
    register(&b, ECB, Uuid::new_v4())
        .await
        .expect("a replacement registers");
    assert_eq!(visible(&a).await, gears(&[ECB, BANK]));
    plugin.stop().await;
}

#[tokio::test]
async fn a_replica_without_the_policy_hides_the_service_and_cannot_take_it() {
    let plugin = start_cache();
    let (with_policy, without) = (scoped(plugin.cache()), plain(plugin.cache()));
    for gear in [ECB, BANK] {
        register(&with_policy, gear, Uuid::new_v4())
            .await
            .expect("register publisher");
    }

    assert_eq!(without.load_all(GRACE).await.expect("load").len(), 2);
    assert_eq!(visible(&without).await, gears(&[]));
    conflict_of(register(&without, "other", Uuid::new_v4()).await);
    without.janitor(GRACE).await.expect("run the janitor");
    assert_eq!(settled(&with_policy).await, ClaimOwner::Shared);
    assert_eq!(visible(&with_policy).await, gears(&[ECB, BANK]));
    plugin.stop().await;
}

/// Dropping the policy is the documented step before a downgrade.
#[tokio::test]
async fn dropping_the_policy_returns_the_service_to_one_owner() {
    let plugin = start_cache();
    let (with_policy, without) = (scoped(plugin.cache()), plain(plugin.cache()));
    let bank = Uuid::new_v4();
    register(&with_policy, ECB, Uuid::new_v4())
        .await
        .expect("register ecb");
    register(&with_policy, BANK, bank)
        .await
        .expect("register bank");

    with_policy
        .test_deregister(BANK, bank)
        .await
        .expect("deregister")
        .expect("record existed");
    without.janitor(GRACE).await.expect("run the janitor");
    assert_eq!(settled(&without).await, ClaimOwner::Gear(ECB.to_owned()));
    assert_eq!(visible(&without).await, gears(&[ECB]));

    // Restoring the policy shares the exclusive claim of a listed gear again.
    with_policy.janitor(GRACE).await.expect("run the janitor");
    register(&with_policy, BANK, Uuid::new_v4())
        .await
        .expect("register bank again");
    assert_eq!(visible(&with_policy).await, gears(&[ECB, BANK]));
    plugin.stop().await;
}

#[tokio::test]
async fn an_unlisted_owner_keeps_the_service_until_it_leaves() {
    let plugin = start_cache();
    let (with_policy, without) = (scoped(plugin.cache()), plain(plugin.cache()));
    let legacy = Uuid::new_v4();
    register(&without, "legacy", legacy)
        .await
        .expect("register the exclusive owner");

    let blocked = conflict_of(register(&with_policy, ECB, Uuid::new_v4()).await);
    assert_eq!(
        (blocked.owner.as_str(), blocked.recoverable),
        ("legacy", true)
    );
    with_policy.janitor(GRACE).await.expect("run the janitor");
    assert_eq!(
        settled(&with_policy).await,
        ClaimOwner::Gear("legacy".to_owned())
    );
    // The read model hides the unlisted owner even while its claim is in force.
    assert_eq!(visible(&with_policy).await, gears(&[]));

    without
        .test_deregister("legacy", legacy)
        .await
        .expect("deregister")
        .expect("record existed");
    register(&with_policy, ECB, Uuid::new_v4())
        .await
        .expect("the service is free");
    assert_eq!(visible(&with_policy).await, gears(&[ECB]));
    plugin.stop().await;
}

/// A replica without the policy takes the claim after a publisher shared it
/// but before the publisher's record is stored. Only one of them may win.
#[tokio::test]
async fn an_exclusive_takeover_fences_an_unfinished_publisher() {
    let plugin = start_cache();
    let id = Uuid::new_v4();
    let gate = MutationGate::any_value(CacheDirectoryBackend::instance_key(ECB, id));
    let mut delayed = CountingCache::new(plugin.cache());
    delayed.gate = Some(Arc::clone(&gate));
    let publisher = scoped(Arc::new(delayed));
    let publishing = tokio::spawn(async move { register(&publisher, ECB, id).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the publisher reaches its metadata write");

    let without = plain(plugin.cache());
    register(&without, "other", Uuid::new_v4())
        .await
        .expect("nothing is published yet");
    gate.resume.notify_one();
    let lost = conflict_of(publishing.await.expect("join the publisher"));
    assert_eq!(lost.owner, "other");
    assert_eq!(visible(&without).await, gears(&["other"]));
    assert_eq!(visible(&scoped(plugin.cache())).await, gears(&[]));
    plugin.stop().await;
}

/// The exclusive owner updates its record through a replica without the policy
/// while another replica shares the claim. The refusal must say why the owner
/// lost the name instead of blaming an unknown gear.
#[tokio::test]
async fn an_exclusive_update_overtaken_by_sharing_names_the_shared_claim() {
    let plugin = start_cache();
    let (with_policy, without) = (scoped(plugin.cache()), plain(plugin.cache()));
    let id = Uuid::new_v4();
    register(&without, ECB, id)
        .await
        .expect("register the exclusive owner");

    let gate = MutationGate::any_value(CacheDirectoryBackend::instance_key(ECB, id));
    let mut delayed = CountingCache::new(plugin.cache());
    delayed.gate = Some(Arc::clone(&gate));
    let updating = plain(Arc::new(delayed));
    let update = tokio::spawn(async move { register(&updating, ECB, id).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the update reaches its metadata write");
    register(&with_policy, BANK, Uuid::new_v4())
        .await
        .expect("a publisher shares the claim");
    gate.resume.notify_one();

    let lost = conflict_of(update.await.expect("join the update"));
    assert_eq!(lost.owner, SHARED_CLAIM_HOLDER);
    assert!(lost.recoverable, "the claim can become exclusive again");
    plugin.stop().await;
}

/// The same, when the claim is shared before the record is written.
#[tokio::test]
async fn a_reservation_superseded_by_sharing_names_the_shared_claim() {
    let plugin = start_cache();
    let (with_policy, without) = (scoped(plugin.cache()), plain(plugin.cache()));
    let id = Uuid::new_v4();
    register(&with_policy, ECB, id)
        .await
        .expect("register a publisher");
    let (stored, ..) = without
        .load_instance(ECB, id)
        .await
        .expect("read the record")
        .expect("the record exists");
    let mut superseded = vec![ClaimReservation {
        key: CacheDirectoryBackend::claim_key(SERVICE),
        owner: ECB.to_owned(),
        pending_version: 1,
        previous_value: Vec::new(),
    }];
    let error = without
        .reserve_instance_claims(&stored, &mut superseded, GRACE)
        .await
        .unwrap_err();
    let DirectoryBackendError::Conflict(lost) = error else {
        panic!("expected an ownership conflict, got {error}");
    };
    assert_eq!(lost.owner, SHARED_CLAIM_HOLDER);
    plugin.stop().await;
}

#[tokio::test]
async fn the_janitor_restores_a_lost_shared_claim() {
    let plugin = start_cache();
    let backend = scoped(plugin.cache());
    for gear in [ECB, BANK] {
        register(&backend, gear, Uuid::new_v4())
            .await
            .expect("register publisher");
    }
    let key = CacheDirectoryBackend::claim_key(SERVICE);
    assert!(plugin.cache().delete(&key).await.expect("lose the claim"));
    assert_eq!(visible(&backend).await, gears(&[]));

    backend.janitor(GRACE).await.expect("run the janitor");
    assert_eq!(settled(&backend).await, ClaimOwner::Shared);
    assert_eq!(visible(&backend).await, gears(&[ECB, BANK]));
    plugin.stop().await;
}

/// The claim format of a replica that predates shared claims.
#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ReleasedClaim {
    Stable {
        #[serde(rename = "owner")]
        _owner: String,
    },
    Pending {
        owner: String,
        previous_owner: Option<String>,
        started_at_ms: u64,
    },
}

/// A released replica reads a shared claim as a reservation by nobody that
/// never expires: it hides the service, refuses to register it and never
/// reclaims it. Exclusive claims keep their exact released format.
#[test]
fn released_replicas_leave_a_shared_claim_alone() {
    let bytes = CacheDirectoryBackend::encode(&StoredClaim::shared()).expect("encode");
    let ReleasedClaim::Pending {
        owner,
        previous_owner,
        started_at_ms,
    } = CacheDirectoryBackend::decode(&bytes).expect("decode as a released replica")
    else {
        panic!("a shared claim must not look settled");
    };
    assert_eq!((owner.as_str(), previous_owner), ("", None));
    let next_century = SystemTime::now() + Duration::from_hours(100 * 365 * 24);
    assert!(!reservation_expired(started_at_ms, next_century).expect("representable time"));

    let released = r#"{"state":"pending","owner":"a","previous_owner":null,"token":"00000000-0000-0000-0000-000000000000","started_at_ms":1}"#;
    let claim: StoredClaim =
        CacheDirectoryBackend::decode(released.as_bytes()).expect("decode a released claim");
    assert!(!claim.is_shared());
    assert_eq!(
        CacheDirectoryBackend::encode(&claim).expect("encode"),
        released.as_bytes()
    );
}
