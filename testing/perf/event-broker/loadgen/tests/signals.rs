//! SIGINT and SIGTERM stop the loadgen binary: it writes its report and exits
//! 130. Each test starts only the binary itself, with a phase an hour in the
//! future and a broker URL it never contacts, so no container or broker runs.
#![cfg(unix)]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "the fixture's plumbing panics on a failure, as test code does"
)]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Once, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls;
use uuid::Uuid;

/// Bounds the wait for the ready line and the wait for the process to exit.
const BOUND: Duration = Duration::from_secs(10);

/// How often the exit wait polls the process.
const POLL: Duration = Duration::from_millis(10);

const READY: &str = "eb-perf-loadgen: ready";
const HOUR_NS: u64 = 3_600_000_000_000;

const RUN: &str = "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c";
const TOPIC: &str = "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1";
const TENANTS: [&str; 4] = [
    "11111111-1111-4111-8111-111111111111",
    "22222222-2222-4222-8222-222222222222",
    "33333333-3333-4333-8333-333333333333",
    "44444444-4444-4444-8444-444444444444",
];

/// The loadgen process; dropping it kills the process if it still runs and
/// removes its temp dir.
struct Loadgen {
    child: Child,
    stderr: mpsc::Receiver<String>,
    dir: PathBuf,
    report: PathBuf,
    _runtime: tokio::runtime::Runtime,
}

impl Drop for Loadgen {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.child.kill().ok();
            self.child.wait().ok();
        }
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// What an interrupted run left behind.
struct Interrupted {
    exit_code: Option<i32>,
    report: Value,
}

/// Starts the loadgen on the example phase file, with every time an hour from
/// now and `broker_url` on the discard port.
fn start() -> Loadgen {
    let dir = std::env::temp_dir().join(format!("eb-perf-loadgen-signals-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let idp = Idp::spawn(&runtime);
    let auth_path = dir.join("auth.json");
    std::fs::write(&auth_path, auth_document(&idp.token_endpoint())).unwrap();
    let ca_path = dir.join("idp-ca.pem");
    std::fs::write(&ca_path, &idp.ca_pem).unwrap();
    let base = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap()
        + HOUR_NS;
    let phase = json!({
        "run_id": RUN,
        "phase": {"index": 0, "name": "publish", "scenario": "ingest-throughput"},
        "broker_url": "http://127.0.0.1:9",
        "consumers_start_at_unix_ns": base + 1000,
        "start_at_unix_ns": base + 2000,
        "end_at_unix_ns": base + 3000,
        "drain_deadline_unix_ns": base + 4000,
        "quiet_period_ms": 5000,
        "request_timeout_ms": 10000,
        "partition_key": "tenant_id",
        "tenants": TENANTS,
        "batch": {"max_size": 100, "max_payload_bytes": 1_048_576},
        "encoding": "text",
        "topics": [
            {"id": TOPIC,
             "event_types": [
                {"id": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~", "shape": "flat",
                 "params": {"fields": 10}, "weight": 4,
                 "body": {"distribution": "fixed", "bytes": 512}},
                {"id": "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~", "shape": "empty",
                 "params": {}, "weight": 1, "body": null}]}
        ],
        "producers": {"count": 8, "keys": 4, "mode": "stateless", "batch_size": 1,
                      "subject_type": "gts.cf.perf.identity.worker.v1~",
                      "rate": {"kind": "closed", "events_per_second": null, "profile": null},
                      "topics": [0]},
        "consumers": {"groups": 8, "members_per_group": 1, "transport": "multipart",
                      "start": "latest", "topics": [0]},
        "prefill": null
    });
    let phase_path = dir.join("phase.json");
    std::fs::write(&phase_path, phase.to_string()).unwrap();
    let report = dir.join("report.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_eb-perf-loadgen"))
        .arg("--phase")
        .arg(&phase_path)
        .args(["--replica", "0", "--replicas", "1", "--report"])
        .arg(&report)
        .env("EB_PERF_AUTH", &auth_path)
        .env("EB_PERF_IDP_CA", &ca_path)
        .env("EB_PERF_WORKER_A_SECRET", "<fixture-a>")
        .env("EB_PERF_WORKER_B_SECRET", "<fixture-b>")
        .env("EB_PERF_WORKER_C_SECRET", "<fixture-c>")
        .env("EB_PERF_WORKER_D_SECRET", "<fixture-d>")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let Some(stderr) = child.stderr.take() else {
        panic!("the loadgen's stderr is not piped");
    };
    let (lines, stderr_lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            lines.send(line).ok();
        }
    });
    Loadgen {
        child,
        stderr: stderr_lines,
        dir,
        report,
        _runtime: runtime,
    }
}

