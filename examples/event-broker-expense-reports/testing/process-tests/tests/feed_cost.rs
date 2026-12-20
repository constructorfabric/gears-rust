//! What browser feeds cost the reports service's api role, measured on
//! loopback: 32 feeds of one user open one after another, each with at most
//! 10 broker calls, and the api's resident memory with all 32 open.
//!
//! The test asserts the count of broker calls, not a time. It writes its
//! numbers to the stderr handle directly, each line starting with
//! `measurement:`, not through the print macros the test harness captures,
//! so they appear in every run, with no flag. The memory reading is local and
//! depends on the build: CI runs this test on debug binaries, and binaries
//! built with `--release` show the optimised numbers. The api reaches the
//! broker through a relay the test runs on loopback ([`BrokerRelay`]), which
//! forwards every byte unchanged and records the method and path of each
//! request; the test's own calls to the broker go to it directly.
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
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use common::{
    Binaries, BrokerCalls, BrokerTopology, Changes, Contract, EventBases, FlightControl,
    PLATFORM_SECRET, Policy, Role, RunningBroker, Service, SseFrames, Topology,
    assert_never_logged, json_body,
};

/// The bound on each request with its body, and on the head of each feed.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// How many feeds of one user the test keeps open at once.
const FEEDS: usize = 32;

/// The most broker calls one feed open may make: per consumer, the group's
/// create, the event types' list, the join, the seek and the stream, for its
/// two consumers.
const MAX_CALLS_PER_OPEN: usize = 10;

/// The bound on one open's window, from its request to both consumers'
/// stream requests: two group creates before the 200, then per consumer a
/// few broker round trips on loopback, each well under 100 ms, the two
/// consumers side by side: about 0.5 s. 20 s leaves a wide margin.
const OPEN_BOUND: Duration = Duration::from_secs(20);

/// The bound on the 32 closed feeds' groups leaving the broker. The api
/// notices a closed connection at the latest when it next writes to it, its
/// keep-alive every 15 s; each close then stops both consumers (one leave
/// each) and deletes both groups: 32 x 4 = 128 broker round trips, each well
/// under 100 ms, so under 13 s even one after another. 15 s plus 13 s is
/// 28 s; 45 s leaves a margin for a loaded machine.
const CLOSE_BOUND: Duration = Duration::from_secs(45);

/// How often the test lists Alice's groups again while it waits for the
/// closed feeds' groups to go.
const CLOSE_POLL: Duration = Duration::from_millis(250);

/// The variable that sets the api's `broker_url` through the environment
/// layer, over the copy of the committed file.
const BROKER_URL_VARIABLE: &str = "APP__GEARS__REPORTS__CONFIG__BROKER_URL";

/// The path of a consumer's delivery stream at the broker.
const STREAM_PATH: &str = "/event-broker/v1/events:stream";

/// The path segments a broker path names an id after.
const ID_PARENTS: [&str; 2] = ["consumer-groups", "subscriptions"];

/// The bytes the relay reads from one side at a time.
const RELAY_BUFFER: usize = 16 * 1024;

const FEED_ROUTE: &str = "/reports/v1/feed";

const LIST_ROUTE: &str = "/reports/v1/reports";

/// One request the api sent the broker: its method and its path, without
/// the query.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BrokerCall {
    method: String,
    path: String,
}

impl BrokerCall {
    /// Whether the call opens a consumer's delivery stream.
    fn opens_a_stream(&self) -> bool {
        self.method == "GET" && self.path == STREAM_PATH
    }

    /// The call as `METHOD path`, each id in the path written as `{id}`.
    fn template(&self) -> String {
        let mut parent = false;
        let segments: Vec<String> = self
            .path
            .split('/')
            .map(|segment| {
                let templated = if parent {
                    match segment.split_once(':') {
                        Some((_, action)) => format!("{{id}}:{action}"),
                        None => "{id}".to_owned(),
                    }
                } else {
                    segment.to_owned()
                };
                parent = ID_PARENTS.contains(&segment);
                templated
            })
            .collect();
        format!("{} {}", self.method, segments.join("/"))
    }
}

