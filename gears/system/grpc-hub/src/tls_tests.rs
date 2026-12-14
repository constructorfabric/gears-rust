//! TLS on grpc-hub's TCP listener: client authentication, the contract gRPC
//! client end to end, rotation, the handshake timeout, the mode checks.

use std::convert::Infallible;
use std::future::{Ready, ready};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, SerialNumber};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tonic::body::Body;
use tonic::server::NamedService;
use toolkit::contracts::GrpcHubCapability as _;
use toolkit::lifecycle::ReadySignal;
use toolkit::runtime::{GearInstallers, GrpcInstallerData};
use toolkit_security::tls::{ReloadOutcome, TlsBundleSpec};
use toolkit_transport_grpc::InternalAuthGrpcLayer;

use super::*;
use crate::gear::GrpcHub;

// --- PKI --------------------------------------------------------------------

/// A CA that issues leaves into PEM files.
pub struct Pki {
    dir: tempfile::TempDir,
    ca: CertifiedIssuer<'static, KeyPair>,
}

impl Pki {
    pub fn new(name: &str) -> Self {
        drop(toolkit_security::tls::configured_provider().install_default());
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, format!("{name} test CA"));
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca.crt"), ca.pem()).unwrap();
        Self { dir, ca }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.path().join(file)
    }

    /// Write a leaf for `sans` with `serial` to `<stem>.crt` / `<stem>.key`;
    /// returns its DER.
    fn write_leaf(&self, stem: &str, sans: &[&str], serial: u64) -> Vec<u8> {
        let key = KeyPair::generate().unwrap();
        let mut params =
            CertificateParams::new(sans.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
                .unwrap();
        params.serial_number = Some(SerialNumber::from(serial));
        params.not_after = rcgen::date_time_ymd(2100, 1, 1);
        let leaf = params.signed_by(&key, &self.ca).unwrap();
        std::fs::write(self.path(&format!("{stem}.crt")), leaf.pem()).unwrap();
        std::fs::write(self.path(&format!("{stem}.key")), key.serialize_pem()).unwrap();
        leaf.der().to_vec()
    }

    /// A bundle of the leaf `<stem>` with this CA as `ca`; no reloader.
    fn bundle(&self, stem: &str) -> Arc<TlsBundle> {
        load(
            stem,
            Some(&self.path(&format!("{stem}.crt"))),
            Some(&self.path(&format!("{stem}.key"))),
            &self.path("ca.crt"),
        )
    }

    /// A server bundle for `localhost` and `127.0.0.1`.
    pub fn server_bundle(&self) -> Arc<TlsBundle> {
        self.write_leaf("server", &["localhost", "127.0.0.1"], 1);
        self.bundle("server")
    }

    /// A client bundle with a leaf of this CA.
    fn client_bundle(&self) -> Arc<TlsBundle> {
        self.write_leaf("client", &["worker"], 10);
        self.bundle("client")
    }

    /// A client bundle that trusts this CA and has no certificate.
    fn anonymous_bundle(&self) -> Arc<TlsBundle> {
        load("anonymous", None, None, &self.path("ca.crt"))
    }
}

fn load(name: &str, crt: Option<&Path>, key: Option<&Path>, ca: &Path) -> Arc<TlsBundle> {
    let spec = TlsBundleSpec::new(
        crt.map(Path::to_path_buf),
        key.map(Path::to_path_buf),
        Some(ca.to_path_buf()),
    )
    .with_reload_interval(Duration::ZERO);
    TlsBundle::load(name, spec).unwrap()
}

/// A client bundle with a leaf of `foreign` that trusts `server`'s CA.
fn foreign_client_bundle(foreign: &Pki, server: &Pki) -> Arc<TlsBundle> {
    foreign.write_leaf("intruder", &["worker"], 99);
    load(
        "intruder",
        Some(&foreign.path("intruder.crt")),
        Some(&foreign.path("intruder.key")),
        &server.path("ca.crt"),
    )
}

