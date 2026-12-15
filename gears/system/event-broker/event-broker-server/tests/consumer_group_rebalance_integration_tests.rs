//! Full-process integration test for `ConsumerGroupCoordinator`: a topic
//! with 8 partitions, two steady-state subscribers (A, B) each holding 4
//! partitions, then an incremental rollout where a third subscriber (C)
//! JOINs the same group while A and B are both still streaming - the point
//! at which the group briefly has 3 concurrent subscribers. The same
//! authenticated broker and flight-control pair as
//! `standalone_integration_tests.rs` also serves the replacement and scale-down cases.
//!
//! Scope note: this test stops once C's JOIN and the resulting 2-way->3-way
//! rebalance are asserted. It deliberately does NOT go on to have A (or
//! anyone) LEAVE and exercise the forced-recovery re-JOIN path, because
//! tracing the coordinator by hand while writing this surfaced several
//! implementation gaps that would make that path flaky or outright wrong to
//! assert against as-is (not fixed here - flagging for a follow-up):
//! - `stream()`'s delivery loop captures `subscription.assigned` ONCE, when
//!   the stream opens, and never refreshes it from a later `Frame::Topology`
//!   - so a subscriber that loses a partition keeps polling and delivering
//!     it forever. This test's "no extra frame" assertions below are the
//!     direct check for this.
//! - `notify_members` sends the `terminal` control frame but never drops
//!   the member's `topology_tx`/closes the stream afterward, so nothing
//!   server-side actually ends the connection the spec says must close.
//! - A forced-recovery re-JOIN inserts a brand-new member (fresh random
//!   `sub_id`) into the SAME group without the old (terminated) entry being
//!   evicted until its stream disconnects and its `session_timeout` grace
//!   period elapses - so a same-generation "settle without recomputing"
//!   re-JOIN (stream-lifecycle spec's livelock-fencing requirement) isn't
//!   implemented; a recovery re-JOIN just triggers another full rebalance.
//!
//! Every request body sent and response body asserted is inlined or built
//! from a same-file helper that mirrors exactly what was sent/expected (no
//! cross-file body-shaping helper), matching this crate's convention
//! (`standalone_integration_tests.rs`'s module doc).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use event_broker::domain::consumer_group_coordinator::range_split;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{OWNER_SUBJECT, OWNER_TENANT, SseFrameReader, TestServer};

const PARTITION_COUNT: u32 = 8;
const EVENTS_PER_PARTITION: i64 = 10;
const OCCURRED_AT: &str = "2026-01-01T00:00:00Z";

/// Finds a payload value that hashes to `target_partition` under the same
/// formula the server uses (`domain/ingest.rs::partition_for`) - lets the test
/// deterministically target every partition instead of relying on the default
/// tenant pointer landing wherever it lands.
///
/// The value goes in `data.pk`, and the fixture event type points its
/// partition-key trait at `/data/pk`: a publisher cannot choose a partition,
/// so steering one means varying the member the *type* names. That the pointer
/// reaches into the payload is the case a bare field name could not express, so
/// this exercises it end to end as well.
fn steering_value_for(target_partition: i32, partition_count: u32) -> String {
    for i in 0u32..100_000 {
        let key = format!("pk-{i}");
        let hash = toolkit_stable_hash::murmur3_x86_32(key.as_bytes(), 0);
        let partition = (hash & 0x7FFF_FFFF) % partition_count;
        if i32::try_from(partition).expect("partition fits i32") == target_partition {
            return key;
        }
    }
    panic!("no payload value found hashing to partition {target_partition} within search bound");
}

/// Replicates `ConsumerGroupCoordinator`'s own split (imported directly, not
/// reimplemented) against the ACTUAL sorted subscription ids returned by the
/// server, since ids are server-generated and unpredictable ahead of time.
fn expected_split(partition_count: u32, member_ids: &[Uuid]) -> HashMap<Uuid, Vec<i32>> {
    let mut sorted = member_ids.to_vec();
    sorted.sort_unstable();
    let splits = range_split(partition_count, &sorted);
    sorted
        .into_iter()
        .zip(splits)
        .map(|(id, parts)| {
            let mut v: Vec<i32> = parts
                .into_iter()
                .map(|p| i32::try_from(p).expect("partition fits i32"))
                .collect();
            v.sort_unstable();
            (id, v)
        })
        .collect()
}

enum Rebalance {
    Unchanged,
    Loss,
    Terminal,
}

/// Classification per `event-broker-stream-lifecycle`'s "Rebalance is
/// cooperative" requirement: gain (or lose-all) terminates; a pure loss (or
/// version-only bump) does not.
fn classify(old: &[i32], new: &[i32]) -> Rebalance {
    let old_set: HashSet<i32> = old.iter().copied().collect();
    let new_set: HashSet<i32> = new.iter().copied().collect();
    if old_set == new_set {
        Rebalance::Unchanged
    } else if new_set.is_empty() || new_set.difference(&old_set).next().is_some() {
        Rebalance::Terminal
    } else {
        Rebalance::Loss
    }
}

fn position_json(topic: &str, partition: i32) -> Value {
    json!({ "topic": topic, "partition": partition, "offset": 0, "last_examined": 0 })
}

/// A topology frame whose positions report real progress.
///
/// The plain `topology_frame_json` reports `offset: 0`, which is correct only
/// for a session that has not delivered anything yet. The session builds these
/// positions from the read set it actually holds, so a stream that has
/// consumed `at` events on a partition reports `at` - not the `Assignment`'s
/// own `offset`/`last_examined`, which the coordinator sets to 0 and never
/// updates.
fn topology_frame_json_at(topic: &str, version: i64, partitions: &[i32], at: i64) -> Value {
    let mut sorted = partitions.to_vec();
    sorted.sort_unstable();
    json!({
        "kind": "topology",
        "topology_version": version,
        "assigned": sorted
            .iter()
            .map(|p| json!({
                "topic": topic, "partition": *p, "offset": at, "last_examined": at
            }))
            .collect::<Vec<_>>(),
    })
}

fn topology_frame_json(topic: &str, version: i64, partitions: &[i32]) -> Value {
    let mut sorted = partitions.to_vec();
    sorted.sort_unstable();
    json!({
        "kind": "topology",
        "topology_version": version,
        "assigned": sorted.iter().map(|p| position_json(topic, *p)).collect::<Vec<_>>(),
    })
}

/// A terminal frame whose positions report real progress. Same reason as
/// `topology_frame_json_at`: the session builds these now, so they reflect what
/// it actually delivered rather than the assignment's always-zero fields.
fn terminal_frame_json_at(topic: &str, old_partitions: &[i32], at: i64) -> Value {
    let mut sorted = old_partitions.to_vec();
    sorted.sort_unstable();
    json!({
        "kind": "control",
        "code": "terminal",
        "positions": sorted
            .iter()
            .map(|p| json!({
                "topic": topic, "partition": *p, "offset": at, "last_examined": at
            }))
            .collect::<Vec<_>>(),
        "reason": "rebalanced",
    })
}

