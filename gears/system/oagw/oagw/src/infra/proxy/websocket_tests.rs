use super::*;
use crate::infra::proxy::streaming::wake_flag::WakeFlag;
use parking_lot::Mutex;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

/// A stop signal that never fires, for tests that don't exercise shutdown.
fn never_stopped() -> CancellationToken {
    CancellationToken::new()
}

fn cfg(idle: Duration, stopped: CancellationToken) -> RelayConfig {
    cfg_with_leftover(idle, stopped, Bytes::new())
}

fn cfg_with_leftover(idle: Duration, stopped: CancellationToken, leftover: Bytes) -> RelayConfig {
    RelayConfig {
        leftover,
        idle_timeout: idle,
        close_timeout: Duration::from_millis(100),
        stopped: stopped.into(),
        end: EndCell::new(),
        since: tokio::time::Instant::now(),
    }
}

/// The relay with no in-process owner, as for a directly attached REST
/// client: it learns the caller's end from the IO alone.
async fn relay<C, U>(client: C, upstream: U, cfg: RelayConfig) -> RelayOutcome
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    super::relay(client, upstream, None, cfg).await
}

/// Read exactly `n` bytes, failing the test with the underlying IO error
/// rather than returning a short buffer that panics on indexing later.
async fn read_n(io: &mut (impl AsyncRead + Unpin), n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    io.read_exact(&mut out)
        .await
        .unwrap_or_else(|e| panic!("expected {n} bytes, read failed: {e}"));
    out
}

/// IO that never completes a read or a write. Models the peer that has
/// stopped servicing its socket — the case that used to hang teardown.
struct StalledIo;

impl AsyncRead for StalledIo {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncWrite for StalledIo {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

/// IO whose first read fails, to drive the `RelayOutcome::Error` arm.
struct BrokenIo;

impl AsyncRead for BrokenIo {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "peer reset",
        )))
    }
}

impl AsyncWrite for BrokenIo {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

// -- going_away_frame ----------------------------------------------------

#[test]
fn going_away_frame_unmasked_layout() {
    let frame = going_away_frame(None);
    assert_eq!(frame[0], 0x88, "FIN | Close");
    assert_eq!(frame[1], 12, "no mask bit, 2 + 10 payload bytes");
    assert_eq!(&frame[2..4], &1001u16.to_be_bytes());
    assert_eq!(&frame[4..], b"Going Away");
}

#[test]
fn going_away_frame_masked_sets_bit_and_xors_payload() {
    let key = [0x11u8, 0x22, 0x33, 0x44];
    let frame = going_away_frame(Some(key));
    assert_eq!(frame[0], 0x88);
    assert_eq!(frame[1], 0x80 | 12, "mask bit set");
    assert_eq!(&frame[2..6], &key);

    let unmasked: Vec<u8> = frame[6..]
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i % 4])
        .collect();
    assert_eq!(&unmasked[..2], &1001u16.to_be_bytes());
    assert_eq!(&unmasked[2..], b"Going Away");
}

// -- relay ---------------------------------------------------------------

#[tokio::test]
async fn relay_forwards_bytes_in_both_directions() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_secs(5), never_stopped()),
        )
        .await
    });

    client_a.write_all(b"to-upstream").await.unwrap();
    assert_eq!(read_n(&mut upstream_a, 11).await, b"to-upstream");

    upstream_a.write_all(b"to-client").await.unwrap();
    assert_eq!(read_n(&mut client_a, 9).await, b"to-client");

    // Sequence the two closures rather than dropping both peers back to back,
    // which would leave the attribution to `copy_bidirectional`'s poll order.
    // The caller leaves first, and reading upstream to EOF waits for the relay
    // to act on it: the upstream write half is shut down only once the
    // client→upstream direction has seen the caller's EOF.
    drop(client_a);
    let mut upstream_tail = Vec::new();
    upstream_a.read_to_end(&mut upstream_tail).await.unwrap();
    assert!(
        upstream_tail.is_empty(),
        "nothing more was sent after the caller hung up"
    );

    // Only now does the upstream leg end, so `TunnelEnd::Client` is the only
    // attribution the relay can reach.
    drop(upstream_a);
    let outcome = handle.await.unwrap();
    assert!(
        matches!(
            outcome,
            RelayOutcome::Closed {
                ended_by: TunnelEnd::Client,
                ..
            }
        ),
        "caller hung up first, got {outcome:?}"
    );
}

/// The point of the opaque relay: bytes the old frame layer would have
/// rewritten — and that tungstenite / fastwebsockets reject outright — pass
/// through untouched.
#[tokio::test]
async fn relay_forwards_masked_rsv_and_unknown_opcode_frames_verbatim() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_secs(5), never_stopped()),
        )
        .await
    });

    // RSV1 set (permessage-deflate) + reserved opcode 3 + client masking.
    // The old relay stripped RSV and re-masked with a fresh key.
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut frame = vec![0xC3, 0x83];
    frame.extend_from_slice(&mask);
    for (i, b) in b"abc".iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }

    client_a.write_all(&frame).await.unwrap();
    assert_eq!(
        read_n(&mut upstream_a, frame.len()).await,
        frame,
        "frame must reach upstream byte-for-byte"
    );

    drop(client_a);
    drop(upstream_a);
    let _outcome = handle.await.unwrap();
}

