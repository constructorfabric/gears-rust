//! Two reports workers on one database, with the running broker: the second
//! pod joins each tenant's stored consumer group, the broker splits the
//! group's partitions between the two members, and each tenant's requests are
//! handled once, by the pod that holds the request's partition.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
mod common;

use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use serde_json::{Value, json};
use toolkit_gts::gts_id;

use common::{
    Binaries, BrokerCalls, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET,
    POLL_INTERVAL, Policy, ReportsDatabase, Role, RunningBroker, START_BOUND, Service, SseFrames,
    Topology, WORKER_A_SECRET, WORKER_B_SECRET, assert_never_logged, events,
};

/// The bound on each SSE frame.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The bound on the 40 committed lines, counted from the first publish, and
/// on each read of a tenant's 20 results. Two processes on one SQLite file
/// deliver and handle the 40 requests, each in a transaction under the file's
/// write lock: 20 s (locally the 40 lines came 2.3 s to 3.4 s after the first
/// publish over 5 runs). Each tenant's results queue has one partition, which
/// the two pods' results processors share under a lease: a result committed
/// while the other pod's pass holds the lease and has read the queue waits
/// for one of the two processors' next safety-net wake, 5 s, plus 1 s for
/// that pass and its publish; a processor that finds work goes on every 0.5 s
/// without a wake, so a tenant's 40 results take 4 passes of 10, 2 s. 28 s in
/// all, rounded up to 40 s.
const SPLIT_BOUND: Duration = Duration::from_secs(40);

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

/// The line a worker logs for a request whose report it finds stored.
const ALREADY_PROCESSED: &str =
    "report request was already processed; offset committed, nothing published again";

const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");
const REQUESTED: &str =
    gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~");
const READY: &str = gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const COMPLETED: &str =
    gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");
const ACTIVITY_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.activity.v1~");
const CONSUMER_GROUP: &str = gts_id!("gts.cf.core.events.consumer_group.v1~");

/// The client agent of the worker's broker calls and the `source` of its
/// results.
const WORKER_AGENT: &str = "reports-worker";

/// The replica id the harness gives a worker, and the one the second pod
/// gets through its `REPLICA_ID`.
const FIRST_POD: &str = "reports-worker-0";
const SECOND_POD: &str = "reports-worker-1";

/// One tenant of the split: its requester, the worker identity both pods
/// sign in as, its requests in publish order and the partition of its
/// results.
struct Tenant {
    id: &'static str,
    owner: &'static str,
    worker: &'static str,
    /// The last 12 hex digits of each request id (`e6000000-..`) and report
    /// id (`f6000000-..`), and the request's partition: the type's partition
    /// key is `/id`, and each tenant's 20 ids cover all 8 partitions.
    requests: [(u16, u32); 20],
    results_partition: u32,
}

const TENANT_A: Tenant = Tenant {
    id: "a0000000-0000-4000-8000-000000000001",
    owner: "11000000-0000-4000-8000-000000000001",
    worker: "22000000-0000-4000-8000-000000000001",
    requests: [
        (0x001, 1),
        (0x002, 7),
        (0x003, 0),
        (0x004, 6),
        (0x005, 1),
        (0x006, 6),
        (0x007, 6),
        (0x008, 2),
        (0x009, 0),
        (0x00a, 4),
        (0x00c, 2),
        (0x00d, 7),
        (0x00f, 1),
        (0x010, 0),
        (0x012, 4),
        (0x013, 3),
        (0x014, 5),
        (0x015, 2),
        (0x016, 5),
        (0x017, 3),
    ],
    results_partition: 5,
};

const TENANT_B: Tenant = Tenant {
    id: "b0000000-0000-4000-8000-000000000002",
    owner: "11000000-0000-4000-8000-000000000003",
    worker: "22000000-0000-4000-8000-000000000002",
    requests: [
        (0x101, 4),
        (0x102, 2),
        (0x103, 2),
        (0x104, 6),
        (0x105, 0),
        (0x106, 6),
        (0x107, 1),
        (0x108, 7),
        (0x109, 2),
        (0x10a, 1),
        (0x10b, 4),
        (0x10c, 5),
        (0x10d, 7),
        (0x10e, 3),
        (0x10f, 1),
        (0x110, 0),
        (0x111, 5),
        (0x112, 0),
        (0x113, 5),
        (0x119, 3),
    ],
    results_partition: 4,
};

