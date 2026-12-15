//! `GET /reports/v1/feed`: the browser feed. The page reads its snapshot
//! first (the list, with its `as_of`, and the count), then opens the feed
//! with `since=<as_of>`; the feed streams what changed from 5 s before that
//! instant on, or, given a `Last-Event-ID` frame `id`, from that frame
//! on. A position the broker refuses
//! starts its consumer from the earliest event the broker holds, announced
//! by a `cursor_reset` frame ([`FeedCursor`]).
//!
//! Each feed runs two consumers under the caller's own context, each in a
//! group of its own: `my_reports` reads the caller's ready reports
//! (`OnlyMine`), `tenant_activity` her tenant's completions (`EntireTenant`).
//! Their handlers push frames into one mailbox the response owns; the response
//! writer alone takes them, in mailbox order, and writes each with the SSE
//! `id` the page resumes from. When the response ends, the consumers are
//! stopped and both groups deleted.
//!
//! The api ends every feed its configured lifetime after it opened
//! (`feed_max_lifetime_secs`), with no error frame. The consumers call the
//! broker with the bearer the feed opened with, so the lifetime keeps every
//! call of a feed, its close included, inside that token's life, as long as
//! the lifetime is at most the token's lifespan less 30 s and the page opened
//! the feed with a fresh token; the page opens the feed again with a fresh
//! token and a `Last-Event-ID` frame `id`.
//!
//! An api serves at most [`FEED_CAPACITY`] feeds at once: each open feed
//! holds one slot until its close completes, and an open past that is refused
//! before any broker call, so it creates nothing ([`FeedError::AtCapacity`],
//! answered 429).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Extension;
use axum::extract::RawQuery;
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, KeepAliveStream, Sse};
use event_broker_sdk::consumer::ConsumerHandle;
use event_broker_sdk::{
    ConsumerBuilder, ConsumerError, ConsumerGroupId, ConsumerGroupRef, CreateConsumerGroupRequest,
    Delivery, EventBrokerApi, EventBrokerError, EventHandler, EventV1, GtsIdPattern, GtsInstanceId,
    HandlerOutcome, OwnershipFilter, Sequence,
};
use futures_util::Stream;
use sea_orm::sea_query::prelude::chrono::SecondsFormat;
use sea_orm::sea_query::prelude::{DateTime, Utc};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;
use toolkit::api::canonical_prelude::ApiResult;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use reports_sdk::{ReportCompleted, ReportReady, ReportReadyV1};

use super::dto::{FeedFrameDataDto, SinceQuery};
use super::feed_cursor::{FeedCaller, FeedConsumer, FeedCursor, FeedStart};

/// The most frames a feed's mailbox holds. A full mailbox holds each
/// consumer's handler at its send, so that consumer reads no further event
/// until the writer took a frame: backpressure on its broker stream, never a
/// lost frame.
const MAILBOX: usize = 16;

/// How often an idle feed writes a keep-alive comment, so proxies and the
/// browser keep the connection, and so a closed connection is noticed at the
/// next write at the latest.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The most feeds one api process serves at once. Each open feed holds two
/// consumers, two groups at the broker and a mailbox, so this bounds what
/// browsers can make one api hold.
pub const FEED_CAPACITY: usize = 32;

/// The client agent of a feed's groups and consumers.
const FEED_AGENT: &str = "reports-api-feed";

/// The request header that carries, on a reconnect, the frame `id` to resume
/// from.
const LAST_EVENT_ID: &str = "last-event-id";

/// Opens browser feeds: the route's state.
pub struct Feeds {
    broker: Arc<dyn EventBrokerApi>,
    topic: GtsInstanceId,
    lifetime: Duration,
    /// One permit per feed the api may serve at once; a feed's close holds
    /// its permit until the close is done.
    slots: Arc<Semaphore>,
}

impl fmt::Debug for Feeds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Feeds")
            .field("topic", &self.topic)
            .field("lifetime", &self.lifetime)
            .finish_non_exhaustive()
    }
}

impl Feeds {
    /// Feeds that consume `topic` through `broker`, which sends each call as
    /// the caller of its context, each ended `lifetime` after it opened, at
    /// most [`FEED_CAPACITY`] open at once.
    #[must_use]
    pub fn new(broker: Arc<dyn EventBrokerApi>, topic: GtsInstanceId, lifetime: Duration) -> Self {
        Self::with_capacity(broker, topic, lifetime, FEED_CAPACITY)
    }

