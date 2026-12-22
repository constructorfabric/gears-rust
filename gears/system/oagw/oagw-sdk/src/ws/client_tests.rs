use super::*;
use crate::WebSocketStream;
use crate::ws::{WebSocketTunnelSlot, WebSocketUpgradeError};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

type Server = tokio_tungstenite::WebSocketStream<DuplexStream>;

/// A 101 proxy response whose tunnel is one end of a duplex of `buffer`
/// bytes; returns the other end (the upstream's side) and the end cell.
fn switched_raw(buffer: usize) -> (http::Response<Body>, DuplexStream, TunnelEnd) {
    let (caller, upstream) = tokio::io::duplex(buffer);
    let end = TunnelEnd::new();
    let mut resp = http::Response::builder()
        .status(http::StatusCode::SWITCHING_PROTOCOLS)
        .header(http::header::UPGRADE, "websocket")
        .body(Body::Empty)
        .unwrap();
    resp.extensions_mut()
        .insert(WebSocketTunnelSlot::new(WebSocketTunnel::new(
            caller,
            end.clone(),
        )));
    (resp, upstream, end)
}

async fn server(io: DuplexStream) -> Server {
    Server::from_raw_socket(io, Role::Server, None).await
}

/// A session: the client stream and a server-role peer.
async fn session() -> (WebSocketStream, Server, TunnelEnd) {
    let (resp, upstream, end) = switched_raw(64 * 1024);
    let ws = WebSocketStream::from_response(resp).expect("101 with a tunnel");
    (ws, server(upstream).await, end)
}

/// An unmasked server frame.
fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![if fin { 0x80 } else { 0 } | opcode];
    let len = payload.len();
    if len < 126 {
        f.push(len as u8);
    } else if len <= usize::from(u16::MAX) {
        f.push(126);
        f.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        f.push(127);
        f.extend_from_slice(&(len as u64).to_be_bytes());
    }
    f.extend_from_slice(payload);
    f
}

/// Read one masked client frame off the raw upstream side: (opcode, payload).
async fn read_client_frame(io: &mut DuplexStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 2];
    io.read_exact(&mut head).await.unwrap();
    let mut len = u64::from(head[1] & 0x7f);
    if len == 126 {
        let mut ext = [0u8; 2];
        io.read_exact(&mut ext).await.unwrap();
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0u8; 8];
        io.read_exact(&mut ext).await.unwrap();
        len = u64::from_be_bytes(ext);
    }
    let mut key = [0u8; 4];
    io.read_exact(&mut key).await.unwrap();
    let mut payload = vec![0u8; usize::try_from(len).unwrap()];
    io.read_exact(&mut payload).await.unwrap();
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= key[i % 4];
    }
    (head[0] & 0x0f, payload)
}

fn close_code(payload: &[u8]) -> u16 {
    u16::from_be_bytes([payload[0], payload[1]])
}

// -- messages --------------------------------------------------------------

#[tokio::test]
async fn text_binary_ping_pong_and_close_keep_their_kind_and_order() {
    let (mut ws, mut upstream, _end) = session().await;

    ws.send(&WebSocketMessage::Text("hello".into()))
        .await
        .unwrap();
    ws.send(&WebSocketMessage::Binary(vec![1, 2, 3]))
        .await
        .unwrap();
    ws.send(&WebSocketMessage::Ping(b"p".to_vec()))
        .await
        .unwrap();
    assert_eq!(
        upstream.next().await.unwrap().unwrap(),
        Message::text("hello")
    );
    assert_eq!(
        upstream.next().await.unwrap().unwrap(),
        Message::binary(vec![1, 2, 3])
    );
    assert!(
        matches!(upstream.next().await.unwrap().unwrap(), Message::Ping(p) if p.as_ref() == b"p")
    );

    upstream.send(Message::text("event")).await.unwrap();
    upstream
        .send(Message::Ping(b"keepalive".to_vec().into()))
        .await
        .unwrap();
    upstream.send(Message::binary(vec![9; 3])).await.unwrap();
    upstream
        .send(Message::Close(Some(tungstenite::protocol::CloseFrame {
            code: CloseCode::Error,
            reason: "provider overloaded".into(),
        })))
        .await
        .unwrap();
    // The upstream reads on (our Pong and Close reply), then closes the
    // connection, as a server does.
    let upstream = tokio::spawn(async move { while upstream.next().await.is_some() {} });

    // The server queues its automatic Pong for our Ping and writes it after
    // the next message it sends.
    let mut got = Vec::new();
    while let Some(msg) = ws.recv_message().await {
        got.push(msg.unwrap());
    }
    assert_eq!(
        got,
        [
            WebSocketMessage::Text("event".into()),
            WebSocketMessage::Pong(b"p".to_vec()),
            WebSocketMessage::Ping(b"keepalive".to_vec()),
            WebSocketMessage::Binary(vec![9; 3]),
            WebSocketMessage::Close(Some(WebSocketCloseFrame {
                code: 1011,
                reason: "provider overloaded".into(),
            })),
        ]
    );
    upstream.await.unwrap();
}

