//! The byte tunnel of a WebSocket session proxied through
//! [`ServiceGatewayClientV1::proxy_request`](crate::ServiceGatewayClientV1::proxy_request).
//!
//! When the upstream answers an upgrade with `101 Switching Protocols`, the
//! gateway starts the session at once (counted, idle timeout and gateway stop
//! running) and puts it into the 101 response's extensions as a
//! [`WebSocketTunnelSlot`]. The caller takes it exactly once, either as raw
//! bytes ([`WebSocketTunnel::from_response`]) or as messages
//! ([`WebSocketStream::from_response`](crate::WebSocketStream::from_response)).
//!
//! The tunnel carries WebSocket frames as bytes, starting with any bytes the
//! upstream sent together with the 101 head. Read boundaries are arbitrary:
//! a byte-level caller runs its own client-role codec over it.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;

use crate::body::Body;

/// Bytes the gateway buffers in each direction between its relay and the
/// caller's end of a tunnel. When a direction is full the writer waits; the
/// relay then stops reading from the upstream, so TCP pushes back on it.
pub const TUNNEL_BUFFER_BYTES: usize = 64 * 1024;

/// Why the gateway ended a tunnel.
///
/// Set before the gateway sends its Close 1001, so it is readable even when
/// that Close never reaches the caller (a caller that stopped reading).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TunnelEndReason {
    /// No bytes moved in either direction, or a write stayed blocked, for the
    /// gateway's WebSocket idle timeout.
    IdleTimeout,
    /// The gateway is stopping (gear stop or runtime shutdown).
    GatewayStopping,
}

/// The gateway's record of why it ended a tunnel, shared between the relay
/// and the caller's end.
///
/// Holding it keeps nothing of the session alive: it is a cell, not a handle
/// on the connection.
#[derive(Debug, Clone, Default)]
pub struct TunnelEnd(Arc<OnceLock<TunnelEndReason>>);

impl TunnelEnd {
    /// A cell with no reason recorded.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record why the gateway ends the tunnel. The first reason wins.
    pub fn set(&self, reason: TunnelEndReason) {
        let _first = self.0.set(reason);
    }

    /// The reason the gateway ended the tunnel, if it did.
    #[must_use]
    pub fn reason(&self) -> Option<TunnelEndReason> {
        self.0.get().copied()
    }
}

/// IO a [`WebSocketTunnel`] can wrap.
pub trait TunnelIo: AsyncRead + AsyncWrite + Send + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + 'static> TunnelIo for T {}

/// The caller's end of a proxied WebSocket session: a bidirectional byte
/// stream (`AsyncRead + AsyncWrite + Send + Unpin + 'static`).
///
/// Dropping it ends the session. The gateway still forwards to the upstream
/// what was already written (a Close, for example), then half-closes the
/// upstream connection; it drops the connection at the latest after its
/// WebSocket close timeout (`websocket_close_timeout_secs`, 5 seconds by
/// default) from the drop, even when the upstream stopped reading.
pub struct WebSocketTunnel {
    io: Pin<Box<dyn TunnelIo>>,
    end: TunnelEnd,
    /// Dropped with the tunnel: tells the relay its owner is gone.
    owner: Option<oneshot::Sender<()>>,
}

impl std::fmt::Debug for WebSocketTunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocketTunnel")
            .field("end", &self.end.reason())
            .finish_non_exhaustive()
    }
}

impl WebSocketTunnel {
    /// Wrap the caller's end of a relay. Used by the gateway and by tests
    /// that stand in for it.
    pub fn new(io: impl TunnelIo, end: TunnelEnd) -> Self {
        Self {
            io: Box::pin(io),
            end,
            owner: None,
        }
    }

    /// Take the tunnel out of a `101 Switching Protocols` proxy response.
    ///
    /// The response's extensions hold the tunnel once: the first successful
    /// take, through this method or
    /// [`WebSocketStream::from_response`](crate::WebSocketStream::from_response),
    /// wins, also across clones of the extensions.
    ///
    /// This does not check `Sec-WebSocket-Accept`; use
    /// [`WebSocketHandshake::into_tunnel`](crate::ws::WebSocketHandshake::into_tunnel)
    /// for that.
    ///
    /// # Errors
    ///
    /// - [`WebSocketUpgradeError::NotSwitchingProtocols`] with the response
    ///   itself when it is not a 101, so the caller can read the upstream's
    ///   refusal and choose another provider.
    /// - [`WebSocketUpgradeError::NoTunnel`] for a 101 without a tunnel.
    /// - [`WebSocketUpgradeError::AlreadyTaken`] when it was taken before.
    pub fn from_response(resp: http::Response<Body>) -> Result<Self, WebSocketUpgradeError> {
        if resp.status() != http::StatusCode::SWITCHING_PROTOCOLS {
            return Err(WebSocketUpgradeError::NotSwitchingProtocols {
                response: Box::new(resp),
            });
        }
        take_from_extensions(resp.extensions())
    }

