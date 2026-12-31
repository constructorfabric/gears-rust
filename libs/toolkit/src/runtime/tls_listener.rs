//! TLS listener for inter-process HTTP servers (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`).
//!
//! [`TlsIncoming`] wraps a bound `TcpListener`. A background task accepts TCP
//! connections and runs each TLS handshake in its own task, under a timeout,
//! so a client that never completes its handshake holds only its own task:
//! accepts and other handshakes go on. Completed connections wait in a
//! channel until the server takes them ([`TlsIncoming::poll_accept`]). At most
//! [`DEFAULT_MAX_HANDSHAKES`] connections are pending at once, from the TCP
//! accept until the server takes the completed connection, so a server that
//! stops accepting does not let sockets pile up here. One peer address may
//! hold at most a quarter of them, so a single address cannot lock the others
//! out. A connection beyond either limit is closed at once (`overloaded`).
//!
//! [`TlsListener`] serves a [`TlsIncoming`] with `axum::serve` like a plain
//! `TcpListener`; other servers (grpc-hub's tonic server) poll the
//! [`TlsIncoming`] directly.
//!
//! Each handshake uses the server config of the bundle's current generation
//! ([`ServerTls::config`]), chosen after the `ClientHello` arrives: a
//! rotation applies to the next handshake, open connections keep theirs. When
//! a reloaded leaf no longer covers the advertised host
//! ([`TlsListenerOptions::with_advertised_host`]), the first handshake after
//! the reload logs a warning; the new leaf is served all the same.
//!
//! A failed handshake closes the connection, is counted in the metric
//! `toolkit.tls.handshake.failures` (`listener`, `reason`) and emits a
//! rate-limited audit event; see [`HandshakeFailure`] for the reasons and
//! ADR-0013 "Failure behaviour" for the event.
//!
//! [`TlsMakeService`] serves a router over the listener and gives every
//! request the connection's `ConnectInfo<SocketAddr>` and, when the client
//! presented one, its verified [`PeerCertificates`].

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::response::Response;
use axum::serve::IncomingStream;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_rustls::server::TlsStream;
use tokio_util::sync::{CancellationToken, DropGuard};
use toolkit_security::tls::{PeerCertificates, ServerTls};
use tower::Service;

/// How long a client has to complete its TLS handshake, from the TCP accept.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many connections a listener holds that the server has not taken yet:
/// handshakes in flight and completed connections waiting for the server.
pub const DEFAULT_MAX_HANDSHAKES: usize = 1024;

/// One peer address may hold at most one in this many of a listener's
/// connection slots (rounded up, so at least one).
const PEER_SHARE_DIVISOR: usize = 4;

/// The longest `detail` of an audit event, in bytes. The text of a handshake
/// error can repeat parts of the peer's certificate, whose size the peer
/// chooses.
const MAX_AUDIT_DETAIL: usize = 256;

/// At most this many audit events per listener and reason in one
/// [`AUDIT_WINDOW`]; the rest are counted and reported with the first event
/// of that reason in a later window.
const AUDIT_EVENTS_PER_WINDOW: u32 = 10;

/// The rate-limit window of handshake audit events.
const AUDIT_WINDOW: Duration = Duration::from_secs(10);

/// Completed connections queued for the server. Further ones wait in their
/// handshake task; both keep their place under the cap on pending connections.
const READY_QUEUE: usize = 64;

/// Why a TLS handshake failed: the `reason` of the audit event and the
/// metric. The strings are stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HandshakeFailure {
    /// The handshake did not complete within the handshake timeout.
    Timeout,
    /// The connection closed (EOF or reset) before a complete `ClientHello`
    /// arrived (TCP health checks and port scans). Counted, not audited.
    ClosedBeforeHello,
    /// The first bytes were not a TLS `ClientHello` (for example plaintext
    /// HTTP sent to the TLS port).
    NotTls,
    /// `client_auth: required` and the client presented no certificate.
    NoClientCertificate,
    /// The client's certificate does not verify against the bundle's `ca`
    /// (another CA, expired, wrong usage).
    UntrustedClientCertificate,
    /// The client refused the server's certificate (an alert such as
    /// `bad_certificate` or `unknown_ca`; also a server name that does not
    /// match a SAN).
    PeerRejectedServerCertificate,
    /// No common protocol version, cipher suite, signature scheme or ALPN
    /// protocol.
    ProtocolMismatch,
    /// The connection failed during the handshake (reset, EOF).
    ConnectionClosed,
    /// The cap on pending connections, or one peer address's share of it,
    /// was reached; the connection was closed without a handshake.
    Overloaded,
    /// Anything else.
    Other,
}

