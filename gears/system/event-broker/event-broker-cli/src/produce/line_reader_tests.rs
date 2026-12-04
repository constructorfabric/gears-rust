//! `LineReader`: what arrives on the line mailbox, what stops the reader.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::{LineItem, LineReader, MAX_LINE_BYTES};

/// The bound every awaited step in these tests keeps: a reader or a post that
/// never resolves fails the test instead of hanging it.
const BOUND: Duration = Duration::from_secs(5);

/// The reader task's handle: `run`'s own outcome inside the join outcome.
type ReaderHandle = tokio::task::JoinHandle<std::io::Result<()>>;

/// A test `AsyncRead` that yields its bytes once and then either ends or
/// fails with its error.
struct OneShot {
    bytes: Vec<u8>,
    error: Option<std::io::Error>,
}

impl AsyncRead for OneShot {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.bytes.is_empty() {
            return match this.error.take() {
                Some(error) => Poll::Ready(Err(error)),
                None => Poll::Ready(Ok(())),
            };
        }
        let take = buf.remaining().min(this.bytes.len());
        let yielded: Vec<u8> = this.bytes.drain(..take).collect();
        buf.put_slice(&yielded);
        Poll::Ready(Ok(()))
    }
}

/// Starts a `LineReader` over `bytes` (then `error`, once the bytes are
/// exhausted) on its own task, and returns the mailbox the produce loop owns
/// and the reader's handle.
fn reader(bytes: &[u8], error: Option<std::io::Error>) -> (mpsc::Receiver<LineItem>, ReaderHandle) {
    let (mailbox, receiver) = mpsc::channel(1);
    let handle = tokio::spawn(
        LineReader::new(
            OneShot {
                bytes: bytes.to_vec(),
                error,
            },
            mailbox,
        )
        .run(),
    );
    (receiver, handle)
}

/// Takes the next mailbox item within the bound.
async fn next_item(receiver: &mut mpsc::Receiver<LineItem>) -> Option<LineItem> {
    let Ok(item) = timeout(BOUND, receiver.recv()).await else {
        panic!("the mailbox did not answer within the bound");
    };
    item
}

/// Waits for the reader task and asserts it ended cleanly: no panic, and the
/// `Ok` outcome `run` returns on every path it reaches.
async fn ended_cleanly(handle: ReaderHandle) {
    let Ok(joined) = timeout(BOUND, handle).await else {
        panic!("the reader did not end within the bound");
    };
    let Ok(outcome) = joined else {
        panic!("the reader task panicked");
    };
    if let Err(error) = outcome {
        panic!("the reader run returned an error: {error}");
    }
}

// The reader cannot post a partly read line and cannot end while the write
// half is open, so the deadline sleep always wins this race; no paused clock
// is needed for that.
#[tokio::test]
async fn a_line_split_across_the_deadline_arrives_whole_and_once() {
    let (mut writer, read_half) = tokio::io::duplex(64);
    let (mailbox, mut receiver) = mpsc::channel(1);
    let reader = tokio::spawn(LineReader::new(read_half, mailbox).run());

    writer.write_all(b"{\"a\":").await.unwrap();
    // The produce loop's first `recv()` loses to its batch deadline: a partly
    // read line is not posted, and not lost either.
    tokio::select! {
        biased;
        item = receiver.recv() => panic!("the reader posted or ended before the line was whole: {item:?}"),
        () = tokio::time::sleep(Duration::from_millis(50)) => {}
    }

    writer.write_all(b"1}\n").await.unwrap();
    drop(writer);

    let Some(LineItem::Line { number, text }) = next_item(&mut receiver).await else {
        panic!("the completed line did not arrive whole");
    };
    assert_eq!(number, 1);
    assert_eq!(text, "{\"a\":1}");

    // Exactly once: after the reader's end nothing follows.
    ended_cleanly(reader).await;
    assert!(next_item(&mut receiver).await.is_none());
}

#[tokio::test]
async fn eof_without_a_trailing_newline_is_a_line() {
    let (mut receiver, handle) = reader(b"{\"a\":1}", None);

    let Some(LineItem::Line { number, text }) = next_item(&mut receiver).await else {
        panic!("the unterminated last line did not arrive");
    };
    assert_eq!(number, 1);
    assert_eq!(text, "{\"a\":1}");

    ended_cleanly(handle).await;
    assert!(next_item(&mut receiver).await.is_none());
}

#[tokio::test]
async fn blank_lines_are_skipped_and_numbering_counts_them() {
    let (mut receiver, handle) = reader(b"\n\n{\"a\":1}\n", None);

    let Some(LineItem::Line { number, text }) = next_item(&mut receiver).await else {
        panic!("the third line did not arrive");
    };
    assert_eq!(number, 3);
    assert_eq!(text, "{\"a\":1}");

    // The blank lines posted nothing and cost their numbers only.
    ended_cleanly(handle).await;
    assert!(next_item(&mut receiver).await.is_none());
}

#[tokio::test]
async fn a_line_over_the_cap_is_posted_as_too_long() {
    let bytes = vec![b'a'; MAX_LINE_BYTES + 1];
    let (mut receiver, handle) = reader(&bytes, None);

    let Some(LineItem::TooLong { number }) = next_item(&mut receiver).await else {
        panic!("the over-cap line was not refused");
    };
    assert_eq!(number, 1);

    // The reader stopped reading and dropped the mailbox sender.
    ended_cleanly(handle).await;
    assert!(next_item(&mut receiver).await.is_none());
}

#[tokio::test]
async fn a_non_utf8_line_is_posted_as_not_utf8() {
    let (mut receiver, handle) = reader(b"{\"a\":\xff\xfe}\n", None);

    let Some(LineItem::NotUtf8 { number }) = next_item(&mut receiver).await else {
        panic!("the non-UTF-8 line was not refused");
    };
    assert_eq!(number, 1);

    ended_cleanly(handle).await;
    assert!(next_item(&mut receiver).await.is_none());
}

#[tokio::test]
async fn a_read_error_mid_line_is_posted_as_read_failed() {
    let (mut receiver, handle) = reader(b"{\"a\":", Some(std::io::Error::other("read refused")));

    let Some(LineItem::ReadFailed { number }) = next_item(&mut receiver).await else {
        panic!("the failed read was not refused");
    };
    // The number of the line being read, not of a completed one.
    assert_eq!(number, 1);

    ended_cleanly(handle).await;
    assert!(next_item(&mut receiver).await.is_none());
}

// The expected text is built from `type_name`, so a refactor of the reader's
// type path cannot break the test on its own literal. The mailbox's Debug is
// the transport's own, so only its presence is asserted.
#[test]
fn the_debug_impl_names_the_reader_type_and_the_next_line_and_no_content() {
    let (mailbox, _receiver) = mpsc::channel(1);
    let reader = LineReader::new(tokio::io::duplex(64).1, mailbox);

    let rendered = format!("{reader:?}");

    let names_the_reader = format!(
        "LineReader {{ input: {:?}",
        std::any::type_name::<tokio::io::DuplexStream>()
    );
    assert!(
        rendered.starts_with(&names_the_reader) && rendered.contains("mailbox: Sender {"),
        "the reader type and the mailbox are named: {rendered}"
    );
    assert!(
        rendered.ends_with("next_line: 1 }"),
        "the next line is named last: {rendered}"
    );
    assert!(
        !rendered.contains("Line {"),
        "no line content prints: {rendered}"
    );
}
