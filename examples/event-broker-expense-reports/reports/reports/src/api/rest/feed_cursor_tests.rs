use std::time::Duration;

use event_broker_sdk::{
    CommitOffset, ConsumerGroupId, ConsumerRuntimeEvent, ConsumerRuntimeListener, GtsInstanceId,
    OffsetStore, Position, Sequence, SubscriptionId, gts_id,
};
use sea_orm::sea_query::prelude::{DateTime, Utc};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use uuid::{Uuid, uuid};

use super::super::feed::{CursorLine, FeedFrame};
use super::{FeedCaller, FeedConsumer, FeedCursor, FeedStart};
use crate::worker::logged;

const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");
const GROUP: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000001"));
const SUBSCRIPTION: SubscriptionId = SubscriptionId(uuid!("5a000000-0000-4000-8000-000000000001"));

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const ALICE: Uuid = uuid!("11000000-0000-4000-8000-000000000001");

/// The frames a test's mailbox holds, as a feed's does.
const MAILBOX: usize = 16;

/// The bound on a `load_position` whose feed is gone. A closed mailbox
/// answers a send at once and the store makes no other await; 5 s only turns
/// a hang into a failed assert.
const BOUND: Duration = Duration::from_secs(5);

/// The reset line the store logs.
const REFUSED: &str = "feed cursor refused by the broker; reading from earliest";

/// Alice, of tenant A, as the feed's caller.
const ALICE_CALLER: FeedCaller = FeedCaller {
    tenant: TENANT_A,
    owner: ALICE,
};

/// An instant written as RFC 3339, in UTC.
fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap_or_else(|error| panic!("parse {text}: {error}"))
        .to_utc()
}

/// A cursor line the page sent.
fn line(text: &str) -> CursorLine {
    CursorLine::parse(text).unwrap_or_else(|| panic!("{text} is a cursor line"))
}

/// The event the SDK emits before each re-JOIN.
fn rejoining() -> ConsumerRuntimeEvent {
    ConsumerRuntimeEvent::SubscriptionRejoining {
        consumer_group: GROUP,
        previous_subscription: SUBSCRIPTION,
    }
}

/// Where `cursor` starts `partition` of `topic`, the error as text.
async fn load(
    cursor: &FeedCursor,
    topic: &GtsInstanceId,
    partition: u32,
) -> Result<Position, String> {
    cursor
        .load_position(&GROUP, topic, partition)
        .await
        .map_err(|error| error.to_string())
}

/// Commits `offset` on `partition` of `topic` to `cursor`, the error as text.
async fn commit(
    cursor: &FeedCursor,
    topic: &GtsInstanceId,
    partition: u32,
    offset: i64,
) -> Result<(), String> {
    cursor
        .commit(&GROUP, topic, partition, Sequence::assigned(offset))
        .await
        .map_err(|error| error.to_string())
}

/// Hands `cursor` the SDK's `SubscriptionRejoining`, the error as text.
async fn rejoin(cursor: &FeedCursor) -> Result<(), String> {
    cursor
        .on_consumer_event(&rejoining())
        .await
        .map_err(|error| error.to_string())
}

/// A first open from `since` 10:00:00 answers every partition
/// `At(09:59:55)`. After commits of 7 then 4 on partition 5, partition 5
/// answers `Exact(7)`, the larger, and partition 0 still `At(09:59:55)`.
#[tokio::test]
async fn a_first_open_starts_every_partition_five_seconds_before_since_and_commits_keep_the_max() {
    let topic = GtsInstanceId::new(
        gts_id!("cf.core.events.topic.v1~"),
        "fabrikam.finance.reports.events.v1",
    );
    let (mailbox, _frames) = mpsc::channel(MAILBOX);
    let cursor = FeedCursor::new(
        FeedStart::new(
            FeedConsumer::MyReports,
            instant("2026-12-03T10:00:00Z"),
            &CursorLine::empty(),
        ),
        ALICE_CALLER,
        mailbox,
    );
    let load = |partition| {
        let (cursor, topic) = (&cursor, &topic);
        async move {
            cursor
                .load_position(&GROUP, topic, partition)
                .await
                .map_err(|error| error.to_string())
        }
    };
    let five_seconds_before = Position::At(instant("2026-12-03T09:59:55Z"));

    assert_eq!(
        (load(0).await, load(5).await),
        (
            Ok(five_seconds_before.clone()),
            Ok(five_seconds_before.clone())
        )
    );

    let commits = (
        cursor
            .commit(&GROUP, &topic, 5, Sequence::assigned(7))
            .await
            .map_err(|error| error.to_string()),
        cursor
            .commit(&GROUP, &topic, 5, Sequence::assigned(4))
            .await
            .map_err(|error| error.to_string()),
    );
    assert_eq!(commits, (Ok(()), Ok(())));
    assert_eq!(
        (load(0).await, load(5).await),
        (
            Ok(five_seconds_before),
            Ok(Position::Exact(Sequence::assigned(7)))
        )
    );
}

