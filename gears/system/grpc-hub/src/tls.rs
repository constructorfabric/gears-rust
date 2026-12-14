//! TLS on grpc-hub's TCP listener (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`).
//!
//! `grpc-hub.config.tls` has the shape of every inter-process listener's
//! `tls` block (`oop_http.tls`, api-gateway's `internal_tls`): a bundle name
//! from `tls.bundles` and `client_auth: none | optional | required`.
//!
//! [`TlsIncoming`] accepts TCP connections in a background task and runs each
//! TLS handshake in its own task under a timeout, so a client that never
//! finishes its handshake holds only its own task; at most
//! [`DEFAULT_MAX_HANDSHAKES`] run at once, and a connection beyond that is
//! closed at once (`overloaded`). Completed connections go
//! to tonic's server as [`HubTlsStream`]s, whose [`Connected`] info carries
//! the peer addresses and the client's verified certificate chain
//! ([`TlsConnectInfo`], a request extension; nothing authorizes on it).
//!
//! Each handshake takes the server config of the bundle's current
//! generation ([`ServerTls::config`]) once the `ClientHello` has arrived, so
//! a rotation applies to the next handshake and open connections keep theirs.
//! ALPN offers `h2` only. A failed handshake closes the connection, is
//! counted in `toolkit.tls.handshake.failures` (`listener`, `reason`) and
//! emits an audit event (target `toolkit::tls::audit`, event
//! `tls_handshake_failed`), rate-limited per reason.
//!
//! The config shape, the handshake failure reasons, the metric and the audit
//! event are those of `ToolKit`'s `oop_http` TLS listener (TLS-2 of #6470).
//! Until both are combined, this module carries its own copy of the
//! server-config builder ([`ServerTls`]) and the audit; once the shared ones
//! exist, only the tonic-specific parts ([`TlsIncoming`], [`HubTlsStream`],
//! [`check_mode`]) stay here.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier};
use rustls::sign::CertifiedKey;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::server::TlsStream;
use tokio_util::sync::{CancellationToken, DropGuard};
use tonic::transport::server::Connected;
use toolkit_security::tls::{BetweenProcesses, TlsBundle, TlsMaterial, TlsMinVersion};

/// The listener's name in audit events and metrics.
pub const LISTENER: &str = "grpc_hub";

/// How long a client has to complete its TLS handshake, from the TCP accept.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// At most this many handshakes run at once; a connection accepted beyond
/// that is closed at once, without a handshake (`overloaded`).
pub const DEFAULT_MAX_HANDSHAKES: usize = 1024;

/// At most this many audit events per reason in one [`AUDIT_WINDOW`]; the
/// rest are counted and reported with the next emitted event of that reason.
const AUDIT_EVENTS_PER_WINDOW: u32 = 10;

/// The rate-limit window of handshake audit events.
const AUDIT_WINDOW: Duration = Duration::from_secs(10);

/// Completed handshakes waiting for the server to take them.
const READY_QUEUE: usize = 64;

/// The audit target of handshake failures.
pub const HANDSHAKE_AUDIT_TARGET: &str = "toolkit::tls::audit";

/// Whether the listener asks for client certificates (`client_auth`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuth {
    /// Server TLS only; callers are anonymous at the TLS layer (default).
    #[default]
    None,
    /// A client certificate is verified against the bundle's `ca` when one is
    /// presented; a connection without one is accepted. For the rollout.
    Optional,
    /// A connection without a certificate that chains to the bundle's `ca` is
    /// refused during the handshake, before any gRPC byte is read.
    Required,
}

impl fmt::Display for ClientAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Optional => "optional",
            Self::Required => "required",
        })
    }
}

/// `grpc-hub.config.tls`.
///
/// ```yaml
/// tls:
///   bundle: internal          # a name from tls.bundles
///   client_auth: required     # none (default) | optional | required
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerTlsConfig {
    /// The bundle with the server identity and, for `client_auth`, the trust
    /// set for client certificates.
    pub bundle: String,
    /// Whether client certificates are asked for.
    #[serde(default)]
    pub client_auth: ClientAuth,
}

/// The server TLS of the listener, following a bundle: one
/// `rustls::ServerConfig` per bundle generation, built on the bundle's
/// provider (the process provider) with ALPN `h2`.
pub struct ServerTls {
    bundle: Arc<TlsBundle>,
    client_auth: ClientAuth,
    current: Mutex<Current>,
}

