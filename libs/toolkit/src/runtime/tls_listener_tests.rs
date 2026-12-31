use std::sync::Mutex as StdMutex;

use axum::Extension;
use axum::routing::get;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use toolkit_security::tls::ClientAuth;

use super::*;
use crate::runtime::tls_test_pki::{TestPki, connect, get_on};

/// Captured log output of the current thread (a `#[tokio::test]` runtime
/// runs its spawned tasks on the test thread).
#[derive(Clone, Default)]
struct Logs(Arc<StdMutex<Vec<u8>>>);

impl Logs {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        crate::test_tracing::keep_interest_shared();
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// The audit lines (`tls_handshake_failed`).
    fn audit_lines(&self) -> Vec<String> {
        self.text()
            .lines()
            .filter(|l| l.contains(HANDSHAKE_AUDIT_TARGET) && l.contains("tls_handshake_failed"))
            .map(str::to_owned)
            .collect()
    }

    /// Wait until an audit line with `reason` appears.
    async fn wait_for_reason(&self, reason: &str) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(line) = self.audit_lines().into_iter().find(|l| l.contains(reason)) {
                return line;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no audit event with reason {reason}; logs:\n{}",
                self.text()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `/peer` answers whether the request carries a peer chain and the
/// `ConnectInfo` of the connection.
fn router() -> Router {
    Router::new().route(
        "/peer",
        get(
            |ConnectInfo(addr): ConnectInfo<SocketAddr>,
             peer: Option<Extension<PeerCertificates>>| async move {
                let peer = peer.map_or("none".to_owned(), |Extension(p)| {
                    format!("chain:{}", p.chain().len())
                });
                format!("{peer} from {}", addr.ip())
            },
        ),
    )
}

async fn serve(tls: Arc<ServerTls>, timeout: Duration) -> SocketAddr {
    serve_with(
        tls,
        &TlsListenerOptions::new("test").with_handshake_timeout(timeout),
    )
    .await
}

async fn serve_with(tls: Arc<ServerTls>, options: &TlsListenerOptions) -> SocketAddr {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener = TlsListener::new(tcp, tls, options).unwrap();
    let addr = axum::serve::Listener::local_addr(&listener).unwrap();
    tokio::spawn(async move {
        axum::serve(listener, TlsMakeService::new(router()))
            .await
            .unwrap();
    });
    addr
}

async fn get_peer(pki_client: Arc<toolkit_security::tls::TlsBundle>, addr: SocketAddr) -> String {
    let client = TestPki::http_client(pki_client);
    client
        .get(&format!("https://{addr}/peer"))
        .send()
        .await
        .expect("request")
        .text()
        .await
        .expect("body")
}

#[tokio::test]
async fn serves_the_peer_chain_and_connect_info() {
    let pki = TestPki::new();
    let addr = serve(
        pki.server_tls(ClientAuth::Optional),
        DEFAULT_HANDSHAKE_TIMEOUT,
    )
    .await;
    assert_eq!(
        get_peer(pki.client_bundle(Some(false)), addr).await,
        "chain:1 from 127.0.0.1"
    );
    assert_eq!(
        get_peer(pki.client_bundle(None), addr).await,
        "none from 127.0.0.1"
    );
}

#[tokio::test]
async fn required_refuses_no_certificate_and_a_foreign_ca() {
    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let addr = serve(
        pki.server_tls(ClientAuth::Required),
        DEFAULT_HANDSHAKE_TIMEOUT,
    )
    .await;

    assert_eq!(
        get_peer(pki.client_bundle(Some(false)), addr).await,
        "chain:1 from 127.0.0.1"
    );
    for (identity, reason) in [
        (None, "no_client_certificate"),
        (Some(true), "untrusted_client_certificate"),
    ] {
        let client = TestPki::http_client(pki.client_bundle(identity));
        let result = client.get(&format!("https://{addr}/peer")).send().await;
        assert!(result.is_err(), "{reason}: {result:?}");
        let line = logs.wait_for_reason(reason).await;
        assert!(
            line.contains("listener=\"test\"") || line.contains("listener=test"),
            "{line}"
        );
        assert!(line.contains("peer_addr=127.0.0.1:"), "{line}");
        assert!(line.contains("bundle=server"), "{line}");
    }
}

#[tokio::test]
async fn optional_accepts_no_certificate_and_refuses_a_foreign_ca() {
    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let addr = serve(
        pki.server_tls(ClientAuth::Optional),
        DEFAULT_HANDSHAKE_TIMEOUT,
    )
    .await;
    assert_eq!(
        get_peer(pki.client_bundle(None), addr).await,
        "none from 127.0.0.1"
    );
    let client = TestPki::http_client(pki.client_bundle(Some(true)));
    assert!(
        client
            .get(&format!("https://{addr}/peer"))
            .send()
            .await
            .is_err()
    );
    logs.wait_for_reason("untrusted_client_certificate").await;
}

#[tokio::test]
async fn a_slow_handshake_does_not_block_accepts_and_times_out() {
    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let addr = serve(pki.server_tls(ClientAuth::None), Duration::from_millis(500)).await;

    // Connects and never says a word.
    let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
    // A second client is served while the first one holds its handshake.
    let served = tokio::time::timeout(
        Duration::from_millis(400),
        get_peer(pki.client_bundle(None), addr),
    )
    .await
    .expect("a silent client must not block another client's handshake");
    assert_eq!(served, "none from 127.0.0.1");

    // The silent one is closed once the handshake timeout elapses.
    let mut buf = [0_u8; 16];
    let read = tokio::time::timeout(Duration::from_secs(3), silent.read(&mut buf))
        .await
        .expect("closed after the handshake timeout");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    logs.wait_for_reason("timeout").await;
}

#[tokio::test]
async fn plaintext_http_is_not_tls_and_a_bare_close_is_not_audited() {
    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let addr = serve(pki.server_tls(ClientAuth::None), DEFAULT_HANDSHAKE_TIMEOUT).await;

    // A TCP health check: connect and close.
    drop(tokio::net::TcpStream::connect(addr).await.unwrap());
    let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
    plain
        .write_all(b"GET /peer HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut rest = Vec::new();
    drop(plain.read_to_end(&mut rest).await);
    logs.wait_for_reason("not_tls").await;
    assert!(
        !logs
            .audit_lines()
            .iter()
            .any(|l| l.contains("closed_before_hello")),
        "{}",
        logs.text()
    );
}

#[tokio::test]
async fn a_rotation_reaches_new_connections_and_open_ones_keep_working() {
    let pki = TestPki::new();
    let tls = pki.server_tls(ClientAuth::Required);
    let bundle = Arc::clone(tls.bundle());
    let addr = serve(Arc::clone(&tls), DEFAULT_HANDSHAKE_TIMEOUT).await;
    let connector = TestPki::raw_connector(&pki.client_bundle(Some(false)));

    let mut open = connect(&connector, addr).await.unwrap();
    let first = open.get_ref().1.peer_certificates().unwrap()[0].clone();
    assert_eq!(get_on(&mut open, "/peer").await.unwrap(), 200);

    let rotated = pki.rotate_server_leaf();
    assert!(matches!(
        bundle.reload_if_changed(std::time::SystemTime::now()),
        toolkit_security::tls::ReloadOutcome::Reloaded { .. }
    ));

    let fresh = connect(&connector, addr).await.unwrap();
    let served = fresh.get_ref().1.peer_certificates().unwrap()[0].clone();
    assert_eq!(served, rotated, "a new connection sees the new leaf");
    assert_ne!(served, first);
    assert_eq!(
        get_on(&mut open, "/peer").await.unwrap(),
        200,
        "a connection opened before the rotation keeps working"
    );
}

/// A rotation written one file at a time (the certificate, then the key):
/// the half-written bundle fails to reload and the listener keeps serving
/// the previous leaf to new connections; once the key is written the next
/// tick picks the rotation up. A failed reload never stops the listener.
#[tokio::test]
async fn a_half_written_rotation_keeps_serving_and_is_picked_up_next_tick() {
    use toolkit_security::tls::ReloadOutcome;

    let pki = TestPki::new();
    let tls = pki.server_tls(ClientAuth::Required);
    let bundle = Arc::clone(tls.bundle());
    let addr = serve(Arc::clone(&tls), DEFAULT_HANDSHAKE_TIMEOUT).await;
    let connector = TestPki::raw_connector(&pki.client_bundle(Some(false)));
    let served = |stream: &tokio_rustls::client::TlsStream<tokio::net::TcpStream>| {
        stream.get_ref().1.peer_certificates().unwrap()[0].clone()
    };
    let first = served(&connect(&connector, addr).await.unwrap());

    let (cert, key, next) = pki.next_server_leaf();
    std::fs::write(pki.path("tls.crt"), cert).unwrap();
    assert!(matches!(
        bundle.reload_if_changed(std::time::SystemTime::now()),
        ReloadOutcome::Failed(_)
    ));
    assert_eq!(bundle.reload_failures(), 1);
    let mut during = connect(&connector, addr).await.unwrap();
    assert_eq!(served(&during), first, "the old leaf keeps being served");
    assert_eq!(get_on(&mut during, "/peer").await.unwrap(), 200);

    std::fs::write(pki.path("tls.key"), key).unwrap();
    assert!(matches!(
        bundle.reload_if_changed(std::time::SystemTime::now()),
        ReloadOutcome::Reloaded { .. }
    ));
    let after = connect(&connector, addr).await.unwrap();
    assert_eq!(served(&after), next, "the next tick picks the rotation up");
}

#[test]
fn audit_events_are_rate_limited_per_listener_and_reason() {
    use HandshakeFailure::{NotTls, UntrustedClientCertificate};
    let audit = HandshakeAudit::new("test", "127.0.0.1:1".parse().unwrap(), "b".to_owned());
    let start = Instant::now();
    for _ in 0..AUDIT_EVENTS_PER_WINDOW {
        assert_eq!(audit.admit(NotTls, start), Some(0));
    }
    assert_eq!(audit.admit(NotTls, start), None);
    assert_eq!(audit.admit(NotTls, start + Duration::from_secs(1)), None);
    // A flood of one reason does not crowd out another.
    assert_eq!(
        audit.admit(UntrustedClientCertificate, start + Duration::from_secs(1)),
        Some(0)
    );
    assert_eq!(
        audit.admit(NotTls, start + AUDIT_WINDOW),
        Some(2),
        "the next window reports what was suppressed"
    );
    assert_eq!(audit.admit(NotTls, start + AUDIT_WINDOW), Some(0));
}

/// A self-signed client certificate with thousands of key usages: rustls
/// repeats each of them in the error text, before it looks for an issuer.
#[tokio::test]
async fn a_crafted_client_certificate_does_not_grow_the_audit_event() {
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let addr = serve(
        pki.server_tls(ClientAuth::Required),
        DEFAULT_HANDSHAKE_TIMEOUT,
    )
    .await;

    let mut params = CertificateParams::new(vec!["worker".to_owned()]).unwrap();
    params.extended_key_usages = (0..2000)
        .map(|n| ExtendedKeyUsagePurpose::Other(vec![1, 3, 6, 1, 4, 1, 99_999, n]))
        .collect();
    let key = KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    let roots = pki.client_bundle(None).current().trust().unwrap().clone();
    let config =
        rustls::ClientConfig::builder_with_provider(toolkit_security::tls::tls_provider().unwrap())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    // Under TLS 1.3 the client may finish before the server refuses it.
    if let Ok(mut stream) = connect(&connector, addr).await {
        assert!(get_on(&mut stream, "/peer").await.is_err());
    }

    let line = logs.wait_for_reason("untrusted_client_certificate").await;
    assert!(line.contains("detail="), "{line}");
    assert!(line.contains("..."), "the detail is cut: {line}");
    assert!(line.len() < 1024, "{} bytes", line.len());
}

#[test]
fn audit_detail_is_cut_on_a_char_boundary() {
    let whole = "x".repeat(MAX_AUDIT_DETAIL);
    assert_eq!(bounded_detail(&whole), whole);
    assert_eq!(bounded_detail(&format!("{whole}y")), format!("{whole}..."));
    // Two-byte characters after one byte: the limit falls inside one of them.
    let accents = format!("x{}", "\u{e9}".repeat(MAX_AUDIT_DETAIL));
    let cut = bounded_detail(&accents);
    let kept = cut.strip_suffix("...").expect("cut");
    assert_eq!(kept.len(), MAX_AUDIT_DETAIL - 1);
    assert!(accents.starts_with(kept));
}

/// The start-up check of the advertised host is repeated for a reloaded
/// leaf: a mismatch is logged once and the new leaf is served.
#[tokio::test]
async fn a_reloaded_leaf_without_the_advertised_host_warns() {
    const WARNING: &str = "has no SAN for the advertised host";
    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let tls = pki.server_tls(ClientAuth::None);
    let bundle = Arc::clone(tls.bundle());
    let options =
        TlsListenerOptions::new("test").with_advertised_host(Some("orders.gears.svc".to_owned()));
    let addr = serve_with(tls, &options).await;
    let connector = TestPki::raw_connector(&pki.client_bundle(None));
    let rotate = |host: &str| {
        let (cert, key, leaf) = pki.server_leaf_for(host);
        std::fs::write(pki.path("tls.crt"), cert).unwrap();
        std::fs::write(pki.path("tls.key"), key).unwrap();
        assert!(matches!(
            bundle.reload_if_changed(std::time::SystemTime::now()),
            toolkit_security::tls::ReloadOutcome::Reloaded { .. }
        ));
        leaf
    };

    connect(&connector, addr).await.unwrap();
    rotate("orders.gears.svc");
    connect(&connector, addr).await.unwrap();
    assert!(!logs.text().contains(WARNING), "{}", logs.text());

    let leaf = rotate("billing.gears.svc");
    for _ in 0..2 {
        let stream = connect(&connector, addr).await.unwrap();
        assert_eq!(stream.get_ref().1.peer_certificates().unwrap()[0], leaf);
    }
    let text = logs.text();
    let warnings: Vec<&str> = text.lines().filter(|l| l.contains(WARNING)).collect();
    assert_eq!(warnings.len(), 1, "once per reload: {text}");
    assert!(warnings[0].contains("WARN"), "{text}");
    assert!(warnings[0].contains("orders.gears.svc"), "{text}");
    assert!(warnings[0].contains("listener=\"test\""), "{text}");
}

#[tokio::test]
async fn client_auth_none_sets_no_peer_chain() {
    let pki = TestPki::new();
    let addr = serve(pki.server_tls(ClientAuth::None), DEFAULT_HANDSHAKE_TIMEOUT).await;
    assert_eq!(
        get_peer(pki.client_bundle(Some(false)), addr).await,
        "none from 127.0.0.1",
        "a server that asks for no certificate gets none"
    );
}

#[tokio::test]
async fn beyond_the_handshake_cap_a_connection_is_closed_as_overloaded() {
    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let options = TlsListenerOptions::new("test").with_max_handshakes(1);
    let addr = serve_with(pki.server_tls(ClientAuth::None), &options).await;

    // Holds the only handshake permit.
    let _silent = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut refused = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut buf = [0_u8; 16];
    let read = tokio::time::timeout(Duration::from_secs(2), refused.read(&mut buf))
        .await
        .expect("closed at once, not queued");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    logs.wait_for_reason("overloaded").await;
}

#[test]
fn one_address_cannot_hold_every_handshake_slot() {
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    let slots = Arc::new(HandshakeSlots::new(8));
    let greedy: Vec<_> = (0..2)
        .map(|_| slots.try_acquire(ip("10.0.0.1")).ok().unwrap())
        .collect();
    let refused = |addr: &str| slots.try_acquire(ip(addr)).err();
    assert_eq!(refused("10.0.0.1"), Some(SlotLimit::Peer));
    assert_eq!(refused("::ffff:10.0.0.1"), Some(SlotLimit::Peer));

    // Others still get in, until the listener's own cap.
    let mut others: Vec<_> = (2..8)
        .map(|n| slots.try_acquire(ip(&format!("10.0.0.{n}"))).ok().unwrap())
        .collect();
    assert_eq!(refused("10.0.0.9"), Some(SlotLimit::Listener));

    // A finished handshake returns its slot; a refusal took none.
    others.pop();
    assert_eq!(refused("10.0.0.1"), Some(SlotLimit::Peer));
    drop(greedy);
    drop(slots.try_acquire(ip("10.0.0.1")).ok().unwrap());
    others.clear();
    assert!(
        slots.lock_pending().is_empty(),
        "no entry outlives its slots"
    );
    assert_eq!(slots.permits.available_permits(), 8);
}

#[test]
fn an_ipv6_peer_is_counted_by_its_64_prefix() {
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    assert_eq!(peer_key(ip("2001:db8::1")), peer_key(ip("2001:db8::2:3")));
    assert_ne!(peer_key(ip("2001:db8::1")), peer_key(ip("2001:db8:0:1::1")));
    assert_eq!(peer_key(ip("::ffff:10.0.0.1")), ip("10.0.0.1"));
}

/// On the wire: a peer at its share is refused while the listener has free
/// slots, and is served again once its handshakes have ended.
#[tokio::test]
async fn a_peer_at_its_share_is_closed_and_recovers() {
    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let options = TlsListenerOptions::new("test").with_max_handshakes(8);
    let addr = serve_with(pki.server_tls(ClientAuth::None), &options).await;

    let mut silent = Vec::new();
    for _ in 0..2 {
        silent.push(tokio::net::TcpStream::connect(addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut refused = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut buf = [0_u8; 16];
    let read = tokio::time::timeout(Duration::from_secs(2), refused.read(&mut buf))
        .await
        .expect("closed at once, not queued");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    let line = logs.wait_for_reason("overloaded").await;
    assert!(line.contains("the peer address's share"), "{line}");

    // The slots come back once the listener has seen the closed connections;
    // until then a request is refused.
    drop(silent);
    let client = TestPki::http_client(pki.client_bundle(None));
    let url = format!("https://{addr}/peer");
    let served = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(response) = client.get(&url).send().await {
                break response.text().await.expect("body");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the peer is served again");
    assert_eq!(served, "none from 127.0.0.1");
}

/// A server that takes no connections: completed ones, queued or waiting for
/// the queue, count against the cap, so their number stays bounded. Once the
/// server accepts again, so does the listener.
#[tokio::test]
async fn completed_connections_nobody_takes_stay_within_the_cap() {
    use axum::serve::Listener as _;

    // The clients share one address, so its share is the limit they reach.
    const CAP: usize = READY_QUEUE + 6;
    const LISTENER_CAP: usize = CAP * PEER_SHARE_DIVISOR;

    let (logs, _guard) = Logs::capture();
    let pki = TestPki::new();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let options = TlsListenerOptions::new("test").with_max_handshakes(LISTENER_CAP);
    let mut listener =
        TlsListener::new(tcp, pki.server_tls(ClientAuth::Required), &options).unwrap();
    let client = TestPki::raw_connector(&pki.client_bundle(Some(false)));

    let mut held = Vec::new();
    for _ in 0..CAP {
        held.push(connect(&client, addr).await.expect("within the cap"));
    }
    assert!(logs.audit_lines().is_empty(), "{}", logs.text());
    for _ in 0..3 {
        assert!(connect(&client, addr).await.is_err(), "beyond the cap");
    }
    logs.wait_for_reason("overloaded").await;

    // Each connection the server takes makes room for one more.
    for _ in 0..=CAP {
        listener.accept().await;
        held.push(connect(&client, addr).await.expect("room for one more"));
    }
    assert!(connect(&client, addr).await.is_err(), "the cap holds again");
}

#[tokio::test]
async fn pending_handshakes_stop_when_the_listener_is_dropped() {
    let pki = TestPki::new();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = TlsListener::new(
        tcp,
        pki.server_tls(ClientAuth::None),
        &TlsListenerOptions::new("test").with_handshake_timeout(Duration::from_secs(60)),
    )
    .unwrap();
    let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(listener);
    let mut buf = [0_u8; 16];
    let read = tokio::time::timeout(Duration::from_secs(2), silent.read(&mut buf))
        .await
        .expect("the pending handshake is aborted on shutdown, long before its timeout");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

/// A listener whose accept loop is `task`, with no connection ever ready.
pub fn listener_with_loop(
    task: tokio::task::JoinHandle<()>,
) -> (TlsListener, mpsc::Sender<ReadyConnection>) {
    let (tx, ready) = mpsc::channel(1);
    let listener = TlsListener::from_parts(
        ready,
        "127.0.0.1:1".parse().unwrap(),
        task,
        CancellationToken::new(),
    );
    (listener, tx)
}

/// `accepted` as the accept loop hands it over.
pub fn ready_connection(accepted: Accepted) -> ReadyConnection {
    let slot = Arc::new(HandshakeSlots::new(1)).try_acquire(accepted.1.ip());
    ReadyConnection {
        accepted,
        _slot: slot.ok().unwrap(),
    }
}

#[tokio::test]
async fn a_dead_accept_loop_is_surfaced() {
    use axum::serve::Listener as _;

    let (logs, _guard) = Logs::capture();
    let (mut listener, _tx) = listener_with_loop(tokio::spawn(async {
        panic!("accept loop bug");
    }));
    let failure = listener.failure();
    let accepted = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
    assert!(accepted.is_err(), "no connection is ever yielded");
    assert!(failure.is_cancelled(), "the failure token fires");
    assert!(
        logs.text().contains("accept loop failed"),
        "{}",
        logs.text()
    );
}

#[test]
fn classifies_rustls_errors() {
    use rustls::{AlertDescription, CertificateError, Error};
    let wrap = |e: Error| io::Error::new(io::ErrorKind::InvalidData, e);
    let cases = [
        (
            Error::NoCertificatesPresented,
            HandshakeFailure::NoClientCertificate,
        ),
        (
            Error::InvalidCertificate(CertificateError::UnknownIssuer),
            HandshakeFailure::UntrustedClientCertificate,
        ),
        (
            Error::AlertReceived(AlertDescription::UnknownCA),
            HandshakeFailure::PeerRejectedServerCertificate,
        ),
        (
            Error::AlertReceived(AlertDescription::ProtocolVersion),
            HandshakeFailure::ProtocolMismatch,
        ),
        (
            Error::NoApplicationProtocol,
            HandshakeFailure::ProtocolMismatch,
        ),
        (Error::DecryptError, HandshakeFailure::Other),
    ];
    for (err, want) in cases {
        assert_eq!(HandshakeFailure::of_handshake(&wrap(err)), want);
    }
    assert_eq!(
        HandshakeFailure::of_handshake(&io::ErrorKind::ConnectionReset.into()),
        HandshakeFailure::ConnectionClosed
    );
    assert_eq!(
        HandshakeFailure::of_hello(&io::ErrorKind::UnexpectedEof.into()),
        HandshakeFailure::ClosedBeforeHello
    );
    assert_eq!(
        HandshakeFailure::of_hello(&io::ErrorKind::ConnectionReset.into()),
        HandshakeFailure::ClosedBeforeHello
    );
    assert_eq!(
        HandshakeFailure::of_hello(&wrap(Error::General("x".to_owned()))),
        HandshakeFailure::NotTls
    );
    assert!(!HandshakeFailure::ClosedBeforeHello.is_audited());
    assert!(HandshakeFailure::Timeout.is_audited());
}