impl HandshakeFailure {
    /// The stable reason string.
    #[must_use]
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
    #[must_use]
    pub fn is_audited(self) -> bool {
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

/// Settings of a [`TlsListener`].
#[derive(Debug, Clone)]
pub struct TlsListenerOptions {
    /// The listener's name in audit events and metrics (`oop_http`,
    /// `internal`, ...). Low cardinality.
    pub name: &'static str,
    /// How long a client has to complete its handshake.
    pub handshake_timeout: Duration,
    /// How many connections may be pending at once, from the TCP accept until
    /// the server takes the completed connection; a connection accepted beyond
    /// that is closed at once and counted as `overloaded`. One peer address
    /// may hold at most a quarter of them (rounded up).
    pub max_handshakes: usize,
    /// The host the listener is advertised at. When set, a reloaded leaf
    /// certificate without a SAN for it is logged as a warning.
    pub advertised_host: Option<String>,
}

impl TlsListenerOptions {
    /// Options for the listener `name` with [`DEFAULT_HANDSHAKE_TIMEOUT`]
    /// and [`DEFAULT_MAX_HANDSHAKES`].
    #[must_use]
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            max_handshakes: DEFAULT_MAX_HANDSHAKES,
            advertised_host: None,
        }
    }

    /// Override the handshake timeout.
    #[must_use]
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Override the cap on pending connections (at least one).
    #[must_use]
    pub fn with_max_handshakes(mut self, max: usize) -> Self {
        self.max_handshakes = max.max(1);
        self
    }

    /// The host other processes dial (of the listener's advertised URI). The
    /// start-up check compares it with the leaf in use then; with this set,
    /// the listener repeats the comparison for each reloaded leaf and warns
    /// on a mismatch. It never refuses the reload.
    #[must_use]
    pub fn with_advertised_host(mut self, host: Option<String>) -> Self {
        self.advertised_host = host;
        self
    }
}

/// A completed TLS connection and the peer's address.
pub type Accepted = (TlsStream<TcpStream>, SocketAddr);

/// A completed connection on its way to the server. It keeps its place under
/// the cap on pending connections, and its peer's share of it, until the server
/// takes it.
pub(super) struct ReadyConnection {
    accepted: Accepted,
    _slot: HandshakeSlot,
}

/// The accept side of a TLS listener: completed TLS connections of a bound
/// `TcpListener`; see the module docs. [`TlsListener`] serves one with
/// `axum::serve`; another server polls [`poll_accept`](Self::poll_accept).
///
/// If the accept loop ends while the listener is in use (it only ends on its
/// own by panicking), [`poll_accept`](Self::poll_accept) logs an error,
/// cancels [`failure`](Self::failure) and stays pending: the server should
/// watch that token, stop serving and report an error, since no connection
/// will come any more. It must not treat the end as a clean shutdown.
pub struct TlsIncoming {
    ready: mpsc::Receiver<ReadyConnection>,
    local_addr: SocketAddr,
    /// The accept loop; taken once it has ended.
    accept_loop: Option<tokio::task::JoinHandle<()>>,
    failure: CancellationToken,
    /// Stops the accept loop and the pending handshakes when dropped.
    _stop: DropGuard,
}