fn terminal_frame_json(topic: &str, old_partitions: &[i32]) -> Value {
    let mut sorted = old_partitions.to_vec();
    sorted.sort_unstable();
    json!({
        "kind": "control",
        "code": "terminal",
        "positions": sorted.iter().map(|p| position_json(topic, *p)).collect::<Vec<_>>(),
        "reason": "rebalanced",
    })
}

#[allow(clippy::too_many_arguments)]
fn event_frame_json(
    event_id: Uuid,
    event_type: &str,
    tenant_id: Uuid,
    subject: &str,
    subject_type: &str,
    steering: &str,
    partition: i32,
    sequence: i64,
    sequence_time: &Value,
) -> Value {
    json!({
        "kind": "event",
        "payload": {
            "id": event_id,
            "type": event_type,
            "subject_tenant": tenant_id,
            "source": "integration-test",
            "subject": subject,
            "subject_type": subject_type,
            "occurred_at": OCCURRED_AT,
            "trace_parent": null,
            "data": { "pk": steering },
            "partition": partition,
            "sequence": sequence,
            "sequence_time": sequence_time,
        },
    })
}

/// Reads frames off `reader`, skipping heartbeats - the delivery loop's
/// heartbeat cadence is timing-dependent and irrelevant to the frames this
/// test actually cares about. Panics if no non-heartbeat frame arrives within
/// `timeout`.
///
/// `timeout` bounds the whole wait, not each individual read: a single deadline
/// spans every heartbeat skipped, so a steady heartbeat stream can't keep
/// re-arming the clock and turn a never-arriving frame into an indefinite hang
/// (matching `next_meaningful_frame`).
async fn next_non_heartbeat(reader: &mut SseFrameReader, timeout: Duration) -> (String, Value) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (kind, data) = reader.next_frame(remaining).await;
        if kind != "heartbeat" {
            return (kind, data);
        }
    }
}

