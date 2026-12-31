use serde_json::json;

use super::*;

fn limits() -> TrustLimitsConfig {
    TrustLimitsConfig::default()
}

fn task_type(tenant_owned: bool, traits: &Value) -> Result<TaskTypeSettings, SettingError> {
    let schema = json!({"type": "object"});
    parse_task_type(
        &TypeDocument {
            id: "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~",
            uuid: Uuid::nil(),
            revision: "7",
            tenant_owned,
            schema: &schema,
            traits,
        },
        &limits(),
    )
}

fn refused(result: Result<impl std::fmt::Debug, SettingError>) -> String {
    result.expect_err("the setting is refused").setting
}

#[test]
fn a_type_without_traits_has_no_settings_of_its_own() {
    for traits in [Value::Null, json!({})] {
        let ty = task_type(true, &traits).expect("accepted");
        assert_eq!(ty.timeouts, TimeoutSettings::default());
        assert_eq!(ty.retry, None);
        assert_eq!(ty.authority, Authority::default());
        assert_eq!(ty.revision, "7");
        assert!(ty.later_phase_traits.is_empty());
    }
}

#[test]
fn the_traits_of_a_type_are_read() {
    let ty = task_type(
        false,
        &json!({
            "default_queue": "gts.cf.core.tasks.queue.v1~cf.core.tasks.system.v1",
            "timeouts": {"execution_timeout_secs": 7200, "heartbeat_timeout_secs": 60, "queue_timeout_secs": null},
            "retry_policy": {"max_retries": 5, "strategy": "exponential", "base_interval_secs": 2,
                             "max_interval_secs": 120, "jitter_factor": 0.5, "non_retryable_codes": ["BAD_INPUT"]},
            "retention_days": 30,
            "authority": {"mode": "worker", "max_verification_age_secs": 3600,
                          "checks": [{"source": "/vm_id", "resource_type": "gts.acme.vm.v1~", "action": "update"}]},
            "progress_events": "none",
            "on_subject_removed": "cancel"
        }),
    )
    .expect("accepted");
    assert_eq!(ty.timeouts.execution_secs, Some(7200));
    assert_eq!(ty.timeouts.heartbeat_secs, Some(60));
    assert_eq!(ty.timeouts.queue_secs, None);
    let retry = ty.retry.expect("a policy");
    assert_eq!((retry.max_retries, retry.max_liveness_requeues), (5, 20));
    assert_eq!(retry.strategy, BackoffKind::Exponential);
    assert_eq!(retry.non_retryable_codes, vec!["BAD_INPUT".to_owned()]);
    assert_eq!(ty.retention_days, Some(30));
    assert_eq!(ty.authority.mode, AuthorityMode::Worker);
    assert_eq!(ty.authority.checks.len(), 1);
    assert_eq!(ty.authority.checks[0].action, "update");
    assert_eq!(
        ty.default_queue.as_deref(),
        Some("gts.cf.core.tasks.queue.v1~cf.core.tasks.system.v1")
    );
}

