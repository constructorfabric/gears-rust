use std::num::{NonZeroU32, NonZeroU64};

use event_broker_sdk::{GtsInstanceId, GtsTypeId};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    BatchLimits, BodySpec, ConsumersSpec, EventTypeSpec, PartitionKey, PhaseInfo, PhaseSpec,
    ProducersSpec, RateKind, RateSpec, ReplicaSlot, TopicSpec,
};
use crate::error::LoadgenError;

/// The documented phase file, with fixed ids and times, and its producers and
/// consumers on the one topic it declares.
const EXAMPLE: &str = r#"{
  "run_id": "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c",
  "phase": {"index": 0, "name": "publish", "scenario": "ingest-throughput"},
  "broker_url": "http://eb-standalone-1:8080",
  "consumers_start_at_unix_ns": 1000,
  "start_at_unix_ns": 2000,
  "end_at_unix_ns": 3000,
  "drain_deadline_unix_ns": 4000,
  "quiet_period_ms": 5000,
  "request_timeout_ms": 10000,
  "partition_key": "tenant_id",
  "tenants": ["11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222",
              "33333333-3333-4333-8333-333333333333", "44444444-4444-4444-8444-444444444444"],
  "batch": {"max_size": 100, "max_payload_bytes": 1048576},
  "encoding": "text",
  "topics": [
    {"id": "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
     "event_types": [
       {"id": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~", "shape": "flat",
        "params": {"fields": 10}, "weight": 4, "body": {"distribution": "fixed", "bytes": 512}},
       {"id": "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~", "shape": "empty",
        "params": {}, "weight": 1, "body": null}]}],
  "producers": {"count": 8, "keys": 4, "mode": "stateless", "batch_size": 1,
                "subject_type": "gts.cf.perf.identity.worker.v1~",
                "rate": {"kind": "closed", "events_per_second": null, "profile": null},
                "topics": [0]},
  "consumers": {"groups": 8, "members_per_group": 1, "transport": "multipart", "start": "latest",
                "topics": [0]},
  "prefill": null
}"#;

/// Loads the example after `edit` changes one field of it.
fn load_with(edit: impl FnOnce(&mut Value)) -> Result<PhaseSpec, LoadgenError> {
    let mut value: Value = serde_json::from_str(EXAMPLE).unwrap();
    edit(&mut value);
    PhaseSpec::from_json(&value.to_string())
}

fn refusal(edit: impl FnOnce(&mut Value)) -> String {
    load_with(edit).unwrap_err().to_string()
}

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).unwrap()
}

#[test]
fn the_example_phase_file_loads() {
    let path = std::env::temp_dir().join(format!("eb-perf-loadgen-phase-{}.json", Uuid::new_v4()));
    std::fs::write(&path, EXAMPLE).unwrap();

    let loaded = PhaseSpec::load(&path);
    std::fs::remove_file(&path).unwrap();

    assert_eq!(
        loaded.unwrap(),
        PhaseSpec {
            run_id: uuid("6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c"),
            phase: PhaseInfo {
                index: 0,
                name: "publish".to_owned(),
                scenario: "ingest-throughput".to_owned(),
            },
            broker_url: "http://eb-standalone-1:8080".to_owned(),
            consumers_start_at_unix_ns: 1000,
            start_at_unix_ns: 2000,
            end_at_unix_ns: 3000,
            drain_deadline_unix_ns: 4000,
            quiet_period_ms: 5000,
            request_timeout_ms: 10000,
            partition_key: PartitionKey::TenantId,
            tenants: vec![
                uuid("11111111-1111-4111-8111-111111111111"),
                uuid("22222222-2222-4222-8222-222222222222"),
                uuid("33333333-3333-4333-8333-333333333333"),
                uuid("44444444-4444-4444-8444-444444444444"),
            ],
            batch: BatchLimits {
                max_size: 100,
                max_payload_bytes: 1_048_576,
            },
            encoding: "text".to_owned(),
            topics: vec![TopicSpec {
                id: GtsInstanceId::try_new("gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1")
                    .unwrap(),
                event_types: vec![
                    EventTypeSpec {
                        id: GtsTypeId::new("gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~"),
                        shape: "flat".to_owned(),
                        params: json!({"fields": 10}).as_object().unwrap().clone(),
                        weight: 4,
                        body: Some(BodySpec {
                            distribution: "fixed".to_owned(),
                            bytes: 512,
                        }),
                    },
                    EventTypeSpec {
                        id: GtsTypeId::new("gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~"),
                        shape: "empty".to_owned(),
                        params: serde_json::Map::new(),
                        weight: 1,
                        body: None,
                    },
                ],
            }],
            producers: Some(ProducersSpec {
                count: 8,
                keys: NonZeroU32::new(4).unwrap(),
                mode: "stateless".to_owned(),
                identity: "tenant_wide".to_owned(),
                subject_type: GtsTypeId::new("gts.cf.perf.identity.worker.v1~"),
                batch_size: NonZeroU32::new(1).unwrap(),
                rate: RateSpec {
                    kind: RateKind::Closed,
                    events_per_second: None,
                    profile: None,
                },
                topics: vec![0],
            }),
            consumers: Some(ConsumersSpec {
                groups: 8,
                members_per_group: NonZeroU32::new(1).unwrap(),
                transport: "multipart".to_owned(),
                start: "latest".to_owned(),
                ownership: "entire_tenant".to_owned(),
                topics: vec![0],
            }),
            prefill: None,
        }
    );
}

