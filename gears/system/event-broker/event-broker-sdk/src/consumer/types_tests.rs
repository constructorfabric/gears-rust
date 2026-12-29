use crate::sequence::Sequence;
use std::time::Duration;
use toolkit_gts::{GTS_ID_PREFIX, gts_id};

use uuid::Uuid;

use super::*;
use crate::error::EventBrokerError;
use crate::gts::{EventV1, StoredPosition};
use crate::ids::{ConsumerGroupId, EventTypeId};
use gts::{GtsIdPattern, GtsInstanceId};

fn ginst(id: impl AsRef<str>) -> GtsInstanceId {
    GtsInstanceId::try_new(id.as_ref()).expect("valid GTS instance id")
}

fn gpat(id: impl AsRef<str>) -> GtsIdPattern {
    GtsIdPattern::try_new(id.as_ref()).expect("valid GTS pattern")
}

struct NoSecurityContextHandler;

#[async_trait::async_trait]
impl EventHandler<serde_json::Value> for NoSecurityContextHandler {
    async fn handle(
        &self,
        _event: EventV1,
        _delivery: &Delivery,
    ) -> Result<HandlerOutcome, EventBrokerError> {
        Ok(HandlerOutcome::Success)
    }
}

struct NoOffsetDecisionRuntimeListener;

#[async_trait::async_trait]
impl ConsumerRuntimeListener for NoOffsetDecisionRuntimeListener {
    async fn on_consumer_event(
        &self,
        _event: &ConsumerRuntimeEvent,
    ) -> Result<(), EventBrokerError> {
        Ok(())
    }
}

#[test]
fn uuid_identity_newtypes_preserve_uuid_values() {
    let event_type_uuid = Uuid::new_v4();
    let group_uuid = Uuid::new_v4();

    let event_type_id = EventTypeId::new(event_type_uuid);
    let group_id = ConsumerGroupId::new(group_uuid);

    assert_eq!(event_type_id.as_uuid(), event_type_uuid);
    assert_eq!(group_id.as_uuid(), group_uuid);
    assert_eq!(event_type_id.to_string(), event_type_uuid.to_string());
    assert_eq!(group_id.to_string(), group_uuid.to_string());
}

#[test]
fn handler_signature_has_no_security_context_parameter() {
    fn assert_handler<T: EventHandler<serde_json::Value>>() {}

    assert_handler::<NoSecurityContextHandler>();
}

#[test]
fn runtime_listener_signature_has_no_offset_decision_return() {
    fn assert_listener<T: ConsumerRuntimeListener>() {}

    assert_listener::<NoOffsetDecisionRuntimeListener>();
}

fn stamped_event(offset: i64) -> EventV1 {
    EventV1::builder_for(
        gts::GtsTypeId::new(gts_id!(
            "cf.core.events.event.v1~example.orders.order_created.x.v1~"
        )),
        serde_json::json!({ "order_id": "order-1" }),
    )
    .id(Uuid::from_u128(u128::try_from(offset).unwrap()))
    .subject_tenant(Uuid::nil())
    .subject("order-1")
    .subject_type_of(gts::GtsTypeId::new("gts.x.eb.test.subject.v1~"))
    .occurred_at("2026-01-02T03:04:05Z".parse().unwrap())
    .build()
    .unwrap()
    .stamp_position(StoredPosition {
        partition: 3,
        sequence: Sequence::assigned(offset),
        sequence_time: "2026-01-02T03:04:06Z".parse().unwrap(),
    })
}

#[test]
fn dead_letter_record_exposes_context_fields_for_diagnosis_and_replay() {
    let consumer_group = ConsumerGroupId::new(Uuid::from_u128(0x7e57_0001));
    let topic = gts_id!("cf.core.events.topic.v1~example.orders.x.x.v1");
    let raw = stamped_event(42);
    let delivery = Delivery::new(ginst(topic), 3, 1);

    let record = crate::dlq::DeadLetterRecord::builder(&raw, &delivery, "schema mismatch")
        .consumer_group(consumer_group)
        .attempts(2)
        .build();

    assert_eq!(record.consumer_group, Some(consumer_group));
    assert_eq!(record.topic, topic);
    assert_eq!(record.partition, 3);
    assert_eq!(record.offset, Sequence::assigned(42));
    assert_eq!(record.payload, serde_json::json!({ "order_id": "order-1" }));
    assert_eq!(record.reason, "schema mismatch");
    assert_eq!(record.attempts, Some(2));
}