#[tokio::test]
async fn split_halves_send_and_receive_from_two_tasks_at_once() {
    let (ws, mut upstream, _end) = session().await;
    let (mut tx, mut rx) = ws.split();

    let sender = tokio::spawn(async move {
        for i in 0..50u8 {
            tx.send(&WebSocketMessage::Binary(vec![i; 1000]))
                .await
                .unwrap();
        }
        tx
    });
    let reader = tokio::spawn(async move {
        let mut events = Vec::new();
        while events.len() < 50 {
            match rx.recv_message().await.unwrap().unwrap() {
                WebSocketMessage::Text(t) => events.push(t),
                other => panic!("unexpected {other:?}"),
            }
        }
        events
    });
    // The upstream sends events while it receives audio.
    for i in 0..50 {
        upstream.send(Message::text(format!("e{i}"))).await.unwrap();
        let msg = upstream.next().await.unwrap().unwrap();
        assert_eq!(msg, Message::binary(vec![u8::try_from(i).unwrap(); 1000]));
    }
    let events = reader.await.unwrap();
    assert_eq!(events.first().map(String::as_str), Some("e0"));
    assert_eq!(events.last().map(String::as_str), Some("e49"));
    drop(sender.await.unwrap());
}

/// The relay forwards bytes; the codec reassembles: two 768 KiB fragments
/// with a Ping between them come out as the Ping, then one 1.5 MiB message;
/// two Binary messages sent back to back stay two messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fragments_are_reassembled_and_control_frames_come_out_between() {
    let (resp, mut upstream, _end) = switched_raw(64 * 1024);
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    let half = 768 * 1024;

    let writer = tokio::spawn(async move {
        let mut bytes = server_frame(false, 0x2, &vec![1u8; half]);
        bytes.extend(server_frame(true, 0x9, b"mid"));
        bytes.extend(server_frame(true, 0x0, &vec![2u8; half]));
        bytes.extend(server_frame(true, 0x2, b"one"));
        bytes.extend(server_frame(true, 0x2, b"two"));
        upstream.write_all(&bytes).await.unwrap();
        upstream
    });

    assert_eq!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Ping(b"mid".to_vec())
    );
    match ws.recv_message().await.unwrap().unwrap() {
        WebSocketMessage::Binary(data) => {
            assert_eq!(data.len(), 2 * half);
            assert!(data[..half].iter().all(|b| *b == 1));
            assert!(data[half..].iter().all(|b| *b == 2));
        }
        other => panic!("expected the reassembled message, got {other:?}"),
    }
    assert_eq!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Binary(b"one".to_vec())
    );
    assert_eq!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Binary(b"two".to_vec())
    );
    drop(writer.await.unwrap());
}

#[tokio::test]
async fn the_first_upstream_frame_is_the_first_message() {
    let (resp, mut upstream, _end) = switched_raw(1024);
    // Already in the tunnel before the caller takes it.
    upstream
        .write_all(&server_frame(true, 0x1, b"session.created"))
        .await
        .unwrap();
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    assert_eq!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Text("session.created".into())
    );
}

