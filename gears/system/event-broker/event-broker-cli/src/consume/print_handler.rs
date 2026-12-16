//! Prints the delivered events of one `consume` run as JSON lines.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use event_broker_sdk::{ConsumerError, Delivery, EventHandler, EventV1, HandlerOutcome};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};

use crate::output::escape_del_and_c1;

/// How many delivered events the handler prints: every one, or the first
/// `--count` of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintLimit {
    /// Print every delivered event.
    All,
    /// Print at most this many events; every later one is retried without a
    /// write, so exactly this many lines land on stdout.
    UpTo(u64),
}

/// The count a run without `--count` never reaches.
const NO_LIMIT: u64 = u64::MAX;

/// The reason the handler returns once the run's count is reached.
const COUNT_REACHED: &str = "count reached";
/// The reason the handler returns once stdout's write failed.
const STDOUT_CLOSED: &str = "stdout closed";
/// The reason the handler returns for an event it cannot serialize; the
/// consumer retries it and it never reaches stdout.
const UNPRINTABLE: &str = "the event cannot be printed";

/// Writes each delivered event as one compact flushed JSON line on stdout,
/// at most `--count` of them, and reports each write failure once. One
/// responsibility: the stdout side of a consume run.
///
/// The count is kept even when buffered events reach the handler before the
/// run's count end lands: past the limit nothing is written and every later
/// event is returned as a retry, so exactly the limit's lines are printed.
pub struct PrintHandler<W: AsyncWrite + Unpin + Send> {
    /// The run's stdout. The lock serializes the writes: one line at a time,
    /// each flushed before the handler answers.
    stdout: AsyncMutex<W>,
    /// The events still to print: `NO_LIMIT` when the run has no count.
    remaining: AtomicU64,
    /// The number of events printed so far; the run's count and idle ends
    /// watch it.
    printed: watch::Sender<u64>,
    /// The kind of the first stdout write failure, sent once; the run ends
    /// `OutputClosed` on it.
    output_closed: Mutex<Option<oneshot::Sender<std::io::ErrorKind>>>,
    /// Set after the first write failure: no line is written after it.
    closed: AtomicBool,
}

impl<W: AsyncWrite + Unpin + Send> PrintHandler<W> {
    /// The handler for one run's stdout, with the limit `--count` gives, the
    /// watch the run's count and idle ends read, and the oneshot a write
    /// failure reports on.
    pub fn new(
        stdout: W,
        limit: PrintLimit,
        printed: watch::Sender<u64>,
        output_closed: oneshot::Sender<std::io::ErrorKind>,
    ) -> Self {
        let remaining = match limit {
            PrintLimit::All => NO_LIMIT,
            PrintLimit::UpTo(count) => count,
        };
        Self {
            stdout: AsyncMutex::new(stdout),
            remaining: AtomicU64::new(remaining),
            printed,
            output_closed: Mutex::new(Some(output_closed)),
            closed: AtomicBool::new(false),
        }
    }

    /// Reports `kind` as the run's output failure, once: the oneshot's sender
    /// is taken on the first report and later calls find none.
    fn report_closed(&self, kind: std::io::ErrorKind) {
        let mut sender = self
            .output_closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = sender.take() {
            let _sent = sender.send(kind);
        }
    }
}

#[async_trait::async_trait]
impl<P: event_broker_sdk::EventPayload, W: AsyncWrite + Unpin + Send + 'static> EventHandler<P>
    for PrintHandler<W>
{
    async fn handle(
        &self,
        event: EventV1<P>,
        _delivery: &Delivery,
    ) -> Result<HandlerOutcome, ConsumerError> {
        if self.closed.load(Ordering::Relaxed) {
            return Ok(HandlerOutcome::Retry {
                reason: STDOUT_CLOSED.to_owned(),
            });
        }
        if self.remaining.load(Ordering::Relaxed) == 0 {
            return Ok(HandlerOutcome::Retry {
                reason: COUNT_REACHED.to_owned(),
            });
        }
        let Ok(line) = serde_json::to_string(&event) else {
            return Ok(HandlerOutcome::Retry {
                reason: UNPRINTABLE.to_owned(),
            });
        };
        let line = escape_del_and_c1(&line);
        let mut stdout = self.stdout.lock().await;
        if let Err(error) = async {
            stdout.write_all(line.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await
        }
        .await
        {
            drop(stdout);
            self.closed.store(true, Ordering::Relaxed);
            self.report_closed(error.kind());
            return Ok(HandlerOutcome::Retry {
                reason: STDOUT_CLOSED.to_owned(),
            });
        }
        drop(stdout);
        self.printed.send_modify(|printed| *printed += 1);
        if self.remaining.load(Ordering::Relaxed) != NO_LIMIT {
            self.remaining.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(HandlerOutcome::Success)
    }
}

#[cfg(test)]
#[path = "print_handler_tests.rs"]
mod tests;
