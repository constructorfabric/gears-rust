//! The reports service's api role answers `GET /reports/v1/feed?since=<as_of>`
//! with the caller's browser feed: a stream that starts 5 s before the instant
//! of the snapshot the page read before (`as_of` of the list), so an event stored
//! after the snapshot and before the feed opened still arrives. A user's feed
//! carries her own ready reports and her tenant's completions, never another
//! user's ready report; each frame carries only ids and an `id` the page
//! resumes from. Closing the feed deletes the two consumer groups it opened.
//! A feed without a valid `since`, or for a caller whose tenant is the nil
//! UUID, is refused before any broker call. While the broker cannot be
//! reached, a feed gets the generic 503.
//!
//! A feed opened again with a `Last-Event-ID` frame id delivers exactly what
//! was missed after it, its `id`s moving on from that one; a malformed
//! `Last-Event-ID` is ignored and the feed starts from `since`. Within one
//! connection a feed resumes from its last committed position after the
//! broker restarts, a feed opened with a `Last-Event-ID` too, with no
//! `cursor_reset`. A `since` far in the past replays only the caller's own
//! ready reports, and a ready report stored less than 5 s before the
//! snapshot still arrives. A feed resumed from an `id` the broker refuses,
//! as a broker that lost its data does, or one whose
//! retention removed an event after that `id`, sends one `cursor_reset` frame
//! per refused consumer, then reads that consumer from the earliest event the
//! broker holds.
//!
//! A feed ends at its lifetime, `feed_max_lifetime_secs` after it opened,
//! with no error frame and with both its groups deleted; opened again with
//! its last `id`, it delivers what was stored after that frame. An api whose
//! lifetime is 0 stops at start-up, naming the key.
//!
//! An api serves at most 32 feeds at once: an open past that gets 429 naming
//! the cap and creates nothing at the broker, until one of the open feeds
//! closes.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
mod common;

use std::path::Path;
use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use sea_orm::prelude::Uuid;
use sea_orm::{ConnectOptions, Database, DbBackend, FromQueryResult, Statement};
use serde_json::{Value, json};
use toolkit_gts::gts_id;

use common::{
    Binaries, BrokerCalls, BrokerTopology, Changes, Contract, EventBases, FlightControl,
    PLATFORM_SECRET, Policy, ReportsDatabase, Role, RunningBroker, Service, SseFrames, Topology,
    assert_never_logged, error_block, events, json_body, position, redact,
};

/// The bound on each request with its body, and on the head of each feed.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The bound on a feed's first frames. Before its first frame a feed's two
/// consumers create their groups, join, seek and open their streams, a few
/// broker round trips on loopback; a report submitted through the api also
/// passes the worker, which completes it on a local SQLite file in well
/// under a second. 20 s leaves a wide margin over both.
const FRAME_BOUND: Duration = Duration::from_secs(20);

/// How long a feed is read past its last expected frame for a frame it must
/// not carry. Every event such a frame could come from was stored before
/// this wait starts, on the partition the feed already delivered from (Bob's
/// feed reads the partition Alice's ready report reached her own feed on),
/// so it would arrive well within it.
const QUIET_BOUND: Duration = Duration::from_secs(5);

/// How long a test waits after a feed's frame before it stops the broker, so
/// the feed's consumer has committed that frame's position to its own offset
/// store: the consumer commits from a timer every 20 s (the SDK's default
/// commit mode, which the feed keeps), so a commit lands within 20 s of the
/// delivery. A store write, no broker call; 5 s on top is slack for the
/// timer's task to be scheduled.
const AUTO_COMMIT_WAIT: Duration = Duration::from_secs(25);

/// The longest a broker restart under an open feed may take, from the kill
/// to the new process being ready. Once its stream ends, the feed's consumer
/// tries to join again up to 16 times, the nth after 250 ms x n: the 16th
/// starts 34 s after the stream ended, and a consumer whose 16th attempt
/// fails ends. A restart past this bound would end the feed's consumer, not
/// test a resume.
const REJOIN_BUDGET: Duration = Duration::from_secs(34);

/// How long a test waits after a resumed feed's 200 before it stops the
/// broker, so both consumers have opened their streams: nothing a test can
/// read shows a stream open (the broker logs no line for it and the opening
/// frame carries no event). After the 200 each consumer joins, seeks and
/// opens its stream, three broker round trips on loopback, each well under
/// 100 ms, the two consumers side by side: about 0.3 s, so 5 s is a margin
/// of over 15x. No auto-commit can land within it: the SDK's timer ticks at
/// once, but it commits only positions of delivered frames, and the resumed
/// feed delivers none before the restart; no progress frame is due within
/// the broker's 30 s minimum between progress frames. So a commit that lands
/// within it is the opening frame's.
const OPEN_SETTLE: Duration = Duration::from_secs(5);

/// The bound on a closed feed's groups leaving the broker. The api notices
/// the closed connection at the latest when it next writes to it, its
/// keep-alive every 15 s; the close then stops both consumers (one leave
/// each) and deletes both groups, four broker round trips. 15 s plus 10 s.
const CLOSE_BOUND: Duration = Duration::from_secs(25);

/// The bound on [`FEED_CAPACITY`] closed feeds' groups leaving the broker.
/// The api notices a closed connection at the latest when it next writes to
/// it, its keep-alive every 15 s; each close then stops both consumers (one
/// leave each) and deletes both groups: 32 x 4 = 128 broker round trips, each
/// well under 100 ms, so under 13 s even one after another. 15 s plus 13 s is
/// 28 s; 45 s leaves a margin for a loaded machine.
const ALL_CLOSED_BOUND: Duration = Duration::from_secs(45);

/// The most feeds the api serves at once.
const FEED_CAPACITY: usize = 32;

/// What the api logs for an open past [`FEED_CAPACITY`].
const AT_CAPACITY: &str = "browser feed not opened: the api already serves 32 feeds";

/// The bound on the `cursor_reset` frames of a feed resumed from a position
/// the broker refuses. Each consumer creates its group, joins, has its SEEK
/// refused, leaves, waits 250 ms, joins again and seeks from the earliest
/// event: about eight broker round trips on loopback, each well under 100 ms,
/// and the 250 ms wait. 10 s leaves a wide margin over both consumers, which
/// run side by side.
const RESET_BOUND: Duration = Duration::from_secs(10);

/// How often a test reads the groups again while it waits for a closed
/// feed's groups to go, and the event log again while it waits for the
/// broker's sweep.
const CLOSE_POLL: Duration = Duration::from_millis(250);

/// The retention a test sets on the reports topic to have the broker remove
/// its events while the test runs: the shortest whole-second duration.
const SHORT_RETENTION: Duration = Duration::from_secs(1);

/// The bound on the broker's sweep removing every event of a partition,
/// from the publish of the last one, under [`SHORT_RETENTION`]. The broker
/// removes an event once its storage time is more than the retention before
/// its own wall clock, on a pass of a sweep that runs every 1 s by default:
/// the last event expires 1 s after its publish was answered, the next pass
/// starts at most 1 s later and removes every expired event of the partition
/// in one short transaction, and the test reads the event log again within
/// [`CLOSE_POLL`]: about 2.3 s. 5 s, on the test's monotonic clock from
/// before the publish, leaves over 2x.
const SWEEP_BOUND: Duration = Duration::from_secs(5);

/// How long a test waits after a feed's 200, or after its `cursor_reset`
/// frame, before it publishes, so the consumers' streams are open and the
/// event is delivered as it is stored: each consumer joins, seeks and opens
/// its stream in a few broker round trips on loopback, about 0.3 s (see
/// [`OPEN_SETTLE`]). Under [`SHORT_RETENTION`] an event the stream reads
/// later than 1 s after its publish may be removed first.
const STREAM_OPEN_WAIT: Duration = Duration::from_secs(2);

/// The variable that sets the api's `feed_max_lifetime_secs` through the
/// environment layer.
const LIFETIME_VARIABLE: &str = "APP__GEARS__REPORTS__CONFIG__FEED_MAX_LIFETIME_SECS";

/// The feed lifetime a test gives the api, as [`LIFETIME_VARIABLE`] sets it,
/// and as a duration.
const SHORT_LIFETIME_SECS: &str = "2";
const SHORT_LIFETIME: Duration = Duration::from_secs(2);

/// The bound on a feed's end, from its response head, under
/// [`SHORT_LIFETIME`]. The api starts the lifetime when the open returns,
/// before it answers the head, so the body ends at most 2 s after the head
/// left the api; the end then reaches the client as one last chunk on
/// loopback, well under 100 ms. 5 s leaves 3 s for a loaded machine.
const LIFETIME_END_BOUND: Duration = Duration::from_secs(5);

/// What the api logs when a feed reaches its lifetime.
const LIFETIME_END: &str = "feed closed at its lifetime; the page reconnects with a fresh token";

/// What the api logs when it opened a feed.
const FEED_OPENED: &str = "feed opened";

/// What the api logs for each ready report it writes to a feed.
const READY_SENT: &str = "report ready sent to the browser";

/// What the api logs for each completion it writes to a feed.
const ACTIVITY_SENT: &str = "tenant activity sent to the browser";

/// What the api logs once a feed's close stopped its consumers and deleted
/// both groups.
const FEED_CLOSED: &str = "feed closed; consumers stopped, groups deleted";

/// What the out-of-process bootstrap logs before it starts any gear.
const OUT_OF_PROCESS_START: &str = "OoP gear bootstrap starting";

/// The reports topic, as the broker's event log names it.
const REPORTS_TOPIC: &str =
    gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");

