use std::io::IoSlice;
use std::task::{Context, Poll};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;

#[tokio::test]
async fn raw_extraction_returns_the_upstream_refusal_intact() {
    let response = http::Response::builder()
        .status(http::StatusCode::TOO_MANY_REQUESTS)
        .header(http::header::RETRY_AFTER, "7")
        .extension(crate::api::ErrorSource::Upstream)
        .body(Body::from("slow down"))
        .unwrap();

    let Err(WebSocketUpgradeError::NotSwitchingProtocols { response }) =
        WebSocketTunnel::from_response(response)
    else {
        panic!("expected the upstream refusal");
    };
    assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[http::header::RETRY_AFTER], "7");
    assert_eq!(
        response.extensions().get::<crate::api::ErrorSource>(),
        Some(&crate::api::ErrorSource::Upstream)
    );
    assert_eq!(
        response.into_body().into_bytes().await.unwrap().as_ref(),
        b"slow down"
    );
}

#[tokio::test]
async fn vectored_write_and_shutdown_preserve_the_read_half() {
    let (caller, mut peer) = tokio::io::duplex(64);
    assert!(caller.is_write_vectored());
    let mut tunnel = WebSocketTunnel::new(caller, TunnelEnd::new());
    assert!(tunnel.is_write_vectored());
    assert_eq!(
        tunnel
            .write_vectored(&[IoSlice::new(b"first "), IoSlice::new(b"second")])
            .await
            .unwrap(),
        12
    );
    tunnel.shutdown().await.unwrap();

    let mut sent = [0; 12];
    peer.read_exact(&mut sent).await.unwrap();
    assert_eq!(&sent, b"first second");
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    peer.write_all(b"reply").await.unwrap();
    let mut reply = [0; 5];
    tunnel.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"reply");
}

#[test]
fn requesting_an_attacher_preserves_a_ready_tunnel_for_one_owner() {
    let (caller, _peer) = tokio::io::duplex(64);
    let slot = WebSocketTunnelSlot::new(WebSocketTunnel::new(caller, TunnelEnd::new()));
    let copy = slot.clone();

    assert!(slot.take_attacher().is_none());
    assert!(copy.take().is_some(), "the ready tunnel is still available");
    assert!(slot.take().is_none());
    assert!(slot.take_attacher().is_none());
}

#[tokio::test]
async fn the_owner_signal_stays_ready_after_the_tunnel_is_dropped() {
    let end = TunnelEnd::new();
    let (slot, attach) = WebSocketTunnelSlot::pending(end.clone());
    let tunnel = slot.take().unwrap();
    let mut attach = attach.await.unwrap();
    let mut owner = attach.owner.take().expect("an in-process owner");
    let mut cx = Context::from_waker(std::task::Waker::noop());

    assert_eq!(owner.poll_gone(&mut cx), Poll::Pending);
    assert_eq!(tunnel.end_reason(), None);
    end.set(TunnelEndReason::IdleTimeout);
    end.set(TunnelEndReason::GatewayStopping);
    assert_eq!(tunnel.end_reason(), Some(TunnelEndReason::IdleTimeout));
    drop(tunnel);
    assert_eq!(owner.poll_gone(&mut cx), Poll::Ready(()));
    assert_eq!(owner.poll_gone(&mut cx), Poll::Ready(()));
}

#[tokio::test]
async fn the_attacher_passes_through_client_io_without_an_owner_signal() {
    let (slot, attach) = WebSocketTunnelSlot::pending(TunnelEnd::new());
    let attacher = slot.take_attacher().unwrap();
    assert!(slot.take().is_none());

    let (client_io, mut client) = tokio::io::duplex(64);
    attacher.attach(client_io);
    let mut attached = attach.await.unwrap();
    assert!(attached.owner.is_none());
    client.write_all(b"request").await.unwrap();
    let mut request = [0; 7];
    attached.io.read_exact(&mut request).await.unwrap();
    assert_eq!(&request, b"request");
}

#[test]
fn the_relay_observes_an_untaken_slot_drop_only_after_the_last_clone() {
    let (slot, mut attach) = WebSocketTunnelSlot::pending(TunnelEnd::new());
    let copy = slot.clone();
    let mut cx = Context::from_waker(std::task::Waker::noop());
    drop(slot);
    assert!(Pin::new(&mut attach).poll(&mut cx).is_pending());
    drop(copy);
    assert!(matches!(
        Pin::new(&mut attach).poll(&mut cx),
        Poll::Ready(None)
    ));
}