#[test]
fn a_phase_without_producers_or_consumers_loads() {
    let loaded = load_with(|v| {
        v["producers"] = Value::Null;
        v["consumers"] = Value::Null;
    })
    .unwrap();

    assert_eq!((loaded.producers, loaded.consumers), (None, None));
}

#[test]
fn an_unknown_field_is_refused() {
    let refused =
        PhaseSpec::from_json(r#"{"run_id":"6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c","bogus":1}"#)
            .unwrap_err();

    assert_eq!(
        refused.to_string(),
        "phase file invalid: unknown field `bogus`, expected one of `run_id`, `phase`, \
         `broker_url`, `consumers_start_at_unix_ns`, `start_at_unix_ns`, `end_at_unix_ns`, \
         `drain_deadline_unix_ns`, `quiet_period_ms`, `request_timeout_ms`, `partition_key`, \
         `tenants`, `batch`, `encoding`, `topics`, `producers`, `consumers`, `prefill` \
         at line 1 column 56"
    );
}

#[test]
fn bad_phase_json_keeps_its_pinned_message() {
    let refused =
        PhaseSpec::from_json(r#"{"run_id":"6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c","bogus":1}"#)
            .unwrap_err();

    assert_eq!(
        (refused.to_string(), refused.exit_code()),
        (
            "phase file invalid: unknown field `bogus`, expected one of `run_id`, `phase`, \
             `broker_url`, `consumers_start_at_unix_ns`, `start_at_unix_ns`, `end_at_unix_ns`, \
             `drain_deadline_unix_ns`, `quiet_period_ms`, `request_timeout_ms`, `partition_key`, \
             `tenants`, `batch`, `encoding`, `topics`, `producers`, `consumers`, `prefill` \
             at line 1 column 56"
                .to_owned(),
            2
        )
    );
}

#[test]
fn a_chained_producer_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| v["producers"]["mode"] = json!("chained")),
        "phase producers.mode chained is not supported yet (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn a_rate_profile_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| {
            v["producers"]["rate"]["profile"] = json!([{"at": "10s", "events_per_second": 100}]);
        }),
        "phase producers.rate.profile [{\"at\":\"10s\",\"events_per_second\":100}] is not \
         supported yet (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn an_sse_transport_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| v["consumers"]["transport"] = json!("sse")),
        "phase consumers.transport sse is not supported yet (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn an_earliest_start_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| v["consumers"]["start"] = json!("earliest")),
        "phase consumers.start earliest is not supported yet (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn two_members_per_group_are_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| v["consumers"]["members_per_group"] = json!(2)),
        "phase consumers.members_per_group 2 is not supported yet (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn an_open_shape_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| v["topics"][0]["event_types"][1]["shape"] = json!("open")),
        "phase topics[0].event_types[1].shape open is not supported yet \
         (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn a_uniform_body_distribution_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| {
            v["topics"][0]["event_types"][0]["body"]["distribution"] = json!("uniform");
        }),
        "phase topics[0].event_types[0].body.distribution uniform is not supported yet \
         (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn a_binary_encoding_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| v["encoding"] = json!("binary")),
        "phase encoding binary is not supported yet (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn a_prefill_block_is_refused_until_loadgen_depth_lands() {
    assert_eq!(
        refusal(|v| v["prefill"] = json!({"events": 10})),
        "phase prefill {\"events\":10} is not supported yet (#4356 step 2, loadgen depth)"
    );
}