/// The next non-heartbeat frame within `window`, or `None` if only heartbeats
/// (or nothing) arrive - the non-panicking, heartbeat-skipping counterpart of
/// `next_non_heartbeat`. `window` is a wall-clock bound across any heartbeats
/// inside it, so quiescence detection doesn't depend on the heartbeat cadence.
async fn next_meaningful_frame(
    reader: &mut SseFrameReader,
    window: Duration,
) -> Option<(String, Value)> {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match reader.try_next_frame(remaining).await {
            None => return None,
            Some((kind, _)) if kind == "heartbeat" => {}
            Some(frame) => return Some(frame),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn join(
    server: &TestServer,
    group_id: &str,
    client_agent: &str,
    topic: &str,
    tenant_id: Uuid,
    event_type: &str,
    session_timeout: Option<&str>,
) -> (Uuid, i64, Vec<i32>) {
    let mut body = json!({
        "consumer_group": group_id,
        "client_agent": client_agent,
        "interests": [{ "topic": topic, "subject_tenant": tenant_id, "ownership_filter": "entire_tenant", "types": [event_type] }],
    });
    if let Some(timeout) = session_timeout {
        body["session_timeout"] = json!(timeout);
    }
    let resp = server
        .post("/event-broker/v1/subscriptions")
        .json(&body)
        .send()
        .await
        .expect("join subscription");
    assert_eq!(resp.status(), 201, "join must return 201");
    let body = resp.json::<Value>().await.expect("join body json");
    let id = Uuid::parse_str(body["id"].as_str().expect("id")).expect("id must be a uuid");
    let topology_version = body["topology_version"].as_i64().expect("topology_version");
    let mut assigned: Vec<i32> = body["assigned"]
        .as_array()
        .expect("assigned array")
        .iter()
        .map(|a| i32::try_from(a["partition"].as_i64().expect("partition")).expect("fits i32"))
        .collect();
    assigned.sort_unstable();
    (id, topology_version, assigned)
}

async fn seek_all(
    server: &TestServer,
    sub_id: Uuid,
    topic: &str,
    partitions: &[i32],
    topology_version: i64,
) {
    let resp = server
        .post(&format!("/event-broker/v1/subscriptions/{sub_id}:seek"))
        .json(&json!({
            "topology_version": topology_version,
            "positions": {
                topic: partitions
                    .iter()
                    .map(|p| json!({ "partition": p, "value": "earliest" }))
                    .collect::<Vec<_>>(),
            },
        }))
        .send()
        .await
        .expect("seek");
    assert_eq!(resp.status(), 200, "seek must return 200");
}

async fn open_stream(server: &TestServer, sub_id: Uuid) -> SseFrameReader {
    let resp = server
        .open_stream(&format!(
            "/event-broker/v1/events:sse?subscription={sub_id}"
        ))
        .await;
    assert_eq!(resp.status(), 200, "stream open must return 200");
    SseFrameReader::new(resp)
}

#[allow(clippy::too_many_arguments)]
async fn drain_events(
    reader: &mut SseFrameReader,
    count: usize,
    event_type: &str,
    tenant_id: Uuid,
    subject_type: &str,
    steering: &[String],
    published: &HashMap<i32, HashMap<i64, Uuid>>,
    expected_partitions: &[i32],
) -> HashMap<i32, HashSet<i64>> {
    let mut seen: HashMap<i32, HashSet<i64>> = HashMap::new();
    for _ in 0..count {
        let (kind, data) = next_non_heartbeat(reader, Duration::from_secs(5)).await;
        assert_eq!(
            kind, "event",
            "unexpected frame while draining events: {data}"
        );
        let partition = i32::try_from(data["payload"]["partition"].as_i64().expect("partition"))
            .expect("fits i32");
        assert!(
            expected_partitions.contains(&partition),
            "received an event for partition {partition}, which is outside this subscriber's \
             current assignment {expected_partitions:?} - frame: {data}"
        );
        let sequence = data["payload"]["sequence"].as_i64().expect("sequence");
        let event_id = *published
            .get(&partition)
            .and_then(|by_seq| by_seq.get(&sequence))
            .unwrap_or_else(|| {
                panic!("no published event recorded for partition {partition} sequence {sequence}")
            });
        let sequence_time = data["payload"]["sequence_time"].clone();
        assert_eq!(
            data,
            event_frame_json(
                event_id,
                event_type,
                tenant_id,
                &format!("s-{partition}-{sequence}"),
                subject_type,
                &steering[usize::try_from(partition).expect("fits usize")],
                partition,
                sequence,
                &sequence_time,
            ),
            "event frame body mismatch for partition {partition} sequence {sequence}"
        );
        seen.entry(partition).or_default().insert(sequence);
    }
    seen
}

/// Red by design until the read set follows the assignment.
///
/// This is the regression test for the defect the streaming redesign exists to
/// fix: the read set is cloned into the delivery closure at open and never
/// revisited, so a session keeps reading partitions it no longer owns. It fails
/// on `received an event for partition 0, which is outside this subscriber's
/// current assignment [4, 5, 6, 7]`, which is exactly right - the code is wrong,
/// not the test. Un-ignore it when the session stops reading a lost partition
/// before announcing the loss.
#[tokio::test]
async fn two_subscribers_baseline_then_third_joins_mid_stream() {
    let topic = "gts.cf.core.events.topic.v1~x.eb.t11.rollout.v1";
    let event_type = "gts.cf.core.events.event.v1~x.eb.t11.foo.v1~";
    let subject_type = "gts.x.eb.t11.subject.v1~";

    let server = TestServer::start(vec![
        json!({ "id": topic, "partitions": PARTITION_COUNT, }),
        json!({
            "id": event_type,
            "topic_id": topic,
            "allowed_subject_types": [subject_type],
            // Type admission requires the partition pointer to select a declared member.
            "data_schema": { "type": "object", "properties": { "pk": { "type": "string" } } },
            "partition_key": "/data/pk",
        }),
    ])
    .await;
    let tenant_id = OWNER_TENANT;

    let steering: Vec<String> = (0..i32::try_from(PARTITION_COUNT).expect("fits i32"))
        .map(|p| steering_value_for(p, PARTITION_COUNT))
        .collect();

    let group_resp = server
        .post("/event-broker/v1/consumer-groups")
        .send()
        .await
        .expect("create consumer group");
    assert_eq!(group_resp.status(), 201);
    let group = group_resp.json::<Value>().await.expect("group json");
    let group_id = group["id"].as_str().expect("group id").to_owned();
    assert_eq!(
        group,
        json!({
            "id": group_id,
            "kind": "anonymous",
            "tenant": OWNER_TENANT,
            "owner_principal": OWNER_SUBJECT,
            "description": null,
            "created_at": group["created_at"].as_str().expect("created_at"),
        })
    );

    // --- Phase 1: A joins alone, gets every partition. ---
    let (a_id, a_v1, a_assigned_v1) = join(
        &server,
        &group_id,
        "consumer-a",
        topic,
        tenant_id,
        event_type,
        None,
    )
    .await;
    assert_eq!(a_v1, 1);
    assert_eq!(
        a_assigned_v1,
        (0..i32::try_from(PARTITION_COUNT).expect("fits i32")).collect::<Vec<_>>()
    );
    seek_all(&server, a_id, topic, &a_assigned_v1, a_v1).await;
    let mut a_reader = open_stream(&server, a_id).await;
    let (kind, data) = next_non_heartbeat(&mut a_reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(topic, 1, &a_assigned_v1));

    // --- Phase 2: B joins - steady state, 4/4 split. A must lose down to
    // its half (a 1->2 split can only ever be a pure loss for the sole
    // pre-existing member: it already holds every partition, so nothing new
    // can appear). ---
    let (b_id, b_v, b_assigned_from_join) = join(
        &server,
        &group_id,
        "consumer-b",
        topic,
        tenant_id,
        event_type,
        None,
    )
    .await;
    assert_eq!(b_v, 2);

    let two_way = expected_split(PARTITION_COUNT, &[a_id, b_id]);
    let a_steady = two_way[&a_id].clone();
    let b_steady = two_way[&b_id].clone();
    assert_eq!(a_steady.len(), 4);
    assert_eq!(b_steady.len(), 4);
    assert_eq!(
        b_assigned_from_join, b_steady,
        "B's own JOIN response must match the computed 2-way split"
    );

    let (kind, data) = next_non_heartbeat(&mut a_reader, Duration::from_secs(5)).await;
    assert_eq!(
        kind, "topology",
        "A must receive a non-terminal loss frame, not: {data}"
    );
    assert_eq!(data, topology_frame_json(topic, 2, &a_steady));

    seek_all(&server, b_id, topic, &b_steady, b_v).await;
    let mut b_reader = open_stream(&server, b_id).await;
    let (kind, data) = next_non_heartbeat(&mut b_reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(topic, 2, &b_steady));

    // --- Phase 3: baseline load - 10 events on every one of the 8
    // partitions (80 total), published in a fixed, deterministic order so
    // each partition's server-assigned `sequence` is known ahead of time. ---
    let mut published: HashMap<i32, HashMap<i64, Uuid>> = HashMap::new();
    for seq in 1..=EVENTS_PER_PARTITION {
        for partition in 0..i32::try_from(PARTITION_COUNT).expect("fits i32") {
            let event_id = Uuid::from_u128(
                (u128::try_from(seq).expect("positive sequence") << 32)
                    | u128::try_from(partition).expect("nonnegative partition"),
            );
            let publish_resp = server
                .post("/event-broker/v1/events")
                .json(&json!({
                    "id": event_id,
                    "type": event_type,
                    "subject_tenant": tenant_id,
                    "source": "integration-test",
                    "subject": format!("s-{partition}-{seq}"),
                    "subject_type": subject_type,
                    "data": { "pk": steering[usize::try_from(partition).expect("fits usize")] },
                    "occurred_at": OCCURRED_AT,
                }))
                .send()
                .await
                .expect("publish event");
            assert_eq!(publish_resp.status(), 202);
            published
                .entry(partition)
                .or_default()
                .insert(seq, event_id);
        }
    }

    // Each subscriber must receive EXACTLY its own 4 partitions x 10 events
    // = 40, matching the "each subscriber gets 10 events on each partition"
    // baseline - not the full 80, which is what a stream loop still reading
    // its stale, pre-rebalance assignment would deliver.
    let expected_count = usize::try_from(EVENTS_PER_PARTITION).expect("fits usize") * 4;
    let a_seen = drain_events(
        &mut a_reader,
        expected_count,
        event_type,
        tenant_id,
        subject_type,
        &steering,
        &published,
        &a_steady,
    )
    .await;
    let b_seen = drain_events(
        &mut b_reader,
        expected_count,
        event_type,
        tenant_id,
        subject_type,
        &steering,
        &published,
        &b_steady,
    )
    .await;

    for &p in &a_steady {
        let mut got: Vec<i64> = a_seen
            .get(&p)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        got.sort_unstable();
        assert_eq!(
            (1..=EVENTS_PER_PARTITION).collect::<Vec<_>>(),
            got,
            "gap-free coverage for partition {p} via A"
        );
    }
    for &p in &b_steady {
        let mut got: Vec<i64> = b_seen
            .get(&p)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        got.sort_unstable();
        assert_eq!(
            (1..=EVENTS_PER_PARTITION).collect::<Vec<_>>(),
            got,
            "gap-free coverage for partition {p} via B"
        );
    }

    // Neither subscriber may have anything more waiting - proves the poll
    // loop is bounded to the CURRENT (post-rebalance) assignment, not the
    // wider set captured when the stream first opened.
    assert!(
        a_reader
            .try_next_frame(Duration::from_millis(500))
            .await
            .is_none(),
        "A must not deliver anything beyond its {} assigned partitions {a_steady:?}",
        a_steady.len()
    );
    assert!(
        b_reader
            .try_next_frame(Duration::from_millis(500))
            .await
            .is_none(),
        "B must not deliver anything beyond its {} assigned partitions {b_steady:?}",
        b_steady.len()
    );

    // --- Phase 4: incremental rollout - C joins while A and B are both
    // still open, so for a moment the group has 3 concurrent subscribers.
    // Going from 2 to 3 members can shuffle EITHER pre-existing member's
    // sorted position (the split is keyed on raw subscription-id order, not
    // join order), so either could end up losing (non-terminal topology) or
    // gaining (terminal control) - classify from the actual computed split
    // rather than assuming "existing members only ever lose". ---
    let (c_id, c_v, c_assigned_from_join) = join(
        &server,
        &group_id,
        "consumer-c",
        topic,
        tenant_id,
        event_type,
        None,
    )
    .await;
    assert_eq!(c_v, 3);

    let three_way = expected_split(PARTITION_COUNT, &[a_id, b_id, c_id]);
    assert_eq!(
        c_assigned_from_join, three_way[&c_id],
        "C's own JOIN response must match the computed 3-way split"
    );

    match classify(&a_steady, &three_way[&a_id]) {
        Rebalance::Unchanged => {}
        Rebalance::Loss => {
            let (kind, data) = next_non_heartbeat(&mut a_reader, Duration::from_secs(5)).await;
            assert_eq!(
                kind, "topology",
                "A must receive a non-terminal loss frame, not: {data}"
            );
            assert_eq!(
                data,
                topology_frame_json_at(topic, 3, &three_way[&a_id], EVENTS_PER_PARTITION)
            );
        }
        Rebalance::Terminal => {
            let (kind, data) = next_non_heartbeat(&mut a_reader, Duration::from_secs(5)).await;
            assert_eq!(
                kind, "control",
                "A must receive a terminal control frame, not: {data}"
            );
            assert_eq!(
                data,
                terminal_frame_json_at(topic, &a_steady, EVENTS_PER_PARTITION)
            );
        }
    }
    match classify(&b_steady, &three_way[&b_id]) {
        Rebalance::Unchanged => {}
        Rebalance::Loss => {
            let (kind, data) = next_non_heartbeat(&mut b_reader, Duration::from_secs(5)).await;
            assert_eq!(
                kind, "topology",
                "B must receive a non-terminal loss frame, not: {data}"
            );
            assert_eq!(
                data,
                topology_frame_json_at(topic, 3, &three_way[&b_id], EVENTS_PER_PARTITION)
            );
        }
        Rebalance::Terminal => {
            let (kind, data) = next_non_heartbeat(&mut b_reader, Duration::from_secs(5)).await;
            assert_eq!(
                kind, "control",
                "B must receive a terminal control frame, not: {data}"
            );
            assert_eq!(
                data,
                terminal_frame_json_at(topic, &b_steady, EVENTS_PER_PARTITION)
            );
        }
    }

    seek_all(&server, c_id, topic, &three_way[&c_id], c_v).await;
    let mut c_reader = open_stream(&server, c_id).await;
    let (kind, data) = next_non_heartbeat(&mut c_reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(topic, 3, &three_way[&c_id]));

    drop((a_reader, b_reader, c_reader));
    server.finish().await;
}

#[tokio::test]
async fn a_continuing_subscription_receives_the_latest_version_with_unchanged_partitions() {
    const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
    let topic_a = "gts.cf.core.events.topic.v1~x.eb.t11.streama.v1";
    let topic_b = "gts.cf.core.events.topic.v1~x.eb.t11.streamb.v1";
    let event_a = "gts.cf.core.events.event.v1~x.eb.t11.eventa.v1~";
    let event_b = "gts.cf.core.events.event.v1~x.eb.t11.eventb.v1~";
    let subject_type = "gts.x.eb.t11.subject.v1~";

    // A topic's split depends only on members interested in that topic.
    let server = TestServer::start(vec![
        json!({ "id": topic_a, "partitions": 1 }),
        json!({ "id": topic_b, "partitions": 1 }),
        json!({
            "id": event_a,
            "topic_id": topic_a,
            "allowed_subject_types": [subject_type],
            "data_schema": { "type": "object", "properties": { "pk": { "type": "string" } } },
            "partition_key": "/data/pk",
        }),
        json!({
            "id": event_b,
            "topic_id": topic_b,
            "allowed_subject_types": [subject_type],
            "data_schema": { "type": "object", "properties": { "pk": { "type": "string" } } },
            "partition_key": "/data/pk",
        }),
    ])
    .await;

    let response = server
        .post("/event-broker/v1/consumer-groups")
        .send()
        .await
        .expect("create consumer group");
    assert_eq!(response.status(), 201);
    let group = response.json::<Value>().await.expect("group JSON");
    let group_id = group.get("id").and_then(Value::as_str).expect("group id");
    assert_eq!(
        group,
        json!({
            "id": group_id,
            "kind": "anonymous",
            "tenant": OWNER_TENANT,
            "owner_principal": OWNER_SUBJECT,
            "description": null,
            "created_at": group.get("created_at").and_then(Value::as_str).expect("group creation time"),
        })
    );

    let join = |client_agent, topic, event_type| {
        server
            .post("/event-broker/v1/subscriptions")
            .json(&json!({
                "consumer_group": group_id,
                "client_agent": client_agent,
                "interests": [{
                    "topic": topic,
                    "subject_tenant": OWNER_TENANT,
                    "ownership_filter": "entire_tenant",
                    "types": [event_type],
                }],
            }))
            .send()
    };
    let response = join("consumer-a", topic_a, event_a).await.expect("join A");
    assert_eq!(response.status(), 201);
    let a = response.json::<Value>().await.expect("A's JOIN JSON");
    let a_id: Uuid = a
        .get("id")
        .and_then(Value::as_str)
        .expect("A's subscription id")
        .parse()
        .expect("A's id is a UUID");
    assert_eq!(
        a,
        json!({
            "id": a_id,
            "consumer_group": group_id,
            "client_agent": "consumer-a",
            "interests": [{
                "topic": topic_a,
                "subject_tenant": OWNER_TENANT,
                "types": [event_a],
                "ownership_filter": "entire_tenant",
                "barrier_mode": "respect",
                "filter": null,
                "unmatched_types": [],
            }],
            "assigned": [{"topic": topic_a, "partition": 0}],
            "topology_version": 1,
            "created_at": a.get("created_at").and_then(Value::as_str).expect("A's creation time"),
        })
    );
    seek_all(&server, a_id, topic_a, &[0], 1).await;
    let mut a_reader = open_stream(&server, a_id).await;
    let (kind, opening) = next_non_heartbeat(&mut a_reader, FRAME_TIMEOUT).await;
    assert_eq!(kind, "topology");
    assert_eq!(
        opening,
        json!({
            "kind": "topology",
            "topology_version": 1,
            "assigned": [{"topic": topic_a, "partition": 0, "offset": 0, "last_examined": 0}],
        })
    );
    println!("A {a_id} SSE {kind}: {opening}");

    let response = join("consumer-b", topic_b, event_b).await.expect("join B");
    assert_eq!(response.status(), 201);
    let b = response.json::<Value>().await.expect("B's JOIN JSON");
    let b_id: Uuid = b
        .get("id")
        .and_then(Value::as_str)
        .expect("B's subscription id")
        .parse()
        .expect("B's id is a UUID");
    assert_ne!(a_id, b_id);
    assert_eq!(
        b,
        json!({
            "id": b_id,
            "consumer_group": group_id,
            "client_agent": "consumer-b",
            "interests": [{
                "topic": topic_b,
                "subject_tenant": OWNER_TENANT,
                "types": [event_b],
                "ownership_filter": "entire_tenant",
                "barrier_mode": "respect",
                "filter": null,
                "unmatched_types": [],
            }],
            "assigned": [{"topic": topic_b, "partition": 0}],
            "topology_version": 2,
            "created_at": b.get("created_at").and_then(Value::as_str).expect("B's creation time"),
        })
    );
    println!("B JOIN 201: {b}");
    println!(
        "Waiting up to {} s for topology v2 on A {a_id}'s original SSE stream",
        FRAME_TIMEOUT.as_secs()
    );

    let started = tokio::time::Instant::now();
    let (kind, update) = next_non_heartbeat(&mut a_reader, FRAME_TIMEOUT).await;
    assert_eq!(kind, "topology");
    assert_eq!(
        update,
        json!({
            "kind": "topology",
            "topology_version": 2,
            "assigned": [{"topic": topic_a, "partition": 0, "offset": 0, "last_examined": 0}],
        })
    );
    println!(
        "A {a_id} SSE {kind} after {} ms: {update}",
        started.elapsed().as_millis()
    );

    drop(a_reader);
    server.finish().await;
}

// ---------------------------------------------------------------------------
// Remaining scenarios: rolling replacement and scale-down, each via an
// explicit LEAVE and via a disconnect + `session_timeout` expiry.
//
// Once a member LEAVEs, the coordinator - as traced above - does not settle
// a forced-recovery re-JOIN into the LEAVE's own generation (the
// stream-lifecycle spec's livelock-fencing requirement isn't implemented);
// a recovery re-JOIN just runs another full rebalance, which can itself
// force ANOTHER survivor to recover, and so on. `drive_to_quiescence` below
// reacts to whatever arrives, generation by generation, rather than
// pre-computing a single expected transition - which is the only way to
// assert something concrete without hard-coding an assumption about
// something this coordinator doesn't actually guarantee.
// ---------------------------------------------------------------------------

struct TestFixture {
    server: TestServer,
    group_id: String,
    tenant_id: Uuid,
    topic: String,
    event_type: String,
    subject_type: String,
    steering: Vec<String>,
}

async fn setup(test_tag: &str) -> TestFixture {
    let topic = format!("gts.cf.core.events.topic.v1~x.eb.{test_tag}.rollout.v1");
    let event_type = format!("gts.cf.core.events.event.v1~x.eb.{test_tag}.foo.v1~");
    let subject_type = format!("gts.x.eb.{test_tag}.subject.v1~");
    // A 1s heartbeat bounds when an idle stream detects a dropped connection.
    // The session timeout starts after that detection, before the sweeper reaps it.
    let server = TestServer::start_with_heartbeat(
        vec![
            json!({ "id": topic, "partitions": PARTITION_COUNT, }),
            json!({
                "id": event_type,
                "topic_id": topic,
                "allowed_subject_types": [subject_type],
                // Type admission requires the partition pointer to select a declared member.
                "data_schema": { "type": "object", "properties": { "pk": { "type": "string" } } },
                "partition_key": "/data/pk",
            }),
        ],
        1,
    )
    .await;
    let tenant_id = OWNER_TENANT;
    let steering = (0..i32::try_from(PARTITION_COUNT).expect("fits i32"))
        .map(|p| steering_value_for(p, PARTITION_COUNT))
        .collect();

    let group_resp = server
        .post("/event-broker/v1/consumer-groups")
        .send()
        .await
        .expect("create consumer group");
    assert_eq!(group_resp.status(), 201);
    let group = group_resp.json::<Value>().await.expect("group json");
    let group_id = group["id"].as_str().expect("group id").to_owned();
    assert_eq!(
        group,
        json!({
            "id": group_id,
            "kind": "anonymous",
            "tenant": OWNER_TENANT,
            "owner_principal": OWNER_SUBJECT,
            "description": null,
            "created_at": group["created_at"].as_str().expect("created_at"),
        })
    );

    TestFixture {
        server,
        group_id,
        tenant_id,
        topic,
        event_type,
        subject_type,
        steering,
    }
}

/// A logical group participant. Bundles the CURRENT subscription id/reader
/// together (rather than tracking them as separate variables per
/// participant) because a forced-recovery re-JOIN gives the same logical
/// consumer a brand-new `sub_id` and reader partway through a scenario.
struct Member {
    client_agent: &'static str,
    id: Uuid,
    assigned: Vec<i32>,
    topology_version: i64,
    reader: SseFrameReader,
    /// The `session_timeout` this member joined with - reused verbatim on a
    /// forced-recovery re-JOIN so a member that intentionally used a short
    /// timeout (to be departed-by-disconnect later) doesn't silently revert
    /// to the 30s default the first time some OTHER member's rebalance
    /// forces it through a recovery cycle first.
    session_timeout: Option<&'static str>,
}

async fn join_member(
    f: &TestFixture,
    client_agent: &'static str,
    session_timeout: Option<&'static str>,
) -> Member {
    let (id, topology_version, assigned) = join(
        &f.server,
        &f.group_id,
        client_agent,
        &f.topic,
        f.tenant_id,
        &f.event_type,
        session_timeout,
    )
    .await;
    seek_all(&f.server, id, &f.topic, &assigned, topology_version).await;
    let reader = open_stream(&f.server, id).await;
    Member {
        client_agent,
        id,
        assigned,
        topology_version,
        reader,
        session_timeout,
    }
}

/// Member `id` leaves the group - via an explicit `DELETE` when
/// `via_delete`, or purely by dropping its connection (relying on the
/// `session_timeout` grace-period timer) otherwise. Either way `members` no
/// longer tracks it, and dropping its `Member` (and so its `reader`) closes the
/// client side of the connection. In the timer-based case the server has no
/// proactive disconnect watcher, so it detects this no later than the next
/// heartbeat it fails to write: that drops the stream's `MembershipHandle`,
/// whose `Drop` moves the member to `Disconnected` and starts the
/// `session_timeout` the sweeper then reaps on.
async fn depart(f: &TestFixture, members: &mut Vec<Member>, id: Uuid, via_delete: bool) {
    if via_delete {
        let resp = f
            .server
            .delete(&format!("/event-broker/v1/subscriptions/{id}"))
            .send()
            .await
            .expect("delete subscription");
        assert_eq!(
            resp.status(),
            204,
            "DELETE /subscriptions/{{id}} must return 204"
        );
    }
    members.retain(|m| m.id != id);
}

/// Drains `topology`/`control` frames for the tracked `members` until the group
/// falls quiet - no member emits one for a whole `quiet_window` - re-JOINing (as
/// a well-behaved consumer would) whenever a `terminal` control frame closes a
/// member out.
///
/// Recovery JOINs can advance the group while an earlier snapshot is queued,
/// and intermediate generations can coalesce. Compare each `topology` frame
/// with the member's last observed generation. A newer snapshot retains a
/// nonempty subset of that member's partitions, including the whole set when
/// only the version changes. Terminal positions use the member's recorded
/// assignment. `verify_gap_free_and_final_state` checks the exact final split
/// after quiescence.
async fn drive_to_quiescence(f: &TestFixture, members: &mut Vec<Member>) {
    // Quiescence = no member emits a topology/control frame for a whole
    // `quiet_window`. Heartbeats are ignored, so this is independent of the
    // heartbeat cadence. The window must exceed the worst-case disconnect ->
    // session_timeout -> sweep -> rebalance latency, or it settles before a
    // pending disconnect rebalance lands - the race that flaked `*_via_disconnect`.
    // With the 1s heartbeat that latency is ~3-4s; a fault-injection sweep (a
    // simulated slow disconnect detection) put the break-even right at this
    // window, so 10s is ~2.5-3x the real latency - comfortable headroom for a
    // loaded runner without being so long it drags the suite. Tracked as one
    // group-wide "time since last meaningful frame", so confirming a settled
    // group costs ~one window total regardless of member count; `poll` only sets
    // how often each reader is drained within it.
    let quiet_window = Duration::from_secs(10);
    let poll = Duration::from_millis(500);
    let overall_deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let mut last_meaningful = tokio::time::Instant::now();
    loop {
        if members.is_empty() {
            tokio::time::sleep(poll).await;
        }
        let mut i = 0;
        while i < members.len() {
            let Some((kind, data)) = next_meaningful_frame(&mut members[i].reader, poll).await
            else {
                i += 1;
                continue;
            };
            last_meaningful = tokio::time::Instant::now();
            match kind.as_str() {
                "topology" => {
                    let new_version = data["topology_version"].as_i64().expect("topology_version");
                    let new_assigned: HashSet<i32> = data["assigned"]
                        .as_array()
                        .expect("assigned array")
                        .iter()
                        .map(|a| {
                            i32::try_from(a["partition"].as_i64().expect("partition"))
                                .expect("fits i32")
                        })
                        .collect();
                    let old_assigned: HashSet<i32> = members[i].assigned.iter().copied().collect();
                    assert!(
                        new_version > members[i].topology_version,
                        "{} topology_version must advance ({} -> {new_version})",
                        members[i].client_agent,
                        members[i].topology_version
                    );
                    assert!(
                        !new_assigned.is_empty() && new_assigned.is_subset(&old_assigned),
                        "{} non-terminal topology frame must retain a nonempty subset of its prior \
                         assignment (old={old_assigned:?} new={new_assigned:?}): {data}",
                        members[i].client_agent
                    );
                    let mut new_assigned: Vec<i32> = new_assigned.into_iter().collect();
                    new_assigned.sort_unstable();
                    assert_eq!(
                        data,
                        topology_frame_json(&f.topic, new_version, &new_assigned),
                        "{} topology frame shape mismatch",
                        members[i].client_agent
                    );
                    members[i].assigned = new_assigned;
                    members[i].topology_version = new_version;
                    i += 1;
                }
                "control" => {
                    assert_eq!(
                        data,
                        terminal_frame_json(&f.topic, &members[i].assigned),
                        "{} terminal frame mismatch",
                        members[i].client_agent
                    );
                    let client_agent = members[i].client_agent;
                    let members_session_timeout = members[i].session_timeout;
                    let mut departed = members.remove(i); // closes its connection when dropped
                    // The terminal frame is the stream's last write: drain the
                    // departed member's reader until the stream ends, so the
                    // server's session has ended and the re-JOIN below evicts -
                    // never races - the old member's record (JOIN removes
                    // Disconnected members first; the session drops its
                    // membership handle as it ends the stream). `None` means
                    // the connection closed, or no frame arrived for one
                    // 250 ms window - after a terminal frame both mean the
                    // server session has ended.
                    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        match departed
                            .reader
                            .try_next_frame(Duration::from_millis(250))
                            .await
                        {
                            Some(_) => {}
                            None => break,
                        }
                        assert!(
                            tokio::time::Instant::now() < drain_deadline,
                            "the departed member's stream did not end within 5s"
                        );
                    }
                    drop(departed);
                    let mut recovered = join_member(f, client_agent, members_session_timeout).await;
                    let (kind2, data2) =
                        next_non_heartbeat(&mut recovered.reader, Duration::from_secs(5)).await;
                    assert_eq!(
                        kind2, "topology",
                        "{client_agent}'s recovery JOIN must open with a topology frame"
                    );
                    assert_eq!(
                        data2,
                        topology_frame_json(
                            &f.topic,
                            recovered.topology_version,
                            &recovered.assigned
                        )
                    );
                    members.insert(i, recovered);
                    i += 1;
                }
                other => panic!(
                    "unexpected frame kind '{other}' from {}: {data}",
                    members[i].client_agent
                ),
            }
        }
        // Settled once a whole `quiet_window` has passed with no member emitting
        // anything but heartbeats.
        if tokio::time::Instant::now().duration_since(last_meaningful) >= quiet_window {
            return;
        }
        assert!(
            tokio::time::Instant::now() < overall_deadline,
            "group did not reach quiescence within the time budget"
        );
    }
}

/// Publishes `events_per_partition` events on every partition, drains them
/// from every tracked member (asserting each frame's exact body), asserts
/// gap-free coverage of every partition across whichever member(s) held it,
/// and asserts the exact final `GET /subscriptions/{id}` body for every
/// member still standing.
async fn verify_gap_free_and_final_state(
    f: &TestFixture,
    members: &mut [Member],
    events_per_partition: i64,
) {
    let mut published: HashMap<i32, HashMap<i64, Uuid>> = HashMap::new();
    for seq in 1..=events_per_partition {
        for partition in 0..i32::try_from(PARTITION_COUNT).expect("fits i32") {
            let event_id = Uuid::from_u128(
                (u128::try_from(seq).expect("positive sequence") << 32)
                    | u128::try_from(partition).expect("nonnegative partition"),
            );
            let resp = f
                .server
                .post("/event-broker/v1/events")
                .json(&json!({
                    "id": event_id,
                    "type": f.event_type,
                    "subject_tenant": f.tenant_id,
                    "source": "integration-test",
                    "subject": format!("s-{partition}-{seq}"),
                    "subject_type": f.subject_type,
                    "data": { "pk": f.steering[usize::try_from(partition).expect("fits usize")] },
                    "occurred_at": OCCURRED_AT,
                }))
                .send()
                .await
                .expect("publish event");
            assert_eq!(resp.status(), 202);
            published
                .entry(partition)
                .or_default()
                .insert(seq, event_id);
        }
    }

    let mut union_seen: HashMap<i32, HashSet<i64>> = HashMap::new();
    for m in members.iter_mut() {
        let count = m.assigned.len() * usize::try_from(events_per_partition).expect("fits usize");
        let seen = drain_events(
            &mut m.reader,
            count,
            &f.event_type,
            f.tenant_id,
            &f.subject_type,
            &f.steering,
            &published,
            &m.assigned,
        )
        .await;
        for (partition, seqs) in seen {
            union_seen.entry(partition).or_default().extend(seqs);
        }
    }
    for partition in 0..i32::try_from(PARTITION_COUNT).expect("fits i32") {
        let mut got: Vec<i64> = union_seen
            .get(&partition)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        got.sort_unstable();
        assert_eq!(
            (1..=events_per_partition).collect::<Vec<_>>(),
            got,
            "gap-free coverage for partition {partition}"
        );
    }

    for m in members.iter() {
        let resp = f
            .server
            .get(&format!("/event-broker/v1/subscriptions/{}", m.id))
            .send()
            .await
            .expect("get subscription");
        assert_eq!(resp.status(), 200);
        let body = resp.json::<Value>().await.expect("subscription json");
        let created_at = body["created_at"].clone();
        let mut sorted_assigned = m.assigned.clone();
        sorted_assigned.sort_unstable();
        assert_eq!(
            body,
            json!({
                "id": m.id,
                "consumer_group": f.group_id,
                "client_agent": m.client_agent,
                "interests": [{
                    "topic": f.topic,
                    "subject_tenant": f.tenant_id,
                    "types": [f.event_type],
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "filter": null,
                }],
                "assigned": sorted_assigned
                    .iter()
                    .map(|p| json!({ "topic": f.topic, "partition": p }))
                    .collect::<Vec<_>>(),
                "topology_version": m.topology_version,
                "created_at": created_at,
            }),
            "final subscription state mismatch for {}",
            m.client_agent
        );
    }
}

/// A and B reach 2-way steady state (4/4), asserting both initial frames
/// exactly - the shared starting point for every scenario below.
async fn two_way_steady_state(f: &TestFixture) -> (Member, Member) {
    let mut a = join_member(f, "consumer-a", None).await;
    assert_eq!(a.topology_version, 1);
    assert_eq!(
        a.assigned,
        (0..i32::try_from(PARTITION_COUNT).expect("fits i32")).collect::<Vec<_>>()
    );
    let (kind, data) = next_non_heartbeat(&mut a.reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 1, &a.assigned));

    let (b_id, b_v, b_assigned) = join(
        &f.server,
        &f.group_id,
        "consumer-b",
        &f.topic,
        f.tenant_id,
        &f.event_type,
        None,
    )
    .await;
    assert_eq!(b_v, 2);
    let two_way = expected_split(PARTITION_COUNT, &[a.id, b_id]);
    assert_eq!(
        b_assigned, two_way[&b_id],
        "B's own JOIN response must match the computed 2-way split"
    );

    let (kind, data) = next_non_heartbeat(&mut a.reader, Duration::from_secs(5)).await;
    assert_eq!(
        kind, "topology",
        "A must receive a non-terminal loss frame, not: {data}"
    );
    assert_eq!(data, topology_frame_json(&f.topic, 2, &two_way[&a.id]));
    a.assigned = two_way[&a.id].clone();
    a.topology_version = 2;

    seek_all(&f.server, b_id, &f.topic, &two_way[&b_id], b_v).await;
    let mut b_reader = open_stream(&f.server, b_id).await;
    let (kind, data) = next_non_heartbeat(&mut b_reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 2, &two_way[&b_id]));
    let b = Member {
        client_agent: "consumer-b",
        id: b_id,
        assigned: two_way[&b_id].clone(),
        topology_version: 2,
        reader: b_reader,
        session_timeout: None,
    };

    (a, b)
}