    /// Feeds as [`Self::new`] makes them, at most `capacity` open at once.
    pub(crate) fn with_capacity(
        broker: Arc<dyn EventBrokerApi>,
        topic: GtsInstanceId,
        lifetime: Duration,
        capacity: usize,
    ) -> Self {
        Self {
            broker,
            topic,
            lifetime,
            slots: Arc::new(Semaphore::new(capacity)),
        }
    }

    /// Opens the caller's feed from the snapshot instant `since`, resuming
    /// from `line` ([`CursorLine::empty`] for a first open): creates both
    /// groups, then starts both consumers, each under the caller's own
    /// context, each starting right after the position `line` names for it
    /// on `line`'s partition and every other partition at `since` less 5 s
    /// ([`FeedStart`]), and from the earliest event where the broker refuses
    /// that position ([`FeedCursor`]). The writer's line starts from `line`;
    /// the feed's lifetime starts when this returns. The consumers join and
    /// seek after this returns. Only an open that returns the feed logs it as
    /// opened.
    ///
    /// # Errors
    ///
    /// - [`FeedError::NoIdentity`] for a caller whose subject or tenant is
    ///   the nil UUID, before any broker call.
    /// - [`FeedError::AtCapacity`] when the api already serves its most feeds
    ///   ([`FEED_CAPACITY`]), before any broker call.
    /// - [`FeedError::NotOpened`] when the broker refuses or fails a group's
    ///   create or a consumer's start; what was created is removed again
    ///   ([`FeedClose`]).
    pub async fn open(
        &self,
        ctx: &SecurityContext,
        since: DateTime<Utc>,
        line: &CursorLine,
    ) -> Result<FeedStream, FeedError> {
        if ctx.is_anonymous() {
            return Err(FeedError::NoIdentity);
        }
        let (tenant, owner) = (ctx.subject_tenant_id(), ctx.subject_id());
        // Taken before the first broker call, so a refused open creates
        // nothing. The close takes it over: it frees the slot at once when
        // nothing was created, and once its deletes are done otherwise.
        let slot = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| FeedError::AtCapacity { tenant, owner })?;
        let not_opened = |source| FeedError::NotOpened {
            tenant,
            owner,
            source: Box::new(source),
        };
        let caller = FeedCaller::from(ctx);
        let (mailbox, frames) = mpsc::channel(MAILBOX);
        let mut close = FeedClose {
            broker: Arc::clone(&self.broker),
            ctx: ctx.clone(),
            consumers: Vec::with_capacity(2),
            groups: Vec::with_capacity(2),
            slot: Some(slot),
        };

        let my_reports = FeedStart::new(FeedConsumer::MyReports, since, line);
        let my_group = self
            .create_group(ctx, my_reports.consumer())
            .await
            .map_err(not_opened)?;
        close.groups.push(my_group);
        let tenant_activity = FeedStart::new(FeedConsumer::TenantActivity, since, line);
        let activity_group = self
            .create_group(ctx, tenant_activity.consumer())
            .await
            .map_err(not_opened)?;
        close.groups.push(activity_group);

        let ready = GtsIdPattern::try_new(ReportReady::EVENT_TYPE_ID).map_err(|error| {
            not_opened(EventBrokerError::InvalidConsumerOptions {
                detail: format!("the ready type is no GTS pattern: {error}"),
            })
        })?;
        let my_cursor = FeedCursor::new(my_reports, caller, mailbox.clone());
        let my_reports = ConsumerBuilder::new(Arc::clone(&self.broker))
            .security_context(ctx.clone())
            .client_agent(FEED_AGENT)
            .group(ConsumerGroupRef::existing(my_group))
            .topics([self.topic.clone()])
            .ownership_filter(OwnershipFilter::OnlyMine)
            .event_type_patterns([ready])
            .offset_manager(my_cursor.clone())
            .register_listener(my_cursor)
            .handler(ToBrowser::new(FeedConsumer::MyReports, mailbox.clone()))
            .start()
            .await;
        close.consumers.push(my_reports.map_err(not_opened)?);