impl fmt::Debug for TlsIncoming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsIncoming")
            .field("local_addr", &self.local_addr)
            .field("failed", &self.failure.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl TlsIncoming {
    /// Serve TLS on `tcp` with `tls`. Spawns the accept loop on the current
    /// runtime; it stops, with every pending handshake, when this value is
    /// dropped.
    ///
    /// # Errors
    /// The local address of `tcp` cannot be read.
    pub fn new(
        tcp: TcpListener,
        tls: Arc<ServerTls>,
        options: &TlsListenerOptions,
    ) -> io::Result<Self> {
        let local_addr = tcp.local_addr()?;
        let (tx, ready) = mpsc::channel(READY_QUEUE);
        let stop = CancellationToken::new();
        let setup = TlsSetup {
            audit: HandshakeAudit::new(options.name, local_addr, tls.bundle().name().to_owned()),
            advertised: options
                .advertised_host
                .clone()
                .map(|host| AdvertisedHost::new(options.name, host, &tls)),
            tls,
            timeout: options.handshake_timeout,
        };
        let accept_loop = tokio::spawn(accept_loop(
            tcp,
            Arc::new(setup),
            Arc::new(HandshakeSlots::new(options.max_handshakes)),
            tx,
            stop.clone(),
        ));
        Ok(Self::from_parts(ready, local_addr, accept_loop, stop))
    }

    fn from_parts(
        ready: mpsc::Receiver<ReadyConnection>,
        local_addr: SocketAddr,
        accept_loop: tokio::task::JoinHandle<()>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            ready,
            local_addr,
            accept_loop: Some(accept_loop),
            failure: CancellationToken::new(),
            _stop: stop.drop_guard(),
        }
    }

    /// The bound address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Cancelled when the accept loop has ended unexpectedly: no connection
    /// will be accepted any more.
    #[must_use]
    pub fn failure(&self) -> CancellationToken {
        self.failure.clone()
    }

    /// The next completed connection.
    ///
    /// Cancel-safe: a completed handshake stays in the channel until a poll
    /// takes it, and the accept loop's handle is polled by reference, not
    /// consumed. Once the accept loop has ended this logs it, cancels
    /// [`failure`](Self::failure) and returns `Pending` for good.
    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<Accepted> {
        loop {
            let Some(accept_loop) = self.accept_loop.as_mut() else {
                // The loop is gone; the server stops on `failure`.
                return Poll::Pending;
            };
            // Completed handshakes first, so none is lost to a loop that
            // ended after handing it over.
            let outcome = match self.ready.poll_recv(cx) {
                Poll::Ready(Some(ready)) => return Poll::Ready(ready.accepted),
                // Every sender is gone: the loop and its handshakes ended.
                Poll::Ready(None) => None,
                Poll::Pending => match Pin::new(accept_loop).poll(cx) {
                    Poll::Ready(outcome) => Some(outcome),
                    Poll::Pending => return Poll::Pending,
                },
            };
            self.accept_loop_ended(outcome);
        }
    }

    /// Record that the accept loop ended; `outcome` is its join result.
    fn accept_loop_ended(&mut self, outcome: Option<Result<(), tokio::task::JoinError>>) {
        self.accept_loop = None;
        if let Some(Err(err)) = outcome {
            tracing::error!(
                addr = %self.local_addr,
                error = %err,
                "TLS listener accept loop failed; the listener accepts no more connections"
            );
        } else {
            tracing::error!(
                addr = %self.local_addr,
                "TLS listener accept loop stopped; the listener accepts no more connections"
            );
        }
        self.failure.cancel();
    }
}

/// A TLS listener for `axum::serve`: a [`TlsIncoming`]; see the module docs.
///
/// If the accept loop ends while the listener is in use (it only ends on its
/// own by panicking), [`accept`](axum::serve::Listener::accept) logs an error
/// and cancels [`failure`](Self::failure); the server should watch that
/// token, stop serving and report an error, since this listener will never
/// yield another connection.
#[derive(Debug)]
pub struct TlsListener {
    incoming: TlsIncoming,
}