    /// The reason the gateway ended this tunnel, if it did.
    #[must_use]
    pub fn end_reason(&self) -> Option<TunnelEndReason> {
        self.end.reason()
    }

    /// The shared end-reason cell.
    #[must_use]
    pub fn end(&self) -> TunnelEnd {
        self.end.clone()
    }
}

/// Take the tunnel from response extensions (status not checked).
pub(crate) fn take_from_extensions(
    extensions: &http::Extensions,
) -> Result<WebSocketTunnel, WebSocketUpgradeError> {
    extensions
        .get::<WebSocketTunnelSlot>()
        .ok_or(WebSocketUpgradeError::NoTunnel)?
        .take()
        .ok_or(WebSocketUpgradeError::AlreadyTaken)
}

impl AsyncRead for WebSocketTunnel {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.get_mut().io.as_mut().poll_read(cx, buf)
    }
}

impl AsyncWrite for WebSocketTunnel {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.get_mut().io.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.get_mut().io.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.get_mut().io.as_mut().poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        self.get_mut().io.as_mut().poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

/// What the gateway's relay receives when a session is taken: the IO that
/// faces the caller and, for an in-process owner, a signal that fires once
/// that owner is gone.
pub struct TunnelAttach {
    /// The caller-facing IO: an in-memory pipe to a [`WebSocketTunnel`], or
    /// the REST client's upgraded connection.
    pub io: Pin<Box<dyn TunnelIo>>,
    /// Fires when the [`WebSocketTunnel`] is dropped, whatever the state of
    /// the IO. `None` for a REST client, whose connection reports its end.
    pub owner: Option<TunnelOwner>,
}

impl std::fmt::Debug for TunnelAttach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelAttach")
            .field("owner", &self.owner.is_some())
            .finish_non_exhaustive()
    }
}

/// Resolves once the owner of a [`WebSocketTunnel`] dropped it.
///
/// The relay cannot learn this from the pipe while its write toward the
/// upstream is blocked: it reads the pipe only once that write completes.
#[derive(Debug)]
pub struct TunnelOwner(Option<oneshot::Receiver<()>>);

impl TunnelOwner {
    /// `Ready` once the owner is gone; keeps returning `Ready` after that.
    pub fn poll_gone(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some(rx) = self.0.as_mut() {
            std::task::ready!(Pin::new(rx).poll(cx)).ok();
            self.0 = None;
        }
        Poll::Ready(())
    }
}

/// The gateway's end of a [`WebSocketTunnelSlot`]: resolves with the
/// session's caller-facing IO when it is taken, or with `None` when every
/// copy of the slot was dropped untaken.
#[derive(Debug)]
pub struct TunnelAttachReceiver(oneshot::Receiver<TunnelAttach>);

impl Future for TunnelAttachReceiver {
    type Output = Option<TunnelAttach>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().0).poll(cx).map(Result::ok)
    }
}

/// Hands a session to an IO of the caller's choice: the gateway's REST
/// handler attaches the client's upgraded connection, so the relay copies
/// between it and the upstream directly.
#[derive(Debug)]
pub struct TunnelAttacher(oneshot::Sender<TunnelAttach>);

impl TunnelAttacher {
    /// Attach `io`. Does nothing when the session already ended.
    pub fn attach(self, io: impl TunnelIo) {
        let _ended = self.0.send(TunnelAttach {
            io: Box::pin(io),
            owner: None,
        });
    }
}

enum SlotState {
    /// A tunnel made beforehand (tests and stand-ins for the gateway).
    Ready(WebSocketTunnel),
    /// The gateway's relay waits for the session to be taken.
    Pending {
        attach: oneshot::Sender<TunnelAttach>,
        end: TunnelEnd,
    },
}

/// The response extension that holds a session until it is taken.
///
/// Cloning the extensions clones the slot, not the session: every clone sees
/// the same single session. Dropping every clone untaken ends the session.
#[derive(Clone)]
pub struct WebSocketTunnelSlot(Arc<Mutex<Option<SlotState>>>);

