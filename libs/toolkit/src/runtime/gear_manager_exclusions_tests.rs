use super::*;
use tracing_test::traced_test;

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

type Pick = Option<(Arc<GearInstance>, Endpoint)>;

fn pick_rest(dir: &GearManager, excluded: &EndpointExclusions) -> Pick {
    dir.pick_alternative(FilteredTarget::Rest(GEAR), excluded)
}

fn pick_grpc(dir: &GearManager, service_name: &str, excluded: &EndpointExclusions) -> Pick {
    dir.pick_alternative(FilteredTarget::Grpc(service_name), excluded)
}

const TARGETS: [FilteredTarget<'static>; 2] =
    [FilteredTarget::Rest(GEAR), FilteredTarget::Grpc(SERVICE)];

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
        filtered.insert(pick_rest(&dir, &excluded).unwrap().1.uri);
        let (instance, endpoint) = pick_grpc(&dir, SERVICE, &excluded).unwrap();
        assert_eq!(instance.gear, GEAR);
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

/// Callers with different exclusions share a rotation. The other caller must
/// not hold the observed one at the same candidate.
#[test]
fn interleaved_exclusion_sets_do_not_reset_each_other() {
    let without = |hosts: &[&str]| {
        EndpointExclusions::new(
            hosts
                .iter()
                .flat_map(|host| [format!("http://{host}:8080"), format!("http://{host}:9000")]),
        )
        .unwrap()
    };
    // (observed caller, its candidates, the caller in between)
    let cases = [
        (without(&["gone"]), 3, without(&["a", "b"])),
        (without(&["gone"]), 3, without(&["a"])),
        (without(&["a"]), 2, without(&["a", "b"])),
    ];

    for (case, (observed, candidates, other)) in cases.iter().enumerate() {
        for target in TARGETS {
            let dir = GearManager::new();
            for host in ["a", "b", "c"] {
                add(&dir, host, Some(ReportedState::Serving));
            }
            let mut visited = HashSet::new();
            for _ in 0..*candidates {
                visited.insert(dir.pick_alternative(target, observed).unwrap().1.uri);
                assert!(dir.pick_alternative(target, other).is_some());
            }
            assert_eq!(
                visited.len(),
                *candidates,
                "case {case}, {target}: {visited:?}"
            );
        }
    }
}

#[traced_test]
#[test]
fn a_filtered_pick_logs_how_many_instances_it_left_out() {
    let dir = GearManager::new();
    add(&dir, "serving", Some(ReportedState::Serving));
    let unrelated = excluding(&["http://gone:8080"]);
    assert!(pick_rest(&dir, &unrelated).is_some());
    assert!(!logs_contain("left out non-serving"));

    add(&dir, "starting", None);
    add(&dir, "draining", Some(ReportedState::Draining));
    for target in TARGETS {
        assert!(dir.pick_alternative(target, &unrelated).is_some());
    }
    for context in [GEAR, SERVICE] {
        let fields = format!("context=\"{context}\" dropped=2 serving=1");
        logs_assert(|lines| {
            lines
                .iter()
                .any(|line| line.contains("DEBUG") && line.contains(&fields))
                .then_some(())
                .ok_or_else(|| format!("no debug line with {fields}"))
        });
    }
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
        let (instance, _) = pick_rest(&dir, &unrelated).unwrap();
        assert_eq!(instance.instance_id, serving);
        let (instance, _) = pick_grpc(&dir, SERVICE, &unrelated).unwrap();
        assert_eq!(instance.instance_id, serving);
    }

    let failed = excluding(&["http://serving:8080", "http://serving:9000"]);
    assert!(pick_rest(&dir, &failed).is_none());
    assert!(pick_grpc(&dir, SERVICE, &failed).is_none());

    // An ordinary lookup keeps its fallback when nothing is serving.
    dir.deregister(GEAR, serving);
    assert!(dir.pick_rest_endpoint_round_robin(GEAR).is_some());
    assert!(dir.pick_service_round_robin(SERVICE).is_some());
    assert!(pick_rest(&dir, &unrelated).is_none());
    assert!(pick_grpc(&dir, SERVICE, &unrelated).is_none());
}

#[test]
fn a_new_registration_at_a_failed_address_stays_excluded() {
    let dir = GearManager::new();
    let failed = excluding(&["http://a:8080", "http://a:9000"]);
    let old = add(&dir, "a", Some(ReportedState::Serving));
    dir.deregister(GEAR, old);
    add(&dir, "a", Some(ReportedState::Serving));

    assert!(pick_rest(&dir, &failed).is_none());
    assert!(pick_grpc(&dir, SERVICE, &failed).is_none());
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

    let (instance, _) = pick_grpc(&dir, SERVICE, &excluding(&["http://gone:9000"])).unwrap();
    assert_eq!(instance.gear, GEAR);
    let owner_failed = excluding(&["http://owner:9000"]);
    assert!(pick_grpc(&dir, SERVICE, &owner_failed).is_none());
}

