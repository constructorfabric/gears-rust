use super::*;

const GEAR: &str = "worker";
const SERVICE: &str = "worker.Svc";

fn excluding(uris: &[&str]) -> EndpointExclusions {
    EndpointExclusions::new(uris.iter().copied()).unwrap()
}

/// Register a replica that offers both transports, REST on 8080 and gRPC on
/// 9000, and report `state` for it (`None` leaves it `Registered`).
fn add(dir: &GearManager, host: &str, state: Option<ReportedState>) -> Uuid {
    let id = Uuid::new_v4();
    dir.register_instance(Arc::new(
        GearInstance::new(GEAR, id)
            .with_rest_endpoint(Endpoint::http(host, 8080))
            .with_grpc_service(SERVICE, Endpoint::http(host, 9000)),
    ))
    .unwrap();
    if state.is_some() {
        assert!(dir.heartbeat(GEAR, id, state));
    }
    id
}

#[test]
fn filtered_picks_rotate_over_alternatives_without_changing_ordinary_rotation() {
    let dir = GearManager::new();
    for host in ["a", "b", "c"] {
        add(&dir, host, Some(ReportedState::Serving));
    }
    let excluded = excluding(&["http://a:8080", "http://a:9000"]);

    let mut rest = HashSet::new();
    let mut grpc = HashSet::new();
    let mut filtered = HashSet::new();
    for _ in 0..3 {
        rest.insert(dir.pick_rest_endpoint_round_robin(GEAR).unwrap().uri);
        grpc.insert(dir.pick_service_round_robin(SERVICE).unwrap().2.uri);
        filtered.insert(
            dir.pick_rest_route_excluding(GEAR, &excluded)
                .unwrap()
                .1
                .uri,
        );
        let (gear, _, endpoint) = dir.pick_service_excluding(SERVICE, &excluded).unwrap();
        assert_eq!(gear, GEAR);
        filtered.insert(endpoint.uri);
    }

    assert_eq!(rest.len(), 3, "each replica is visited once per cycle");
    assert_eq!(grpc.len(), 3, "each replica is visited once per cycle");
    let expected = [
        "http://b:8080",
        "http://c:8080",
        "http://b:9000",
        "http://c:9000",
    ];
    assert_eq!(filtered, expected.map(str::to_owned).into());
}

#[test]
fn filtered_picks_never_fall_back_to_a_non_serving_instance() {
    let grace = Duration::from_secs(30);
    let dir = GearManager::new().with_lease_policy(Duration::from_secs(30), grace);
    let serving = add(&dir, "serving", Some(ReportedState::Serving));
    add(&dir, "starting", None);
    add(&dir, "draining", Some(ReportedState::Draining));
    let stale = add(&dir, "stale", Some(ReportedState::Serving));
    let stale = dir
        .instances_of(GEAR)
        .into_iter()
        .find(|inst| inst.instance_id == stale)
        .unwrap();
    stale.inner.write().lease_expires_at = Instant::now()
        .checked_sub(Duration::from_millis(10))
        .unwrap();
    assert_eq!(stale.state(), InstanceState::Quarantined);

    let unrelated = excluding(&["http://gone:8080"]);
    for _ in 0..4 {
        let (instance, _) = dir.pick_rest_route_excluding(GEAR, &unrelated).unwrap();
        assert_eq!(instance.instance_id, serving);
        let (_, instance, _) = dir.pick_service_excluding(SERVICE, &unrelated).unwrap();
        assert_eq!(instance.instance_id, serving);
    }

    let failed = excluding(&["http://serving:8080", "http://serving:9000"]);
    assert!(dir.pick_rest_route_excluding(GEAR, &failed).is_none());
    assert!(dir.pick_service_excluding(SERVICE, &failed).is_none());

    // An ordinary lookup keeps its fallback when nothing is serving.
    dir.deregister(GEAR, serving);
    assert!(dir.pick_rest_endpoint_round_robin(GEAR).is_some());
    assert!(dir.pick_service_round_robin(SERVICE).is_some());
    assert!(dir.pick_rest_route_excluding(GEAR, &unrelated).is_none());
    assert!(dir.pick_service_excluding(SERVICE, &unrelated).is_none());
}

#[test]
fn a_new_registration_at_a_failed_address_stays_excluded() {
    let dir = GearManager::new();
    let failed = excluding(&["http://a:8080", "http://a:9000"]);
    let old = add(&dir, "a", Some(ReportedState::Serving));
    dir.deregister(GEAR, old);
    add(&dir, "a", Some(ReportedState::Serving));

    assert!(dir.pick_rest_route_excluding(GEAR, &failed).is_none());
    assert!(dir.pick_service_excluding(SERVICE, &failed).is_none());
    assert!(dir.pick_rest_endpoint_round_robin(GEAR).is_some());
}