/// The config in use and the generation it was built from.
struct Current {
    generation: u64,
    config: Arc<rustls::ServerConfig>,
    /// A newer generation whose config could not be built: logged and
    /// counted once, retried on each new handshake.
    failed: Option<u64>,
}

impl fmt::Debug for ServerTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerTls")
            .field("bundle", &self.bundle.name())
            .field("client_auth", &self.client_auth)
            .finish_non_exhaustive()
    }
}

impl ServerTls {
    /// Server TLS from `bundle` with `client_auth`.
    ///
    /// # Errors
    /// The bundle has no identity, `client_auth` is `optional` or `required`
    /// and the bundle has no `ca`, or the provider cannot build a server
    /// config (including the FIPS checks when the provider is FIPS).
    pub fn new(bundle: Arc<TlsBundle>, client_auth: ClientAuth) -> anyhow::Result<Self> {
        if !bundle.has_identity() {
            anyhow::bail!(
                "TLS bundle `{}` has no `certificate` and `private_key`; a TLS listener needs a \
                 server identity",
                bundle.name()
            );
        }
        if client_auth != ClientAuth::None && !bundle.has_ca() {
            anyhow::bail!(
                "`client_auth: {client_auth}` verifies client certificates against the bundle's \
                 `ca`, and TLS bundle `{}` has none",
                bundle.name()
            );
        }
        let material = bundle.current();
        let config =
            build_server_config(&bundle, &material, client_auth).map_err(anyhow::Error::msg)?;
        let current = Mutex::new(Current {
            generation: material.generation(),
            config,
            failed: None,
        });
        Ok(Self {
            bundle,
            client_auth,
            current,
        })
    }

    /// The bundle this listener serves from.
    pub fn bundle(&self) -> &Arc<TlsBundle> {
        &self.bundle
    }

    /// The configured `client_auth`.
    pub fn client_auth(&self) -> ClientAuth {
        self.client_auth
    }

    /// Whether the config in use reports `fips()`.
    pub fn fips(&self) -> bool {
        self.config().fips()
    }

    /// The config for a new handshake: the one of the bundle's current
    /// generation, built on first use. A generation whose config cannot be
    /// built keeps the previous one; the failure is logged and counted on the
    /// bundle once per generation.
    pub fn config(&self) -> Arc<rustls::ServerConfig> {
        let material = self.bundle.current();
        let generation = material.generation();
        // Each field is replaced whole, so a poisoned lock still holds a
        // usable config.
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if current.generation != generation {
            match build_server_config(&self.bundle, &material, self.client_auth) {
                Ok(config) => {
                    current.config = config;
                    current.generation = generation;
                    current.failed = None;
                }
                Err(err) if current.failed != Some(generation) => {
                    current.failed = Some(generation);
                    self.bundle.record_failure();
                    tracing::error!(
                        bundle = self.bundle.name(),
                        generation,
                        error = %err,
                        "cannot build a TLS server config for the reloaded bundle; \
                         new handshakes keep the previous material"
                    );
                }
                Err(_) => {}
            }
        }
        Arc::clone(&current.config)
    }

    /// Whether the leaf certificate in use is valid for `host` as a client
    /// dialling `host` checks it (a DNS name, wildcards included, or an IP
    /// address, optionally in brackets).
    pub fn leaf_matches_host(&self, host: &str) -> bool {
        leaf_matches_host(&self.bundle.current(), host)
    }
}

/// Serves one fixed identity: the bundle snapshot the config was built from.
#[derive(Debug)]
struct FixedIdentity(Arc<CertifiedKey>);

impl ResolvesServerCert for FixedIdentity {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}