#[test]
fn a_value_outside_the_limits_makes_the_type_unusable() {
    // Platform-owned types: 100 retries, 24 h, 365 days.
    assert_eq!(
        refused(task_type(
            false,
            &json!({"timeouts": {"execution_timeout_secs": 86_401}})
        )),
        "timeouts.execution_timeout_secs"
    );
    assert!(
        task_type(
            false,
            &json!({"timeouts": {"execution_timeout_secs": 86_400}})
        )
        .is_ok()
    );
    // Tenant-owned types have tighter limits: 20 retries, 1 h, 180 days.
    assert_eq!(
        refused(task_type(
            true,
            &json!({"timeouts": {"execution_timeout_secs": 3_601}})
        )),
        "timeouts.execution_timeout_secs"
    );
    assert_eq!(
        refused(task_type(
            true,
            &json!({"timeouts": {"heartbeat_timeout_secs": 9}})
        )),
        "timeouts.heartbeat_timeout_secs"
    );
    let policy = |retries: u32, requeues: u32| {
        json!({"retry_policy": {"max_retries": retries, "max_liveness_requeues": requeues,
               "strategy": "fixed", "base_interval_secs": 1, "max_interval_secs": 1}})
    };
    assert_eq!(
        refused(task_type(true, &policy(21, 1))),
        "retry_policy.max_retries"
    );
    assert_eq!(
        refused(task_type(true, &policy(1, 21))),
        "retry_policy.max_liveness_requeues"
    );
    assert!(task_type(false, &policy(21, 21)).is_ok());
    assert_eq!(
        refused(task_type(true, &json!({"retention_days": 181}))),
        "retention_days"
    );
    assert_eq!(
        refused(task_type(true, &json!({"retention_days": 0}))),
        "retention_days"
    );
    assert_eq!(
        refused(task_type(
            true,
            &json!({"authority": {"max_verification_age_secs": 604_801}})
        )),
        "authority.max_verification_age_secs"
    );
}

#[test]
fn a_tenant_owned_type_cannot_take_the_workers_authority() {
    assert_eq!(
        refused(task_type(true, &json!({"authority": {"mode": "worker"}}))),
        "authority.mode"
    );
    assert_eq!(
        refused(task_type(false, &json!({"authority": {"mode": "root"}}))),
        "authority.mode"
    );
    let checks: Vec<Value> = (0..17)
        .map(|i| json!({"source": format!("/f{i}"), "resource_type": "gts.a.b.c.d.v1~", "action": "read"}))
        .collect();
    assert_eq!(
        refused(task_type(false, &json!({"authority": {"checks": checks}}))),
        "authority.checks"
    );
    assert_eq!(
        refused(task_type(
            false,
            &json!({"authority": {"checks": [{"source": "/a", "action": "read"}]}})
        )),
        "authority.checks[0].resource_type"
    );
}

#[test]
fn malformed_and_unknown_settings_are_refused() {
    assert_eq!(refused(task_type(true, &json!({"lease": 5}))), "lease");
    assert_eq!(refused(task_type(true, &json!([]))), "traits");
    assert_eq!(
        refused(task_type(true, &json!({"timeouts": {"start": 5}}))),
        "timeouts.start"
    );
    assert_eq!(
        refused(task_type(
            true,
            &json!({"timeouts": {"execution_timeout_secs": 0}})
        )),
        "timeouts.execution_timeout_secs"
    );
    assert_eq!(
        refused(task_type(
            true,
            &json!({"timeouts": {"execution_timeout_secs": -1}})
        )),
        "timeouts.execution_timeout_secs"
    );
    assert_eq!(
        refused(task_type(
            true,
            &json!({"timeouts": {"execution_timeout_secs": "60"}})
        )),
        "timeouts.execution_timeout_secs"
    );
    assert_eq!(
        refused(task_type(
            true,
            &json!({"retry_policy": {"strategy": "fixed"}})
        )),
        "retry_policy.max_retries"
    );
    let policy = |extra: Value| {
        let mut base = json!({"max_retries": 1, "strategy": "fixed", "base_interval_secs": 1, "max_interval_secs": 5});
        for (key, value) in extra.as_object().expect("an object") {
            base[key] = value.clone();
        }
        json!({"retry_policy": base})
    };
    assert_eq!(
        refused(task_type(true, &policy(json!({"strategy": "random"})))),
        "retry_policy.strategy"
    );
    assert_eq!(
        refused(task_type(true, &policy(json!({"base_interval_secs": 6})))),
        "retry_policy.base_interval_secs"
    );
    assert_eq!(
        refused(task_type(true, &policy(json!({"jitter_factor": 1.5})))),
        "retry_policy.jitter_factor"
    );
    assert_eq!(
        refused(task_type(
            true,
            &policy(json!({"non_retryable_codes": [1]}))
        )),
        "retry_policy.non_retryable_codes"
    );
    assert_eq!(
        refused(task_type(true, &json!({"progress_events": "some"}))),
        "progress_events"
    );
}