/// Worker 0 joins each tenant's group alone; worker 1 starts on the same file
/// once both groups are stored and joins them as their second member. Each
/// group then has two members holding 4 partitions each, and that split holds
/// until every request is handled. Alice's 20 requests in tenant A and Cara's
/// 20 in tenant B are each handled once, by the pod holding the request's
/// partition, and both pods handle some of each tenant's. Each report row
/// names that pod, and each requester reads each of her results once.
#[tokio::test(flavor = "multi_thread")]
async fn two_worker_pods_split_each_tenants_requests_through_one_stored_group() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let mut second_pod = database.changes();
    second_pod.env.push(("REPLICA_ID", SECOND_POD.to_owned()));
    let calls = BrokerCalls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let cara = idp.token(TestClaims::of(Persona::Cara));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));
    let worker_b = idp.token(TestClaims::of(Persona::WorkerB));

    let mut first = Service::start_with(&topology, Role::Worker, &shared).await;
    let first_a = members_once_joined(&calls, &worker_a, 1).await;
    let first_b = members_once_joined(&calls, &worker_b, 1).await;
    let mut second = Service::start_with(&topology, Role::Worker, &second_pod).await;
    let members_a = members_once_joined(&calls, &worker_a, 2).await;
    let members_b = members_once_joined(&calls, &worker_b, 2).await;

    // Read before any reader group exists: a list holds every group of the
    // caller's tenant, and Alice's and Cara's reader groups are such groups.
    let stored = database
        .read_rows_while_used(
            "SELECT tenant_id, group_id FROM worker_consumer_group ORDER BY tenant_id",
            Vec::new(),
        )
        .await;
    let [row_a, row_b] = stored.as_slice() else {
        panic!("one stored group per tenant: {stored:?}");
    };
    let group_a = row_a["group_id"].as_str().unwrap_or_default();
    let group_b = row_b["group_id"].as_str().unwrap_or_default();
    assert_eq!(
        stored,
        [
            json!({ "tenant_id": TENANT_A.id, "group_id": group_a }),
            json!({ "tenant_id": TENANT_B.id, "group_id": group_b }),
        ]
    );
    for (tenant, token, group) in [
        (&TENANT_A, &worker_a, group_a),
        (&TENANT_B, &worker_b, group_b),
    ] {
        let listed = calls.list_consumer_groups(token).await;
        let created_at = listed
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["items"][0]["created_at"].clone());
        assert_eq!(
            listed,
            (
                StatusCode::OK,
                Some(json!({
                    "items": [{
                        "id": format!("{CONSUMER_GROUP}{group}"),
                        "kind": "anonymous",
                        "tenant": tenant.id,
                        "owner_principal": tenant.worker,
                        "description": null,
                        "created_at": created_at,
                    }],
                    "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
                })),
            )
        );
    }
    let first_ids = [&first_a, &first_b].map(|members| members[0]["id"].clone());
    let held = [
        Split::of(&TENANT_A, group_a, &first_ids[0], &members_a),
        Split::of(&TENANT_B, group_b, &first_ids[1], &members_b),
    ];

    let deadline = tokio::time::Instant::now() + SPLIT_BOUND;
    for (tenant, token) in [(&TENANT_A, &alice), (&TENANT_B, &cara)] {
        for (minute, (suffix, _)) in (0u8..).zip(tenant.requests) {
            let request = request(tenant, suffix, minute);
            let published = calls.publish(token, &request).await;
            assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
        }
    }
    let committed =
        Service::wait_for_events_across([&mut first, &mut second], READY_COMMITTED, 40, deadline)
            .await;
    let after = [
        members_once_joined(&calls, &worker_a, 2).await,
        members_once_joined(&calls, &worker_b, 2).await,
    ];
    assert_eq!(after, [members_a, members_b]);

    let expected = Split::committed_lines(&held, &committed.concat());
    assert_eq!(
        committed.clone().map(by_report),
        [FIRST_POD, SECOND_POD].map(|pod| by_report(
            expected
                .iter()
                .filter(|line| line["replica"] == pod)
                .cloned()
                .collect()
        ))
    );
    for lines in &committed {
        let tenants: Vec<_> = [&TENANT_A, &TENANT_B]
            .iter()
            .map(|tenant| lines.iter().any(|line| line["tenant"] == tenant.id))
            .collect();
        assert_eq!(
            tenants,
            [true, true],
            "each pod handles some of each tenant's"
        );
    }
    for pod in [&first, &second] {
        let lines = pod.output().redacted_lines();
        assert_eq!(events(&lines, ALREADY_PROCESSED), Vec::<Value>::new());
    }

    let reports = database
        .read_rows_while_used("SELECT * FROM reports ORDER BY report_id", Vec::new())
        .await;
    assert_eq!(reports.len(), 40, "{reports:?}");
    // The worker stamps `completed_at` with its clock: read back.
    let expected_rows: Vec<_> = by_report(expected)
        .iter()
        .zip(&reports)
        .map(|(line, row)| {
            let tenant = if line["tenant"] == TENANT_A.id {
                &TENANT_A
            } else {
                &TENANT_B
            };
            json!({
                "report_id": line["report_id"],
                "tenant_id": tenant.id,
                "owner_id": tenant.owner,
                "travel_cents": 12000,
                "meals_cents": 3500,
                "total_cents": 15500,
                "handled_by": line["replica"],
                "completed_at": row["completed_at"],
            })
        })
        .collect();
    assert_eq!(reports, expected_rows);

    for (tenant, token) in [(&TENANT_A, &alice), (&TENANT_B, &cara)] {
        let readies = calls
            .read_tenant_from_earliest(token, tenant.id, READY, "only_mine")
            .await;
        let readies = twenty_events(readies).await;
        let activity = calls
            .read_tenant_from_earliest(token, tenant.id, COMPLETED, "entire_tenant")
            .await;
        let completions = twenty_events(activity).await;
        let mut readies_by_report = readies.clone();
        readies_by_report.sort_by_key(|event| event["payload"]["subject"].to_string());
        assert_eq!(
            readies_by_report,
            Split::ready_events(tenant, &readies_by_report)
        );
        assert_eq!(completions, Split::completed_events(tenant, &completions));
        // The results' partition also holds the requests whose id hashes to
        // it: with theirs, every sequence of the partition comes once.
        let requests = requests_on(tenant.results_partition, &committed.concat());
        let mut sequences: Vec<_> = readies
            .iter()
            .chain(&completions)
            .map(|event| event["payload"]["sequence"].as_u64().unwrap_or_default())
            .chain(requests.iter().copied())
            .collect();
        sequences.sort_unstable();
        assert_eq!(
            sequences,
            (1..).take(40 + requests.len()).collect::<Vec<u64>>(),
            "each result once"
        );
    }
    for output in [first.output(), second.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// One tenant's group as the broker splits it: the partitions the first pod
/// holds and those the second holds.
struct Split<'a> {
    tenant: &'a Tenant,
    first_pod: Vec<u32>,
    second_pod: Vec<u32>,
}

