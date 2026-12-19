//! The reports service's api role answers `GET /reports/v1/reports/{report_id}`
//! from the database the worker writes: a user reads her own report as the
//! worker stored it; another user's report, in her tenant or another, gets
//! the answer a missing report gets; a worker bearer gets 403 and a caller
//! whose tenant is the nil UUID 401; a segment that is not a UUID gets 400 naming the
//! field, never its value.
//!
//! It answers `GET /reports/v1/reports` from the same database: a user lists
//! only her own reports, newest first, a page at a time; a worker bearer gets
//! 403 and a caller whose tenant is the nil UUID 401; a `limit` or `before` it cannot
//! take gets 400 naming the parameter, never its value.
//!
//! It answers `GET /reports/v1/tenant-activity` from the same database: a
//! user reads how many reports her tenant completed, every user's counted and
//! no other tenant's; a worker bearer gets 403 and a caller whose tenant is
//! the nil UUID 401.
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

use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use sea_orm::prelude::{ChronoUtc, Uuid};
use sea_orm::sea_query::prelude::chrono::{DateTime, SecondsFormat};
use serde_json::{Value, json};
use toolkit_gts::gts_id;

use common::{
    Binaries, BrokerCalls, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET,
    Policy, ReportsDatabase, Role, RunningBroker, Service, Topology, assert_never_logged, events,
    json_body,
};

/// The bound on each request with its body, and on each SSE frame.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const ROUTE: &str = "/reports/v1/reports";

const ACTIVITY_ROUTE: &str = "/reports/v1/tenant-activity";

const READY: &str = gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");
const REPORT_RESOURCE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");

/// Sent on every request, so the `trace_id` of an error body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const TENANT_B: &str = "b0000000-0000-4000-8000-000000000002";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const BOB: &str = "11000000-0000-4000-8000-000000000002";
const CARA: &str = "11000000-0000-4000-8000-000000000003";

/// The nil UUID: a tenant that names no one.
const NIL: &str = "00000000-0000-0000-0000-000000000000";

/// A report id no report has.
const MISSING_REPORT: &str = "c0ffee00-0000-4000-8000-000000000001";

/// What the api logs for each report it answers to its owner.
const REPORT_READ: &str = "report read";

/// What the api logs for each report read answered 404.
const REPORT_NOT_FOUND: &str = "report not found for the caller";

/// What the api logs for each page of a list it answers.
const REPORTS_LISTED: &str = "reports listed for the page";

/// What the api logs for each count of a tenant's completed reports it
/// answers.
const ACTIVITY_READ: &str = "tenant activity read";

/// A digit run that appears nowhere else, planted in a segment that is not a
/// UUID, so a body that quoted the segment would show it.
const PLANTED: &str = "7314159";

/// The replica id the harness gives every worker of these tests.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// The `reports` table, whole.
const REPORTS: &str = "SELECT report_id, tenant_id, owner_id, travel_cents, meals_cents, \
                       total_cents, handled_by, completed_at FROM reports";

/// One answer of the api: its status and its JSON body.
type Answer = (StatusCode, Option<Value>);

/// The calls a test makes to the api role, each request with its body within
/// [`REQUEST_BOUND`] and with [`TRACE_PARENT`].
struct ApiCalls<'a> {
    api: &'a Service,
    client: reqwest::Client,
}

impl<'a> ApiCalls<'a> {
    fn new(api: &'a Service) -> Self {
        Self {
            api,
            client: reqwest::Client::builder()
                .timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the HTTP client: {error}")),
        }
    }

    /// `POST /reports/v1/reports` with the JSON `body` as `token`.
    async fn submit(&self, token: &str, body: &Value) -> Answer {
        self.send(
            self.client
                .post(self.api.url(ROUTE))
                .bearer_auth(token)
                .json(body),
        )
        .await
    }

    /// `GET /reports/v1/reports/<segment>` as `token`.
    async fn read(&self, token: &str, segment: &str) -> Answer {
        self.send(
            self.client
                .get(self.api.url(&Self::path(segment)))
                .bearer_auth(token),
        )
        .await
    }

    /// `GET /reports/v1/reports<query>` as `token`; `query` is empty or starts
    /// with `?`.
    async fn list(&self, token: &str, query: &str) -> Answer {
        self.send(
            self.client
                .get(self.api.url(&format!("{ROUTE}{query}")))
                .bearer_auth(token),
        )
        .await
    }