/// The longest a feed may take to be refused while the broker refuses
/// connections: its first broker call is a group's create, a POST the broker
/// client does not retry on a refused connection, so the api answers well
/// inside this, and a client that waited for its own 10 s timeout would fail
/// here.
const REFUSED_CONNECTION_BOUND: Duration = Duration::from_secs(5);

/// What the api logs once per consumer whose resumed position the broker
/// refused.
const CURSOR_REFUSED: &str = "feed cursor refused by the broker; reading from earliest";

/// What the broker SDK in the api logs for each SEEK the broker refuses.
const SEEK_FAILED: &str = "seek after JOIN failed; re-joining";

/// The error the broker SDK logs with [`SEEK_FAILED`] for a SEEK the broker
/// refused with 400: the REST answer names no offending position.
const SEEK_REFUSED_ERROR: &str = "0 seek position(s) outside the admissible range";

/// What the broker logs for each request it answers with a 4xx problem.
const CLIENT_PROBLEM: &str = "canonical error response (client)";

/// What the api logs when a feed is not opened because the broker cannot be
/// reached.
const NOT_OPENED_UNREACHABLE: &str = "browser feed not opened: the event broker cannot be reached";

const FEED_ROUTE: &str = "/reports/v1/feed";

const LIST_ROUTE: &str = "/reports/v1/reports";

const SUBMIT_ROUTE: &str = "/reports/v1/reports";

const READY: &str = gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const COMPLETED: &str =
    gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");
const ACTIVITY_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.activity.v1~");
const REPORT_RESOURCE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");

/// Sent on every request, so the `trace_id` of an error body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const BOB: &str = "11000000-0000-4000-8000-000000000002";

/// The nil UUID: a tenant that names no one.
const NIL: &str = "00000000-0000-0000-0000-000000000000";

/// The partition of every event tenant A's feeds show: ready and completed
/// events are partitioned by their tenant.
const FEED_PARTITION: u32 = 5;

/// The report of the ready event the tests publish themselves, and that
/// event's id.
const PUBLISHED_REPORT: &str = "c0000000-0000-4000-8000-000000000001";
const PUBLISHED_EVENT: &str = "e0000000-0000-4000-8000-000000000001";

/// The reports and the ids of the events the resume tests publish
/// themselves, in the order they publish them: ready r1, completed c1, ready
/// r2, completed c2, ready r3.
const REPORT_1: &str = "c7500000-0000-4000-8000-000000000001";
const REPORT_2: &str = "c7500000-0000-4000-8000-000000000002";
const REPORT_3: &str = "c7500000-0000-4000-8000-000000000003";
const READY_1: &str = "e7500000-0000-4000-8000-000000000001";
const READY_2: &str = "e7500000-0000-4000-8000-000000000002";
const READY_3: &str = "e7500000-0000-4000-8000-000000000003";
const COMPLETED_1: &str = "e7510000-0000-4000-8000-000000000001";
const COMPLETED_2: &str = "e7510000-0000-4000-8000-000000000002";

/// Bob's report, and its ready event, which Alice's feed never carries.
const BOBS_REPORT: &str = "c7520000-0000-4000-8000-000000000001";
const BOBS_READY: &str = "e7520000-0000-4000-8000-000000000001";

/// A `since` long before any event of a test's new broker.
const LONG_AGO: &str = "2000-01-01T00:00:00Z";

/// A digit run that appears nowhere else, planted in a `since` that is not a
/// time, so a body that quoted the value would show it, and in a malformed
/// `Last-Event-ID`, so a log line that quoted the header would show it.
const PLANTED: &str = "7314159";

/// The descriptions of the two groups a feed opens.
const MY_REPORTS_GROUP: &str = "the reports api feed: my_reports";
const TENANT_ACTIVITY_GROUP: &str = "the reports api feed: tenant_activity";

/// One answer of the api: its status and its JSON body.
type Answer = (StatusCode, Option<Value>);

/// A feed read to the end of its body.
#[derive(Debug, PartialEq)]
struct EndedFeed {
    status: StatusCode,
    /// Every frame, in order, as `id`, `event` and JSON `data`.
    frames: Vec<(String, String, Value)>,
    /// `Ok` for a clean end of the body, else the client's error.
    end: Result<(), String>,
    /// What followed the last whole frame: empty when the body ends on a
    /// frame's end.
    rest: String,
}

/// A feed the api refused: its status, its headers and its JSON body.
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    headers: HeaderMap,
    body: Option<Value>,
}

impl Refusal {
    /// The refusal as [`at_capacity`] states it: its status, its
    /// `Retry-After` header and its body.
    fn into_stated(self) -> (StatusCode, Option<HeaderValue>, Option<Value>) {
        (
            self.status,
            self.headers.get(RETRY_AFTER).cloned(),
            self.body,
        )
    }
}

/// The calls a test makes to the api role and, as a worker, to the broker.
struct FeedCalls<'a> {
    api: &'a Service,
    /// The broker's publish URL, read once, so a test can stop the broker
    /// while it still calls the api.
    publish_url: String,
    /// The broker's list of consumer groups at its largest page, 200, read
    /// once, as [`Self::publish_url`].
    groups_url: String,
    client: reqwest::Client,
    /// A feed outlives any total timeout; each read is bounded by the test.
    stream_client: reqwest::Client,
}

impl<'a> FeedCalls<'a> {
    fn new(api: &'a Service, broker: &RunningBroker) -> Self {
        Self {
            api,
            publish_url: broker.url("/event-broker/v1/events"),
            groups_url: broker.url("/event-broker/v1/consumer-groups?limit=200"),
            client: reqwest::Client::builder()
                .timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the HTTP client: {error}")),
            stream_client: reqwest::Client::builder()
                .build()
                .unwrap_or_else(|error| panic!("build the stream client: {error}")),
        }
    }

    /// `GET /reports/v1/reports` as `token`.
    async fn list(&self, token: &str) -> Answer {
        self.send(self.client.get(self.api.url(LIST_ROUTE)).bearer_auth(token))
            .await
    }

    /// `POST /reports/v1/reports` with fixed amounts as `token`.
    async fn submit(&self, token: &str) -> Answer {
        self.send(
            self.client
                .post(self.api.url(SUBMIT_ROUTE))
                .bearer_auth(token)
                .json(&json!({ "travel_cents": 12000, "meals_cents": 3500 })),
        )
        .await
    }

    /// `GET /reports/v1/feed<query>` as `token`, answered as a whole, for a
    /// refused feed; `query` is empty or starts with `?`.
    async fn refused_feed(&self, token: &str, query: &str) -> Answer {
        self.send(
            self.client
                .get(self.api.url(&format!("{FEED_ROUTE}{query}")))
                .bearer_auth(token),
        )
        .await
    }

    /// `GET /event-broker/v1/consumer-groups?limit=200` as `token`: every
    /// group of the caller's tenant up to the broker's largest page, its
    /// status and JSON body.
    async fn list_all_groups(&self, token: &str) -> Answer {
        self.send(self.client.get(&self.groups_url).bearer_auth(token))
            .await
    }

    /// Sends `GET /reports/v1/feed?since=<since>` as `token`: the response,
    /// kept open, when it is 200; else the refusal, read whole and boxed, as
    /// its header map is large. The head arrives within [`REQUEST_BOUND`],
    /// and a refusal's body too.
    async fn try_open_feed(
        &self,
        token: &str,
        since: &str,
    ) -> Result<reqwest::Response, Box<Refusal>> {
        let Ok(sent) =
            tokio::time::timeout(REQUEST_BOUND, self.feed_request(token, since).send()).await
        else {
            panic!("no feed head within {REQUEST_BOUND:?}");
        };
        let response = sent.unwrap_or_else(|error| panic!("open the feed: {error}"));
        let status = response.status();
        if status == StatusCode::OK {
            return Ok(response);
        }
        let headers = response.headers().clone();
        let Ok(body) = tokio::time::timeout(REQUEST_BOUND, json_body(response)).await else {
            panic!("no body of the refused feed within {REQUEST_BOUND:?}");
        };
        Err(Box::new(Refusal {
            status,
            headers,
            body,
        }))
    }

    /// Opens `GET /reports/v1/feed?since=<since>` as `token` and keeps the
    /// response to read frames from. `since` is an `as_of` the api wrote or
    /// [`LONG_AGO`], which hold no character a query must escape.
    async fn open_feed(&self, token: &str, since: &str) -> SseFrames {
        SseFrames::open(self.feed_request(token, since), REQUEST_BOUND).await
    }

    /// As [`Self::open_feed`], resuming from `last_event_id`, sent as the
    /// `Last-Event-ID` header.
    async fn resume_feed(&self, token: &str, since: &str, last_event_id: &str) -> SseFrames {
        SseFrames::open(
            self.feed_request(token, since)
                .header("Last-Event-ID", last_event_id),
            REQUEST_BOUND,
        )
        .await
    }

    /// `GET /reports/v1/feed?since=<since>` as `token`, not sent yet.
    fn feed_request(&self, token: &str, since: &str) -> reqwest::RequestBuilder {
        self.stream_client
            .get(self.api.url(&format!("{FEED_ROUTE}?since={since}")))
            .bearer_auth(token)
            .header("traceparent", TRACE_PARENT)
    }

