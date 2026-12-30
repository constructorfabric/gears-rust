use serde_json::json;
use task_engine_sdk::{BackoffKind, QueueOrder};
use uuid::Uuid;

use super::*;
use crate::domain::catalog::model::Authority;

fn ty(tenant_owned: bool) -> TaskTypeSettings {
    TaskTypeSettings {
        id: "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~".to_owned(),
        uuid: Uuid::nil(),
        revision: "1".to_owned(),
        tenant_owned,
        schema: json!({}),
        timeouts: TimeoutSettings::default(),
        retry: None,
        default_queue: None,
        retention_days: None,
        registered: false,
        on_worker_lost: None,
        worker_cancel: None,
        authority: Authority::default(),
        later_phase_traits: Vec::new(),
        standing: Standing::Active,
    }
}

fn queue() -> QueueSettings {
    QueueSettings {
        id: "gts.cf.core.tasks.queue.v1~cf.core.tasks.default.v1".to_owned(),
        uuid: Uuid::nil(),
        kind: QueueKind::Standard,
        order: QueueOrder::RoundRobin,
        platform_operated: false,
        global_concurrency_limit: None,
        per_tenant_concurrency_limit: None,
        default_priority: 100,
        timeouts: TimeoutSettings::default(),
        retry: None,
        max_queue_depth: None,
        accepted_types: Vec::new(),
        standing: Standing::Active,
    }
}

fn policy(max_retries: u32, max_liveness_requeues: u32) -> RetrySettings {
    RetrySettings {
        max_retries,
        max_liveness_requeues,
        strategy: BackoffKind::Fixed,
        base_interval_secs: 1,
        max_interval_secs: 10,
        jitter_factor: 0.0,
        non_retryable_codes: Vec::new(),
    }
}

fn config() -> TaskEngineConfig {
    TaskEngineConfig::default()
}

#[test]
fn with_nothing_set_the_configuration_decides() {
    let s =
        resolve(&RequestSettings::default(), &ty(false), &queue(), &config()).expect("resolves");
    assert_eq!(s.execution_timeout_secs, 3_600);
    assert_eq!(s.assignment_timeout_secs, 300);
    assert_eq!(s.lease_secs, 30);
    assert_eq!(
        (s.queue_timeout_secs, s.lifetime_timeout_secs),
        (None, None)
    );
    assert_eq!(s.retry, RetrySettings::none());
    assert_eq!(s.retention_days, 180);
    assert_eq!(s.priority, 100);
}

#[test]
fn the_first_level_that_sets_a_value_wins() {
    let mut t = ty(false);
    let mut q = queue();
    q.timeouts.execution_secs = Some(600);
    q.timeouts.queue_secs = Some(50);
    q.retry = Some(policy(3, 5));
    q.default_priority = 7;
    let s = resolve(&RequestSettings::default(), &t, &q, &config()).expect("resolves");
    assert_eq!(
        (s.execution_timeout_secs, s.queue_timeout_secs, s.priority),
        (600, Some(50), 7)
    );
    assert_eq!(s.retry.max_retries, 3);

    t.timeouts.execution_secs = Some(1_200);
    t.retry = Some(policy(9, 5));
    t.retention_days = Some(10);
    let s = resolve(&RequestSettings::default(), &t, &q, &config()).expect("resolves");
    assert_eq!(
        (
            s.execution_timeout_secs,
            s.retry.max_retries,
            s.retention_days
        ),
        (1_200, 9, 10)
    );

    let request = RequestSettings {
        timeouts: TimeoutSettings {
            execution_secs: Some(60),
            ..TimeoutSettings::default()
        },
        retry: Some(policy(1, 5)),
        priority: Some(0),
    };
    let s = resolve(&request, &t, &q, &config()).expect("resolves");
    assert_eq!(
        (s.execution_timeout_secs, s.retry.max_retries, s.priority),
        (60, 1, 0)
    );
    // What the request does not set still comes from below.
    assert_eq!(s.queue_timeout_secs, Some(50));
}

