use super::*;

#[test]
fn the_defaults_are_valid_and_match_the_design() {
    let config = TaskEngineConfig::default();
    assert_eq!(config.validate(), Ok(()));
    assert_eq!(config.bg_shards, 16);
    assert_eq!(config.default_lease_duration_secs, 30);
    assert_eq!(config.max_payload_size_bytes, 65_536);
    assert_eq!(config.compression_threshold_bytes, 1_024);
    assert_eq!(config.retention.ring.ring_slots, 28);
    assert_eq!(
        RingConfig::slots_for(
            config.retention.drop_horizon_days,
            config.retention.ring.bucket_days
        ),
        28
    );
}

#[test]
fn an_empty_document_gives_the_defaults() {
    let config: TaskEngineConfig = serde_json::from_str("{}").expect("an empty object is valid");
    assert_eq!(config, TaskEngineConfig::default());
}

#[test]
fn a_partial_document_keeps_the_other_defaults() {
    let config: TaskEngineConfig =
        serde_json::from_str(r#"{"bg_shards": 4, "retention": {"cleanup_time": "03:30"}}"#)
            .expect("a partial object is valid");
    assert_eq!(config.bg_shards, 4);
    assert_eq!(config.retention.cleanup_time, "03:30");
    assert_eq!(config.retention.global_retention_days, 180);
    assert_eq!(config.validate(), Ok(()));
}

#[test]
fn an_unknown_setting_is_refused() {
    let result = serde_json::from_str::<TaskEngineConfig>(r#"{"bg_shard": 4}"#);
    assert!(result.is_err());
    let nested =
        serde_json::from_str::<TaskEngineConfig>(r#"{"retention": {"ring": {"slots": 4}}}"#);
    assert!(nested.is_err());
}

fn setting_of(change: impl FnOnce(&mut TaskEngineConfig)) -> Option<&'static str> {
    let mut config = TaskEngineConfig::default();
    change(&mut config);
    config.validate().err().map(|e| e.setting)
}

#[test]
fn a_bad_value_names_its_setting() {
    assert_eq!(setting_of(|c| c.bg_shards = 0), Some("bg_shards"));
    assert_eq!(setting_of(|c| c.bg_shards = 1025), Some("bg_shards"));
    assert_eq!(setting_of(|c| c.bg_shards = 1024), None);
    assert_eq!(
        setting_of(|c| c.claim_max_batch = 0),
        Some("claim_max_batch")
    );
    assert_eq!(
        setting_of(|c| c.progress_flush_interval_secs = 0),
        Some("progress_flush_interval_secs")
    );
    assert_eq!(
        setting_of(|c| c.default_lease_duration_secs = 5),
        Some("default_lease_duration_secs")
    );
    assert_eq!(
        setting_of(|c| c.compression_threshold_bytes = 100_000),
        Some("compression_threshold_bytes")
    );
    assert_eq!(
        setting_of(|c| c.max_request_body_bytes = 1_000),
        Some("max_request_body_bytes")
    );
    assert_eq!(
        setting_of(|c| c.search_max_top_full = 500),
        Some("search_max_top_full")
    );
    assert_eq!(
        setting_of(|c| c.search_default_window_days = 91),
        Some("search_default_window_days")
    );
    assert_eq!(
        setting_of(|c| c.waits.max_conditions_per_group = 17),
        Some("waits.max_conditions_per_group")
    );
    assert_eq!(
        setting_of(|c| c.trust_limits.tenant_owned.max_retries = 1_000),
        Some("trust_limits.tenant_owned")
    );
}

#[test]
fn the_ring_must_fit_the_drop_horizon() {
    assert_eq!(
        setting_of(|c| c.retention.ring.ring_slots = 27),
        Some("retention.ring.ring_slots")
    );
    assert_eq!(
        setting_of(|c| c.retention.drop_horizon_days = 90),
        Some("retention.drop_horizon_days")
    );
    assert_eq!(
        setting_of(|c| {
            c.retention.global_retention_days = 30;
            c.retention.drop_horizon_days = 30;
            c.retention.ring = RingConfig {
                bucket_days: 1,
                ring_slots: 32,
            };
            c.trust_limits.tenant_owned.max_retention_days = 30;
        }),
        None
    );
    assert_eq!(
        setting_of(|c| c.retention.hard_retention_days = 100),
        Some("retention.global_retention_days")
    );
    let error = TaskEngineConfig {
        retention: RetentionConfig {
            cleanup_time: "25:00".to_owned(),
            ..RetentionConfig::default()
        },
        ..TaskEngineConfig::default()
    }
    .validate()
    .expect_err("25:00 is not a time");
    assert_eq!(error.setting, "retention.cleanup_time");
    assert!(error.to_string().contains("retention.cleanup_time"));
}

#[test]
fn the_time_of_day_is_parsed_strictly() {
    assert_eq!(parse_time_of_day("00:00"), Some(0));
    assert_eq!(parse_time_of_day("02:00"), Some(120));
    assert_eq!(parse_time_of_day("23:59"), Some(1439));
    for bad in [
        "24:00", "12:60", "2:00", "0200", "", "ab:cd", "02:00:00", "+2:00",
    ] {
        assert_eq!(parse_time_of_day(bad), None, "{bad}");
    }
}

#[test]
fn a_suppressed_event_type_must_be_one_the_engine_publishes() {
    let claimed = "gts.cf.core.events.event.v1~cf.core.tasks.task_claimed.v1~";
    assert_eq!(
        setting_of(|c| c.event_producer.suppressed_event_types = vec![claimed.to_owned()]),
        None
    );
    assert_eq!(
        setting_of(|c| {
            c.event_producer.suppressed_event_types =
                vec!["gts.cf.core.events.event.v1~cf.core.tasks.wait_*".to_owned()];
        }),
        None
    );
    assert_eq!(
        setting_of(|c| {
            c.event_producer.suppressed_event_types = vec!["task_claimed".to_owned()];
        }),
        Some("event_producer.suppressed_event_types")
    );
}

#[test]
fn the_suppressed_event_types_are_read_from_the_document() {
    let config: TaskEngineConfig = serde_json::from_value(serde_json::json!({
        "event_producer": {
            "enabled": true,
            "suppressed_event_types": [
                "gts.cf.core.events.event.v1~cf.core.tasks.task_started.v1~"
            ]
        }
    }))
    .expect("a valid document");

    assert!(config.event_producer.enabled);
    assert_eq!(config.event_producer.suppressed_event_types.len(), 1);
    assert!(config.validate().is_ok());
}

const JOBS: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.";

fn override_of(pattern: &str) -> TaskTypeOverride {
    TaskTypeOverride {
        pattern: pattern.to_owned(),
        ..TaskTypeOverride::default()
    }
}

#[test]
fn the_most_specific_pattern_wins_setting_by_setting() {
    let mut config = TaskEngineConfig::default();
    let mut all = override_of(&format!("{JOBS}*"));
    all.retention_days = Some(30);
    all.on_worker_lost = Some(OnWorkerLost::End);
    all.timeouts.heartbeat_timeout_secs = Some(600);
    let mut one = override_of(&format!("{JOBS}export.v1~"));
    one.retention_days = Some(0);
    one.worker_cancel = Some(WorkerCancel::Allowed);
    // The order in the document does not matter.
    config.task_types = vec![one, all];
    // Forever is allowed only without a hard limit.
    assert!(config.validate().is_err());
    config.retention.hard_retention_days = 0;
    assert_eq!(config.validate(), Ok(()));

    let export = config.type_override(&format!("{JOBS}export.v1~"));
    assert_eq!(export.retention_days, Some(0));
    assert_eq!(export.worker_cancel, Some(WorkerCancel::Allowed));
    // What the exact entry leaves open comes from the wider one.
    assert_eq!(export.on_worker_lost, Some(OnWorkerLost::End));
    assert_eq!(export.timeouts.heartbeat_timeout_secs, Some(600));

    let import = config.type_override(&format!("{JOBS}import.v1~"));
    assert_eq!(import.retention_days, Some(30));
    assert_eq!(import.worker_cancel, None);

    let other = config.type_override("gts.cf.core.tasks.task.v1~other.app.jobs.x.v1~");
    assert_eq!(other, TaskTypeOverride::default());
}

#[test]
fn the_overrides_are_read_from_the_document() {
    let config: TaskEngineConfig = serde_json::from_value(serde_json::json!({
        "retention": {"hard_retention_days": 0},
        "task_types": [{
            "pattern": "gts.cf.core.tasks.task.v1~acme.app.jobs.*",
            "registered": true,
            "on_worker_lost": "end",
            "worker_cancel": "allowed",
            "timeouts": {"heartbeat_timeout_secs": 3600},
            "retention_days": 0,
            "search_max_window_days": 0
        }]
    }))
    .expect("a valid document");
    assert_eq!(config.validate(), Ok(()));
    let set = config.type_override(&format!("{JOBS}export.v1~"));
    assert_eq!(set.registered, Some(true));
    assert_eq!(set.on_worker_lost, Some(OnWorkerLost::End));
    assert_eq!(set.worker_cancel, Some(WorkerCancel::Allowed));
    assert_eq!(set.timeouts.heartbeat_timeout_secs, Some(3600));
}

#[test]
fn a_bad_override_names_its_setting() {
    let with = |change: fn(&mut TaskTypeOverride)| {
        setting_of(|c| {
            let mut entry = override_of(&format!("{JOBS}*"));
            change(&mut entry);
            c.task_types = vec![entry];
        })
    };
    assert_eq!(with(|_| {}), None);
    assert_eq!(
        with(|e| e.pattern = "acme.app.jobs.*".to_owned()),
        Some("task_types.pattern")
    );
    assert_eq!(
        with(|e| e.pattern = "gts.cf.core.tasks.task.v1~acme.*.jobs.*".to_owned()),
        Some("task_types.pattern")
    );
    assert_eq!(
        with(|e| e.timeouts.execution_timeout_secs = Some(0)),
        Some("task_types.timeouts")
    );
    assert_eq!(
        with(|e| e.timeouts.heartbeat_timeout_secs = Some(1)),
        Some("task_types.timeouts.heartbeat_timeout_secs")
    );
    assert_eq!(
        with(|e| e.search_default_window_days = Some(0)),
        Some("task_types.search_default_window_days")
    );
    // Above the hard limit; fine once the hard limit is off.
    assert_eq!(
        with(|e| e.retention_days = Some(100_000)),
        Some("task_types.retention_days")
    );
    assert_eq!(
        with(|e| e.retention_days = Some(0)),
        Some("task_types.retention_days")
    );
    assert_eq!(
        setting_of(|c| {
            c.retention.hard_retention_days = 0;
            let mut entry = override_of(&format!("{JOBS}*"));
            entry.retention_days = Some(0);
            c.task_types = vec![entry];
        }),
        None
    );
}

#[test]
fn zero_days_means_no_limit() {
    assert!(days_within(10, 0));
    assert!(days_within(0, 0));
    assert!(days_within(10, 10));
    assert!(!days_within(11, 10));
    // Forever is more than any limit.
    assert!(!days_within(0, 10));
    assert_eq!(fewer_days(10, 0), 10);
    assert_eq!(fewer_days(0, 10), 10);
    assert_eq!(fewer_days(0, 0), 0);
    assert_eq!(fewer_days(3, 10), 3);

    // Everything kept forever and searched without a limit is a valid
    // configuration.
    assert_eq!(
        setting_of(|c| {
            c.search_max_window_days = 0;
            c.retention.global_retention_days = 0;
            c.retention.hard_retention_days = 0;
            c.retention.max_unfinished_age_days = 0;
            c.trust_limits.global.max_retention_days = 0;
            c.trust_limits.tenant_owned.max_retention_days = 0;
        }),
        None
    );
}

#[test]
fn a_search_of_one_type_has_the_window_of_that_type() {
    let mut config = TaskEngineConfig::default();
    let (default, max) = config.search_window_days(None);
    assert_eq!(
        (default, max),
        (
            config.search_default_window_days,
            config.search_max_window_days
        )
    );
    let mut entry = override_of(&format!("{JOBS}export.v1~"));
    entry.search_max_window_days = Some(0);
    entry.search_default_window_days = Some(400);
    config.task_types = vec![entry];
    let export = format!("{JOBS}export.v1~");
    assert_eq!(config.search_window_days(Some(&export)), (400, 0));
    // Another type, and a search of every type, keep the global window.
    assert_eq!(
        config.search_window_days(Some(&format!("{JOBS}import.v1~"))),
        (default, max)
    );
    assert_eq!(config.search_window_days(None), (default, max));

    // A default the limit does not allow is brought inside it.
    config.search_default_window_days = 30;
    config.search_max_window_days = 10;
    assert_eq!(config.search_window_days(None), (10, 10));
}

#[test]
fn a_setting_that_changes_nothing_in_this_version_is_refused() {
    // The design names these settings for parts the engine does not have
    // yet. A document that sets one is refused: it would promise a
    // behaviour nobody gets.
    for document in [
        r#"{"timer_channel_size": 10000}"#,
        r#"{"signal_channel_size": 1000}"#,
        r#"{"claim_saturation_ttl_ms": 250}"#,
        r#"{"create_plan_retries": 3}"#,
        r#"{"search_full_event_cap": 50}"#,
        r#"{"search_full_entries_cap": 50}"#,
        r#"{"shutdown_deadline_secs": 30}"#,
        r#"{"cascade_inline_limit": 100}"#,
        r#"{"queue_holds": {"refresh_ms": 1000}}"#,
        r#"{"queue_holds": {"release_sweep_secs": 5}}"#,
        r#"{"event_producer": {"lease_duration_secs": 30}}"#,
        r#"{"event_producer": {"lease_headroom_secs": 2}}"#,
        r#"{"task_lookup": {"cache_secs": 5}}"#,
    ] {
        let error = serde_json::from_str::<TaskEngineConfig>(document)
            .expect_err("the engine does not have this setting");
        assert!(
            error.to_string().contains("unknown field"),
            "{document}: {error}"
        );
    }
}

#[test]
fn the_limits_of_a_page_and_of_a_heartbeat_are_at_least_one() {
    assert_eq!(
        setting_of(|c| c.entries_page_max = 0),
        Some("entries_page_max")
    );
    // A step of the background rounds needs some time to be cut off after.
    assert_eq!(
        setting_of(|c| c.background_step_timeout_ms = 0),
        Some("background_step_timeout_ms")
    );
    // An SDK worker sends 500 leases at once and cannot ask for the
    // limit: an engine that took fewer would refuse its heartbeats.
    assert_eq!(
        setting_of(|c| c.heartbeat_batch_max = 499),
        Some("heartbeat_batch_max")
    );
    assert_eq!(setting_of(|c| c.heartbeat_batch_max = 500), None);
    assert_eq!(setting_of(|c| c.heartbeat_batch_max = 5_000), None);
    // The route of a claim and the SDK client give a claim 60 seconds to
    // wait. A longer wait would be cut off with `504` every time.
    assert_eq!(
        setting_of(|c| c.claim_max_wait_secs = 61),
        Some("claim_max_wait_secs")
    );
    assert_eq!(setting_of(|c| c.claim_max_wait_secs = 60), None);
    // An SDK worker stays away for five minutes at most.
    assert_eq!(
        setting_of(|c| c.claim_idle_retry_after_secs = 251),
        Some("claim_idle_retry_after_secs")
    );
    assert_eq!(setting_of(|c| c.claim_idle_retry_after_secs = 250), None);
    assert_eq!(setting_of(|c| c.claim_idle_retry_after_secs = 0), None);
    // A name the service lets through must fit its column.
    assert_eq!(
        setting_of(|c| c.name_max_chars = 1_025),
        Some("name_max_chars")
    );
    assert_eq!(setting_of(|c| c.name_max_chars = 1_024), None);
    // Zero turns the check of the counters off; it is a valid value.
    assert_eq!(setting_of(|c| c.slot_reconcile_interval_secs = 0), None);
}

#[test]
fn a_remote_broker_needs_an_address_and_a_client() {
    let remote = || crate::config::RemoteBrokerConfig {
        url: "http://event-broker:9099".to_owned(),
        token_url: "https://idp.example.com/token".to_owned(),
        client_id: "task-engine".to_owned(),
        client_secret: crate::config::Secret::new("s3cret"),
        scopes: Vec::new(),
    };
    let set = |change: fn(&mut crate::config::RemoteBrokerConfig)| {
        let mut broker = remote();
        change(&mut broker);
        let mut config = TaskEngineConfig::default();
        config.event_producer.broker = Some(broker);
        config.validate().err().map(|error| error.setting)
    };
    assert_eq!(set(|_| {}), None);
    assert_eq!(
        set(|b| b.url = "event-broker:9099".to_owned()),
        Some("event_producer.broker.url")
    );
    assert_eq!(
        set(|b| b.token_url.clear()),
        Some("event_producer.broker.token_url")
    );
    assert_eq!(
        set(|b| b.client_id.clear()),
        Some("event_producer.broker.client_id")
    );
    assert_eq!(
        set(|b| b.client_secret = crate::config::Secret::new(" ")),
        Some("event_producer.broker.client_secret")
    );
}

#[test]
fn the_secret_of_the_broker_is_never_written_out() {
    let config: TaskEngineConfig = serde_json::from_value(serde_json::json!({
        "event_producer": {"broker": {
            "url": "http://event-broker:9099",
            "token_url": "https://idp.example.com/token",
            "client_id": "task-engine",
            "client_secret": "s3cret"
        }}
    }))
    .expect("a valid document");
    let broker = config.event_producer.broker.as_ref().expect("a broker");
    assert_eq!(broker.client_secret.expose(), "s3cret");
    assert!(!format!("{config:?}").contains("s3cret"));
    assert!(
        !serde_json::to_string(&config)
            .expect("json")
            .contains("s3cret")
    );
}