#[test]
fn traits_of_later_phases_are_recorded() {
    let ty = task_type(
        false,
        &json!({"dedup": {"key_fields": ["/a"]}, "max_active_children": 5, "progress_events": "all",
                "license": null}),
    )
    .expect("accepted");
    assert_eq!(
        ty.later_phase_traits,
        vec!["dedup", "max_active_children", "progress_events"]
    );
}

fn queue(body: &Value) -> Result<QueueSettings, SettingError> {
    parse_queue(
        "gts.cf.core.tasks.queue.v1~acme.app.jobs.main.v1",
        Uuid::nil(),
        body,
        &limits(),
    )
}

#[test]
fn the_built_in_queues_are_accepted() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/schemas/instances");
    for (name, kind) in [
        ("default", QueueKind::Standard),
        ("system", QueueKind::Standard),
        ("dead_letter", QueueKind::DeadLetter),
    ] {
        let id = format!("gts.cf.core.tasks.queue.v1~cf.core.tasks.{name}.v1");
        let text =
            std::fs::read_to_string(format!("{dir}/{id}.json")).expect("the document exists");
        let body: Value = serde_json::from_str(&text).expect("JSON");
        let settings = parse_queue(&id, Uuid::nil(), &body, &limits())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(settings.kind, kind, "{name}");
        assert_eq!(settings.id, id);
    }
}

#[test]
fn the_settings_of_a_queue_are_read() {
    let q = queue(&json!({"id": "x"})).expect("accepted");
    assert_eq!(q.kind, QueueKind::Standard);
    assert_eq!(q.order, QueueOrder::RoundRobin);
    assert!(!q.platform_operated);
    assert_eq!(q.default_priority, 100);
    assert_eq!(
        (q.global_concurrency_limit, q.max_queue_depth),
        (None, None)
    );
    assert!(q.accepts("gts.cf.core.tasks.task.v1~anything.at.all.x.v1~"));

    let q = queue(&json!({
        "kind": "dispatch", "tenant_fairness": "fifo", "operated_by": "platform",
        "global_concurrency_limit": 50, "per_tenant_concurrency_limit": 0, "default_priority": 0,
        "queue_max_queue_depth": 0, "timeouts": {"heartbeat_timeout_secs": 15},
        "accepted_types": ["gts.cf.core.tasks.task.v1~acme.app.jobs."]
    }))
    .expect("accepted");
    assert_eq!(q.order, QueueOrder::Fifo);
    assert!(q.platform_operated);
    assert_eq!(q.global_concurrency_limit, Some(50));
    assert_eq!(q.per_tenant_concurrency_limit, None);
    assert_eq!(q.default_priority, 0);
    assert_eq!(q.max_queue_depth, Some(0));
    assert!(q.accepts("gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~"));
    assert!(!q.accepts("gts.cf.core.tasks.task.v1~other.app.jobs.export.v1~"));
}

#[test]
fn a_queue_outside_the_limits_is_refused() {
    assert_eq!(
        refused(queue(&json!({"default_priority": 1001}))),
        "default_priority"
    );
    assert_eq!(refused(queue(&json!({"kind": "priority"}))), "kind");
    assert_eq!(
        refused(queue(&json!({"tenant_fairness": "random"}))),
        "tenant_fairness"
    );
    assert_eq!(
        refused(queue(&json!({"operated_by": "nobody"}))),
        "operated_by"
    );
    assert_eq!(refused(queue(&json!({"weight": 3}))), "weight");
    assert_eq!(
        refused(queue(&json!({"timeouts": {"heartbeat_timeout_secs": 5}}))),
        "timeouts.heartbeat_timeout_secs"
    );
    assert_eq!(
        refused(queue(
            &json!({"timeouts": {"execution_timeout_secs": 100_000}})
        )),
        "timeouts.execution_timeout_secs"
    );
    assert_eq!(
        refused(queue(&json!({"queue_max_queue_depth": -1}))),
        "queue_max_queue_depth"
    );
    assert_eq!(
        refused(queue(&json!({"accepted_types": "all"}))),
        "accepted_types"
    );
    assert_eq!(refused(queue(&json!("a queue"))), "queue");
}

