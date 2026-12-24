use std::future::{Future as _, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use super::streaming::StreamSignal;
use bytes::{Buf, Bytes};
use oagw_sdk::ws::{
    TunnelAttach, TunnelAttachReceiver, TunnelEnd as EndCell, TunnelEndReason, TunnelOwner,
    WebSocketTunnelSlot,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tracing::{debug, warn};

use crate::domain::ports::OagwMetricsPort;
use crate::domain::ports::metric_labels::StreamOutcome;

// ---------------------------------------------------------------------------
// Close frames
// ---------------------------------------------------------------------------

/// RFC 6455 §7.4.1 status code for "Going Away".
const CLOSE_GOING_AWAY: u16 = 1001;

/// Reason text paired with [`CLOSE_GOING_AWAY`].
const CLOSE_GOING_AWAY_REASON: &str = "Going Away";

/// Payload length of the Close frame: 2 status bytes plus the reason.
///
/// Const-evaluated, so the 125-byte control-frame ceiling (RFC 6455 §5.5) is a
/// compile-time guarantee rather than a runtime check.
const CLOSE_PAYLOAD_LEN: u8 = {
    let len = 2 + CLOSE_GOING_AWAY_REASON.len();
    assert!(len <= 125, "close payload exceeds the control-frame limit");
    len as u8
};

/// Serialise the Close frame the gateway sends when it tears a tunnel down.
///
/// This is frame *construction* of one fixed shape. Nothing about the frame is
/// parameterised except masking, because the gateway only ever originates one
/// close code: 1001 on idle timeout or shutdown. A peer's own Close is relayed
/// verbatim by the byte copy and never passes through here.
///
/// `mask` must be `Some` for frames sent toward the upstream — the gateway is
/// the client on that leg, and RFC 6455 §5.3 requires client-to-server frames
/// be masked — and `None` for frames sent toward the caller.
fn going_away_frame(mask: Option<[u8; 4]>) -> Vec<u8> {
    let capacity = 2 + mask.map_or(0, |_| 4) + usize::from(CLOSE_PAYLOAD_LEN);
    let mut frame = Vec::with_capacity(capacity);
    frame.push(0x88); // FIN | Close

    // Streamed straight into `frame`, so the payload is never materialised
    // separately.
    let payload_bytes = CLOSE_GOING_AWAY
        .to_be_bytes()
        .into_iter()
        .chain(CLOSE_GOING_AWAY_REASON.bytes());

    match mask {
        Some(key) => {
            frame.push(0x80 | CLOSE_PAYLOAD_LEN);
            frame.extend_from_slice(&key);
            frame.extend(payload_bytes.enumerate().map(|(i, b)| b ^ key[i % 4]));
        }
        None => {
            frame.push(CLOSE_PAYLOAD_LEN);
            frame.extend(payload_bytes);
        }
    }
    frame
}

/// Generate a 4-byte mask key using OS-seeded randomness.
///
/// Uses `RandomState` (SipHash with OS-random seeds) per thread, hashing
/// an atomic counter through it. Satisfies RFC 6455 §5.3 requirement that
/// mask keys be chosen unpredictably.
fn rand_mask_key() -> [u8; 4] {
    use std::hash::{BuildHasher, Hasher};

    thread_local! {
        static HASHER_STATE: std::collections::hash_map::RandomState =
            std::collections::hash_map::RandomState::new();
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    HASHER_STATE.with(|state| {
        let mut hasher = state.build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        (hasher.finish() as u32).to_ne_bytes()
    })
}

// ---------------------------------------------------------------------------
// Leftover prefix
// ---------------------------------------------------------------------------

/// Wraps the upstream leg so bytes already pulled off it are read back first.
///
/// Parsing the 101 response can consume past the header boundary. Those bytes
/// are upstream's, so prefixing them onto upstream's *read* side puts them
/// ahead of everything upstream sends next by construction, and delivers them
/// through the relay — inside its idle timeout, shutdown arm and teardown —
/// instead of via a separate unbounded write before the relay starts.
struct PrefixedReader<R> {
    prefix: Bytes,
    inner: R,
}

impl<R> PrefixedReader<R> {
    fn new(prefix: Bytes, inner: R) -> Self {
        Self { prefix, inner }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for PrefixedReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.prefix.is_empty() {
            let n = this.prefix.len().min(buf.remaining());
            buf.put_slice(&this.prefix[..n]);
            this.prefix.advance(n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for PrefixedReader<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------
// Frame boundaries
// ---------------------------------------------------------------------------

/// Follows the frame boundaries of the bytes a pump has written, from frame
/// headers alone (RFC 6455 §5.2): payloads are skipped by length, never read,
/// and nothing is changed.
///
/// The relay forwards bytes as they come. It needs to know where a frame ends
/// only at teardown, so that the Close it adds starts on a frame boundary
/// instead of in the middle of a frame a peer is still receiving.
#[derive(Debug, Default)]
struct FrameTracker {
    header: [u8; 14],
    /// Header bytes seen of the frame in progress; 0 between frames and in a
    /// payload.
    have: usize,
    /// Payload bytes still to come of the frame in progress.
    payload_left: u64,
}

impl FrameTracker {
    /// Length of the header in progress, once its first two bytes are known.
    fn header_len(&self) -> usize {
        if self.have < 2 {
            return 2;
        }
        let ext = match self.header[1] & 0x7f {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let mask = if self.header[1] & 0x80 == 0 { 0 } else { 4 };
        2 + ext + mask
    }

    fn payload_len(&self) -> u64 {
        match self.header[1] & 0x7f {
            126 => u64::from(u16::from_be_bytes([self.header[2], self.header[3]])),
            127 => {
                let mut len = [0u8; 8];
                len.copy_from_slice(&self.header[2..10]);
                u64::from_be_bytes(len)
            }
            n => u64::from(n),
        }
    }

    /// Account for `data`, written after everything accounted so far.
    fn advance(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.payload_left > 0 {
                let take = usize::try_from(self.payload_left)
                    .unwrap_or(usize::MAX)
                    .min(data.len());
                self.payload_left -= take as u64;
                data = &data[take..];
                continue;
            }
            self.header[self.have] = data[0];
            self.have += 1;
            data = &data[1..];
            if self.have >= 2 && self.have == self.header_len() {
                self.payload_left = self.payload_len();
                self.have = 0;
            }
        }
    }

    /// Bytes that can be written before the next point that may be a frame
    /// boundary: 0 at a boundary. Mid-header it is the rest of the header
    /// (the payload length is not known yet), so the caller asks again.
    fn bytes_to_boundary(&self) -> u64 {
        if self.payload_left > 0 {
            self.payload_left
        } else if self.have > 0 {
            (self.header_len() - self.have) as u64
        } else {
            0
        }
    }
}

// ---------------------------------------------------------------------------
// One direction of the relay
// ---------------------------------------------------------------------------

/// Bytes a pump reads in one go.
const COPY_BUFFER_BYTES: usize = 16 * 1024;

/// A failure on one side of a pump.
#[derive(Debug)]
enum PumpError {
    /// Reading the source failed.
    Read(std::io::Error),
    /// Writing the destination failed.
    Write(std::io::Error),
}

/// Copies one direction of the tunnel.
///
/// Its buffer lives in the struct, not in a future, so stopping the copy loses
/// nothing: the teardown continues from the exact byte the copy reached.
struct Pump<R, W> {
    reader: R,
    writer: W,
    buf: Box<[u8]>,
    start: usize,
    end: usize,
    read_eof: bool,
    shut_down: bool,
    tracker: FrameTracker,
    moved: u64,
    /// Since when the current write has been waiting; `None` while writes
    /// complete.
    blocked_since: Option<tokio::time::Instant>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Pump<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            buf: vec![0u8; COPY_BUFFER_BYTES].into_boxed_slice(),
            start: 0,
            end: 0,
            read_eof: false,
            shut_down: false,
            tracker: FrameTracker::default(),
            moved: 0,
            blocked_since: None,
        }
    }

    /// Write `buf[start..start + len]`; `Ready(Ok(()))` once some was written.
    fn poll_write_some(&mut self, cx: &mut Context<'_>, len: usize) -> Poll<Result<(), PumpError>> {
        let chunk = &self.buf[self.start..self.start + len];
        match Pin::new(&mut self.writer).poll_write(cx, chunk) {
            Poll::Ready(Ok(0)) => {
                Poll::Ready(Err(PumpError::Write(std::io::ErrorKind::WriteZero.into())))
            }
            Poll::Ready(Ok(n)) => {
                self.tracker.advance(&self.buf[self.start..self.start + n]);
                self.start += n;
                self.moved += n as u64;
                self.blocked_since = None;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(PumpError::Write(e))),
            Poll::Pending => {
                self.blocked_since
                    .get_or_insert_with(tokio::time::Instant::now);
                Poll::Pending
            }
        }
    }

    /// Read into the empty buffer; `Ready(Ok(true))` when bytes arrived,
    /// `Ready(Ok(false))` at end-of-stream.
    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, PumpError>> {
        let mut rb = ReadBuf::new(&mut self.buf);
        match Pin::new(&mut self.reader).poll_read(cx, &mut rb) {
            Poll::Ready(Ok(())) => {
                let n = rb.filled().len();
                if n == 0 {
                    self.read_eof = true;
                    Poll::Ready(Ok(false))
                } else {
                    self.start = 0;
                    self.end = n;
                    Poll::Ready(Ok(true))
                }
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(PumpError::Read(e))),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Copy until end-of-stream, then half-close the destination.
    ///
    /// `Ready(Ok(()))` once done. Every read that brings bytes updates
    /// `last_activity`: bytes waiting in a buffer are not activity.
    fn poll_copy(
        &mut self,
        cx: &mut Context<'_>,
        last_activity: &mut tokio::time::Instant,
    ) -> Poll<Result<(), PumpError>> {
        loop {
            if self.start < self.end {
                let len = self.end - self.start;
                std::task::ready!(self.poll_write_some(cx, len))?;
                continue;
            }
            if self.read_eof {
                if !self.shut_down {
                    std::task::ready!(Pin::new(&mut self.writer).poll_shutdown(cx))
                        .map_err(PumpError::Write)?;
                    self.shut_down = true;
                }
                return Poll::Ready(Ok(()));
            }
            match self.poll_fill(cx) {
                Poll::Ready(Ok(true)) => *last_activity = tokio::time::Instant::now(),
                Poll::Ready(Ok(false)) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => {
                    // Nothing to read: push out what was written.
                    if let Poll::Ready(Err(e)) = Pin::new(&mut self.writer).poll_flush(cx) {
                        return Poll::Ready(Err(PumpError::Write(e)));
                    }
                    return Poll::Pending;
                }
            }
        }
    }

    /// Write on until the destination is at a frame boundary, reading more
    /// from the source when the frame in flight needs it; bytes past the
    /// boundary are dropped. `Ready(true)` at a boundary, `Ready(false)` when
    /// the frame cannot be completed (the source ended or failed).
    fn poll_to_boundary(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, PumpError>> {
        loop {
            let cap = self.tracker.bytes_to_boundary();
            if cap == 0 {
                return Poll::Ready(Ok(true));
            }
            if self.start < self.end {
                let len = usize::try_from(cap)
                    .unwrap_or(usize::MAX)
                    .min(self.end - self.start);
                std::task::ready!(self.poll_write_some(cx, len))?;
                continue;
            }
            if self.read_eof {
                return Poll::Ready(Ok(false));
            }
            match std::task::ready!(self.poll_fill(cx)) {
                Ok(true) => {}
                Ok(false) | Err(_) => return Poll::Ready(Ok(false)),
            }
        }
    }

    /// Finish the frame in flight, send `frame` (a Close) and half-close.
    /// Unbounded: the caller bounds it.
    async fn finish_with_close(&mut self, frame: &[u8], side: &'static str) {
        if self.shut_down {
            return;
        }
        match poll_fn(|cx| self.poll_to_boundary(cx)).await {
            Ok(true) => {
                if let Err(e) = self.writer.write_all(frame).await {
                    debug!(error = %e, side, "failed to announce Close 1001");
                    return;
                }
            }
            Ok(false) | Err(_) => {
                debug!(
                    side,
                    "frame in flight cannot be completed; closing without Close 1001"
                );
            }
        }
        if let Err(e) = self.writer.flush().await {
            debug!(error = %e, side, "failed to flush before half-close");
            return;
        }
        if let Err(e) = self.writer.shutdown().await {
            debug!(error = %e, side, "failed to half-close");
        }
        self.shut_down = true;
    }
}

// ---------------------------------------------------------------------------
// Opaque relay
// ---------------------------------------------------------------------------

/// Which peer reached end-of-stream first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TunnelEnd {
    /// The caller disconnected first — the ordinary ending.
    Client,
    /// The upstream went away under a live caller — abnormal, worth a warning.
    Upstream,
    /// Neither half reported end-of-stream (the copy ended some other way).
    Unknown,
}

/// Outcome of the relay loop.
#[derive(Debug)]
pub(crate) enum RelayOutcome {
    /// Either side ended the tunnel; carries the byte tallies.
    Closed {
        /// Bytes relayed from the client to the upstream.
        to_upstream: u64,
        /// Bytes relayed from the upstream to the client.
        to_client: u64,
        /// Which side ended the tunnel.
        ended_by: TunnelEnd,
    },
    /// No bytes moved in either direction, or a write stayed blocked, for
    /// the idle timeout.
    IdleTimeout,
    /// The gateway is stopping (gear stop or runtime shutdown).
    Shutdown,
    /// IO error on either half.
    Error(std::io::Error),
}

/// Configuration for the relay loop.
struct RelayConfig {
    /// Bytes already read off the upstream leg while parsing the 101 response.
    /// Delivered to the caller ahead of anything upstream sends next.
    leftover: Bytes,
    idle_timeout: Duration,
    close_timeout: Duration,
    stopped: StreamSignal,
    /// Where the relay records why it ended the tunnel, before it sends
    /// Close 1001.
    end: EndCell,
    /// When the session started (the 101): the idle timeout counts from
    /// here, also while the session waits to be taken.
    since: tokio::time::Instant,
}

/// What ended the copy phase of the relay.
enum CopyEnd {
    Closed(TunnelEnd),
    IdleTimeout,
    Shutdown,
    Error(std::io::Error),
}

/// Opaque bidirectional relay between the caller and the upstream tunnel.
///
/// After the 101 a WebSocket connection is just bytes, so frames are forwarded
/// verbatim and their payloads never parsed. That keeps masking, RSV bits
/// (`permessage-deflate`), fragmentation and unknown/reserved opcodes intact by
/// construction: a client-to-server frame arrives masked and leaves masked,
/// exactly as RFC 6455 §5.3 requires. Frame headers are followed only to put
/// the gateway's own Close on a frame boundary ([`FrameTracker`]).
///
/// Memory is bounded by the copy buffers, not by frame size — a huge frame
/// streams through instead of being materialised.
///
/// The session ends:
/// - when both sides reached end-of-stream; after the first one did, the
///   other direction gets `close_timeout` to finish;
/// - `close_timeout` after the caller is gone: its tunnel was dropped
///   (`owner`, seen even while the write toward the upstream is blocked) or
///   a write toward it failed. Bytes the caller wrote before that keep
///   flowing to the upstream until then;
/// - on the idle timeout: no bytes read from either side for
///   `idle_timeout`, or one write blocked for `idle_timeout` (a peer that
///   stopped reading cannot be kept alive by traffic the other way);
/// - when the gateway stops.
///
/// On the idle timeout and on stop, both directions independently get
/// `close_timeout` to finish the frame in flight, send Close 1001 and
/// half-close. With the caller already gone, only the upstream gets a Close,
/// within what is left of the `close_timeout` that started when it went: a
/// stop or an idle timeout does not extend it.
async fn relay<C, U>(
    client: C,
    upstream: U,
    mut owner: Option<TunnelOwner>,
    cfg: RelayConfig,
) -> RelayOutcome
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let RelayConfig {
        leftover,
        idle_timeout,
        close_timeout,
        stopped,
        end,
        since,
    } = cfg;

    let upstream = PrefixedReader::new(leftover, upstream);
    let (client_r, client_w) = tokio::io::split(client);
    let (upstream_r, upstream_w) = tokio::io::split(upstream);
    let mut to_upstream = Pump::new(client_r, upstream_w);
    let mut to_client = Pump::new(upstream_r, client_w);

    let stop = stopped.stopped();
    let mut stop = std::pin::pin!(stop);
    let mut last_activity = since;
    let mut timer = std::pin::pin!(tokio::time::sleep_until(last_activity + idle_timeout));
    let mut first_eof = TunnelEnd::Unknown;
    let mut half_closed_at: Option<tokio::time::Instant> = None;
    let mut caller_gone = false;

    let copy_end = poll_fn(|cx| {
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(CopyEnd::Shutdown);
        }
        loop {
            // Independent of the IO: a pump blocked on the upstream does not
            // read the pipe, so it would not see the drop.
            if !caller_gone
                && let Some(owner) = owner.as_mut()
                && owner.poll_gone(cx).is_ready()
            {
                caller_gone = true;
                if first_eof == TunnelEnd::Unknown {
                    first_eof = TunnelEnd::Client;
                }
            }
            if !to_upstream.shut_down {
                match to_upstream.poll_copy(cx, &mut last_activity) {
                    Poll::Ready(Ok(())) => {
                        if first_eof == TunnelEnd::Unknown {
                            first_eof = TunnelEnd::Client;
                        }
                    }
                    // Already known to be gone (a write toward it failed):
                    // its read side failing too is not another error.
                    Poll::Ready(Err(PumpError::Read(_))) if caller_gone => {
                        return Poll::Ready(CopyEnd::Closed(TunnelEnd::Client));
                    }
                    Poll::Ready(Err(PumpError::Read(e) | PumpError::Write(e))) => {
                        return Poll::Ready(CopyEnd::Error(e));
                    }
                    Poll::Pending => {}
                }
            }
            if !to_client.shut_down {
                match to_client.poll_copy(cx, &mut last_activity) {
                    Poll::Ready(Ok(())) => {
                        if first_eof == TunnelEnd::Unknown {
                            first_eof = TunnelEnd::Upstream;
                        }
                    }
                    // The caller's end is gone (dropped tunnel or REST
                    // client): the ordinary end of a session. Nothing more
                    // goes its way, but what it wrote before still drains
                    // toward the upstream, within `close_timeout`.
                    Poll::Ready(Err(PumpError::Write(e))) if is_gone(&e) => {
                        to_client.shut_down = true;
                        caller_gone = true;
                        if first_eof == TunnelEnd::Unknown {
                            first_eof = TunnelEnd::Client;
                        }
                    }
                    Poll::Ready(Err(PumpError::Read(e) | PumpError::Write(e))) => {
                        return Poll::Ready(CopyEnd::Error(e));
                    }
                    Poll::Pending => {}
                }
            }
            // With the caller gone, nothing the upstream sends has anywhere
            // to go: once the caller's bytes are out, the session is over.
            if to_upstream.shut_down && (to_client.shut_down || caller_gone) {
                return Poll::Ready(CopyEnd::Closed(first_eof));
            }
            let now = tokio::time::Instant::now();
            if (caller_gone || to_upstream.shut_down || to_client.shut_down)
                && half_closed_at.is_none()
            {
                half_closed_at = Some(now);
            }

            let mut idle_deadline = last_activity + idle_timeout;
            for blocked in [to_upstream.blocked_since, to_client.blocked_since]
                .into_iter()
                .flatten()
            {
                idle_deadline = idle_deadline.min(blocked + idle_timeout);
            }
            let half_close_deadline = half_closed_at.map(|at| at + close_timeout);
            if now >= idle_deadline {
                return Poll::Ready(CopyEnd::IdleTimeout);
            }
            if half_close_deadline.is_some_and(|d| now >= d) {
                return Poll::Ready(CopyEnd::Closed(first_eof));
            }
            let deadline = half_close_deadline.map_or(idle_deadline, |d| d.min(idle_deadline));
            timer.as_mut().reset(deadline);
            if timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
    })
    .await;

    let reason = match copy_end {
        CopyEnd::Closed(ended_by) => {
            return RelayOutcome::Closed {
                to_upstream: to_upstream.moved,
                to_client: to_client.moved,
                ended_by,
            };
        }
        CopyEnd::Error(e) => return RelayOutcome::Error(e),
        CopyEnd::IdleTimeout => TunnelEndReason::IdleTimeout,
        CopyEnd::Shutdown => TunnelEndReason::GatewayStopping,
    };
    // Recorded before any Close goes out, so the caller can tell the reason
    // even when its Close never arrives.
    end.set(reason);
    let grace = if caller_gone {
        // Nobody is left to announce to on that side.
        to_client.shut_down = true;
        half_closed_at.map_or(close_timeout, |at| {
            (at + close_timeout).saturating_duration_since(tokio::time::Instant::now())
        })
    } else {
        close_timeout
    };
    close_tunnel(&mut to_upstream, &mut to_client, grace).await;
    match reason {
        TunnelEndReason::GatewayStopping => RelayOutcome::Shutdown,
        _ => RelayOutcome::IdleTimeout,
    }
}

/// A write error that means the peer is gone rather than broken.
fn is_gone(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    )
}

/// Announce Close 1001 to both peers and half-close both write halves.
///
/// The two announcements are independent: each runs concurrently with its own
/// `grace` budget, because the peer that triggered the teardown is exactly the
/// peer that may have stopped reading. Each first finishes the frame in
/// flight toward its peer, so the Close starts on a frame boundary; a peer
/// that resumes reading within `grace` gets the rest of that frame, then the
/// Close.
///
/// The relay is *not* resumed afterwards: the gateway has told both peers to go
/// away, so there is nothing left worth forwarding.
async fn close_tunnel<R1, W1, R2, W2>(
    to_upstream: &mut Pump<R1, W1>,
    to_client: &mut Pump<R2, W2>,
    grace: Duration,
) where
    R1: AsyncRead + Unpin,
    W1: AsyncWrite + Unpin,
    R2: AsyncRead + Unpin,
    W2: AsyncWrite + Unpin,
{
    let toward_client = going_away_frame(None);
    let toward_upstream = going_away_frame(Some(rand_mask_key()));
    let grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);

    let (upstream_done, client_done) = tokio::join!(
        tokio::time::timeout(
            grace,
            to_upstream.finish_with_close(&toward_upstream, "upstream")
        ),
        tokio::time::timeout(grace, to_client.finish_with_close(&toward_client, "client")),
    );
    if upstream_done.is_err() {
        debug!(
            side = "upstream",
            grace_ms, "close announcement did not complete within the grace period"
        );
    }
    if client_done.is_err() {
        debug!(
            side = "client",
            grace_ms, "close announcement did not complete within the grace period"
        );
    }
}

// ---------------------------------------------------------------------------
// Session plumbing
// ---------------------------------------------------------------------------

/// Settings of one relayed session.
pub(crate) struct RelaySettings {
    /// Close the tunnel when no bytes flow, or a write stays blocked, for
    /// this long.
    pub idle_timeout: Duration,
    /// Time each side gets for the close handshake, and the half-closed
    /// tunnel to finish, before it is dropped.
    pub close_timeout: Duration,
    /// Ends the relay with Close 1001 when the gateway stops: gear stop or
    /// runtime shutdown.
    pub stopped: StreamSignal,
    /// Metrics port used to track session lifetime. `None` in tests that
    /// don't exercise metrics.
    pub metrics: Option<Arc<dyn OagwMetricsPort>>,
    /// Upstream alias (`host` label) for session metrics.
    pub host: String,
}

/// RAII guard for an active WebSocket session.
///
/// Increments `active_websocket_sessions` on construction and, on drop,
/// decrements the gauge and records `websocket_session_duration_seconds`
/// with the outcome set by [`Self::ended`]. Drop semantics ensure the gauge
/// cannot leak even if the relay future is cancelled or panics — `Drop`
/// runs in both cases, and records `cancelled` when no outcome was set.
struct WsSessionGuard {
    metrics: Arc<dyn OagwMetricsPort>,
    host: String,
    start: Instant,
    outcome: StreamOutcome,
}

impl WsSessionGuard {
    fn new(metrics: Arc<dyn OagwMetricsPort>, host: String) -> Self {
        metrics.increment_active_websocket_sessions(&host);
        Self {
            metrics,
            host,
            start: Instant::now(),
            outcome: StreamOutcome::Cancelled,
        }
    }

    fn ended(&mut self, relay: &RelayOutcome) {
        self.outcome = session_outcome(relay);
    }
}

impl Drop for WsSessionGuard {
    fn drop(&mut self) {
        let duration = self.start.elapsed().as_secs_f64();
        self.metrics.decrement_active_websocket_sessions(&self.host);
        self.metrics
            .record_websocket_session_duration_seconds(&self.host, self.outcome, duration);
    }
}

/// A tunnel that closed completes the session, whichever side closed TCP
/// first: the relay does not parse frames, and after a client-initiated
/// Close handshake RFC 6455 has the server close TCP first, so `Upstream`
/// is also the normal end. An idle timeout and an IO error are errors; a
/// gateway stop is its own outcome.
fn session_outcome(relay: &RelayOutcome) -> StreamOutcome {
    match relay {
        RelayOutcome::Closed { .. } => StreamOutcome::Completed,
        RelayOutcome::IdleTimeout | RelayOutcome::Error(_) => StreamOutcome::Error,
        RelayOutcome::Shutdown => StreamOutcome::Shutdown,
    }
}

/// Start the session of a switched upstream connection, and return the slot
/// the caller takes it from.
///
/// Called when the upstream answers `101`, for the SDK and the REST path
/// alike: the session is counted and timed, its idle timeout runs and it
/// ends on gateway stop whether or not anyone takes it. Until it is taken
/// the upstream is not read, so TCP holds what it sends. Then the relay
/// copies between the upstream and what the slot attached:
/// - an in-process [`WebSocketTunnelSlot::take`]
///   puts a [`TUNNEL_BUFFER_BYTES`](oagw_sdk::ws::TUNNEL_BUFFER_BYTES) pipe in
///   between, and dropping its tunnel ends the session within `close_timeout`;
/// - the REST handler attaches the client's upgraded connection directly.
///
/// Dropping the slot untaken ends the session at once.
///
/// `leftover` holds upstream bytes already read past the 101 head; they reach
/// the caller first.
pub(crate) fn start_relay<U>(
    upstream: U,
    leftover: Bytes,
    settings: RelaySettings,
) -> WebSocketTunnelSlot
where
    U: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let RelaySettings {
        idle_timeout,
        close_timeout,
        stopped,
        metrics,
        host,
    } = settings;
    let end = EndCell::new();
    let (slot, attach) = WebSocketTunnelSlot::pending(end.clone());
    // Counted from the 101, not from when (or whether) the session is taken.
    let mut session_guard = metrics.map(|m| WsSessionGuard::new(m, host));
    let relay_cfg = RelayConfig {
        leftover,
        idle_timeout,
        close_timeout,
        stopped,
        end,
        since: tokio::time::Instant::now(),
    };
    let span = tracing::Span::current();
    tokio::spawn(tracing::Instrument::instrument(
        async move {
            let outcome = run_session(upstream, attach, relay_cfg).await;
            if let Some(guard) = session_guard.as_mut() {
                guard.ended(&outcome);
            }
            log_outcome(&outcome);
        },
        span,
    ));
    slot
}

/// Send `frame` (a Close) on a side nothing was relayed to yet, and half-close
/// it. Unbounded: the caller bounds it.
async fn announce_close(io: &mut (impl AsyncWrite + Unpin), frame: &[u8]) -> std::io::Result<()> {
    io.write_all(frame).await?;
    io.flush().await?;
    io.shutdown().await
}

/// Wait for the session to be taken, then relay it.
///
/// When the gateway stops or the idle timeout passes first, the upstream gets
/// Close 1001 at once, and a caller that attaches within `close_timeout` gets
/// it too.
async fn run_session<U>(
    mut upstream: U,
    mut attach: TunnelAttachReceiver,
    cfg: RelayConfig,
) -> RelayOutcome
where
    U: AsyncRead + AsyncWrite + Unpin,
{
    let waited = {
        let stop = cfg.stopped.stopped();
        tokio::select! {
            attached = &mut attach => Ok(attached),
            () = stop => Err(TunnelEndReason::GatewayStopping),
            () = tokio::time::sleep_until(cfg.since + cfg.idle_timeout) => {
                Err(TunnelEndReason::IdleTimeout)
            }
        }
    };
    match waited {
        Ok(Some(TunnelAttach { io, owner })) => relay(io, upstream, owner, cfg).await,
        // Every copy of the slot dropped untaken: nobody will ever read.
        Ok(None) => {
            let _ = tokio::time::timeout(cfg.close_timeout, upstream.shutdown()).await;
            RelayOutcome::Closed {
                to_upstream: 0,
                to_client: 0,
                ended_by: TunnelEnd::Client,
            }
        }
        Err(reason) => {
            cfg.end.set(reason);
            // One deadline for both sides, so an untaken session holds
            // nothing past it. The caller may still be on its way (a REST
            // client is attached only once its 101 is written): it gets its
            // Close if it arrives in time. `async move` drops the upstream
            // as soon as its own Close is out.
            let deadline = tokio::time::Instant::now() + cfg.close_timeout;
            let toward_upstream = async move {
                announce_close(&mut upstream, &going_away_frame(Some(rand_mask_key()))).await
            };
            let toward_caller = async move {
                match attach.await {
                    Some(mut caller) => {
                        announce_close(&mut caller.io, &going_away_frame(None)).await
                    }
                    None => Ok(()),
                }
            };
            let (upstream_done, caller_done) = tokio::join!(
                tokio::time::timeout_at(deadline, toward_upstream),
                tokio::time::timeout_at(deadline, toward_caller),
            );
            for (side, done) in [("upstream", upstream_done), ("client", caller_done)] {
                if let Err(e) = done.unwrap_or_else(|elapsed| Err(elapsed.into())) {
                    debug!(error = %e, side, "failed to announce Close 1001");
                }
            }
            match reason {
                TunnelEndReason::GatewayStopping => RelayOutcome::Shutdown,
                _ => RelayOutcome::IdleTimeout,
            }
        }
    }
}

fn log_outcome(outcome: &RelayOutcome) {
    match outcome {
        RelayOutcome::Closed {
            to_upstream,
            to_client,
            ended_by: TunnelEnd::Upstream,
        } => warn!(
            to_upstream,
            to_client, "upstream WebSocket connection dropped unexpectedly"
        ),
        RelayOutcome::Closed {
            to_upstream,
            to_client,
            ended_by,
        } => debug!(to_upstream, to_client, ?ended_by, "WebSocket tunnel closed"),
        RelayOutcome::IdleTimeout => debug!("WebSocket idle timeout, closing"),
        RelayOutcome::Shutdown => debug!("WebSocket closed: the gateway is stopping"),
        RelayOutcome::Error(e) => warn!(error = %e, "WebSocket relay error"),
    }
}

#[cfg(test)]
#[path = "websocket_tests.rs"]
pub(crate) mod websocket_tests;