#[test]
fn a_request_outside_the_limits_is_refused_with_the_setting() {
    let refused = |request: RequestSettings, tenant_owned: bool| {
        resolve(&request, &ty(tenant_owned), &queue(), &config())
            .expect_err("refused")
            .setting
    };
    let execution = |secs| RequestSettings {
        timeouts: TimeoutSettings {
            execution_secs: Some(secs),
            ..TimeoutSettings::default()
        },
        ..RequestSettings::default()
    };
    assert_eq!(
        refused(execution(3_601), true),
        "timeouts.execution_timeout_secs"
    );
    assert!(resolve(&execution(3_601), &ty(false), &queue(), &config()).is_ok());
    assert_eq!(
        refused(execution(86_401), false),
        "timeouts.execution_timeout_secs"
    );
    let retry = |p| RequestSettings {
        retry: Some(p),
        ..RequestSettings::default()
    };
    assert_eq!(
        refused(retry(policy(21, 1)), true),
        "retry_policy.max_retries"
    );
    assert_eq!(
        refused(retry(policy(1, 0)), true),
        "retry_policy.max_liveness_requeues"
    );
    let priority = RequestSettings {
        priority: Some(1_001),
        ..RequestSettings::default()
    };
    assert_eq!(refused(priority, true), "priority");
}

#[test]
fn an_inherited_value_is_brought_inside_the_limits() {
    let mut q = queue();
    q.timeouts.execution_secs = Some(86_400);
    q.retry = Some(policy(100, 100));
    // A tenant-owned type inherits the queue's values, lowered to its class.
    let s = resolve(&RequestSettings::default(), &ty(true), &q, &config()).expect("resolves");
    assert_eq!(s.execution_timeout_secs, 3_600);
    assert_eq!(
        (s.retry.max_retries, s.retry.max_liveness_requeues),
        (20, 20)
    );
    // A platform-owned type keeps them.
    let s = resolve(&RequestSettings::default(), &ty(false), &q, &config()).expect("resolves");
    assert_eq!(s.execution_timeout_secs, 86_400);
    assert_eq!(s.retry.max_retries, 100);

    // The configured lease is raised to the minimum lease.
    let mut cfg = config();
    cfg.trust_limits.min_lease_secs = 45;
    let s = resolve(&RequestSettings::default(), &ty(true), &queue(), &cfg).expect("resolves");
    assert_eq!(s.lease_secs, 45);
    // The default retention is lowered to the class maximum.
    cfg.trust_limits.tenant_owned.max_retention_days = 90;
    let s = resolve(&RequestSettings::default(), &ty(true), &queue(), &cfg).expect("resolves");
    assert_eq!(s.retention_days, 90);
}

#[test]
fn unlimited_liveness_requeues_need_a_lifetime() {
    let mut q = queue();
    q.retry = Some(policy(3, 0));
    let s = resolve(&RequestSettings::default(), &ty(true), &q, &config()).expect("resolves");
    assert_eq!(
        s.retry.max_liveness_requeues, 20,
        "inherited: brought inside the limit"
    );
    q.timeouts.lifetime_secs = Some(3_600);
    let s = resolve(&RequestSettings::default(), &ty(true), &q, &config()).expect("resolves");
    assert_eq!(
        s.retry.max_liveness_requeues, 0,
        "a lifetime makes no limit safe"
    );

    let mut t = ty(false);
    t.retry = Some(policy(3, 0));
    let error = resolve(&RequestSettings::default(), &t, &queue(), &config()).expect_err("refused");
    assert_eq!(error.setting, "retry_policy.max_liveness_requeues");
    t.timeouts.lifetime_secs = Some(60);
    assert!(resolve(&RequestSettings::default(), &t, &queue(), &config()).is_ok());
}