#[test]
fn an_entry_type_needs_an_object_schema() {
    let ok = parse_entry_type(
        "gts.cf.core.tasks.entry.v1~a.b.c.d.v1~",
        Uuid::nil(),
        &json!({"type": "object"}),
    );
    assert!(ok.is_ok());
    assert_eq!(
        refused(parse_entry_type("x", Uuid::nil(), &json!(true))),
        "schema"
    );
}

#[test]
fn the_traits_of_work_that_runs_elsewhere_are_read() {
    let plain = task_type(true, &json!({})).expect("accepted");
    assert!(!plain.registered);
    assert_eq!((plain.on_worker_lost, plain.worker_cancel), (None, None));

    let ty = task_type(
        false,
        &json!({"registered": true, "on_worker_lost": "end", "worker_cancel": "allowed"}),
    )
    .expect("accepted");
    assert!(ty.registered);
    assert_eq!(ty.on_worker_lost, Some(OnWorkerLost::End));
    assert_eq!(ty.worker_cancel, Some(WorkerCancel::Allowed));

    let ty = task_type(
        true,
        &json!({"on_worker_lost": "requeue", "worker_cancel": "forbidden"}),
    )
    .expect("accepted");
    assert_eq!(ty.on_worker_lost, Some(OnWorkerLost::Requeue));
    assert_eq!(ty.worker_cancel, Some(WorkerCancel::Forbidden));

    // The registry fills in the default of `on_worker_lost`; a registered
    // type is accepted with it, and its tasks end all the same.
    let ty = task_type(
        false,
        &json!({"registered": true, "on_worker_lost": "requeue"}),
    )
    .expect("accepted");
    assert!(ty.registered);
    assert_eq!(
        refused(task_type(false, &json!({"registered": "yes"}))),
        "registered"
    );
    assert_eq!(
        refused(task_type(false, &json!({"on_worker_lost": "drop"}))),
        "on_worker_lost"
    );
    assert_eq!(
        refused(task_type(false, &json!({"worker_cancel": true}))),
        "worker_cancel"
    );
}

#[test]
fn a_long_lease_is_allowed_up_to_the_limit_of_the_class() {
    let lease = |tenant_owned, secs: u32| {
        task_type(
            tenant_owned,
            &json!({"timeouts": {"heartbeat_timeout_secs": secs}}),
        )
    };
    let limits = limits();
    let platform = limits.global.max_lease_secs;
    let tenant = limits.tenant_owned.max_lease_secs;
    assert!(tenant < platform);
    // Far longer than the default lease.
    assert_eq!(
        lease(false, platform)
            .expect("accepted")
            .timeouts
            .heartbeat_secs,
        Some(platform)
    );
    assert!(lease(false, platform + 1).is_err());
    assert!(lease(true, tenant).is_ok());
    assert!(lease(true, tenant + 1).is_err());
}

#[test]
fn a_type_may_keep_its_tasks_forever_only_where_its_class_may() {
    let keep = |limits: &TrustLimitsConfig, days: u32| {
        let schema = json!({"type": "object"});
        let traits = json!({"retention_days": days});
        parse_task_type(
            &TypeDocument {
                id: "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~",
                uuid: Uuid::nil(),
                revision: "7",
                tenant_owned: false,
                schema: &schema,
                traits: &traits,
            },
            limits,
        )
    };
    let mut limits = limits();
    assert_eq!(refused(keep(&limits, 0)), "retention_days");
    limits.global.max_retention_days = 0;
    assert_eq!(keep(&limits, 0).expect("accepted").retention_days, Some(0));
    assert_eq!(
        keep(&limits, 100_000).expect("accepted").retention_days,
        Some(100_000)
    );
}
