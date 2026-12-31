use super::*;
use crate::domain::tasks::model::shard_shares;

fn key(tenant: Option<u128>, queue: u128) -> SlotKey {
    SlotKey {
        tenant: tenant.map(Uuid::from_u128),
        queue: Uuid::from_u128(queue),
    }
}

#[test]
fn a_heartbeat_is_asked_for_every_third_of_the_lease_and_never_more_often_than_every_second() {
    let secs = |lease| heartbeat_interval(lease).as_secs();
    assert_eq!((secs(30), secs(10), secs(86_400)), (10, 3, 28_800));
    // A lease under three seconds, and one that was stored as nothing.
    assert_eq!((secs(2), secs(1), secs(0)), (1, 1, 1));
}

#[test]
fn a_plan_never_gives_more_than_the_limit() {
    let mut plan = SlotPlan::new();
    let global = key(None, 1);
    assert!(!plan.knows(global));
    plan.load(global, 3, 8, &[(0, 1)]);
    assert!(plan.knows(global));
    assert_eq!(plan.share(global, 0), 3);
    assert_eq!(plan.take(&[global], 0), Some(vec![0]));
    assert_eq!(plan.take(&[global], 5), Some(vec![0]));
    assert_eq!(plan.take(&[global], 0), None);
}

#[test]
fn a_slot_is_planned_in_every_counter_or_in_none() {
    let mut plan = SlotPlan::new();
    let (global, tenant) = (key(None, 1), key(Some(7), 1));
    plan.load(global, 2, 8, &[]);
    plan.load(tenant, 1, 8, &[]);
    assert_eq!(plan.take(&[global, tenant], 0), Some(vec![0, 0]));
    // The tenant is full: the queue-wide place is not used up by the refusal.
    assert_eq!(plan.take(&[global, tenant], 0), None);
    assert_eq!(plan.take(&[global], 0), Some(vec![0]));
    assert_eq!(plan.take(&[global], 0), None);
    // A counter that was not read gives nothing.
    assert_eq!(plan.take(&[key(None, 9)], 0), None);
    // A candidate without limits needs no counter.
    assert_eq!(plan.take(&[], 0), Some(Vec::new()));
}

#[test]
fn a_large_limit_is_spread_over_shards() {
    let mut plan = SlotPlan::new();
    let global = key(None, 1);
    plan.load(global, 200, 2, &[(0, 100)]);
    assert_eq!((plan.share(global, 0), plan.share(global, 1)), (100, 100));
    // Shard 0 is full; the plan moves on to shard 1 wherever it starts.
    assert_eq!(plan.take(&[global], 0), Some(vec![1]));
    assert_eq!(plan.take(&[global], 1), Some(vec![1]));
}

#[test]
fn counters_are_ordered_queue_wide_first() {
    let mut keys = vec![key(Some(1), 2), key(None, 9), key(Some(1), 1), key(None, 3)];
    keys.sort();
    assert_eq!(
        keys,
        vec![key(None, 3), key(None, 9), key(Some(1), 1), key(Some(1), 2)]
    );
    let queue = QueuePlan {
        queue_id: Uuid::from_u128(1),
        order: QueueOrder::Fifo,
        global_limit: 0,
        tenant_limit: 5,
    };
    assert_eq!(slot_keys(&queue, Uuid::from_u128(7)), vec![key(Some(7), 1)]);
}

#[test]
fn rotation_starts_one_queue_further_each_round() {
    assert_eq!(rotate(&[1, 2, 3], 0), vec![1, 2, 3]);
    assert_eq!(rotate(&[1, 2, 3], 1), vec![2, 3, 1]);
    assert_eq!(rotate(&[1, 2, 3], 5), vec![3, 1, 2]);
    assert_eq!(rotate::<u8>(&[], 4), Vec::<u8>::new());
}

#[test]
fn places_held_in_shards_that_are_gone_count_against_the_limit() {
    // The limit was 256 in four shards of 64; now it is 100, in one shard.
    assert_eq!(shard_shares(256, 8), vec![64; 4]);
    assert_eq!(shard_shares(100, 8), vec![100]);
    let used = [(0, 30), (1, 40), (2, 20), (3, 5)];
    // 65 tasks run in shards that are gone and 30 in the one that is
    // left: five more may start.
    assert_eq!(
        shard_room(100, 8, &used),
        vec![ShardRoom { most: 35, free: 5 }]
    );
    let mut plan = SlotPlan::new();
    let global = key(None, 1);
    plan.load(global, 100, 8, &used);
    assert_eq!(plan.share(global, 0), 35, "the bound of the guarded update");
    assert!(plan.has_room(global));
    for _ in 0..5 {
        assert_eq!(plan.take(&[global], 3), Some(vec![0]));
    }
    assert_eq!(plan.take(&[global], 3), None);
    assert!(!plan.has_room(global));

    // When more run than the limit allows, nothing starts.
    let crowded = [(0, 30), (1, 64), (2, 64), (3, 64)];
    assert_eq!(
        shard_room(100, 8, &crowded),
        vec![ShardRoom { most: 30, free: 0 }]
    );
}

