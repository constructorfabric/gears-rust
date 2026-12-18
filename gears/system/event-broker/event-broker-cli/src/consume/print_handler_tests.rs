//! The line one delivered event prints, the count cap, and the closed output.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use event_broker_sdk::{Delivery, EventHandler, EventV1, GtsInstanceId, HandlerOutcome};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWrite};
use tokio::sync::oneshot;
use tokio::sync::watch;
use toolkit_gts::gts_id;

use super::{PrintHandler, PrintLimit};

const TYPE_ID: &str = gts_id!("gts.cf.core.events.event.v1~example.reports.report.requested.v1~");
const SUBJECT_TYPE: &str = gts_id!("gts.example.finance.report.subject.v1~");
const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1");
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

/// The delivered event the print tests fix: its full body is asserted on
/// stdout verbatim.
fn event() -> EventV1<serde_json::Value> {
    serde_json::from_value(json!({
        "id": "0193abcd-0000-7000-8000-0000000000ab",
        "type": TYPE_ID,
        "subject_tenant": TENANT,
        "source": "orders-service",
        "subject": "order-1",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-12-03T10:00:00Z",
        "data": {"order_id": "o-1"},
    }))
    .expect("the event body parses")
}

fn delivery() -> Delivery {
    let topic = GtsInstanceId::try_new(TOPIC).expect("the topic id parses");
    Delivery::new(topic, 0, 1)
}

/// A handler with its printed watch's receiver and its closed-output
/// receiver.
fn handler(
    writer: impl AsyncWrite + Unpin + Send + 'static,
    limit: PrintLimit,
) -> (
    PrintHandler<impl AsyncWrite + Unpin + Send>,
    watch::Receiver<u64>,
    oneshot::Receiver<io::ErrorKind>,
) {
    let (printed_tx, printed_rx) = watch::channel(0u64);
    let (closed_tx, closed_rx) = oneshot::channel();
    (
        PrintHandler::new(writer, limit, printed_tx, closed_tx),
        printed_rx,
        closed_rx,
    )
}

#[tokio::test]
async fn a_printed_event_is_one_compact_flushed_line() {
    let (writer, mut reader) = tokio::io::duplex(4096);
    let (handler, mut printed, mut closed) = handler(writer, PrintLimit::All);

    let expected = serde_json::to_string(&event()).expect("the event serializes");
    let outcome = handler
        .handle(event(), &delivery())
        .await
        .expect("the handler answers");
    drop(handler);

    assert!(matches!(outcome, HandlerOutcome::Success));
    let mut written = String::new();
    reader
        .read_to_string(&mut written)
        .await
        .expect("the line is read");
    assert_eq!(written, format!("{expected}\n"));
    assert_eq!(*printed.borrow_and_update(), 1);
    // The sender went away with the handler, so the receiver is closed
    // with no value in it: no write failure was reported.
    assert!(closed.try_recv().is_err(), "no write failure is reported");
}

#[tokio::test]
async fn count_reached_stops_writing_and_returns_retry() {
    let (writer, mut reader) = tokio::io::duplex(4096);
    let (handler, mut printed, mut closed) = handler(writer, PrintLimit::UpTo(2));

    let expected = serde_json::to_string(&event()).expect("the event serializes");
    let outcome = handler
        .handle(event(), &delivery())
        .await
        .expect("the handler answers");
    assert!(matches!(outcome, HandlerOutcome::Success));
    let outcome = handler
        .handle(event(), &delivery())
        .await
        .expect("the handler answers");
    assert!(matches!(outcome, HandlerOutcome::Success));
    let outcome = handler
        .handle(event(), &delivery())
        .await
        .expect("the handler answers");
    assert!(
        matches!(&outcome, HandlerOutcome::Retry { reason } if reason == "count reached"),
        "the third call is retried with the count reason: {outcome:?}"
    );
    drop(handler);

    let mut written = String::new();
    reader
        .read_to_string(&mut written)
        .await
        .expect("the lines are read");
    assert_eq!(
        written,
        format!("{expected}\n{expected}\n"),
        "exactly the first two events are written"
    );
    assert_eq!(*printed.borrow_and_update(), 2);
    // The sender went away with the handler, so the receiver is closed
    // with no value in it: no write failure was reported.
    assert!(closed.try_recv().is_err(), "no write failure is reported");
}

/// A writer every write fails on, with the kind the test fixes.
struct BrokenWriter(io::ErrorKind);

impl AsyncWrite for BrokenWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::from(self.0)))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::from(self.0)))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn a_failed_write_reports_once_and_stops_writing() {
    let (handler, mut printed, closed) =
        handler(BrokenWriter(io::ErrorKind::Other), PrintLimit::All);

    let outcome = handler
        .handle(event(), &delivery())
        .await
        .expect("the handler answers");
    assert!(
        matches!(&outcome, HandlerOutcome::Retry { reason } if reason == "stdout closed"),
        "the failed write is retried with the closed reason: {outcome:?}"
    );
    let kind = closed.await.expect("the failure kind is sent");
    assert_eq!(kind, io::ErrorKind::Other);

    let outcome = handler
        .handle(event(), &delivery())
        .await
        .expect("the handler answers");
    assert!(
        matches!(&outcome, HandlerOutcome::Retry { reason } if reason == "stdout closed"),
        "the second call writes nothing and reports the closed output again: {outcome:?}"
    );
    assert_eq!(*printed.borrow_and_update(), 0);
}

/// A delivered event whose `data` carries DEL and the C1 controls CSI
/// (U+009B), OSC (U+009D) and ST (U+009C): characters `serde_json` writes
/// raw, and a terminal can act on.
fn event_with_controls() -> EventV1<serde_json::Value> {
    let mut body = serde_json::to_value(event()).expect("the event serializes");
    body["data"] = json!({"note": "a\u{7f}b\u{9b}2Kc\u{9d}0;title\u{9c}"});
    serde_json::from_value(body).expect("the event body parses")
}

#[tokio::test]
async fn a_printed_event_carries_no_raw_del_or_c1_control() {
    let (writer, mut reader) = tokio::io::duplex(4096);
    let (handler, _printed, _closed) = handler(writer, PrintLimit::All);

    let outcome = handler
        .handle(event_with_controls(), &delivery())
        .await
        .expect("the handler answers");
    drop(handler);

    assert!(matches!(outcome, HandlerOutcome::Success));
    let mut written = String::new();
    reader
        .read_to_string(&mut written)
        .await
        .expect("the line is read");
    assert!(
        !written.trim_end_matches('\n').chars().any(char::is_control),
        "the line carries no raw control character: {written:?}"
    );
    // DEL and the C1 controls are escaped in place, in JSON's own `\u00xx`
    // form, so the line decodes to the event's own value.
    assert!(
        written.contains(r#""note":"a\u007fb\u009b2Kc\u009d0;title\u009c""#),
        "the DEL and C1 controls are escaped in place: {written:?}"
    );
    let printed: serde_json::Value =
        serde_json::from_str(written.trim_end()).expect("the line is still JSON");
    assert_eq!(
        printed["data"]["note"], "a\u{7f}b\u{9b}2Kc\u{9d}0;title\u{9c}",
        "the value decodes unchanged"
    );
}