#[tokio::test]
async fn closing_the_stream_writes_a_close_frame_to_the_upstream() {
    let (resp, mut upstream, _) = switched_raw(64);
    let stream = WebSocketStream::from_response(resp).unwrap();

    stream.close().await.unwrap();

    let (opcode, payload) = read_client_frame(&mut upstream).await;
    assert_eq!(opcode, 8);
    assert!(payload.is_empty());
    assert_eq!(upstream.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn the_body_stream_preserves_data_before_an_abrupt_disconnect() {
    let (resp, mut upstream, _) = switched_raw(64);
    let stream = WebSocketStream::from_response(resp).unwrap();
    let (sender, receiver) = stream.split();
    let mut body = receiver.into_body_stream();

    upstream
        .write_all(&server_frame(true, 1, b"partial"))
        .await
        .unwrap();
    upstream
        .write_all(&server_frame(true, 2, b" response"))
        .await
        .unwrap();
    drop(upstream);

    assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"partial");
    assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b" response");
    let error = body.next().await.unwrap().unwrap_err();
    assert!(matches!(
        error.downcast_ref::<StreamingError>(),
        Some(StreamingError::WebSocketBridge { .. })
    ));
    assert!(body.next().await.is_none());
    drop(sender);
}

// -- limits ----------------------------------------------------------------

async fn expect_too_large(frames: Vec<u8>, kind: WebSocketLimitKind, size: usize, limit: usize) {
    let (resp, mut upstream, _end) = switched_raw(64 * 1024);
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    let writer = tokio::spawn(async move {
        let _ = upstream.write_all(&frames).await;
        // The codec answers with Close 1009.
        let (opcode, payload) = read_client_frame(&mut upstream).await;
        (opcode, close_code(&payload))
    });
    let err = loop {
        match ws.recv_message().await {
            Some(Ok(_)) => {}
            Some(Err(e)) => break e,
            None => panic!("expected the limit error"),
        }
    };
    let diagnostic = err.to_string();
    match err {
        StreamingError::WebSocketTooLarge {
            kind: k,
            size: s,
            limit: l,
        } => {
            assert_eq!((k, l), (kind, limit));
            assert!(s >= size, "reported size {s} < {size}");
            let label = match kind {
                WebSocketLimitKind::Frame => "frame",
                WebSocketLimitKind::Message => "message",
            };
            assert_eq!(
                diagnostic,
                format!("WebSocket {label} of {s} bytes exceeds the limit of {l} bytes")
            );
        }
        other => panic!("expected WebSocketTooLarge, got {other:?}"),
    }
    assert_eq!(writer.await.unwrap(), (0x8, 1009), "Close 1009 delivered");
    assert!(ws.recv_message().await.is_none(), "the session is over");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_at_the_limit_passes_and_one_byte_more_fails_with_close_1009() {
    let (resp, mut upstream, _end) = switched_raw(64 * 1024);
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    let writer = tokio::spawn(async move {
        upstream
            .write_all(&server_frame(true, 0x2, &vec![0u8; DEFAULT_MAX_FRAME_SIZE]))
            .await
            .unwrap();
        upstream
    });
    match ws.recv_message().await.unwrap().unwrap() {
        WebSocketMessage::Binary(d) => assert_eq!(d.len(), DEFAULT_MAX_FRAME_SIZE),
        other => panic!("{other:?}"),
    }
    drop(writer.await.unwrap());

    expect_too_large(
        server_frame(true, 0x2, &vec![0u8; DEFAULT_MAX_FRAME_SIZE + 1]),
        WebSocketLimitKind::Frame,
        DEFAULT_MAX_FRAME_SIZE + 1,
        DEFAULT_MAX_FRAME_SIZE,
    )
    .await;
}

/// Four frames of 1 MiB make exactly 4 MiB and pass; one byte more in a
/// fifth frame fails, though every frame is within its own limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_at_the_limit_passes_and_one_byte_more_fails() {
    let frames = |extra: usize| {
        let chunk = vec![5u8; DEFAULT_MAX_FRAME_SIZE];
        let mut bytes = server_frame(false, 0x2, &chunk);
        bytes.extend(server_frame(false, 0x0, &chunk));
        bytes.extend(server_frame(false, 0x0, &chunk));
        bytes.extend(server_frame(extra == 0, 0x0, &chunk));
        if extra > 0 {
            bytes.extend(server_frame(true, 0x0, &vec![5u8; extra]));
        }
        bytes
    };

    let (resp, mut upstream, _end) = switched_raw(64 * 1024);
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    let at_limit = frames(0);
    let writer = tokio::spawn(async move {
        upstream.write_all(&at_limit).await.unwrap();
        upstream
    });
    match ws.recv_message().await.unwrap().unwrap() {
        WebSocketMessage::Binary(d) => assert_eq!(d.len(), DEFAULT_MAX_MESSAGE_SIZE),
        other => panic!("{other:?}"),
    }
    drop(writer.await.unwrap());

    expect_too_large(
        frames(1),
        WebSocketLimitKind::Message,
        DEFAULT_MAX_MESSAGE_SIZE + 1,
        DEFAULT_MAX_MESSAGE_SIZE,
    )
    .await;
}