    /// Opens `GET /reports/v1/feed?since=<since>` as `token` with `headers`
    /// and reads its body to the end, within [`LIFETIME_END_BOUND`] for the
    /// whole body from the response head: the feed read whole, and how long
    /// after the request was sent its body ended. A keep-alive, a block of
    /// `:` comment lines only, is skipped; under [`SHORT_LIFETIME`] none is
    /// due, the first comes after 15 s.
    ///
    /// # Panics
    ///
    /// Panics if no head arrives within [`REQUEST_BOUND`], the body does not
    /// end within [`LIFETIME_END_BOUND`], or a frame lacks `id`, `event` or
    /// JSON `data`.
    async fn read_feed_to_end(
        &self,
        token: &str,
        since: &str,
        headers: &[(&str, &str)],
    ) -> (EndedFeed, Duration) {
        let request = headers
            .iter()
            .fold(self.feed_request(token, since), |request, (name, value)| {
                request.header(*name, *value)
            });
        let sent = tokio::time::Instant::now();
        let Ok(answered) = tokio::time::timeout(REQUEST_BOUND, request.send()).await else {
            panic!("no feed head within {REQUEST_BOUND:?}");
        };
        let mut response = answered.unwrap_or_else(|error| panic!("open the feed: {error}"));
        let status = response.status();
        let read = async {
            let mut body = String::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => body.push_str(&String::from_utf8_lossy(&chunk)),
                    Ok(None) => return (body, Ok(())),
                    Err(error) => return (body, Err(error.to_string())),
                }
            }
        };
        let Ok((body, end)) = tokio::time::timeout(LIFETIME_END_BOUND, read).await else {
            panic!("the feed did not end within {LIFETIME_END_BOUND:?} of its head");
        };
        let ended_after = sent.elapsed();
        let mut blocks: Vec<&str> = body.split("\n\n").collect();
        let rest = blocks.pop().unwrap_or_default().to_owned();
        let frames = blocks
            .into_iter()
            .map(redact)
            .filter(|block| !block.lines().all(|line| line.starts_with(':')))
            .map(|block| {
                let field = |name: &str| {
                    block
                        .lines()
                        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
                        .map(str::to_owned)
                };
                let (Some(id), Some(event), Some(data)) =
                    (field("id"), field("event"), field("data"))
                else {
                    panic!("not a feed frame: {block:?}");
                };
                let Ok(data) = serde_json::from_str(&data) else {
                    panic!("feed frame data is not JSON: {block:?}");
                };
                (id, event, data)
            })
            .collect();
        (
            EndedFeed {
                status,
                frames,
                end,
                rest: redact(&rest),
            },
            ended_after,
        )
    }

    /// Publishes, as `token`, the ready event `event` of `owner`'s report
    /// `report` in tenant A, as the worker builds it.
    async fn publish_ready(
        &self,
        token: &str,
        event: &str,
        report: &str,
        owner: &str,
    ) -> (StatusCode, String) {
        self.publish(
            token,
            &json!({
                "id": event,
                "type": READY,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": report,
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": owner,
                "occurred_at": "2026-12-03T10:00:00Z",
                "data": { "report_id": report },
            }),
        )
        .await
    }

    /// Publishes, as `token`, the completed event `event` of tenant A, as the
    /// worker builds it: the tenant is its subject, it has no owner and no
    /// data.
    async fn publish_completed(&self, token: &str, event: &str) -> (StatusCode, String) {
        self.publish(
            token,
            &json!({
                "id": event,
                "type": COMPLETED,
                "subject_tenant": TENANT_A,
                "source": "process-tests",
                "subject": TENANT_A,
                "subject_type": ACTIVITY_SUBJECT_TYPE,
                "occurred_at": "2026-12-03T10:00:00Z",
                "data": {},
            }),
        )
        .await
    }

    /// Publishes `event` as `token` and asks the broker to answer once it is
    /// stored (`Prefer: wait=5`): the status and the body as redacted text.
    async fn publish(&self, token: &str, event: &Value) -> (StatusCode, String) {
        let response = self
            .client
            .post(&self.publish_url)
            .bearer_auth(token)
            .header("Prefer", "wait=5")
            .json(event)
            .send()
            .await
            .unwrap_or_else(|error| panic!("publish: {error}"));
        let status = response.status();
        let body = response
            .text()
            .await
            .unwrap_or_else(|error| panic!("read the publish answer: {error}"));
        (status, redact(&body))
    }

    /// Sends `request` with [`TRACE_PARENT`] and reads its status and JSON
    /// body.
    async fn send(&self, request: reqwest::RequestBuilder) -> Answer {
        let response = request
            .header("traceparent", TRACE_PARENT)
            .send()
            .await
            .unwrap_or_else(|error| panic!("send: {error}"));
        (response.status(), json_body(response).await)
    }
}

/// The `as_of` of an empty first page of the caller's reports, after the
/// whole answer is asserted.
fn as_of_of_empty(listed: &Answer) -> String {
    let as_of = listed
        .1
        .as_ref()
        .map_or(Value::Null, |body| body["as_of"].clone());
    assert_eq!(
        listed,
        &(
            StatusCode::OK,
            Some(json!({ "as_of": as_of, "items": [], "next_before": null }))
        )
    );
    let Some(as_of) = as_of.as_str() else {
        panic!("an as_of: {listed:?}");
    };
    as_of.to_owned()
}

/// The groups of `listed`, ordered by description, so a list of groups
/// created a moment apart compares whole.
fn by_description(listed: (StatusCode, Option<Value>)) -> (StatusCode, Option<Value>) {
    let (status, mut body) = listed;
    if let Some(Value::Array(items)) = body.as_mut().and_then(|body| body.get_mut("items")) {
        items.sort_by_key(|item| item["description"].to_string());
    }
    (status, body)
}

/// The 400 a feed gets for `since`: the field and the rule it breaks, never
/// its value; `instance` is the path, without the query.
fn invalid_since(description: &str, reason: &str) -> Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": "Request validation failed",
        "instance": FEED_ROUTE,
        "trace_id": TRACE_ID,
        "context": {
            "resource_type": REPORT_RESOURCE,
            "field_violations": [{
                "field": "since",
                "description": description,
                "reason": reason,
            }],
        },
    })
}

/// A `report_ready` frame as the feed writes it: `id`, `event`, `data`.
fn ready_frame(id: &str, report: &str) -> (String, String, Value) {
    (
        id.to_owned(),
        "report_ready".to_owned(),
        json!({ "report_id": report }),
    )
}

/// A `cursor_reset` frame as the feed writes it: `id`, `event`, `data`.
fn reset_frame(id: &str, consumer: &str) -> (String, String, Value) {
    (
        id.to_owned(),
        "cursor_reset".to_owned(),
        json!({ "consumer": consumer }),
    )
}

/// A `report_completed` frame as the feed writes it: `id`, `event`, `data`.
fn completed_frame(id: &str, event: &str) -> (String, String, Value) {
    (
        id.to_owned(),
        "report_completed".to_owned(),
        json!({ "event_id": event }),
    )
}

/// The broker's answer to a publish it stored.
fn stored() -> (StatusCode, String) {
    (StatusCode::CREATED, String::new())
}

/// The head (`hwm`) and the `floor`, the highest sequence the sweep removed,
/// of partition [`FEED_PARTITION`] of the reports topic, as the broker's
/// running event log holds them: one row, read on a read-only connection of
/// its own that waits up to [`SWEEP_BOUND`] for SQLite's lock, closed before
/// it returns.
async fn feed_partition_bounds(event_log: &Path) -> Vec<Value> {
    let dsn = format!("sqlite://{}?mode=ro", event_log.display());
    let mut options = ConnectOptions::new(dsn.as_str());
    options
        .max_connections(1)
        .map_sqlx_sqlite_opts(|options| options.busy_timeout(SWEEP_BOUND));
    let connection = Database::connect(options)
        .await
        .unwrap_or_else(|error| panic!("open {dsn}: {error}"));
    let rows = Value::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT p.hwm, p.floor FROM evbk__partition p \
         JOIN evbk__log l ON l.topic_uuid = p.topic_uuid \
         WHERE l.topic_id = ? AND p.partition = ?",
        [REPORTS_TOPIC.into(), FEED_PARTITION.into()],
    ))
    .all(&connection)
    .await
    .unwrap_or_else(|error| panic!("read the partition bounds: {error}"));
    connection
        .close()
        .await
        .unwrap_or_else(|error| panic!("close the event log: {error}"));
    rows
}