/// What a relay recorded: each request in the order its head arrived, and
/// each connection or request head it could not read.
#[derive(Debug, Clone, Default)]
struct RelayLog {
    calls: Vec<BrokerCall>,
    failures: Vec<String>,
}

/// Reads the request heads out of the bytes one connection sends, in
/// HTTP/1.1, skipping each request's `Content-Length` body. A head it cannot
/// read, or a body sent in chunks, ends its reading of that connection.
#[derive(Debug, Default)]
struct RequestHeads {
    /// Bytes read and not yet consumed.
    pending: Vec<u8>,
    /// Body bytes of the last request still to skip.
    body_left: usize,
    /// Set once a head could not be read.
    stopped: bool,
}

impl RequestHeads {
    /// The requests whose heads end in `bytes`, read after every byte this
    /// connection sent before.
    fn read(&mut self, bytes: &[u8]) -> Vec<Result<BrokerCall, String>> {
        let mut found = Vec::new();
        if self.stopped {
            return found;
        }
        self.pending.extend_from_slice(bytes);
        loop {
            let skipped = self.body_left.min(self.pending.len());
            self.pending.drain(..skipped);
            self.body_left -= skipped;
            if self.body_left > 0 {
                return found;
            }
            let Some(end) = self
                .pending
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            else {
                return found;
            };
            let head: Vec<u8> = self.pending.drain(..end + 4).collect();
            match Self::parse(&head) {
                Ok((call, body)) => {
                    self.body_left = body;
                    found.push(Ok(call));
                }
                Err(failure) => {
                    self.stopped = true;
                    found.push(Err(failure));
                    return found;
                }
            }
        }
    }

    /// The call a request head names, and the length of its body.
    fn parse(head: &[u8]) -> Result<(BrokerCall, usize), String> {
        let Ok(text) = std::str::from_utf8(head) else {
            return Err("a request head that is not UTF-8".to_owned());
        };
        let mut lines = text.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split(' ');
        let (Some(method), Some(target), Some(version)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("not a request line: {request_line}"));
        };
        if !version.starts_with("HTTP/1.") {
            return Err(format!("not an HTTP/1 request line: {request_line}"));
        }
        let mut body = 0;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("content-length") {
                let Ok(length) = value.trim().parse() else {
                    return Err(format!("a Content-Length that is no length: {line}"));
                };
                body = length;
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(format!("a request body sent as {}", value.trim()));
            }
        }
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        Ok((
            BrokerCall {
                method: method.to_owned(),
                path: path.to_owned(),
            },
            body,
        ))
    }
}

/// A relay on a loopback port of its own between the api and the broker: it
/// forwards every byte both ways unchanged and records each request the api
/// sends, before forwarding it. A connection's two directions end together,
/// so a stream the api closes closes at the broker too. Dropping the relay
/// stops it and closes every connection it holds.
struct BrokerRelay {
    address: SocketAddr,
    log: watch::Receiver<RelayLog>,
    accept: JoinHandle<()>,
}

