use super::*;
use uuid::{NoContext, Timestamp};

fn v7_at(days: u64) -> Uuid {
    Uuid::new_v7(Timestamp::from_unix(NoContext, days * 86_400, 0))
}

#[test]
fn the_creation_time_is_read_from_a_v7_identifier_only() {
    let id = v7_at(20_000);
    assert_eq!(created_at_millis(id), Some(20_000 * 86_400_000));
    assert_eq!(created_at_millis(Uuid::new_v4()), None);
    assert_eq!(created_at_millis(Uuid::nil()), None);
    assert_eq!(ring_slot(Uuid::new_v4(), &RingConfig::default()), None);
}

#[test]
fn the_ring_slot_follows_the_bucket() {
    let ring = RingConfig::default();
    // 20_000 days = bucket 2857 (7-day buckets), slot 2857 mod 28 = 1.
    assert_eq!(bucket_of_id(v7_at(20_000), &ring), Some(2857));
    assert_eq!(ring_slot(v7_at(20_000), &ring), Some(1));
    // The whole bucket shares the slot; the next day starts the next slot.
    assert_eq!(ring_slot(v7_at(20_005), &ring), Some(1));
    assert_eq!(ring_slot(v7_at(20_006), &ring), Some(2));
    // After `ring_slots` buckets the slot is used again.
    assert_eq!(ring_slot(v7_at(20_000 + 7 * 28), &ring), Some(1));
}

#[test]
fn every_slot_is_inside_the_ring() {
    let ring = RingConfig {
        bucket_days: 1,
        ring_slots: 5,
    };
    for day in 0..40 {
        let slot = ring_slot(v7_at(19_000 + day), &ring).expect("a v7 identifier has a slot");
        assert!((0..5).contains(&slot));
        assert_eq!(u64::try_from(slot).ok(), Some((19_000 + day) % 5));
    }
}

#[test]
fn a_timestamp_and_an_identifier_of_the_same_moment_agree() {
    let ring = RingConfig::default();
    let at = OffsetDateTime::from_unix_timestamp(20_003 * 86_400 + 5).expect("a valid time");
    assert_eq!(
        Some(bucket_of(at, &ring)),
        bucket_of_id(v7_at(20_003), &ring)
    );
    let before_epoch = OffsetDateTime::from_unix_timestamp(-5).expect("a valid time");
    assert_eq!(bucket_of(before_epoch, &ring), 0);
}

#[test]
fn the_background_slot_is_stable_and_in_range() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..4_000 {
        let id = Uuid::now_v7();
        let slot = bg_slot(id);
        assert!((0..1024).contains(&slot));
        assert_eq!(slot, bg_slot(id));
        seen.insert(slot);
    }
    // Identifiers of one moment are spread over the slots.
    assert!(seen.len() > 900, "only {} slots used", seen.len());
}

#[test]
fn the_shards_cover_every_slot_once() {
    for shards in [1_u16, 2, 3, 16, 100, 1024] {
        let mut next = 0_i16;
        for shard in 0..shards {
            let (first, last) = bg_slot_range(shard, shards).expect("the shard exists");
            assert_eq!(first, next, "shards={shards} shard={shard}");
            assert!(last >= first);
            next = last + 1;
        }
        assert_eq!(next, 1024, "shards={shards}");
    }
    assert_eq!(bg_slot_range(16, 16), None);
    assert_eq!(bg_slot_range(0, 0), None);
    assert_eq!(bg_slot_range(0, 1025), None);
}