#[tokio::test]
async fn scale_down_via_delete() {
    let f = setup("t12d").await;
    let (a, b) = two_way_steady_state(&f).await;
    let mut members = vec![a, b];

    let b_id = members[1].id;
    depart(&f, &mut members, b_id, true).await; // B leaves explicitly
    drive_to_quiescence(&f, &mut members).await;

    assert_eq!(members.len(), 1, "only the sole survivor must remain");
    assert_eq!(
        members[0].assigned,
        (0..i32::try_from(PARTITION_COUNT).expect("fits i32")).collect::<Vec<_>>(),
        "sole survivor must end up holding every partition"
    );
    verify_gap_free_and_final_state(&f, &mut members, 2).await;
    drop(members);
    f.server.finish().await;
}

#[tokio::test]
async fn scale_down_via_disconnect() {
    let f = setup("t12t").await;
    // The departing member needs a short session_timeout - it never calls
    // DELETE, so the D7 grace-period timer is what evicts it.
    let mut a = join_member(&f, "consumer-a", Some("PT1S")).await;
    assert_eq!(a.topology_version, 1);
    let (kind, data) = next_non_heartbeat(&mut a.reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 1, &a.assigned));

    let (b_id, b_v, b_assigned) = join(
        &f.server,
        &f.group_id,
        "consumer-b",
        &f.topic,
        f.tenant_id,
        &f.event_type,
        None,
    )
    .await;
    assert_eq!(b_v, 2);
    let two_way = expected_split(PARTITION_COUNT, &[a.id, b_id]);
    assert_eq!(b_assigned, two_way[&b_id]);
    let (kind, data) = next_non_heartbeat(&mut a.reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 2, &two_way[&a.id]));
    a.assigned = two_way[&a.id].clone();
    a.topology_version = 2;
    seek_all(&f.server, b_id, &f.topic, &two_way[&b_id], b_v).await;
    let mut b_reader = open_stream(&f.server, b_id).await;
    let (kind, data) = next_non_heartbeat(&mut b_reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 2, &two_way[&b_id]));
    let b = Member {
        client_agent: "consumer-b",
        id: b_id,
        assigned: two_way[&b_id].clone(),
        topology_version: 2,
        reader: b_reader,
        session_timeout: None,
    };

    let mut members = vec![a, b];
    let a_id = members[0].id;
    depart(&f, &mut members, a_id, false).await; // A disconnects, no DELETE
    drive_to_quiescence(&f, &mut members).await;

    assert_eq!(members.len(), 1, "only the sole survivor must remain");
    assert_eq!(members[0].client_agent, "consumer-b");
    assert_eq!(
        members[0].assigned,
        (0..i32::try_from(PARTITION_COUNT).expect("fits i32")).collect::<Vec<_>>(),
        "sole survivor must end up holding every partition"
    );
    verify_gap_free_and_final_state(&f, &mut members, 2).await;
    drop(members);
    f.server.finish().await;
}