fn build_server_config(
    bundle: &TlsBundle,
    material: &TlsMaterial,
    client_auth: ClientAuth,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let fail = |reason: String| {
        format!(
            "TLS bundle `{}`: cannot build a TLS server config: {reason}",
            bundle.name()
        )
    };
    let identity = material
        .identity()
        .ok_or_else(|| fail("the bundle has no identity".to_owned()))?;
    let provider = Arc::clone(bundle.provider());
    let versions: &[&'static rustls::SupportedProtocolVersion] = match bundle.spec().min_version {
        TlsMinVersion::Tls12 => &[&rustls::version::TLS13, &rustls::version::TLS12],
        TlsMinVersion::Tls13 => &[&rustls::version::TLS13],
    };
    let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(versions)
        .map_err(|e| fail(format!("unsupported protocol versions: {e}")))?;
    let builder = match client_auth {
        ClientAuth::None => builder.with_no_client_auth(),
        ClientAuth::Optional | ClientAuth::Required => {
            let trust = material
                .trust()
                .ok_or_else(|| fail(format!("`client_auth: {client_auth}` needs a `ca`")))?;
            let verifier = WebPkiClientVerifier::builder_with_provider(
                Arc::clone(trust),
                Arc::clone(&provider),
            );
            let verifier = if client_auth == ClientAuth::Optional {
                verifier.allow_unauthenticated()
            } else {
                verifier
            };
            let verifier = verifier
                .build()
                .map_err(|e| fail(format!("cannot build the client certificate verifier: {e}")))?;
            builder.with_client_cert_verifier(verifier)
        }
    };
    let mut config = builder.with_cert_resolver(Arc::new(FixedIdentity(Arc::clone(identity))));
    config.alpn_protocols = vec![b"h2".to_vec()];
    // The server-side counterpart of the client hardening
    // (`cpt-toolkit-fips-fr-inbound-tls`, `cpt-toolkit-fips-fr-tls12-ems`):
    // with a FIPS provider, require the extended master secret and refuse a
    // config that does not report `fips()`.
    if provider.fips() {
        config.require_ems = true;
        if !config.fips() {
            return Err(fail(
                "the config does not report FIPS after enabling require_ems".to_owned(),
            ));
        }
    }
    Ok(Arc::new(config))
}

/// Whether the leaf of `material` is valid for `host`. `false` without an
/// identity or for a host that is neither a DNS name nor an IP address.
fn leaf_matches_host(material: &TlsMaterial, host: &str) -> bool {
    let Some(leaf) = material.identity().and_then(|key| key.cert.first()) else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let name = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ServerName::IpAddress(ip.into()),
        Err(_) => match ServerName::try_from(host) {
            Ok(name) => name,
            Err(_) => return false,
        },
    };
    rustls::server::ParsedCertificate::try_from(leaf)
        .is_ok_and(|cert| rustls::client::verify_server_name(&cert, &name).is_ok())
}

/// What the mode checks need to know about the listener.
#[derive(Debug, Clone, Copy)]
pub struct ListenerFacts<'a> {
    /// The TCP bind address; `None` for UDS, a named pipe or `none`.
    pub tcp: Option<SocketAddr>,
    /// The listener's server TLS, when `tls` is set.
    pub tls: Option<&'a ServerTls>,
    /// The host of `advertise_addr`, when set.
    pub advertise_host: Option<&'a str>,
}

/// The listener-side checks of `tls.between_processes` (ADR-0013 "Inter-process
/// protection mode", "TLS bundles", "Exemptions"), and the rule that `tls`
/// needs a TCP listener in every mode.
///
/// - every mode: `tls` with a UDS, named-pipe or `none` listener is an error
///   (local IPC is exempt, and nothing would serve it).
/// - `mesh`: `tls` is an error (no double encryption).
/// - `native`, TCP bound to `0.0.0.0`, `::` or a non-loopback IP: `tls` is
///   required, and so is an `advertise_addr` whose host matches a SAN of the
///   certificate, since the bound address is not what peers dial.
/// - `native`, loopback bind: exempt from `tls`; an `advertise_addr` with a
///   host that is not a loopback IP literal then needs `tls` (it would
///   advertise a non-loopback `http://` endpoint), and with `tls` an
///   `advertise_addr` host must match a SAN.
///
/// # Errors
/// The message names the rule and the setting.
pub fn check_mode(mode: BetweenProcesses, facts: &ListenerFacts<'_>) -> anyhow::Result<()> {
    let Some(addr) = facts.tcp else {
        if facts.tls.is_some() {
            anyhow::bail!(
                "grpc-hub tls applies to a TCP listen_addr only; a UDS, named-pipe or `none` \
                 listener is local and stays without TLS"
            );
        }
        return Ok(());
    };
    match mode {
        BetweenProcesses::None => Ok(()),
        BetweenProcesses::Mesh => {
            if facts.tls.is_some() {
                anyhow::bail!(
                    "grpc-hub tls contradicts `tls.between_processes: mesh`: the mesh encrypts \
                     inter-process traffic and the hub speaks plaintext to its local proxy"
                );
            }
            Ok(())
        }
        BetweenProcesses::Native => check_native(addr, facts),
    }
}