/// Waits for the ready line, sends `signal` with `kill`, and waits for the
/// process to exit; each wait is bounded by [`BOUND`].
fn interrupt(mut loadgen: Loadgen, signal: &str) -> Interrupted {
    let ready_by = Instant::now() + BOUND;
    loop {
        let left = ready_by.saturating_duration_since(Instant::now());
        match loadgen.stderr.recv_timeout(left) {
            Ok(line) if line == READY => break,
            Ok(_) => {}
            Err(err) => panic!("no '{READY}' line on stderr within {BOUND:?}: {err}"),
        }
    }
    let pid = loadgen.child.id().to_string();
    let sent = Command::new("kill")
        .args([signal, pid.as_str()])
        .status()
        .unwrap();
    assert!(sent.success(), "kill {signal} {pid} failed: {sent}");
    let exited_by = Instant::now() + BOUND;
    let status = loop {
        if let Some(status) = loadgen.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < exited_by,
            "the loadgen did not exit within {BOUND:?} of {signal}"
        );
        std::thread::sleep(POLL);
    };
    let report = std::fs::read_to_string(&loadgen.report)
        .map_or(Value::Null, |text| serde_json::from_str(&text).unwrap());
    Interrupted {
        exit_code: status.code(),
        report,
    }
}

/// The report of a run interrupted before its phase started: nothing sent,
/// nothing received, every group stopped as interrupted.
fn report_before_start() -> Value {
    json!({
        "run_id": RUN,
        "phase": 0,
        "replica": 0,
        "replicas": 1,
        "producers": [
            {"label": "ph0p0", "topic": TOPIC,
             "keys": ["11111111-1111-4111-8111-111111111111",
                      "22222222-2222-4222-8222-222222222222",
                      "33333333-3333-4333-8333-333333333333",
                      "44444444-4444-4444-8444-444444444444"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null},
            {"label": "ph0p1", "topic": TOPIC,
             "keys": ["22222222-2222-4222-8222-222222222222",
                      "33333333-3333-4333-8333-333333333333",
                      "44444444-4444-4444-8444-444444444444",
                      "11111111-1111-4111-8111-111111111111"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null},
            {"label": "ph0p2", "topic": TOPIC,
             "keys": ["33333333-3333-4333-8333-333333333333",
                      "44444444-4444-4444-8444-444444444444",
                      "11111111-1111-4111-8111-111111111111",
                      "22222222-2222-4222-8222-222222222222"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null},
            {"label": "ph0p3", "topic": TOPIC,
             "keys": ["44444444-4444-4444-8444-444444444444",
                      "11111111-1111-4111-8111-111111111111",
                      "22222222-2222-4222-8222-222222222222",
                      "33333333-3333-4333-8333-333333333333"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null},
            {"label": "ph0p4", "topic": TOPIC,
             "keys": ["11111111-1111-4111-8111-111111111111",
                      "22222222-2222-4222-8222-222222222222",
                      "33333333-3333-4333-8333-333333333333",
                      "44444444-4444-4444-8444-444444444444"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null},
            {"label": "ph0p5", "topic": TOPIC,
             "keys": ["22222222-2222-4222-8222-222222222222",
                      "33333333-3333-4333-8333-333333333333",
                      "44444444-4444-4444-8444-444444444444",
                      "11111111-1111-4111-8111-111111111111"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null},
            {"label": "ph0p6", "topic": TOPIC,
             "keys": ["33333333-3333-4333-8333-333333333333",
                      "44444444-4444-4444-8444-444444444444",
                      "11111111-1111-4111-8111-111111111111",
                      "22222222-2222-4222-8222-222222222222"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null},
            {"label": "ph0p7", "topic": TOPIC,
             "keys": ["44444444-4444-4444-8444-444444444444",
                      "11111111-1111-4111-8111-111111111111",
                      "22222222-2222-4222-8222-222222222222",
                      "33333333-3333-4333-8333-333333333333"],
             "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
             "late_sends": 0, "max_lag_ns": 0,
             "first_send_unix_ns": null, "last_ack_unix_ns": null}
        ],
        "consumers": [
            {"group": 0, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null},
            {"group": 1, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null},
            {"group": 2, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null},
            {"group": 3, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null},
            {"group": 4, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null},
            {"group": 5, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null},
            {"group": 6, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null},
            {"group": 7, "group_id": null, "subscription_id": null, "assigned": [],
             "events": 0, "foreign": 0, "duplicates": 0, "received": {},
             "partition_order": {"violations": 0, "examples": []},
             "key_order": {"violations": 0, "examples": []},
             "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
             "first_event_unix_ns": null, "last_event_unix_ns": null,
             "drained": false, "ended": "interrupted", "leave_error": null}
        ]
    })
}

/// The fixture's `auth.json`: the phase tenants as workers named by their secret environment
/// variables, and no users, so the child needs no user password.
fn auth_document(token_endpoint: &str) -> String {
    let clients = [
        ("eb-perf-worker-a", "EB_PERF_WORKER_A_SECRET"),
        ("eb-perf-worker-b", "EB_PERF_WORKER_B_SECRET"),
        ("eb-perf-worker-c", "EB_PERF_WORKER_C_SECRET"),
        ("eb-perf-worker-d", "EB_PERF_WORKER_D_SECRET"),
    ];
    let workers: Vec<Value> = TENANTS
        .iter()
        .copied()
        .zip(clients)
        .map(|(tenant, (client_id, secret_env))| {
            json!({"tenant": tenant, "client_id": client_id, "secret_env": secret_env})
        })
        .collect();
    json!({
        "token_endpoint": token_endpoint,
        "audience": "event-broker",
        "user_client_id": "eb-perf-cli",
        "workers": workers,
        "users": [],
    })
    .to_string()
}

/// The token endpoint path every grant POSTs to; anything else gets a `404`.
const TOKEN_PATH: &str = "/protocol/openid-connect/token";

/// The token body the fixture `IdP` returns; the access token is a test literal.
const TOKEN_BODY: &str = r#"{"access_token":"<access-token>","expires_in":300}"#;

/// Installs the process-wide crypto provider once, so the client and server both find one.
fn install_crypto_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        drop(toolkit_security::tls::configured_provider().install_default());
    });
}

/// A private CA and the `localhost` leaf it signed.
struct Pki {
    ca_pem: String,
    leaf: rustls::pki_types::CertificateDer<'static>,
    leaf_key: rustls::pki_types::PrivateKeyDer<'static>,
}

/// Builds a private CA and a `localhost` leaf signed by it, so the child trusts the CA PEM.
fn private_pki() -> Pki {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().expect("CA key"))
        .expect("CA certificate");
    let leaf_key = KeyPair::generate().expect("leaf key");
    let leaf = CertificateParams::new(vec!["localhost".to_owned()])
        .expect("leaf params")
        .signed_by(&leaf_key, &ca)
        .expect("leaf certificate");
    Pki {
        ca_pem: ca.pem(),
        leaf: leaf.der().clone(),
        leaf_key: rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
    }
}

/// The fixture `IdP` once it is up: its port and the CA PEM the child must trust.
struct Idp {
    ca_pem: String,
    port: u16,
}

impl Idp {
    /// Starts a loopback TLS token endpoint on `runtime`, so it outlives the child.
    fn spawn(runtime: &tokio::runtime::Runtime) -> Self {
        install_crypto_provider();
        let pki = private_pki();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            toolkit_security::tls::configured_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("server TLS versions")
        .with_no_client_auth()
        .with_single_cert(vec![pki.leaf], pki.leaf_key)
        .expect("server TLS config");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind the fixture IdP");
        let port = listener.local_addr().expect("fixture IdP address").port();
        runtime.spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // A rejected handshake is a client that did not trust the private CA.
                    if let Ok(mut tls) = acceptor.accept(tcp).await {
                        serve_token_endpoint(&mut tls).await;
                    }
                });
            }
        });
        Self {
            ca_pem: pki.ca_pem,
            port,
        }
    }

    /// The document URL the child reads, on the host and port the certificate names.
    fn token_endpoint(&self) -> String {
        format!(
            "https://localhost:{}/realms/eb-perf/protocol/openid-connect/token",
            self.port
        )
    }
}

