//! TLS on grpc-hub's TCP listener: client authentication, ALPN, the contract
//! gRPC client, a Profile 2 child and directory registration end to end,
//! rotation, the handshake timeout, the mode checks. The shared machinery
//! (config builds per generation, failure reasons, audit rate limit, the
//! handshake cap) is tested with `ToolKit`'s TLS listener and
//! `toolkit_security::tls::ServerTls`.

use std::convert::Infallible;
use std::future::{Ready, ready};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, SystemTime};

use cf_system_sdks::directory::{
    DIRECTORY_SERVICE_NAME, DeregisterInstanceRequest, DirectoryClient as _, DirectoryGrpcClient,
    DirectoryService, DirectoryServiceServer, HeartbeatRequest, ListAllInstancesRequest,
    ListAllInstancesResponse, ListInstancesRequest, ListInstancesResponse, ProtoRegistrationLease,
    RegisterInstanceInfo, RegisterInstanceRequest, RegisterInstanceResponse,
    ResolveGrpcServiceRequest, ResolveGrpcServiceResponse, ResolveRestServiceRequest,
    ResolveRestServiceResponse,
};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, SerialNumber};
use rustls::pki_types::ServerName;
use rustls::sign::CertifiedKey;
use secrecy::SecretString;
use tokio::io::AsyncReadExt;
use tonic::body::Body;
use tonic::server::NamedService;
use toolkit::contract_support::runtime::tls::ClientTlsContext;
use toolkit::contracts::{GrpcHubCapability as _, RegisterGrpcServiceFn};
use toolkit::lifecycle::ReadySignal;
use toolkit::runtime::{GearInstallers, GrpcInstallerData};
use toolkit_security::tls::{ReloadOutcome, TlsBundle, TlsBundleSpec};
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
    pub fn client_bundle(&self) -> Arc<TlsBundle> {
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
            Some(peer) => format!("peer:{}", peer.chain().len()).into_bytes(),
            None => b"anon".to_vec(),
        };
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(RawBytes);
            Ok(grpc.unary(Reply(reply), req).await)
        })
    }
}

/// Installs [`Echo`], counting its calls in `calls`.
pub fn echo_installer(calls: &Arc<AtomicUsize>) -> RegisterGrpcServiceFn {
    let echo = Echo(Arc::clone(calls));
    RegisterGrpcServiceFn {
        service_name: ECHO,
        register: Box::new(move |routes| {
            routes.add_service(echo.clone());
        }),
    }
}

/// A `DirectoryService` that grants every registration a lease of the caller's
/// session and refuses any other call; counts all of its calls.
#[derive(Clone)]
struct AcceptingDirectory(Arc<AtomicUsize>);

impl AcceptingDirectory {
    /// Counts a call this test does not expect and refuses it.
    fn refuse<T>(&self) -> Result<tonic::Response<T>, tonic::Status> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(tonic::Status::unimplemented("only registration is served"))
    }
}

#[tonic::async_trait]
impl DirectoryService for AcceptingDirectory {
    async fn register_instance(
        &self,
        request: tonic::Request<RegisterInstanceRequest>,
    ) -> Result<tonic::Response<RegisterInstanceResponse>, tonic::Status> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let session_id = request.into_inner().session_id;
        Ok(tonic::Response::new(RegisterInstanceResponse {
            lease_ttl_ms: 30_000,
            lease: Some(ProtoRegistrationLease {
                lease_id: session_id.clone(),
                session_id,
                generation: 1,
            }),
        }))
    }

    async fn deregister_instance(
        &self,
        _request: tonic::Request<DeregisterInstanceRequest>,
    ) -> Result<tonic::Response<()>, tonic::Status> {
        self.refuse()
    }

    async fn heartbeat(
        &self,
        _request: tonic::Request<HeartbeatRequest>,
    ) -> Result<tonic::Response<()>, tonic::Status> {
        self.refuse()
    }

    async fn resolve_grpc_service(
        &self,
        _request: tonic::Request<ResolveGrpcServiceRequest>,
    ) -> Result<tonic::Response<ResolveGrpcServiceResponse>, tonic::Status> {
        self.refuse()
    }

    async fn resolve_rest_service(
        &self,
        _request: tonic::Request<ResolveRestServiceRequest>,
    ) -> Result<tonic::Response<ResolveRestServiceResponse>, tonic::Status> {
        self.refuse()
    }

    async fn list_instances(
        &self,
        _request: tonic::Request<ListInstancesRequest>,
    ) -> Result<tonic::Response<ListInstancesResponse>, tonic::Status> {
        self.refuse()
    }

    async fn list_all_instances(
        &self,
        _request: tonic::Request<ListAllInstancesRequest>,
    ) -> Result<tonic::Response<ListAllInstancesResponse>, tonic::Status> {
        self.refuse()
    }
}