#[tokio::test]
async fn rolling_replacement_via_delete() {
    let f = setup("t13d").await;
    let (a, b) = two_way_steady_state(&f).await;
    let mut members = vec![a, b];

    // Incremental rollout: C joins while A and B are both still open - a
    // moment with 3 concurrent subscribers - before A departs.
    let mut c = join_member(&f, "consumer-c", None).await;
    let live_ids: Vec<Uuid> = members
        .iter()
        .map(|m| m.id)
        .chain(std::iter::once(c.id))
        .collect();
    let three_way = expected_split(PARTITION_COUNT, &live_ids);
    assert_eq!(
        c.assigned, three_way[&c.id],
        "C's own JOIN response must match the computed 3-way split"
    );
    assert_eq!(c.topology_version, 3);
    let (kind, data) = next_non_heartbeat(&mut c.reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 3, &c.assigned));
    members.push(c);
    drive_to_quiescence(&f, &mut members).await; // settles A's and B's loss/gain from C joining

    assert_eq!(
        members.len(),
        3,
        "A, B, and C must all still be present after C's JOIN"
    );

    let a_id = members
        .iter()
        .find(|m| m.client_agent == "consumer-a")
        .expect("consumer-a must still be tracked")
        .id;
    depart(&f, &mut members, a_id, true).await; // A leaves explicitly
    drive_to_quiescence(&f, &mut members).await;

    assert_eq!(
        members.len(),
        2,
        "B and C (in whatever generation) must remain after A's departure"
    );
    let mut assigned_union: Vec<i32> = members.iter().flat_map(|m| m.assigned.clone()).collect();
    assigned_union.sort_unstable();
    assert_eq!(
        assigned_union,
        (0..i32::try_from(PARTITION_COUNT).expect("fits i32")).collect::<Vec<_>>(),
        "the two survivors together must hold every partition exactly once"
    );
    verify_gap_free_and_final_state(&f, &mut members, 2).await;
    drop(members);
    f.server.finish().await;
}