impl TlsListener {
    /// Serve TLS on `tcp` with `tls`. Spawns the accept loop on the current
    /// runtime; it stops when the listener is dropped.
    ///
    /// # Errors
    /// The local address of `tcp` cannot be read.
    pub fn new(
        tcp: TcpListener,
        tls: Arc<ServerTls>,
        options: &TlsListenerOptions,
    ) -> io::Result<Self> {
        TlsIncoming::new(tcp, tls, options).map(Self::from)
    }

    #[cfg(test)]
    fn from_parts(
        ready: mpsc::Receiver<ReadyConnection>,
        local_addr: SocketAddr,
        accept_loop: tokio::task::JoinHandle<()>,
        stop: CancellationToken,
    ) -> Self {
        TlsIncoming::from_parts(ready, local_addr, accept_loop, stop).into()
    }

    /// Cancelled when the accept loop has ended unexpectedly: no connection
    /// will be accepted any more.
    #[must_use]
    pub fn failure(&self) -> CancellationToken {
        self.incoming.failure()
    }
}

impl From<TlsIncoming> for TlsListener {
    fn from(incoming: TlsIncoming) -> Self {
        Self { incoming }
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    /// Cancel-safe: dropping the future loses no connection
    /// ([`TlsIncoming::poll_accept`]).
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        std::future::poll_fn(|cx| self.incoming.poll_accept(cx)).await
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.incoming.local_addr())
    }
}

/// What every handshake of a listener needs.
struct TlsSetup {
    tls: Arc<ServerTls>,
    advertised: Option<AdvertisedHost>,
    audit: HandshakeAudit,
    timeout: Duration,
}

async fn accept_loop(
    tcp: TcpListener,
    setup: Arc<TlsSetup>,
    slots: Arc<HandshakeSlots>,
    ready: mpsc::Sender<ReadyConnection>,
    stop: CancellationToken,
) {
    // Dropping the set (when the loop returns) aborts every pending
    // handshake, so none outlives the listener.
    let mut handshakes = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            () = stop.cancelled() => return,
            Some(joined) = handshakes.join_next(), if !handshakes.is_empty() => {
                if let Err(err) = joined
                    && err.is_panic()
                {
                    tracing::error!(error = %err, "TLS handshake task panicked");
                }
                continue;
            }
            accepted = tcp.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(err) => {
                if accept_error_needs_backoff(&err) {
                    tracing::error!(error = %err, "TLS listener accept error");
                    tokio::select! {
                        () = stop.cancelled() => return,
                        () = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => {}
                    }
                }
                continue;
            }
        };
        let slot = match slots.try_acquire(peer.ip()) {
            Ok(slot) => slot,
            Err(limit) => {
                // Too many pending connections: close at once rather than queue.
                drop(stream);
                let failure = HandshakeFailure::Overloaded;
                setup.audit.failed(peer, failure, Some(&limit));
                continue;
            }
        };
        // As on the gateway's plaintext listener: a response written as several
        // small frames must not wait for the client's delayed acknowledgement.
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "failed to set TCP_NODELAY on an accepted connection");
        }
        let setup = Arc::clone(&setup);
        let ready = ready.clone();
        handshakes.spawn(async move {
            let audit = &setup.audit;
            let outcome = tokio::time::timeout(setup.timeout, handshake(stream, &setup)).await;
            match outcome {
                Ok(Ok(stream)) => {
                    // The slot goes along: a connection waiting for the
                    // server still counts against both limits.
                    let connection = ReadyConnection {
                        accepted: (stream, peer),
                        _slot: slot,
                    };
                    // The receiver is gone only when the server stopped.
                    drop(ready.send(connection).await);
                }
                Ok(Err((failure, err))) => audit.failed(peer, failure, Some(&err)),
                Err(_) => audit.failed(peer, HandshakeFailure::Timeout, None),
            }
        });
    }
}

/// The connections a listener may still take on: the global cap, and per peer
/// address a share of it.
struct HandshakeSlots {
    permits: Arc<Semaphore>,
    per_peer: usize,
    /// Pending connections by [`peer_key`]. An entry exists only while the
    /// peer holds a slot, so there are never more entries than slots.
    pending: Mutex<HashMap<IpAddr, usize>>,
}

