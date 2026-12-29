//! Client-role WebSocket codec over a [`WebSocketTunnel`], and the helper that
//! builds the upgrade request and checks the 101.
//!
//! The gateway relays bytes; this module turns them into whole messages. A
//! fragmented message is reassembled before it is returned, and control
//! messages (Ping, Pong, Close) come out on their own, in order.

use std::future::Future as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use futures_util::FutureExt as _;
use futures_util::sink::Sink;
use tokio_tungstenite::tungstenite::{self, Message, protocol::Role};

use crate::body::Body;
use crate::error::{StreamingError, WebSocketLimitKind};
use crate::ws::message::{WebSocketCloseFrame, WebSocketMessage};
use crate::ws::tunnel::{
    TunnelEnd, TunnelEndReason, WebSocketTunnel, WebSocketUpgradeError, take_from_extensions,
};

/// Default largest incoming frame payload: 1 MiB.
pub const DEFAULT_MAX_FRAME_SIZE: usize = 1024 * 1024;
/// Default largest incoming reassembled message: 4 MiB.
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 4 * 1024 * 1024;
/// Default time allowed for sending a Close reply or Close 1009: 5 seconds.
pub const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bytes the codec gathers before writing them to the tunnel. A send waits
/// until the previous message is written, so the codec queues at most one
/// message beyond this.
const WRITE_BUFFER_SIZE: usize = 64 * 1024;

/// Largest header of a client frame: 2 bytes, an 8-byte length and a mask.
const MAX_FRAME_HEADER: usize = 14;

/// Maximum WebSocket control-frame payload, including any Close status code.
const MAX_CONTROL_PAYLOAD: usize = 125;

/// Limits of the client-role codec behind
/// [`WebSocketStream::from_response`](crate::WebSocketStream::from_response).
///
/// The byte tunnel itself applies none of these.
///
/// Outgoing messages are bounded too: a Text or Binary payload over
/// `max_message_size` is refused by `send` with
/// [`StreamingError::WebSocketTooLarge`] and nothing is written. The codec
/// then holds at most 64 KiB of written-out data plus one message, so a send
/// of a legal message waits while the upstream reads slowly instead of
/// growing a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct WebSocketConfig {
    /// Largest payload of one incoming frame, inclusive. Default
    /// [`DEFAULT_MAX_FRAME_SIZE`].
    pub max_frame_size: usize,
    /// Largest incoming message after reassembling its fragments, and largest
    /// outgoing message, inclusive. Default [`DEFAULT_MAX_MESSAGE_SIZE`].
    pub max_message_size: usize,
    /// How long the codec tries to send a Close reply or Close 1009 before
    /// dropping the session. Default [`DEFAULT_CLOSE_TIMEOUT`].
    pub close_timeout: Duration,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            close_timeout: DEFAULT_CLOSE_TIMEOUT,
        }
    }
}

impl WebSocketConfig {
    /// The default limits.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the largest incoming frame payload.
    #[must_use]
    pub fn with_max_frame_size(mut self, bytes: usize) -> Self {
        self.max_frame_size = bytes;
        self
    }

    /// Set the largest incoming reassembled message.
    #[must_use]
    pub fn with_max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = bytes;
        self
    }

    /// Set the time allowed for sending a Close reply or Close 1009.
    #[must_use]
    pub fn with_close_timeout(mut self, timeout: Duration) -> Self {
        self.close_timeout = timeout;
        self
    }

    fn codec(self) -> tungstenite::protocol::WebSocketConfig {
        tungstenite::protocol::WebSocketConfig::default()
            .write_buffer_size(WRITE_BUFFER_SIZE)
            // A finite bound instead of the codec's unbounded default. `send`
            // refuses larger messages first and waits for the buffer to drain
            // below `WRITE_BUFFER_SIZE` before it queues the next one, so a
            // legal message always fits.
            .max_write_buffer_size(
                WRITE_BUFFER_SIZE
                    .saturating_add(self.max_message_size)
                    .saturating_add(MAX_FRAME_HEADER),
            )
            .max_frame_size(Some(self.max_frame_size))
            .max_message_size(Some(self.max_message_size))
    }
}

// ---------------------------------------------------------------------------
// Handshake helper
// ---------------------------------------------------------------------------