#[tokio::test]
async fn relay_peer_disconnect_ends_the_session() {
    let (client_a, client_b) = tokio::io::duplex(4096);
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_secs(5), never_stopped()),
        )
        .await
    });

    drop(client_a);
    drop(upstream_a);

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("relay must end when both peers disconnect")
        .unwrap();
    assert!(matches!(outcome, RelayOutcome::Closed { .. }));
}

#[tokio::test]
async fn relay_idle_timeout_sends_close_1001_to_both_sides() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_millis(100), never_stopped()),
        )
        .await
    });

    // Caller side: unmasked Close 1001 — 2 header + 12 payload bytes.
    let to_client = read_n(&mut client_a, 14).await;
    assert_eq!(to_client[0], 0x88);
    assert_eq!(to_client[1], 12, "server-to-client frames are not masked");
    assert_eq!(&to_client[2..4], &1001u16.to_be_bytes());
    assert_eq!(&to_client[4..14], b"Going Away");

    // Upstream side: masked Close 1001 (the gateway is the client there) —
    // 2 header + 4 mask + 12 payload bytes.
    let to_upstream = read_n(&mut upstream_a, 18).await;
    assert_eq!(to_upstream[0], 0x88);
    assert_eq!(
        to_upstream[1],
        0x80 | 12,
        "client-to-server frames are masked"
    );
    let key = [
        to_upstream[2],
        to_upstream[3],
        to_upstream[4],
        to_upstream[5],
    ];
    let unmasked: Vec<u8> = to_upstream[6..18]
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i % 4])
        .collect();
    assert_eq!(&unmasked[..2], &1001u16.to_be_bytes());
    assert_eq!(&unmasked[2..], b"Going Away");

    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, RelayOutcome::IdleTimeout));
}

#[tokio::test]
async fn relay_idle_timer_is_pushed_out_by_traffic() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_millis(300), never_stopped()),
        )
        .await
    });

    // Keep the tunnel busy well past one idle window.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        client_a.write_all(b"ping").await.unwrap();
        assert_eq!(read_n(&mut upstream_a, 4).await, b"ping");
    }

    assert!(!handle.is_finished(), "traffic must keep the session alive");

    drop(client_a);
    drop(upstream_a);
    let _outcome = handle.await.unwrap();
}

#[tokio::test]
async fn relay_shutdown_sends_close_1001() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);
    let stop = CancellationToken::new();

    let mut session = std::pin::pin!(relay(
        client_b,
        upstream_b,
        cfg(Duration::from_secs(5), stop.clone())
    ));
    // Parked on the idle peers when the stop comes.
    let flag = Arc::new(WakeFlag::default());
    flag.park(session.as_mut());
    stop.cancel();
    assert!(flag.woken(), "the stop wakes the waiting relay");

    // The Close frames fit the duplex buffers, so the relay ends unread.
    let outcome = tokio::time::timeout(Duration::from_secs(1), session)
        .await
        .expect("the relay ends at once");
    assert!(matches!(outcome, RelayOutcome::Shutdown), "{outcome:?}");

    let to_client = read_n(&mut client_a, 14).await;
    assert_eq!(to_client[0], 0x88);
    assert_eq!(to_client[1], 12, "server-to-client frames are not masked");
    assert_eq!(&to_client[2..4], &1001u16.to_be_bytes());
    assert_eq!(&to_client[4..14], b"Going Away");
    drop(upstream_a);
}

/// A peer that has stopped reading must not be able to wedge teardown.
/// Before the grace period covered the Close writes, `write_all` here
/// blocked forever and stranded the detached bridge task, its upstream
/// stream and the active-session gauge.
#[tokio::test]
async fn relay_teardown_is_bounded_when_a_peer_stops_reading() {
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);

    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        relay(
            StalledIo,
            upstream_b,
            cfg(Duration::from_millis(100), never_stopped()),
        ),
    )
    .await
    .expect("teardown must not hang on an unresponsive peer");

    assert!(matches!(outcome, RelayOutcome::IdleTimeout));
    // idle (100ms) + close grace (100ms), with slack for scheduling.
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "teardown took {:?}; the close grace period is not bounding it",
        started.elapsed()
    );
    drop(upstream_a);
}