/// Which limit refused a connection: the `detail` of the `overloaded` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotLimit {
    Listener,
    Peer,
}

impl fmt::Display for SlotLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Listener => "the listener's limit of pending connections is reached",
            Self::Peer => "the peer address's share of pending connections is reached",
        })
    }
}

impl HandshakeSlots {
    fn new(max_handshakes: usize) -> Self {
        let max = max_handshakes.max(1);
        Self {
            permits: Arc::new(Semaphore::new(max)),
            per_peer: max.div_ceil(PEER_SHARE_DIVISOR),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// A slot for one connection from `peer`, returned when the guard drops.
    fn try_acquire(self: &Arc<Self>, peer: IpAddr) -> Result<HandshakeSlot, SlotLimit> {
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| SlotLimit::Listener)?;
        let peer = peer_key(peer);
        let mut pending = self.lock_pending();
        let held = pending.entry(peer).or_insert(0);
        // A refused peer already holds slots, so its entry is not a new one.
        if *held >= self.per_peer {
            return Err(SlotLimit::Peer);
        }
        *held += 1;
        drop(pending);
        Ok(HandshakeSlot {
            slots: Arc::clone(self),
            peer,
            _permit: permit,
        })
    }

    fn lock_pending(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The place of one pending connection; see [`HandshakeSlots::try_acquire`].
struct HandshakeSlot {
    slots: Arc<HandshakeSlots>,
    peer: IpAddr,
    _permit: OwnedSemaphorePermit,
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        let mut pending = self.slots.lock_pending();
        if let Some(held) = pending.get_mut(&self.peer) {
            *held -= 1;
            if *held == 0 {
                pending.remove(&self.peer);
            }
        }
    }
}

/// The address a peer's share is counted under: an IPv4 address (also when
/// mapped into IPv6), or the /64 prefix of an IPv6 address, since one host
/// usually has a whole /64 to choose addresses from.
fn peer_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        v4 @ IpAddr::V4(_) => v4,
    }
}

/// Repeats the start-up check of the advertised host for each reloaded leaf.
struct AdvertisedHost {
    listener: &'static str,
    host: String,
    /// The newest bundle generation compared with `host`; the start-up check
    /// covers the first one.
    checked: AtomicU64,
}

impl AdvertisedHost {
    fn new(listener: &'static str, host: String, tls: &ServerTls) -> Self {
        Self {
            listener,
            host,
            checked: AtomicU64::new(tls.bundle().current().generation()),
        }
    }

    /// Warn, once per generation, when the leaf in use does not cover the
    /// advertised host.
    fn check(&self, tls: &ServerTls) {
        let material = tls.bundle().current();
        let generation = material.generation();
        if self.checked.fetch_max(generation, Ordering::Relaxed) >= generation {
            return;
        }
        if !material.leaf_matches_host(&self.host) {
            tracing::warn!(
                listener = self.listener,
                advertised_host = %self.host,
                bundle = tls.bundle().name(),
                generation,
                "the reloaded TLS leaf certificate has no SAN for the advertised host; clients \
                 verifying the server name will refuse the handshake"
            );
        }
    }
}

/// Read the `ClientHello`, then complete the handshake with the config of
/// the bundle's current generation.
///
/// Not cancel-safe, and not meant to be: dropping the future (timeout,
/// shutdown) drops the half-open connection, which closes it.
async fn handshake(
    stream: TcpStream,
    setup: &TlsSetup,
) -> Result<TlsStream<TcpStream>, (HandshakeFailure, io::Error)> {
    let start = tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
        .await
        .map_err(|err| (HandshakeFailure::of_hello(&err), err))?;
    let tls = &setup.tls;
    if let Some(advertised) = &setup.advertised {
        advertised.check(tls);
    }
    start
        .into_stream(tls.config())
        .await
        .map_err(|err| (HandshakeFailure::of_handshake(&err), err))
}

/// The pause after an accept error that is not about one connection.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