impl BrokerRelay {
    /// Starts a relay to `broker`'s listener.
    ///
    /// # Panics
    ///
    /// Panics if no loopback port can be bound or the broker's URL is not
    /// `http://<address>`.
    async fn start(broker: &RunningBroker) -> Self {
        let broker_url = broker.url("");
        let Some(target) = broker_url.strip_prefix("http://") else {
            panic!("the broker's URL is not http: {broker_url}");
        };
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|error| panic!("bind the relay: {error}"));
        let address = listener
            .local_addr()
            .unwrap_or_else(|error| panic!("the relay's address: {error}"));
        let (sender, log) = watch::channel(RelayLog::default());
        let accept = tokio::spawn(Self::accept(listener, target.to_owned(), Arc::new(sender)));
        Self {
            address,
            log,
            accept,
        }
    }

    /// `http://<address>`, the URL the api takes as its `broker_url`.
    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// How many requests the relay recorded so far.
    fn recorded(&self) -> usize {
        self.log.borrow().calls.len()
    }

    /// What the relay could not read so far.
    fn failures(&self) -> Vec<String> {
        self.log.borrow().failures.clone()
    }

    /// The calls recorded from index `start` on, once two of them open a
    /// delivery stream: an open's window, from its request to both
    /// consumers' streams. Woken by each recorded call.
    ///
    /// # Panics
    ///
    /// Panics if the two streams are not requested within [`OPEN_BOUND`].
    async fn calls_until_both_streams(&mut self, start: usize) -> Vec<BrokerCall> {
        let opened = |log: &RelayLog| {
            log.calls
                .get(start..)
                .unwrap_or_default()
                .iter()
                .filter(|call| call.opens_a_stream())
                .count()
                >= 2
        };
        let window = match tokio::time::timeout(OPEN_BOUND, self.log.wait_for(opened)).await {
            Ok(Ok(log)) => Some(log.calls.get(start..).unwrap_or_default().to_vec()),
            Ok(Err(_)) | Err(_) => None,
        };
        let Some(window) = window else {
            panic!(
                "both streams not requested within {OPEN_BOUND:?}; calls since the open: {:?}",
                self.log.borrow().calls.get(start..)
            );
        };
        window
    }

    /// Accepts the api's connections and relays each to `target`, until the
    /// relay is dropped; a dropped relay drops every connection with it.
    async fn accept(listener: TcpListener, target: String, log: Arc<watch::Sender<RelayLog>>) {
        let mut connections = JoinSet::new();
        loop {
            while connections.try_join_next().is_some() {}
            match listener.accept().await {
                Ok((client, _)) => {
                    connections.spawn(Self::relay(client, target.clone(), Arc::clone(&log)));
                }
                Err(error) => log.send_modify(|log| log.failures.push(format!("accept: {error}"))),
            }
        }
    }

    /// Relays one connection of the api to `target`, recording each request
    /// head before its bytes go on; ends when either side closes.
    async fn relay(client: TcpStream, target: String, log: Arc<watch::Sender<RelayLog>>) {
        let server = match TcpStream::connect(&target).await {
            Ok(server) => server,
            Err(error) => {
                log.send_modify(|log| log.failures.push(format!("connect {target}: {error}")));
                return;
            }
        };
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        let upstream = async {
            let mut heads = RequestHeads::default();
            let mut buffer = vec![0_u8; RELAY_BUFFER];
            loop {
                let read = match from_client.read(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => read,
                };
                let bytes = buffer.get(..read).unwrap_or_default();
                let found = heads.read(bytes);
                if !found.is_empty() {
                    log.send_modify(|log| {
                        for result in found {
                            match result {
                                Ok(call) => log.calls.push(call),
                                Err(failure) => log.failures.push(failure),
                            }
                        }
                    });
                }
                if to_server.write_all(bytes).await.is_err() {
                    return;
                }
            }
        };
        let downstream = async {
            drop(tokio::io::copy(&mut from_server, &mut to_client).await);
        };
        tokio::select! {
            () = upstream => {}
            () = downstream => {}
        }
    }
}

impl Drop for BrokerRelay {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// The resident memory of process `pid` in kB: `VmRSS` of
/// `/proc/<pid>/status` (Linux).
///
/// # Panics
///
/// Panics if the file cannot be read or holds no `VmRSS` in kB.
fn resident_kib(pid: u32) -> u64 {
    let path = format!("/proc/{pid}/status");
    let status =
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path}: {error}"));
    let kib = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .and_then(|value| value.trim().parse().ok());
    let Some(kib) = kib else {
        panic!("no VmRSS in kB in {path}: {status}");
    };
    kib
}