        let completed = GtsIdPattern::try_new(ReportCompleted::EVENT_TYPE_ID).map_err(|error| {
            not_opened(EventBrokerError::InvalidConsumerOptions {
                detail: format!("the completed type is no GTS pattern: {error}"),
            })
        })?;
        let activity_cursor = FeedCursor::new(tenant_activity, caller, mailbox.clone());
        let tenant_activity = ConsumerBuilder::new(Arc::clone(&self.broker))
            .security_context(ctx.clone())
            .client_agent(FEED_AGENT)
            .group(ConsumerGroupRef::existing(activity_group))
            .topics([self.topic.clone()])
            .ownership_filter(OwnershipFilter::EntireTenant)
            .event_type_patterns([completed])
            .offset_manager(activity_cursor.clone())
            .register_listener(activity_cursor)
            .handler(ToBrowser::new(FeedConsumer::TenantActivity, mailbox))
            .start()
            .await;
        close.consumers.push(tenant_activity.map_err(not_opened)?);

        // Where the feed starts: the snapshot instant, in the form the api
        // writes `as_of` in, or the line the page resumed from.
        let start = if *line == CursorLine::empty() {
            since.to_rfc3339_opts(SecondsFormat::Millis, true)
        } else {
            line.to_string()
        };
        tracing::info!(
            tenant = %tenant,
            owner = %owner,
            start = %start,
            "feed opened"
        );
        Ok(FeedStream {
            frames,
            line: *line,
            deadline: Instant::now() + self.lifetime,
            lifetime: self.lifetime,
            close,
        })
    }

    /// Creates the group of one consumer of the caller's feed, described by
    /// the consumer's name.
    async fn create_group(
        &self,
        ctx: &SecurityContext,
        consumer: FeedConsumer,
    ) -> Result<ConsumerGroupId, EventBrokerError> {
        let request = CreateConsumerGroupRequest {
            client_agent: FEED_AGENT.to_owned(),
            description: Some(format!("the reports api feed: {}", consumer.name())),
        };
        Ok(self.broker.create_consumer_group(ctx, request).await?.id)
    }
}

/// Why a browser feed was not opened.
#[derive(Debug, thiserror::Error)]
pub enum FeedError {
    /// The caller's subject or tenant is the nil UUID: no one to read as.
    #[error("the caller has no identity: its subject or tenant is the nil UUID")]
    NoIdentity,

    /// The api already serves its most feeds at once ([`FEED_CAPACITY`]).
    #[error("the api already serves its most browser feeds")]
    AtCapacity {
        /// The caller's tenant.
        tenant: Uuid,
        /// The caller.
        owner: Uuid,
    },

    /// The broker refused or failed a group's create or a consumer's start.
    #[error("the browser feed could not be opened: {source}")]
    NotOpened {
        /// The caller's tenant.
        tenant: Uuid,
        /// The caller.
        owner: Uuid,
        /// The broker client's error.
        #[source]
        source: Box<EventBrokerError>,
    },
}

/// Opens the caller's feed from `since`, resuming from the first
/// `Last-Event-ID` the request carries, and answers 200 with its stream.
/// The query string is taken raw and read here, so a `since` that is not a
/// time gets this route's own 400, which never quotes the value. A
/// `Last-Event-ID` that is not visible ASCII or not a cursor line is
/// ignored, and the feed opens as a first open.
pub async fn open_feed(
    Extension(ctx): Extension<SecurityContext>,
    Extension(feeds): Extension<Arc<Feeds>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> ApiResult<Sse<KeepAliveStream<impl Stream<Item = Result<Event, axum::Error>>>>> {
    let SinceQuery { since } = SinceQuery::parse(query.as_deref().unwrap_or_default())?;
    let line = headers
        .get(LAST_EVENT_ID)
        .and_then(|value| value.to_str().ok())
        .and_then(CursorLine::parse)
        .unwrap_or_else(CursorLine::empty);
    let feed = feeds.open(&ctx, since, &line).await?;
    Ok(Sse::new(feed.into_events()).keep_alive(KeepAlive::new().interval(KEEP_ALIVE)))
}

/// One frame for the browser, as a consumer's handler or offset store pushes
/// it into the mailbox: what was delivered and where, or a reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedFrame {
    /// One of the caller's reports is ready to read.
    Ready {
        /// The ready event's partition.
        partition: u32,
        /// The ready event's sequence.
        sequence: Sequence,
        /// The report's id, the event's data.
        report_id: Uuid,
    },
    /// A report of the caller's tenant was completed.
    Completed {
        /// The completed event's partition.
        partition: u32,
        /// The completed event's sequence.
        sequence: Sequence,
        /// The completed event's id; the event has no data.
        event_id: Uuid,
    },
    /// The broker refused where a consumer resumed; it reads from the
    /// earliest event the broker holds.
    CursorReset {
        /// The consumer that was reset.
        consumer: FeedConsumer,
    },
}

