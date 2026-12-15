//! What the reports service's api role costs a page, measured on loopback:
//! the tenant's count over 10,000 completed reports, the first page of a
//! user with 10,000 reports, and a submission, its token validated at the
//! api and again at the broker. Each test asserts every answer; none fails
//! on time.
//!
//! Each test times requests on its own monotonic clock around each request
//! and its body, on a shared machine, so its numbers are local readings, not
//! a capacity claim, and they depend on the build: CI runs these tests on
//! debug binaries, and binaries built with `--release` show the optimised
//! numbers. Each test writes one line per measurement to stderr: its name,
//! the sample count and the minimum, p50, p95 and maximum in milliseconds. A
//! percentile is the nearest rank: the `ceil(p / 100 x n)`th of the sorted
//! durations. A p95 above the test's threshold writes a `WARNING:` line there
//! too and the test still passes. The lines go to the stderr handle directly,
//! not through the print macros the test harness captures, so they appear in
//! every run, with no flag.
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

use std::io::Write;
use std::time::{Duration, Instant};

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use sea_orm::sea_query::prelude::chrono::{DateTime, SecondsFormat, TimeDelta};
use serde_json::{Value, json};

use common::{
    Binaries, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET, Policy,
    ReportsDatabase, Role, RunningBroker, Service, Topology, assert_never_logged, json_body,
};

/// The bound on each request with its body.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The requests of each kind sent and checked before the timed ones, so the
/// first connection, the JWKS fetch and the first PDP calls stay out of the
/// samples.
const WARM_UP: usize = 5;

/// The timed count reads, list reads and submissions.
const COUNT_SAMPLES: usize = 50;
const LIST_SAMPLES: usize = 50;
const SUBMIT_SAMPLES: usize = 100;

/// The count p95 above which the test warns; it never fails on time. A count
/// read at 10,000 reports of the tenant is one PDP call and a `COUNT(*)`
/// over the `reports_tenant` index range.
const COUNT_P95_WARN: Duration = Duration::from_millis(200);

/// The list p95 above which the test warns; it never fails on time. A first
/// page is one PDP call and a read of one page plus one row, newest first.
const LIST_P95_WARN: Duration = Duration::from_millis(50);

/// The submission p95 above which the test warns; it never fails on time. A
/// submission is two JWT validations, the api's and the broker's, the
/// broker's two PDP calls and its store of the event, and on today's event
/// broker the wait of its ingest outbox sequencer, which adds up to about
/// 400 ms, so this warning is expected there.
const SUBMIT_P95_WARN: Duration = Duration::from_millis(100);

/// The completed reports the seed writes, all Alice's in tenant A: the
/// completed reports of the tenant, and her reports per user.
const SEEDED: u32 = 10_000;

/// The rows of a list page without `limit`.
const PAGE: u32 = 20;

/// The seed: [`SEEDED`] rows in one statement, one transaction, numbered
/// `n` = 1 to 10,000. Row `n` has the id `c1500000-0000-4000-8000-` and `n`
/// in 12 digits, stored as the 16-byte BLOB a `Uuid` binds as; the tenant
/// and the owner bound to the two `?`s; `n` travel cents and 500 meal cents;
/// and `completed_at` [`SEED_EPOCH`] plus `n` seconds, RFC 3339 with a
/// `+00:00` offset and no fraction, as the worker writes a whole second.
const SEED: &str = "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq \
                    WHERE n < 10000) \
                    INSERT INTO reports (report_id, tenant_id, owner_id, travel_cents, \
                    meals_cents, total_cents, handled_by, completed_at) \
                    SELECT unhex('c1500000000040008000' || printf('%012d', n)), ?, ?, n, 500, \
                    n + 500, 'process-tests-seed', \
                    strftime('%Y-%m-%dT%H:%M:%S', '2026-12-01T00:00:00', '+' || n || ' seconds') \
                    || '+00:00' FROM seq";

/// The instant the seed's times count from.
const SEED_EPOCH: &str = "2026-12-01T00:00:00Z";

/// The seeded ids without their last 12 digits.
const SEEDED_ID_PREFIX: &str = "c1500000-0000-4000-8000-";

/// The meal cents of every seeded row.
const SEEDED_MEALS_CENTS: u32 = 500;

const ROUTE: &str = "/reports/v1/reports";

const ACTIVITY_ROUTE: &str = "/reports/v1/tenant-activity";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";

/// One answer of the api: its status and its JSON body.
type Answer = (StatusCode, Option<Value>);