#[tokio::test]
async fn limits_can_be_lowered_per_stream() {
    let (resp, mut upstream, _end) = switched_raw(1024);
    let config = WebSocketConfig::new()
        .with_max_frame_size(10)
        .with_max_message_size(15);
    let mut ws = WebSocketStream::from_response_with_config(resp, config).unwrap();
    let mut bytes = server_frame(true, 0x2, &[0; 10]);
    bytes.extend(server_frame(false, 0x2, &[0; 8]));
    bytes.extend(server_frame(true, 0x0, &[0; 8]));
    upstream.write_all(&bytes).await.unwrap();
    assert!(matches!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Binary(d) if d.len() == 10
    ));
    assert!(matches!(
        ws.recv_message().await.unwrap(),
        Err(StreamingError::WebSocketTooLarge {
            kind: WebSocketLimitKind::Message,
            limit: 15,
            ..
        })
    ));
}

/// With the tunnel's write side blocked (the upstream stopped reading), the
/// Close 1009 cannot go out: the error still comes back within the close
/// timeout, and the session is released — the split sender fails too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_1009_is_bounded_when_the_write_side_is_blocked() {
    let (resp, mut upstream, _end) = switched_raw(256);
    let config = WebSocketConfig::new()
        .with_max_frame_size(16)
        .with_close_timeout(Duration::from_millis(200));
    let (mut tx, mut rx) = WebSocketStream::from_response_with_config(resp, config)
        .unwrap()
        .split();

    // Fill the 256-byte write side; the upstream never reads it.
    let sender = tokio::spawn(async move {
        let result = tx.send(&WebSocketMessage::Binary(vec![0; 4096])).await;
        (tx, result)
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    upstream
        .write_all(&server_frame(true, 0x2, &[0; 17]))
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    let err = rx.recv_message().await.unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            StreamingError::WebSocketTooLarge {
                kind: WebSocketLimitKind::Frame,
                size: 17,
                limit: 16
            }
        ),
        "{err:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    // The codec is gone: the tunnel closed, so reading the upstream side ends.
    let mut drained = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), upstream.read_to_end(&mut drained))
        .await
        .expect("the tunnel is released")
        .unwrap();
    let (mut tx, first) = sender.await.unwrap();
    let again = tx.send(&WebSocketMessage::Text("late".into())).await;
    assert!(first.is_err() || again.is_err(), "the sender sees the end");
}

#[tokio::test]
async fn outgoing_controls_enforce_the_wire_limit_and_keep_the_session_open() {
    let (resp, mut upstream, _) = switched_raw(1024);
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    for invalid in [
        WebSocketMessage::Ping(vec![0; 126]),
        WebSocketMessage::Pong(vec![0; 126]),
        WebSocketMessage::Close(Some(WebSocketCloseFrame {
            code: 1000,
            reason: "é".repeat(62),
        })),
    ] {
        assert!(matches!(
            ws.send(&invalid).await,
            Err(StreamingError::WebSocketTooLarge {
                kind: WebSocketLimitKind::Frame,
                size: 126,
                limit: 125,
            })
        ));
    }
    let reason = format!("{}x", "é".repeat(61));
    for (message, opcode) in [
        (WebSocketMessage::Ping(vec![1; 125]), 9),
        (WebSocketMessage::Pong(vec![2; 125]), 10),
        (
            WebSocketMessage::Close(Some(WebSocketCloseFrame { code: 1000, reason })),
            8,
        ),
    ] {
        ws.send(&message).await.unwrap();
        let (actual, payload) = read_client_frame(&mut upstream).await;
        assert_eq!((actual, payload.len()), (opcode, 125));
    }
}