/// The SSE `id` the page stores and resumes from: the partition, then the
/// sequence of the last ready report and of the last completion written.
/// Only the response writer holds it, so it moves in the order frames are
/// written, and a position this feed wrote never covers a frame the page has
/// not received. A resumed line holds what the page sent, unchecked: the
/// broker refuses a position it does not hold, and the feed resets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorLine {
    partition: Option<u32>,
    ready: Option<Sequence>,
    completed: Option<Sequence>,
}

impl CursorLine {
    /// The line of a feed opened without a cursor, or with one that was
    /// ignored: nothing written yet.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            partition: None,
            ready: None,
            completed: None,
        }
    }

    /// The line a page resumes from, read from its `Last-Event-ID`:
    /// `<partition>.<ready>.<completed>`, the partition ASCII digits that fit
    /// a `u32`, each sequence `-` or ASCII digits that fit an `i64` and are
    /// at least 1. `None` for anything else, which the feed ignores.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('.');
        let (Some(partition), Some(ready), Some(completed), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        Some(Self {
            partition: Some(Self::digits(partition)?),
            ready: Self::sequence(ready).ok()?,
            completed: Self::sequence(completed).ok()?,
        })
    }

    /// The partition and the sequence this line names for `consumer`: the
    /// ready part for `my_reports`, the completed part for
    /// `tenant_activity`; `None` where that part is `-`.
    #[must_use]
    pub fn position_of(&self, consumer: FeedConsumer) -> Option<(u32, Sequence)> {
        let sequence = match consumer {
            FeedConsumer::MyReports => self.ready,
            FeedConsumer::TenantActivity => self.completed,
        }?;
        Some((self.partition?, sequence))
    }

    /// `part` as a number, when it is ASCII digits only that fit `T`. The
    /// digit check comes first: `str::parse` alone also takes a sign.
    fn digits<T: std::str::FromStr>(part: &str) -> Option<T> {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    }

    /// One sequence part: no position for `-`, else a sequence of at least
    /// 1. A cursor line never holds 0, which no event is assigned.
    fn sequence(part: &str) -> Result<Option<Sequence>, NotACursorPart> {
        if part == "-" {
            return Ok(None);
        }
        match Self::digits::<i64>(part) {
            // The page sends back a sequence the broker assigned and this
            // feed wrote; a forged one only moves where that partition starts,
            // or resets that consumer when the broker refuses it.
            Some(value) if value >= 1 => Ok(Some(Sequence::assigned(value))),
            _ => Err(NotACursorPart),
        }
    }

    /// Puts the line on `partition`; a line on another partition loses both
    /// parts, which named positions there.
    fn move_to(&mut self, partition: u32) {
        if self.partition != Some(partition) {
            self.ready = None;
            self.completed = None;
        }
        self.partition = Some(partition);
    }

    /// Moves the line past `frame` and returns the frame to write, with the
    /// new line as its `id`. A delivered event sets its own part; on another
    /// partition than the line's it also clears the other part, which named
    /// a position on that other partition. A reset clears its consumer's part
    /// and keeps the rest.
    pub fn write(&mut self, frame: FeedFrame) -> SseFrame {
        let (event, data) = match frame {
            FeedFrame::Ready {
                partition,
                sequence,
                report_id,
            } => {
                self.move_to(partition);
                self.ready = Some(sequence);
                ("report_ready", FeedFrameDataDto::Ready { report_id })
            }
            FeedFrame::Completed {
                partition,
                sequence,
                event_id,
            } => {
                self.move_to(partition);
                self.completed = Some(sequence);
                ("report_completed", FeedFrameDataDto::Completed { event_id })
            }
            FeedFrame::CursorReset { consumer } => {
                match consumer {
                    FeedConsumer::MyReports => self.ready = None,
                    FeedConsumer::TenantActivity => self.completed = None,
                }
                (
                    "cursor_reset",
                    FeedFrameDataDto::Reset {
                        consumer: consumer.into(),
                    },
                )
            }
        };
        SseFrame {
            id: self.to_string(),
            event,
            data,
        }
    }
}