#[test]
fn a_scoped_service_is_selected_by_scope_and_never_by_name() {
    use crate::directory::{ScopedContract, ScopedTransport, resolve_instances};

    const CONTRACT: &str = "worker.Svc.v1";
    let dir = GearManager::new();
    let publishers = ["ecb", "bank"]
        .map(|gear| (gear.to_owned(), vec![format!("gts:{gear}")]))
        .into();
    dir.set_scoped_contracts(Arc::new(
        ScopedContractPolicy::default()
            .with_contract(CONTRACT, Some(SERVICE), &publishers)
            .unwrap(),
    ));
    let claim = |gear: &str| ScopedContract::new(CONTRACT, &format!("gts:{gear}")).unwrap();
    let excluded = excluding(&["http://ecb:9000"]);

    // The refusal does not depend on how many providers are registered.
    for gear in ["ecb", "bank"] {
        dir.register_instance(Arc::new(
            GearInstance::new(gear, Uuid::new_v4())
                .with_grpc_service(SERVICE, Endpoint::http(gear, 9000))
                .with_grpc_service(format!("{gear}.Own"), Endpoint::http(gear, 9000))
                .with_labels(claim(gear).labels())
                .with_reported_state(ReportedState::Serving),
        ))
        .unwrap();
        assert!(dir.pick_service_round_robin(SERVICE).is_none());
        assert!(pick_grpc(&dir, SERVICE, &excluded).is_none());
    }

    // Unscoped names of the same instances still resolve on both paths.
    assert!(dir.pick_service_round_robin("bank.Own").is_some());
    assert!(pick_grpc(&dir, "bank.Own", &excluded).is_some());

    let transport = ScopedTransport::Grpc {
        service_name: SERVICE,
    };
    for gear in ["ecb", "bank"] {
        let instances = resolve_instances(&dir, &claim(gear).selector()).unwrap();
        let target = claim(gear).select(instances, transport).unwrap();
        assert_eq!(target.gear, gear);
        assert_eq!(target.endpoint.uri, format!("http://{gear}:9000"));
        assert!(target.endpoint.route_valid_until.is_some());
    }
}

#[traced_test]
#[test]
fn a_filtered_lookup_without_a_usable_clock_is_not_an_empty_result() {
    let dir = GearManager::new();
    add(&dir, "a", Some(ReportedState::Serving));
    let unrelated = excluding(&["http://gone:8080"]);
    let failed = excluding(&["http://a:8080", "http://a:9000"]);
    let resolve = |target, excluded| {
        dir.first_confirmed_alternative(target, || dir.pick_alternative(target, excluded))
    };
    for target in TARGETS {
        assert!(resolve(target, &unrelated).unwrap().is_some());
        assert!(resolve(target, &failed).unwrap().is_none());
    }
    assert!(!logs_contain("could not be evaluated"));

    dir.set_directory_clock_check(Arc::new(|| false));
    for excluded in [&unrelated, &failed] {
        let rest = dir.resolve_rest_route_excluding(GEAR, excluded);
        let grpc = dir.resolve_service_excluding(SERVICE, excluded);
        for error in [rest.unwrap_err(), grpc.unwrap_err()] {
            assert!(error.message.contains("clock"), "{error}");
        }
    }
    // The clock can stay untrusted, so this must not warn on every lookup.
    assert!(!logs_contain("WARN"));
    for target in ["gear worker", "service worker.Svc"] {
        logs_assert(|lines| {
            lines
                .iter()
                .any(|line| line.contains("DEBUG") && line.contains(&format!("target={target} ")))
                .then_some(())
                .ok_or_else(|| format!("no debug line for {target}"))
        });
    }
}

/// The clock can be lost at any point of the lookup, also when the selection
/// came out empty because of it.
#[test]
fn a_clock_lost_during_a_filtered_lookup_makes_it_unavailable() {
    let unrelated = excluding(&["http://gone:8080"]);
    for target in TARGETS {
        for found in [true, false] {
            let dir = GearManager::new();
            add(&dir, "a", Some(ReportedState::Serving));
            let mut picks = 0;
            let error = dir
                .first_confirmed_alternative(target, || {
                    picks += 1;
                    let picked = dir.pick_alternative(target, &unrelated);
                    assert!(picked.is_some());
                    dir.set_directory_clock_check(Arc::new(|| false));
                    picked.filter(|_| found)
                })
                .unwrap_err();
            assert!(error.message.contains("clock"), "{target}: {error}");
            assert_eq!(picks, 1, "{target}: another pick cannot help");
        }
    }
}

