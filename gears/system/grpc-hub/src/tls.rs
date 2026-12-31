//! TLS on grpc-hub's TCP listener (ADR-0013,
//! `cpt-cf-adr-encryption-between-processes`).
//!
//! `grpc-hub.config.tls` is the `tls` block every inter-process listener
//! shares ([`ListenerTlsConfig`]): a bundle name from `tls.bundles` and
//! `client_auth: none | optional | required`.
//!
//! The listener machinery is `ToolKit`'s, shared with the `oop_http` listener:
//! [`ServerTls`] builds one server config per bundle generation (ALPN `h2`
//! here), and [`toolkit::runtime::TlsIncoming`] accepts TCP connections and
//! runs each handshake in its own task under a timeout, with at most
//! [`toolkit::runtime::DEFAULT_MAX_HANDSHAKES`] connections pending until the
//! server takes them, and with the handshake
//! failure metric and audit event of ADR-0013 "Failure behaviour"
//! (`listener = "grpc_hub"`). This module adds only what tonic needs: the
//! incoming stream ([`TlsIncoming`]), the local [`Connected`] newtype
//! ([`HubTlsStream`]) with its [`TlsConnectInfo`], and grpc-hub's
//! listener-side mode checks ([`check_mode`]).

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::server::Connected;
use toolkit::runtime::TlsListenerOptions;
use toolkit_security::tls::{BetweenProcesses, PeerCertificates};

pub use toolkit_security::tls::{ClientAuth, ListenerTlsConfig, ServerTls};

/// The listener's name in audit events and metrics.
pub const LISTENER: &str = "grpc_hub";

/// The ALPN protocols grpc-hub offers: gRPC is HTTP/2 only.
#[must_use]
pub fn alpn() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec()]
}

/// Server TLS for grpc-hub's listener from `bundle`: ALPN `h2`.
///
/// # Errors
/// See [`ServerTls::new`].
pub fn server_tls(
    bundle: Arc<toolkit_security::tls::TlsBundle>,
    client_auth: ClientAuth,
) -> Result<ServerTls, toolkit_security::tls::ServerTlsError> {
    ServerTls::new(bundle, client_auth, alpn())
}

/// Connection information of a TLS connection, a request extension of every
/// request on it. The verified client chain is kept for ADR-0006's SPIFFE
/// phase; nothing authorizes on it (ADR-0013 "Relation to the auth planes").
#[derive(Debug, Clone)]
pub struct TlsConnectInfo {
    /// The local address of the connection.
    pub local_addr: Option<SocketAddr>,
    /// The peer's address.
    pub remote_addr: Option<SocketAddr>,
    /// The client's verified certificate chain; `None` when it presented
    /// none.
    pub peer_certificates: Option<PeerCertificates>,
}

/// A TLS connection from [`TlsIncoming`]: the local `Connected` newtype
/// tonic's server needs (tonic's TLS features stay off).
pub struct HubTlsStream {
    inner: TlsStream<TcpStream>,
    info: TlsConnectInfo,
}