/// Payloads may carry personal or secret data, so a batch prints its length only.
#[test]
fn an_event_batch_prints_its_length_not_its_events() {
    let events = vec![stamped_event(10), stamped_event(11)];
    let batch = EventBatch::new(&events);

    assert_eq!(format!("{batch:?}"), "EventBatch { len: 2 }");
}

#[test]
fn a_delivery_reads_back_its_topic_partition_and_attempts() {
    let topic = ginst(gts_id!("cf.core.events.topic.v1~example.orders.x.x.v1"));

    let delivery = Delivery::new(topic.clone(), 7, 3);

    assert_eq!(delivery.topic(), &topic);
    assert_eq!(delivery.partition(), 7);
    assert_eq!(delivery.attempts(), 3);
}

#[test]
fn consumer_group_ref_converts_from_resolved_id() {
    let group_id = ConsumerGroupId::new(Uuid::new_v4());

    assert_eq!(
        ConsumerGroupRef::from(group_id),
        ConsumerGroupRef::Id(group_id)
    );
}

#[test]
fn subscription_interest_builder_keeps_types_and_filter_per_topic() {
    let interest = SubscriptionInterest::builder()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .types([
            gpat(gts_id!(
                "cf.core.events.event.v1~example.orders.order_created.x.v1~"
            )),
            gpat(format!(
                "{GTS_ID_PREFIX}cf.core.events.event.v1~example.orders.*"
            )),
        ])
        .filter(SubscriptionFilterRef::cel("tenant_id == $tenant_id"))
        .build()
        .expect("interest should be valid");

    assert_eq!(
        interest.topic,
        gts_id!("cf.core.events.topic.v1~example.orders.x.x.v1")
    );
    assert_eq!(interest.event_types.len(), 2);
    assert_eq!(
        interest.filter,
        Some(SubscriptionFilterRef::cel("tenant_id == $tenant_id"))
    );
}

#[test]
fn subscription_interest_builder_rejects_missing_required_fields() {
    let missing_topic = SubscriptionInterest::builder()
        .types([gpat(format!(
            "{GTS_ID_PREFIX}cf.core.events.event.v1~example.orders.*"
        ))])
        .build()
        .expect_err("topic is required");
    assert!(matches!(
        missing_topic,
        EventBrokerError::InvalidConsumerOptions { .. }
    ));

    let missing_types = SubscriptionInterest::builder()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .build()
        .expect_err("event types are required");
    assert!(matches!(
        missing_types,
        EventBrokerError::InvalidConsumerOptions { .. }
    ));
}

#[test]
fn cel_filter_uses_broker_filter_engine_ref() {
    let filter = SubscriptionFilterRef::cel("event.data.amount > 100");

    assert_eq!(filter.expression, "event.data.amount > 100");
    assert_eq!(
        filter.engine.as_ref(),
        gts_id!("cf.core.events.filter.v1~cf.core.expression.cel.v1")
    );
}

#[test]
fn consumer_profiles_are_distinct_operating_modes() {
    let default = ConsumerProfile::default_profile();
    let low_latency = ConsumerProfile::low_latency();
    let high_throughput = ConsumerProfile::high_throughput();
    let replay = ConsumerProfile::replay();
    let relaxed = ConsumerProfile::relaxed();

    assert_eq!(default.batching.max_events, 1);
    assert_eq!(low_latency.batching.max_wait, Duration::from_millis(0));
    assert!(low_latency.slow_detection.handler_latency < default.slow_detection.handler_latency);

    assert!(high_throughput.batching.max_events > default.batching.max_events);
    assert!(high_throughput.buffering.partition_capacity > default.buffering.partition_capacity);

    assert!(replay.batching.max_events > high_throughput.batching.max_events);
    assert!(replay.slow_detection.handler_latency > high_throughput.slow_detection.handler_latency);

    assert!(relaxed.listener.channel_capacity < default.listener.channel_capacity);
    assert!(relaxed.retry.base_delay > default.retry.base_delay);
}