/// A resume from `since` 10:00:00 with the line `5.17.18`: `my_reports`
/// starts partition 5 after 17 (`Exact(17)`) and partition 0 at
/// `At(09:59:55)`; `tenant_activity` starts partition 5 after 18. With the
/// line `5.-.18`, `my_reports` starts partition 5 at `At(09:59:55)`. A commit
/// of 20 on partition 5 of the `5.17.18` `my_reports` store beats the line:
/// partition 5 answers `Exact(20)`.
#[tokio::test]
async fn a_resumed_feed_starts_the_cursors_partition_after_its_position_and_every_other_at_since() {
    let topic = GtsInstanceId::new(
        gts_id!("cf.core.events.topic.v1~"),
        "fabrikam.finance.reports.events.v1",
    );
    let since = instant("2026-12-03T10:00:00Z");
    let line =
        |text: &str| CursorLine::parse(text).unwrap_or_else(|| panic!("{text} is a cursor line"));
    let resumed = line("5.17.18");
    let no_ready = line("5.-.18");
    let (mailbox, _frames) = mpsc::channel(MAILBOX);
    let my_reports = FeedCursor::new(
        FeedStart::new(FeedConsumer::MyReports, since, &resumed),
        ALICE_CALLER,
        mailbox.clone(),
    );
    let tenant_activity = FeedCursor::new(
        FeedStart::new(FeedConsumer::TenantActivity, since, &resumed),
        ALICE_CALLER,
        mailbox.clone(),
    );
    let my_reports_no_ready = FeedCursor::new(
        FeedStart::new(FeedConsumer::MyReports, since, &no_ready),
        ALICE_CALLER,
        mailbox,
    );
    let five_seconds_before = Position::At(instant("2026-12-03T09:59:55Z"));

    assert_eq!(
        (
            load(&my_reports, &topic, 5).await,
            load(&my_reports, &topic, 0).await,
            load(&tenant_activity, &topic, 5).await,
            load(&tenant_activity, &topic, 0).await,
            load(&my_reports_no_ready, &topic, 5).await,
        ),
        (
            Ok(Position::Exact(Sequence::assigned(17))),
            Ok(five_seconds_before.clone()),
            Ok(Position::Exact(Sequence::assigned(18))),
            Ok(five_seconds_before.clone()),
            Ok(five_seconds_before),
        )
    );

    let committed = my_reports
        .commit(&GROUP, &topic, 5, Sequence::assigned(20))
        .await
        .map_err(|error| error.to_string());
    assert_eq!(committed, Ok(()));
    assert_eq!(
        load(&my_reports, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(20)))
    );
}

/// `my_reports` resumes from the line `5.17.18` and `since` 10:00:00:
/// partition 5 answers `Exact(17)`. The SDK then re-JOINs before any commit,
/// so the broker refused that SEEK. The store owes the page a reset but says
/// nothing yet; the re-JOIN's load of partition 5 pushes exactly one
/// `cursor_reset` for `my_reports` into the mailbox before it answers
/// `Earliest`. Partition 0 still answers `At(09:59:55)`; partition 5 answers
/// `Earliest` again with no second frame. One info line names the caller,
/// the consumer and the partition, never the cursor.
#[tokio::test]
async fn a_refused_exact_resets_its_partition_to_earliest_and_announces_it_before_the_seek() {
    // Installs the capture before the first line is logged.
    logged();
    let topic = GtsInstanceId::try_new(TOPIC).expect("a valid GTS instance id");
    let (mailbox, mut frames) = mpsc::channel(MAILBOX);
    let cursor = FeedCursor::new(
        FeedStart::new(
            FeedConsumer::MyReports,
            instant("2026-12-03T10:00:00Z"),
            &line("5.17.18"),
        ),
        ALICE_CALLER,
        mailbox,
    );

    assert_eq!(
        load(&cursor, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(17)))
    );
    assert_eq!(rejoin(&cursor).await, Ok(()));
    assert_eq!(frames.try_recv(), Err(TryRecvError::Empty));

    assert_eq!(load(&cursor, &topic, 5).await, Ok(Position::Earliest));
    assert_eq!(
        frames.try_recv(),
        Ok(FeedFrame::CursorReset {
            consumer: FeedConsumer::MyReports
        })
    );
    assert_eq!(frames.try_recv(), Err(TryRecvError::Empty));

    assert_eq!(
        load(&cursor, &topic, 0).await,
        Ok(Position::At(instant("2026-12-03T09:59:55Z")))
    );
    assert_eq!(load(&cursor, &topic, 5).await, Ok(Position::Earliest));
    assert_eq!(frames.try_recv(), Err(TryRecvError::Empty));

    assert_eq!(
        logged(),
        [json!({
            "level": "INFO",
            "message": REFUSED,
            "tenant": "a0000000-0000-4000-8000-000000000001",
            "owner": "11000000-0000-4000-8000-000000000001",
            "consumer": "my_reports",
            "partitions": "[5]",
        })]
    );
}