/// Builds a WebSocket upgrade request for
/// [`ServiceGatewayClientV1::proxy_request`](crate::ServiceGatewayClientV1::proxy_request)
/// and checks the upstream's 101 against it.
///
/// ```ignore
/// let (mut req, handshake) =
///     WebSocketHandshake::request("/openai/v1/realtime?model=gpt-realtime".parse()?, &[])?;
/// req.headers_mut().insert("openai-beta", "realtime=v1".parse()?);
/// let resp = gateway.proxy_request(ctx, req).await?;
/// let ws = match handshake.into_stream(resp) {
///     Ok(ws) => ws,
///     Err(WebSocketUpgradeError::NotSwitchingProtocols { response }) => {
///         // The upstream's own status, headers and bounded body: fall back.
///         return fallback(*response);
///     }
///     Err(other) => return Err(other.into()),
/// };
/// ```
#[derive(Debug, Clone)]
pub struct WebSocketHandshake {
    key: String,
    protocols: Vec<String>,
}

impl WebSocketHandshake {
    /// Build a `GET` with an empty body and the upgrade headers: `Upgrade:
    /// websocket`, `Connection: Upgrade`, `Sec-WebSocket-Version: 13`, a fresh
    /// `Sec-WebSocket-Key` and, when `protocols` is not empty,
    /// `Sec-WebSocket-Protocol`. `uri` follows the `proxy_request`
    /// convention, `/{alias}/{path}?query`. Add headers such as `OpenAI-Beta`
    /// or [`SECRET_REF_HEADER`](crate::SECRET_REF_HEADER) to the returned
    /// request; do not offer `Sec-WebSocket-Extensions`, which the codec does
    /// not implement.
    ///
    /// # Errors
    ///
    /// When a protocol is not a valid header value.
    pub fn request(
        uri: http::Uri,
        protocols: &[&str],
    ) -> Result<(http::Request<Body>, Self), http::Error> {
        let key = tungstenite::handshake::client::generate_key();
        let mut builder = http::Request::builder()
            .method(http::Method::GET)
            .uri(uri)
            .header(http::header::UPGRADE, "websocket")
            .header(http::header::CONNECTION, "Upgrade")
            .header(http::header::SEC_WEBSOCKET_VERSION, "13")
            .header(http::header::SEC_WEBSOCKET_KEY, key.as_str());
        if !protocols.is_empty() {
            builder = builder.header(http::header::SEC_WEBSOCKET_PROTOCOL, protocols.join(", "));
        }
        let req = builder.body(Body::Empty)?;
        Ok((
            req,
            Self {
                key,
                protocols: protocols.iter().map(|p| (*p).to_owned()).collect(),
            },
        ))
    }

    /// The `Sec-WebSocket-Key` sent.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Check a response against this request: it is a `101`, it carries
    /// exactly one `Sec-WebSocket-Accept` and it matches the key, at most one
    /// subprotocol was selected and it was offered, and no extension was
    /// negotiated. Returns the response, with the session still in it.
    ///
    /// [`Self::into_tunnel`] and [`Self::into_stream`] call this; the plain
    /// `from_response` constructors do not, since they have no key.
    ///
    /// # Errors
    ///
    /// [`WebSocketUpgradeError::NotSwitchingProtocols`] with the response
    /// itself (status, headers, body and extensions) when it is not a 101,
    /// [`WebSocketUpgradeError::MissingAccept`],
    /// [`WebSocketUpgradeError::InvalidAccept`] (also for a repeated header),
    /// [`WebSocketUpgradeError::UnexpectedProtocol`] (also for a repeated
    /// header or a list) or [`WebSocketUpgradeError::UnsupportedExtension`].
    pub fn verify(
        &self,
        resp: http::Response<Body>,
    ) -> Result<http::Response<Body>, WebSocketUpgradeError> {
        let resp = require_switching(resp)?;
        let headers = resp.headers();
        let mut accepts = headers.get_all(http::header::SEC_WEBSOCKET_ACCEPT).iter();
        let accept = accepts.next().ok_or(WebSocketUpgradeError::MissingAccept)?;
        let expected = tungstenite::handshake::derive_accept_key(self.key.as_bytes());
        if accepts.next().is_some() || accept.as_bytes() != expected.as_bytes() {
            return Err(WebSocketUpgradeError::InvalidAccept);
        }
        let mut selected_all = headers.get_all(http::header::SEC_WEBSOCKET_PROTOCOL).iter();
        if let Some(selected) = selected_all.next() {
            let selected = selected.to_str().unwrap_or("<non-ASCII>").trim();
            if let Some(extra) = selected_all.next() {
                return Err(WebSocketUpgradeError::UnexpectedProtocol {
                    protocol: format!(
                        "{selected}, {}",
                        extra.to_str().unwrap_or("<non-ASCII>").trim()
                    ),
                });
            }
            if !self.protocols.iter().any(|p| p == selected) {
                return Err(WebSocketUpgradeError::UnexpectedProtocol {
                    protocol: selected.to_owned(),
                });
            }
        }
        check_no_extension(&resp)?;
        Ok(resp)
    }