/// Each side's close announcement gets its own grace budget. When the two ran
/// sequentially under one shared timeout, a stalled caller consumed the whole
/// period and the upstream was never told anything at all.
#[tokio::test]
async fn relay_announces_close_to_upstream_even_when_the_caller_has_stalled() {
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            StalledIo,
            upstream_b,
            cfg(Duration::from_millis(100), never_stopped()),
        )
        .await
    });

    // Masked Close 1001: 2 header + 4 mask + 12 payload bytes.
    let to_upstream = tokio::time::timeout(Duration::from_secs(2), read_n(&mut upstream_a, 18))
        .await
        .expect("upstream must be told to go away regardless of the caller");
    assert_eq!(to_upstream[0], 0x88);
    assert_eq!(to_upstream[1], 0x80 | 12);

    // ...and the upstream leg is half-closed, not left waiting on the caller.
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), upstream_a.read_to_end(&mut rest))
        .await
        .expect("upstream write half must be shut down within the grace period")
        .unwrap();
    assert!(rest.is_empty(), "nothing follows the Close frame");

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("teardown must not hang on an unresponsive caller")
        .unwrap();
    assert!(matches!(outcome, RelayOutcome::IdleTimeout));
}

/// The claim that justifies dropping `websocket_max_frame_size_bytes`: a
/// payload far larger than the relay's copy buffer streams through instead
/// of being materialised.
#[tokio::test]
async fn relay_streams_a_payload_far_larger_than_the_copy_buffer() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_secs(10), never_stopped()),
        )
        .await
    });

    // 512 KiB — two orders of magnitude past the 4 KiB duplex buffer.
    const LEN: usize = 512 * 1024;
    let payload: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let expected = payload.clone();

    let writer = tokio::spawn(async move {
        client_a.write_all(&payload).await.unwrap();
        client_a
    });

    let mut got = vec![0u8; LEN];
    upstream_a.read_exact(&mut got).await.unwrap();
    assert_eq!(got, expected, "payload must arrive intact and in order");

    let client_a = writer.await.unwrap();
    drop(client_a);
    drop(upstream_a);
    let _outcome = handle.await.unwrap();
}

/// An upstream that dies under a live caller is abnormal and must be
/// attributed as such, so the bridge can log it above debug. Note the
/// half-close dance: `copy_bidirectional` shuts the caller's write half
/// once the upstream ends, and only returns after the caller ends too — so
/// the *order* of the EOFs is what carries the signal.
#[tokio::test]
async fn relay_reports_an_upstream_drop_distinctly() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_secs(5), never_stopped()),
        )
        .await
    });

    // Only the upstream goes away; the caller is still connected.
    drop(upstream_a);

    // The relay half-closes toward the caller, which surfaces as EOF here.
    let mut drained = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client_a.read_to_end(&mut drained))
        .await
        .expect("relay must half-close the caller when the upstream dies")
        .unwrap();

    // Caller then hangs up, completing the other direction.
    drop(client_a);

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("relay ends once both halves are done")
        .unwrap();
    assert!(
        matches!(
            outcome,
            RelayOutcome::Closed {
                ended_by: TunnelEnd::Upstream,
                ..
            }
        ),
        "expected an upstream-attributed close, got {outcome:?}"
    );
}

#[tokio::test]
async fn relay_surfaces_io_errors() {
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);

    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        relay(
            BrokenIo,
            upstream_b,
            cfg(Duration::from_secs(5), never_stopped()),
        ),
    )
    .await
    .expect("a broken peer must end the relay promptly");

    assert!(matches!(outcome, RelayOutcome::Error(_)), "got {outcome:?}");
    drop(upstream_a);
}

/// A session opened after the stop must close at once: the stop is already
/// active when the relay starts waiting.
#[tokio::test]
async fn relay_closes_when_shutdown_was_already_signalled() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);
    let stop = CancellationToken::new();
    stop.cancel();

    let handle = tokio::spawn(async move {
        relay(client_b, upstream_b, cfg(Duration::from_secs(30), stop)).await
    });

    let to_client = read_n(&mut client_a, 14).await;
    assert_eq!(to_client[0], 0x88);
    assert_eq!(to_client[1], 12, "server-to-client frames are not masked");
    assert_eq!(&to_client[2..4], &1001u16.to_be_bytes());
    assert_eq!(&to_client[4..14], b"Going Away");

    drop(upstream_a);
    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, RelayOutcome::Shutdown));
}

// -- leftover hand-off ---------------------------------------------------

#[tokio::test]
async fn leftover_bytes_reach_the_caller_ahead_of_later_upstream_data() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg_with_leftover(
                Duration::from_secs(5),
                never_stopped(),
                Bytes::from_static(b"post-101-bytes"),
            ),
        )
        .await
    });

    upstream_a.write_all(b"-then-live-data").await.unwrap();
    assert_eq!(
        read_n(&mut client_a, 29).await,
        b"post-101-bytes-then-live-data",
        "leftover must land before anything upstream sends next"
    );

    drop(client_a);
    drop(upstream_a);
    let _outcome = handle.await.unwrap();
}

#[tokio::test]
async fn empty_leftover_forwards_nothing_of_its_own() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);

    let handle = tokio::spawn(async move {
        relay(
            client_b,
            upstream_b,
            cfg(Duration::from_secs(5), never_stopped()),
        )
        .await
    });

    drop(upstream_a);
    let mut sink = Vec::new();
    client_a.read_to_end(&mut sink).await.unwrap();
    assert!(sink.is_empty(), "an empty leftover must be a no-op");

    drop(client_a);
    let _outcome = handle.await.unwrap();
}