#[tokio::test]
async fn peer_close_reply_is_flushed_before_recv_data_returns_none() {
    let (resp, mut upstream, _) = switched_raw(64);
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    let payload = 1001u16.to_be_bytes();
    upstream
        .write_all(&server_frame(true, 8, &payload))
        .await
        .unwrap();
    assert!(ws.recv_data().await.is_none());
    drop(ws);
    assert_eq!(
        read_client_frame(&mut upstream).await,
        (8, payload.to_vec())
    );
}

#[tokio::test]
async fn peer_close_is_returned_even_when_its_reply_cannot_be_flushed() {
    let (resp, mut upstream, _) = switched_raw(16);
    let config = WebSocketConfig::new().with_close_timeout(Duration::from_millis(20));
    let mut ws = WebSocketStream::from_response_with_config(resp, config).unwrap();
    let mut payload = 1001u16.to_be_bytes().to_vec();
    payload.extend_from_slice(b"Going Away!");

    // The incoming frame fits, but masking adds four bytes to the reply.
    // The peer does not read until the SDK returns its Close message.
    upstream
        .write_all(&server_frame(true, 8, &payload))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), ws.recv_message()).await,
        Ok(Some(Ok(WebSocketMessage::Close(Some(
            WebSocketCloseFrame { code: 1001, .. }
        )))))
    ));
    let mut partial = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), upstream.read_to_end(&mut partial))
        .await
        .expect("the tunnel is released")
        .unwrap();
    assert_eq!(partial.len(), 16);
    assert!(ws.recv_message().await.is_none());
}

// -- gateway end -------------------------------------------------------------

#[tokio::test]
async fn after_the_gateways_close_the_next_call_says_why() {
    for (reason, expected) in [
        (TunnelEndReason::IdleTimeout, "IdleTimeout"),
        (TunnelEndReason::GatewayStopping, "ClosedByGateway"),
    ] {
        let (resp, mut upstream, end) = switched_raw(1024);
        let mut ws = WebSocketStream::from_response(resp).unwrap();
        end.set(reason);
        let send_err = ws
            .send(&WebSocketMessage::Text("late".into()))
            .await
            .unwrap_err();
        assert!(
            format!("{send_err:?}").starts_with(expected),
            "{send_err:?}"
        );
        let mut close = vec![0x88, 12];
        close.extend_from_slice(&1001u16.to_be_bytes());
        close.extend_from_slice(b"Going Away");
        upstream.write_all(&close).await.unwrap();
        drop(upstream);

        assert_eq!(
            ws.recv_message().await.unwrap().unwrap(),
            WebSocketMessage::Close(Some(WebSocketCloseFrame {
                code: 1001,
                reason: "Going Away".into()
            }))
        );
        let err = ws.recv_message().await.unwrap().unwrap_err();
        assert!(format!("{err:?}").starts_with(expected), "{err:?}");
        assert!(ws.recv_message().await.is_none());
    }
}

/// The Close never arrived (the caller had stopped reading and the gateway
/// gave up): the reason is still reported.
#[tokio::test]
async fn the_reason_is_reported_when_the_gateways_close_never_arrived() {
    let (resp, mut upstream, end) = switched_raw(1024);
    let mut ws = WebSocketStream::from_response(resp).unwrap();
    // Half a frame, then the tunnel ends.
    upstream.write_all(&[0x82, 10, 1, 2, 3]).await.unwrap();
    end.set(TunnelEndReason::IdleTimeout);
    drop(upstream);
    assert!(matches!(
        ws.recv_message().await.unwrap(),
        Err(StreamingError::IdleTimeout)
    ));
    assert!(ws.recv_message().await.is_none());
}