fn check_native(addr: SocketAddr, facts: &ListenerFacts<'_>) -> anyhow::Result<()> {
    let loopback = addr.ip().is_loopback();
    match (facts.tls, facts.advertise_host) {
        (None, _) if !loopback => anyhow::bail!(
            "grpc-hub listen_addr {addr} is not loopback and `tls.between_processes` is native: \
             set grpc-hub tls, or bind loopback, a UDS or a named pipe"
        ),
        (None, Some(host)) if !toolkit_security::tls::is_loopback_ip_literal(host) => {
            anyhow::bail!(
                "grpc-hub advertise_addr host `{host}` would advertise a plaintext endpoint that \
                 is not loopback under `tls.between_processes: native`: set grpc-hub tls"
            )
        }
        (Some(_), None) if !loopback => anyhow::bail!(
            "grpc-hub listen_addr {addr} is not loopback and `tls.between_processes` is native: \
             set advertise_addr to a host that the certificate names; the bound address is not \
             what peers dial"
        ),
        (Some(tls), Some(host)) if !tls.leaf_matches_host(host) => anyhow::bail!(
            "grpc-hub advertise_addr host `{host}` is not a subject alternative name of the \
             certificate of TLS bundle `{}`; peers that dial it would refuse the handshake",
            tls.bundle().name()
        ),
        _ => Ok(()),
    }
}

/// Why a TLS handshake failed: the `reason` of the audit event and the
/// metric. The strings are stable and shared with the `oop_http` listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandshakeFailure {
    /// The handshake did not complete within the handshake timeout.
    Timeout,
    /// The connection closed before a complete `ClientHello` arrived (TCP
    /// health checks and port scans). Counted, not audited.
    ClosedBeforeHello,
    /// The first bytes were not a TLS `ClientHello` (for example plaintext
    /// h2c sent to the TLS port).
    NotTls,
    /// `client_auth: required` and the client presented no certificate.
    NoClientCertificate,
    /// The client's certificate does not verify against the bundle's `ca`.
    UntrustedClientCertificate,
    /// The client refused the server's certificate.
    PeerRejectedServerCertificate,
    /// No common protocol version, cipher suite, signature scheme or ALPN
    /// protocol.
    ProtocolMismatch,
    /// The connection failed during the handshake (reset, EOF).
    ConnectionClosed,
    /// The cap on handshakes in flight was reached; the connection was
    /// closed without a handshake.
    Overloaded,
    /// Anything else.
    Other,
}

impl HandshakeFailure {
    /// The stable reason string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::ClosedBeforeHello => "closed_before_hello",
            Self::NotTls => "not_tls",
            Self::NoClientCertificate => "no_client_certificate",
            Self::UntrustedClientCertificate => "untrusted_client_certificate",
            Self::PeerRejectedServerCertificate => "peer_rejected_server_certificate",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::ConnectionClosed => "connection_closed",
            Self::Overloaded => "overloaded",
            Self::Other => "other",
        }
    }

    /// Whether the failure emits an audit event (every failure is counted).
    fn is_audited(self) -> bool {
        self != Self::ClosedBeforeHello
    }

    /// Classify an error of the first phase, reading the `ClientHello`.
    fn of_hello(err: &io::Error) -> Self {
        // An EOF or a reset before the `ClientHello` (load balancers often
        // close health checks with RST) is not a TLS handshake.
        if rustls_error(err).is_some() {
            Self::NotTls
        } else {
            Self::ClosedBeforeHello
        }
    }

    /// Classify an error of the second phase, after the `ClientHello`.
    fn of_handshake(err: &io::Error) -> Self {
        use rustls::{AlertDescription as A, Error as E};
        match rustls_error(err) {
            None => Self::ConnectionClosed,
            Some(E::NoCertificatesPresented) => Self::NoClientCertificate,
            Some(E::InvalidCertificate(_)) => Self::UntrustedClientCertificate,
            Some(E::AlertReceived(
                A::BadCertificate
                | A::UnsupportedCertificate
                | A::CertificateRevoked
                | A::CertificateExpired
                | A::CertificateUnknown
                | A::UnknownCA
                | A::AccessDenied
                | A::UnrecognisedName,
            )) => Self::PeerRejectedServerCertificate,
            Some(
                E::PeerIncompatible(_)
                | E::NoApplicationProtocol
                | E::AlertReceived(
                    A::ProtocolVersion
                    | A::HandshakeFailure
                    | A::InsufficientSecurity
                    | A::NoApplicationProtocol,
                ),
            ) => Self::ProtocolMismatch,
            Some(_) => Self::Other,
        }
    }
}

