use std::sync::Arc;
use std::time::Duration;

use axum::response::sse::Event;
use event_broker_sdk::{ConsumerGroupId, EventBrokerError, GtsInstanceId, Sequence, gts_id};
use futures_util::StreamExt;
use sea_orm::sea_query::prelude::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;
use toolkit_security::SecurityContext;
use uuid::{Uuid, uuid};

use super::super::dto::{FeedConsumerDto, FeedFrameDataDto};
use super::super::feed_cursor::FeedConsumer;
use super::{CursorLine, FeedClose, FeedError, FeedFrame, FeedStream, Feeds, MAILBOX, SseFrame};
use crate::worker::logged;

#[path = "feed_fake_broker.rs"]
mod fake_broker;

use fake_broker::{Call, FakeBroker};

const REPORT: Uuid = uuid!("c0000000-0000-4000-8000-000000000001");
const EVENT: Uuid = uuid!("e0000000-0000-4000-8000-000000000001");

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const ALICE: Uuid = uuid!("11000000-0000-4000-8000-000000000001");
const EMPLOYEE: &str = "gts.fabrikam.finance.reports.employee.v1~";

/// The groups the fake creates, in order: two for each feed a test opens.
const GROUP_1: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000001"));
const GROUP_2: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000002"));
const GROUP_3: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000003"));
const GROUP_4: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000004"));

/// The bound on a failed open's close reaching the fake. The close is a task
/// spawned on the test's own runtime, which runs it as soon as the test
/// awaits; it makes no call but the fake's, which answer at once. 5 s only
/// turns a close that never comes into a failed assert instead of a hang.
const CLOSE_BOUND: Duration = Duration::from_secs(5);

/// The lifetime of every feed these tests open or build.
const LIFETIME: Duration = Duration::from_secs(2);

/// How many times [`a_frame_waiting_at_the_deadline_is_not_written`] runs its
/// scenario: a select with no priority between the deadline and the mailbox
/// would write the waiting frame on about half the runs, so all 20 runs
/// miss that with probability 2^-20.
const PRIORITY_RUNS: usize = 20;

/// What the api logs when a feed reaches its lifetime.
const LIFETIME_END: &str = "feed closed at its lifetime; the page reconnects with a fresh token";

/// What the api logs for each ready report it writes to the browser.
const READY_SENT: &str = "report ready sent to the browser";

/// What the api logs for each completion it writes to the browser.
const ACTIVITY_SENT: &str = "tenant activity sent to the browser";

/// What the api logs once a feed's close stopped its consumers and deleted
/// every group.
const FEED_CLOSED: &str = "feed closed; consumers stopped, groups deleted";

/// What the api logs for each group a feed's close could not delete.
const GROUP_LEFT: &str =
    "feed closed; a consumer group could not be deleted at the broker and stays without a member";

const READY_TYPE: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const COMPLETED_TYPE: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~";

/// The most times [`logged_lines`] yields to the runtime. A feed's close is a
/// task spawned on the test's own runtime and logs after its fake calls, none
/// of which waits; each yield lets it run one more poll, so a few polls
/// finish it and 16 leave room to spare.
const CLOSE_YIELDS: usize = 16;

/// Alice, of tenant A, as the api's caller.
fn alice() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(ALICE)
        .subject_type(EMPLOYEE)
        .subject_tenant_id(TENANT_A)
        .build()
        .unwrap_or_else(|error| panic!("a context with a subject and a tenant: {error}"))
}

/// The reports topic the feed consumes.
fn topic() -> GtsInstanceId {
    GtsInstanceId::new(
        gts_id!("cf.core.events.topic.v1~"),
        "fabrikam.finance.reports.events.v1",
    )
}

/// The snapshot instant a feed opens from.
fn since() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
        .unwrap_or_else(|error| panic!("parse the since instant: {error}"))
        .to_utc()
}