#[test]
fn a_shard_above_its_new_share_takes_room_from_the_others() {
    // The limit was 512 in four shards of 128; now it is 256, in four
    // shards of 64. The first shard holds 36 more than its new share.
    assert_eq!(shard_shares(256, 4), vec![64; 4]);
    let used = [(0, 100), (1, 20), (2, 64)];
    assert_eq!(
        shard_room(256, 4, &used),
        vec![
            ShardRoom { most: 64, free: 0 },
            // Free for 44, less the 36: the lowest shard with room gives
            // them up.
            ShardRoom { most: 28, free: 8 },
            ShardRoom { most: 64, free: 0 },
            ShardRoom { most: 64, free: 64 },
        ]
    );
    // A counter in its layout is not changed by the rule.
    assert_eq!(
        shard_room(256, 4, &[(0, 64), (1, 20)]),
        vec![
            ShardRoom { most: 64, free: 0 },
            ShardRoom { most: 64, free: 44 },
            ShardRoom { most: 64, free: 64 },
            ShardRoom { most: 64, free: 64 },
        ]
    );
}

#[test]
fn a_counter_is_never_filled_above_its_limit_whatever_was_held_before() {
    // Every mix of an old layout and a new one: what is held and what
    // may still start add up to the limit exactly, or nothing may start.
    let mut seed = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    for limit in [1_u64, 3, 63, 64, 100, 128, 200, 256, 1000, 4096] {
        for max_shards in [1_u16, 2, 8, 64] {
            for _ in 0..200 {
                let old_layout = next(12) + 1;
                let used: Vec<(i16, i32)> = (0..old_layout)
                    .map(|shard| {
                        let held = next(3) * next(120);
                        (
                            i16::try_from(shard).expect("a shard"),
                            i32::try_from(held).expect("a count"),
                        )
                    })
                    .collect();
                let held: u64 = used
                    .iter()
                    .map(|(_, used)| u64::try_from(*used).expect("a count"))
                    .sum();
                let rooms = shard_room(limit, max_shards, &used);
                let shares = shard_shares(limit, max_shards);
                assert_eq!(rooms.len(), shares.len());
                let free: u64 = rooms.iter().map(|room| u64::from(room.free)).sum();
                assert_eq!(
                    free,
                    limit.saturating_sub(held),
                    "{limit} in {max_shards}: {used:?}"
                );
                for ((room, share), index) in rooms.iter().zip(&shares).zip(0_i16..) {
                    let here = used
                        .iter()
                        .find(|(shard, _)| *shard == index)
                        .map_or(0, |(_, used)| u32::try_from(*used).expect("a count"));
                    assert!(room.most <= *share, "{used:?}");
                    assert_eq!(room.free, room.most.saturating_sub(here), "{used:?}");
                }
            }
        }
    }
}

#[test]
fn room_is_given_up_in_the_lowest_shards_first() {
    // Ten tasks run in a shard that is gone. The places they take away
    // are kept back in the lowest shards that are free, so a caller keeps
    // back all the room of every shard below the first one it adds to.
    assert_eq!(shard_shares(128, 8), vec![64; 2]);
    assert_eq!(
        shard_room(128, 8, &[(0, 60), (1, 0), (5, 10)]),
        vec![
            ShardRoom { most: 60, free: 0 },
            ShardRoom { most: 58, free: 58 },
        ]
    );
    // Four tasks of the first shard ended since.
    assert_eq!(
        shard_room(128, 8, &[(0, 56), (1, 0), (5, 10)]),
        vec![
            ShardRoom { most: 56, free: 0 },
            ShardRoom { most: 62, free: 62 },
        ]
    );
    // A shard that is not free is not written to, also when its bound
    // would allow it after a task ended: `free` says where to add.
    // (Two callers may get different bounds for one shard, as the second
    // shard above shows: 58 and 62. Both are safe.)
    assert_eq!(
        shard_room(128, 8, &[(0, 20), (1, 64), (5, 10)]),
        vec![
            ShardRoom { most: 54, free: 34 },
            ShardRoom { most: 64, free: 0 },
        ]
    );
}

#[test]
fn the_two_examples_of_a_changed_limit_stay_within_the_limit() {
    // A limit of 512 in eight shards of 64, all in use, is lowered to
    // 500: seven shards. The eighth still holds 64, so nothing starts
    // before 12 tasks ended.
    assert_eq!(shard_shares(500, 8), vec![72, 72, 72, 71, 71, 71, 71]);
    let used: Vec<(i16, i32)> = (0..8).map(|shard| (shard, 64)).collect();
    let rooms = shard_room(500, 8, &used);
    assert!(rooms.iter().all(|room| room.free == 0), "{rooms:?}");
    // Twenty tasks ended in the shard that is gone: eight may start.
    let mut later = used;
    later[7].1 = 44;
    let free: u32 = shard_room(500, 8, &later)
        .iter()
        .map(|room| room.free)
        .sum();
    assert_eq!(free, 500 - (7 * 64 + 44));

    // A limit of 100 in one shard, all in use, is raised to 200: three
    // shards. The first holds 33 more than its new share of 67.
    assert_eq!(shard_shares(200, 8), vec![67, 67, 66]);
    assert_eq!(
        shard_room(200, 8, &[(0, 100)]),
        vec![
            ShardRoom { most: 67, free: 0 },
            ShardRoom { most: 34, free: 34 },
            ShardRoom { most: 66, free: 66 },
        ]
    );
}