#[test]
fn consumer_profile_default_matches_named_default_profile() {
    assert_eq!(
        ConsumerProfile::default(),
        ConsumerProfile::default_profile()
    );
}

#[test]
fn consumer_settings_resolve_explicit_override_over_profile() {
    let profile = ConsumerProfile::high_throughput();
    let override_batching = ConsumerBatching {
        max_events: 7,
        max_wait: Duration::from_millis(25),
    };

    let settings = ConsumerSettings::resolve(
        profile.clone(),
        ConsumerSettingsOverrides {
            batching: Some(override_batching),
            ..ConsumerSettingsOverrides::default()
        },
    );

    assert_eq!(settings.batching, override_batching);
    assert_eq!(settings.buffering, profile.buffering);
    assert_eq!(settings.slow_detection, profile.slow_detection);
    assert_eq!(settings.retry, profile.retry);
    assert_eq!(settings.recovery, profile.recovery);
    assert_eq!(settings.listener, profile.listener);
}

#[test]
fn consumer_settings_resolve_a_recovery_override_over_the_profile() {
    let override_recovery = ConsumerRecovery {
        base_delay: Duration::from_millis(20),
        max_delay: Duration::from_millis(80),
        max_attempts: 3,
    };

    let settings = ConsumerSettings::resolve(
        ConsumerProfile::high_throughput(),
        ConsumerSettingsOverrides {
            recovery: Some(override_recovery),
            ..ConsumerSettingsOverrides::default()
        },
    );

    assert_eq!(
        settings,
        ConsumerSettings {
            recovery: override_recovery,
            ..ConsumerSettings::from_profile(ConsumerProfile::high_throughput())
        }
    );
}

#[test]
fn every_consumer_profile_recovers_with_the_default_settings() {
    let default = ConsumerRecovery {
        base_delay: Duration::from_millis(250),
        max_delay: Duration::from_secs(5),
        max_attempts: 16,
    };

    assert_eq!(ConsumerProfile::default_profile().recovery, default);
    assert_eq!(ConsumerProfile::low_latency().recovery, default);
    assert_eq!(ConsumerProfile::high_throughput().recovery, default);
    assert_eq!(ConsumerProfile::replay().recovery, default);
    assert_eq!(ConsumerProfile::relaxed().recovery, default);
}

#[test]
fn the_longest_wait_between_joins_doubles_up_to_the_cap() {
    let recovery = ConsumerRecovery::default();

    let waits: Vec<Duration> = (1..=7).map(|n| recovery.longest_wait(n)).collect();

    assert_eq!(
        waits,
        vec![
            Duration::from_millis(250),
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(5),
            Duration::from_secs(5),
        ]
    );
}

/// The doubling leaves the range of `u32` at the 33rd failure, and the product the range of
/// `Duration` with a large `base_delay`.
#[test]
fn the_longest_wait_between_joins_is_the_cap_when_the_doubling_overflows() {
    let recovery = ConsumerRecovery::default();
    assert_eq!(recovery.longest_wait(33), Duration::from_secs(5));
    assert_eq!(recovery.longest_wait(u32::MAX), Duration::from_secs(5));

    let longest = ConsumerRecovery {
        base_delay: Duration::MAX,
        max_delay: Duration::MAX,
        max_attempts: 16,
    };
    assert_eq!(longest.longest_wait(1), Duration::MAX);
    assert_eq!(longest.longest_wait(2), Duration::MAX);
    assert_eq!(longest.longest_wait(33), Duration::MAX);
    assert_eq!(longest.longest_wait(u32::MAX), Duration::MAX);
}