/// A `Last-Event-ID` part that is neither `-` nor a sequence of at least 1.
#[derive(Debug)]
struct NotACursorPart;

/// `<partition>.<ready>.<completed>`, `-` for a part with no position.
impl fmt::Display for CursorLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let part = |value: Option<String>| value.unwrap_or_else(|| "-".to_owned());
        write!(
            f,
            "{}.{}.{}",
            part(self.partition.map(|partition| partition.to_string())),
            part(self.ready.map(|sequence| sequence.as_i64().to_string())),
            part(self.completed.map(|sequence| sequence.as_i64().to_string())),
        )
    }
}

/// One SSE frame as the writer sends it: its `id`, `event` and `data`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// The cursor line after this frame.
    pub id: String,
    /// The frame's kind: `report_ready`, `report_completed` or
    /// `cursor_reset`.
    pub event: &'static str,
    /// The id the page reads the rest by, or the consumer that was reset.
    pub data: FeedFrameDataDto,
}

impl TryFrom<SseFrame> for Event {
    type Error = axum::Error;

    /// The frame as axum writes it.
    ///
    /// # Errors
    ///
    /// When `data` does not serialize to JSON, which its one field, a UUID
    /// or a consumer's name, never causes.
    fn try_from(frame: SseFrame) -> Result<Self, Self::Error> {
        Self::default()
            .id(frame.id)
            .event(frame.event)
            .json_data(frame.data)
    }
}

/// An open feed: the mailbox's receiving end, the cursor line, when the feed
/// ends, and what the close removes. Dropping it closes the feed; the feed's
/// slot is freed when that close completed.
pub struct FeedStream {
    frames: mpsc::Receiver<FeedFrame>,
    line: CursorLine,
    /// The end of the feed's lifetime: the body ends there.
    deadline: Instant,
    /// The lifetime `deadline` was set from, for the end's log line.
    lifetime: Duration,
    /// Dropped with the stream: the response's end closes the feed.
    close: FeedClose,
}

impl fmt::Debug for FeedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeedStream")
            .field("line", &self.line)
            .field("lifetime", &self.lifetime)
            .finish_non_exhaustive()
    }
}

impl FeedStream {
    /// The response body: each frame taken from the mailbox, in order,
    /// written with the line moved past it, until the deadline; each ready
    /// report and completion written is logged as sent. At the deadline the
    /// body ends with no error item, and the end is logged once.
    /// The deadline goes first: a frame still in the mailbox then is not
    /// written, so the line never moves past it and the page's next open,
    /// resumed from that line, reads it again.
    fn into_events(self) -> impl Stream<Item = Result<Event, axum::Error>> + Send + 'static {
        let Self {
            frames,
            line,
            deadline,
            lifetime,
            close,
        } = self;
        // `close` rides along, so it is dropped with the body; the end's log
        // line reads the caller from it.
        futures_util::stream::unfold(
            (frames, line, close),
            move |(mut frames, mut line, close)| async move {
                tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(deadline) => {
                        tracing::info!(
                            tenant = %close.ctx.subject_tenant_id(),
                            owner = %close.ctx.subject_id(),
                            lifetime_secs = lifetime.as_secs(),
                            "feed closed at its lifetime; the page reconnects with a fresh token"
                        );
                        None
                    }
                    frame = frames.recv() => {
                        let frame = frame?;
                        let event = Event::try_from(line.write(frame));
                        match frame {
                            FeedFrame::Ready { sequence, report_id, .. } => tracing::info!(
                                tenant = %close.ctx.subject_tenant_id(),
                                owner = %close.ctx.subject_id(),
                                event_type = ReportReady::EVENT_TYPE_ID,
                                sequence = sequence.as_i64(),
                                report_id = %report_id,
                                "report ready sent to the browser"
                            ),
                            FeedFrame::Completed { sequence, event_id, .. } => tracing::info!(
                                tenant = %close.ctx.subject_tenant_id(),
                                owner = %close.ctx.subject_id(),
                                event_type = ReportCompleted::EVENT_TYPE_ID,
                                sequence = sequence.as_i64(),
                                event_id = %event_id,
                                "tenant activity sent to the browser"
                            ),
                            // Its consumer's [`FeedCursor`] logs the refusal.
                            FeedFrame::CursorReset { .. } => {}
                        }
                        Some((event, (frames, line, close)))
                    }
                }
            },
        )
    }
}