/// The calls a test makes to the api role, each request with its body within
/// [`REQUEST_BOUND`].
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

    /// `GET /reports/v1/tenant-activity` as `token`, and how long it took
    /// with its body.
    async fn count(&self, token: &str) -> (Answer, Duration) {
        self.timed(
            self.client
                .get(self.api.url(ACTIVITY_ROUTE))
                .bearer_auth(token),
        )
        .await
    }

    /// `GET /reports/v1/reports` as `token`: the first page, and how long it
    /// took with its body.
    async fn list(&self, token: &str) -> (Answer, Duration) {
        self.timed(self.client.get(self.api.url(ROUTE)).bearer_auth(token))
            .await
    }

    /// `POST /reports/v1/reports` with fixed amounts as `token`, and how long
    /// it took with its body.
    async fn submit(&self, token: &str) -> (Answer, Duration) {
        self.timed(
            self.client
                .post(self.api.url(ROUTE))
                .bearer_auth(token)
                .json(&json!({ "travel_cents": 12000, "meals_cents": 3500 })),
        )
        .await
    }

    /// Sends `request` and reads its status and JSON body, timed from just
    /// before the send to the end of the body.
    async fn timed(&self, request: reqwest::RequestBuilder) -> (Answer, Duration) {
        let started = Instant::now();
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the api: {error}"));
        let answer = (response.status(), json_body(response).await);
        (answer, started.elapsed())
    }
}

/// The durations of one kind of request, in the order they were measured.
struct Latencies {
    name: &'static str,
    samples: Vec<Duration>,
}

impl Latencies {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            samples: Vec::new(),
        }
    }

    fn push(&mut self, took: Duration) {
        self.samples.push(took);
    }

    /// The nearest-rank `percent`th percentile: the `ceil(percent / 100 x
    /// n)`th of the sorted samples.
    fn percentile(&self, percent: usize) -> Duration {
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let rank = (percent * sorted.len()).div_ceil(100);
        let Some(value) = rank.checked_sub(1).and_then(|index| sorted.get(index)) else {
            panic!(
                "no rank {rank} among {} samples of {}",
                sorted.len(),
                self.name
            );
        };
        *value
    }

    /// One line: the name, the sample count and the minimum, p50, p95 and
    /// maximum in milliseconds.
    fn summary(&self) -> String {
        let min = self.samples.iter().min().copied().unwrap_or_default();
        let max = self.samples.iter().max().copied().unwrap_or_default();
        format!(
            "measurement: {} n={} min={} p50={} p95={} max={} ms",
            self.name,
            self.samples.len(),
            Self::millis(min),
            Self::millis(self.percentile(50)),
            Self::millis(self.percentile(95)),
            Self::millis(max),
        )
    }

    /// Writes [`Self::summary`] and, when the p95 is above `warn_above`, a
    /// `WARNING:` line to the stderr handle, which the test harness does not
    /// capture. A failed write is dropped: it never fails the test.
    fn report(&self, warn_above: Duration) {
        let mut stderr = std::io::stderr().lock();
        drop(writeln!(stderr, "{}", self.summary()));
        let p95 = self.percentile(95);
        if p95 > warn_above {
            drop(writeln!(
                stderr,
                "WARNING: {} p95 {} ms is above {} ms (n={}); not a failure",
                self.name,
                Self::millis(p95),
                Self::millis(warn_above),
                self.samples.len()
            ));
        }
    }

    fn millis(took: Duration) -> String {
        format!("{:.1}", took.as_secs_f64() * 1000.0)
    }
}

/// Writes the [`SEED`] rows into `database`, migrated and used by no
/// process, and asserts it wrote [`SEEDED`].
async fn seed_alices_reports(database: &ReportsDatabase) {
    let inserted = database
        .execute(
            SEED,
            vec![
                ReportsDatabase::uuid_value(TENANT_A),
                ReportsDatabase::uuid_value(ALICE),
            ],
        )
        .await;
    assert_eq!(inserted, u64::from(SEEDED), "the seeded rows");
}

/// Seeded row `n` as a list item: the read route's body, `completed_at` in
/// UTC as `Z`.
fn seeded_item(n: u32) -> Value {
    json!({
        "report_id": format!("{SEEDED_ID_PREFIX}{n:012}"),
        "travel_cents": n,
        "meals_cents": SEEDED_MEALS_CENTS,
        "total_cents": n + SEEDED_MEALS_CENTS,
        "completed_at": seeded_completed_at(n),
    })
}

/// The cursor the api writes for seeded row `n`: `<completed_at>_<report_id>`.
fn seeded_cursor(n: u32) -> String {
    format!("{}_{SEEDED_ID_PREFIX}{n:012}", seeded_completed_at(n))
}