/// Installs [`AcceptingDirectory`], counting its calls in `calls`.
fn directory_installer(calls: &Arc<AtomicUsize>) -> RegisterGrpcServiceFn {
    let directory = AcceptingDirectory(Arc::clone(calls));
    RegisterGrpcServiceFn {
        service_name: DIRECTORY_SERVICE_NAME,
        register: Box::new(move |routes| {
            routes.add_service(DirectoryServiceServer::new(directory.clone()));
        }),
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
        Self::start_with(
            server,
            client_auth,
            toolkit::runtime::DEFAULT_HANDSHAKE_TIMEOUT,
            echo_installer,
        )
        .await
    }

    /// A hub that serves [`AcceptingDirectory`] instead of [`Echo`].
    async fn start_directory(server: Arc<TlsBundle>, client_auth: ClientAuth) -> Self {
        Self::start_with(
            server,
            client_auth,
            toolkit::runtime::DEFAULT_HANDSHAKE_TIMEOUT,
            directory_installer,
        )
        .await
    }

    async fn start_with(
        server: Arc<TlsBundle>,
        client_auth: ClientAuth,
        handshake_timeout: Duration,
        installer: fn(&Arc<AtomicUsize>) -> RegisterGrpcServiceFn,
    ) -> Self {
        let hub = GrpcHub {
            handshake_timeout,
            ..GrpcHub::default()
        };
        Self::serve(hub, server, client_auth, installer).await
    }

    /// Serves `hub` with `server` as its TLS bundle.
    async fn serve(
        hub: GrpcHub,
        server: Arc<TlsBundle>,
        client_auth: ClientAuth,
        installer: fn(&Arc<AtomicUsize>) -> RegisterGrpcServiceFn,
    ) -> Self {
        let listen = "127.0.0.1:0".parse().unwrap();
        Self::serve_at(listen, hub, server, client_auth, installer).await
    }

    async fn serve_at(
        listen: SocketAddr,
        hub: GrpcHub,
        server: Arc<TlsBundle>,
        client_auth: ClientAuth,
        installer: fn(&Arc<AtomicUsize>) -> RegisterGrpcServiceFn,
    ) -> Self {
        hub.set_listen_addr_tcp(listen);
        hub.auth_layer
            .set(InternalAuthGrpcLayer::disabled())
            .unwrap();
        assert!(
            hub.server_tls
                .set(Arc::new(server_tls(server, client_auth).unwrap()))
                .is_ok()
        );
        let hub = Arc::new(hub);
        let calls = Arc::new(AtomicUsize::new(0));
        let data = GrpcInstallerData {
            gears: vec![GearInstallers {
                gear_name: "test".to_owned(),
                installers: vec![installer(&calls)],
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
pub fn contract_channel(endpoint: &str, bundle: Arc<TlsBundle>) -> tonic::transport::Channel {
    let config = toolkit_contract::runtime::config::ClientConfig::new(endpoint)
        .with_require_tls(true)
        .with_tls_bundle(bundle);
    toolkit_contract::grpc::lazy_channel(&config).unwrap()
}

async fn echo(channel: tonic::transport::Channel) -> Result<String, tonic::Status> {
    echo_with_token(channel, None).await
}

/// [`echo`] with `token` as the platform token of the call.
pub async fn echo_with_token(
    channel: tonic::transport::Channel,
    token: Option<&str>,
) -> Result<String, tonic::Status> {
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready()
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let path = http::uri::PathAndQuery::from_static("/grpc_hub.test.Echo/Call");
    let mut request = tonic::Request::new(Vec::new());
    if let Some(token) = token {
        toolkit_transport_grpc::attach_internal_token_grpc(
            request.metadata_mut(),
            &SecretString::from(token),
        )?;
    }
    let reply = grpc.unary(request, path, RawBytes).await?;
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

/// `optional` does not mean unverified: a certificate another CA issued is
/// refused during the handshake (the server answers with a TLS alert), not
/// downgraded to an anonymous connection.
#[tokio::test]
async fn optional_refuses_a_foreign_ca() {
    let pki = Pki::new("installation");
    let foreign = Pki::new("foreign");
    let intruder = foreign_client_bundle(&foreign, &pki);
    let hub = TlsHub::start(pki.server_bundle(), ClientAuth::Optional).await;

    // In TLS 1.3 the client finishes first, so the refusal can surface from
    // the first read instead of from `connect`.
    let tcp = TcpStream::connect(hub.addr()).await.unwrap();
    let localhost = ServerName::try_from("localhost").unwrap();
    let refused = match raw_client(&intruder).connect(localhost, tcp).await {
        Ok(mut stream) => stream.read_u8().await.unwrap_err(),
        Err(err) => err,
    };
    let alert = refused
        .get_ref()
        .and_then(|err| err.downcast_ref::<rustls::Error>());
    assert!(
        matches!(alert, Some(rustls::Error::AlertReceived(_))),
        "{refused:?}"
    );

    assert!(
        echo(contract_channel(&hub.endpoint, intruder))
            .await
            .is_err()
    );
    assert_eq!(
        hub.calls.load(Ordering::SeqCst),
        0,
        "no gRPC byte was served"
    );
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

/// A raw TLS client: trusts the bundle's `ca`, presents its identity when it
/// has one, offers ALPN `h2`.
fn raw_client(bundle: &TlsBundle) -> tokio_rustls::TlsConnector {
    raw_client_with_alpn(bundle, vec![b"h2".to_vec()])
}

/// [`raw_client`] offering the ALPN protocols `alpn`.
fn raw_client_with_alpn(bundle: &TlsBundle, alpn: Vec<Vec<u8>>) -> tokio_rustls::TlsConnector {
    let material = bundle.current();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(bundle.provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(Arc::clone(material.trust().unwrap()));
    let mut config = match material.identity() {
        Some(key) => builder.with_client_cert_resolver(Arc::new(ClientIdentity(Arc::clone(key)))),
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = alpn;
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

/// grpc-hub offers ALPN `h2` only: a client that offers only other
/// protocols is refused during the handshake (`protocol_mismatch`), one
/// that offers `h2` among others gets `h2`.
#[tokio::test]
async fn a_client_without_h2_alpn_is_refused() {
    let pki = Pki::new("installation");
    let client = pki.client_bundle();
    let hub = TlsHub::start(pki.server_bundle(), ClientAuth::Required).await;
    let localhost = || ServerName::try_from("localhost").unwrap();

    let http1 = raw_client_with_alpn(&client, vec![b"http/1.1".to_vec()]);
    let tcp = TcpStream::connect(hub.addr()).await.unwrap();
    let refused = http1.connect(localhost(), tcp).await;
    assert!(refused.is_err(), "no common ALPN protocol");

    let both = raw_client_with_alpn(&client, vec![b"http/1.1".to_vec(), b"h2".to_vec()]);
    let tcp = TcpStream::connect(hub.addr()).await.unwrap();
    let stream = both.connect(localhost(), tcp).await.unwrap();
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
    assert_eq!(hub.calls.load(Ordering::SeqCst), 0);
    hub.stop().await;
}

/// The TLS settings of a `native` process whose `tls.client.bundle` is
/// `bundle`.
fn native_process(bundle: Arc<TlsBundle>) -> ClientTlsContext {
    ClientTlsContext::new(
        BetweenProcesses::Native,
        std::collections::BTreeMap::from([("internal".to_owned(), bundle)]),
        Some("internal"),
    )
    .unwrap()
}

/// The channel of `process`'s directory client to `endpoint`, built as the
/// out-of-process bootstrap builds it.
fn directory_channel(endpoint: &str, process: &ClientTlsContext) -> tonic::transport::Channel {
    let connector = process
        .directory_connector(endpoint)
        .unwrap()
        .expect("an https endpoint gets the TLS connector");
    toolkit_transport_grpc::client::connect_lazy_with_connector(
        endpoint.to_owned(),
        &toolkit_transport_grpc::client::GrpcClientConfig::new("directory"),
        connector,
    )
    .unwrap()
}

/// A worker registers in the directory through a `required` hub only with a
/// certificate of the installation CA: without one, or with one of another
/// CA, the registration fails and the `DirectoryService` never sees it.
#[tokio::test]
async fn directory_registration_needs_a_certificate_of_the_installation_ca() {
    let pki = Pki::new("installation");
    let foreign = Pki::new("foreign");
    let hub = TlsHub::start_directory(pki.server_bundle(), ClientAuth::Required).await;
    let register = async |bundle: Arc<TlsBundle>| {
        let channel = directory_channel(&hub.endpoint, &native_process(bundle));
        DirectoryGrpcClient::from_channel(channel)
            .register_instance(RegisterInstanceInfo::new("worker", "worker-1"))
            .await
    };

    for bundle in [
        pki.anonymous_bundle(),
        foreign_client_bundle(&foreign, &pki),
    ] {
        let name = bundle.name().to_owned();
        assert!(register(bundle).await.is_err(), "{name} must be refused");
    }
    assert_eq!(
        hub.calls.load(Ordering::SeqCst),
        0,
        "no registration reached the directory"
    );

    register(pki.client_bundle())
        .await
        .expect("a worker with an installation certificate registers");
    assert_eq!(hub.calls.load(Ordering::SeqCst), 1);
    hub.stop().await;
}

/// A Profile 2 child dials the bound endpoint its host hands it
/// (`TOOLKIT_DIRECTORY_ENDPOINT`, from `GrpcHubCapability::bound_endpoint`)
/// with its own process TLS: `tls.between_processes: native` and its own
/// `tls.client.bundle`, through the directory client's connector
/// (`ClientTlsContext::directory_connector`). The hub sees the child's
/// certificate.
#[tokio::test]
async fn a_profile_2_child_reaches_the_tls_hub_with_its_own_bundle() {
    let pki = Pki::new("installation");
    let hub = TlsHub::start(pki.server_bundle(), ClientAuth::Required).await;
    let child_endpoint = hub.endpoint.clone();
    assert!(
        child_endpoint.starts_with("https://127.0.0.1:"),
        "{child_endpoint}"
    );

    let child = native_process(pki.client_bundle());
    let channel = directory_channel(&child_endpoint, &child);
    assert_eq!(echo(channel).await.unwrap(), "peer:1");

    // Without the hub's TLS the same child refuses the plaintext endpoint
    // before dialling: `localhost` by name is not exempt.
    let plaintext = child_endpoint.replace("https://127.0.0.1", "http://localhost");
    assert!(child.directory_connector(&plaintext).is_err());
    hub.stop().await;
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

/// The warnings logged on this thread while the subscriber is installed, one
/// line of fields per event.
#[derive(Clone, Default)]
struct Warnings(Arc<parking_lot::Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(Vec<String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{field}={value:?}"));
            }
        }
        let mut fields = Fields(Vec::new());
        event.record(&mut fields);
        self.0.lock().push(fields.0.join(" "));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// The host of `advertise_addr` is compared with each reloaded leaf: one that
/// no longer names it is logged, once, and served all the same.
#[tokio::test]
async fn a_reloaded_leaf_without_the_advertise_host_warns() {
    const WARNING: &str = "has no SAN for the advertised host";

    let logged = Warnings::default();
    let _guard = tracing::subscriber::set_default(logged.clone());
    let pki = Pki::new("installation");
    let server = pki.server_bundle();
    let client = pki.client_bundle();
    let hub = GrpcHub::default();
    hub.advertise_addr
        .set(("localhost".to_owned(), None))
        .unwrap();
    let hub = TlsHub::serve(
        hub,
        Arc::clone(&server),
        ClientAuth::Required,
        echo_installer,
    )
    .await;
    let port = hub.endpoint.strip_prefix("https://localhost:").unwrap();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let leaf_in_use = async || {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("127.0.0.1").unwrap();
        let stream = raw_client(&client).connect(name, tcp).await.unwrap();
        stream.get_ref().1.peer_certificates().unwrap()[0].to_vec()
    };
    let warnings = || -> Vec<String> {
        let logged = logged.0.lock();
        logged
            .iter()
            .filter(|line| line.contains(WARNING))
            .cloned()
            .collect()
    };

    let renewed = pki.write_leaf("server", &["localhost", "127.0.0.1"], 2);
    server.reload_if_changed(SystemTime::now());
    assert_eq!(leaf_in_use().await, renewed);
    assert!(warnings().is_empty(), "{:?}", warnings());

    let without_host = pki.write_leaf("server", &["127.0.0.1"], 3);
    server.reload_if_changed(SystemTime::now());
    for _ in 0..2 {
        assert_eq!(leaf_in_use().await, without_host, "the new leaf is served");
    }
    let warnings = warnings();
    assert_eq!(warnings.len(), 1, "once per reload: {warnings:?}");
    assert!(warnings[0].contains("localhost"), "{warnings:?}");
    assert!(warnings[0].contains("grpc_hub"), "{warnings:?}");
    hub.stop().await;
}

/// A client that never sends its `ClientHello` holds only its own task: a
/// full TLS call goes through meanwhile, and the stalled connection is closed
/// once the handshake timeout passes.
#[tokio::test]
async fn a_stalled_handshake_does_not_block_accepts() {
    let pki = Pki::new("installation");
    let timeout = Duration::from_secs(3);
    let hub = TlsHub::start_with(
        pki.server_bundle(),
        ClientAuth::Required,
        timeout,
        echo_installer,
    )
    .await;

    let started = Instant::now();
    let mut stalled = TcpStream::connect(hub.addr()).await.unwrap();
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

/// ADR-0013 "Failure behaviour": one peer address holds at most a quarter of
/// the listener's pending connections, so connections from `::1` that never
/// send a TLS byte do not lock out a client on another address.
#[tokio::test]
async fn idle_connections_of_one_peer_do_not_starve_a_client() {
    // The listener's limit of pending connections: low, so that the flood
    // stays within the descriptor limit of a default shell.
    const PENDING: usize = 32;

    // `[::]` accepts no IPv4 connection there.
    if cfg!(windows) {
        return;
    }
    let pki = Pki::new("installation");
    let hub = GrpcHub {
        max_handshakes: PENDING,
        ..GrpcHub::default()
    };
    let hub = TlsHub::serve_at(
        "[::]:0".parse().unwrap(),
        hub,
        pki.server_bundle(),
        ClientAuth::Required,
        echo_installer,
    )
    .await;
    let port = hub.addr().port();
    let endpoint = format!("https://127.0.0.1:{port}");
    let client = pki.client_bundle();
    // A new channel each time, so each call needs a new handshake.
    let call = async |when: &str| match echo(contract_channel(&endpoint, Arc::clone(&client))).await
    {
        Ok(reply) => assert_eq!(reply, "peer:1", "{when}"),
        Err(status) => panic!("{when}: the client was refused: {status:?}"),
    };
    call("before the flood").await;

    let mut idle = Vec::with_capacity(PENDING);
    for _ in 0..PENDING {
        idle.push(TcpStream::connect(("::1", port)).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    call("during the flood").await;

    drop(idle);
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

/// grpc-hub's listener rules match the `oop_http` listener's
/// (`check_listener` in `toolkit::bootstrap::tls`).
#[test]
fn mode_checks() {
    use BetweenProcesses::{Mesh, Native, None as Plain};

    let pki = Pki::new("installation");
    let tls = server_tls(pki.server_bundle(), ClientAuth::Required).unwrap();
    let tls = Some(&tls);
    let ok = |mode, facts: ListenerFacts<'_>| check_mode(mode, &facts).unwrap();
    let err =
        |mode, facts: ListenerFacts<'_>| format!("{:#}", check_mode(mode, &facts).unwrap_err());

    // `tls` needs a TCP listener in every mode.
    for mode in [Plain, Native, Mesh] {
        assert!(err(mode, facts(None, tls, None)).contains("TCP listen_addr only"));
        ok(mode, facts(None, None, None));
    }
    // `none`: no mode rule; a SAN mismatch only warns.
    ok(
        Plain,
        facts(Some("0.0.0.0:50051"), None, Some("hub.example")),
    );
    ok(Plain, facts(Some("0.0.0.0:50051"), tls, None));
    ok(
        Plain,
        facts(Some("0.0.0.0:50051"), tls, Some("hub.example")),
    );
    // `mesh`: no TLS on a listener that is not loopback; on loopback it is
    // exempt.
    assert!(err(Mesh, facts(Some("0.0.0.0:50051"), tls, Some("localhost"))).contains("mesh"));
    ok(Mesh, facts(Some("127.0.0.1:50051"), tls, None));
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
            err(Native, facts(Some(bind), tls, Some("hub.example"))).contains("matches no SAN")
        );
        ok(Native, facts(Some(bind), tls, Some("localhost")));
        ok(Native, facts(Some(bind), tls, Some("127.0.0.1")));
    }
    // `native`, loopback bind: exempt, unless it advertises a host in
    // plaintext; a SAN mismatch only warns there.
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
    ok(
        Native,
        facts(Some("127.0.0.1:50051"), tls, Some("hub.example")),
    );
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