/// The leftover prefix must not reintroduce an unbounded write outside the
/// relay. It used to be handed to the caller *before* the relay started, so a
/// caller that never read wedged the detached bridge task — and its session
/// guard — for the process's lifetime.
#[tokio::test]
async fn relay_tears_down_when_leftover_bytes_meet_a_stalled_caller() {
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);

    let started = tokio::time::Instant::now();
    let handle = tokio::spawn(async move {
        relay(
            StalledIo,
            upstream_b,
            cfg_with_leftover(
                Duration::from_millis(100),
                never_stopped(),
                Bytes::from_static(b"never-accepted"),
            ),
        )
        .await
    });

    // Upstream is still told to go away, even though the caller never accepted
    // the leftover bytes: masked Close 1001, 2 header + 4 mask + 12 payload.
    let to_upstream = tokio::time::timeout(Duration::from_secs(2), read_n(&mut upstream_a, 18))
        .await
        .expect("leftover delivery must not outlive the idle timeout");
    assert_eq!(to_upstream[0], 0x88);
    assert_eq!(to_upstream[1], 0x80 | 12);

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("relay must return so the session guard drops")
        .unwrap();
    assert!(matches!(outcome, RelayOutcome::IdleTimeout));
    // idle (100ms) + close grace (100ms), with slack for scheduling.
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "teardown took {:?}; leftover delivery is not bounded",
        started.elapsed()
    );
}

/// Keeps the WebSocket session metrics.
#[derive(Default)]
pub(crate) struct SessionRecorder(pub(crate) Mutex<Vec<String>>);

