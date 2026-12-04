//! The pipe form's reader: cuts stdin into numbered lines and posts them to
//! the produce loop's mailbox.

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;

/// The most bytes one line may take, as [`LineReader::run`] counts them: the
/// line's own bytes, its `\n` excluded.
pub const MAX_LINE_BYTES: usize = 1_048_576;

/// One item of the line mailbox the produce loop owns.
#[derive(Debug)]
pub enum LineItem {
    /// A complete line, its `\n` excluded.
    Line {
        /// The line's number, counted from 1; blank lines cost numbers too.
        number: u64,
        /// The line's text as UTF-8.
        text: String,
    },
    /// A line over [`MAX_LINE_BYTES`]: the reader posts it and stops.
    TooLong {
        /// The line's number.
        number: u64,
    },
    /// A line that is not valid UTF-8: the reader posts it and stops.
    NotUtf8 {
        /// The line's number.
        number: u64,
    },
    /// A read that failed while gathering the line at `number`: the reader
    /// posts it and stops.
    ReadFailed {
        /// The number of the line being read.
        number: u64,
    },
}

/// Cuts `R` into numbered lines of at most [`MAX_LINE_BYTES`] and posts them
/// to the produce loop's mailbox, one at a time: the capacity-1 mailbox makes
/// the reader wait while the loop has not taken the last item, so a generator
/// feeding the pipe is held at the OS pipe buffer.
pub struct LineReader<R: AsyncRead + Unpin> {
    input: BufReader<R>,
    mailbox: mpsc::Sender<LineItem>,
    /// The number of the line being read; the first line is 1.
    next_number: u64,
}

impl<R: AsyncRead + Unpin> std::fmt::Debug for LineReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The reader's type, not its buffer: the bytes gathered so far are
        // input a log must not carry.
        f.debug_struct("LineReader")
            .field("input", &std::any::type_name::<R>())
            .field("mailbox", &self.mailbox)
            .field("next_line", &self.next_number)
            .finish()
    }
}

/// What one gathered line makes the reader do.
enum LineOutcome {
    Keep,
    Stop,
}

/// What one pass of [`LineReader::gather`] ended with.
enum Gather {
    /// One complete line's bytes, `\n` excluded, terminated or ended by EOF.
    Line(Vec<u8>),
    /// End of input with no buffered line.
    Eof,
    /// The line being read passed [`MAX_LINE_BYTES`].
    TooLong,
    /// The read failed.
    ReadFailed,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    /// Builds a reader over `input` that posts to `mailbox`, whose receiving
    /// end the produce loop owns.
    #[must_use]
    pub fn new(input: R, mailbox: mpsc::Sender<LineItem>) -> Self {
        Self {
            input: BufReader::new(input),
            mailbox,
            next_number: 1,
        }
    }

    /// Reads until EOF or the first refused line, then drops the mailbox
    /// sender, so the produce loop's `recv` returns `None` at the end.
    ///
    /// Line rules: every `\n`-terminated line is numbered from 1, blank lines
    /// included; a line that is empty after trimming ASCII whitespace is
    /// skipped and posts nothing; a last line without a trailing `\n` is a
    /// line like any other; a line over [`MAX_LINE_BYTES`] or not valid UTF-8
    /// is posted as that item and the reader stops; a read error is posted as
    /// [`LineItem::ReadFailed`] of the line being read and the reader stops.
    ///
    /// # Errors
    ///
    /// Never on a path this implementation reaches: a read failure is posted
    /// as [`LineItem::ReadFailed`] and the reader ends with `Ok`. The
    /// `std::io::Error` stays in the signature for the produce loop's
    /// defensive `Ok(Err(io))` arm.
    pub async fn run(mut self) -> std::io::Result<()> {
        let mut line: Vec<u8> = Vec::new();
        loop {
            match self.gather(&mut line).await {
                Gather::Line(bytes) => {
                    let number = self.next_number;
                    self.next_number += 1;
                    if let LineOutcome::Stop = self.post_line(number, bytes).await {
                        return Ok(());
                    }
                }
                Gather::Eof => return Ok(()),
                Gather::TooLong => {
                    let number = self.next_number;
                    self.post(LineItem::TooLong { number }).await;
                    return Ok(());
                }
                Gather::ReadFailed => {
                    let number = self.next_number;
                    self.post(LineItem::ReadFailed { number }).await;
                    return Ok(());
                }
            }
        }
    }

    /// Reads from the input until one line is complete, the input ends, or
    /// the read is refused. `line` carries the bytes of the line being read
    /// across calls.
    async fn gather(&mut self, line: &mut Vec<u8>) -> Gather {
        loop {
            let Ok(buffer) = self.input.fill_buf().await else {
                return Gather::ReadFailed;
            };
            if buffer.is_empty() {
                return if line.is_empty() {
                    Gather::Eof
                } else {
                    Gather::Line(std::mem::take(line))
                };
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let take = newline.unwrap_or(buffer.len());
            line.extend_from_slice(&buffer[..take]);
            let complete = newline.is_some();
            let over_cap = line.len() > MAX_LINE_BYTES;
            if complete {
                // The line's `\n` is consumed with it, so the next gather
                // starts past it.
                self.input.consume(take + 1);
            } else {
                self.input.consume(take);
            }
            if over_cap {
                return Gather::TooLong;
            }
            if complete {
                return Gather::Line(std::mem::take(line));
            }
        }
    }

    /// Decodes and posts one line: a blank line is skipped, a non-UTF-8 one
    /// stops the reader, and a full mailbox makes the reader wait. `false`
    /// when the reader stops.
    async fn post_line(&mut self, number: u64, bytes: Vec<u8>) -> LineOutcome {
        let Ok(text) = String::from_utf8(bytes) else {
            self.post(LineItem::NotUtf8 { number }).await;
            return LineOutcome::Stop;
        };
        if text.trim_ascii().is_empty() {
            return LineOutcome::Keep;
        }
        if self.post(LineItem::Line { number, text }).await {
            LineOutcome::Keep
        } else {
            LineOutcome::Stop
        }
    }

    /// Posts one item; `false` when the produce loop is gone.
    async fn post(&mut self, item: LineItem) -> bool {
        self.mailbox.send(item).await.is_ok()
    }
}

#[cfg(test)]
#[path = "line_reader_tests.rs"]
mod tests;