/// Alice reads her empty list and keeps its `as_of`, then opens 32 feeds
/// with `since=<as_of>`, one after another, all kept open. Each open's
/// window runs from just before its request to the relay's record of both
/// its consumers' stream requests, so it holds every broker call of the open
/// (per consumer the group's create, the event types' list, the join, the
/// seek and the stream, and a subscription's read per topology mismatch at
/// the seek) and no close; a window closed before the streams would count
/// too few and pass the bound for nothing. Each of the 32 counts is at most
/// [`MAX_CALLS_PER_OPEN`]. The window assumes no earlier feed requests a
/// stream again while open k runs, which fresh feeds on a broker that does
/// not restart do not: an earlier feed's re-join and stream request in the
/// window would add calls that are not open k's and could close the window
/// before open k's own streams, so its count could read high or low. The
/// api's resident memory is read before the first open and with all 32 open,
/// and printed. Then every feed is dropped, and within [`CLOSE_BOUND`]
/// Alice's tenant holds no group. The relay read every request head.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "reads the api's resident memory from /proc/<pid>/status (Linux only)"
)]
async fn thirty_two_feeds_open_with_at_most_ten_broker_calls_each() {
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
    let mut relay = BrokerRelay::start(&broker).await;
    let through_relay = Changes {
        env: vec![(BROKER_URL_VARIABLE, relay.url())],
        ..Changes::default()
    };
    let api = Service::start_with(&topology, Role::Api, &through_relay).await;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"));
    // A stream outlives any total timeout; each read waits at most the bound.
    let stream_client = reqwest::Client::builder()
        .read_timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the stream client: {error}"));
    let broker_calls = BrokerCalls::new(&broker);

    let listed = client
        .get(api.url(LIST_ROUTE))
        .bearer_auth(&alice)
        .send()
        .await
        .unwrap_or_else(|error| panic!("list: {error}"));
    let listed = (listed.status(), json_body(listed).await);
    let as_of = listed
        .1
        .as_ref()
        .map_or(Value::Null, |body| body["as_of"].clone());
    assert_eq!(
        listed,
        (
            StatusCode::OK,
            Some(json!({ "as_of": as_of, "items": [], "next_before": null }))
        ),
        "Alice's empty list"
    );
    let Some(as_of) = as_of.as_str() else {
        panic!("an as_of: {listed:?}");
    };
    let resident_before = resident_kib(api.pid());

    let mut feeds = Vec::with_capacity(FEEDS);
    let mut opens = Vec::with_capacity(FEEDS);
    for _ in 0..FEEDS {
        let start = relay.recorded();
        let request = stream_client
            .get(api.url(&format!("{FEED_ROUTE}?since={as_of}")))
            .bearer_auth(&alice);
        let feed = SseFrames::open(request, REQUEST_BOUND).await;
        assert_eq!(
            feed.status(),
            StatusCode::OK,
            "feed {} of {FEEDS}",
            feeds.len()
        );
        opens.push(relay.calls_until_both_streams(start).await);
        feeds.push(feed);
    }
    let resident_open = resident_kib(api.pid());

    let counts: Vec<usize> = opens.iter().map(Vec::len).collect();
    let listed_counts: Vec<String> = counts.iter().map(ToString::to_string).collect();
    {
        // The handle, not the captured print macros; a failed write is dropped.
        let mut stderr = std::io::stderr().lock();
        drop(writeln!(
            stderr,
            "measurement: broker calls per feed open n={FEEDS} counts={}",
            listed_counts.join(",")
        ));
        if let Some(first) = opens.first() {
            let mut templates: Vec<String> = first.iter().map(BrokerCall::template).collect();
            templates.sort();
            drop(writeln!(
                stderr,
                "measurement: the first open's calls: {}",
                templates.join(", ")
            ));
        }
        drop(writeln!(
            stderr,
            "measurement: api VmRSS before the first open={resident_before} kB, with {FEEDS} \
             feeds open={resident_open} kB"
        ));
    }
    assert!(
        counts.iter().all(|count| *count <= MAX_CALLS_PER_OPEN),
        "broker calls per open above {MAX_CALLS_PER_OPEN}: {counts:?}"
    );
    assert_eq!(relay.failures(), Vec::<String>::new(), "relay failures");

    drop(feeds);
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
            "the feeds' groups are still listed after {CLOSE_BOUND:?}: {:?}",
            broker_calls.list_consumer_groups(&alice).await
        );
    };
    assert_eq!(listed, none, "Alice's groups after the feeds closed");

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