impl OagwMetricsPort for SessionRecorder {
    fn record_request(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: u16,
        _: Option<crate::domain::plugin::credentials::CredentialMode>,
    ) {
    }
    fn record_error(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<crate::domain::plugin::credentials::CredentialMode>,
    ) {
    }
    fn record_request_duration_seconds(&self, _: &str, _: &str, _: &str, _: f64) {}
    fn record_stream_duration_seconds(&self, _: &str, _: &str, _: StreamOutcome, _: f64) {}
    fn increment_in_flight(&self, _: &str) {}
    fn decrement_in_flight(&self, _: &str) {}
    fn record_rate_limit_exceeded(
        &self,
        _: &str,
        _: &str,
        _: crate::domain::ports::metric_labels::RateLimitBucket,
    ) {
    }
    fn record_rate_limit_usage_ratio(
        &self,
        _: &str,
        _: &str,
        _: crate::domain::ports::metric_labels::RateLimitBucket,
        _: f64,
    ) {
    }
    fn increment_active_websocket_sessions(&self, host: &str) {
        self.0.lock().push(format!("open {host}"));
    }
    fn decrement_active_websocket_sessions(&self, host: &str) {
        self.0.lock().push(format!("close {host}"));
    }
    fn record_websocket_session_duration_seconds(
        &self,
        host: &str,
        outcome: StreamOutcome,
        _: f64,
    ) {
        self.0
            .lock()
            .push(format!("duration {host} {}", outcome.as_str()));
    }
    fn record_rate_limit_sweep(&self, _: u64, _: u64) {}
    fn record_registry_provisioning_failure(&self, _: &str, _: &str) {}
    fn record_registry_provisioning_run(&self, _: &str) {}
    fn record_credential_withheld(&self, _: &str, _: &'static str) {}
    fn record_proxy_cache_lookup(
        &self,
        _: crate::domain::ports::metric_labels::CacheMap,
        _: crate::domain::ports::metric_labels::CacheLookup,
    ) {
    }
    fn record_proxy_cache_entries(&self, _: crate::domain::ports::metric_labels::CacheMap, _: u64) {
    }
    fn record_proxy_cache_evictions(
        &self,
        _: crate::domain::ports::metric_labels::CacheMap,
        _: crate::domain::ports::metric_labels::CacheEviction,
        _: u64,
    ) {
    }
    fn record_proxy_cache_change(&self, _: &str) {}
    fn record_proxy_cache_flush(&self, _: &str) {}
    fn record_proxy_cache_load_discarded(&self, _: crate::domain::ports::metric_labels::CacheMap) {}
    fn record_proxy_cache_stale_served(
        &self,
        _: crate::domain::ports::metric_labels::CacheMap,
        _: crate::domain::ports::metric_labels::CacheStale,
    ) {
    }
    fn record_proxy_cache_publish_failures(&self, _: &str, _: u64) {}
}

/// The session duration carries how the relay ended: a closed tunnel
/// completes it, whichever side closed first; an idle timeout or an IO error
/// is an error; a stop is `shutdown`; a bridge dropped before the relay
/// returned is cancelled (#4987).
#[test]
fn session_duration_carries_the_outcome() {
    let closed_by = |ended_by| RelayOutcome::Closed {
        to_upstream: 1,
        to_client: 1,
        ended_by,
    };
    let cases = [
        (Some(closed_by(TunnelEnd::Client)), "completed"),
        (Some(closed_by(TunnelEnd::Upstream)), "completed"),
        (Some(closed_by(TunnelEnd::Unknown)), "completed"),
        (Some(RelayOutcome::IdleTimeout), "error"),
        (Some(RelayOutcome::Shutdown), "shutdown"),
        (
            Some(RelayOutcome::Error(std::io::Error::other("reset"))),
            "error",
        ),
        (None, "cancelled"),
    ];
    for (relay, outcome) in cases {
        let metrics = Arc::new(SessionRecorder::default());
        let mut guard = WsSessionGuard::new(metrics.clone(), "ws".to_owned());
        if let Some(relay) = &relay {
            guard.ended(relay);
        }
        drop(guard);
        let events = metrics.0.lock().clone();
        assert_eq!(
            events,
            [
                "open ws".to_owned(),
                "close ws".to_owned(),
                format!("duration ws {outcome}"),
            ],
            "{relay:?}"
        );
    }
}

// -- frame boundaries ----------------------------------------------------

/// A server frame header (unmasked) for a payload of `len` bytes.
fn server_header(opcode: u8, len: usize) -> Vec<u8> {
    let mut h = vec![0x80 | opcode];
    if len < 126 {
        h.push(len as u8);
    } else if len <= usize::from(u16::MAX) {
        h.push(126);
        h.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        h.push(127);
        h.extend_from_slice(&(len as u64).to_be_bytes());
    }
    h
}

#[test]
fn frame_tracker_follows_every_header_form_byte_by_byte() {
    let mut stream = Vec::new();
    let mut boundaries = vec![0usize];
    for len in [0usize, 5, 125, 126, 300, 70_000] {
        stream.extend(server_header(0x2, len));
        stream.extend(std::iter::repeat_n(0xAB, len));
        boundaries.push(stream.len());
    }
    // A masked client frame: mask bit, 4-byte key, then the payload.
    stream.extend([0x81, 0x80 | 3, 1, 2, 3, 4, 9, 9, 9]);
    boundaries.push(stream.len());

    let mut tracker = FrameTracker::default();
    for (i, b) in stream.iter().enumerate() {
        assert_eq!(
            tracker.bytes_to_boundary() == 0,
            boundaries.contains(&i),
            "boundary state before byte {i}"
        );
        tracker.advance(std::slice::from_ref(b));
    }
    assert_eq!(
        tracker.bytes_to_boundary(),
        0,
        "the stream ends on a boundary"
    );

    // The same stream in one call ends in the same state.
    let mut whole = FrameTracker::default();
    whole.advance(&stream[..stream.len() - 3]);
    assert_eq!(whole.bytes_to_boundary(), 3, "inside the masked payload");
}

/// A stop while a frame toward the caller is half written: the relay
/// finishes that frame (reading the rest from the upstream) and only then
/// sends Close 1001, so the caller sees whole frames.
#[tokio::test]
async fn shutdown_close_toward_the_caller_starts_on_a_frame_boundary() {
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
    let stop = CancellationToken::new();
    let end = EndCell::new();
    let mut config = cfg(Duration::from_secs(30), stop.clone());
    config.close_timeout = Duration::from_secs(2);
    config.end = end.clone();
    let handle = tokio::spawn(async move { relay(client_b, upstream_b, config).await });

    // Header for 10 payload bytes plus the first 4 of them.
    let mut first = server_header(0x2, 10);
    first.extend_from_slice(b"0123");
    upstream_a.write_all(&first).await.unwrap();
    assert_eq!(read_n(&mut client_a, first.len()).await, first);

    stop.cancel();
    upstream_a.write_all(b"456789").await.unwrap();

    assert_eq!(
        read_n(&mut client_a, 6).await,
        b"456789",
        "the frame completes"
    );
    let close = read_n(&mut client_a, 14).await;
    assert_eq!(close[0], 0x88, "then Close, on the boundary");
    assert_eq!(&close[2..4], &1001u16.to_be_bytes());
    assert_eq!(end.reason(), Some(TunnelEndReason::GatewayStopping));

    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, RelayOutcome::Shutdown), "{outcome:?}");
}