/// Seeded row `n`'s `completed_at`, [`SEED_EPOCH`] plus `n` seconds, in RFC
/// 3339 UTC with `Z` and no fraction.
fn seeded_completed_at(n: u32) -> String {
    let at = DateTime::parse_from_rfc3339(SEED_EPOCH)
        .ok()
        .and_then(|epoch| epoch.checked_add_signed(TimeDelta::seconds(i64::from(n))));
    let Some(at) = at else {
        panic!("{SEED_EPOCH} plus {n} s");
    };
    at.to_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// The tenant's count is read as Alice after [`SEEDED`] completed reports
/// of her tenant were written as the worker writes them: 5 reads to warm up,
/// then [`COUNT_SAMPLES`] timed ones, every answer 200 with the whole body
/// `{"completed_reports": 10000}`. The timings are printed, with a warning
/// when the p95 is above [`COUNT_P95_WARN`].
#[tokio::test(flavor = "multi_thread")]
async fn a_count_over_ten_thousand_reports_is_timed() {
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

    let migrated = Service::migrate(&binaries, Role::Api, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    seed_alices_reports(&database).await;
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = ApiCalls::new(&api);
    let counted = (StatusCode::OK, Some(json!({ "completed_reports": SEEDED })));

    for _ in 0..WARM_UP {
        assert_eq!(calls.count(&alice).await.0, counted, "a warm-up count");
    }
    let mut latencies = Latencies::new("count");
    for _ in 0..COUNT_SAMPLES {
        let (answer, took) = calls.count(&alice).await;
        assert_eq!(answer, counted, "a timed count");
        latencies.push(took);
    }
    latencies.report(COUNT_P95_WARN);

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

/// Alice, with [`SEEDED`] completed reports, reads her first page: 5 reads
/// to warm up, then [`LIST_SAMPLES`] timed ones. Every answer is asserted
/// whole: 200 with her 20 newest seeded reports, newest first, the cursor of
/// the 20th and the `as_of` the api wrote in that answer, the one member that
/// differs between answers. A timed answer is compared after its time is
/// taken. The timings are printed, with a warning when the p95 is above
/// [`LIST_P95_WARN`].
#[tokio::test(flavor = "multi_thread")]
async fn a_list_page_over_ten_thousand_reports_is_timed() {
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

    let migrated = Service::migrate(&binaries, Role::Api, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    seed_alices_reports(&database).await;
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let calls = ApiCalls::new(&api);

    let oldest_on_page = SEEDED + 1 - PAGE;
    let newest: Vec<Value> = (oldest_on_page..=SEEDED).rev().map(seeded_item).collect();
    let first_page = |answer: &Answer| {
        let as_of = answer
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["as_of"].clone());
        assert!(as_of.is_string(), "an as_of: {answer:?}");
        (
            StatusCode::OK,
            Some(json!({
                "as_of": as_of,
                "items": newest,
                "next_before": seeded_cursor(oldest_on_page),
            })),
        )
    };
    for _ in 0..WARM_UP {
        let (answer, _) = calls.list(&alice).await;
        assert_eq!(answer, first_page(&answer), "a warm-up page");
    }
    let mut latencies = Latencies::new("list");
    for _ in 0..LIST_SAMPLES {
        let (answer, took) = calls.list(&alice).await;
        latencies.push(took);
        assert_eq!(answer, first_page(&answer), "a timed page");
    }
    latencies.report(LIST_P95_WARN);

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

/// Alice submits through the api: 5 submissions to warm up, then
/// [`SUBMIT_SAMPLES`] timed ones, each 202 with a `report_id`. A submission
/// is answered once the broker stored the request event (`Ack::Persisted`),
/// after the api validated her token and the broker validated it again and
/// asked the policy; no worker runs, and the answer never waits for one. The
/// timings are printed, with a warning when the p95 is above
/// [`SUBMIT_P95_WARN`].
///
/// The 100 ms threshold only warns; the test never fails on time. On today's
/// event broker the warning is expected: its ingest outbox sequencer, after
/// each event it claims, waits on a timer that ignores new work, which adds
/// up to about 400 ms to a stored answer (measured p95 about 215 ms on a
/// release build). The warning stays until the broker changes that pacing.
#[tokio::test(flavor = "multi_thread")]
async fn a_submit_is_timed() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let api = Service::start(&topology, Role::Api).await;
    let calls = ApiCalls::new(&api);
    let accepted = |answer: &Answer| {
        let report_id = answer
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["report_id"].clone());
        assert!(report_id.is_string(), "a report_id: {answer:?}");
        (
            StatusCode::ACCEPTED,
            Some(json!({ "report_id": report_id })),
        )
    };

    for _ in 0..WARM_UP {
        let (answer, _) = calls.submit(&alice).await;
        assert_eq!(answer, accepted(&answer), "a warm-up submission");
    }
    let mut latencies = Latencies::new("submit");
    for _ in 0..SUBMIT_SAMPLES {
        let (answer, took) = calls.submit(&alice).await;
        assert_eq!(answer, accepted(&answer), "a timed submission");
        latencies.push(took);
    }
    latencies.report(SUBMIT_P95_WARN);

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