#[test]
fn a_request_is_read_in_whole_seconds() {
    let timeouts = Timeouts {
        queue: None,
        assignment: Some(Duration::from_millis(1_500)),
        execution: Some(Duration::from_secs(90)),
        lifetime: None,
    };
    let retry = RetryPolicy {
        max_retries: 4,
        backoff: BackoffKind::Linear,
        base_delay: Duration::from_millis(200),
        max_delay: Duration::from_secs(30),
        jitter: true,
    };
    let request = RequestSettings::from_request(&timeouts, Some(&retry), Some(5)).expect("valid");
    assert_eq!(
        request.timeouts.assignment_secs,
        Some(2),
        "a part of a second counts as one"
    );
    assert_eq!(request.timeouts.execution_secs, Some(90));
    let read = request.retry.expect("a policy");
    assert_eq!(
        (
            read.max_retries,
            read.base_interval_secs,
            read.max_interval_secs
        ),
        (4, 1, 30)
    );
    assert!((read.jitter_factor - REQUEST_JITTER_FACTOR).abs() < f64::EPSILON);

    let zero = Timeouts {
        queue: None,
        assignment: None,
        execution: Some(Duration::ZERO),
        lifetime: None,
    };
    let error = RequestSettings::from_request(&zero, None, None).expect_err("zero is refused");
    assert_eq!(error.setting, "timeouts.execution");
    let backwards = RetryPolicy {
        base_delay: Duration::from_secs(60),
        ..retry
    };
    let error =
        RequestSettings::from_request(&timeouts, Some(&backwards), None).expect_err("refused");
    assert_eq!(error.setting, "retry_policy.base_delay");
}

#[test]
fn what_was_removed_takes_no_new_tasks() {
    let removed_type = TaskTypeSettings {
        standing: Standing::Removed,
        ..ty(false)
    };
    let refused = check_placement(&removed_type, &queue()).expect_err("the type");
    assert_eq!(refused.setting, "task_type");
    let removed_queue = QueueSettings {
        standing: Standing::Removed,
        ..queue()
    };
    let refused = check_placement(&ty(false), &removed_queue).expect_err("the queue");
    assert_eq!(refused.setting, "queue");
    assert_eq!(check_placement(&ty(false), &queue()), Ok(()));
}

#[test]
fn placement_follows_the_trust_rules() {
    let mut q = queue();
    assert_eq!(check_placement(&ty(true), &q), Ok(()));
    q.platform_operated = true;
    assert_eq!(check_placement(&ty(false), &q), Ok(()));
    assert!(check_placement(&ty(true), &q).is_err());
    q.platform_operated = false;
    q.accepted_types = vec!["gts.cf.core.tasks.task.v1~other.".to_owned()];
    assert!(check_placement(&ty(true), &q).is_err());
    q.accepted_types.push(ty(true).id);
    assert_eq!(check_placement(&ty(true), &q), Ok(()));
    q.kind = QueueKind::DeadLetter;
    assert_eq!(
        check_placement(&ty(false), &q)
            .expect_err("refused")
            .setting,
        "queue"
    );
}

const TYPE_ID: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~";

fn overridden(change: impl FnOnce(&mut crate::config::TaskTypeOverride)) -> TaskEngineConfig {
    let mut entry = crate::config::TaskTypeOverride {
        pattern: TYPE_ID.to_owned(),
        ..crate::config::TaskTypeOverride::default()
    };
    change(&mut entry);
    let mut config = config();
    config.task_types = vec![entry];
    config
}

#[test]
fn the_operator_overrides_the_type_and_the_request_overrides_both() {
    let mut ty = ty(false);
    ty.timeouts.heartbeat_secs = Some(60);
    ty.timeouts.execution_secs = Some(100);
    ty.retention_days = Some(30);
    let config = overridden(|entry| {
        entry.timeouts.heartbeat_timeout_secs = Some(3_600);
        entry.retention_days = Some(7);
    });
    let s = resolve(&RequestSettings::default(), &ty, &queue(), &config).expect("resolves");
    assert_eq!(s.lease_secs, 3_600);
    assert_eq!(s.retention_days, 7);
    // What the operator leaves open stays with the type.
    assert_eq!(s.execution_timeout_secs, 100);

    let mut request = RequestSettings::default();
    request.timeouts.heartbeat_secs = Some(120);
    let s = resolve(&request, &ty, &queue(), &config).expect("resolves");
    assert_eq!(s.lease_secs, 120);
}