/// Serves one connection: reads each request head and its `content-length` body, answers the
/// token path with `200` and anything else with `404`.
async fn serve_token_endpoint<S>(stream: &mut S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    while let Some(head) = read_head(stream).await {
        if !read_body(stream, content_length(&head)).await {
            return;
        }
        let path = head
            .lines()
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .unwrap_or_default();
        let length = TOKEN_BODY.len();
        let response = if path.ends_with(TOKEN_PATH) {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n{TOKEN_BODY}"
            )
        } else {
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_owned()
        };
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Reads up to the end of a request head; `None` when the peer is gone.
async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    let mut buf = Vec::new();
    let mut byte = [0_u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.ok()? == 0 || buf.len() > 16 * 1024 {
            return None;
        }
        buf.push(byte[0]);
    }
    String::from_utf8(buf).ok()
}

/// The `content-length` of a request head, case-insensitive; `0` when it is absent.
fn content_length(head: &str) -> usize {
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            return value.trim().parse().unwrap_or(0);
        }
    }
    0
}

/// Reads exactly `length` body bytes; `false` when the peer closes first.
async fn read_body<S: AsyncRead + Unpin>(stream: &mut S, length: usize) -> bool {
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.is_ok()
}

#[test]
fn sigterm_writes_the_report_and_exits_130() {
    let interrupted = interrupt(start(), "-TERM");

    assert_eq!(
        (interrupted.exit_code, interrupted.report),
        (Some(130), report_before_start())
    );
}

#[test]
fn sigint_writes_the_report_and_exits_130() {
    let interrupted = interrupt(start(), "-INT");

    assert_eq!(
        (interrupted.exit_code, interrupted.report),
        (Some(130), report_before_start())
    );
}