#[test]
fn removing_a_gear_clears_its_filtered_rotation() {
    type Removal = fn(&GearManager, Uuid);
    let removals: [(&str, Removal); 2] = [
        ("deregister", |dir, id| dir.deregister(GEAR, id)),
        ("sweep", |dir, _| {
            // Past the default 30 s lease and 30 s grace.
            let removed = dir.sweep_expired(Instant::now() + Duration::from_mins(2));
            assert_eq!(removed.len(), 1);
        }),
    ];
    let unrelated = excluding(&["http://gone:8080"]);
    let key = format!("rest-excluding:{GEAR}");
    for (name, remove) in removals {
        let dir = GearManager::new();
        let id = add(&dir, "a", Some(ReportedState::Serving));
        assert!(pick_rest(&dir, &unrelated).is_some());
        assert!(dir.rr_counters.contains_key(&key), "{name}");

        remove(&dir, id);
        assert!(!dir.rr_counters.contains_key(&key), "{name}");
    }
}

/// A record past its grace window is replaced as a fresh registration, not
/// merged, so its service name leaves the directory here and not in a sweep.
#[test]
fn replacing_a_lapsed_record_releases_the_rotation_of_a_dropped_service() {
    let dir = GearManager::new();
    let id = add(&dir, "a", Some(ReportedState::Serving));
    let unrelated = excluding(&["http://gone:9000"]);
    assert!(pick_grpc(&dir, SERVICE, &unrelated).is_some());
    let key = format!("grpc-excluding:{SERVICE}");
    assert!(dir.rr_counters.contains_key(&key));

    {
        let records = dir.inner.get(GEAR).unwrap();
        let mut lease = records[0].inner.write();
        lease.lease_expires_at = Instant::now()
            .checked_sub(lease.grace + Duration::from_millis(10))
            .unwrap();
    }
    assert!(dir.instances_of(GEAR).is_empty());

    dir.register_instance(Arc::new(
        GearInstance::new(GEAR, id).with_rest_endpoint(Endpoint::http("a", 8080)),
    ))
    .unwrap();
    assert!(dir.instances_of(GEAR)[0].grpc_services.is_empty());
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
        assert!(pick_grpc(&dir, SERVICE, &unrelated).is_some());

        dir.deregister(GEAR, first);
        assert!(dir.rr_counters.contains_key(&key), "{name}: still offered");
        assert!(pick_grpc(&dir, SERVICE, &unrelated).is_some());

        remove_last(&dir, last);
        assert!(!dir.rr_counters.contains_key(&key), "{name}: released");
        assert!(pick_grpc(&dir, SERVICE, &unrelated).is_none());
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

#[test]
fn a_superseded_pick_cannot_use_the_renewed_lease() {
    let dir = GearManager::new();
    let id = add(&dir, "old", Some(ReportedState::Serving));
    let unrelated = excluding(&["http://gone:8080"]);
    let pick = || {
        let (rest, _) = pick_rest(&dir, &unrelated).unwrap();
        let (grpc, _) = pick_grpc(&dir, SERVICE, &unrelated).unwrap();
        (rest, grpc)
    };
    let merge = |instance: GearInstance| dir.register_instance(Arc::new(instance)).unwrap();
    let cutoff = |target: FilteredTarget<'_>, picked: &GearInstance| {
        let endpoint = target.endpoint_of(picked).unwrap();
        dir.confirmed_alternative_cutoff(target, picked, endpoint)
            .unwrap()
    };
    let rest_cutoff = |picked: &GearInstance| cutoff(FilteredTarget::Rest(GEAR), picked);
    let grpc_cutoff = |picked: &GearInstance| cutoff(FilteredTarget::Grpc(SERVICE), picked);

    // A renewal that leaves the endpoints alone keeps the pick usable.
    let (rest, grpc) = pick();
    merge(GearInstance::new(GEAR, id));
    assert_eq!(rest_cutoff(&rest), Some(rest.route_cutoff()));
    assert_eq!(grpc_cutoff(&grpc), Some(grpc.route_cutoff()));

    // The merge moves only REST. The old record sees the renewed lease.
    let before = rest.route_cutoff();
    merge(GearInstance::new(GEAR, id).with_rest_endpoint(Endpoint::http("new", 8080)));
    assert!(rest.route_cutoff() > before);
    assert_eq!(rest_cutoff(&rest), None);
    assert!(grpc_cutoff(&grpc).is_some());

    // The merge moves only gRPC.
    let (rest, grpc) = pick();
    merge(GearInstance::new(GEAR, id).with_grpc_service(SERVICE, Endpoint::http("new", 9000)));
    assert!(rest_cutoff(&rest).is_some());
    assert_eq!(grpc_cutoff(&grpc), None);

    // The endpoints are current, but the instance stopped serving or left.
    let (rest, grpc) = pick();
    assert!(dir.heartbeat(GEAR, id, Some(ReportedState::Draining)));
    assert_eq!((rest_cutoff(&rest), grpc_cutoff(&grpc)), (None, None));
    assert!(dir.heartbeat(GEAR, id, None));
    assert!(rest_cutoff(&rest).is_some());

    // The current record offers neither endpoint any more.
    let bare = GearInstance::new(GEAR, id).with_reported_state(ReportedState::Serving);
    dir.upsert_record(Arc::new(bare), SystemTime::now() + Duration::from_secs(30))
        .unwrap();
    assert_eq!((rest_cutoff(&rest), grpc_cutoff(&grpc)), (None, None));

    dir.deregister(GEAR, id);
    assert_eq!((rest_cutoff(&rest), grpc_cutoff(&grpc)), (None, None));
}