impl<'a> Split<'a> {
    /// Asserts `members`, the tenant's subscriptions newest first, in full:
    /// the second pod's, then the first pod's (`first_id`), both in `group`
    /// at the second topology, holding 4 partitions each and all 8 together.
    fn of(tenant: &'a Tenant, group: &str, first_id: &Value, members: &[Value]) -> Self {
        let [second, first] = members else {
            panic!("two members of tenant {}'s group: {members:?}", tenant.id);
        };
        let partitions = |member: &Value| -> Vec<u32> {
            let assigned = member["assigned"].as_array().cloned().unwrap_or_default();
            let mut partitions: Vec<_> = assigned
                .iter()
                .filter_map(|held| held["partition"].as_u64())
                .filter_map(|partition| u32::try_from(partition).ok())
                .collect();
            partitions.sort_unstable();
            partitions
        };
        let split = Self {
            tenant,
            first_pod: partitions(first),
            second_pod: partitions(second),
        };
        let expected_member = |member: &Value, id: &Value, held: &[u32]| {
            json!({
                "id": id,
                "consumer_group": format!("{CONSUMER_GROUP}{group}"),
                "client_agent": WORKER_AGENT,
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": tenant.id,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [REQUESTED],
                    "filter": null,
                }],
                "assigned": held
                    .iter()
                    .map(|partition| json!({ "topic": TOPIC, "partition": partition }))
                    .collect::<Vec<_>>(),
                "topology_version": 2,
                "created_at": member["created_at"],
            })
        };
        let mut together = [split.first_pod.clone(), split.second_pod.clone()].concat();
        together.sort_unstable();
        assert_eq!(
            (
                members,
                split.first_pod.len(),
                split.second_pod.len(),
                together
            ),
            (
                &[
                    expected_member(second, &second["id"], &split.second_pod),
                    expected_member(first, first_id, &split.first_pod),
                ][..],
                4,
                4,
                (0..8).collect::<Vec<u32>>()
            )
        );
        split
    }

    /// The `"report ready committed"` line of every request, both tenants:
    /// each names the pod holding its partition. A publish is answered 202
    /// once enqueued, before the broker stores and sequences it, so the
    /// sequences need not follow the publish order, and both tenants' results
    /// share the topic's partitions: each line's sequence is read back from
    /// the line `logged` for its report.
    fn committed_lines(splits: &[Split<'_>], logged: &[Value]) -> Vec<Value> {
        let mut lines = Vec::new();
        for split in splits {
            for (suffix, partition) in split.tenant.requests {
                let report = format!("f6000000-0000-4000-8000-{suffix:012x}");
                let sequence = logged
                    .iter()
                    .find(|line| line["report_id"] == report.as_str())
                    .map_or(Value::Null, |line| line["sequence"].clone());
                let replica = if split.first_pod.contains(&partition) {
                    FIRST_POD
                } else {
                    SECOND_POD
                };
                lines.push(json!({
                    "message": READY_COMMITTED,
                    "tenant": split.tenant.id,
                    "owner": split.tenant.owner,
                    "event_type": READY,
                    "sequence": sequence,
                    "report_id": report,
                    "replica": replica,
                }));
            }
        }
        lines
    }

    /// `tenant`'s 20 ready events in report order, each server field read
    /// back from the event at the same place in `read`, sorted by report.
    fn ready_events(tenant: &Tenant, read: &[Value]) -> Vec<Value> {
        let mut suffixes: Vec<_> = tenant.requests.iter().map(|(suffix, _)| *suffix).collect();
        suffixes.sort_unstable();
        suffixes
            .iter()
            .zip(read)
            .map(|(suffix, event)| {
                let report = format!("f6000000-0000-4000-8000-{suffix:012x}");
                let payload = &event["payload"];
                json!({
                    "kind": "event",
                    "payload": {
                        "id": payload["id"],
                        "type": READY,
                        "subject_tenant": tenant.id,
                        "source": WORKER_AGENT,
                        "subject": report,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": tenant.owner,
                        "occurred_at": payload["occurred_at"],
                        "data": { "report_id": report },
                        "partition": tenant.results_partition,
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                })
            })
            .collect()
    }

    /// `tenant`'s 20 completed events, each server field read back from
    /// `read`.
    fn completed_events(tenant: &Tenant, read: &[Value]) -> Vec<Value> {
        read.iter()
            .map(|event| {
                let payload = &event["payload"];
                json!({
                    "kind": "event",
                    "payload": {
                        "id": payload["id"],
                        "type": COMPLETED,
                        "subject_tenant": tenant.id,
                        "source": WORKER_AGENT,
                        "subject": tenant.id,
                        "subject_type": ACTIVITY_SUBJECT_TYPE,
                        "occurred_at": payload["occurred_at"],
                        "data": {},
                        "partition": tenant.results_partition,
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                })
            })
            .collect()
    }
}

/// The requester's request `e6000000-..<suffix>` for the report
/// `f6000000-..<suffix>` in `tenant`, occurred at `10:<minute>`.
fn request(tenant: &Tenant, suffix: u16, minute: u8) -> Value {
    let mut request = BrokerCalls::requested(
        &format!("e6000000-0000-4000-8000-{suffix:012x}"),
        &format!("f6000000-0000-4000-8000-{suffix:012x}"),
        minute,
    );
    request["subject_tenant"] = json!(tenant.id);
    request["subject_owner"] = json!(tenant.owner);
    request
}

/// The subscriptions `token` lists once they are `count`, polled every
/// [`POLL_INTERVAL`] for at most [`START_BOUND`] (the broker notifies no third
/// party of a JOIN, so the test asks): a JOIN stores the member and its
/// group's new split in one step, so a listed member holds its share.
async fn members_once_joined(calls: &BrokerCalls<'_>, token: &str, count: usize) -> Vec<Value> {
    let listed = tokio::time::timeout(START_BOUND, async {
        loop {
            let (status, body) = calls.list_subscriptions(token).await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
            let items = body
                .and_then(|body| body["items"].as_array().cloned())
                .unwrap_or_default();
            if items.len() >= count {
                return items;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await;
    listed.unwrap_or_else(|_| panic!("{count} subscriptions within {START_BOUND:?}"))
}

/// The next 20 events of `frames`, read within [`SPLIT_BOUND`].
async fn twenty_events(mut frames: SseFrames) -> Vec<Value> {
    let read = tokio::time::timeout(SPLIT_BOUND, async {
        let mut read = Vec::new();
        while read.len() < 20 {
            let (kind, event) = frames.next_after_heartbeats(REQUEST_BOUND).await;
            assert_eq!(kind, "event", "{event:?}");
            read.push(event);
        }
        read
    })
    .await;
    read.unwrap_or_else(|_| panic!("20 events within {SPLIT_BOUND:?}"))
}

/// The sequences of the requests of both tenants on `partition`, read from
/// the line `logged` for each one's report.
fn requests_on(partition: u32, logged: &[Value]) -> Vec<u64> {
    [&TENANT_A, &TENANT_B]
        .iter()
        .flat_map(|tenant| tenant.requests)
        .filter(|(_, on)| *on == partition)
        .map(|(suffix, _)| {
            let report = format!("f6000000-0000-4000-8000-{suffix:012x}");
            logged
                .iter()
                .find(|line| line["report_id"] == report.as_str())
                .and_then(|line| line["sequence"].as_u64())
                .unwrap_or_default()
        })
        .collect()
}

/// `lines` sorted by their report id.
fn by_report(mut lines: Vec<Value>) -> Vec<Value> {
    lines.sort_by_key(|line| line["report_id"].to_string());
    lines
}