/// `my_reports` resumes from `5.17.18`: partition 5 answers `Exact(17)`. A
/// commit of 20 on partition 5 (a stream opened after that SEEK) confirms
/// it, so the next re-JOIN resets nothing: partition 5 answers `Exact(20)`,
/// the mailbox stays empty and nothing is logged. That `Exact(20)` is
/// unconfirmed in turn; a re-JOIN before any commit resets partition 5 to
/// `Earliest`, dropping the commit. A later commit of 3, lower than the
/// dropped 20, then answers `Exact(3)`: the commit ends the reset.
#[tokio::test]
async fn a_commit_confirms_an_exact_so_a_later_rejoin_resets_nothing() {
    // Installs the capture before the first line is logged.
    logged();
    let topic = GtsInstanceId::try_new(TOPIC).expect("a valid GTS instance id");
    let (mailbox, mut frames) = mpsc::channel(MAILBOX);
    let cursor = FeedCursor::new(
        FeedStart::new(
            FeedConsumer::MyReports,
            instant("2026-12-03T10:00:00Z"),
            &line("5.17.18"),
        ),
        ALICE_CALLER,
        mailbox,
    );

    assert_eq!(
        load(&cursor, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(17)))
    );
    assert_eq!(commit(&cursor, &topic, 5, 20).await, Ok(()));
    assert_eq!(rejoin(&cursor).await, Ok(()));
    assert_eq!(
        load(&cursor, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(20)))
    );
    assert_eq!(frames.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(logged(), Vec::<serde_json::Value>::new());

    assert_eq!(rejoin(&cursor).await, Ok(()));
    assert_eq!(load(&cursor, &topic, 5).await, Ok(Position::Earliest));
    assert_eq!(
        frames.try_recv(),
        Ok(FeedFrame::CursorReset {
            consumer: FeedConsumer::MyReports
        })
    );
    assert_eq!(commit(&cursor, &topic, 5, 3).await, Ok(()));
    assert_eq!(
        load(&cursor, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(3)))
    );
}

/// Within one connection `my_reports` committed 20 on partition 5, so the
/// re-JOIN's load answers `Exact(20)`. The SDK's auto-commit timer then
/// commits 20 again before the next re-JOIN, which confirms the partition:
/// that re-JOIN resets nothing, though no stream opened, and the next load
/// answers `Exact(20)`, unconfirmed again. The re-JOIN after it resets
/// partition 5: `Earliest`, with one `cursor_reset`. A refusal met this way
/// is detected one re-JOIN later, and nothing is lost: the refused position
/// is asked for once more.
#[tokio::test]
async fn an_auto_commit_before_the_rejoin_delays_the_reset_by_one_round() {
    let topic = GtsInstanceId::try_new(TOPIC).expect("a valid GTS instance id");
    let (mailbox, mut frames) = mpsc::channel(MAILBOX);
    let cursor = FeedCursor::new(
        FeedStart::new(
            FeedConsumer::MyReports,
            instant("2026-12-03T10:00:00Z"),
            &CursorLine::empty(),
        ),
        ALICE_CALLER,
        mailbox,
    );

    assert_eq!(commit(&cursor, &topic, 5, 20).await, Ok(()));
    assert_eq!(
        load(&cursor, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(20)))
    );
    assert_eq!(commit(&cursor, &topic, 5, 20).await, Ok(()));
    assert_eq!(rejoin(&cursor).await, Ok(()));
    assert_eq!(frames.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(
        load(&cursor, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(20)))
    );

    assert_eq!(rejoin(&cursor).await, Ok(()));
    assert_eq!(load(&cursor, &topic, 5).await, Ok(Position::Earliest));
    assert_eq!(
        (frames.try_recv(), frames.try_recv()),
        (
            Ok(FeedFrame::CursorReset {
                consumer: FeedConsumer::MyReports
            }),
            Err(TryRecvError::Empty)
        )
    );
}

/// The feed's response is gone: its mailbox has no receiver. `my_reports`
/// resumes from `5.17.18`, partition 5 answers `Exact(17)`, and a re-JOIN
/// resets it. The re-JOIN's load still answers `Earliest`, within
/// [`BOUND`]: the reset it owes has no page to go to, and neither fails nor
/// holds the load.
#[tokio::test]
async fn a_reset_owed_to_a_closed_feed_still_answers_earliest() {
    let topic = GtsInstanceId::try_new(TOPIC).expect("a valid GTS instance id");
    let (mailbox, frames) = mpsc::channel(MAILBOX);
    drop(frames);
    let cursor = FeedCursor::new(
        FeedStart::new(
            FeedConsumer::MyReports,
            instant("2026-12-03T10:00:00Z"),
            &line("5.17.18"),
        ),
        ALICE_CALLER,
        mailbox,
    );

    assert_eq!(
        load(&cursor, &topic, 5).await,
        Ok(Position::Exact(Sequence::assigned(17)))
    );
    assert_eq!(rejoin(&cursor).await, Ok(()));
    assert_eq!(
        tokio::time::timeout(BOUND, load(&cursor, &topic, 5))
            .await
            .map_err(|_| format!("no answer within {BOUND:?}")),
        Ok(Ok(Position::Earliest))
    );
}