    /// Check the 101 ([`Self::verify`]) and take the byte tunnel.
    ///
    /// # Errors
    ///
    /// As [`WebSocketTunnel::from_response`] and [`Self::verify`].
    pub fn into_tunnel(
        self,
        resp: http::Response<Body>,
    ) -> Result<WebSocketTunnel, WebSocketUpgradeError> {
        let resp = self.verify(resp)?;
        take_from_extensions(resp.extensions())
    }

    /// Check the 101 ([`Self::verify`]) and take the session as a message
    /// stream with the default limits.
    ///
    /// # Errors
    ///
    /// As [`WebSocketTunnel::from_response`] and [`Self::verify`].
    pub fn into_stream(
        self,
        resp: http::Response<Body>,
    ) -> Result<crate::WebSocketStream, WebSocketUpgradeError> {
        self.into_stream_with_config(resp, WebSocketConfig::default())
    }

    /// As [`Self::into_stream`], with the given codec limits.
    ///
    /// # Errors
    ///
    /// As [`WebSocketTunnel::from_response`] and [`Self::verify`].
    pub fn into_stream_with_config(
        self,
        resp: http::Response<Body>,
        config: WebSocketConfig,
    ) -> Result<crate::WebSocketStream, WebSocketUpgradeError> {
        let resp = self.verify(resp)?;
        let tunnel = take_from_extensions(resp.extensions())?;
        Ok(framed(tunnel, config))
    }
}

/// Return `resp` unless it is not a 101.
fn require_switching(
    resp: http::Response<Body>,
) -> Result<http::Response<Body>, WebSocketUpgradeError> {
    if resp.status() == http::StatusCode::SWITCHING_PROTOCOLS {
        Ok(resp)
    } else {
        Err(WebSocketUpgradeError::NotSwitchingProtocols {
            response: Box::new(resp),
        })
    }
}

/// Refuse a 101 that negotiated any extension: the codec implements none.
fn check_no_extension(resp: &http::Response<Body>) -> Result<(), WebSocketUpgradeError> {
    let negotiated: Vec<&str> = resp
        .headers()
        .get_all(http::header::SEC_WEBSOCKET_EXTENSIONS)
        .iter()
        .map(|v| v.to_str().unwrap_or("<non-ASCII>").trim())
        .filter(|v| !v.is_empty())
        .collect();
    if negotiated.is_empty() {
        Ok(())
    } else {
        Err(WebSocketUpgradeError::UnsupportedExtension {
            extensions: negotiated.join(", "),
        })
    }
}

/// Take the session from an unchecked 101 as a message stream.
pub(crate) fn stream_from_response(
    resp: http::Response<Body>,
    config: WebSocketConfig,
) -> Result<crate::WebSocketStream, WebSocketUpgradeError> {
    let resp = require_switching(resp)?;
    check_no_extension(&resp)?;
    let tunnel = take_from_extensions(resp.extensions())?;
    Ok(framed(tunnel, config))
}

// ---------------------------------------------------------------------------
// Codec halves
// ---------------------------------------------------------------------------

type Codec = tokio_tungstenite::WebSocketStream<WebSocketTunnel>;