// --- A gRPC service that reports the caller's certificate --------------------

const ECHO: &str = "grpc_hub.test.Echo";

/// Answers `peer:<chain length>` when the connection carries a verified
/// client certificate ([`TlsConnectInfo`]), else `anon`; counts its calls.
#[derive(Clone, Default)]
struct Echo(Arc<AtomicUsize>);

impl NamedService for Echo {
    const NAME: &'static str = ECHO;
}

impl tower::Service<http::Request<Body>> for Echo {
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<Body>) -> Self::Future {
        self.0.fetch_add(1, Ordering::SeqCst);
        let reply = match req
            .extensions()
            .get::<TlsConnectInfo>()
            .and_then(|info| info.peer_certificates.clone())
        {
            Some(chain) => format!("peer:{}", chain.len()).into_bytes(),
            None => b"anon".to_vec(),
        };
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(RawBytes);
            Ok(grpc.unary(Reply(reply), req).await)
        })
    }
}

struct Reply(Vec<u8>);

impl tonic::server::UnaryService<Vec<u8>> for Reply {
    type Response = Vec<u8>;
    type Future = Ready<Result<tonic::Response<Vec<u8>>, tonic::Status>>;

    fn call(&mut self, _request: tonic::Request<Vec<u8>>) -> Self::Future {
        ready(Ok(tonic::Response::new(self.0.clone())))
    }
}

#[derive(Clone, Copy, Default)]
struct RawBytes;

impl tonic::codec::Encoder for RawBytes {
    type Item = Vec<u8>;
    type Error = tonic::Status;
    fn encode(
        &mut self,
        item: Self::Item,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), Self::Error> {
        use bytes::BufMut;
        dst.put_slice(&item);
        Ok(())
    }
}

impl tonic::codec::Decoder for RawBytes {
    type Item = Vec<u8>;
    type Error = tonic::Status;
    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Self::Item>, Self::Error> {
        use bytes::Buf;
        let mut buf = vec![0u8; src.remaining()];
        src.copy_to_slice(&mut buf);
        Ok(Some(buf))
    }
}

impl tonic::codec::Codec for RawBytes {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = Self;
    type Decoder = Self;
    fn encoder(&mut self) -> Self::Encoder {
        *self
    }
    fn decoder(&mut self) -> Self::Decoder {
        *self
    }
}

// --- A TLS hub and the contract gRPC client ----------------------------------

