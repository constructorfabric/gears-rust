use super::*;

fn settings() -> EffectiveSettings {
    EffectiveSettings {
        queue_timeout_secs: Some(600),
        assignment_timeout_secs: 30,
        execution_timeout_secs: 3_600,
        lease_secs: 60,
        lifetime_timeout_secs: None,
        retry: RetrySettings {
            max_retries: 3,
            max_liveness_requeues: 20,
            strategy: BackoffKind::Exponential,
            base_interval_secs: 5,
            max_interval_secs: 300,
            jitter_factor: 0.2,
            non_retryable_codes: vec!["BAD_INPUT".to_owned()],
        },
        retention_days: 30,
        priority: 100,
        registered: false,
        worker_lost_ends: false,
        worker_cancel: false,
    }
}

#[test]
fn settings_survive_storage() {
    let settings = settings();
    let read = settings_from_json(
        &timeouts_to_json(&settings),
        &retry_to_json(&settings.retry),
        100,
    );
    assert_eq!(read, Ok(settings));
}

#[test]
fn unreadable_settings_are_not_guessed_and_name_the_value() {
    let settings = settings();
    let timeouts = timeouts_to_json(&settings);
    let retry = retry_to_json(&settings.retry);
    let read = |timeouts: &Value, retry: &Value| {
        settings_from_json(timeouts, retry, 0)
            .expect_err("not readable")
            .to_string()
    };
    // A value every task has is not there, or the whole document is not.
    assert_eq!(read(&json!({}), &retry), "`timeouts.assignment` is missing");
    assert_eq!(
        read(&Value::Null, &retry),
        "`timeouts.assignment` is missing"
    );
    assert_eq!(read(&timeouts, &Value::Null), "`retry.strategy` is missing");
    let mut without = retry.clone();
    without["max_retries"] = Value::Null;
    assert_eq!(read(&timeouts, &without), "`retry.max_retries` is missing");

    // A value is there and is of another kind.
    let mut wrong = retry.clone();
    wrong["strategy"] = json!("x");
    assert_eq!(
        read(&timeouts, &wrong),
        "`retry.strategy` is not a whole number from 0"
    );
    let mut wrong = retry.clone();
    wrong["non_retryable_codes"] = json!(["a", 7]);
    assert_eq!(
        read(&timeouts, &wrong),
        "`retry.non_retryable_codes` is not a list of texts"
    );
    let mut wrong = retry.clone();
    wrong["jitter"] = json!("much");
    assert_eq!(read(&timeouts, &wrong), "`retry.jitter` is not a number");
    // A value a task may be without is not passed over when it is wrong.
    let mut wrong = timeouts.clone();
    wrong["queue"] = json!(-5);
    assert_eq!(
        read(&wrong, &retry),
        "`timeouts.queue` is not a whole number from 0"
    );
    let mut wrong = timeouts;
    wrong["worker_lost_ends"] = json!("yes");
    assert_eq!(
        read(&wrong, &retry),
        "`timeouts.worker_lost_ends` is not true or false"
    );
}

#[test]
fn what_a_task_may_be_without_is_read_as_absent() {
    let settings = settings();
    let retry = retry_to_json(&settings.retry);
    let mut timeouts = timeouts_to_json(&settings);
    // No queue timeout and no lifetime, and a task stored before the
    // rules of a registered task existed.
    for field in ["queue", "lifetime"] {
        timeouts[field] = Value::Null;
    }
    let stored = timeouts.as_object_mut().expect("an object");
    for field in ["registered", "worker_lost_ends", "worker_cancel"] {
        stored.remove(field);
    }
    let read = settings_from_json(&timeouts, &retry, 100).expect("readable");
    assert_eq!(read.queue_timeout_secs, None);
    assert_eq!(read.lifetime_timeout_secs, None);
    assert!(!read.registered && !read.worker_lost_ends && !read.worker_cancel);
    assert_eq!(read.lease_secs, settings.lease_secs);
}

#[test]
fn shard_shares_add_up_to_the_limit() {
    assert_eq!(shard_shares(0, 8), vec![0]);
    assert_eq!(shard_shares(1, 8), vec![1]);
    assert_eq!(shard_shares(100, 8), vec![100]);
    assert_eq!(shard_shares(130, 8), vec![65, 65]);
    assert_eq!(shard_shares(1_000, 8).len(), 8);
    for (limit, shards) in [
        (1_000_u64, 8_u16),
        (1_003, 8),
        (129, 4),
        (10_000, 1),
        (77, 0),
    ] {
        let shares = shard_shares(limit, shards);
        assert_eq!(
            shares.iter().map(|share| u64::from(*share)).sum::<u64>(),
            limit
        );
        assert!(shares.len() <= usize::from(shards.max(1)));
    }
}