/// A caller that stops reading cannot be kept alive by its own traffic the
/// other way: the blocked write toward it ends the session after the idle
/// timeout.
#[tokio::test]
async fn a_write_blocked_for_the_idle_timeout_ends_the_session_despite_traffic() {
    // A tiny caller-side buffer the caller never reads.
    let (mut client_a, client_b) = tokio::io::duplex(64);
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
    let end = EndCell::new();
    let mut config = cfg(Duration::from_millis(300), never_stopped());
    config.end = end.clone();
    let started = tokio::time::Instant::now();
    let handle = tokio::spawn(async move { relay(client_b, upstream_b, config).await });

    // The upstream fills the caller's buffer and more.
    upstream_a.write_all(&[0u8; 1024]).await.unwrap();
    let (mut upstream_r, _upstream_w) = tokio::io::split(upstream_a);
    // The caller keeps sending: activity, but it never reads.
    let feeder = tokio::spawn(async move {
        loop {
            if client_a.write_all(b"audio").await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let drain = tokio::spawn(async move {
        let mut sink = Vec::new();
        let _ = upstream_r.read_to_end(&mut sink).await;
    });

    let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("a blocked write must end the session")
        .unwrap();
    assert!(matches!(outcome, RelayOutcome::IdleTimeout), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(end.reason(), Some(TunnelEndReason::IdleTimeout));
    feeder.abort();
    drain.abort();
}

// -- start_relay -----------------------------------------------------------

fn settings(
    idle: Duration,
    stop: CancellationToken,
    metrics: Arc<SessionRecorder>,
) -> RelaySettings {
    RelaySettings {
        idle_timeout: idle,
        close_timeout: Duration::from_millis(200),
        stopped: stop.into(),
        metrics: Some(metrics),
        host: "ws".to_owned(),
    }
}

/// Waits for the session to end (its duration recorded) within `within`.
async fn session_ended_within(metrics: &SessionRecorder, within: Duration) -> Vec<String> {
    tokio::time::timeout(within, async {
        loop {
            let events = metrics.0.lock().clone();
            if events.iter().any(|e| e.starts_with("duration ")) {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the session ends in time")
}

/// The session is counted from the 101, and a slot dropped untaken (the
/// response dropped) ends it: the upstream sees end-of-stream and the gauge
/// returns to zero.
#[tokio::test]
async fn an_untaken_session_is_counted_and_dropping_it_closes_the_upstream() {
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
    let metrics = Arc::new(SessionRecorder::default());
    let slot = start_relay(
        upstream_b,
        Bytes::new(),
        settings(Duration::from_secs(30), never_stopped(), metrics.clone()),
    );
    assert_eq!(metrics.0.lock().clone(), ["open ws".to_owned()]);

    drop(slot);
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), upstream_a.read_to_end(&mut rest))
        .await
        .expect("the upstream is closed at once")
        .unwrap();
    let events = session_ended_within(&metrics, Duration::from_secs(1)).await;
    assert_eq!(events[1], "close ws");
    assert_eq!(events[2], "duration ws completed");
}

/// An untaken session still has its idle timeout: the upstream gets a masked
/// Close 1001 and the reason is recorded for a late taker.
#[tokio::test]
async fn an_untaken_session_times_out_with_close_1001_to_the_upstream() {
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
    let metrics = Arc::new(SessionRecorder::default());
    let slot = start_relay(
        upstream_b,
        Bytes::new(),
        settings(Duration::from_millis(200), never_stopped(), metrics.clone()),
    );
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), upstream_a.read_to_end(&mut got))
        .await
        .expect("Close 1001, then end-of-stream")
        .unwrap();
    assert_eq!(got.len(), 2 + 4 + 12, "one masked Close frame");
    assert_eq!(got[0], 0x88);
    assert_ne!(got[1] & 0x80, 0, "masked toward the upstream");
    let events = session_ended_within(&metrics, Duration::from_secs(1)).await;
    assert_eq!(events[2], "duration ws error");

    // A late take reads end-of-stream and the reason.
    let mut tunnel = slot.take().expect("still takeable");
    let mut rest = Vec::new();
    tunnel.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
    assert_eq!(tunnel.end_reason(), Some(TunnelEndReason::IdleTimeout));
}

/// A stop before the caller is attached (a REST client's upgrade completes
/// only after its 101 is written): the upstream is released at once, and a
/// caller that attaches within the close timeout still gets Close 1001.
#[tokio::test(start_paused = true)]
async fn a_caller_attached_after_the_stop_still_gets_close_1001() {
    for in_process in [false, true] {
        let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
        let metrics = Arc::new(SessionRecorder::default());
        let stop = CancellationToken::new();
        let slot = start_relay(
            upstream_b,
            Bytes::new(),
            settings(Duration::from_secs(30), stop.clone(), metrics.clone()),
        );
        let stopped_at = tokio::time::Instant::now();
        stop.cancel();
        let mut to_upstream = Vec::new();
        upstream_a.read_to_end(&mut to_upstream).await.unwrap();
        assert_eq!(to_upstream.len(), 18, "one masked Close frame");
        assert!(stopped_at.elapsed() < Duration::from_millis(50));

        // Half of the 200 ms close timeout later.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut got = Vec::new();
        if in_process {
            let mut tunnel = slot.take().expect("pending");
            tunnel.read_to_end(&mut got).await.unwrap();
            assert_eq!(tunnel.end_reason(), Some(TunnelEndReason::GatewayStopping));
        } else {
            let (mut client_a, client_b) = tokio::io::duplex(4096);
            slot.take_attacher().expect("pending").attach(client_b);
            client_a.read_to_end(&mut got).await.unwrap();
        }
        assert_eq!(got, going_away_frame(None), "Close 1001, then the end");
        let events = session_ended_within(&metrics, Duration::from_secs(1)).await;
        assert_eq!(events[2], "duration ws shutdown");
        assert!(stopped_at.elapsed() <= Duration::from_millis(250));
    }
}

/// A stopped session nobody takes is released after the close timeout while
/// its slot is still held, and at once when the slot is dropped.
#[tokio::test(start_paused = true)]
async fn a_stopped_untaken_session_is_released_in_time() {
    for hold in [true, false] {
        let (_upstream_a, upstream_b) = tokio::io::duplex(4096);
        let metrics = Arc::new(SessionRecorder::default());
        let stop = CancellationToken::new();
        let slot = start_relay(
            upstream_b,
            Bytes::new(),
            settings(Duration::from_secs(30), stop.clone(), metrics.clone()),
        );
        stop.cancel();
        let stopped_at = tokio::time::Instant::now();
        let held = hold.then_some(slot);
        let events = session_ended_within(&metrics, Duration::from_secs(5)).await;
        assert_eq!(events[1], "close ws");
        let limit = Duration::from_millis(if hold { 250 } else { 50 });
        assert!(stopped_at.elapsed() <= limit, "hold: {hold}");
        drop(held);
    }
}

/// The first upstream bytes, sent together with the 101 head, are the first
/// bytes of the tunnel.
#[tokio::test]
async fn leftover_comes_first_through_the_tunnel() {
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
    let metrics = Arc::new(SessionRecorder::default());
    let slot = start_relay(
        upstream_b,
        Bytes::from_static(b"first-frame"),
        settings(Duration::from_secs(30), never_stopped(), metrics),
    );
    let mut tunnel = slot.take().unwrap();
    assert!(
        slot.take().is_none() && slot.take_attacher().is_none(),
        "taken once"
    );
    upstream_a.write_all(b"|next").await.unwrap();
    assert_eq!(read_n(&mut tunnel, 16).await, b"first-frame|next");
    tunnel.write_all(b"up").await.unwrap();
    assert_eq!(read_n(&mut upstream_a, 2).await, b"up");
}

/// The REST path attaches the client's connection itself: the relay copies
/// between it and the upstream with no pipe in between, and the client's
/// end-of-stream ends the session.
#[tokio::test]
async fn an_attached_connection_is_relayed_directly() {
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
    let (mut client_a, client_b) = tokio::io::duplex(4096);
    let metrics = Arc::new(SessionRecorder::default());
    let slot = start_relay(
        upstream_b,
        Bytes::from_static(b"first"),
        settings(Duration::from_secs(30), never_stopped(), metrics.clone()),
    );
    slot.take_attacher().expect("pending").attach(client_b);
    assert!(slot.take().is_none(), "taken once");

    assert_eq!(read_n(&mut client_a, 5).await, b"first");
    client_a.write_all(b"hello").await.unwrap();
    assert_eq!(read_n(&mut upstream_a, 5).await, b"hello");
    upstream_a.write_all(b"world").await.unwrap();
    assert_eq!(read_n(&mut client_a, 5).await, b"world");

    drop(client_a);
    let mut rest = Vec::new();
    upstream_a.read_to_end(&mut rest).await.unwrap();
    drop(upstream_a);
    let events = session_ended_within(&metrics, Duration::from_secs(1)).await;
    assert_eq!(events[2], "duration ws completed");
}

/// What the caller wrote before dropping its tunnel still reaches the
/// upstream (a Close, for example), then the upstream sees end-of-stream.
#[tokio::test]
async fn a_dropped_tunnel_still_delivers_what_was_written() {
    let (mut upstream_a, upstream_b) = tokio::io::duplex(4096);
    let metrics = Arc::new(SessionRecorder::default());
    let slot = start_relay(
        upstream_b,
        Bytes::new(),
        settings(Duration::from_secs(30), never_stopped(), metrics.clone()),
    );
    let mut tunnel = slot.take().unwrap();
    let written = vec![5u8; 40 * 1024];
    tunnel.write_all(&written).await.unwrap();
    drop(tunnel);

    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), upstream_a.read_to_end(&mut got))
        .await
        .expect("the upstream sees the end")
        .unwrap();
    assert_eq!(got, written, "nothing written before the drop is lost");
    let events = session_ended_within(&metrics, Duration::from_secs(1)).await;
    assert_eq!(events[2], "duration ws completed");
}

/// Fill everything between the caller and an upstream that does not read,
/// until a write stalls.
async fn fill_until_blocked(tunnel: &mut oagw_sdk::ws::WebSocketTunnel) {
    let chunk = vec![1u8; 16 * 1024];
    // Far more than the pipe and the copy buffer hold.
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_millis(100), tunnel.write_all(&chunk)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("the tunnel failed before it was full: {e}"),
            Err(_) => return,
        }
    }
    panic!("writes never stalled: the relay buffers without bound");
}