#[tokio::test]
async fn rolling_replacement_via_disconnect() {
    let f = setup("t13t").await;
    // A is the one that will depart by disconnect, so it needs a short
    // session_timeout from its very first JOIN.
    let mut a = join_member(&f, "consumer-a", Some("PT1S")).await;
    assert_eq!(a.topology_version, 1);
    let (kind, data) = next_non_heartbeat(&mut a.reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 1, &a.assigned));

    let (b_id, b_v, b_assigned) = join(
        &f.server,
        &f.group_id,
        "consumer-b",
        &f.topic,
        f.tenant_id,
        &f.event_type,
        None,
    )
    .await;
    assert_eq!(b_v, 2);
    let two_way = expected_split(PARTITION_COUNT, &[a.id, b_id]);
    assert_eq!(b_assigned, two_way[&b_id]);
    let (kind, data) = next_non_heartbeat(&mut a.reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 2, &two_way[&a.id]));
    a.assigned = two_way[&a.id].clone();
    a.topology_version = 2;
    seek_all(&f.server, b_id, &f.topic, &two_way[&b_id], b_v).await;
    let mut b_reader = open_stream(&f.server, b_id).await;
    let (kind, data) = next_non_heartbeat(&mut b_reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 2, &two_way[&b_id]));
    let b = Member {
        client_agent: "consumer-b",
        id: b_id,
        assigned: two_way[&b_id].clone(),
        topology_version: 2,
        reader: b_reader,
        session_timeout: None,
    };
    let mut members = vec![a, b];

    let mut c = join_member(&f, "consumer-c", None).await;
    let live_ids: Vec<Uuid> = members
        .iter()
        .map(|m| m.id)
        .chain(std::iter::once(c.id))
        .collect();
    let three_way = expected_split(PARTITION_COUNT, &live_ids);
    assert_eq!(c.assigned, three_way[&c.id]);
    assert_eq!(c.topology_version, 3);
    let (kind, data) = next_non_heartbeat(&mut c.reader, Duration::from_secs(5)).await;
    assert_eq!(kind, "topology");
    assert_eq!(data, topology_frame_json(&f.topic, 3, &c.assigned));
    members.push(c);
    drive_to_quiescence(&f, &mut members).await;
    assert_eq!(members.len(), 3);

    let a_id = members
        .iter()
        .find(|m| m.client_agent == "consumer-a")
        .expect("consumer-a must still be tracked")
        .id;
    depart(&f, &mut members, a_id, false).await; // A disconnects, no DELETE
    drive_to_quiescence(&f, &mut members).await;

    assert_eq!(
        members.len(),
        2,
        "B and C (in whatever generation) must remain after A's departure"
    );
    let mut assigned_union: Vec<i32> = members.iter().flat_map(|m| m.assigned.clone()).collect();
    assigned_union.sort_unstable();
    assert_eq!(
        assigned_union,
        (0..i32::try_from(PARTITION_COUNT).expect("fits i32")).collect::<Vec<_>>(),
        "the two survivors together must hold every partition exactly once"
    );
    verify_gap_free_and_final_state(&f, &mut members, 2).await;
    drop(members);
    f.server.finish().await;
}