/// Alice's open feed over `fake`, as `Feeds::open` returns it, holding
/// `groups`, no consumer and one permit of `slots`, ending [`LIFETIME`] from
/// now; and the sending end of its mailbox, as a consumer's handler holds it.
fn feed_ending_in(
    fake: &Arc<FakeBroker>,
    groups: Vec<ConsumerGroupId>,
    slots: &Arc<Semaphore>,
) -> (mpsc::Sender<FeedFrame>, FeedStream) {
    let (mailbox, frames) = mpsc::channel(MAILBOX);
    let feed = FeedStream {
        frames,
        line: CursorLine::empty(),
        deadline: Instant::now() + LIFETIME,
        lifetime: LIFETIME,
        close: FeedClose {
            broker: Arc::clone(fake) as _,
            ctx: alice(),
            consumers: Vec::new(),
            groups,
        },
        slot: Arc::clone(slots)
            .try_acquire_owned()
            .unwrap_or_else(|error| panic!("a free feed slot: {error}")),
    };
    (mailbox, feed)
}

/// Every call `fake` got once it got `deletes` deletes, within
/// [`CLOSE_BOUND`].
async fn calls_after_deletes(fake: &FakeBroker, deletes: usize) -> Vec<Call> {
    tokio::time::timeout(CLOSE_BOUND, fake.deletes(deletes))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{deletes} deletes within {CLOSE_BOUND:?}; the calls so far: {:?}",
                fake.calls()
            )
        })
}

/// This thread's log lines once they number at least `count`, yielding up to
/// [`CLOSE_YIELDS`] times for a spawned close to log; the lines so far when
/// they never get there.
async fn logged_lines(count: usize) -> Vec<Value> {
    for _ in 0..CLOSE_YIELDS {
        let lines = logged();
        if lines.len() >= count {
            return lines;
        }
        tokio::task::yield_now().await;
    }
    logged()
}

/// A first open's line is `-.-.-`. A ready report at partition 5, sequence
/// 3 is written with `id` `5.3.-`; a completion at sequence 4 after it with
/// `5.3.4`: the line keeps the ready sequence the completion does not carry.
/// Each frame's `event` names its kind and its `data` holds only its id.
#[test]
fn the_cursor_line_moves_with_each_written_frame() {
    let mut line = CursorLine::empty();
    assert_eq!(line.to_string(), "-.-.-");

    let written = [
        line.write(FeedFrame::Ready {
            partition: 5,
            sequence: Sequence::assigned(3),
            report_id: REPORT,
        }),
        line.write(FeedFrame::Completed {
            partition: 5,
            sequence: Sequence::assigned(4),
            event_id: EVENT,
        }),
    ];

    assert_eq!(
        written,
        [
            SseFrame {
                id: "5.3.-".to_owned(),
                event: "report_ready",
                data: FeedFrameDataDto::Ready { report_id: REPORT },
            },
            SseFrame {
                id: "5.3.4".to_owned(),
                event: "report_completed",
                data: FeedFrameDataDto::Completed { event_id: EVENT },
            },
        ]
    );
    let data: Vec<_> = written
        .iter()
        .map(|frame| serde_json::to_value(&frame.data).map_err(|error| error.to_string()))
        .collect();
    assert_eq!(
        data,
        [
            Ok(json!({ "report_id": "c0000000-0000-4000-8000-000000000001" })),
            Ok(json!({ "event_id": "e0000000-0000-4000-8000-000000000001" })),
        ]
    );
}