/// Resolve through the real selection and confirmation of `target`, and run
/// `interfere` on every picked instance before it is confirmed.
fn resolve_with_interference(
    dir: &GearManager,
    excluded: &EndpointExclusions,
    target: FilteredTarget<'_>,
    mut interfere: impl FnMut(Uuid),
) -> Result<Option<(Endpoint, Instant)>, DirectoryUnavailable> {
    dir.first_confirmed_alternative(target, || {
        let (instance, endpoint) = dir.pick_alternative(target, excluded)?;
        interfere(instance.instance_id);
        Some((instance, endpoint))
    })
}

fn move_to(dir: &GearManager, id: Uuid, host: &str) {
    dir.register_instance(Arc::new(
        GearInstance::new(GEAR, id)
            .with_rest_endpoint(Endpoint::http(host, 8080))
            .with_grpc_service(SERVICE, Endpoint::http(host, 9000)),
    ))
    .unwrap();
}

#[test]
fn an_invalidated_pick_falls_back_to_the_remaining_alternative() {
    type Change = fn(&GearManager, Uuid);
    let drain: Change = |dir, id| {
        assert!(dir.heartbeat(GEAR, id, Some(ReportedState::Draining)));
    };
    let leave: Change = |dir, id| dir.deregister(GEAR, id);
    let move_to_failed: Change = |dir, id| move_to(dir, id, "a");
    let changes = [drain, leave, move_to_failed];

    let excluded = excluding(&["http://a:8080", "http://a:9000"]);
    for change in changes {
        for (target, port) in TARGETS.into_iter().zip([8080, 9000]) {
            let dir = GearManager::new();
            add(&dir, "a", Some(ReportedState::Serving));
            let alternatives =
                ["b", "c"].map(|host| (add(&dir, host, Some(ReportedState::Serving)), host));

            let mut lost = None;
            let (endpoint, _) = resolve_with_interference(&dir, &excluded, target, |id| {
                if lost.is_none() {
                    lost = Some(id);
                    change(&dir, id);
                }
            })
            .unwrap()
            .unwrap();

            let (_, remaining) = alternatives
                .into_iter()
                .find(|(id, _)| Some(*id) != lost)
                .unwrap();
            assert_eq!(endpoint, Endpoint::http(remaining, port));
            // The extra pick leaves ordinary balancing alone.
            assert!(!dir.rr_counters.contains_key("rest:worker"));
            assert!(!dir.rr_counters.contains_key(SERVICE));
        }
    }
}

#[traced_test]
#[test]
fn a_filtered_lookup_follows_a_moved_pick_but_not_forever() {
    let unrelated = excluding(&["http://gone:8080"]);
    for target in TARGETS {
        let dir = GearManager::new();
        let id = add(&dir, "b0", Some(ReportedState::Serving));

        // The only alternative moves once: its new address is the answer.
        let mut moved = false;
        let (endpoint, _) = resolve_with_interference(&dir, &unrelated, target, |id| {
            if !moved {
                moved = true;
                move_to(&dir, id, "b1");
            }
        })
        .unwrap()
        .unwrap();
        assert!(endpoint.uri.starts_with("http://b1:"));

        // It moves before every confirmation: the lookup gives up, but an
        // alternative exists, so the result is not an empty one.
        let mut picks = 0;
        let error = resolve_with_interference(&dir, &unrelated, target, |id| {
            picks += 1;
            move_to(&dir, id, &format!("c{picks}"));
        })
        .unwrap_err();
        assert!(error.message.contains(&target.to_string()), "{error}");
        assert_eq!(picks, MAX_ALTERNATIVE_PICKS);
        logs_assert(|lines| {
            lines
                .iter()
                .any(|line| line.contains("WARN") && line.contains(&format!("target={target} ")))
                .then_some(())
                .ok_or_else(|| format!("no warning for {target}"))
        });

        // Nothing is left to pick.
        dir.deregister(GEAR, id);
        let resolved = resolve_with_interference(&dir, &unrelated, target, |_| {
            panic!("there is no alternative to pick")
        })
        .unwrap();
        assert!(resolved.is_none());
    }
}