    /// `GET /reports/v1/tenant-activity` as `token`.
    async fn tenant_activity(&self, token: &str) -> Answer {
        self.send(
            self.client
                .get(self.api.url(ACTIVITY_ROUTE))
                .bearer_auth(token),
        )
        .await
    }

    /// The path of the report `segment` names.
    fn path(segment: &str) -> String {
        format!("{ROUTE}/{segment}")
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Answer {
        let response = request
            .header("traceparent", TRACE_PARENT)
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the api: {error}"));
        (response.status(), json_body(response).await)
    }
}

/// The 404 every report the caller cannot read gets at `path`: the report
/// resource, no id.
fn not_found(path: &str) -> Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
        "title": "Not Found",
        "status": 404,
        "detail": "report not found",
        "instance": path,
        "trace_id": TRACE_ID,
        "context": {
            "resource_type": REPORT_RESOURCE,
            "resource_name": "report",
        },
    })
}

/// The 401 a token authentication refuses gets at `path`: the OIDC plugin does not
/// accept a token naming no caller (a nil subject or tenant).
fn unauthenticated(path: &str) -> Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
        "title": "Unauthenticated",
        "status": 401,
        "detail": "Authentication required",
        "instance": path,
        "trace_id": TRACE_ID,
        "context": { "reason": "AUTHN_FAILED" },
    })
}

/// The 403 a read refused for `reason` gets at `path`.
fn denied(path: &str, reason: &str) -> Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
        "title": "Permission Denied",
        "status": 403,
        "detail": "You do not have permission to perform this operation",
        "instance": path,
        "trace_id": TRACE_ID,
        "context": {
            "reason": reason,
            "resource_type": REPORT_RESOURCE,
        },
    })
}

/// The 400 a segment that is not a UUID gets at `path`: the field and its
/// rule, never the segment.
fn invalid_report_id(path: &str) -> Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": "Request validation failed",
        "instance": path,
        "trace_id": TRACE_ID,
        "context": {
            "resource_type": REPORT_RESOURCE,
            "field_violations": [{
                "field": "report_id",
                "description": "report_id must be a UUID",
                "reason": "INVALID_FORMAT",
            }],
        },
    })
}

/// The 400 a list query gets at the list route for the parameter `field`:
/// the parameter and the rule it breaks, never its value.
fn invalid_query(field: &str, description: &str, reason: &str) -> Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": "Request validation failed",
        "instance": ROUTE,
        "trace_id": TRACE_ID,
        "context": {
            "resource_type": REPORT_RESOURCE,
            "field_violations": [{
                "field": field,
                "description": description,
                "reason": reason,
            }],
        },
    })
}

/// The stored row of `report` among `rows`, as a list item: the read route's
/// body, `completed_at` written in UTC as `Z`.
fn item_of(rows: &[Value], report: &str) -> Value {
    let Some(row) = rows.iter().find(|row| row["report_id"] == report) else {
        panic!("a row of {report}: {rows:?}");
    };
    json!({
        "report_id": row["report_id"],
        "travel_cents": row["travel_cents"],
        "meals_cents": row["meals_cents"],
        "total_cents": row["total_cents"],
        "completed_at": Value::String(completed_at_z(row)),
    })
}

/// The cursor the api writes for `report` among `rows`:
/// `<completed_at>_<report_id>`.
fn cursor_of(rows: &[Value], report: &str) -> String {
    let Some(row) = rows.iter().find(|row| row["report_id"] == report) else {
        panic!("a row of {report}: {rows:?}");
    };
    format!("{}_{report}", completed_at_z(row))
}

/// A row's `completed_at`, stored as RFC 3339 with a `+00:00` offset, with
/// the offset written as `Z`.
fn completed_at_z(row: &Value) -> String {
    let Some(completed_at) = row["completed_at"]
        .as_str()
        .and_then(|stored| stored.strip_suffix("+00:00"))
    else {
        panic!("a UTC completion time: {row}");
    };
    format!("{completed_at}Z")
}