#[test]
fn the_lease_of_a_type_may_be_longer_than_the_default() {
    let mut ty = ty(false);
    ty.timeouts.heartbeat_secs = Some(7_200);
    let s = resolve(&RequestSettings::default(), &ty, &queue(), &config()).expect("resolves");
    assert_eq!(s.lease_secs, 7_200);

    // A request cannot go past the limit of the class.
    let mut request = RequestSettings::default();
    request.timeouts.heartbeat_secs = Some(config().trust_limits.global.max_lease_secs + 1);
    let error = resolve(&request, &ty, &queue(), &config()).expect_err("refused");
    assert_eq!(error.setting, "timeouts.heartbeat_timeout_secs");

    // An inherited lease is brought inside it.
    let mut queue = queue();
    queue.timeouts.heartbeat_secs = Some(10_000);
    let s = resolve(
        &RequestSettings::default(),
        &self::ty(true),
        &queue,
        &config(),
    )
    .expect("resolves");
    assert_eq!(
        s.lease_secs,
        config().trust_limits.tenant_owned.max_lease_secs
    );
}

#[test]
fn the_rules_of_a_registered_type_follow_from_the_trait() {
    let plain =
        resolve(&RequestSettings::default(), &ty(false), &queue(), &config()).expect("resolves");
    assert!(!plain.registered && !plain.worker_lost_ends && !plain.worker_cancel);

    let mut registered = ty(false);
    registered.registered = true;
    let s = resolve(
        &RequestSettings::default(),
        &registered,
        &queue(),
        &config(),
    )
    .expect("resolves");
    // Work the engine did not start cannot be run again.
    assert!(s.registered && s.worker_lost_ends);
    assert!(!s.worker_cancel);
    // Whatever the type or the operator says about a lost worker.
    registered.on_worker_lost = Some(OnWorkerLost::Requeue);
    let config_requeue = overridden(|entry| entry.on_worker_lost = Some(OnWorkerLost::Requeue));
    let s = resolve(
        &RequestSettings::default(),
        &registered,
        &queue(),
        &config_requeue,
    )
    .expect("resolves");
    assert!(s.worker_lost_ends);

    let mut ends = ty(false);
    ends.on_worker_lost = Some(OnWorkerLost::End);
    ends.worker_cancel = Some(WorkerCancel::Allowed);
    let s = resolve(&RequestSettings::default(), &ends, &queue(), &config()).expect("resolves");
    assert!(!s.registered && s.worker_lost_ends && s.worker_cancel);

    // The operator switches each rule on and off for a type.
    let config = overridden(|entry| {
        entry.on_worker_lost = Some(OnWorkerLost::Requeue);
        entry.worker_cancel = Some(WorkerCancel::Forbidden);
    });
    let s = resolve(&RequestSettings::default(), &ends, &queue(), &config).expect("resolves");
    assert!(!s.worker_lost_ends && !s.worker_cancel);
    let config = overridden(|entry| entry.registered = Some(true));
    let s = resolve(&RequestSettings::default(), &ty(false), &queue(), &config).expect("resolves");
    assert!(s.registered && s.worker_lost_ends);
    let config = overridden(|entry| entry.registered = Some(false));
    let s = resolve(&RequestSettings::default(), &registered, &queue(), &config).expect("resolves");
    assert!(!s.registered && !s.worker_lost_ends);
}

#[test]
fn retention_may_be_forever() {
    let mut config = config();
    config.retention.global_retention_days = 0;
    // The class still has a limit: the default is brought inside it.
    let s = resolve(&RequestSettings::default(), &ty(false), &queue(), &config).expect("resolves");
    assert_eq!(
        s.retention_days,
        config.trust_limits.global.max_retention_days
    );

    config.trust_limits.global.max_retention_days = 0;
    let s = resolve(&RequestSettings::default(), &ty(false), &queue(), &config).expect("resolves");
    assert_eq!(s.retention_days, 0);

    // The operator keeps one type forever while the rest has a limit.
    let config = overridden(|entry| entry.retention_days = Some(0));
    let s = resolve(&RequestSettings::default(), &ty(false), &queue(), &config).expect("resolves");
    assert_eq!(s.retention_days, 0);
    let mut other = ty(false);
    other.id = "gts.cf.core.tasks.task.v1~acme.app.jobs.import.v1~".to_owned();
    let s = resolve(&RequestSettings::default(), &other, &queue(), &config).expect("resolves");
    assert_eq!(s.retention_days, 180);
}