/// What a feed holds at the broker, removed when the feed ends. Its `drop`
/// spawns the close on the current runtime, which owns that task: stop the
/// consumers (each slot leaves its subscription), then delete the groups.
/// The close also holds the feed's slot, from its open until its task ended:
/// the slot frees when the task is done, and at once when there is nothing to
/// close. It runs on every end of the response (the feed's lifetime ran out,
/// the client disconnected, the response failed) and on a failed open, for
/// what was created so far. A failed delete leaves its group at the broker,
/// with no member, and is logged as a warning; only a close that deleted
/// every group logs the feed as closed. Two windows leave a group behind the
/// same way, accepted as best effort: an open dropped while a group's create
/// is in flight, whose id never reaches this value, and an api stop that ends
/// the runtime before the spawned close has run.
struct FeedClose {
    broker: Arc<dyn EventBrokerApi>,
    ctx: SecurityContext,
    consumers: Vec<ConsumerHandle>,
    groups: Vec<ConsumerGroupId>,
    /// The feed's slot, held until the close's task ended.
    slot: Option<OwnedSemaphorePermit>,
}

impl Drop for FeedClose {
    fn drop(&mut self) {
        let consumers = std::mem::take(&mut self.consumers);
        let groups = std::mem::take(&mut self.groups);
        if consumers.is_empty() && groups.is_empty() {
            return;
        }
        // Always within the api's runtime: the response body and the
        // handler are dropped on it. Without one there is nothing to run
        // the close on, and the process is ending.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let broker = Arc::clone(&self.broker);
        let ctx = self.ctx.clone();
        let slot = self.slot.take();
        runtime.spawn(async move {
            // The slot stays held to the end of the task: a feed counts
            // against the api's capacity until its close completed.
            let _slot = slot;
            for consumer in consumers {
                // `ConsumerHandle::stop` returns no error.
                consumer.stop().await.ok();
            }
            let mut all_deleted = true;
            for group in groups {
                // Best effort: a group left behind has no member and
                // receives nothing.
                if let Err(error) = broker.delete_consumer_group(&ctx, &group).await {
                    all_deleted = false;
                    tracing::warn!(
                        tenant = %ctx.subject_tenant_id(),
                        owner = %ctx.subject_id(),
                        group = %group,
                        error = %error,
                        "feed closed; a consumer group could not be deleted at the broker \
                         and stays without a member"
                    );
                }
            }
            if all_deleted {
                tracing::info!(
                    tenant = %ctx.subject_tenant_id(),
                    owner = %ctx.subject_id(),
                    "feed closed; consumers stopped, groups deleted"
                );
            }
        });
    }
}

/// A feed consumer's handler: pushes each delivered event into the mailbox
/// as a frame. It never touches the SSE `id`.
struct ToBrowser {
    consumer: FeedConsumer,
    mailbox: mpsc::Sender<FeedFrame>,
}

impl ToBrowser {
    fn new(consumer: FeedConsumer, mailbox: mpsc::Sender<FeedFrame>) -> Self {
        Self { consumer, mailbox }
    }
}

#[async_trait]
impl EventHandler<serde_json::Value> for ToBrowser {
    async fn handle(
        &self,
        event: EventV1,
        _delivery: &Delivery,
    ) -> Result<HandlerOutcome, ConsumerError> {
        let (Some(partition), Some(sequence)) = (event.partition(), event.sequence()) else {
            return Err(EventBrokerError::Internal(
                "a delivered event carries no partition or sequence".to_owned(),
            ));
        };
        let frame = match self.consumer {
            FeedConsumer::MyReports => {
                // The broker checks a ready event's data against its schema
                // at publish, so this decodes; one that did not would be
                // skipped, as the page could not read its report anyway.
                let Some(ready) = event
                    .decode::<ReportReadyV1>()
                    .ok()
                    .and_then(EventV1::into_data)
                else {
                    return Ok(HandlerOutcome::Success);
                };
                FeedFrame::Ready {
                    partition,
                    sequence,
                    report_id: ready.report_id,
                }
            }
            FeedConsumer::TenantActivity => FeedFrame::Completed {
                partition,
                sequence,
                event_id: event.id(),
            },
        };
        // A closed mailbox means the feed is closing: there is no page left
        // to tell.
        self.mailbox.send(frame).await.ok();
        Ok(HandlerOutcome::Success)
    }
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod feed_tests;