/// Alice submits through the api; once her ready event arrives on her own
/// stream, the worker's row is committed. She reads her report: 200 with the
/// row's values. Bob, in her tenant, and Cara, in tenant B, read it: 404, the
/// body of an id no report has. Worker-a reads it: 403. Alice with a nil
/// tenant: 401, refused at authentication. A segment that is not a
/// UUID: 400 naming `report_id`, and nothing of the body but its `instance`
/// (the request's own path) holds the segment. The api logs `report read`
/// once, for Alice's 200, and `report not found for the caller` once per
/// 404, with the caller and the `report_id` asked; the 403s and the 400 log
/// neither.
#[expect(
    clippy::too_many_lines,
    reason = "one scenario read top to bottom; its expected bodies stay inline"
)]
#[tokio::test(flavor = "multi_thread")]
async fn another_users_report_is_answered_like_a_missing_one() {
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
    let cara = idp.token(TestClaims::of(Persona::Cara));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));
    let nil_tenant: Uuid = NIL
        .parse()
        .unwrap_or_else(|error| panic!("parse the nil UUID: {error}"));
    let alice_without_tenant = idp.token(TestClaims::of(Persona::Alice).tenant(nil_tenant));
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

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
    let calls = ApiCalls::new(&api);

    let submitted = calls
        .submit(
            &alice,
            &json!({ "travel_cents": 12000, "meals_cents": 3500 }),
        )
        .await;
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
    let Some(report) = report_id.as_str() else {
        panic!("a report id: {report_id}");
    };

    let broker_calls = BrokerCalls::new(&broker);
    let mut readies = broker_calls
        .read_from_earliest(&alice, READY, "only_mine")
        .await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "data": { "report_id": report },
                    "partition": read_back(&ready, "partition"),
                    "sequence": read_back(&ready, "sequence"),
                    "sequence_time": read_back(&ready, "sequence_time"),
                },
            })
        )
    );

    let rows = database.read_rows_while_used(REPORTS, Vec::new()).await;
    let [row] = rows.as_slice() else {
        panic!("one report row: {rows:?}");
    };
    // The worker stamps `completed_at` with its clock: read back.
    assert_eq!(
        row,
        &json!({
            "report_id": report,
            "tenant_id": TENANT_A,
            "owner_id": ALICE,
            "travel_cents": 12000,
            "meals_cents": 3500,
            "total_cents": 15500,
            "handled_by": HARNESS_REPLICA_ID,
            "completed_at": row["completed_at"],
        })
    );
    // Stored as RFC 3339 with a `+00:00` offset; the api writes UTC as `Z`.
    let Some(completed_at) = row["completed_at"]
        .as_str()
        .and_then(|stored| stored.strip_suffix("+00:00"))
    else {
        panic!("a UTC completion time: {row}");
    };

    let path = ApiCalls::path(report);
    assert_eq!(
        calls.read(&alice, report).await,
        (
            StatusCode::OK,
            Some(json!({
                "report_id": row["report_id"],
                "travel_cents": row["travel_cents"],
                "meals_cents": row["meals_cents"],
                "total_cents": row["total_cents"],
                "completed_at": format!("{completed_at}Z"),
            }))
        ),
        "Alice reads her report"
    );

    let bobs = calls.read(&bob, report).await;
    assert_eq!(
        bobs,
        (StatusCode::NOT_FOUND, Some(not_found(&path))),
        "Bob reads Alice's report"
    );
    assert_eq!(
        calls.read(&cara, report).await,
        (StatusCode::NOT_FOUND, Some(not_found(&path))),
        "Cara reads Alice's report"
    );
    // Bob's answer for Alice's report, but for the path it names.
    let mut missing = bobs.1.clone();
    if let Some(body) = missing.as_mut() {
        body["instance"] = json!(ApiCalls::path(MISSING_REPORT));
    }
    assert_eq!(
        calls.read(&alice, MISSING_REPORT).await,
        (StatusCode::NOT_FOUND, missing),
        "Alice reads an id no report has"
    );

    assert_eq!(
        calls.read(&worker_a, report).await,
        (
            StatusCode::FORBIDDEN,
            Some(denied(
                &path,
                "the policy does not let the caller read this report"
            ))
        ),
        "worker-a reads Alice's report"
    );
    assert_eq!(
        calls.read(&alice_without_tenant, report).await,
        (StatusCode::UNAUTHORIZED, Some(unauthenticated(&path))),
        "Alice with a nil tenant"
    );

    let segment = format!("x{PLANTED}");
    let (status, body) = calls.read(&alice, &segment).await;
    let mut without_instance = body.clone();
    if let Some(Value::Object(members)) = without_instance.as_mut() {
        members.remove("instance");
    }
    assert!(
        !format!("{without_instance:?}").contains(PLANTED),
        "{body:?}"
    );
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            Some(invalid_report_id(&ApiCalls::path(&segment)))
        ),
        "a segment that is not a UUID"
    );
    drop(calls);
    // Each line is logged before its answer is sent; the console writer
    // runs on a thread of its own, so the lines are waited for.
    api.wait_for_events_by(
        REPORT_NOT_FOUND,
        3,
        tokio::time::Instant::now() + REQUEST_BOUND,
    )
    .await;
    let lines = api.output().redacted_lines();
    assert_eq!(
        events(&lines, REPORT_READ),
        [json!({
            "message": REPORT_READ,
            "tenant": TENANT_A,
            "owner": ALICE,
            "report_id": report,
        })]
    );
    let not_found_line = |tenant: &str, owner: &str, report_id: &str| {
        json!({
            "message": REPORT_NOT_FOUND,
            "tenant": tenant,
            "owner": owner,
            "report_id": report_id,
        })
    };
    assert_eq!(
        events(&lines, REPORT_NOT_FOUND),
        [
            not_found_line(TENANT_A, BOB, report),
            not_found_line(TENANT_B, CARA, report),
            not_found_line(TENANT_A, ALICE, MISSING_REPORT),
        ]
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

/// Bob submits one report, then Cara one in tenant B, then Alice three, each
/// waited to its ready event on the submitter's own stream before the next,
/// so the rows' `completed_at` follow the submissions. Alice lists two at a
/// time: her two newest, newest first, with a cursor to the next page and an
/// `as_of` read during the request; that cursor gives her oldest and no
/// further cursor. Without `limit` she gets all three; with `limit=3`, a page
/// exactly full, all three and no cursor. Bob and Cara each list their one.
/// No page holds another user's report. The api logs `reports listed for the
/// page` once per page it answers, in order, with the page's item count.
#[expect(
    clippy::too_many_lines,
    reason = "one scenario read top to bottom; its expected bodies stay inline"
)]
#[tokio::test(flavor = "multi_thread")]
async fn the_list_holds_only_the_callers_reports_newest_first_a_page_at_a_time() {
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
    let cara = idp.token(TestClaims::of(Persona::Cara));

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
    let calls = ApiCalls::new(&api);
    let broker_calls = BrokerCalls::new(&broker);

    // Each submitter's own ready stream, opened before any submission.
    let mut streams = [
        (
            &bob,
            BOB,
            broker_calls
                .read_tenant_from_earliest(&bob, TENANT_A, READY, "only_mine")
                .await,
        ),
        (
            &cara,
            CARA,
            broker_calls
                .read_tenant_from_earliest(&cara, TENANT_B, READY, "only_mine")
                .await,
        ),
        (
            &alice,
            ALICE,
            broker_calls
                .read_tenant_from_earliest(&alice, TENANT_A, READY, "only_mine")
                .await,
        ),
    ];
    let mut submitted = Vec::new();
    for (index, travel_cents) in [(0, 1100), (1, 1200), (2, 1300), (2, 1400), (2, 1500)] {
        let (token, owner, stream) = &mut streams[index];
        let answer = calls
            .submit(
                token,
                &json!({ "travel_cents": travel_cents, "meals_cents": 500 }),
            )
            .await;
        let report_id = answer
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["report_id"].clone());
        assert_eq!(
            answer,
            (
                StatusCode::ACCEPTED,
                Some(json!({ "report_id": report_id }))
            )
        );
        let (kind, ready) = stream.next_after_heartbeats(REQUEST_BOUND).await;
        assert_eq!(
            (
                kind.as_str(),
                &ready["payload"]["subject"],
                &ready["payload"]["subject_owner"]
            ),
            ("event", &report_id, &json!(owner)),
            "{ready}"
        );
        submitted.push(report_id.as_str().unwrap_or_default().to_owned());
    }
    let [bobs, caras, a1, a2, a3] = submitted.as_slice() else {
        panic!("five reports: {submitted:?}");
    };
    let rows = database.read_rows_while_used(REPORTS, Vec::new()).await;
    assert_eq!(rows.len(), 5, "{rows:?}");

    let start = ChronoUtc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let first = calls.list(&alice, "?limit=2").await;
    let end = ChronoUtc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let as_of = first
        .1
        .as_ref()
        .map_or(Value::Null, |body| body["as_of"].clone());
    let Some(as_of_text) = as_of.as_str() else {
        panic!("an as_of: {first:?}");
    };
    let canonical = DateTime::parse_from_rfc3339(as_of_text)
        .map(|at| at.to_utc().to_rfc3339_opts(SecondsFormat::Millis, true));
    assert_eq!(
        (
            canonical.as_deref(),
            start.as_str() <= as_of_text,
            as_of_text <= end.as_str()
        ),
        (Ok(as_of_text), true, true),
        "as_of {as_of_text} in milliseconds, from {start} to {end}"
    );
    let next = cursor_of(&rows, a2);
    assert_eq!(
        first,
        (
            StatusCode::OK,
            Some(json!({
                "as_of": as_of,
                "items": [item_of(&rows, a3), item_of(&rows, a2)],
                "next_before": next,
            }))
        ),
        "Alice's first page"
    );

    // The cursor is opaque to a client, which sends it back as it got it.
    let query = format!("?limit=2&before={next}");
    let second = calls.list(&alice, &query).await;
    let as_of = second
        .1
        .as_ref()
        .map_or(Value::Null, |body| body["as_of"].clone());
    assert_eq!(
        second,
        (
            StatusCode::OK,
            Some(json!({
                "as_of": as_of,
                "items": [item_of(&rows, a1)],
                "next_before": null,
            }))
        ),
        "Alice's second page"
    );

    for query in ["", "?limit=3"] {
        let whole = calls.list(&alice, query).await;
        let as_of = whole
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["as_of"].clone());
        assert_eq!(
            whole,
            (
                StatusCode::OK,
                Some(json!({
                    "as_of": as_of,
                    "items": [item_of(&rows, a3), item_of(&rows, a2), item_of(&rows, a1)],
                    "next_before": null,
                }))
            ),
            "Alice lists with {query:?}"
        );
    }

    for (token, report, who) in [(&bob, bobs, "Bob"), (&cara, caras, "Cara")] {
        let own = calls.list(token, "").await;
        let as_of = own
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["as_of"].clone());
        assert_eq!(
            own,
            (
                StatusCode::OK,
                Some(json!({
                    "as_of": as_of,
                    "items": [item_of(&rows, report)],
                    "next_before": null,
                }))
            ),
            "{who} lists"
        );
    }
    drop(calls);
    // Each line is logged before its page is answered; the console writer
    // runs on a thread of its own, so the lines are waited for.
    api.wait_for_events_by(
        REPORTS_LISTED,
        6,
        tokio::time::Instant::now() + REQUEST_BOUND,
    )
    .await;
    let listed = |tenant: &str, owner: &str, count: usize| {
        json!({
            "message": REPORTS_LISTED,
            "tenant": tenant,
            "owner": owner,
            "count": count,
        })
    };
    assert_eq!(
        events(&api.output().redacted_lines(), REPORTS_LISTED),
        [
            listed(TENANT_A, ALICE, 2),
            listed(TENANT_A, ALICE, 1),
            listed(TENANT_A, ALICE, 3),
            listed(TENANT_A, ALICE, 3),
            listed(TENANT_A, BOB, 1),
            listed(TENANT_B, CARA, 1),
        ]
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

/// A worker bearer gets 403 from the policy; Alice with a nil tenant gets 401,
/// refused at authentication. A `limit` of 0 or 21, a `limit` that is not a
/// whole number and a `before` the api never issued each get 400 naming the
/// parameter and its rule; no body holds the value sent, `instance` included
/// (it is the path, without the query).
#[tokio::test(flavor = "multi_thread")]
async fn a_list_by_a_worker_a_nil_caller_or_with_a_bad_query_is_refused() {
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
    let calls = ApiCalls::new(&api);

    assert_eq!(
        calls.list(&worker_a, "").await,
        (
            StatusCode::FORBIDDEN,
            Some(denied(
                ROUTE,
                "the policy does not let the caller list her reports"
            ))
        ),
        "worker-a lists"
    );
    assert_eq!(
        calls.list(&alice_without_tenant, "").await,
        (StatusCode::UNAUTHORIZED, Some(unauthenticated(ROUTE))),
        "Alice with a nil tenant"
    );

    let out_of_range = invalid_query("limit", "limit must be from 1 to 20", "OUT_OF_RANGE");
    let cases = [
        ("?limit=0".to_owned(), out_of_range.clone()),
        ("?limit=21".to_owned(), out_of_range),
        (
            format!("?limit=x{PLANTED}"),
            invalid_query("limit", "limit must be a whole number", "INVALID_FORMAT"),
        ),
        (
            format!("?before=X{PLANTED}9"),
            invalid_query(
                "before",
                "before is not a cursor this service issued",
                "INVALID_FORMAT",
            ),
        ),
    ];
    for (query, expected) in cases {
        let (status, body) = calls.list(&alice, &query).await;
        assert!(!format!("{body:?}").contains(PLANTED), "{query}: {body:?}");
        assert_eq!(
            (status, body),
            (StatusCode::BAD_REQUEST, Some(expected)),
            "{query}"
        );
    }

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

/// Alice submits two reports, then Cara one in tenant B, each waited to its
/// ready event on the submitter's own stream, so every row is committed
/// before the counts are read. Bob, who submitted none, reads tenant A's
/// count: Alice's two. Cara reads tenant B's: her one, none of A's. Worker-a
/// gets 403 from the policy; Alice with a nil tenant gets 401, refused at
/// authentication. The api logs `tenant activity read` once per 200 count,
/// with the count; the refusals log none.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_is_the_tenants_and_is_refused_to_a_worker_or_a_nil_caller() {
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
    let cara = idp.token(TestClaims::of(Persona::Cara));
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));
    let nil_tenant: Uuid = NIL
        .parse()
        .unwrap_or_else(|error| panic!("parse the nil UUID: {error}"));
    let alice_without_tenant = idp.token(TestClaims::of(Persona::Alice).tenant(nil_tenant));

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
    let calls = ApiCalls::new(&api);
    let broker_calls = BrokerCalls::new(&broker);

    // Each submitter's own ready stream, opened before any submission.
    let mut streams = [
        (
            &alice,
            ALICE,
            broker_calls
                .read_tenant_from_earliest(&alice, TENANT_A, READY, "only_mine")
                .await,
        ),
        (
            &cara,
            CARA,
            broker_calls
                .read_tenant_from_earliest(&cara, TENANT_B, READY, "only_mine")
                .await,
        ),
    ];
    for (index, travel_cents) in [(0, 1100), (0, 1200), (1, 1300)] {
        let (token, owner, stream) = &mut streams[index];
        let answer = calls
            .submit(
                token,
                &json!({ "travel_cents": travel_cents, "meals_cents": 500 }),
            )
            .await;
        let report_id = answer
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["report_id"].clone());
        assert_eq!(
            answer,
            (
                StatusCode::ACCEPTED,
                Some(json!({ "report_id": report_id }))
            )
        );
        let (kind, ready) = stream.next_after_heartbeats(REQUEST_BOUND).await;
        assert_eq!(
            (
                kind.as_str(),
                &ready["payload"]["subject"],
                &ready["payload"]["subject_owner"]
            ),
            ("event", &report_id, &json!(owner)),
            "{ready}"
        );
    }

    assert_eq!(
        calls.tenant_activity(&bob).await,
        (StatusCode::OK, Some(json!({ "completed_reports": 2 }))),
        "Bob counts tenant A"
    );
    assert_eq!(
        calls.tenant_activity(&cara).await,
        (StatusCode::OK, Some(json!({ "completed_reports": 1 }))),
        "Cara counts tenant B"
    );
    assert_eq!(
        calls.tenant_activity(&worker_a).await,
        (
            StatusCode::FORBIDDEN,
            Some(denied(
                ACTIVITY_ROUTE,
                "the policy does not let the caller count her tenant's completed reports"
            ))
        ),
        "worker-a counts"
    );
    assert_eq!(
        calls.tenant_activity(&alice_without_tenant).await,
        (
            StatusCode::UNAUTHORIZED,
            Some(unauthenticated(ACTIVITY_ROUTE))
        ),
        "Alice with a nil tenant"
    );
    drop(calls);
    // Each line is logged before its count is answered; the console writer
    // runs on a thread of its own, so the lines are waited for. The two
    // refused calls log no line of their own (the service's error mapping
    // answers both 403s without logging one), so nothing here waits a
    // wrongly logged refusal line out of the writer's pipe before the lines
    // are read: a known limit of the absence half.
    api.wait_for_events_by(
        ACTIVITY_READ,
        2,
        tokio::time::Instant::now() + REQUEST_BOUND,
    )
    .await;
    assert_eq!(
        events(&api.output().redacted_lines(), ACTIVITY_READ),
        [
            json!({ "message": ACTIVITY_READ, "tenant": TENANT_A, "owner": BOB, "count": 2 }),
            json!({ "message": ACTIVITY_READ, "tenant": TENANT_B, "owner": CARA, "count": 1 }),
        ]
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
