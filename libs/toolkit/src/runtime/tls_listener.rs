//! TLS listener for inter-process HTTP servers (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`).
//!
//! [`TlsIncoming`] wraps a bound `TcpListener`. A background task accepts TCP
//! connections and runs each TLS handshake in its own task, under a timeout,
//! so a client that never completes its handshake holds only its own task:
//! accepts and other handshakes go on. At most
//! [`DEFAULT_MAX_HANDSHAKES`] handshakes run at once; a connection beyond
//! that is closed at once (`overloaded`). Completed connections wait in a
//! channel until the server takes them ([`TlsIncoming::poll_accept`]).
//!
//! [`TlsListener`] serves a [`TlsIncoming`] with `axum::serve` like a plain
//! `TcpListener`; other servers (grpc-hub's tonic server) poll the
//! [`TlsIncoming`] directly.
//!
//! Each handshake uses the server config of the bundle's current generation
//! ([`ServerTls::config`]), chosen after the `ClientHello` arrives: a
//! rotation applies to the next handshake, open connections keep theirs.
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
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::response::Response;
use axum::serve::IncomingStream;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::server::TlsStream;
use tokio_util::sync::{CancellationToken, DropGuard};
use toolkit_security::tls::{PeerCertificates, ServerTls};
use tower::Service;

/// How long a client has to complete its TLS handshake, from the TCP accept.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many TLS handshakes a listener runs at once.
pub const DEFAULT_MAX_HANDSHAKES: usize = 1024;

/// At most this many audit events per listener and reason in one
/// [`AUDIT_WINDOW`]; the rest are counted and reported with the first event
/// of that reason in a later window.
const AUDIT_EVENTS_PER_WINDOW: u32 = 10;

/// The rate-limit window of handshake audit events.
const AUDIT_WINDOW: Duration = Duration::from_secs(10);

/// Completed handshakes waiting for the server to take them.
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
    /// The cap on handshakes in flight was reached; the connection was
    /// closed without a handshake.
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
    /// How many handshakes may run at once; a connection accepted beyond
    /// that is closed at once and counted as `overloaded`.
    pub max_handshakes: usize,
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
        }
    }

    /// Override the handshake timeout.
    #[must_use]
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Override the cap on handshakes in flight (at least one).
    #[must_use]
    pub fn with_max_handshakes(mut self, max: usize) -> Self {
        self.max_handshakes = max.max(1);
        self
    }
}

/// A completed TLS connection and the peer's address.
pub type Accepted = (TlsStream<TcpStream>, SocketAddr);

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
    ready: mpsc::Receiver<Accepted>,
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
        let audit = Arc::new(HandshakeAudit::new(
            options.name,
            local_addr,
            tls.bundle().name().to_owned(),
        ));
        let accept_loop = tokio::spawn(accept_loop(
            tcp,
            tls,
            audit,
            Arc::new(Semaphore::new(options.max_handshakes.max(1))),
            options.handshake_timeout,
            tx,
            stop.clone(),
        ));
        Ok(Self::from_parts(ready, local_addr, accept_loop, stop))
    }

    fn from_parts(
        ready: mpsc::Receiver<Accepted>,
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
                Poll::Ready(Some(accepted)) => return Poll::Ready(accepted),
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
        ready: mpsc::Receiver<Accepted>,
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

async fn accept_loop(
    tcp: TcpListener,
    tls: Arc<ServerTls>,
    audit: Arc<HandshakeAudit>,
    permits: Arc<Semaphore>,
    handshake_timeout: Duration,
    ready: mpsc::Sender<Accepted>,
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
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            // Too many handshakes in flight: close at once rather than queue.
            drop(stream);
            audit.failed(peer, HandshakeFailure::Overloaded, None);
            continue;
        };
        let tls = Arc::clone(&tls);
        let audit = Arc::clone(&audit);
        let ready = ready.clone();
        handshakes.spawn(async move {
            let deadline = tokio::time::Instant::now() + handshake_timeout;
            match tokio::time::timeout_at(deadline, handshake(stream, &tls)).await {
                Ok(Ok(stream)) => {
                    // The permit covers the handshake only, not the wait.
                    drop(permit);
                    // The receiver is gone only when the server stopped.
                    drop(ready.send((stream, peer)).await);
                }
                Ok(Err((failure, err))) => audit.failed(peer, failure, Some(&err)),
                Err(_) => audit.failed(peer, HandshakeFailure::Timeout, None),
            }
        });
    }
}

/// Read the `ClientHello`, then complete the handshake with the config of
/// the bundle's current generation.
///
/// Not cancel-safe, and not meant to be: dropping the future (timeout,
/// shutdown) drops the half-open connection, which closes it.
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

    fn failed(&self, peer: SocketAddr, failure: HandshakeFailure, err: Option<&io::Error>) {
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