// -- extraction ------------------------------------------------------------

#[tokio::test]
async fn a_non_101_comes_back_whole_for_a_fallback_decision() {
    let resp = http::Response::builder()
        .status(http::StatusCode::TOO_MANY_REQUESTS)
        .header(http::header::RETRY_AFTER, "7")
        .body(Body::from("slow down"))
        .unwrap();
    let Err(WebSocketUpgradeError::NotSwitchingProtocols { response }) =
        WebSocketStream::from_response(resp)
    else {
        panic!("expected NotSwitchingProtocols");
    };
    assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[http::header::RETRY_AFTER], "7");
    assert_eq!(
        response.into_body().into_bytes().await.unwrap().as_ref(),
        b"slow down"
    );
}

#[test]
fn a_101_without_a_tunnel_is_its_own_error() {
    let resp = http::Response::builder()
        .status(http::StatusCode::SWITCHING_PROTOCOLS)
        .body(Body::Empty)
        .unwrap();
    assert!(matches!(
        WebSocketTunnel::from_response(resp),
        Err(WebSocketUpgradeError::NoTunnel)
    ));
}

/// One owner: whichever API takes the tunnel first wins, also through a
/// clone of the extensions.
#[test]
fn the_tunnel_is_taken_once_across_both_apis_and_cloned_extensions() {
    let (resp, _upstream, _end) = switched_raw(64);
    let mut copy = http::Response::builder()
        .status(http::StatusCode::SWITCHING_PROTOCOLS)
        .body(Body::Empty)
        .unwrap();
    *copy.extensions_mut() = resp.extensions().clone();
    let mut copy2 = http::Response::builder()
        .status(http::StatusCode::SWITCHING_PROTOCOLS)
        .body(Body::Empty)
        .unwrap();
    *copy2.extensions_mut() = resp.extensions().clone();

    let _tunnel = WebSocketTunnel::from_response(copy).expect("first take wins");
    assert!(matches!(
        WebSocketStream::from_response(resp),
        Err(WebSocketUpgradeError::AlreadyTaken)
    ));
    assert!(matches!(
        WebSocketTunnel::from_response(copy2),
        Err(WebSocketUpgradeError::AlreadyTaken)
    ));
}

#[tokio::test]
async fn the_byte_tunnel_reads_and_writes_raw_bytes() {
    let (resp, mut upstream, _end) = switched_raw(64);
    let mut tunnel = WebSocketTunnel::from_response(resp).unwrap();
    tunnel.write_all(b"raw-up").await.unwrap();
    let mut got = [0u8; 6];
    upstream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"raw-up");
    upstream.write_all(b"raw-down").await.unwrap();
    let mut got = [0u8; 8];
    tunnel.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"raw-down");
}

#[test]
fn an_unsupported_extension_is_refused_without_a_stream() {
    let (mut resp, _upstream, _end) = switched_raw(64);
    resp.headers_mut().insert(
        http::header::SEC_WEBSOCKET_EXTENSIONS,
        "permessage-deflate".parse().unwrap(),
    );
    assert!(matches!(
        WebSocketStream::from_response(resp),
        Err(WebSocketUpgradeError::UnsupportedExtension { extensions }) if extensions == "permessage-deflate"
    ));
}

// -- handshake helper --------------------------------------------------------

#[test]
fn the_request_carries_the_upgrade_headers_and_no_body() {
    let (req, handshake) =
        WebSocketHandshake::request("/openai/v1/realtime?model=m".parse().unwrap(), &["a", "b"])
            .unwrap();
    assert_eq!(req.method(), http::Method::GET);
    assert_eq!(req.uri(), "/openai/v1/realtime?model=m");
    let h = req.headers();
    assert_eq!(h[http::header::UPGRADE], "websocket");
    assert_eq!(h[http::header::CONNECTION], "Upgrade");
    assert_eq!(h[http::header::SEC_WEBSOCKET_VERSION], "13");
    assert_eq!(h[http::header::SEC_WEBSOCKET_KEY], handshake.key());
    assert_eq!(h[http::header::SEC_WEBSOCKET_PROTOCOL], "a, b");
    assert!(matches!(req.body(), Body::Empty));

    let (_, other) = WebSocketHandshake::request("/x/y".parse().unwrap(), &[]).unwrap();
    assert_ne!(handshake.key(), other.key(), "a fresh key per request");
}