impl HubTlsStream {
    fn new(inner: TlsStream<TcpStream>, remote_addr: SocketAddr) -> Self {
        let (tcp, connection) = inner.get_ref();
        // As tonic's `TcpIncoming` does for the plaintext listener.
        if let Err(err) = tcp.set_nodelay(true) {
            tracing::debug!(error = %err, "cannot set TCP_NODELAY on a TLS connection");
        }
        let info = TlsConnectInfo {
            local_addr: tcp.local_addr().ok(),
            remote_addr: Some(remote_addr),
            peer_certificates: PeerCertificates::from_connection(connection),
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

/// The incoming stream of grpc-hub's TLS listener for
/// `Server::serve_with_incoming_shutdown`: [`toolkit::runtime::TlsIncoming`]
/// with each connection wrapped as a [`HubTlsStream`]. Dropping it stops the
/// accept loop and the pending handshakes.
///
/// It never ends: tonic would take the end of the stream for a clean
/// shutdown. If the accept loop dies, the stream stays pending and
/// [`failure`](Self::failure) is cancelled; the server must stop on that
/// token with an error.
pub struct TlsIncoming {
    inner: toolkit::runtime::TlsIncoming,
}

impl TlsIncoming {
    /// Serve TLS on `tcp` with `tls`, giving each client `handshake_timeout`
    /// to complete its handshake and keeping at most `max_handshakes`
    /// connections pending. Spawns the accept loop on the current runtime.
    ///
    /// `advertised_host` is the host of `advertise_addr`: a reloaded leaf
    /// that does not name it is logged as a warning and served all the same.
    ///
    /// # Errors
    /// The local address of `tcp` cannot be read.
    pub fn new(
        tcp: TcpListener,
        tls: Arc<ServerTls>,
        handshake_timeout: Duration,
        max_handshakes: usize,
        advertised_host: Option<String>,
    ) -> io::Result<Self> {
        let options = TlsListenerOptions::new(LISTENER)
            .with_handshake_timeout(handshake_timeout)
            .with_max_handshakes(max_handshakes)
            .with_advertised_host(advertised_host);
        toolkit::runtime::TlsIncoming::new(tcp, tls, &options).map(|inner| Self { inner })
    }

    /// Cancelled when the accept loop has ended unexpectedly.
    #[must_use]
    pub fn failure(&self) -> CancellationToken {
        self.inner.failure()
    }
}

impl tokio_stream::Stream for TlsIncoming {
    type Item = io::Result<HubTlsStream>;

    /// Cancel-safe, as [`toolkit::runtime::TlsIncoming::poll_accept`].
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner
            .poll_accept(cx)
            .map(|(stream, peer)| Some(Ok(HubTlsStream::new(stream, peer))))
    }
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

/// The listener-side checks of `tls.between_processes` (ADR-0013
/// "Inter-process protection mode", "TLS bundles", "Exemptions"), the rules
/// of the `oop_http` listener applied to grpc-hub, plus the rule that `tls`
/// needs a TCP listener.
///
/// - every mode: `tls` with a UDS, named-pipe or `none` listener is an error
///   (local IPC is exempt, and nothing would serve it).
/// - `native`, bind not loopback (`0.0.0.0`, `::`, another IP): `tls` is
///   required, and so is an `advertise_addr` whose host matches a SAN of the
///   leaf, since the bound address is not what peers dial.
/// - `native`, without `tls`: an `advertise_addr` host that is not a loopback
///   IP literal is an error (it would advertise a non-loopback `http://`
///   endpoint).
/// - `mesh`: `tls` on a listener not bound to loopback is an error (no
///   double encryption).
/// - Otherwise (any mode, loopback bind, or outside `native`), an
///   advertise host that matches no SAN only warns.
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
    let loopback = addr.ip().is_loopback();
    let san_mismatch = match (facts.tls, facts.advertise_host) {
        (Some(tls), Some(host)) if !tls.bundle().current().leaf_matches_host(host) => {
            Some((tls, host))
        }
        _ => None,
    };
    match mode {
        BetweenProcesses::Native => {
            if facts.tls.is_none() && !loopback {
                anyhow::bail!(
                    "grpc-hub listen_addr {addr} is not loopback and `tls.between_processes` is \
                     native: set grpc-hub tls, or bind loopback, a UDS or a named pipe"
                );
            }
            if facts.tls.is_none()
                && let Some(host) = facts.advertise_host
                && !toolkit_security::tls::is_loopback_ip_literal(host)
            {
                anyhow::bail!(
                    "grpc-hub advertise_addr host `{host}` would advertise a plaintext endpoint \
                     that is not loopback under `tls.between_processes: native`: set grpc-hub tls"
                );
            }
            if !loopback {
                if facts.advertise_host.is_none() {
                    anyhow::bail!(
                        "grpc-hub listen_addr {addr} is not loopback and \
                         `tls.between_processes` is native: set advertise_addr to a host that a \
                         SAN of the certificate names; the bound address is not what peers dial"
                    );
                }
                if let Some((tls, host)) = san_mismatch {
                    anyhow::bail!(
                        "grpc-hub advertise_addr host `{host}` matches no SAN of the leaf \
                         certificate of TLS bundle `{}`; peers dialling it would refuse the \
                         handshake",
                        tls.bundle().name()
                    );
                }
                return Ok(());
            }
        }
        BetweenProcesses::Mesh => {
            if facts.tls.is_some() && !loopback {
                anyhow::bail!(
                    "grpc-hub tls must not be set under `tls.between_processes: mesh`: the mesh \
                     already encrypts inter-process traffic (no double encryption)"
                );
            }
        }
        BetweenProcesses::None => {}
    }
    if let Some((tls, host)) = san_mismatch {
        tracing::warn!(
            bundle = tls.bundle().name(),
            host,
            "grpc-hub advertise_addr host matches no SAN of the TLS leaf certificate; clients \
             verifying the server name will refuse the handshake"
        );
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tls_tests.rs"]
pub mod tests;
