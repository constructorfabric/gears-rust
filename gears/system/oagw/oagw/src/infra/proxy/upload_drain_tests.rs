use std::time::Duration;

use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt as _;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    ClientUpload, DRAIN_IDLE_TIMEOUT, DRAIN_TIMEOUT, Drained, UnreadUpload, UploadDrain, discard,
};

type Chunks = mpsc::UnboundedSender<Result<Bytes, std::io::Error>>;

/// A body fed by the test; it ends when the sender is dropped.
fn fed_body() -> (Chunks, Body) {
    let (tx, rx) = mpsc::unbounded_channel();
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    (tx, body)
}

fn chunk(len: usize) -> Result<Bytes, std::io::Error> {
    Ok(Bytes::from(vec![b'u'; len]))
}

fn unread(body: Body, seen: usize) -> UnreadUpload {
    UnreadUpload {
        body: body.into_data_stream(),
        seen,
    }
}

/// Whether `drain` was handed a rest to read, and how much was read before.
fn handed_over(drain: &mut UploadDrain) -> Option<usize> {
    drain.0.try_recv().ok().map(|unread| unread.seen)
}

#[tokio::test]
async fn a_dropped_upload_hands_over_its_unread_rest() {
    let (tx, body) = fed_body();
    tx.send(chunk(3)).unwrap();
    let (mut upload, mut drain) = ClientUpload::new(body, false);
    upload.next().await.unwrap().unwrap();
    drop(upload);
    assert_eq!(handed_over(&mut drain), Some(3));
}

#[tokio::test]
async fn an_upload_read_to_its_end_or_failed_leaves_nothing_to_drain() {
    let (tx, body) = fed_body();
    drop(tx);
    let (mut upload, mut drain) = ClientUpload::new(body, false);
    assert!(upload.next().await.is_none());
    drop(upload);
    assert_eq!(handed_over(&mut drain), None);

    let (tx, body) = fed_body();
    tx.send(Err(std::io::Error::other("reset"))).unwrap();
    let (mut upload, mut drain) = ClientUpload::new(body, false);
    assert!(upload.next().await.unwrap().is_err());
    drop(upload);
    assert_eq!(handed_over(&mut drain), None);

    // The last declared byte was read, the end never asked for.
    let (mut upload, drain) = ClientUpload::new(Body::from("all"), false);
    upload.next().await.unwrap().unwrap();
    let stopped = CancellationToken::new().into();
    assert!(drain.after_answer(10, stopped).is_none());
}

/// Reading the body is what asks the client to send it.
#[tokio::test]
async fn an_upload_waiting_for_100_continue_is_not_drained() {
    let (_tx, body) = fed_body();
    let (upload, mut drain) = ClientUpload::new(body, true);
    drop(upload);
    assert_eq!(handed_over(&mut drain), None);

    // Once something read it, the client was told to send.
    let (tx, body) = fed_body();
    tx.send(chunk(1)).unwrap();
    let (mut upload, mut drain) = ClientUpload::new(body, true);
    upload.next().await.unwrap().unwrap();
    drop(upload);
    assert_eq!(handed_over(&mut drain), Some(1));
}

#[tokio::test(start_paused = true)]
async fn a_drain_ends_with_the_upload_or_its_failure() {
    for (last, want) in [
        (None, Drained::Complete),
        (Some(std::io::Error::other("reset")), Drained::Failed),
    ] {
        let (tx, body) = fed_body();
        tx.send(chunk(5)).unwrap();
        if let Some(err) = last {
            tx.send(Err(err)).unwrap();
        }
        drop(tx);
        let (_answer, ended) = oneshot::channel();
        let stopped = CancellationToken::new().into();
        assert_eq!(discard(unread(body, 5), 10, ended, &stopped).await, want);
    }
}

/// The bytes the Data Plane read count too: 6 + 5 is over 10, 5 + 5 is not.
#[tokio::test(start_paused = true)]
async fn a_drain_stops_over_the_body_limit() {
    for (seen, want) in [(5, Drained::Complete), (6, Drained::TooLarge)] {
        let (tx, body) = fed_body();
        tx.send(chunk(5)).unwrap();
        drop(tx);
        let (_answer, ended) = oneshot::channel();
        let stopped = CancellationToken::new().into();
        assert_eq!(discard(unread(body, seen), 10, ended, &stopped).await, want);
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_client_is_held_only_for_the_idle_timeout() {
    let (_tx, body) = fed_body();
    let (answer, ended) = oneshot::channel();
    // The limits run from the end of the answer, however long that takes.
    let answered_at = Instant::now() + 3 * DRAIN_TIMEOUT;
    tokio::spawn(async move {
        tokio::time::sleep_until(answered_at).await;
        drop(answer);
    });
    let stopped = CancellationToken::new().into();
    let outcome = discard(unread(body, 0), 10, ended, &stopped).await;
    assert_eq!(outcome, Drained::TimedOut);
    let held = Instant::now() - answered_at;
    assert!(
        held >= DRAIN_IDLE_TIMEOUT && held < DRAIN_IDLE_TIMEOUT + Duration::from_secs(1),
        "{held:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_trickling_client_is_held_only_for_the_drain_timeout() {
    let (tx, body) = fed_body();
    tokio::spawn(async move {
        while tx.send(chunk(1)).is_ok() {
            tokio::time::sleep(DRAIN_IDLE_TIMEOUT / 2).await;
        }
    });
    let (answer, ended) = oneshot::channel();
    drop(answer);
    let start = Instant::now();
    let stopped = CancellationToken::new().into();
    let outcome = discard(unread(body, 0), usize::MAX, ended, &stopped).await;
    assert_eq!(outcome, Drained::TimedOut);
    let held = start.elapsed();
    assert!(
        held >= DRAIN_TIMEOUT && held < DRAIN_TIMEOUT + Duration::from_secs(1),
        "{held:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_drain_ends_when_the_gateway_stops() {
    let (_tx, body) = fed_body();
    let (_answer, ended) = oneshot::channel();
    let token = CancellationToken::new();
    token.cancel();
    let outcome = discard(unread(body, 0), 10, ended, &token.into()).await;
    assert_eq!(outcome, Drained::Stopped);
}