/// An upstream that stopped reading and sends nothing: the pump toward it is
/// blocked and never reads the pipe again, so only the owner signal can tell
/// the relay the tunnel is gone. The session ends within the close timeout,
/// far before the idle timeout.
#[tokio::test]
async fn a_dropped_tunnel_ends_the_session_in_time_even_with_a_blocked_upstream() {
    // A tiny upstream buffer nobody reads; the upstream stays connected.
    let (upstream_a, upstream_b) = tokio::io::duplex(64);
    let metrics = Arc::new(SessionRecorder::default());
    let slot = start_relay(
        upstream_b,
        Bytes::new(),
        settings(Duration::from_secs(60), never_stopped(), metrics.clone()),
    );
    let mut tunnel = slot.take().unwrap();
    fill_until_blocked(&mut tunnel).await;

    let dropped = tokio::time::Instant::now();
    drop(tunnel);
    let events = session_ended_within(&metrics, Duration::from_secs(2)).await;
    assert!(
        dropped.elapsed() < Duration::from_secs(1),
        "bounded by the 200 ms close timeout"
    );
    assert_eq!(events[2], "duration ws completed");
    drop(upstream_a);
}

/// A stop or an idle timeout while a dropped session drains toward a blocked
/// upstream does not start a second close timeout: the session is still
/// released `close_timeout` after the drop.
#[tokio::test(start_paused = true)]
async fn a_stop_or_idle_timeout_after_the_drop_does_not_extend_the_deadline() {
    let close_timeout = Duration::from_millis(800);
    // (idle timeout, stop this long after the drop, recorded outcome)
    let cases = [
        (
            Duration::from_secs(60),
            Some(Duration::from_millis(500)),
            "duration ws shutdown",
        ),
        (Duration::from_secs(1), None, "duration ws error"),
    ];
    for (idle, stop_after, outcome) in cases {
        let (upstream_a, upstream_b) = tokio::io::duplex(64);
        let metrics = Arc::new(SessionRecorder::default());
        let stop = CancellationToken::new();
        let mut relay_settings = settings(idle, stop.clone(), metrics.clone());
        relay_settings.close_timeout = close_timeout;
        let slot = start_relay(upstream_b, Bytes::new(), relay_settings);
        let mut tunnel = slot.take().unwrap();
        fill_until_blocked(&mut tunnel).await;
        // The idle case: its deadline then falls inside the drain.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let dropped = tokio::time::Instant::now();
        drop(tunnel);
        if let Some(after) = stop_after {
            tokio::time::sleep(after).await;
            stop.cancel();
        }
        let events = session_ended_within(&metrics, Duration::from_secs(5)).await;
        assert_eq!(events[2], outcome);
        assert!(
            dropped.elapsed() <= close_timeout + Duration::from_millis(50),
            "{outcome}: released {:?} after the drop",
            dropped.elapsed()
        );
        drop(upstream_a);
    }
}