/// The `detail` with which settings that hold `recovery` are refused.
fn refused_recovery(recovery: ConsumerRecovery) -> String {
    let settings = ConsumerSettings {
        recovery,
        ..ConsumerSettings::from_profile(ConsumerProfile::default_profile())
    };
    let result = settings.validate();
    let Err(EventBrokerError::InvalidConsumerOptions { detail }) = result else {
        panic!("expected InvalidConsumerOptions, got {result:?}");
    };
    detail
}

#[test]
fn a_recovery_without_a_base_delay_is_refused() {
    let detail = refused_recovery(ConsumerRecovery {
        base_delay: Duration::ZERO,
        ..ConsumerRecovery::default()
    });

    assert_eq!(detail, "recovery base_delay must be greater than zero");
}

#[test]
fn a_recovery_cap_below_the_base_delay_is_refused() {
    let detail = refused_recovery(ConsumerRecovery {
        base_delay: Duration::from_millis(250),
        max_delay: Duration::from_millis(249),
        max_attempts: 16,
    });

    assert_eq!(
        detail,
        "recovery max_delay must be greater than or equal to base_delay"
    );
}

#[test]
fn a_recovery_cap_equal_to_the_base_delay_is_accepted() {
    let settings = ConsumerSettings {
        recovery: ConsumerRecovery {
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_millis(250),
            max_attempts: 1,
        },
        ..ConsumerSettings::from_profile(ConsumerProfile::default_profile())
    };

    let result = settings.validate();

    let Ok(()) = result else {
        panic!("expected the settings to be accepted, got {result:?}");
    };
}

#[test]
fn a_recovery_without_attempts_is_refused() {
    let detail = refused_recovery(ConsumerRecovery {
        max_attempts: 0,
        ..ConsumerRecovery::default()
    });

    assert_eq!(detail, "recovery max_attempts must be greater than zero");
}

#[test]
fn consumer_settings_validation_rejects_invalid_values() {
    let mut settings = ConsumerSettings::from_profile(ConsumerProfile::default_profile());
    settings.buffering.low_watermark = settings.buffering.high_watermark + 1;
    assert!(matches!(
        settings.validate(),
        Err(EventBrokerError::InvalidConsumerOptions { .. })
    ));

    let mut settings = ConsumerSettings::from_profile(ConsumerProfile::default_profile());
    settings.batching.max_events = 0;
    assert!(matches!(
        settings.validate(),
        Err(EventBrokerError::InvalidConsumerOptions { .. })
    ));

    let mut settings = ConsumerSettings::from_profile(ConsumerProfile::default_profile());
    settings.listener.channel_capacity = 0;
    assert!(matches!(
        settings.validate(),
        Err(EventBrokerError::InvalidConsumerOptions { .. })
    ));

    let mut settings = ConsumerSettings::from_profile(ConsumerProfile::default_profile());
    settings.listener.timeout = Duration::ZERO;
    assert!(matches!(
        settings.validate(),
        Err(EventBrokerError::InvalidConsumerOptions { .. })
    ));
}

#[test]
fn consumer_commit_mode_defaults_to_auto_commit_interval() {
    assert_eq!(
        ConsumerCommitMode::default(),
        ConsumerCommitMode::Auto {
            interval: Duration::from_secs(20),
        }
    );
    assert_eq!(
        ConsumerCommitMode::auto(Duration::from_secs(5)),
        ConsumerCommitMode::Auto {
            interval: Duration::from_secs(5),
        }
    );
    assert_eq!(ConsumerCommitMode::manual(), ConsumerCommitMode::Manual);
}

#[test]
fn consumer_builder_uses_single_commit_mode_setting() {
    let auto = ConsumerBuilder::new_unbound()
        .commit_mode(ConsumerCommitMode::auto(Duration::from_secs(3)));
    assert_eq!(
        auto.commit_mode,
        ConsumerCommitMode::Auto {
            interval: Duration::from_secs(3),
        }
    );

    let manual = ConsumerBuilder::new_unbound().commit_mode(ConsumerCommitMode::manual());
    assert_eq!(manual.commit_mode, ConsumerCommitMode::Manual);
}