/// A `Last-Event-ID` is read only as `<partition>.<ready>.<completed>`: the
/// partition in ASCII digits that fit a `u32`, each sequence `-` or ASCII
/// digits that fit an `i64` and are at least 1. Anything else is ignored: a
/// `-` partition, a sign, spaces, an empty part, more or fewer parts, a 0
/// sequence, a value past its type's range.
#[test]
fn a_last_event_id_is_read_leniently_and_anything_malformed_is_ignored() {
    let inputs = [
        "5.17.18",
        "5.17.-",
        "5.-.18",
        "5.-.-",
        "",
        "5.17",
        "5.17.18.19",
        "x.17.18",
        "-.17.18",
        "-.-.-",
        "+5.17.18",
        " 5.17.18",
        "5.17.18 ",
        "5..18",
        "5.1a.18",
        "5.0.18",
        "5.-1.18",
        "4294967296.1.1",
        "5.9223372036854775808.1",
    ];

    let read: Vec<_> = inputs
        .iter()
        .map(|input| {
            (
                *input,
                CursorLine::parse(input).map(|line| line.to_string()),
            )
        })
        .collect();

    assert_eq!(
        read,
        [
            ("5.17.18", Some("5.17.18".to_owned())),
            ("5.17.-", Some("5.17.-".to_owned())),
            ("5.-.18", Some("5.-.18".to_owned())),
            ("5.-.-", Some("5.-.-".to_owned())),
            ("", None),
            ("5.17", None),
            ("5.17.18.19", None),
            ("x.17.18", None),
            ("-.17.18", None),
            ("-.-.-", None),
            ("+5.17.18", None),
            (" 5.17.18", None),
            ("5.17.18 ", None),
            ("5..18", None),
            ("5.1a.18", None),
            ("5.0.18", None),
            ("5.-1.18", None),
            ("4294967296.1.1", None),
            ("5.9223372036854775808.1", None),
        ]
    );
}

/// A resumed line `5.17.18` names partition 5 at ready 17 for `my_reports`
/// and at completed 18 for `tenant_activity`; `5.-.18` names nothing for
/// `my_reports`. Writing a ready report at 20, then a completion at 21, on
/// `5.17.18` moves only each frame's own part: `5.20.18`, then `5.20.21`.
#[test]
fn a_resumed_line_names_each_consumers_position_and_moves_on_from_it() {
    let Some(mut line) = CursorLine::parse("5.17.18") else {
        panic!("5.17.18 is a cursor line");
    };
    let Some(no_ready) = CursorLine::parse("5.-.18") else {
        panic!("5.-.18 is a cursor line");
    };

    assert_eq!(
        (
            line.position_of(FeedConsumer::MyReports),
            line.position_of(FeedConsumer::TenantActivity),
            no_ready.position_of(FeedConsumer::MyReports),
            no_ready.position_of(FeedConsumer::TenantActivity),
        ),
        (
            Some((5, Sequence::assigned(17))),
            Some((5, Sequence::assigned(18))),
            None,
            Some((5, Sequence::assigned(18))),
        )
    );

    let written = [
        line.write(FeedFrame::Ready {
            partition: 5,
            sequence: Sequence::assigned(20),
            report_id: REPORT,
        }),
        line.write(FeedFrame::Completed {
            partition: 5,
            sequence: Sequence::assigned(21),
            event_id: EVENT,
        }),
    ];

    assert_eq!(
        written,
        [
            SseFrame {
                id: "5.20.18".to_owned(),
                event: "report_ready",
                data: FeedFrameDataDto::Ready { report_id: REPORT },
            },
            SseFrame {
                id: "5.20.21".to_owned(),
                event: "report_completed",
                data: FeedFrameDataDto::Completed { event_id: EVENT },
            },
        ]
    );
}