#[test]
fn a_flat_type_without_a_body_is_refused() {
    assert_eq!(
        refusal(|v| v["topics"][0]["event_types"][0]["body"] = Value::Null),
        "phase file invalid: topics[0].event_types[0] is flat but has no body"
    );
}

#[test]
fn a_flat_type_without_a_field_count_is_refused() {
    let missing = refusal(|v| v["topics"][0]["event_types"][0]["params"] = json!({}));
    let zero = refusal(|v| v["topics"][0]["event_types"][0]["params"] = json!({"fields": 0}));

    assert_eq!(
        (missing.as_str(), zero.as_str()),
        (
            "phase file invalid: topics[0].event_types[0] params.fields must be an integer \
             of at least 1",
            "phase file invalid: topics[0].event_types[0] params.fields must be an integer \
             of at least 1",
        )
    );
}

#[test]
fn a_flat_body_below_its_minimum_is_refused() {
    assert_eq!(
        refusal(|v| v["topics"][0]["event_types"][0]["body"]["bytes"] = json!(93)),
        "phase file invalid: flat body of 93 bytes is below the 94-byte minimum for 10 fields"
    );
    assert!(load_with(|v| v["topics"][0]["event_types"][0]["body"]["bytes"] = json!(94)).is_ok());
}

/// A body of 2^50 bytes cannot be allocated, so a check that built it first would abort.
#[test]
fn a_body_over_max_payload_bytes_is_refused_before_it_is_built() {
    let consumers_only = |bytes: u64| {
        move |v: &mut Value| {
            v["producers"] = Value::Null;
            v["topics"][0]["event_types"][0]["body"]["bytes"] = json!(bytes);
        }
    };

    assert_eq!(
        [
            refusal(|v| v["topics"][0]["event_types"][0]["body"]["bytes"] = json!(1_u64 << 50)),
            refusal(consumers_only(1_048_577)),
        ],
        [
            "phase file invalid: topics[0].event_types[0] body.bytes 1125899906842624 exceeds \
             batch.max_payload_bytes 1048576",
            "phase file invalid: topics[0].event_types[0] body.bytes 1048577 exceeds \
             batch.max_payload_bytes 1048576",
        ]
    );
    assert!(load_with(consumers_only(1_048_576)).is_ok());
}

#[test]
fn a_batch_over_max_payload_bytes_is_refused() {
    let at_limit = load_with(|v| {
        v["producers"]["batch_size"] = json!(16);
        v["batch"]["max_payload_bytes"] = json!(14416);
    });
    let over = refusal(|v| {
        v["producers"]["batch_size"] = json!(16);
        v["batch"]["max_payload_bytes"] = json!(14415);
    });

    assert!(at_limit.is_ok());
    assert_eq!(
        over,
        "phase file invalid: producers.batch_size 16 x largest event 901 bytes = 14416 bytes \
         exceeds batch.max_payload_bytes 14415"
    );
}

#[test]
fn a_batch_size_over_batch_max_size_is_refused() {
    let at_limit = load_with(|v| {
        v["producers"]["batch_size"] = json!(100);
        v["batch"]["max_payload_bytes"] = json!(10_000_000);
    });
    let over = refusal(|v| {
        v["producers"]["batch_size"] = json!(101);
        v["batch"]["max_payload_bytes"] = json!(10_000_000);
    });

    assert!(at_limit.is_ok());
    assert_eq!(
        over,
        "phase file invalid: producers.batch_size 101 exceeds batch.max_size 100"
    );
}

#[test]
fn an_empty_tenant_list_is_refused() {
    assert_eq!(
        refusal(|v| v["tenants"] = json!([])),
        "phase file invalid: tenants is empty"
    );
}

#[test]
fn a_topic_without_event_types_is_refused() {
    assert_eq!(
        refusal(|v| v["topics"][0]["event_types"] = json!([])),
        "phase file invalid: topics[0].event_types is empty"
    );
}