/// As `axum::serve` handles errors of a plain `TcpListener`: per-connection
/// errors are skipped, others (such as running out of file descriptors) are
/// logged and retried after [`ACCEPT_ERROR_BACKOFF`].
fn accept_error_needs_backoff(err: &io::Error) -> bool {
    !matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// The audit target of handshake failures.
pub const HANDSHAKE_AUDIT_TARGET: &str = "toolkit::tls::audit";

/// Counts handshake failures and emits their rate-limited audit events.
struct HandshakeAudit {
    listener: &'static str,
    local_addr: SocketAddr,
    bundle: String,
    /// One rate-limit window per reason, so a flood of one reason (say
    /// `not_tls` from a scanner) cannot hide events of another.
    windows: Mutex<HashMap<HandshakeFailure, AuditWindow>>,
    #[cfg(feature = "otel")]
    failures: opentelemetry::metrics::Counter<u64>,
}

/// `detail` as text of at most [`MAX_AUDIT_DETAIL`] bytes, plus `...` when
/// it was cut. Formatting stops at the limit, so the whole text is never
/// built.
fn bounded_detail(detail: &dyn fmt::Display) -> String {
    use fmt::Write as _;

    struct Bounded(String);
    impl fmt::Write for Bounded {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let room = MAX_AUDIT_DETAIL - self.0.len();
            if s.len() <= room {
                self.0.push_str(s);
                return Ok(());
            }
            self.0.push_str(&s[..s.floor_char_boundary(room)]);
            Err(fmt::Error)
        }
    }

    let mut text = Bounded(String::new());
    if write!(text, "{detail}").is_err() {
        text.0.push_str("...");
    }
    text.0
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
            #[cfg(feature = "otel")]
            failures: handshake_failure_counter(),
        }
    }

    fn failed(
        &self,
        peer: SocketAddr,
        failure: HandshakeFailure,
        detail: Option<&dyn fmt::Display>,
    ) {
        #[cfg(feature = "otel")]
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
        let detail = detail.map(bounded_detail).unwrap_or_default();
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

#[cfg(feature = "otel")]
fn handshake_failure_counter() -> opentelemetry::metrics::Counter<u64> {
    let scope = opentelemetry::InstrumentationScope::builder("toolkit.tls").build();
    opentelemetry::global::meter_with_scope(scope)
        .u64_counter("toolkit.tls.handshake.failures")
        .with_description("Failed TLS handshakes on an inter-process listener, by reason")
        .build()
}

/// The make-service of a router served over a [`TlsListener`]: every
/// request gets the connection's `ConnectInfo<SocketAddr>` and, when the
/// client presented a certificate, its verified [`PeerCertificates`].
#[derive(Clone, Debug)]
pub struct TlsMakeService {
    router: Router,
}

impl TlsMakeService {
    /// Serve `router`.
    #[must_use]
    pub fn new(router: Router) -> Self {
        Self { router }
    }
}

impl<'a> Service<IncomingStream<'a, TlsListener>> for TlsMakeService {
    type Response = TlsConnection;
    type Error = Infallible;
    type Future = std::future::Ready<Result<TlsConnection, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, incoming: IncomingStream<'a, TlsListener>) -> Self::Future {
        let (_, connection) = incoming.io().get_ref();
        std::future::ready(Ok(TlsConnection {
            router: self.router.clone(),
            remote_addr: *incoming.remote_addr(),
            peer: PeerCertificates::from_connection(connection),
        }))
    }
}

/// The service of one TLS connection; see [`TlsMakeService`].
#[derive(Clone, Debug)]
pub struct TlsConnection {
    router: Router,
    remote_addr: SocketAddr,
    peer: Option<PeerCertificates>,
}

impl Service<Request> for TlsConnection {
    type Response = Response;
    type Error = Infallible;
    type Future = <Router as Service<Request>>::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Service::<Request>::poll_ready(&mut self.router, cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        request
            .extensions_mut()
            .insert(ConnectInfo(self.remote_addr));
        if let Some(peer) = &self.peer {
            request.extensions_mut().insert(peer.clone());
        }
        self.router.call(request)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tls_listener_tests.rs"]
pub(super) mod tests;