/// From the line `5.17.18`, a `cursor_reset` for `my_reports` clears only the
/// ready part (`5.-.18`), and one for `tenant_activity` after it the
/// completed part (`5.-.-`); the partition stays. Each frame's `data` names
/// its consumer. From the line `7.100.200`, a ready report on partition 5
/// gives `5.3.-` and a completion on partition 5 gives `5.-.4`: a position
/// of partition 7 names nothing on partition 5.
#[test]
fn a_reset_clears_only_its_consumers_part_and_a_new_partition_clears_the_other() {
    let Some(mut line) = CursorLine::parse("5.17.18") else {
        panic!("5.17.18 is a cursor line");
    };
    let resets = [
        line.write(FeedFrame::CursorReset {
            consumer: FeedConsumer::MyReports,
        }),
        line.write(FeedFrame::CursorReset {
            consumer: FeedConsumer::TenantActivity,
        }),
    ];

    assert_eq!(
        resets,
        [
            SseFrame {
                id: "5.-.18".to_owned(),
                event: "cursor_reset",
                data: FeedFrameDataDto::Reset {
                    consumer: FeedConsumerDto::MyReports,
                },
            },
            SseFrame {
                id: "5.-.-".to_owned(),
                event: "cursor_reset",
                data: FeedFrameDataDto::Reset {
                    consumer: FeedConsumerDto::TenantActivity,
                },
            },
        ]
    );
    let data: Vec<_> = resets
        .iter()
        .map(|frame| serde_json::to_value(&frame.data).map_err(|error| error.to_string()))
        .collect();
    assert_eq!(
        data,
        [
            Ok(json!({ "consumer": "my_reports" })),
            Ok(json!({ "consumer": "tenant_activity" })),
        ]
    );

    let Some(mut for_ready) = CursorLine::parse("7.100.200") else {
        panic!("7.100.200 is a cursor line");
    };
    let mut for_completed = for_ready;
    assert_eq!(
        [
            for_ready.write(FeedFrame::Ready {
                partition: 5,
                sequence: Sequence::assigned(3),
                report_id: REPORT,
            }),
            for_completed.write(FeedFrame::Completed {
                partition: 5,
                sequence: Sequence::assigned(4),
                event_id: EVENT,
            }),
        ],
        [
            SseFrame {
                id: "5.3.-".to_owned(),
                event: "report_ready",
                data: FeedFrameDataDto::Ready { report_id: REPORT },
            },
            SseFrame {
                id: "5.-.4".to_owned(),
                event: "report_completed",
                data: FeedFrameDataDto::Completed { event_id: EVENT },
            },
        ]
    );
}

/// The broker creates Alice's `my_reports` group, then refuses the
/// `tenant_activity` one: the open fails with the broker's error, and the
/// close deletes the first group, as Alice. No consumer was started.
#[tokio::test]
async fn a_feed_whose_second_group_is_refused_deletes_the_first() {
    let refused = EventBrokerError::Unauthorized {
        detail: "the caller may not create a consumer group".to_owned(),
    };
    let fake = Arc::new(FakeBroker::new([Ok(GROUP_1), Err(refused)]));
    let feeds = Feeds::new(fake.clone(), topic(), LIFETIME);

    let opened = feeds.open(&alice(), since(), &CursorLine::empty()).await;

    assert_eq!(
        opened.map(drop).map_err(|error| error.to_string()),
        Err(
            "the browser feed could not be opened: not authorized: the caller may not create \
             a consumer group"
                .to_owned()
        )
    );
    assert_eq!(
        calls_after_deletes(&fake, 1).await,
        [
            Call::CreateGroup {
                owner: ALICE,
                description: Some("the reports api feed: my_reports".to_owned()),
            },
            Call::CreateGroup {
                owner: ALICE,
                description: Some("the reports api feed: tenant_activity".to_owned()),
            },
            Call::DeleteGroup {
                owner: ALICE,
                group: GROUP_1,
            },
        ]
    );
}

