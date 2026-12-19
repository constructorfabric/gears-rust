//! `RunOffsets`: which position answers an assigned partition.

use chrono::{DateTime, Utc};
use event_broker_sdk::CommitOffset;
use event_broker_sdk::ConsumerGroupId;
use event_broker_sdk::GtsInstanceId;
use event_broker_sdk::OffsetStore;
use event_broker_sdk::Position;
use event_broker_sdk::Sequence;
use toolkit_gts::gts_id;

use super::RunOffsets;

const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1");
const GROUP_UUID: uuid::Uuid = uuid::Uuid::from_u128(0x0193_abcd);

fn group() -> ConsumerGroupId {
    ConsumerGroupId::new(GROUP_UUID)
}

fn at() -> DateTime<Utc> {
    "2026-12-03T10:00:00Z"
        .parse()
        .expect("the fixed instant parses")
}

#[tokio::test]
async fn a_committed_offset_wins_over_the_from_entry() {
    let offsets = RunOffsets::new(
        Position::Latest,
        [(
            (
                GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
                3,
            ),
            Sequence::assigned(41),
        )],
    );
    offsets
        .commit(
            &group(),
            &GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
            3,
            Sequence::assigned(42),
        )
        .await
        .expect("the commit persists");

    let position = offsets
        .load_position(
            &group(),
            &GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
            3,
        )
        .await
        .expect("the position loads");
    assert_eq!(position, Position::Exact(Sequence::assigned(42)));
}

#[tokio::test]
async fn an_uncommitted_partition_uses_its_from_entry() {
    let with_entry = RunOffsets::new(
        Position::Latest,
        [(
            (
                GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
                7,
            ),
            Sequence::assigned(9),
        )],
    );
    let position = with_entry
        .load_position(
            &group(),
            &GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
            7,
        )
        .await
        .expect("the position loads");
    assert_eq!(position, Position::Exact(Sequence::assigned(9)));

    let other_partition = RunOffsets::new(
        Position::Latest,
        [(
            (
                GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
                3,
            ),
            Sequence::assigned(41),
        )],
    );
    let position = other_partition
        .load_position(
            &group(),
            &GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
            7,
        )
        .await
        .expect("the position loads");
    assert_eq!(position, Position::Latest);
}

#[tokio::test]
async fn a_partition_with_no_entry_uses_the_base_position() {
    let offsets = RunOffsets::new(
        Position::At(at()),
        [(
            (
                GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
                3,
            ),
            Sequence::assigned(41),
        )],
    );
    let position = offsets
        .load_position(
            &group(),
            &GtsInstanceId::try_new(TOPIC).expect("the topic id parses"),
            7,
        )
        .await
        .expect("the position loads");
    assert_eq!(position, Position::At(at()));
}