fn with_accept(handshake: &WebSocketHandshake, accept: Option<&str>) -> http::Response<Body> {
    let (mut resp, _upstream, _end) = switched_raw(64);
    if let Some(accept) = accept {
        resp.headers_mut()
            .insert(http::header::SEC_WEBSOCKET_ACCEPT, accept.parse().unwrap());
    }
    let _ = handshake;
    resp
}

#[test]
fn sec_websocket_accept_is_checked_against_the_key() {
    let (_, handshake) = WebSocketHandshake::request("/a/b".parse().unwrap(), &["v1"]).unwrap();
    let good = tungstenite::handshake::derive_accept_key(handshake.key().as_bytes());

    let resp = with_accept(&handshake, Some(&good));
    assert!(handshake.clone().into_stream(resp).is_ok());

    let resp = with_accept(&handshake, None);
    assert!(matches!(
        handshake.clone().into_stream(resp),
        Err(WebSocketUpgradeError::MissingAccept)
    ));

    let resp = with_accept(&handshake, Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
    assert!(matches!(
        handshake.clone().into_tunnel(resp),
        Err(WebSocketUpgradeError::InvalidAccept)
    ));

    let mut resp = with_accept(&handshake, Some(&good));
    resp.headers_mut()
        .insert(http::header::SEC_WEBSOCKET_PROTOCOL, "v2".parse().unwrap());
    assert!(matches!(
        handshake.clone().into_stream(resp),
        Err(WebSocketUpgradeError::UnexpectedProtocol { protocol }) if protocol == "v2"
    ));

    let mut resp = with_accept(&handshake, Some(&good));
    resp.headers_mut()
        .insert(http::header::SEC_WEBSOCKET_PROTOCOL, "v1".parse().unwrap());
    assert!(handshake.into_tunnel(resp).is_ok(), "the offered protocol");
}

#[test]
fn repeated_handshake_headers_and_a_non_101_fail_verification() {
    let (_, handshake) =
        WebSocketHandshake::request("/a/b".parse().unwrap(), &["v1", "v2"]).unwrap();
    let good = tungstenite::handshake::derive_accept_key(handshake.key().as_bytes());

    // Two Accept fields, even both correct.
    let mut resp = with_accept(&handshake, Some(&good));
    resp.headers_mut()
        .append(http::header::SEC_WEBSOCKET_ACCEPT, good.parse().unwrap());
    assert!(matches!(
        handshake.verify(resp),
        Err(WebSocketUpgradeError::InvalidAccept)
    ));

    // Two selected protocols, each offered on its own.
    let mut resp = with_accept(&handshake, Some(&good));
    resp.headers_mut()
        .append(http::header::SEC_WEBSOCKET_PROTOCOL, "v1".parse().unwrap());
    resp.headers_mut()
        .append(http::header::SEC_WEBSOCKET_PROTOCOL, "v2".parse().unwrap());
    assert!(matches!(
        handshake.verify(resp),
        Err(WebSocketUpgradeError::UnexpectedProtocol { .. })
    ));

    // A list in one field.
    let mut resp = with_accept(&handshake, Some(&good));
    resp.headers_mut().insert(
        http::header::SEC_WEBSOCKET_PROTOCOL,
        "v1, v2".parse().unwrap(),
    );
    assert!(matches!(
        handshake.verify(resp),
        Err(WebSocketUpgradeError::UnexpectedProtocol { .. })
    ));

    // A matching Accept on a non-101: every entry point hands back the
    // upstream's own answer, not a stand-in for it.
    let refused = || {
        let mut resp = http::Response::builder()
            .status(http::StatusCode::TOO_MANY_REQUESTS)
            .header(http::header::SEC_WEBSOCKET_ACCEPT, good.as_str())
            .header(http::header::RETRY_AFTER, "7")
            .body(Body::Bytes(bytes::Bytes::from_static(b"slow down")))
            .unwrap();
        resp.extensions_mut().insert(crate::BodyTruncated::new(9));
        resp
    };
    for err in [
        handshake.verify(refused()).err(),
        handshake.clone().into_stream(refused()).err(),
        handshake.clone().into_tunnel(refused()).err(),
    ] {
        let Some(WebSocketUpgradeError::NotSwitchingProtocols { response }) = err else {
            panic!("a non-101 is returned whole, got {err:?}");
        };
        assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[http::header::RETRY_AFTER], "7");
        let truncated = response.extensions().get::<crate::BodyTruncated>();
        assert!(truncated.is_some());
        assert!(matches!(response.into_body(), Body::Bytes(b) if b.as_ref() == b"slow down"));
    }

    // A valid 101 comes back with its session still in it.
    let resp = handshake
        .verify(with_accept(&handshake, Some(&good)))
        .expect("a valid 101");
    assert!(WebSocketTunnel::from_response(resp).is_ok());
}