impl std::fmt::Debug for WebSocketTunnelSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("WebSocketTunnelSlot").finish()
    }
}

impl WebSocketTunnelSlot {
    /// A slot holding a ready `tunnel`.
    #[must_use]
    pub fn new(tunnel: WebSocketTunnel) -> Self {
        Self(Arc::new(Mutex::new(Some(SlotState::Ready(tunnel)))))
    }

    /// A slot for a session the gateway relays: the receiver resolves when
    /// the session is taken. `end` is the session's end-reason cell.
    #[must_use]
    pub fn pending(end: TunnelEnd) -> (Self, TunnelAttachReceiver) {
        let (attach, rx) = oneshot::channel();
        let slot = Self(Arc::new(Mutex::new(Some(SlotState::Pending {
            attach,
            end,
        }))));
        (slot, TunnelAttachReceiver(rx))
    }

    fn take_state(&self) -> Option<SlotState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Take the session as an in-process tunnel; `None` once it was taken.
    ///
    /// For a pending session the relay gets one end of a
    /// [`TUNNEL_BUFFER_BYTES`] pipe and the returned tunnel the other. When
    /// the relay already ended (an idle timeout before the take), the tunnel
    /// reads end-of-stream at once and carries the reason.
    #[must_use]
    pub fn take(&self) -> Option<WebSocketTunnel> {
        match self.take_state()? {
            SlotState::Ready(tunnel) => Some(tunnel),
            SlotState::Pending { attach, end } => {
                let (caller_end, relay_end) = tokio::io::duplex(TUNNEL_BUFFER_BYTES);
                let (owner_tx, owner_rx) = oneshot::channel();
                let _ended = attach.send(TunnelAttach {
                    io: Box::pin(relay_end),
                    owner: Some(TunnelOwner(Some(owner_rx))),
                });
                let mut tunnel = WebSocketTunnel::new(caller_end, end);
                tunnel.owner = Some(owner_tx);
                Some(tunnel)
            }
        }
    }

    /// Take a pending session to attach an IO of the caller's choice; `None`
    /// once it was taken, and for a ready tunnel.
    #[must_use]
    pub fn take_attacher(&self) -> Option<TunnelAttacher> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.take()? {
            SlotState::Pending { attach, .. } => Some(TunnelAttacher(attach)),
            ready @ SlotState::Ready(_) => {
                *guard = Some(ready);
                None
            }
        }
    }
}

/// Why a session could not be taken from a proxy response.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WebSocketUpgradeError {
    /// The response is not `101 Switching Protocols`. It is returned whole:
    /// for an upstream's own refusal it carries the upstream status, headers,
    /// a bounded body and [`ErrorSource::Upstream`](crate::api::ErrorSource).
    #[error("expected 101 Switching Protocols, got {}", response.status())]
    NotSwitchingProtocols {
        /// The response as received.
        response: Box<http::Response<Body>>,
    },
    /// The 101 response carries no tunnel (it did not come from the gateway's
    /// `proxy_request`).
    #[error("the 101 response carries no WebSocket tunnel")]
    NoTunnel,
    /// The tunnel was already taken from this response or a clone of its
    /// extensions.
    #[error("the WebSocket tunnel was already taken from this response")]
    AlreadyTaken,
    /// The 101 response has no `Sec-WebSocket-Accept`.
    #[error("the 101 response has no Sec-WebSocket-Accept header")]
    MissingAccept,
    /// `Sec-WebSocket-Accept` does not match the key that was sent.
    #[error("Sec-WebSocket-Accept does not match the Sec-WebSocket-Key sent")]
    InvalidAccept,
    /// The upstream selected a subprotocol the request did not offer.
    #[error("the upstream selected subprotocol {protocol:?}, which was not offered")]
    UnexpectedProtocol {
        /// The selected subprotocol.
        protocol: String,
    },
    /// The upstream negotiated a WebSocket extension (for example
    /// `permessage-deflate`) the SDK codec does not implement. Every frame
    /// after the 101 would be misread, so no stream is returned.
    #[error("the upstream negotiated an unsupported WebSocket extension: {extensions}")]
    UnsupportedExtension {
        /// The `Sec-WebSocket-Extensions` value of the 101.
        extensions: String,
    },
}

#[cfg(test)]
#[path = "tunnel_tests.rs"]
mod tunnel_tests;