/// The broker creates both of Alice's groups, then fails to list the event
/// types, the first call of the `my_reports` consumer's start: the open fails
/// with that error before any consumer runs, and the close deletes both
/// groups, as Alice, in the order they were created.
#[tokio::test]
async fn a_feed_whose_consumer_cannot_start_deletes_both_groups() {
    let fake = Arc::new(FakeBroker::new([Ok(GROUP_1), Ok(GROUP_2)]));
    let feeds = Feeds::new(fake.clone(), topic(), LIFETIME);

    let opened = feeds.open(&alice(), since(), &CursorLine::empty()).await;

    assert_eq!(
        opened.map(drop).map_err(|error| error.to_string()),
        Err(
            "the browser feed could not be opened: internal: the event types cannot be listed"
                .to_owned()
        )
    );
    assert_eq!(
        calls_after_deletes(&fake, 2).await,
        [
            Call::CreateGroup {
                owner: ALICE,
                description: Some("the reports api feed: my_reports".to_owned()),
            },
            Call::CreateGroup {
                owner: ALICE,
                description: Some("the reports api feed: tenant_activity".to_owned()),
            },
            Call::ListEventTypes { owner: ALICE },
            Call::DeleteGroup {
                owner: ALICE,
                group: GROUP_1,
            },
            Call::DeleteGroup {
                owner: ALICE,
                group: GROUP_2,
            },
        ]
    );
}

/// Alice's feed holds two groups and ends 2 s after it opened, on the paused
/// clock. A ready report pushed at 1 s is written at once, `id` `5.1.-`; no
/// item follows before 2 s. At 2 s the body ends with no error item, the api
/// logs the lifetime line once, at info, naming Alice and her tenant, and the
/// close deletes both groups, as Alice.
#[tokio::test(start_paused = true)]
async fn a_feed_ends_at_its_lifetime_with_no_error_and_closes_what_it_holds() {
    // Installs the capture before the first line is logged.
    logged();
    let fake = Arc::new(FakeBroker::new([]));
    let opened = Instant::now();
    let (mailbox, feed) =
        feed_ending_in(&fake, vec![GROUP_1, GROUP_2], &Arc::new(Semaphore::new(1)));
    let mut events = Box::pin(feed.into_events());

    tokio::time::advance(Duration::from_secs(1)).await;
    mailbox
        .send(FeedFrame::Ready {
            partition: 5,
            sequence: Sequence::assigned(1),
            report_id: REPORT,
        })
        .await
        .unwrap_or_else(|error| panic!("the feed takes the frame: {error}"));
    let Ok(Some(written)) = tokio::time::timeout(CLOSE_BOUND, events.next()).await else {
        panic!("the frame is written at once");
    };
    let expected = Event::try_from(SseFrame {
        id: "5.1.-".to_owned(),
        event: "report_ready",
        data: FeedFrameDataDto::Ready { report_id: REPORT },
    });
    assert_eq!(format!("{written:?}"), format!("{expected:?}"));

    let before_the_end = opened + Duration::from_millis(1900);
    assert!(
        tokio::time::timeout_at(before_the_end, events.next())
            .await
            .is_err(),
        "an item before the lifetime ran out"
    );

    let rest = tokio::time::timeout(
        CLOSE_BOUND,
        events.map(|item| format!("{item:?}")).collect::<Vec<_>>(),
    )
    .await
    .unwrap_or_else(|_| panic!("the feed did not end within {CLOSE_BOUND:?} of 1.9 s"));
    assert_eq!((rest, opened.elapsed()), (Vec::<String>::new(), LIFETIME));
    assert_eq!(
        calls_after_deletes(&fake, 2).await,
        [
            Call::DeleteGroup {
                owner: ALICE,
                group: GROUP_1,
            },
            Call::DeleteGroup {
                owner: ALICE,
                group: GROUP_2,
            },
        ]
    );
    assert_eq!(
        logged_lines(3).await,
        [
            json!({
                "level": "INFO",
                "message": READY_SENT,
                "tenant": TENANT_A.to_string(),
                "owner": ALICE.to_string(),
                "event_type": READY_TYPE,
                "sequence": "1",
                "report_id": REPORT.to_string(),
            }),
            json!({
                "level": "INFO",
                "message": LIFETIME_END,
                "tenant": TENANT_A.to_string(),
                "owner": ALICE.to_string(),
                "lifetime_secs": 2,
            }),
            json!({
                "level": "INFO",
                "message": FEED_CLOSED,
                "tenant": TENANT_A.to_string(),
                "owner": ALICE.to_string(),
            }),
        ]
    );
    drop(mailbox);
}