impl fmt::Display for HandshakeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn rustls_error(err: &io::Error) -> Option<&rustls::Error> {
    err.get_ref()?.downcast_ref::<rustls::Error>()
}

/// Connection information of a TLS connection, a request extension of every
/// request on it. The verified client certificate chain is kept for
/// ADR-0006's SPIFFE phase; nothing authorizes on it (ADR-0013 "Relation to
/// the auth planes").
#[derive(Debug, Clone)]
pub struct TlsConnectInfo {
    /// The local address of the connection.
    pub local_addr: Option<SocketAddr>,
    /// The peer's address.
    pub remote_addr: Option<SocketAddr>,
    /// The client's verified certificate chain, leaf first; `None` when it
    /// presented none.
    pub peer_certificates: Option<Arc<[CertificateDer<'static>]>>,
}

/// A TLS connection accepted by [`TlsIncoming`]: the local `Connected`
/// newtype tonic's server needs (tonic's TLS features stay off).
pub struct HubTlsStream {
    inner: TlsStream<TcpStream>,
    info: TlsConnectInfo,
}

impl HubTlsStream {
    fn new(inner: TlsStream<TcpStream>) -> Self {
        let (tcp, connection) = inner.get_ref();
        let info = TlsConnectInfo {
            local_addr: tcp.local_addr().ok(),
            remote_addr: tcp.peer_addr().ok(),
            peer_certificates: connection
                .peer_certificates()
                .filter(|chain| !chain.is_empty())
                .map(Into::into),
        };
        Self { inner, info }
    }
}

impl Connected for HubTlsStream {
    type ConnectInfo = TlsConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.info.clone()
    }
}

impl AsyncRead for HubTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for HubTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// The incoming stream of a TLS listener; see the module docs. Dropping it
/// stops the accept loop and the pending handshakes.
pub struct TlsIncoming {
    ready: mpsc::Receiver<HubTlsStream>,
    _stop: DropGuard,
}

impl TlsIncoming {
    /// Serve TLS on `tcp` with `tls`. Spawns the accept loop on the current
    /// runtime.
    ///
    /// # Errors
    /// The local address of `tcp` cannot be read.
    pub fn new(
        tcp: TcpListener,
        tls: Arc<ServerTls>,
        handshake_timeout: Duration,
    ) -> io::Result<Self> {
        let local_addr = tcp.local_addr()?;
        let (tx, ready) = mpsc::channel(READY_QUEUE);
        let stop = CancellationToken::new();
        let audit = Arc::new(HandshakeAudit::new(
            LISTENER,
            local_addr,
            tls.bundle().name().to_owned(),
        ));
        let permits = Arc::new(Semaphore::new(DEFAULT_MAX_HANDSHAKES));
        tokio::spawn(accept_loop(
            tcp,
            tls,
            audit,
            permits,
            handshake_timeout,
            tx,
            stop.clone(),
        ));
        Ok(Self {
            ready,
            _stop: stop.drop_guard(),
        })
    }
}

impl tokio_stream::Stream for TlsIncoming {
    type Item = io::Result<HubTlsStream>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // The accept loop only stops when this stream is dropped, so the
        // channel does not close while it is polled.
        self.ready.poll_recv(cx).map(|next| next.map(Ok))
    }
}

async fn accept_loop(
    tcp: TcpListener,
    tls: Arc<ServerTls>,
    audit: Arc<HandshakeAudit>,
    permits: Arc<Semaphore>,
    handshake_timeout: Duration,
    ready: mpsc::Sender<HubTlsStream>,
    stop: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            () = stop.cancelled() => return,
            accepted = tcp.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(err) => {
                handle_accept_error(&err).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            // Too many handshakes in flight: close at once rather than queue.
            drop(stream);
            audit.failed(peer, HandshakeFailure::Overloaded, None);
            continue;
        };
        // As tonic's `TcpIncoming` does for the plaintext listener.
        if let Err(err) = stream.set_nodelay(true) {
            tracing::debug!(error = %err, "cannot set TCP_NODELAY on an accepted connection");
        }
        let tls = Arc::clone(&tls);
        let audit = Arc::clone(&audit);
        let ready = ready.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + handshake_timeout;
            let outcome = tokio::select! {
                () = stop.cancelled() => return,
                outcome = tokio::time::timeout_at(deadline, handshake(stream, &tls)) => outcome,
            };
            match outcome {
                Ok(Ok(stream)) => {
                    // The permit covers the handshake only, not the wait.
                    drop(permit);
                    // The receiver is gone only when the server stopped.
                    drop(ready.send(HubTlsStream::new(stream)).await);
                }
                Ok(Err((failure, err))) => audit.failed(peer, failure, Some(&err)),
                Err(_) => audit.failed(peer, HandshakeFailure::Timeout, None),
            }
        });
    }
}

