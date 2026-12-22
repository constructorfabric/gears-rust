//! Discarding the rest of a REST client's upload after an early answer.
//!
//! An upstream may answer (a `401`, a `413`) before the client has sent its
//! whole request body. Nothing reads that body from then on, and hyper's
//! HTTP/1.1 server closes a connection whose request body was dropped
//! unread. A client that is still writing then gets a broken pipe or a
//! reset and may never see the answer. So the REST handler keeps the body
//! the Data Plane let go of and reads it to nowhere, the "lingering close"
//! of other HTTP servers.
//!
//! What a client can hold with it is bounded:
//!
//! - bytes: what the upload and the drain read together stays within
//!   `max_body_size_bytes`, so an early answer never costs more traffic than
//!   an accepted upload;
//! - time: [`DRAIN_TIMEOUT`] after the answer ended, and
//!   [`DRAIN_IDLE_TIMEOUT`] without a byte. Until the answer ended the
//!   connection is busy with it anyway;
//! - connections: an HTTP/1.1 connection reads no further request until the
//!   body is through, so each has at most one drain.
//!
//! It also ends when the client goes away and when the gateway stops.

use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use bytes::Bytes;
use futures_util::{Stream, StreamExt as _};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::Instrument as _;

use super::streaming::StreamSignal;

/// How long the rest of an upload is read once the answer ended.
pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the client may send nothing once the answer ended.
pub(crate) const DRAIN_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// A client's request body on its way to the Data Plane. Dropped before its
/// end, it hands the rest to its [`UploadDrain`].
pub(crate) struct ClientUpload {
    /// `None` once the body ended or failed.
    body: Option<BodyDataStream>,
    /// Bytes read so far.
    seen: usize,
    /// The client waits for `100 Continue` before it sends the body, and
    /// nothing has read the body yet, which is what makes hyper send it.
    awaits_continue: bool,
    /// Takes the unread rest; `None` once there is none.
    rest: Option<oneshot::Sender<UnreadUpload>>,
}

/// The part of an upload nobody read.
struct UnreadUpload {
    body: BodyDataStream,
    seen: usize,
}

/// Reads the rest of an upload to nowhere, if the Data Plane drops it
/// before its end. Dropped itself, it leaves the body to be closed.
pub(crate) struct UploadDrain(oneshot::Receiver<UnreadUpload>);

/// Held by the answer's body: the drain's time limits run from its drop.
pub(crate) struct AnswerGuard {
    _ended: oneshot::Sender<()>,
}

impl ClientUpload {
    /// Wrap `body`. `expects_continue` is whether the request carries
    /// `Expect: 100-continue`.
    pub(crate) fn new(body: Body, expects_continue: bool) -> (Self, UploadDrain) {
        let (tx, rx) = oneshot::channel();
        let upload = Self {
            body: Some(body.into_data_stream()),
            seen: 0,
            awaits_continue: expects_continue,
            rest: Some(tx),
        };
        (upload, UploadDrain(rx))
    }
}

impl Stream for ClientUpload {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let Some(body) = this.body.as_mut() else {
            return Poll::Ready(None);
        };
        this.awaits_continue = false;
        let item = ready!(body.poll_next_unpin(cx));
        match &item {
            Some(Ok(chunk)) => {
                this.seen = this.seen.saturating_add(chunk.len());
                // The last declared byte is in: the reader may never ask
                // for the end.
                if axum::body::HttpBody::is_end_stream(body) {
                    this.rest = None;
                }
            }
            Some(Err(_)) | None => {
                this.body = None;
                this.rest = None;
            }
        }
        Poll::Ready(item)
    }
}

impl Drop for ClientUpload {
    fn drop(&mut self) {
        // A client still waiting for `100 Continue` has sent nothing that
        // needs reading, and reading would ask it to start.
        if self.awaits_continue {
            return;
        }
        if let (Some(rest), Some(body)) = (self.rest.take(), self.body.take()) {
            // Refused when nobody drains it: the body closes here.
            let _refused = rest.send(UnreadUpload {
                body,
                seen: self.seen,
            });
        }
    }
}

impl UploadDrain {
    /// The upstream answered: from now on, read what is left of the upload
    /// once the Data Plane drops it, up to `max_body` bytes of the whole
    /// upload and until `stopped`. The answer's body must hold the guard.
    /// `None` when the upload is already through.
    pub(crate) fn after_answer(
        mut self,
        max_body: usize,
        stopped: StreamSignal,
    ) -> Option<AnswerGuard> {
        let unread = match self.0.try_recv() {
            Ok(unread) => Some(unread),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => return None,
        };
        let (ended, answer_ended) = oneshot::channel();
        tokio::spawn(
            async move {
                // Not bounded: while the Data Plane still holds the upload it
                // reads it, under its own limits.
                let unread = match unread {
                    Some(unread) => unread,
                    None => match self.0.await {
                        Ok(unread) => unread,
                        Err(_) => return,
                    },
                };
                let outcome = discard(unread, max_body, answer_ended, &stopped).await;
                tracing::debug!(?outcome, "drained an upload answered early");
            }
            .instrument(tracing::Span::current()),
        );
        Some(AnswerGuard { _ended: ended })
    }
}

/// Why a drain ended.
#[derive(Debug, PartialEq, Eq)]
enum Drained {
    /// The client sent its whole body: the connection can serve a next
    /// request.
    Complete,
    /// The client went away, or a limit in front of the gateway cut the body.
    Failed,
    /// The upload went over the byte limit.
    TooLarge,
    /// [`DRAIN_TIMEOUT`] or [`DRAIN_IDLE_TIMEOUT`] passed.
    TimedOut,
    /// The gateway stops.
    Stopped,
}

async fn discard(
    unread: UnreadUpload,
    max_body: usize,
    mut answer_ended: oneshot::Receiver<()>,
    stopped: &StreamSignal,
) -> Drained {
    let UnreadUpload { mut body, mut seen } = unread;
    // Set once the answer ended.
    let mut closes_at: Option<Instant> = None;
    let mut last_read = Instant::now();
    loop {
        let give_up_at = closes_at.map(|at| at.min(last_read + DRAIN_IDLE_TIMEOUT));
        let give_up = async {
            match give_up_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        // The limits come first: a client that always has bytes ready must
        // not outrun them. Every branch is cancel-safe.
        tokio::select! {
            biased;
            () = stopped.stopped() => return Drained::Stopped,
            _ = &mut answer_ended, if closes_at.is_none() => {
                let now = Instant::now();
                closes_at = Some(now + DRAIN_TIMEOUT);
                last_read = now;
            }
            () = give_up => return Drained::TimedOut,
            chunk = body.next() => match chunk {
                Some(Ok(chunk)) => {
                    seen = seen.saturating_add(chunk.len());
                    if seen > max_body {
                        return Drained::TooLarge;
                    }
                    last_read = Instant::now();
                }
                Some(Err(_)) => return Drained::Failed,
                None => return Drained::Complete,
            },
        }
    }
}

#[cfg(test)]
#[path = "upload_drain_tests.rs"]
mod upload_drain_tests;