/// Alice's feed, on the paused clock, takes a ready report, a completion and
/// a reset of `my_reports` from its mailbox and writes all three. The api
/// logs one line per written ready report and completion, at info, naming
/// Alice, her tenant, the event's type and sequence and its id; the reset
/// gets no such line.
#[tokio::test(start_paused = true)]
async fn a_written_frame_is_logged_as_sent_to_the_browser_and_a_reset_is_not() {
    // Installs the capture before the first line is logged.
    logged();
    let fake = Arc::new(FakeBroker::new([]));
    let (mailbox, feed) =
        feed_ending_in(&fake, vec![GROUP_1, GROUP_2], &Arc::new(Semaphore::new(1)));
    let mut events = Box::pin(feed.into_events());

    for frame in [
        FeedFrame::Ready {
            partition: 5,
            sequence: Sequence::assigned(1),
            report_id: REPORT,
        },
        FeedFrame::Completed {
            partition: 5,
            sequence: Sequence::assigned(2),
            event_id: EVENT,
        },
        FeedFrame::CursorReset {
            consumer: FeedConsumer::MyReports,
        },
    ] {
        mailbox
            .send(frame)
            .await
            .unwrap_or_else(|error| panic!("the feed takes the frame: {error}"));
    }
    let Ok(written) = tokio::time::timeout(
        CLOSE_BOUND,
        events
            .by_ref()
            .take(3)
            .map(|item| format!("{item:?}"))
            .collect::<Vec<_>>(),
    )
    .await
    else {
        panic!("the three frames are written at once");
    };
    let expected = [
        SseFrame {
            id: "5.1.-".to_owned(),
            event: "report_ready",
            data: FeedFrameDataDto::Ready { report_id: REPORT },
        },
        SseFrame {
            id: "5.1.2".to_owned(),
            event: "report_completed",
            data: FeedFrameDataDto::Completed { event_id: EVENT },
        },
        SseFrame {
            id: "5.-.2".to_owned(),
            event: "cursor_reset",
            data: FeedFrameDataDto::Reset {
                consumer: FeedConsumerDto::MyReports,
            },
        },
    ]
    .map(|frame| format!("{:?}", Event::try_from(frame)));

    assert_eq!(
        (written, logged()),
        (
            expected.to_vec(),
            vec![
                json!({
                    "level": "INFO",
                    "message": READY_SENT,
                    "tenant": TENANT_A.to_string(),
                    "owner": ALICE.to_string(),
                    "event_type": READY_TYPE,
                    "sequence": "1",
                    "report_id": REPORT.to_string(),
                }),
                json!({
                    "level": "INFO",
                    "message": ACTIVITY_SENT,
                    "tenant": TENANT_A.to_string(),
                    "owner": ALICE.to_string(),
                    "event_type": COMPLETED_TYPE,
                    "sequence": "2",
                    "event_id": EVENT.to_string(),
                }),
            ]
        )
    );
    drop((mailbox, events));
}