/// Alice reads her list and keeps its `as_of`. Worker-a then publishes a
/// ready event of Alice's, and the broker answers 201 once it is stored.
/// Alice opens her feed with `since=<as_of>`: its first frame is that ready
/// report, though it was stored before the feed opened, whole: the `id`
/// names the partition and the ready event's sequence, and no completion.
#[tokio::test(flavor = "multi_thread")]
async fn a_feed_from_the_snapshot_instant_delivers_a_ready_stored_before_it_opened() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    assert_eq!(
        calls
            .publish_ready(&worker_a, PUBLISHED_EVENT, PUBLISHED_REPORT, ALICE)
            .await,
        (StatusCode::CREATED, String::new())
    );
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);

    assert_eq!(
        feed.next_feed_frame(FRAME_BOUND).await,
        (
            // The first event of the partition on a new broker.
            format!("{FEED_PARTITION}.1.-"),
            "report_ready".to_owned(),
            json!({ "report_id": PUBLISHED_REPORT }),
        )
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice and Bob, both of tenant A, each read a list and open a feed from
/// its `as_of`. Alice submits a report through the api. Alice's feed shows
/// her ready report and the tenant's completion, in either order, the `id`
/// of each frame the line up to it. Bob's feed shows the same completion
/// and then nothing within [`QUIET_BOUND`]: never Alice's ready report.
/// The api's lines say the same: it logs the ready report sent to Alice's
/// feed only, and the tenant's completion sent once per feed, Alice's and
/// Bob's, each with the completion's `event_id` and `sequence`.
#[tokio::test(flavor = "multi_thread")]
async fn bobs_feed_never_carries_alices_ready() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let bob = idp.token(TestClaims::of(Persona::Bob));

    // Migrated once, so the two roles never migrate the file at the same time.
    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let worker = Service::start_with(&topology, Role::Worker, &shared).await;
    let mut api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    let alice_as_of = as_of_of_empty(&calls.list(&alice).await);
    let bob_as_of = as_of_of_empty(&calls.list(&bob).await);
    let mut alice_feed = calls.open_feed(&alice, &alice_as_of).await;
    let mut bob_feed = calls.open_feed(&bob, &bob_as_of).await;
    assert_eq!(
        (alice_feed.status(), bob_feed.status()),
        (StatusCode::OK, StatusCode::OK)
    );

    let submitted = calls.submit(&alice).await;
    let report_id = submitted
        .1
        .as_ref()
        .map_or(Value::Null, |body| body["report_id"].clone());
    assert_eq!(
        submitted,
        (
            StatusCode::ACCEPTED,
            Some(json!({ "report_id": report_id }))
        )
    );

    let first = alice_feed.next_feed_frame(FRAME_BOUND).await;
    let second = alice_feed.next_feed_frame(FRAME_BOUND).await;
    // The sequences are the broker's: a request partitioned by its random id
    // can land on this partition first and shift them. Read back from the
    // `id` each frame's own consumer moved.
    let sequence_in =
        |id: &str, part: usize| id.split('.').nth(part).unwrap_or_default().to_owned();
    let (ready, completed) = if first.1 == "report_ready" {
        (sequence_in(&first.0, 1), sequence_in(&second.0, 2))
    } else {
        (sequence_in(&second.0, 1), sequence_in(&first.0, 2))
    };
    let completion = |id: String| {
        let event_id = if first.1 == "report_completed" {
            first.2["event_id"].clone()
        } else {
            second.2["event_id"].clone()
        };
        (
            id,
            "report_completed".to_owned(),
            json!({ "event_id": event_id }),
        )
    };
    let ready_frame = |id: String| {
        (
            id,
            "report_ready".to_owned(),
            json!({ "report_id": report_id }),
        )
    };
    let expected = if first.1 == "report_ready" {
        [
            ready_frame(format!("{FEED_PARTITION}.{ready}.-")),
            completion(format!("{FEED_PARTITION}.{ready}.{completed}")),
        ]
    } else {
        [
            completion(format!("{FEED_PARTITION}.-.{completed}")),
            ready_frame(format!("{FEED_PARTITION}.{ready}.{completed}")),
        ]
    };
    assert_eq!([first.clone(), second.clone()], expected, "Alice's feed");
    let Some(event_id) = expected
        .iter()
        .find(|frame| frame.1 == "report_completed")
        .and_then(|frame| frame.2["event_id"].as_str())
    else {
        panic!("a completion with an event id: {expected:?}");
    };
    assert!(Uuid::parse_str(event_id).is_ok(), "{event_id}");

    assert_eq!(
        bob_feed.next_feed_frame(FRAME_BOUND).await,
        (
            format!("{FEED_PARTITION}.-.{completed}"),
            "report_completed".to_owned(),
            json!({ "event_id": event_id }),
        ),
        "Bob's feed"
    );
    assert_eq!(
        bob_feed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "Bob's feed after the completion"
    );
    drop(calls);
    // Each line is logged before its frame is written; the console writer
    // runs on a thread of its own, so the lines are waited for.
    api.wait_for_events_by(
        ACTIVITY_SENT,
        2,
        tokio::time::Instant::now() + REQUEST_BOUND,
    )
    .await;
    let lines = api.output().redacted_lines();
    let sequence = |part: &str| {
        part.parse::<i64>()
            .unwrap_or_else(|error| panic!("a sequence, {part}: {error}"))
    };
    let activity_sent = |owner: &str| {
        json!({
            "message": ACTIVITY_SENT,
            "tenant": TENANT_A,
            "owner": owner,
            "event_type": COMPLETED,
            "sequence": sequence(&completed),
            "event_id": event_id,
        })
    };
    // Alice's and Bob's feeds write the completion independently: ordered
    // by owner, Alice first.
    let mut activity = events(&lines, ACTIVITY_SENT);
    activity.sort_by_key(|line| line["owner"].as_str().unwrap_or_default().to_owned());
    assert_eq!(activity, [activity_sent(ALICE), activity_sent(BOB)]);
    assert_eq!(
        events(&lines, READY_SENT),
        [json!({
            "message": READY_SENT,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": sequence(&ready),
            "report_id": report_id,
        })]
    );

    for output in [
        api.output(),
        worker.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice opens a feed; her tenant then holds exactly the feed's two groups,
/// hers. She reads one frame and closes the feed. Within [`CLOSE_BOUND`]
/// her tenant holds no group. The api's lines say the same: it logs the
/// feed opened once, with the `as_of` sent as its `start`, the ready report
/// sent to the feed once, and the feed closed once, after the groups are
/// gone.
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_feed_deletes_both_its_groups() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let mut api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);
    let broker_calls = BrokerCalls::new(&broker);
    let read_back = |item: &Value, member: &str| item[member].clone();

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);

    let listed = by_description(broker_calls.list_consumer_groups(&alice).await);
    let item = |n: usize| {
        listed
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["items"][n].clone())
    };
    let group = |n: usize, description: &str| {
        json!({
            "id": read_back(&item(n), "id"),
            "kind": "anonymous",
            "tenant": TENANT_A,
            "owner_principal": ALICE,
            "description": description,
            "created_at": read_back(&item(n), "created_at"),
        })
    };
    assert_eq!(
        listed,
        (
            StatusCode::OK,
            Some(json!({
                "items": [group(0, MY_REPORTS_GROUP), group(1, TENANT_ACTIVITY_GROUP)],
                "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
            })),
        ),
        "Alice's groups while the feed is open"
    );

    assert_eq!(
        calls
            .publish_ready(&worker_a, PUBLISHED_EVENT, PUBLISHED_REPORT, ALICE)
            .await,
        (StatusCode::CREATED, String::new())
    );
    assert_eq!(
        feed.next_feed_frame(FRAME_BOUND).await,
        (
            // The first event of the partition on a new broker.
            format!("{FEED_PARTITION}.1.-"),
            "report_ready".to_owned(),
            json!({ "report_id": PUBLISHED_REPORT }),
        )
    );
    drop(feed);

    let none = (
        StatusCode::OK,
        Some(json!({
            "items": [],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
        })),
    );
    let gone = tokio::time::timeout(CLOSE_BOUND, async {
        loop {
            let listed = broker_calls.list_consumer_groups(&alice).await;
            if listed == none {
                return listed;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    let Ok(listed) = gone else {
        panic!(
            "the feed's groups are still listed after {CLOSE_BOUND:?}: {:?}",
            broker_calls.list_consumer_groups(&alice).await
        );
    };
    assert_eq!(listed, none, "Alice's groups after the feed closed");
    drop(calls);
    // The close logs after its deletes; the console writer runs on a thread
    // of its own, so the line is waited for.
    api.wait_for_events_by(FEED_CLOSED, 1, tokio::time::Instant::now() + REQUEST_BOUND)
        .await;
    let lines = api.output().redacted_lines();
    assert_eq!(
        events(&lines, FEED_OPENED),
        [json!({ "message": FEED_OPENED, "tenant": TENANT_A, "owner": ALICE, "start": as_of })]
    );
    assert_eq!(
        events(&lines, READY_SENT),
        [json!({
            "message": READY_SENT,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 1,
            "report_id": PUBLISHED_REPORT,
        })]
    );
    assert_eq!(
        events(&lines, FEED_CLOSED),
        [json!({ "message": FEED_CLOSED, "tenant": TENANT_A, "owner": ALICE })]
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// A feed without `since`, with `since=yesterday` or with a `since` holding
/// planted digits gets 400 naming `since` and its rule; no body holds the
/// value sent, `instance` included (it is the path, without the query).
/// Alice with a nil tenant gets 403 before any broker call. No refused feed
/// leaves a group at the broker, and no refused feed logs `feed opened`
/// either.
#[tokio::test(flavor = "multi_thread")]
async fn a_feed_without_a_valid_since_or_for_a_nil_caller_is_refused() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let nil_tenant: Uuid = NIL
        .parse()
        .unwrap_or_else(|error| panic!("parse the nil UUID: {error}"));
    let alice_without_tenant = idp.token(TestClaims::of(Persona::Alice).tenant(nil_tenant));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    let not_a_time = invalid_since("since must be an RFC 3339 time", "INVALID_FORMAT");
    let cases = [
        (
            String::new(),
            invalid_since("since is required", "REQUIRED"),
        ),
        ("?since=yesterday".to_owned(), not_a_time.clone()),
        (format!("?since=X{PLANTED}8"), not_a_time),
    ];
    for (query, expected) in cases {
        let (status, body) = calls.refused_feed(&alice, &query).await;
        assert!(!format!("{body:?}").contains(PLANTED), "{query}: {body:?}");
        assert_eq!(
            (status, body),
            (StatusCode::BAD_REQUEST, Some(expected)),
            "{query}"
        );
    }
    assert_eq!(
        calls
            .refused_feed(&alice_without_tenant, "?since=2026-12-03T10:00:00.000Z")
            .await,
        (
            StatusCode::FORBIDDEN,
            Some(json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": FEED_ROUTE,
                "trace_id": TRACE_ID,
                "context": {
                    "reason": "the caller has no identity: its subject or tenant is the nil UUID",
                    "resource_type": REPORT_RESOURCE,
                },
            }))
        ),
        "Alice with a nil tenant"
    );
    assert_eq!(
        BrokerCalls::new(&broker).list_consumer_groups(&alice).await,
        (
            StatusCode::OK,
            Some(json!({
                "items": [],
                "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
            })),
        ),
        "Alice's groups after the refused feeds"
    );
    assert_eq!(
        events(&api.output().redacted_lines(), FEED_OPENED),
        Vec::<Value>::new()
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// With the broker stopped, Alice's feed from her list's `as_of` gets 503
/// with the generic body, within [`REFUSED_CONNECTION_BOUND`]; the api logs
/// `browser feed not opened: the event broker cannot be reached` with the
/// tenant, the owner and the broker client's error, and the body says
/// nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_feed_while_the_broker_is_down_gets_the_generic_503() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let mut api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);
    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let broker_lines = broker.output().lines_for_leak_check();
    // Holds the broker's home and port until the test ends.
    let _stopped = broker.stop_keeping_home().await;

    let started = tokio::time::Instant::now();
    let answer = calls.refused_feed(&alice, &format!("?since={as_of}")).await;
    let took = started.elapsed();
    assert_eq!(
        answer,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some(json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
                "title": "Service Unavailable",
                "status": 503,
                "detail": "Service temporarily unavailable",
                "instance": FEED_ROUTE,
                "trace_id": TRACE_ID,
                "context": {},
            }))
        )
    );
    assert!(took < REFUSED_CONNECTION_BOUND, "{took:?}");
    drop(calls);

    assert_eq!(
        api.wait_for_event(NOT_OPENED_UNREACHABLE).await,
        json!({
            "message": NOT_OPENED_UNREACHABLE,
            "tenant": TENANT_A,
            "owner": ALICE,
            // The broker client's transport error, with the HTTP client's
            // own text for a refused connection.
            "error": "the browser feed could not be opened: transport: Transport error: client \
                      error (Connect)",
        })
    );

    assert_never_logged(PLATFORM_SECRET, &broker_lines);
    for output in [
        api.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice opens a feed from her list's `as_of`; worker-a publishes ready r1
/// (sequence 1 of a new broker's partition) and completed c1 (2), and the
/// feed shows both, in either order, the last `id` `5.1.2`. Alice closes the
/// feed; r2 (3), c2 (4) and r3 (5) are published. Her feed opened again with
/// `Last-Event-ID: 5.1.2` and the same `since` shows exactly r2, r3 and c2,
/// r2 before r3, each `id` moving only its own frame's part from `5.1.2` on
/// to `5.5.4`; then nothing within [`QUIET_BOUND`]: never r1 or c1 again.
/// The api logs `feed opened` twice: the first with the `since` sent as its
/// `start`, the second with the `Last-Event-ID` sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_with_last_event_id_delivers_exactly_what_was_missed() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let mut api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);
    assert_eq!(
        [
            calls
                .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
                .await,
            calls.publish_completed(&worker_a, COMPLETED_1).await,
        ],
        [stored(), stored()]
    );
    let first_open = [
        feed.next_feed_frame(FRAME_BOUND).await,
        feed.next_feed_frame(FRAME_BOUND).await,
    ];
    let ready_first = [
        ready_frame("5.1.-", REPORT_1),
        completed_frame("5.1.2", COMPLETED_1),
    ];
    let completed_first = [
        completed_frame("5.-.2", COMPLETED_1),
        ready_frame("5.1.2", REPORT_1),
    ];
    assert!(
        first_open == ready_first || first_open == completed_first,
        "the first open: {first_open:?}"
    );
    drop(feed);

    assert_eq!(
        [
            calls
                .publish_ready(&worker_a, READY_2, REPORT_2, ALICE)
                .await,
            calls.publish_completed(&worker_a, COMPLETED_2).await,
            calls
                .publish_ready(&worker_a, READY_3, REPORT_3, ALICE)
                .await,
        ],
        [stored(), stored(), stored()]
    );
    let mut resumed = calls.resume_feed(&alice, &as_of, "5.1.2").await;
    assert_eq!(resumed.status(), StatusCode::OK);
    let missed = [
        resumed.next_feed_frame(FRAME_BOUND).await,
        resumed.next_feed_frame(FRAME_BOUND).await,
        resumed.next_feed_frame(FRAME_BOUND).await,
    ];
    let allowed = [
        [
            ready_frame("5.3.2", REPORT_2),
            ready_frame("5.5.2", REPORT_3),
            completed_frame("5.5.4", COMPLETED_2),
        ],
        [
            ready_frame("5.3.2", REPORT_2),
            completed_frame("5.3.4", COMPLETED_2),
            ready_frame("5.5.4", REPORT_3),
        ],
        [
            completed_frame("5.1.4", COMPLETED_2),
            ready_frame("5.3.4", REPORT_2),
            ready_frame("5.5.4", REPORT_3),
        ],
    ];
    assert!(allowed.contains(&missed), "the resumed feed: {missed:?}");
    assert_eq!(
        resumed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "the resumed feed after what was missed"
    );
    drop(calls);
    // Each open is logged before its head is answered; the console writer
    // runs on a thread of its own, so the lines are waited for.
    assert_eq!(
        api.wait_for_events_by(FEED_OPENED, 2, tokio::time::Instant::now() + REQUEST_BOUND)
            .await,
        [
            json!({ "message": FEED_OPENED, "tenant": TENANT_A, "owner": ALICE, "start": as_of }),
            json!({ "message": FEED_OPENED, "tenant": TENANT_A, "owner": ALICE, "start": "5.1.2" }),
        ]
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// As a reconnect up to the close: ready r1 and completed c1 shown, the feed
/// closed. Alice's feed opened again with the malformed `Last-Event-ID:
/// 5.1a<planted digits>.2` and the same `since` answers 200 and starts from
/// `since`, as a first open does: r1 and c1 again, in either order, then
/// nothing within [`QUIET_BOUND`]. The api never logs the header's value:
/// `1a` and the planted digits after it appear in none of its lines (the
/// digits alone could match a long digit run in an unrelated line).
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_last_event_id_is_ignored_and_the_feed_starts_at_since() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);
    assert_eq!(
        [
            calls
                .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
                .await,
            calls.publish_completed(&worker_a, COMPLETED_1).await,
        ],
        [stored(), stored()]
    );
    let ready_first = [
        ready_frame("5.1.-", REPORT_1),
        completed_frame("5.1.2", COMPLETED_1),
    ];
    let completed_first = [
        completed_frame("5.-.2", COMPLETED_1),
        ready_frame("5.1.2", REPORT_1),
    ];
    let first_open = [
        feed.next_feed_frame(FRAME_BOUND).await,
        feed.next_feed_frame(FRAME_BOUND).await,
    ];
    assert!(
        first_open == ready_first || first_open == completed_first,
        "the first open: {first_open:?}"
    );
    drop(feed);

    let mut reopened = calls
        .resume_feed(&alice, &as_of, &format!("5.1a{PLANTED}.2"))
        .await;
    assert_eq!(reopened.status(), StatusCode::OK);
    let replayed = [
        reopened.next_feed_frame(FRAME_BOUND).await,
        reopened.next_feed_frame(FRAME_BOUND).await,
    ];
    assert!(
        replayed == ready_first || replayed == completed_first,
        "the feed opened with a malformed Last-Event-ID: {replayed:?}"
    );
    assert_eq!(
        reopened.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "the feed opened with a malformed Last-Event-ID, after r1 and c1"
    );

    assert_never_logged(
        &format!("1a{PLANTED}"),
        &api.output().lines_for_leak_check(),
    );
    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice's feed shows ready r1 (`5.1.-`). After [`AUTO_COMMIT_WAIT`], so the
/// feed's consumer has committed r1, the broker is killed and started again
/// on its data directory, within [`REJOIN_BUDGET`]; the same feed's consumer
/// joins again and asks its offset store where to start. Ready r2, published
/// after the restart, is the feed's next frame (`5.2.-`), then nothing within
/// [`QUIET_BOUND`]: r1 is not replayed, so the consumer resumed after its
/// commit and did not start again from `since`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_drop_within_one_connection_resumes_from_the_committed_offset() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker_topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&broker_topology).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
            .await,
        stored()
    );
    assert_eq!(
        feed.next_feed_frame(FRAME_BOUND).await,
        ready_frame("5.1.-", REPORT_1)
    );
    tokio::time::sleep(AUTO_COMMIT_WAIT).await;

    let stopped_at = tokio::time::Instant::now();
    let broker = broker
        .stop_keeping_home()
        .await
        .restart(&broker_topology)
        .await;
    let restart = stopped_at.elapsed();
    assert!(
        restart < REJOIN_BUDGET,
        "the broker restart took {restart:?}"
    );
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_2, REPORT_2, ALICE)
            .await,
        stored()
    );
    assert_eq!(
        feed.next_feed_frame(FRAME_BOUND).await,
        ready_frame("5.2.-", REPORT_2),
        "the feed after the restart"
    );
    assert_eq!(
        feed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "the feed after r2"
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice's feed from her list's `as_of` shows ready r1 (sequence 1) and
/// completed c1 (2), in either order, the last `id` `5.1.2`; she closes it,
/// and its groups leave the broker. Her feed opened again with
/// `Last-Event-ID: 5.1.2` and the same `since` asks the broker for partition
/// 5 after sequence 1 for `my_reports` and after 2 for `tenant_activity`,
/// both inside the partition, so the broker accepts both SEEKs; each
/// consumer's store holds that start unconfirmed until a commit for the
/// partition arrives. Each stream's opening frame commits every partition
/// the consumer holds, which confirms it. [`OPEN_SETTLE`] after the 200,
/// the broker is killed and started again on its data directory, within
/// [`REJOIN_BUDGET`]; both consumers join again and seek from their commits.
/// Ready r2, published after the restart, is the feed's next frame
/// (`5.3.2`), then nothing within [`QUIET_BOUND`]: no `cursor_reset` and no
/// replay of r1 or c1. The api logs neither a reset line nor a refused
/// SEEK.
///
/// The restart comes before the consumers' first auto-commit after the
/// resume, so the opening frame is the only commit that can have confirmed
/// the starts: the resumed feed delivers nothing before the restart, so the
/// 20 s auto-commit has no delivered position to commit, and no progress
/// frame is due within the broker's 30 s minimum between progress frames.
/// Unconfirmed at the restart's re-JOIN, a start reads as refused: a
/// `cursor_reset` per consumer and a replay from the earliest event.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_drop_after_a_resume_sends_no_cursor_reset() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker_topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&broker_topology).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);
    let broker_calls = BrokerCalls::new(&broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);
    assert_eq!(
        [
            calls
                .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
                .await,
            calls.publish_completed(&worker_a, COMPLETED_1).await,
        ],
        [stored(), stored()]
    );
    let first_open = [
        feed.next_feed_frame(FRAME_BOUND).await,
        feed.next_feed_frame(FRAME_BOUND).await,
    ];
    let ready_first = [
        ready_frame("5.1.-", REPORT_1),
        completed_frame("5.1.2", COMPLETED_1),
    ];
    let completed_first = [
        completed_frame("5.-.2", COMPLETED_1),
        ready_frame("5.1.2", REPORT_1),
    ];
    assert!(
        first_open == ready_first || first_open == completed_first,
        "the first open: {first_open:?}"
    );
    drop(feed);

    // The closed feed's consumers stop before the broker does, so only the
    // resumed feed's consumers meet the restart.
    let none = (
        StatusCode::OK,
        Some(json!({
            "items": [],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
        })),
    );
    let gone = tokio::time::timeout(CLOSE_BOUND, async {
        loop {
            if broker_calls.list_consumer_groups(&alice).await == none {
                return;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "the closed feed's groups are still listed after {CLOSE_BOUND:?}: {:?}",
        broker_calls.list_consumer_groups(&alice).await
    );
    drop(broker_calls);

    let mut resumed = calls.resume_feed(&alice, &as_of, "5.1.2").await;
    assert_eq!(resumed.status(), StatusCode::OK);
    tokio::time::sleep(OPEN_SETTLE).await;

    let stopped_at = tokio::time::Instant::now();
    let broker = broker
        .stop_keeping_home()
        .await
        .restart(&broker_topology)
        .await;
    let restart = stopped_at.elapsed();
    assert!(
        restart < REJOIN_BUDGET,
        "the broker restart took {restart:?}"
    );
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_2, REPORT_2, ALICE)
            .await,
        stored()
    );
    assert_eq!(
        resumed.next_feed_frame(FRAME_BOUND).await,
        ready_frame("5.3.2", REPORT_2),
        "the resumed feed after the restart"
    );
    assert_eq!(
        resumed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "the resumed feed after r2"
    );

    let lines = api.output().redacted_lines();
    assert_eq!(events(&lines, CURSOR_REFUSED), Vec::<Value>::new());
    assert_eq!(events(&lines, SEEK_FAILED), Vec::<Value>::new());

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice's feed from her list's `as_of` shows ready r1 (sequence 1) and
/// completed c1 (2), the last `id` `5.1.2`; she closes it, and its groups
/// leave the broker. The broker is then started again on its port with an
/// empty home, as a broker that lost its data. Alice's feed opened again with
/// `Last-Event-ID: 5.1.2` and the same `since` asks the broker for partition
/// 5 after sequence 1 for `my_reports` and after 2 for `tenant_activity`,
/// both above that partition's head, which holds nothing: the broker refuses
/// both SEEKs. The feed sends one `cursor_reset` per consumer, in either
/// order, each `id` the line with that consumer's part cleared. Ready r2,
/// published after the resets, is sequence 1 of the new broker and the next
/// frame (`5.1.-`), then nothing within [`QUIET_BOUND`]. The api logs the
/// reset line once per consumer and the refused SEEK twice.
///
/// The feed opens before anything is published to the new broker: with r2
/// stored first, `my_reports`' position 1 would be inside the partition and
/// accepted, and only `tenant_activity` would be refused.
///
/// The broker logs each refused request, and logs exactly two: the two
/// SEEKs, 400. The SDK logs no line when a consumer runs out of re-JOIN
/// attempts (the error ends its task), and the broker logs no line for an
/// answered request, so the budget is shown unspent by the two refused SEEKs
/// (an unanswered refusal repeats the SEEK up to 16 times per consumer) and
/// by r2 arriving; the count of all broker calls has no observable here.
#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_above_the_head_resets_both_consumers_then_delivers_the_next_report() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker_topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&broker_topology).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);
    let broker_calls = BrokerCalls::new(&broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);
    assert_eq!(
        [
            calls
                .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
                .await,
            calls.publish_completed(&worker_a, COMPLETED_1).await,
        ],
        [stored(), stored()]
    );
    let first_open = [
        feed.next_feed_frame(FRAME_BOUND).await,
        feed.next_feed_frame(FRAME_BOUND).await,
    ];
    let ready_first = [
        ready_frame("5.1.-", REPORT_1),
        completed_frame("5.1.2", COMPLETED_1),
    ];
    let completed_first = [
        completed_frame("5.-.2", COMPLETED_1),
        ready_frame("5.1.2", REPORT_1),
    ];
    assert!(
        first_open == ready_first || first_open == completed_first,
        "the first open: {first_open:?}"
    );
    drop(feed);

    // The closed feed's consumers stop before the broker does, so none of
    // them meets the new broker.
    let none = (
        StatusCode::OK,
        Some(json!({
            "items": [],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
        })),
    );
    let gone = tokio::time::timeout(CLOSE_BOUND, async {
        loop {
            if broker_calls.list_consumer_groups(&alice).await == none {
                return;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "the closed feed's groups are still listed after {CLOSE_BOUND:?}: {:?}",
        broker_calls.list_consumer_groups(&alice).await
    );
    drop(broker_calls);

    let broker = broker
        .stop_keeping_home()
        .await
        .restart_on_an_empty_home(&broker_topology)
        .await;
    let mut resumed = calls.resume_feed(&alice, &as_of, "5.1.2").await;
    assert_eq!(resumed.status(), StatusCode::OK);
    let resets = [
        resumed.next_feed_frame(RESET_BOUND).await,
        resumed.next_feed_frame(RESET_BOUND).await,
    ];
    let my_reports_first = [
        reset_frame("5.-.2", "my_reports"),
        reset_frame("5.-.-", "tenant_activity"),
    ];
    let tenant_activity_first = [
        reset_frame("5.1.-", "tenant_activity"),
        reset_frame("5.-.-", "my_reports"),
    ];
    assert!(
        resets == my_reports_first || resets == tenant_activity_first,
        "the resumed feed's resets: {resets:?}"
    );

    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_2, REPORT_2, ALICE)
            .await,
        stored()
    );
    assert_eq!(
        resumed.next_feed_frame(FRAME_BOUND).await,
        ready_frame("5.1.-", REPORT_2),
        "the resumed feed after the resets"
    );
    assert_eq!(
        resumed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "the resumed feed after r2"
    );

    let lines = api.output().redacted_lines();
    let mut refused = events(&lines, CURSOR_REFUSED);
    refused.sort_by_key(|fields| fields["consumer"].to_string());
    let refused_line = |consumer: &str| {
        json!({
            "message": CURSOR_REFUSED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "consumer": consumer,
            "partitions": "[5]",
        })
    };
    assert_eq!(
        refused,
        [refused_line("my_reports"), refused_line("tenant_activity")]
    );
    let seek_failed = json!({
        "message": SEEK_FAILED,
        "slot_idx": 0,
        "error": SEEK_REFUSED_ERROR,
    });
    assert_eq!(
        events(&lines, SEEK_FAILED),
        [seek_failed.clone(), seek_failed]
    );
    let refused_requests = events(&broker.output().redacted_lines(), CLIENT_PROBLEM);
    let refused_seek = |fields: &Value| {
        let instance = fields["instance"].as_str().unwrap_or_default();
        let subscription = instance
            .strip_prefix("/event-broker/v1/subscriptions/")
            .and_then(|rest| rest.strip_suffix(":seek"))
            .unwrap_or_default();
        assert!(Uuid::parse_str(subscription).is_ok(), "{fields}");
        json!({
            "message": CLIENT_PROBLEM,
            "status": 400,
            "problem_type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "instance": instance,
        })
    };
    let expected_requests: Vec<Value> = refused_requests.iter().map(refused_seek).collect();
    assert_eq!(
        (refused_requests.len(), refused_requests),
        (2, expected_requests),
        "the broker's refused requests"
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice's feed from her list's `as_of`, on a broker whose reports topic
/// keeps each event [`SHORT_RETENTION`], shows ready r1 (sequence 1), the
/// `id` `5.1.-`; she closes it, and its groups leave the broker. Ready r2
/// (2) is published while no feed is open, and the broker's sweep removes
/// both: partition 5 reads `hwm` 2 and `floor` 2 within [`SWEEP_BOUND`] of
/// r2's publish. Alice's feed opened again with `Last-Event-ID: 5.1.-` and
/// the same `since` asks the broker for partition 5 after sequence 1 for
/// `my_reports`, which it refuses: an `Exact` position is accepted only from
/// the floor to the head, and `1 < 2`, so r2, which the page never saw, is
/// gone. `tenant_activity` starts at the snapshot instant less 5 s, which
/// the broker always accepts, and no completion exists. The feed sends one
/// `cursor_reset` for `my_reports`, `5.-.-`. Ready r3, published after it,
/// is the next frame (`5.3.-`), then nothing within [`QUIET_BOUND`]. The api
/// logs the reset line and the refused SEEK once; the broker logs one
/// refused request, that SEEK.
///
/// With only r1 removed (`floor` 1) the same resume is accepted, since
/// position 1 lost nothing: so r2 is published with no feed open and
/// removed before the resume, an event the page never saw, which is what the
/// reset exists for. r1 and r3 are each published [`STREAM_OPEN_WAIT`] after
/// the 200 or the reset frame, once the streams are open, so each is read
/// within a broker round trip of its store, while the sweep removes it no
/// sooner than 1 s after; a run where the sweep removed r1 or r3 before the
/// stream read it fails that frame's wait, never passes on its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_below_the_retention_floor_resets_my_reports_then_delivers_the_next_report() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker = RunningBroker::start(&BrokerTopology {
        topic_retention: Some(SHORT_RETENTION),
        ..BrokerTopology::new(&binaries, &idp, &contract, &policy)
    })
    .await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);
    let broker_calls = BrokerCalls::new(&broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);
    tokio::time::sleep(STREAM_OPEN_WAIT).await;
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
            .await,
        stored()
    );
    assert_eq!(
        feed.next_feed_frame(FRAME_BOUND).await,
        ready_frame("5.1.-", REPORT_1)
    );
    drop(feed);

    let none = (
        StatusCode::OK,
        Some(json!({
            "items": [],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
        })),
    );
    let gone = tokio::time::timeout(CLOSE_BOUND, async {
        loop {
            if broker_calls.list_consumer_groups(&alice).await == none {
                return;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "the closed feed's groups are still listed after {CLOSE_BOUND:?}: {:?}",
        broker_calls.list_consumer_groups(&alice).await
    );
    drop(broker_calls);

    let published_at = tokio::time::Instant::now();
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_2, REPORT_2, ALICE)
            .await,
        stored()
    );
    let event_log = broker.event_log();
    let swept = vec![json!({ "hwm": 2, "floor": 2 })];
    // Every distinct read, in order, for the failure message.
    let mut seen: Vec<Vec<Value>> = Vec::new();
    let swept_in_time = tokio::time::timeout_at(published_at + SWEEP_BOUND, async {
        loop {
            let bounds = feed_partition_bounds(&event_log).await;
            if seen.last() != Some(&bounds) {
                seen.push(bounds.clone());
            }
            if bounds == swept {
                return;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    assert!(
        swept_in_time.is_ok(),
        "partition 5 not swept within {SWEEP_BOUND:?} of r2's publish; read: {seen:?}"
    );
    assert_eq!(seen.last(), Some(&swept));

    let mut resumed = calls.resume_feed(&alice, &as_of, "5.1.-").await;
    assert_eq!(resumed.status(), StatusCode::OK);
    assert_eq!(
        resumed.next_feed_frame_or_none(RESET_BOUND).await,
        Some(reset_frame("5.-.-", "my_reports")),
        "the resumed feed's first frame"
    );
    tokio::time::sleep(STREAM_OPEN_WAIT).await;
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_3, REPORT_3, ALICE)
            .await,
        stored()
    );
    assert_eq!(
        resumed.next_feed_frame(FRAME_BOUND).await,
        ready_frame("5.3.-", REPORT_3),
        "the resumed feed after the reset"
    );
    assert_eq!(
        resumed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "the resumed feed after r3"
    );

    let lines = api.output().redacted_lines();
    assert_eq!(
        events(&lines, CURSOR_REFUSED),
        [json!({
            "message": CURSOR_REFUSED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "consumer": "my_reports",
            "partitions": "[5]",
        })]
    );
    assert_eq!(
        events(&lines, SEEK_FAILED),
        [json!({
            "message": SEEK_FAILED,
            "slot_idx": 0,
            "error": SEEK_REFUSED_ERROR,
        })]
    );
    let refused_requests = events(&broker.output().redacted_lines(), CLIENT_PROBLEM);
    let refused_seek = |fields: &Value| {
        let instance = fields["instance"].as_str().unwrap_or_default();
        let subscription = instance
            .strip_prefix("/event-broker/v1/subscriptions/")
            .and_then(|rest| rest.strip_suffix(":seek"))
            .unwrap_or_default();
        assert!(Uuid::parse_str(subscription).is_ok(), "{fields}");
        json!({
            "message": CLIENT_PROBLEM,
            "status": 400,
            "problem_type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "instance": instance,
        })
    };
    let expected_requests: Vec<Value> = refused_requests.iter().map(refused_seek).collect();
    assert_eq!(
        (refused_requests.len(), refused_requests),
        (1, expected_requests),
        "the broker's refused requests"
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Worker-a publishes Alice's ready report (sequence 1), Bob's (2, tenant A)
/// and a completion (3) before any feed opens. Alice's feed from
/// `since=2000-01-01T00:00:00Z` shows her ready report and the completion,
/// in either order, then nothing within [`QUIET_BOUND`]: never Bob's ready
/// report, though the feed starts before every event of the broker.
#[tokio::test(flavor = "multi_thread")]
async fn a_since_far_in_the_past_replays_only_alices_own_ready_reports() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    assert_eq!(
        [
            calls
                .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
                .await,
            calls
                .publish_ready(&worker_a, BOBS_READY, BOBS_REPORT, BOB)
                .await,
            calls.publish_completed(&worker_a, COMPLETED_1).await,
        ],
        [stored(), stored(), stored()]
    );
    let mut feed = calls.open_feed(&alice, LONG_AGO).await;
    assert_eq!(feed.status(), StatusCode::OK);
    let replayed = [
        feed.next_feed_frame(FRAME_BOUND).await,
        feed.next_feed_frame(FRAME_BOUND).await,
    ];
    let ready_first = [
        ready_frame("5.1.-", REPORT_1),
        completed_frame("5.1.3", COMPLETED_1),
    ];
    let completed_first = [
        completed_frame("5.-.3", COMPLETED_1),
        ready_frame("5.1.3", REPORT_1),
    ];
    assert!(
        replayed == ready_first || replayed == completed_first,
        "Alice's feed from long ago: {replayed:?}"
    );
    assert_eq!(
        feed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "Alice's feed after her ready report and the completion"
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Worker-a publishes ready r1 and the broker answers once it is stored;
/// only then Alice reads her list, so its `as_of` (the api's clock) is after
/// r1's `sequence_time` (the broker's clock, on the same host). Her feed from
/// that `as_of` shows r1 (`5.1.-`), then nothing within [`QUIET_BOUND`]. A
/// feed starting at `as_of` itself would miss r1 on every run: the 5 s the
/// feed starts before `since` deliver it. This proves the margin is applied,
/// not the clock difference between hosts it is sized for.
#[tokio::test(flavor = "multi_thread")]
async fn a_ready_stored_less_than_five_seconds_before_the_snapshot_still_arrives() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
            .await,
        stored()
    );
    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feed = calls.open_feed(&alice, &as_of).await;
    assert_eq!(feed.status(), StatusCode::OK);
    assert_eq!(
        feed.next_feed_frame(FRAME_BOUND).await,
        ready_frame("5.1.-", REPORT_1)
    );
    assert_eq!(
        feed.next_feed_frame_or_none(QUIET_BOUND).await,
        None,
        "the feed after r1"
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// The api ends each feed [`SHORT_LIFETIME`] after it opened. Alice reads
/// her list; worker-a then publishes ready r1 (sequence 1), before the feed
/// opens, so the lifetime never races the publish (the feed starts 5 s
/// before `since`). Her feed delivers r1 (`5.1.-`) and ends with no error
/// and no further frame, no sooner than the lifetime after the request and
/// within [`LIFETIME_END_BOUND`] of its head; both groups leave the broker
/// and the api logs the lifetime line once. Worker-a publishes ready r2
/// (sequence 2) after the end. Alice reads a new list and opens her feed
/// again with `Last-Event-ID: 5.1.-` and its `as_of`: it delivers exactly
/// r2 (`5.2.-`), never r1 again, and ends at its own lifetime.
///
/// r2 is stored before the second open, so that feed's `my_reports`
/// consumer, starting after sequence 1, delivers it as soon as its stream
/// opens, about 0.3 s after the head (see [`OPEN_SETTLE`]), well inside its
/// 2 s; r1 reaches the first feed the same way.
#[tokio::test(flavor = "multi_thread")]
async fn a_feed_ends_at_its_lifetime_and_resumes_from_its_cursor() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let mut short_lived = database.changes();
    short_lived
        .env
        .push((LIFETIME_VARIABLE, SHORT_LIFETIME_SECS.to_owned()));
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let mut api = Service::start_with(&topology, Role::Api, &short_lived).await;
    let broker_calls = BrokerCalls::new(&broker);
    let lifetime_line = json!({
        "message": LIFETIME_END,
        "tenant": TENANT_A,
        "owner": ALICE,
        "lifetime_secs": 2,
    });

    let calls = FeedCalls::new(&api, &broker);
    let as_of = as_of_of_empty(&calls.list(&alice).await);
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_1, REPORT_1, ALICE)
            .await,
        stored()
    );
    let (first, ended_after) = calls.read_feed_to_end(&alice, &as_of, &[]).await;
    assert_eq!(
        first,
        EndedFeed {
            status: StatusCode::OK,
            frames: vec![ready_frame("5.1.-", REPORT_1)],
            end: Ok(()),
            rest: String::new(),
        }
    );
    assert!(ended_after >= SHORT_LIFETIME, "{ended_after:?}");

    let none = (
        StatusCode::OK,
        Some(json!({
            "items": [],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
        })),
    );
    let gone = tokio::time::timeout(CLOSE_BOUND, async {
        loop {
            let listed = broker_calls.list_consumer_groups(&alice).await;
            if listed == none {
                return listed;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    let Ok(listed) = gone else {
        panic!(
            "the feed's groups are still listed after {CLOSE_BOUND:?}: {:?}",
            broker_calls.list_consumer_groups(&alice).await
        );
    };
    assert_eq!(listed, none, "Alice's groups after the feed ended");
    drop(calls);
    // The api logs the line before the body ends; its console writer runs on
    // a thread of its own, so the line is waited for.
    assert_eq!(
        api.wait_for_events_by(LIFETIME_END, 1, tokio::time::Instant::now() + REQUEST_BOUND)
            .await,
        vec![lifetime_line.clone()]
    );

    let calls = FeedCalls::new(&api, &broker);
    assert_eq!(
        calls
            .publish_ready(&worker_a, READY_2, REPORT_2, ALICE)
            .await,
        stored()
    );
    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let (resumed, ended_after) = calls
        .read_feed_to_end(&alice, &as_of, &[("Last-Event-ID", "5.1.-")])
        .await;
    assert_eq!(
        resumed,
        EndedFeed {
            status: StatusCode::OK,
            frames: vec![ready_frame("5.2.-", REPORT_2)],
            end: Ok(()),
            rest: String::new(),
        }
    );
    assert!(ended_after >= SHORT_LIFETIME, "{ended_after:?}");
    drop(calls);
    assert_eq!(
        api.wait_for_events_by(LIFETIME_END, 2, tokio::time::Instant::now() + REQUEST_BOUND)
            .await,
        [lifetime_line.clone(), lifetime_line]
    );

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// A lifetime of 0 would end every feed as it opens. An api started with
/// `feed_max_lifetime_secs` 0 stops in the reports gear's `init`, after the
/// out-of-process bootstrap started and before any registration in the
/// Directory, and `main`'s error names the key and its bound. No broker
/// runs: the api role's `init` makes no broker call.
#[tokio::test(flavor = "multi_thread")]
async fn a_feed_lifetime_of_zero_fails_start_up_naming_the_key() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy);

    let finished = Service::run_to_exit(
        &topology,
        Role::Api,
        &Changes {
            env: vec![(LIFETIME_VARIABLE, "0".to_owned())],
            unset: Vec::new(),
            line_edits: Vec::new(),
        },
    )
    .await;

    let text = finished.output.text();
    assert_eq!(finished.status.code(), Some(1), "{text}");
    // The error `main` returns, as one block of lines found by its first
    // line. The console log writer runs on its own thread, so a log line may
    // land before or after it.
    let lines = finished.output.redacted_lines();
    let error = "Error: initialization failed for gear 'reports'";
    let Some(start) = lines.iter().position(|line| line == error) else {
        panic!("no line {error:?}: {text}");
    };
    assert_eq!(
        error_block(&lines[start..]),
        [
            error,
            "",
            "Caused by:",
            "    feed_max_lifetime_secs must be at least 1"
        ],
        "{text}"
    );
    let started_at = position(&lines, OUT_OF_PROCESS_START);
    assert!(
        started_at.is_some_and(|started_at| started_at < start),
        "out-of-process start at {started_at:?}, refusal at {start}"
    );
    assert_eq!(position(&lines, "registered with DirectoryService"), None);
    assert_never_logged(PLATFORM_SECRET, &finished.output.lines_for_leak_check());
}

/// What a feed refused past [`FEED_CAPACITY`] gets: 429, no `Retry-After`
/// header, and a body naming the cap, with no hint of when a feed closes.
fn at_capacity() -> (StatusCode, Option<HeaderValue>, Option<Value>) {
    (
        StatusCode::TOO_MANY_REQUESTS,
        None,
        Some(json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.resource_exhausted.v1~",
            "title": "Resource Exhausted",
            "status": 429,
            "detail": "the api serves at most 32 browser feeds at once; try again later",
            "instance": FEED_ROUTE,
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": REPORT_RESOURCE,
                "violations": [{
                    "subject": "browser_feeds",
                    "description": "at most 32 open browser feeds per api process",
                }],
            },
        })),
    )
}

/// Alice reads her list and opens [`FEED_CAPACITY`] feeds from its `as_of`,
/// each answered 200. Her next open gets 429 naming the cap, with no
/// `Retry-After` header; the api logs the refusal once, at warn, with her
/// tenant and her; she holds exactly the 64 groups of her open feeds, none
/// for the refused one. She closes one feed: within [`CLOSE_BOUND`] an open
/// gets 200 again, every attempt before it the same 429, and the open after
/// it gets the 429 again. She closes every feed; within [`ALL_CLOSED_BOUND`]
/// she holds no group.
#[tokio::test(flavor = "multi_thread")]
async fn the_thirty_third_feed_gets_429_until_one_closes() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let shared = database.changes();
    let alice = idp.token(TestClaims::of(Persona::Alice));

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = FeedCalls::new(&api, &broker);

    let as_of = as_of_of_empty(&calls.list(&alice).await);
    let mut feeds = Vec::with_capacity(FEED_CAPACITY);
    for n in 1..=FEED_CAPACITY {
        match calls.try_open_feed(&alice, &as_of).await {
            Ok(feed) => feeds.push(feed),
            Err(refusal) => panic!("feed {n} of {FEED_CAPACITY} refused: {refusal:?}"),
        }
    }

    let past_the_cap = match calls.try_open_feed(&alice, &as_of).await {
        Ok(feed) => panic!("the feed past the cap opened: {}", feed.status()),
        Err(refusal) => refusal.into_stated(),
    };
    assert_eq!(past_the_cap, at_capacity(), "the feed past the cap");
    let refusals_logged = tokio::time::timeout(REQUEST_BOUND, async {
        loop {
            let logged = events(&api.output().redacted_lines(), AT_CAPACITY);
            if !logged.is_empty() {
                return logged;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    assert_eq!(
        refusals_logged.ok(),
        Some(vec![json!({
            "message": AT_CAPACITY,
            "tenant": TENANT_A,
            "owner": ALICE,
            "error": "the api already serves its most browser feeds",
        })]),
        "the api's log of the refusal"
    );
    let listed = by_description(calls.list_all_groups(&alice).await);
    let read_back = |n: usize, member: &str| {
        listed
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["items"][n][member].clone())
    };
    let groups: Vec<Value> = (0..2 * FEED_CAPACITY)
        .map(|n| {
            json!({
                "id": read_back(n, "id"),
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": ALICE,
                "description": if n < FEED_CAPACITY {
                    MY_REPORTS_GROUP
                } else {
                    TENANT_ACTIVITY_GROUP
                },
                "created_at": read_back(n, "created_at"),
            })
        })
        .collect();
    assert_eq!(
        listed,
        (
            StatusCode::OK,
            Some(json!({
                "items": groups,
                "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 200 },
            })),
        ),
        "Alice's groups with every feed open and one refused"
    );

    drop(feeds.pop());
    let reopened = tokio::time::timeout(CLOSE_BOUND, async {
        let mut refused = Vec::new();
        loop {
            match calls.try_open_feed(&alice, &as_of).await {
                Ok(feed) => return (feed, refused),
                Err(refusal) => refused.push(refusal.into_stated()),
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    let Ok((feed, refused)) = reopened else {
        panic!("no feed opened within {CLOSE_BOUND:?} of one closing");
    };
    assert_eq!(
        refused,
        vec![at_capacity(); refused.len()],
        "the opens before a feed closed"
    );
    feeds.push(feed);
    let again = match calls.try_open_feed(&alice, &as_of).await {
        Ok(feed) => panic!("the feed past the cap opened again: {}", feed.status()),
        Err(refusal) => refusal.into_stated(),
    };
    assert_eq!(again, at_capacity(), "the feed past the cap, once more");

    drop(feeds);
    let none = (
        StatusCode::OK,
        Some(json!({
            "items": [],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 200 },
        })),
    );
    let gone = tokio::time::timeout(ALL_CLOSED_BOUND, async {
        loop {
            let listed = calls.list_all_groups(&alice).await;
            if listed == none {
                return listed;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    })
    .await;
    let Ok(listed) = gone else {
        panic!(
            "the feeds' groups are still listed after {ALL_CLOSED_BOUND:?}: {:?}",
            calls.list_all_groups(&alice).await
        );
    };
    assert_eq!(listed, none, "Alice's groups after every feed closed");

    for output in [
        api.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}