/// The codec both halves share. Locked only inside a poll, never across an
/// await, so a reading task and a writing task make progress side by side
/// (the codec keeps a separate waker per direction).
struct Shared {
    codec: Mutex<Option<Codec>>,
    /// The send half's task while its last poll was pending. Dropping the
    /// codec drops the IO it waits on, which wakes nobody, so
    /// [`Self::release`] wakes it.
    sink_waker: Mutex<Option<std::task::Waker>>,
    end: TunnelEnd,
    config: WebSocketConfig,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Option<Codec>> {
        self.codec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Drop the codec, and with it the tunnel, and wake a waiting sender so
    /// it sees the end.
    fn release(&self) {
        let codec = self.lock().take();
        drop(codec);
        let waker = self
            .sink_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn park_sink(&self, waker: &std::task::Waker) {
        *self
            .sink_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker.clone());
    }

    /// The error for a session that is over.
    fn closed_error(&self) -> StreamingError {
        match self.end.reason() {
            Some(reason) => reason_error(reason),
            None => StreamingError::WebSocketBridge {
                detail: "the WebSocket session is closed".into(),
            },
        }
    }
}

fn reason_error(reason: TunnelEndReason) -> StreamingError {
    match reason {
        TunnelEndReason::IdleTimeout => StreamingError::IdleTimeout,
        TunnelEndReason::GatewayStopping => StreamingError::ClosedByGateway,
    }
}

/// Wrap a tunnel in the client-role codec and split it into the stream's
/// raw sink and receiver.
fn framed(tunnel: WebSocketTunnel, config: WebSocketConfig) -> crate::WebSocketStream {
    let end = tunnel.end();
    // `from_raw_socket` does no IO; it is ready on its first poll.
    let codec = Codec::from_raw_socket(tunnel, Role::Client, Some(config.codec())).now_or_never();
    let shared = Arc::new(Shared {
        codec: Mutex::new(codec),
        sink_waker: Mutex::new(None),
        end,
        config,
    });
    let sink: crate::ws::WebSocketSink = Box::pin(CodecSink {
        shared: Arc::clone(&shared),
    });
    let receiver: crate::ws::WebSocketReceiver = Box::pin(CodecReceiver {
        shared,
        phase: Phase::Open,
        peer_closed: false,
    });
    (sink, receiver).into()
}

fn to_tungstenite(msg: WebSocketMessage) -> Message {
    match msg {
        WebSocketMessage::Text(text) => Message::text(text),
        WebSocketMessage::Binary(data) => Message::binary(data),
        WebSocketMessage::Ping(data) => Message::Ping(data.into()),
        WebSocketMessage::Pong(data) => Message::Pong(data.into()),
        WebSocketMessage::Close(frame) => {
            Message::Close(frame.map(|f| tungstenite::protocol::CloseFrame {
                code: f.code.into(),
                reason: f.reason.into(),
            }))
        }
    }
}

fn from_tungstenite(msg: Message) -> Option<WebSocketMessage> {
    Some(match msg {
        Message::Text(text) => WebSocketMessage::Text(text.as_str().to_owned()),
        Message::Binary(data) => WebSocketMessage::Binary(data.to_vec()),
        Message::Ping(data) => WebSocketMessage::Ping(data.to_vec()),
        Message::Pong(data) => WebSocketMessage::Pong(data.to_vec()),
        Message::Close(frame) => WebSocketMessage::Close(frame.map(|f| WebSocketCloseFrame {
            code: f.code.into(),
            reason: f.reason.as_str().to_owned(),
        })),
        // Raw frames are only produced when writing.
        Message::Frame(_) => return None,
    })
}

fn codec_error(e: tungstenite::Error) -> StreamingError {
    StreamingError::WebSocketBridge {
        detail: e.to_string(),
    }
}

/// Send half of the codec.
struct CodecSink {
    shared: Arc<Shared>,
}

impl CodecSink {
    fn poll_with(
        &self,
        waker: Option<&std::task::Waker>,
        f: impl FnOnce(Pin<&mut Codec>) -> Poll<Result<(), tungstenite::Error>>,
    ) -> Poll<Result<(), StreamingError>> {
        let mut guard = self.shared.lock();
        let Some(codec) = guard.as_mut() else {
            return Poll::Ready(Err(self.shared.closed_error()));
        };
        let poll = f(Pin::new(codec));
        if poll.is_pending()
            && let Some(waker) = waker
        {
            // Under the codec lock, so `release` cannot slip in between.
            self.shared.park_sink(waker);
        }
        drop(guard);
        poll.map_err(|e| match e {
            tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
                self.shared.closed_error()
            }
            tungstenite::Error::Io(_) if self.shared.end.reason().is_some() => {
                self.shared.closed_error()
            }
            other => codec_error(other),
        })
    }
}