/// Alice's feed holds two groups and ends at its lifetime, on the paused
/// clock; the broker refuses the delete of the second. The close deletes
/// both, as Alice, and the api logs the lifetime line, then one warning
/// naming the group left behind and the broker's error; never the line
/// saying the groups were deleted.
#[tokio::test(start_paused = true)]
async fn a_close_whose_group_delete_fails_warns_and_never_says_the_groups_were_deleted() {
    // Installs the capture before the first line is logged.
    logged();
    let fake = Arc::new(FakeBroker::new([]).failing_delete_of(GROUP_2));
    let (mailbox, feed) =
        feed_ending_in(&fake, vec![GROUP_1, GROUP_2], &Arc::new(Semaphore::new(1)));
    let events = feed.into_events();

    tokio::time::advance(LIFETIME).await;
    let written = tokio::time::timeout(
        CLOSE_BOUND,
        events.map(|item| format!("{item:?}")).collect::<Vec<_>>(),
    )
    .await
    .unwrap_or_else(|_| panic!("the feed did not end within {CLOSE_BOUND:?}"));
    assert_eq!(written, Vec::<String>::new());
    assert_eq!(
        calls_after_deletes(&fake, 2).await,
        [
            Call::DeleteGroup {
                owner: ALICE,
                group: GROUP_1,
            },
            Call::DeleteGroup {
                owner: ALICE,
                group: GROUP_2,
            },
        ]
    );
    // Waits for a third line, so a closed line logged after the warning
    // shows here.
    assert_eq!(
        logged_lines(3).await,
        [
            json!({
                "level": "INFO",
                "message": LIFETIME_END,
                "tenant": TENANT_A.to_string(),
                "owner": ALICE.to_string(),
                "lifetime_secs": 2,
            }),
            json!({
                "level": "WARN",
                "message": GROUP_LEFT,
                "tenant": TENANT_A.to_string(),
                "owner": ALICE.to_string(),
                "group": GROUP_2.0.to_string(),
                "error": format!("internal: {}", FakeBroker::DELETE_REFUSED),
            }),
        ]
    );
    drop(mailbox);
}

/// A ready report waits in the mailbox when the clock reaches the feed's
/// lifetime: the body ends with no item, the frame not written, so the line
/// never moves past it and the page's next open, resumed from the line
/// before it, reads it again. Run [`PRIORITY_RUNS`] times on the paused
/// clock.
#[tokio::test(start_paused = true)]
async fn a_frame_waiting_at_the_deadline_is_not_written() {
    logged();
    let fake = Arc::new(FakeBroker::new([]));

    let mut runs = Vec::with_capacity(PRIORITY_RUNS);
    for _ in 0..PRIORITY_RUNS {
        let (mailbox, feed) = feed_ending_in(&fake, Vec::new(), &Arc::new(Semaphore::new(1)));
        let events = feed.into_events();
        mailbox
            .send(FeedFrame::Ready {
                partition: 5,
                sequence: Sequence::assigned(1),
                report_id: REPORT,
            })
            .await
            .unwrap_or_else(|error| panic!("the feed takes the frame: {error}"));
        tokio::time::advance(LIFETIME).await;
        let written = tokio::time::timeout(
            CLOSE_BOUND,
            events.map(|item| format!("{item:?}")).collect::<Vec<_>>(),
        )
        .await
        .unwrap_or_else(|_| panic!("the feed did not end within {CLOSE_BOUND:?}"));
        runs.push(written);
        drop(mailbox);
    }

    assert_eq!(runs, vec![Vec::<String>::new(); PRIORITY_RUNS]);
    // Only the lifetime line of each run: a frame left in the mailbox is
    // never logged as sent.
    let lifetime_end = json!({
        "level": "INFO",
        "message": LIFETIME_END,
        "tenant": TENANT_A.to_string(),
        "owner": ALICE.to_string(),
        "lifetime_secs": 2,
    });
    assert_eq!(logged(), vec![lifetime_end; PRIORITY_RUNS]);
}

/// Feeds with room for one, its slot held by the test as an open feed holds
/// it: Alice's open is refused as past the capacity, naming her tenant and
/// her, and the broker gets no call, though it would create a group.
#[tokio::test]
async fn an_open_past_the_capacity_is_refused_before_any_broker_call() {
    let fake = Arc::new(FakeBroker::new([Ok(GROUP_1)]));
    let feeds = Feeds::with_capacity(fake.clone(), topic(), LIFETIME, 1);
    let held = Arc::clone(&feeds.slots)
        .try_acquire_owned()
        .unwrap_or_else(|error| panic!("the one feed slot: {error}"));

    let opened = feeds.open(&alice(), since(), &CursorLine::empty()).await;

    let Err(refused @ FeedError::AtCapacity { tenant, owner }) = &opened else {
        panic!("an open past the capacity: {opened:?}");
    };
    assert_eq!(
        (*tenant, *owner, refused.to_string()),
        (
            TENANT_A,
            ALICE,
            "the api already serves its most browser feeds".to_owned()
        )
    );
    assert_eq!(fake.calls(), []);
    drop(held);
}

