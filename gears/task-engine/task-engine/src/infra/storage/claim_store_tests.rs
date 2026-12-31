use super::*;
use crate::domain::dispatch::SlotKey;

fn queue(global_limit: u64, tenant_limit: u64) -> QueuePlan {
    QueuePlan {
        queue_id: Uuid::from_u128(1),
        order: QueueOrder::Fifo,
        global_limit,
        tenant_limit,
    }
}

fn task(id: u128, tenant: Uuid) -> Candidate {
    Candidate {
        task_id: Uuid::from_u128(id),
        tenant_id: tenant,
        queue_id: Uuid::from_u128(1),
        priority: 100,
        created_at: OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("a time"),
        backlog_shard: None,
        resume_pending: false,
    }
}

#[test]
fn the_first_read_of_critical_tasks_is_as_long_as_the_claim_and_the_next_are_bounded() {
    let queue = queue(0, 2);
    let tenant = Uuid::from_u128(7);
    let mut stream = CriticalStream::of(&queue);
    // The first read does not come out of the rows for further reads.
    assert_eq!(stream.page(3, 0, true), Some(3));
    stream.take_in(vec![task(1, tenant), task(2, tenant), task(3, tenant)], 3);
    assert_eq!(stream.after.map(|(_, id)| id), Some(Uuid::from_u128(3)));
    // Nothing is read while tasks wait to be looked at.
    stream.left_out = true;
    assert_eq!(stream.page(3, CRITICAL_MORE_ROWS_MAX, true), None);
    stream.ahead.clear();
    // Nothing more is read for a claim that has what it wants, or from a
    // queue that left no task out: spares cost no read.
    assert_eq!(stream.page(3, CRITICAL_MORE_ROWS_MAX, false), None);
    stream.left_out = false;
    assert_eq!(stream.page(3, CRITICAL_MORE_ROWS_MAX, true), None);
    stream.left_out = true;
    // A further read is longer than a small claim wants, and never more
    // than what is left for further reads.
    assert_eq!(
        stream.page(1, CRITICAL_MORE_ROWS_MAX, true),
        Some(CRITICAL_PAGE_MIN)
    );
    assert_eq!(stream.page(100, CRITICAL_MORE_ROWS_MAX, true), Some(100));
    assert_eq!(stream.page(100, 40, true), Some(40));
    assert_eq!(stream.page(1, 0, true), None);
    // A read that came back short was the last of its queue.
    stream.take_in(vec![task(4, tenant)], CRITICAL_PAGE_MIN);
    stream.ahead.clear();
    assert_eq!(stream.page(1, CRITICAL_MORE_ROWS_MAX, true), None);
}

#[test]
fn a_full_tenant_is_left_out_of_the_next_reads_and_a_full_queue_gives_no_more() {
    let queue = queue(3, 2);
    let (busy, other) = (Uuid::from_u128(7), Uuid::from_u128(8));
    let global = SlotKey {
        tenant: None,
        queue: queue.queue_id,
    };
    let of = |tenant| SlotKey {
        tenant: Some(tenant),
        queue: queue.queue_id,
    };
    let mut plan = SlotPlan::new();
    plan.load(global, 3, 8, &[(0, 2)]);
    plan.load(of(busy), 2, 8, &[(0, 2)]);
    plan.load(of(other), 2, 8, &[]);

    let mut stream = CriticalStream::of(&queue);
    stream.take_in(vec![task(1, busy), task(2, other)], 2);
    // A task that was not taken for another reason changes nothing.
    stream.note_full(&plan, other);
    assert!(stream.full_tenants.is_empty() && stream.open && !stream.left_out);
    // The tenant is at its limit: its tasks are not read again.
    stream.note_full(&plan, busy);
    stream.note_full(&plan, busy);
    assert_eq!(stream.full_tenants, vec![busy]);
    assert!(stream.open && stream.left_out);
    assert_eq!(stream.ahead.len(), 2);

    // The queue is at its limit: the claim is done with it.
    assert_eq!(plan.take(&[global, of(other)], 0), Some(vec![0, 0]));
    stream.note_full(&plan, other);
    assert!(!stream.open);
    assert!(stream.ahead.is_empty());
    assert_eq!(stream.page(5, CRITICAL_MORE_ROWS_MAX, true), None);
}

#[test]
fn a_claim_reads_no_further_once_it_met_more_full_tenants_than_it_leaves_out() {
    let queue = queue(0, 1);
    let mut plan = SlotPlan::new();
    let mut stream = CriticalStream::of(&queue);
    let mut full = |stream: &mut CriticalStream<'_>, n: u128| {
        let tenant = Uuid::from_u128(100 + n);
        let key = SlotKey {
            tenant: Some(tenant),
            queue: queue.queue_id,
        };
        plan.load(key, 1, 8, &[(0, 1)]);
        stream.note_full(&plan, tenant);
    };
    stream.take_in(vec![task(1, Uuid::from_u128(1))], 1);
    for n in 0..32 {
        full(&mut stream, n);
    }
    assert_eq!(stream.full_tenants.len(), FULL_TENANTS_MAX);
    assert!(stream.open);
    // One more: each tenant met costs a read of its counter, so the claim
    // stops reading. What it read already is still looked at.
    full(&mut stream, 32);
    assert_eq!(stream.full_tenants.len(), FULL_TENANTS_MAX);
    assert!(!stream.open);
    assert_eq!(stream.ahead.len(), 1);
}

#[test]
fn a_task_that_was_not_planned_names_the_limit_that_kept_it() {
    let queue = queue(2, 1);
    let (busy, other) = (Uuid::from_u128(7), Uuid::from_u128(8));
    let queue_key = SlotKey {
        tenant: None,
        queue: queue.queue_id,
    };
    let key_of = |tenant| SlotKey {
        tenant: Some(tenant),
        queue: queue.queue_id,
    };
    let mut plan = SlotPlan::new();
    // A counter that was not read yet keeps nothing.
    assert_eq!(full_of(&plan, &queue, busy), Full::Neither);
    plan.load(queue_key, 2, 8, &[(0, 1)]);
    plan.load(key_of(busy), 1, 8, &[(0, 1)]);
    plan.load(key_of(other), 1, 8, &[]);
    assert_eq!(full_of(&plan, &queue, busy), Full::Tenant);
    assert_eq!(full_of(&plan, &queue, other), Full::Neither);
    // The last place of the queue goes: the queue is what is full, for
    // every tenant, also for one that is at its own limit too.
    assert!(plan.take(&[queue_key, key_of(other)], 0).is_some());
    assert_eq!(full_of(&plan, &queue, other), Full::Queue);
    assert_eq!(full_of(&plan, &queue, busy), Full::Queue);
    // A queue without limits keeps no task.
    assert_eq!(full_of(&plan, &self::queue(0, 0), busy), Full::Neither);
}