impl Sink<WebSocketMessage> for CodecSink {
    type Error = StreamingError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.shared.end.reason().is_some() {
            return Poll::Ready(Err(self.shared.closed_error()));
        }
        let waker = cx.waker().clone();
        self.poll_with(Some(&waker), |c| c.poll_ready(cx))
    }

    fn start_send(self: Pin<&mut Self>, item: WebSocketMessage) -> Result<(), Self::Error> {
        if self.shared.end.reason().is_some() {
            return Err(self.shared.closed_error());
        }
        let (size, limit, kind) = match &item {
            WebSocketMessage::Text(text) => (
                text.len(),
                self.shared.config.max_message_size,
                WebSocketLimitKind::Message,
            ),
            WebSocketMessage::Binary(data) => (
                data.len(),
                self.shared.config.max_message_size,
                WebSocketLimitKind::Message,
            ),
            WebSocketMessage::Ping(data) | WebSocketMessage::Pong(data) => {
                (data.len(), MAX_CONTROL_PAYLOAD, WebSocketLimitKind::Frame)
            }
            WebSocketMessage::Close(frame) => (
                frame.as_ref().map_or(0, |f| 2 + f.reason.len()),
                MAX_CONTROL_PAYLOAD,
                WebSocketLimitKind::Frame,
            ),
        };
        if size > limit {
            return Err(StreamingError::WebSocketTooLarge { kind, size, limit });
        }
        match self.poll_with(None, |c| Poll::Ready(c.start_send(to_tungstenite(item)))) {
            Poll::Ready(result) => result,
            Poll::Pending => Err(StreamingError::WebSocketBridge {
                detail: "the codec did not accept the message".into(),
            }),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let waker = cx.waker().clone();
        self.poll_with(Some(&waker), |c| c.poll_flush(cx))
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let waker = cx.waker().clone();
        self.poll_with(Some(&waker), |c| c.poll_close(cx))
    }
}

/// Where the receive half is.
enum Phase {
    /// Reading messages.
    Open,
    /// The peer sent Close. Flush the codec's reply before handing the
    /// message to the caller, which may stop polling as soon as it sees Close.
    Replying {
        message: Option<WebSocketMessage>,
        deadline: Pin<Box<tokio::time::Sleep>>,
    },
    /// An incoming frame or message exceeded a limit: sending Close 1009,
    /// bounded by `deadline`, before returning `error`.
    Closing {
        error: Option<StreamingError>,
        sent: bool,
        deadline: Pin<Box<tokio::time::Sleep>>,
    },
    /// The session is over; `reported` once the gateway's end reason (if
    /// any) was returned.
    Ended { reported: bool },
}

/// Receive half of the codec.
struct CodecReceiver {
    shared: Arc<Shared>,
    phase: Phase,
    /// The peer's Close was returned. What fails after it (the reply Close
    /// meeting a connection the upstream already closed) ends the stream
    /// without an error.
    peer_closed: bool,
}

/// The limit error for a frame or message of `size` over `max_size`. The
/// codec reports both with the limit it hit; when both limits are equal the
/// error says `Message`.
fn too_large(config: &WebSocketConfig, size: usize, max_size: usize) -> StreamingError {
    let kind = if max_size == config.max_frame_size && max_size != config.max_message_size {
        WebSocketLimitKind::Frame
    } else {
        WebSocketLimitKind::Message
    };
    StreamingError::WebSocketTooLarge {
        kind,
        size,
        limit: max_size,
    }
}

/// Try to send Close 1009; `Ready` once sent, failed, or impossible.
fn poll_close_1009(shared: &Shared, cx: &mut Context<'_>, sent: &mut bool) -> Poll<()> {
    let mut guard = shared.lock();
    {
        let Some(codec) = guard.as_mut() else {
            return Poll::Ready(());
        };
        let mut codec = Pin::new(codec);
        if !*sent {
            match codec.as_mut().poll_ready(cx) {
                Poll::Ready(Ok(())) => {
                    let frame = tungstenite::protocol::CloseFrame {
                        code: tungstenite::protocol::frame::coding::CloseCode::Size,
                        reason: "message too big".into(),
                    };
                    if codec
                        .as_mut()
                        .start_send(Message::Close(Some(frame)))
                        .is_err()
                    {
                        return Poll::Ready(());
                    }
                    *sent = true;
                }
                Poll::Ready(Err(_)) => return Poll::Ready(()),
                Poll::Pending => return Poll::Pending,
            }
        }
        codec.poll_flush(cx).map(|_| ())
    }
}