#[test]
fn an_empty_producer_topic_list_is_refused() {
    assert_eq!(
        refusal(|v| v["producers"]["topics"] = json!([])),
        "phase file invalid: producers.topics is empty"
    );
}

#[test]
fn an_empty_consumer_topic_list_is_refused() {
    assert_eq!(
        refusal(|v| v["consumers"]["topics"] = json!([])),
        "phase file invalid: consumers.topics is empty"
    );
}

#[test]
fn a_producer_topic_index_out_of_range_is_refused() {
    assert_eq!(
        refusal(|v| v["producers"]["topics"] = json!([0, 1])),
        "phase file invalid: producers.topics[1] = 1 is out of range for 1 topics"
    );
}

#[test]
fn a_consumer_topic_index_out_of_range_is_refused() {
    assert_eq!(
        refusal(|v| v["consumers"]["topics"] = json!([3])),
        "phase file invalid: consumers.topics[0] = 3 is out of range for 1 topics"
    );
}

#[test]
fn an_open_rate_without_events_per_second_is_refused() {
    let refused = refusal(|v| v["producers"]["rate"]["kind"] = json!("open"));
    let open = load_with(|v| {
        v["producers"]["rate"] = json!({"kind": "open", "events_per_second": 2000});
    })
    .unwrap();

    assert_eq!(
        refused,
        "phase file invalid: producers.rate is open but events_per_second is null"
    );
    assert_eq!(
        open.producers.unwrap().rate,
        RateSpec {
            kind: RateKind::Open,
            events_per_second: NonZeroU64::new(2000),
            profile: None,
        }
    );
}

#[test]
fn producers_and_groups_split_across_replicas_by_index() {
    let owned: Vec<Vec<u32>> = (0..3)
        .map(|replica| ReplicaSlot::new(replica, 3).unwrap().owned(8))
        .collect();

    assert_eq!(owned, vec![vec![0, 3, 6], vec![1, 4, 7], vec![2, 5]]);
}

#[test]
fn a_replica_index_outside_the_replica_count_is_refused() {
    let refusals: Vec<String> = [(3, 3), (0, 0)]
        .into_iter()
        .map(|(replica, replicas)| ReplicaSlot::new(replica, replicas).unwrap_err().to_string())
        .collect();

    assert_eq!(
        refusals,
        vec![
            "--replica 3 must be below --replicas 3".to_owned(),
            "--replica 0 must be below --replicas 0".to_owned(),
        ]
    );
    assert_eq!(ReplicaSlot::new(2, 3).unwrap().owned(3), vec![2]);
}

#[test]
fn producers_identity_and_consumers_ownership_are_read_from_the_phase_file() {
    let loaded = load_with(|v| {
        v["producers"]["identity"] = json!("user_scoped");
        v["consumers"]["ownership"] = json!("only_mine");
    })
    .unwrap();

    assert_eq!(loaded.producers.unwrap().identity, "user_scoped");
    assert_eq!(loaded.consumers.unwrap().ownership, "only_mine");
}

#[test]
fn an_unknown_producers_identity_is_refused() {
    assert_eq!(
        refusal(|v| v["producers"]["identity"] = json!("pinned")),
        "phase file invalid: producers.identity pinned is not one of tenant_wide, user_scoped"
    );
}

#[test]
fn an_unknown_consumers_ownership_is_refused() {
    assert_eq!(
        refusal(|v| v["consumers"]["ownership"] = json!("tenant_subtree")),
        "phase file invalid: consumers.ownership tenant_subtree is not one of entire_tenant, only_mine"
    );
}

#[test]
fn an_only_mine_consumer_phase_without_producers_is_refused() {
    assert_eq!(
        refusal(|v| {
            v["producers"] = Value::Null;
            v["consumers"]["ownership"] = json!("only_mine");
        }),
        "phase file invalid: consumers.ownership only_mine needs a producers block"
    );
}

#[test]
fn an_only_mine_consumer_phase_with_a_tenant_wide_producer_is_refused() {
    assert_eq!(
        refusal(|v| {
            v["producers"]["identity"] = json!("tenant_wide");
            v["consumers"]["ownership"] = json!("only_mine");
        }),
        "phase file invalid: consumers.ownership only_mine needs producers.identity user_scoped"
    );
}