/// Read the `ClientHello`, then complete the handshake with the config of
/// the bundle's current generation.
async fn handshake(
    stream: TcpStream,
    tls: &ServerTls,
) -> Result<TlsStream<TcpStream>, (HandshakeFailure, io::Error)> {
    let start = tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
        .await
        .map_err(|err| (HandshakeFailure::of_hello(&err), err))?;
    start
        .into_stream(tls.config())
        .await
        .map_err(|err| (HandshakeFailure::of_handshake(&err), err))
}

/// Per-connection accept errors are skipped; others (such as running out of
/// file descriptors) are logged and retried after a pause.
async fn handle_accept_error(err: &io::Error) {
    if matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        return;
    }
    tracing::error!(error = %err, listener = LISTENER, "TLS listener accept error");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// Counts handshake failures and emits their rate-limited audit events.
struct HandshakeAudit {
    listener: &'static str,
    local_addr: SocketAddr,
    bundle: String,
    /// One rate-limit window per reason, so a flood of one reason (say
    /// `not_tls` from a scanner) cannot hide events of another.
    windows: Mutex<HashMap<HandshakeFailure, AuditWindow>>,
    failures: opentelemetry::metrics::Counter<u64>,
}

struct AuditWindow {
    started: Instant,
    emitted: u32,
    suppressed: u64,
}

impl HandshakeAudit {
    fn new(listener: &'static str, local_addr: SocketAddr, bundle: String) -> Self {
        Self {
            listener,
            local_addr,
            bundle,
            windows: Mutex::new(HashMap::new()),
            failures: handshake_failure_counter(),
        }
    }

    fn failed(&self, peer: SocketAddr, failure: HandshakeFailure, err: Option<&io::Error>) {
        self.failures.add(
            1,
            &[
                opentelemetry::KeyValue::new("listener", self.listener),
                opentelemetry::KeyValue::new("reason", failure.as_str()),
            ],
        );
        if !failure.is_audited() {
            tracing::debug!(
                listener = self.listener,
                peer_addr = %peer,
                reason = failure.as_str(),
                "TLS connection closed before the handshake started"
            );
            return;
        }
        let Some(suppressed) = self.admit(failure, Instant::now()) else {
            return;
        };
        let detail = err.map(ToString::to_string).unwrap_or_default();
        tracing::warn!(
            target: HANDSHAKE_AUDIT_TARGET,
            event = "tls_handshake_failed",
            listener = self.listener,
            local_addr = %self.local_addr,
            peer_addr = %peer,
            bundle = %self.bundle,
            reason = failure.as_str(),
            detail = %detail,
            suppressed,
            "TLS handshake failed"
        );
    }

    /// `Some(suppressed)` when an event with `reason` may be emitted now,
    /// with the number of events of that reason suppressed since the last
    /// one; `None` when this one is suppressed.
    fn admit(&self, reason: HandshakeFailure, now: Instant) -> Option<u64> {
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        let window = windows.entry(reason).or_insert(AuditWindow {
            started: now,
            emitted: 0,
            suppressed: 0,
        });
        if now.duration_since(window.started) >= AUDIT_WINDOW {
            window.started = now;
            window.emitted = 0;
        }
        if window.emitted < AUDIT_EVENTS_PER_WINDOW {
            window.emitted += 1;
            Some(std::mem::take(&mut window.suppressed))
        } else {
            window.suppressed += 1;
            None
        }
    }
}

fn handshake_failure_counter() -> opentelemetry::metrics::Counter<u64> {
    let scope = opentelemetry::InstrumentationScope::builder("toolkit.tls").build();
    opentelemetry::global::meter_with_scope(scope)
        .u64_counter("toolkit.tls.handshake.failures")
        .with_description("Failed TLS handshakes on an inter-process listener, by reason")
        .build()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tls_tests.rs"]
pub mod tests;