/// Flush the queued reply, retaining the peer Close across pending writes.
fn poll_close_reply(
    shared: &Shared,
    cx: &mut Context<'_>,
    deadline: Pin<&mut tokio::time::Sleep>,
) -> Poll<Phase> {
    let flush = {
        let mut guard = shared.lock();
        guard.as_mut().map(|codec| Pin::new(codec).poll_flush(cx))
    };
    match flush {
        Some(Poll::Ready(Ok(()))) => Poll::Ready(Phase::Open),
        Some(Poll::Pending) if deadline.poll(cx).is_pending() => Poll::Pending,
        _ => {
            shared.release();
            Poll::Ready(Phase::Ended { reported: false })
        }
    }
}

impl Stream for CodecReceiver {
    type Item = Result<WebSocketMessage, StreamingError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match &mut this.phase {
                Phase::Open => {
                    let mut guard = this.shared.lock();
                    let Some(codec) = guard.as_mut() else {
                        drop(guard);
                        this.phase = Phase::Ended { reported: false };
                        continue;
                    };
                    match Pin::new(codec).poll_next(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Some(Ok(msg))) => {
                            if let Some(msg) = from_tungstenite(msg) {
                                if matches!(msg, WebSocketMessage::Close(_)) {
                                    this.phase = Phase::Replying {
                                        message: Some(msg),
                                        deadline: Box::pin(tokio::time::sleep(
                                            this.shared.config.close_timeout,
                                        )),
                                    };
                                    continue;
                                }
                                return Poll::Ready(Some(Ok(msg)));
                            }
                        }
                        Poll::Ready(Some(Err(tungstenite::Error::Capacity(
                            tungstenite::error::CapacityError::MessageTooLong { size, max_size },
                        )))) => {
                            drop(guard);
                            let error = too_large(&this.shared.config, size, max_size);
                            this.phase = Phase::Closing {
                                error: Some(error),
                                sent: false,
                                deadline: Box::pin(tokio::time::sleep(
                                    this.shared.config.close_timeout,
                                )),
                            };
                        }
                        Poll::Ready(
                            None
                            | Some(Err(
                                tungstenite::Error::ConnectionClosed
                                | tungstenite::Error::AlreadyClosed,
                            )),
                        ) => {
                            drop(guard);
                            this.shared.release();
                            this.phase = Phase::Ended { reported: false };
                        }
                        Poll::Ready(Some(Err(_))) if this.peer_closed => {
                            drop(guard);
                            this.shared.release();
                            this.phase = Phase::Ended { reported: false };
                        }
                        Poll::Ready(Some(Err(e))) => {
                            // The tunnel or the peer broke the protocol: the
                            // session is over.
                            drop(guard);
                            this.shared.release();
                            this.phase = Phase::Ended { reported: true };
                            let err = match this.shared.end.reason() {
                                Some(reason) => reason_error(reason),
                                None => codec_error(e),
                            };
                            return Poll::Ready(Some(Err(err)));
                        }
                    }
                }
                Phase::Replying { message, deadline } => {
                    let Poll::Ready(next) = poll_close_reply(&this.shared, cx, deadline.as_mut())
                    else {
                        return Poll::Pending;
                    };
                    let message = message.take();
                    this.phase = next;
                    this.peer_closed = true;
                    return Poll::Ready(message.map(Ok));
                }
                Phase::Closing {
                    error,
                    sent,
                    deadline,
                } => {
                    let done = poll_close_1009(&this.shared, cx, sent);
                    if done.is_pending() && deadline.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    let error = error.take();
                    // Drop the codec and with it the tunnel: the gateway then
                    // ends the session even if the Close never went out.
                    this.shared.release();
                    this.phase = Phase::Ended { reported: true };
                    return Poll::Ready(Some(Err(
                        error.unwrap_or_else(|| this.shared.closed_error())
                    )));
                }
                Phase::Ended { reported } => {
                    if !*reported {
                        *reported = true;
                        if let Some(reason) = this.shared.end.reason() {
                            return Poll::Ready(Some(Err(reason_error(reason))));
                        }
                    }
                    return Poll::Ready(None);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;