/// Feeds with room for one; the broker creates both groups of each open,
/// then fails the first consumer's start, as in
/// [`a_feed_whose_consumer_cannot_start_deletes_both_groups`]. Alice's first
/// open fails and its close deletes its groups; her second open reaches the
/// broker and fails the same way, never refused as past the capacity: a
/// failed open frees its slot. Once both closes ran, the slot is free.
#[tokio::test]
async fn a_failed_open_frees_its_feed_slot() {
    let fake = Arc::new(FakeBroker::new([
        Ok(GROUP_1),
        Ok(GROUP_2),
        Ok(GROUP_3),
        Ok(GROUP_4),
    ]));
    let feeds = Feeds::with_capacity(fake.clone(), topic(), LIFETIME, 1);
    let not_started = Err(
        "the browser feed could not be opened: internal: the event types cannot be listed"
            .to_owned(),
    );

    let first = feeds.open(&alice(), since(), &CursorLine::empty()).await;
    assert_eq!(
        first.map(drop).map_err(|error| error.to_string()),
        not_started
    );
    calls_after_deletes(&fake, 2).await;
    let second = feeds.open(&alice(), since(), &CursorLine::empty()).await;
    assert_eq!(
        second.map(drop).map_err(|error| error.to_string()),
        not_started
    );

    let created = |description: &str| Call::CreateGroup {
        owner: ALICE,
        description: Some(description.to_owned()),
    };
    let deleted = |group| Call::DeleteGroup {
        owner: ALICE,
        group,
    };
    assert_eq!(
        calls_after_deletes(&fake, 4).await,
        [
            created("the reports api feed: my_reports"),
            created("the reports api feed: tenant_activity"),
            Call::ListEventTypes { owner: ALICE },
            deleted(GROUP_1),
            deleted(GROUP_2),
            created("the reports api feed: my_reports"),
            created("the reports api feed: tenant_activity"),
            Call::ListEventTypes { owner: ALICE },
            deleted(GROUP_3),
            deleted(GROUP_4),
        ]
    );
    assert_eq!(feeds.slots.available_permits(), 1);
}

/// A feed holding the one slot of its feeds, on the paused clock: the slot
/// is taken while the feed is open, and free again once its body ended at
/// its 2 s lifetime, with no item and the lifetime line logged once.
#[tokio::test(start_paused = true)]
async fn a_feed_that_ends_frees_its_slot() {
    // Installs the capture before the first line is logged.
    logged();
    let fake = Arc::new(FakeBroker::new([]));
    let slots = Arc::new(Semaphore::new(1));
    let (mailbox, feed) = feed_ending_in(&fake, Vec::new(), &slots);
    let free_while_open = slots.available_permits();

    let events = feed.into_events();
    tokio::time::advance(LIFETIME).await;
    let written = tokio::time::timeout(
        CLOSE_BOUND,
        events.map(|item| format!("{item:?}")).collect::<Vec<_>>(),
    )
    .await
    .unwrap_or_else(|_| panic!("the feed did not end within {CLOSE_BOUND:?}"));

    assert_eq!(
        (free_while_open, written, slots.available_permits()),
        (0, Vec::<String>::new(), 1)
    );
    assert_eq!(
        logged(),
        [json!({
            "level": "INFO",
            "message": LIFETIME_END,
            "tenant": TENANT_A.to_string(),
            "owner": ALICE.to_string(),
            "lifetime_secs": 2,
        })]
    );
    drop(mailbox);
}