#[test]
fn a_pinned_service_has_no_alternative_outside_its_owner() {
    let dir = GearManager::new();
    dir.set_grpc_service_owners(HashMap::from([(SERVICE.to_owned(), GEAR.to_owned())]));
    add(&dir, "owner", Some(ReportedState::Serving));
    let foreign = GearInstance::new("squatter", Uuid::new_v4())
        .with_reported_state(ReportedState::Serving)
        .with_grpc_service(SERVICE, Endpoint::http("squatter", 9000));
    assert!(dir.register_instance(Arc::new(foreign)).is_err());

    let (gear, _, _) = dir
        .pick_service_excluding(SERVICE, &excluding(&["http://gone:9000"]))
        .unwrap();
    assert_eq!(gear, GEAR);
    let owner_failed = excluding(&["http://owner:9000"]);
    assert!(dir.pick_service_excluding(SERVICE, &owner_failed).is_none());
}

#[test]
fn filtered_picks_require_a_usable_directory_clock() {
    let dir = GearManager::new();
    add(&dir, "a", Some(ReportedState::Serving));
    let unrelated = excluding(&["http://gone:8080"]);
    assert!(dir.pick_rest_route_excluding(GEAR, &unrelated).is_some());

    dir.set_directory_clock_check(Arc::new(|| false));
    assert!(dir.pick_rest_route_excluding(GEAR, &unrelated).is_none());
    assert!(dir.pick_service_excluding(SERVICE, &unrelated).is_none());
}

#[test]
fn removing_a_gear_clears_its_filtered_rotation() {
    let dir = GearManager::new();
    let id = add(&dir, "a", Some(ReportedState::Serving));
    let unrelated = excluding(&["http://gone:8080"]);
    assert!(dir.pick_rest_route_excluding(GEAR, &unrelated).is_some());
    let key = format!("rest-excluding:{GEAR}");
    assert!(dir.rr_counters.contains_key(&key));

    dir.deregister(GEAR, id);
    assert!(!dir.rr_counters.contains_key(&key));
}

#[test]
fn a_filtered_service_rotation_lasts_until_its_last_advertiser_is_gone() {
    type Removal = fn(&GearManager, Uuid);
    let removals: [(&str, Removal); 4] = [
        ("deregister", |dir, id| dir.deregister(GEAR, id)),
        ("sweep", |dir, _| {
            // Past the default 30 s lease and 30 s grace.
            let removed = dir.sweep_expired(Instant::now() + Duration::from_mins(2));
            assert_eq!(removed.len(), 1);
        }),
        ("replace all", |dir, _| {
            assert!(dir.replace_all(Vec::new(), |_, _| false).is_empty());
        }),
        // The gear stays registered but no longer offers the service.
        ("update", |dir, id| {
            let update = GearInstance::new(GEAR, id).with_rest_endpoint(Endpoint::http("b", 8080));
            let lease_expires_at = SystemTime::now() + Duration::from_secs(30);
            dir.upsert_record(Arc::new(update), lease_expires_at)
                .unwrap();
            assert_eq!(dir.instances_of(GEAR).len(), 1);
        }),
    ];
    let unrelated = excluding(&["http://gone:9000"]);
    let key = format!("grpc-excluding:{SERVICE}");

    for (name, remove_last) in removals {
        let dir = GearManager::new();
        let first = add(&dir, "a", Some(ReportedState::Serving));
        let last = add(&dir, "b", Some(ReportedState::Serving));
        assert!(dir.pick_service_excluding(SERVICE, &unrelated).is_some());

        dir.deregister(GEAR, first);
        assert!(dir.rr_counters.contains_key(&key), "{name}: still offered");
        assert!(dir.pick_service_excluding(SERVICE, &unrelated).is_some());

        remove_last(&dir, last);
        assert!(!dir.rr_counters.contains_key(&key), "{name}: released");
        assert!(dir.pick_service_excluding(SERVICE, &unrelated).is_none());
        assert!(!dir.rr_counters.contains_key(&key), "{name}: not recreated");
    }
}

#[test]
fn a_lookup_overtaken_by_removal_does_not_recreate_the_filtered_rotation() {
    let dir = GearManager::new();
    let id = add(&dir, "a", Some(ReportedState::Serving));
    // The lookup has collected its candidates when the record is removed.
    let candidates = dir.instances_of(GEAR);
    dir.deregister(GEAR, id);

    assert_eq!(dir.next_filtered_index(SERVICE, &candidates), 0);
    assert!(dir.rr_counters.is_empty());
}