/// Stop with the tunnel's buffer full and nobody reading: the upstream's
/// writes stall (no unbounded buffering), the session still ends within the
/// close timeout, and the reason is readable on the tunnel.
#[tokio::test]
async fn stop_with_a_full_buffer_ends_the_session_and_records_the_reason() {
    let (upstream_a, upstream_b) = tokio::io::duplex(4096);
    let metrics = Arc::new(SessionRecorder::default());
    let stop = CancellationToken::new();
    let slot = start_relay(
        upstream_b,
        Bytes::new(),
        settings(Duration::from_secs(30), stop.clone(), metrics.clone()),
    );
    let tunnel = slot.take().unwrap();

    let (mut upstream_r, mut upstream_w) = tokio::io::split(upstream_a);
    let flood = tokio::spawn(async move {
        let chunk = vec![7u8; 16 * 1024];
        let mut sent = 0usize;
        while upstream_w.write_all(&chunk).await.is_ok() {
            sent += chunk.len();
        }
        sent
    });
    // Let the buffers fill: the flood must stall far below what it offers.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!flood.is_finished(), "the upstream's writes stall");

    stop.cancel();
    let events = session_ended_within(&metrics, Duration::from_secs(2)).await;
    assert_eq!(tunnel.end_reason(), Some(TunnelEndReason::GatewayStopping));
    assert_eq!(events[2], "duration ws shutdown");

    let mut tail = Vec::new();
    let _ = upstream_r.read_to_end(&mut tail).await;
    drop(tunnel);
    let sent = tokio::time::timeout(Duration::from_secs(2), flood)
        .await
        .expect("the flood ends once the relay is gone")
        .unwrap();
    // What the upstream got rid of never exceeds what the buffers hold.
    assert!(
        sent <= 4096 + COPY_BUFFER_BYTES + oagw_sdk::ws::TUNNEL_BUFFER_BYTES + 16 * 1024,
        "bounded buffering, {sent} bytes accepted"
    );
}