// -- outgoing bound ----------------------------------------------------------

/// A message of exactly `max_message_size` is sent even while the upstream
/// reads slowly (the send waits instead of failing); one byte more is refused
/// with a typed error and nothing reaches the upstream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outgoing_message_at_the_limit_waits_and_one_byte_more_is_refused() {
    const LIMIT: usize = 256 * 1024;
    // A small pipe: the codec's writes stall until the upstream reads.
    let (resp, mut upstream, _end) = switched_raw(1024);
    let config = WebSocketConfig::new().with_max_message_size(LIMIT);
    let (mut tx, _rx) = WebSocketStream::from_response_with_config(resp, config)
        .unwrap()
        .split();

    let send = tokio::spawn(async move {
        tx.send(&WebSocketMessage::Binary(vec![3u8; LIMIT])).await?;
        tx.send(&WebSocketMessage::Binary(vec![4u8; LIMIT])).await?;
        let over = tx
            .send(&WebSocketMessage::Binary(vec![5u8; LIMIT + 1]))
            .await;
        Ok::<_, StreamingError>((tx, over))
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!send.is_finished(), "the send waits for the slow upstream");

    for fill in [3u8, 4] {
        let (opcode, payload) = read_client_frame(&mut upstream).await;
        assert_eq!(opcode, 0x2);
        assert_eq!(payload.len(), LIMIT);
        assert!(payload.iter().all(|b| *b == fill));
    }
    let (_tx, over) = send.await.unwrap().expect("legal messages are sent");
    assert!(
        matches!(
            over,
            Err(StreamingError::WebSocketTooLarge {
                kind: WebSocketLimitKind::Message,
                size,
                limit: LIMIT,
            }) if size == LIMIT + 1
        ),
        "{over:?}"
    );
    let mut probe = [0u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(100), upstream.read(&mut probe))
            .await
            .is_err(),
        "nothing of the refused message was written"
    );
}

// -- migration from recv() ---------------------------------------------------

#[tokio::test]
#[allow(deprecated)]
async fn deprecated_recv_still_skips_control_messages_and_ends_on_close() {
    let (mut ws, mut upstream, _end) = session().await;
    upstream
        .send(Message::Ping(Vec::new().into()))
        .await
        .unwrap();
    upstream.send(Message::text("data")).await.unwrap();
    upstream.send(Message::Close(None)).await.unwrap();
    assert_eq!(
        ws.recv().await.unwrap().unwrap(),
        WebSocketMessage::Text("data".into())
    );
    assert!(ws.recv().await.is_none());
}

#[tokio::test]
async fn recv_data_converts_typed_messages() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    struct Event {
        kind: String,
    }
    let (resp, upstream, _end) = switched_raw(1024);
    let ws = WebSocketStream::from_response(resp).unwrap();
    let mut upstream = server(upstream).await;
    let mut typed: WebSocketStream<crate::Json<Event>> = ws.into_typed();
    upstream
        .send(Message::Pong(Vec::new().into()))
        .await
        .unwrap();
    upstream
        .send(Message::text(r#"{"kind":"delta"}"#))
        .await
        .unwrap();
    let crate::Json(event) = typed.recv_data().await.unwrap().unwrap();
    assert_eq!(event.kind, "delta");
}