struct TlsHub {
    endpoint: String,
    calls: Arc<AtomicUsize>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl TlsHub {
    async fn start(server: Arc<TlsBundle>, client_auth: ClientAuth) -> Self {
        Self::start_with_timeout(server, client_auth, DEFAULT_HANDSHAKE_TIMEOUT).await
    }

    async fn start_with_timeout(
        server: Arc<TlsBundle>,
        client_auth: ClientAuth,
        handshake_timeout: Duration,
    ) -> Self {
        let hub = GrpcHub {
            handshake_timeout,
            ..GrpcHub::default()
        };
        hub.set_listen_addr_tcp("127.0.0.1:0".parse().unwrap());
        hub.auth_layer
            .set(InternalAuthGrpcLayer::disabled())
            .unwrap();
        assert!(
            hub.server_tls
                .set(Arc::new(ServerTls::new(server, client_auth).unwrap()))
                .is_ok()
        );
        let hub = Arc::new(hub);
        let calls = Arc::new(AtomicUsize::new(0));
        let echo = Echo(Arc::clone(&calls));
        let data = GrpcInstallerData {
            gears: vec![GearInstallers {
                gear_name: "echo".to_owned(),
                installers: vec![toolkit::contracts::RegisterGrpcServiceFn {
                    service_name: ECHO,
                    register: Box::new(move |routes| {
                        routes.add_service(echo.clone());
                    }),
                }],
            }],
            more_batches: false,
        };
        let cancel = CancellationToken::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = {
            let hub = Arc::clone(&hub);
            let cancel = cancel.clone();
            tokio::spawn(async move {
                hub.run_with_installers(data, cancel, ReadySignal::from_sender(tx))
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("ready")
            .expect("ready channel");
        let endpoint = hub.bound_endpoint().expect("bound endpoint");
        Self {
            endpoint,
            calls,
            cancel,
            task,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.endpoint
            .strip_prefix("https://")
            .expect("an https endpoint")
            .parse()
            .unwrap()
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.task.await.unwrap().unwrap();
    }
}

/// A channel of the contract gRPC client (`toolkit_contract::grpc`) with
/// `bundle`, as a wired `#[grpc_contract]` client builds it.
fn contract_channel(endpoint: &str, bundle: Arc<TlsBundle>) -> tonic::transport::Channel {
    let config = toolkit_contract::runtime::config::ClientConfig::new(endpoint)
        .with_require_tls(true)
        .with_tls_bundle(bundle);
    toolkit_contract::grpc::lazy_channel(&config).unwrap()
}

async fn echo(channel: tonic::transport::Channel) -> Result<String, tonic::Status> {
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready()
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let path = http::uri::PathAndQuery::from_static("/grpc_hub.test.Echo/Call");
    let reply = grpc
        .unary(tonic::Request::new(Vec::new()), path, RawBytes)
        .await?;
    Ok(String::from_utf8(reply.into_inner()).unwrap())
}

// --- End to end ---------------------------------------------------------------

/// The contract gRPC client reaches a `client_auth: required` hub over TLS
/// with its bundle; the service sees the verified client certificate, and
/// the endpoints the hub writes are `https`.
#[tokio::test]
async fn contract_client_calls_a_required_hub_with_its_bundle() {
    let pki = Pki::new("installation");
    let hub = TlsHub::start(pki.server_bundle(), ClientAuth::Required).await;
    assert!(
        hub.endpoint.starts_with("https://127.0.0.1:"),
        "{}",
        hub.endpoint
    );

    let reply = echo(contract_channel(&hub.endpoint, pki.client_bundle()))
        .await
        .unwrap();
    assert_eq!(reply, "peer:1");
    hub.stop().await;
}

/// `required` refuses a client without a certificate and one whose
/// certificate another CA issued, during the handshake: the service never
/// runs.
#[tokio::test]
async fn required_refuses_no_certificate_and_a_foreign_ca() {
    let pki = Pki::new("installation");
    let foreign = Pki::new("foreign");
    let hub = TlsHub::start(pki.server_bundle(), ClientAuth::Required).await;

    for bundle in [
        pki.anonymous_bundle(),
        foreign_client_bundle(&foreign, &pki),
    ] {
        let name = bundle.name().to_owned();
        assert!(
            echo(contract_channel(&hub.endpoint, bundle)).await.is_err(),
            "{name} must be refused"
        );
    }
    assert_eq!(
        hub.calls.load(Ordering::SeqCst),
        0,
        "no gRPC byte was served"
    );
    hub.stop().await;
}

/// `optional` accepts a client without a certificate and one with a
/// certificate of the installation CA; only the latter is identified.
#[tokio::test]
async fn optional_accepts_both() {
    let pki = Pki::new("installation");
    let hub = TlsHub::start(pki.server_bundle(), ClientAuth::Optional).await;

    let anonymous = echo(contract_channel(&hub.endpoint, pki.anonymous_bundle()))
        .await
        .unwrap();
    assert_eq!(anonymous, "anon");
    let identified = echo(contract_channel(&hub.endpoint, pki.client_bundle()))
        .await
        .unwrap();
    assert_eq!(identified, "peer:1");
    hub.stop().await;
}

/// A plaintext (h2c) client gets no answer from the TLS listener.
#[tokio::test]
async fn a_plaintext_client_is_not_served() {
    let pki = Pki::new("installation");
    let hub = TlsHub::start(pki.server_bundle(), ClientAuth::None).await;
    let plain = format!("http://{}", hub.addr());
    let config =
        toolkit_contract::runtime::config::ClientConfig::new(&plain).with_require_tls(false);
    let channel = toolkit_contract::grpc::lazy_channel(&config).unwrap();
    assert!(echo(channel).await.is_err());
    assert_eq!(hub.calls.load(Ordering::SeqCst), 0);
    hub.stop().await;
}

// --- Handshake failures --------------------------------------------------------

/// A raw TLS client config: trusts `ca`, presents `identity` when given,
/// offers ALPN `h2`.
fn raw_client(bundle: &TlsBundle) -> tokio_rustls::TlsConnector {
    let material = bundle.current();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(bundle.provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(Arc::clone(material.trust().unwrap()));
    let mut config = match material.identity() {
        Some(key) => builder.with_client_cert_resolver(Arc::new(ClientIdentity(Arc::clone(key)))),
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"h2".to_vec()];
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

/// Presents one fixed client identity.
#[derive(Debug)]
struct ClientIdentity(Arc<CertifiedKey>);

impl rustls::client::ResolvesClientCert for ClientIdentity {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[rustls::SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// The handshake of one connection from `client` to a listener with `tls`,
/// as the accept loop runs it.
async fn server_handshake(
    tls: &ServerTls,
    client: impl FnOnce(TcpStream) -> tokio::task::JoinHandle<()>,
) -> Result<TlsStream<TcpStream>, (HandshakeFailure, io::Error)> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client_task = client(TcpStream::connect(addr).await.unwrap());
    let (stream, _) = listener.accept().await.unwrap();
    let outcome = handshake(stream, tls).await;
    client_task.abort();
    outcome
}

fn tls_client(
    connector: tokio_rustls::TlsConnector,
) -> impl FnOnce(TcpStream) -> tokio::task::JoinHandle<()> {
    move |tcp| {
        tokio::spawn(async move {
            let name = ServerName::try_from("localhost").unwrap();
            if let Ok(mut stream) = connector.connect(name, tcp).await {
                let mut buf = [0u8; 1];
                drop(stream.read(&mut buf).await);
            }
        })
    }
}

/// The reason of each refused handshake, as the audit event and the metric
/// report it.
#[tokio::test]
async fn handshake_failures_are_classified() {
    let pki = Pki::new("installation");
    let foreign = Pki::new("foreign");
    let required = ServerTls::new(pki.server_bundle(), ClientAuth::Required).unwrap();

    let no_cert = server_handshake(&required, tls_client(raw_client(&pki.anonymous_bundle())))
        .await
        .unwrap_err();
    assert_eq!(no_cert.0, HandshakeFailure::NoClientCertificate);

    let foreign_cert = server_handshake(
        &required,
        tls_client(raw_client(&foreign_client_bundle(&foreign, &pki))),
    )
    .await
    .unwrap_err();
    assert_eq!(foreign_cert.0, HandshakeFailure::UntrustedClientCertificate);

    let plaintext = server_handshake(&required, |mut tcp| {
        tokio::spawn(async move {
            // The HTTP/2 connection preface of an h2c client.
            drop(tcp.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await);
            let mut buf = [0u8; 1];
            drop(tcp.read(&mut buf).await);
        })
    })
    .await
    .unwrap_err();
    assert_eq!(plaintext.0, HandshakeFailure::NotTls);

    let closed = server_handshake(&required, |tcp| tokio::spawn(async move { drop(tcp) }))
        .await
        .unwrap_err();
    assert_eq!(closed.0, HandshakeFailure::ClosedBeforeHello);
    assert!(!closed.0.is_audited());

    let ok = server_handshake(&required, tls_client(raw_client(&pki.client_bundle())))
        .await
        .unwrap();
    assert_eq!(ok.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
}

/// The audit event of a refused handshake is rate limited per reason and
/// window.
#[test]
fn audit_events_are_rate_limited() {
    let audit = HandshakeAudit::new(LISTENER, "127.0.0.1:1".parse().unwrap(), "b".to_owned());
    let start = Instant::now();
    let flood = HandshakeFailure::NotTls;
    for _ in 0..AUDIT_EVENTS_PER_WINDOW {
        assert_eq!(audit.admit(flood, start), Some(0));
    }
    assert_eq!(audit.admit(flood, start), None);
    assert_eq!(audit.admit(flood, start), None);
    // A flood of one reason does not hide another.
    assert_eq!(
        audit.admit(HandshakeFailure::UntrustedClientCertificate, start),
        Some(0)
    );
    assert_eq!(audit.admit(flood, start + AUDIT_WINDOW), Some(2));
}

// --- Rotation and the handshake timeout ----------------------------------------

/// The server leaf a fresh raw TLS connection to `addr` sees.
async fn served_leaf(addr: SocketAddr, client: &TlsBundle) -> Vec<u8> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let stream = raw_client(client)
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    stream.get_ref().1.peer_certificates().unwrap()[0].to_vec()
}

/// Rewriting the bundle files and reloading makes new connections see the
/// new leaf (serial 2); a channel opened before keeps working.
#[tokio::test]
async fn rotation_reaches_new_connections_and_keeps_open_ones() {
    let pki = Pki::new("installation");
    let server = pki.server_bundle();
    let client = pki.client_bundle();
    let hub = TlsHub::start(Arc::clone(&server), ClientAuth::Required).await;
    let old_leaf = served_leaf(hub.addr(), &client).await;

    let open = contract_channel(&hub.endpoint, Arc::clone(&client));
    assert_eq!(echo(open.clone()).await.unwrap(), "peer:1");

    let new_leaf = pki.write_leaf("server", &["localhost", "127.0.0.1"], 2);
    assert!(matches!(
        server.reload_if_changed(SystemTime::now()),
        ReloadOutcome::Reloaded { generation: 2 }
    ));
    let seen = served_leaf(hub.addr(), &client).await;
    assert_ne!(seen, old_leaf);
    assert_eq!(seen, new_leaf, "a new connection gets the serial-2 leaf");
    assert_eq!(
        echo(open).await.unwrap(),
        "peer:1",
        "the open channel keeps working"
    );
    hub.stop().await;
}

/// A client that never sends its `ClientHello` holds only its own task: a
/// full TLS call goes through meanwhile, and the stalled connection is closed
/// once the handshake timeout passes.
#[tokio::test]
async fn a_stalled_handshake_does_not_block_accepts() {
    let pki = Pki::new("installation");
    let timeout = Duration::from_millis(500);
    let hub = TlsHub::start_with_timeout(pki.server_bundle(), ClientAuth::Required, timeout).await;

    let mut stalled = TcpStream::connect(hub.addr()).await.unwrap();
    let started = Instant::now();
    let reply = echo(contract_channel(&hub.endpoint, pki.client_bundle()))
        .await
        .unwrap();
    assert_eq!(reply, "peer:1");
    assert!(
        started.elapsed() < timeout,
        "the call waited for the stalled handshake"
    );

    let mut buf = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(5), stalled.read(&mut buf))
        .await
        .expect("the stalled connection is closed after the handshake timeout");
    assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
    assert!(started.elapsed() >= timeout);
    hub.stop().await;
}

// --- Mode checks -----------------------------------------------------------------

fn facts<'a>(
    tcp: Option<&str>,
    tls: Option<&'a ServerTls>,
    advertise_host: Option<&'a str>,
) -> ListenerFacts<'a> {
    ListenerFacts {
        tcp: tcp.map(|addr| addr.parse().unwrap()),
        tls,
        advertise_host,
    }
}

#[test]
fn mode_checks() {
    use BetweenProcesses::{Mesh, Native, None as Plain};

    let pki = Pki::new("installation");
    let tls = ServerTls::new(pki.server_bundle(), ClientAuth::Required).unwrap();
    let tls = Some(&tls);
    let ok = |mode, facts: ListenerFacts<'_>| check_mode(mode, &facts).unwrap();
    let err =
        |mode, facts: ListenerFacts<'_>| format!("{:#}", check_mode(mode, &facts).unwrap_err());

    // `tls` needs a TCP listener in every mode.
    for mode in [Plain, Native, Mesh] {
        assert!(err(mode, facts(None, tls, None)).contains("TCP listen_addr only"));
        ok(mode, facts(None, None, None));
    }
    // `none`: anything goes.
    ok(
        Plain,
        facts(Some("0.0.0.0:50051"), None, Some("hub.example")),
    );
    ok(Plain, facts(Some("0.0.0.0:50051"), tls, None));
    // `mesh`: no TLS on the listener.
    assert!(err(Mesh, facts(Some("0.0.0.0:50051"), tls, Some("localhost"))).contains("mesh"));
    ok(
        Mesh,
        facts(Some("0.0.0.0:50051"), None, Some("hub.example")),
    );
    // `native`, non-loopback bind: TLS and an advertise host on the SANs.
    for bind in ["0.0.0.0:50051", "[::]:50051", "10.0.0.5:50051"] {
        assert!(
            err(Native, facts(Some(bind), None, Some("localhost"))).contains("set grpc-hub tls")
        );
        assert!(err(Native, facts(Some(bind), tls, None)).contains("set advertise_addr"));
        assert!(
            err(Native, facts(Some(bind), tls, Some("hub.example")))
                .contains("subject alternative name")
        );
        ok(Native, facts(Some(bind), tls, Some("localhost")));
        ok(Native, facts(Some(bind), tls, Some("127.0.0.1")));
    }
    // `native`, loopback bind: exempt, unless it advertises a host in
    // plaintext.
    ok(Native, facts(Some("127.0.0.1:50051"), None, None));
    ok(
        Native,
        facts(Some("127.0.0.1:50051"), None, Some("127.0.0.1")),
    );
    assert!(
        err(
            Native,
            facts(Some("127.0.0.1:50051"), None, Some("localhost"))
        )
        .contains("plaintext endpoint")
    );
    ok(Native, facts(Some("127.0.0.1:50051"), tls, None));
    ok(Native, facts(Some("[::1]:50051"), tls, Some("localhost")));
}

#[test]
fn server_tls_needs_an_identity_and_a_ca_for_client_auth() {
    let pki = Pki::new("installation");
    let anonymous = pki.anonymous_bundle();
    assert!(
        format!(
            "{:#}",
            ServerTls::new(anonymous, ClientAuth::None).unwrap_err()
        )
        .contains("server identity")
    );
    pki.write_leaf("noca", &["localhost"], 3);
    let spec = TlsBundleSpec::new(Some(pki.path("noca.crt")), Some(pki.path("noca.key")), None);
    let without_ca = TlsBundle::load("noca", spec).unwrap();
    assert!(ServerTls::new(Arc::clone(&without_ca), ClientAuth::None).is_ok());
    for client_auth in [ClientAuth::Optional, ClientAuth::Required] {
        assert!(
            format!(
                "{:#}",
                ServerTls::new(Arc::clone(&without_ca), client_auth).unwrap_err()
            )
            .contains("has none")
        );
    }
}

#[test]
fn listener_tls_config_shape() {
    let cfg: ListenerTlsConfig = serde_json::from_value(serde_json::json!({
        "bundle": "internal", "client_auth": "required"
    }))
    .unwrap();
    assert_eq!(cfg.client_auth, ClientAuth::Required);
    let cfg: ListenerTlsConfig =
        serde_json::from_value(serde_json::json!({ "bundle": "internal" })).unwrap();
    assert_eq!(cfg.client_auth, ClientAuth::None);
    assert!(
        serde_json::from_value::<ListenerTlsConfig>(serde_json::json!({
            "bundle": "internal", "clientauth": "required"
        }))
        .is_err()
    );
}
